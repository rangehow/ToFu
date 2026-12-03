//! Pure-Rust durable persistence & O(1) COW branching backend for `tofu-swarm`,
//! powered directly by [`tofu_harness_db::HarnessDb`].
//!
//! ## Responsibility
//! Dogfoods ToFu's standalone pure-Rust Agent Harness Database (`tofu-harness-db`)
//! as the durable execution, branch-isolated memory, artifact, messaging, and crash
//! frontier recovery store for ToFu's multi-agent Swarm runtime:
//!
//! 1. **Durable Swarm Run <-> Session Mapping**: Every Swarm run identified by an
//!    explicit multi-tenant [`SwarmRunScope`] (`tenant_id`, `owner_id`, `run_id`)
//!    maps bijectively to a durable `tofu-harness-db` session (`session_id == run_id`)
//!    inside `Scope::new(tenant_id, owner_id)`.
//! 2. **O(1) COW Branch per Swarm Worker / DAG Node (`fork_worker_branch`)**: Each
//!    parallel worker forks its own isolated writable COW branch `worker/{worker_id}`
//!    from `"main"` (or an upstream parent worker branch) in O(1) — zero copy of
//!    shared swarm context or hybrid memory indices, and zero cross-worker pollution.
//! 3. **Atomic Worker Progress & Idempotent Receipts (`record_worker_step`)**:
//!    Commits worker steps, tool call intents/results, contract-validated swarm
//!    messages, worker-local hybrid memories, structured KV outputs, deduplicated
//!    artifacts, and transactional outbox events in ONE ACID `ExecutionFrame` with
//!    idempotency fencing and optional CAS branch-generation guards.
//! 4. **Branch-Isolated Hybrid Memory (`worker_remember` / `worker_recall`)**:
//!    Workers store and query transactional Okapi BM25 + HNSW dense vector memories
//!    strictly within their own COW branch without polluting sibling workers or
//!    `"main"` prior to verified merge.
//! 5. **Verified Worker Merge into Swarm Main (`merge_worker_to_main`)**:
//!    Atomically 3-way merges a verified worker branch's steps, artifacts, KV
//!    outputs, tool effects, and learned hybrid memories into `"main"` with explicit
//!    [`BranchMergeConflict`] reporting and optional post-merge branch cleanup.
//! 6. **Crash Frontier Recovery (`recover_swarm_run`)**:
//!    Recovers `"main"` and every active worker branch's exact cryptographically
//!    verified [`FrontierRecoveryReport`], separating completed reusable tool outputs
//!    from `OutcomeUnknown` interrupted worker actions requiring reconciliation.
//!
//! ## Invariants & Boundaries
//! - Multi-tenant enterprise seam preserved: every API takes an explicit
//!   [`SwarmRunScope`] (or explicit `(tenant_id, owner_id)`) — zero hardcoded
//!   single-user globals.
//! - Hardware never limits work: zero CPU/RAM/RSS admission caps, zero worker
//!   count ceilings, and zero hidden env-var tuning knobs.
//! - 100% safe pure Rust (`unsafe_code = "forbid"`): zero panics on untrusted or
//!   malformed inputs; all IDs, DAGs, branch names, and messages are validated
//!   explicitly before storage mutations.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub use tofu_harness_db::{
    hash_json_value, now_ms, ArtifactRef, BranchDiffReport, BranchMergeConflict, BranchMergeReport,
    CertifiedContextDelta, CheckpointInput, CheckpointRecord, CommandId, CompletedToolReuse,
    ConflictDomain, ConflictPolicy, ContextCursor, Durability, EncryptionKey, ExecutionFrame,
    FrameCommitReceipt, FrontierRecoveryReport, HarnessConfig, HarnessDb, HarnessError, HybridHit,
    HybridQuery, MemoryId, MemoryRecord, MemoryUpsert, OutboxEvent, OutboxEventInput,
    RecoveryDisposition, Scope, Session, SessionBranchInfo, StepId, StepInput, StepNode, StepRole,
    StepStatus, TokenUsage, ToolCallRecord, ToolEffectRecord, ToolEffectState, UnresolvedToolCall,
    VerifyReport, DEFAULT_SESSION_BRANCH,
};

use crate::dag::{resolve_execution_order, CompletedDepInfo, DagSpecNode};
use crate::messages::{team_message_key, validate_message, MessageError, MessageLimits};

const WORKER_BRANCH_PREFIX: &str = "worker/";
const MAX_WORKER_ID_LEN: usize = 100;
const SWARM_RUN_META_KV_KEY: &str = "swarm/run/meta";
const SWARM_MESSAGE_OUTBOX_TOPIC: &str = "swarm.message";
const SWARM_RUN_CREATED_OUTBOX_TOPIC: &str = "swarm.run.created";

/// Default bounded message validation limits used when callers omit explicit limits.
pub fn default_swarm_message_limits() -> MessageLimits {
    MessageLimits {
        message_chars: 16_384,
        message_bytes: 65_536,
        messages_per_run: 1_024,
        batch_size: 8,
        cas_attempts: 4,
    }
}

/// Explicit error taxonomy for [`SwarmHarnessStore`].
#[derive(Debug, Error)]
pub enum SwarmStoreError {
    /// Underlying `tofu-harness-db` transactional storage, integrity, or conflict failure.
    #[error("harness database error: {0}")]
    Harness(#[from] HarnessError),

    /// Caller supplied an invalid run ID, worker ID, artifact key, or scope segment.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Swarm DAG specification failed validation (for example, contains a dependency cycle).
    #[error("invalid swarm DAG: {0}")]
    InvalidDag(String),

    /// Swarm message failed ToFu's message contract validation.
    #[error("invalid swarm message ({code}): {message}", code = .0.code, message = .0.message)]
    InvalidMessage(MessageError),
}

/// Crate-local `Result` alias for [`SwarmHarnessStore`] operations.
pub type Result<T> = std::result::Result<T, SwarmStoreError>;

// ============================================================================
// Multi-Tenant Run Identity & Request / Report Models
// ============================================================================

/// Explicit multi-tenant identity for one durable ToFu Swarm run.
///
/// Preserves the enterprise multi-tenant seam (`tenant_id`, `owner_id`) on every
/// Swarm storage operation without ever falling back to single-user globals.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SwarmRunScope {
    pub tenant_id: String,
    pub owner_id: String,
    pub run_id: String,
}

impl SwarmRunScope {
    /// Constructs a new explicit multi-tenant Swarm run scope.
    pub fn new(
        tenant_id: impl Into<String>,
        owner_id: impl Into<String>,
        run_id: impl Into<String>,
    ) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            owner_id: owner_id.into(),
            run_id: run_id.into(),
        }
    }

    /// Converts `(tenant_id, owner_id)` into a validated [`tofu_harness_db::Scope`].
    pub fn to_harness_scope(&self) -> Result<Scope> {
        let scope = Scope::new(&self.tenant_id, &self.owner_id).map_err(HarnessError::from)?;
        Ok(scope)
    }
}

/// Input parameters for creating a durable Swarm run session on `"main"`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CreateSwarmRunRequest {
    /// Human-readable Swarm run title.
    #[serde(default)]
    pub title: String,
    /// Optional root coordinator objective recorded as the genesis system step on `"main"`.
    #[serde(default)]
    pub goal: Option<String>,
    /// Optional DAG specification nodes validated for acyclicity via `crate::dag`.
    #[serde(default)]
    pub dag_specs: Vec<DagSpecNode>,
    /// Optional initial shared KV entries seeded onto `"main"` before workers fork.
    #[serde(default)]
    pub shared_kv: BTreeMap<String, Value>,
    /// Optional initial shared hybrid memories seeded onto `"main"` before workers fork.
    #[serde(default)]
    pub shared_memories: Vec<WorkerMemoryInput>,
    /// Arbitrary Swarm metadata attached to the durable session record.
    #[serde(default)]
    pub metadata: Value,
}

/// Durable handle returned when a new Swarm run session is initialized.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwarmRunSession {
    pub scope: SwarmRunScope,
    pub session: Session,
    pub main_branch: String,
    pub dag_waves: Vec<Vec<String>>,
    pub initial_receipt: FrameCommitReceipt,
}

/// Request to fork an O(1) writable COW branch for a Swarm worker / DAG node.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ForkWorkerBranchRequest {
    /// Unique worker or DAG spec assignment identifier within the Swarm run.
    pub worker_id: String,
    /// Worker role (for example, `"coder"`, `"research"`, `"reviewer"`).
    #[serde(default)]
    pub role: String,
    /// Worker assignment objective.
    #[serde(default)]
    pub objective: String,
    /// Source branch to fork from; defaults to `"main"` when `None`.
    /// May also name an upstream worker branch (`"worker/<parent_id>"`) for DAG chaining.
    #[serde(default)]
    pub parent_branch: Option<String>,
    /// Prerequisite DAG spec IDs this worker depends on.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Optional structured metadata stored in the session branch catalog.
    #[serde(default)]
    pub metadata: Value,
}

impl ForkWorkerBranchRequest {
    /// Convenience constructor for forking a worker directly from `"main"`.
    pub fn from_main(
        worker_id: impl Into<String>,
        role: impl Into<String>,
        objective: impl Into<String>,
    ) -> Self {
        Self {
            worker_id: worker_id.into(),
            role: role.into(),
            objective: objective.into(),
            parent_branch: None,
            depends_on: Vec::new(),
            metadata: Value::Null,
        }
    }
}

/// Metadata handle for a forked writable COW worker branch.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerBranchHandle {
    pub run_id: String,
    pub worker_id: String,
    pub branch: String,
    pub parent_branch: Option<String>,
    pub info: SessionBranchInfo,
}

/// Authored inter-agent or coordinator message staged atomically inside a worker step.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwarmMessageDraft {
    /// Target coordinator (`run_id`) or teammate assignment ID.
    pub recipient_id: String,
    /// Must match ToFu's message contract: `"reference"` or `"steer"`.
    pub kind: String,
    /// Non-empty bounded message text.
    pub content: String,
    /// Worker-scoped idempotency key (namespaced via [`team_message_key`]).
    pub idempotency_key: String,
}

/// Branch-isolated BM25 + HNSW dense vector memory document input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerMemoryInput {
    pub id: MemoryId,
    #[serde(default)]
    pub namespace: String,
    pub text: String,
    #[serde(default)]
    pub embedding: Option<Vec<f32>>,
    #[serde(default)]
    pub metadata: Value,
    #[serde(default)]
    pub created_at_ms: Option<u64>,
}

/// Inline binary or text artifact stored as content-addressed deduplicated chunks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerArtifactInput {
    /// Logical artifact key within the worker's artifact namespace (for example `"patch.diff"`).
    pub key: String,
    /// Raw artifact payload bytes (chunked, Zstd-compressed, and SHA-256 verified by `tofu-engine`).
    pub bytes: Vec<u8>,
    /// Non-empty MIME type (for example `"text/plain"`, `"application/json"`).
    pub mime_type: String,
    /// Optional classification tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Arbitrary artifact metadata.
    #[serde(default)]
    pub metadata: Value,
}

/// Atomic worker progress payload committed in ONE ACID [`ExecutionFrame`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerStepRequest {
    /// Target worker assignment ID (resolves to COW branch `worker/{worker_id}`).
    pub worker_id: String,
    /// Optional idempotency command ID. Replaying the same `command_id` with identical
    /// semantic payload returns the cached receipt; replaying with altered payload fails
    /// closed with [`HarnessError::IdempotencyConflict`].
    #[serde(default)]
    pub command_id: Option<CommandId>,
    /// Optional CAS anti-ABA guard against the worker branch's current generation.
    #[serde(default)]
    pub expected_branch_generation: Option<u64>,
    /// Optional explicit step ID (auto-generated UUIDv4 if omitted).
    #[serde(default)]
    pub step_id: Option<StepId>,
    /// Execution step role (`Assistant`, `Tool`, `User`, `Checkpoint`, etc.).
    pub role: StepRole,
    /// Primary step text / reasoning / answer content.
    pub content: String,
    /// Lifecycle status of the step (`Completed`, `Running`, `Interrupted`, `Failed`, etc.).
    #[serde(default)]
    pub status: StepStatus,
    /// Optional structured output payload attached to the step.
    #[serde(default)]
    pub structured_payload: Option<Value>,
    /// Tool invocations emitted by this step.
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRecord>,
    /// Durable tool effect ledger transitions (`Intent`, `Running`, `Completed`, `Failed`).
    #[serde(default)]
    pub tool_effects: Vec<ToolEffectRecord>,
    /// Contract-validated swarm messages recorded into worker KV + transactional outbox.
    #[serde(default)]
    pub swarm_messages: Vec<SwarmMessageDraft>,
    /// Optional explicit message contract limits (uses [`default_swarm_message_limits`] when `None`).
    #[serde(default)]
    pub message_limits: Option<MessageLimits>,
    /// Branch-isolated BM25+HNSW hybrid memories upserted atomically with this step.
    #[serde(default)]
    pub memories: Vec<WorkerMemoryInput>,
    /// Branch-isolated memory IDs deleted atomically with this step.
    #[serde(default)]
    pub memory_deletes: Vec<MemoryId>,
    /// Inline artifacts uploaded to the content-addressed blob store and linked into this step.
    #[serde(default)]
    pub inline_artifacts: Vec<WorkerArtifactInput>,
    /// Pre-registered [`ArtifactRef`] descriptors attached directly to this step.
    #[serde(default)]
    pub artifact_refs: Vec<ArtifactRef>,
    /// Worker-namespaced KV outputs written under `swarm/workers/{worker_id}/kv/{k}`
    /// (collision-free across parallel workers during 3-way merge into `"main"`).
    #[serde(default)]
    pub worker_kv_puts: BTreeMap<String, Value>,
    /// Shared KV keys written directly under `{k}` (deliberately participate in 3-way
    /// conflict detection when multiple parallel workers mutate the same shared key).
    #[serde(default)]
    pub shared_kv_puts: BTreeMap<String, Value>,
    /// KV keys deleted atomically from this worker branch.
    #[serde(default)]
    pub kv_deletes: Vec<String>,
    /// Additional custom transactional outbox events committed atomically with this step.
    #[serde(default)]
    pub outbox_events: Vec<OutboxEventInput>,
    /// Token usage and micro-USD cost attached to this step.
    #[serde(default)]
    pub token_usage: TokenUsage,
    /// Optional explicit step timestamp in Unix epoch milliseconds.
    #[serde(default)]
    pub created_at_ms: Option<u64>,
}

impl WorkerStepRequest {
    /// Convenience constructor for a completed assistant step with explicit idempotency key.
    pub fn completed_assistant(
        worker_id: impl Into<String>,
        command_id: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            worker_id: worker_id.into(),
            command_id: Some(command_id.into()),
            expected_branch_generation: None,
            step_id: None,
            role: StepRole::Assistant,
            content: content.into(),
            status: StepStatus::Completed,
            structured_payload: None,
            tool_calls: Vec::new(),
            tool_effects: Vec::new(),
            swarm_messages: Vec::new(),
            message_limits: None,
            memories: Vec::new(),
            memory_deletes: Vec::new(),
            inline_artifacts: Vec::new(),
            artifact_refs: Vec::new(),
            worker_kv_puts: BTreeMap::new(),
            shared_kv_puts: BTreeMap::new(),
            kv_deletes: Vec::new(),
            outbox_events: Vec::new(),
            token_usage: TokenUsage::default(),
            created_at_ms: None,
        }
    }
}

/// Receipt returned after atomically committing (or idempotently replaying) a worker step.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerStepReceipt {
    pub worker_id: String,
    pub branch: String,
    pub frame_receipt: FrameCommitReceipt,
    pub stored_artifacts: BTreeMap<String, ArtifactRef>,
    pub message_keys: Vec<String>,
}

/// Optional review / verification attestation stored on `"main"` when a worker merges.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerVerificationRecord {
    pub verified_by: String,
    pub summary: String,
    #[serde(default)]
    pub score: Option<f64>,
    #[serde(default)]
    pub metadata: Value,
}

/// Request to 3-way merge a verified worker branch back into Swarm `"main"`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeWorkerRequest {
    pub worker_id: String,
    #[serde(default = "default_conflict_policy")]
    pub policy: ConflictPolicy,
    #[serde(default)]
    pub verification: Option<WorkerVerificationRecord>,
    #[serde(default)]
    pub delete_worker_branch_after_merge: bool,
}

fn default_conflict_policy() -> ConflictPolicy {
    ConflictPolicy::AbortOnConflict
}

impl MergeWorkerRequest {
    /// Strict conflict-detecting merge (`ConflictPolicy::AbortOnConflict`), retaining the worker branch.
    pub fn strict(worker_id: impl Into<String>) -> Self {
        Self {
            worker_id: worker_id.into(),
            policy: ConflictPolicy::AbortOnConflict,
            verification: None,
            delete_worker_branch_after_merge: false,
        }
    }
}

/// Outcome of merging a Swarm worker branch into `"main"`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerMergeOutcome {
    pub worker_id: String,
    pub branch: String,
    pub report: BranchMergeReport,
    pub verification_recorded: bool,
    pub branch_deleted: bool,
}

/// Durable crash-frontier recovery report for a single Swarm worker branch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerRecoveryReport {
    pub worker_id: String,
    pub branch: String,
    pub branch_info: SessionBranchInfo,
    pub frontier: FrontierRecoveryReport,
    pub has_unresolved_actions: bool,
    pub reusable_tool_count: usize,
    pub reusable_step_count: usize,
}

/// Full crash-frontier recovery report for an entire Swarm run (`"main"` + every worker branch).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwarmRecoveryReport {
    pub scope: SwarmRunScope,
    pub session: Session,
    pub main_frontier: FrontierRecoveryReport,
    pub worker_frontiers: BTreeMap<String, WorkerRecoveryReport>,
    pub total_reusable_tool_outputs: usize,
    pub total_unresolved_tool_calls: usize,
    pub workers_needing_reconciliation: Vec<String>,
}

// ============================================================================
// Pure Key & Naming Helpers
// ============================================================================

/// Validates a worker assignment ID and returns its canonical COW branch name `"worker/{worker_id}"`.
pub fn worker_branch_name(worker_id: &str) -> Result<String> {
    validate_worker_id(worker_id)?;
    Ok(format!("{WORKER_BRANCH_PREFIX}{worker_id}"))
}

/// Extracts `worker_id` from a `"worker/{worker_id}"` branch name.
pub fn parse_worker_id_from_branch(branch: &str) -> Option<&str> {
    branch
        .strip_prefix(WORKER_BRANCH_PREFIX)
        .filter(|id| !id.is_empty())
}

/// Canonical worker-namespaced KV key (`swarm/workers/{worker_id}/kv/{key}`).
pub fn worker_kv_key(worker_id: &str, key: &str) -> String {
    format!("swarm/workers/{worker_id}/kv/{key}")
}

/// Canonical worker-namespaced artifact descriptor KV key (`swarm/workers/{worker_id}/artifacts/{key}`).
pub fn worker_artifact_kv_key(worker_id: &str, key: &str) -> String {
    format!("swarm/workers/{worker_id}/artifacts/{key}")
}

/// Canonical worker-namespaced swarm message KV key (`swarm/messages/{worker_id}/{msg_key}`).
pub fn worker_message_kv_key(worker_id: &str, msg_key: &str) -> String {
    format!("swarm/messages/{worker_id}/{msg_key}")
}

/// Canonical merge verification audit KV key written on `"main"` (`swarm/merges/{worker_id}`).
pub fn worker_merge_audit_kv_key(worker_id: &str) -> String {
    format!("swarm/merges/{worker_id}")
}

fn validate_worker_id(worker_id: &str) -> Result<()> {
    if worker_id.is_empty() || worker_id.trim().is_empty() {
        return Err(SwarmStoreError::InvalidArgument(
            "worker_id must not be empty".to_owned(),
        ));
    }
    if worker_id.len() > MAX_WORKER_ID_LEN {
        return Err(SwarmStoreError::InvalidArgument(format!(
            "worker_id exceeds maximum length of {MAX_WORKER_ID_LEN} bytes"
        )));
    }
    if worker_id.as_bytes().contains(&0)
        || worker_id.contains('/')
        || worker_id.contains('\\')
        || worker_id == "."
        || worker_id == ".."
    {
        return Err(SwarmStoreError::InvalidArgument(
            "worker_id must not contain NUL, path separators, or '.'/'..'".to_owned(),
        ));
    }
    Ok(())
}

fn validate_key_segment(label: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.trim().is_empty() {
        return Err(SwarmStoreError::InvalidArgument(format!(
            "{label} must not be empty"
        )));
    }
    if value.as_bytes().contains(&0) {
        return Err(SwarmStoreError::InvalidArgument(format!(
            "{label} must not contain NUL bytes"
        )));
    }
    Ok(())
}

fn enrich_worker_memory_metadata(worker_id: &str, metadata: Value) -> Value {
    match metadata {
        Value::Object(mut map) => {
            map.entry("worker_id".to_owned())
                .or_insert_with(|| Value::String(worker_id.to_owned()));
            Value::Object(map)
        }
        Value::Null => json!({ "worker_id": worker_id }),
        other => json!({ "worker_id": worker_id, "value": other }),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Computes a deterministic canonical 32-byte digest over a logical [`WorkerStepRequest`].
///
/// Using content SHA-256 for `inline_artifacts` guarantees that idempotent retries
/// of the exact same [`WorkerStepRequest`] with the same `command_id` produce an
/// identical digest, while ANY change to step text, tool effects, messages, memories,
/// KV outputs, or artifact bytes fails closed with `HarnessError::IdempotencyConflict`.
fn compute_worker_step_request_digest(req: &WorkerStepRequest) -> [u8; 32] {
    let inline_digests: Vec<Value> = req
        .inline_artifacts
        .iter()
        .map(|art| {
            json!({
                "key": &art.key,
                "mime_type": &art.mime_type,
                "byte_len": art.bytes.len(),
                "sha256": sha256_hex(&art.bytes),
                "tags": &art.tags,
                "metadata": &art.metadata,
            })
        })
        .collect();

    let canonical_payload = json!({
        "v": "tofu-swarm:worker-step:v1",
        "worker_id": &req.worker_id,
        "step_id": &req.step_id,
        "role": req.role,
        "content": &req.content,
        "status": req.status,
        "structured_payload": &req.structured_payload,
        "tool_calls": &req.tool_calls,
        "tool_effects": &req.tool_effects,
        "swarm_messages": &req.swarm_messages,
        "memories": &req.memories,
        "memory_deletes": &req.memory_deletes,
        "inline_artifacts": inline_digests,
        "artifact_refs": &req.artifact_refs,
        "worker_kv_puts": &req.worker_kv_puts,
        "shared_kv_puts": &req.shared_kv_puts,
        "kv_deletes": &req.kv_deletes,
        "outbox_events": &req.outbox_events,
        "token_usage": &req.token_usage,
        "created_at_ms": &req.created_at_ms,
    });
    hash_json_value(&canonical_payload)
}

// ============================================================================
// SwarmHarnessStore
// ============================================================================

/// Thread-safe, pure-Rust durable Swarm store backed by [`HarnessDb`].
///
/// Cheap to clone (`Arc<HarnessDb>`) and safe to share across parallel Swarm
/// worker threads with lock-free MVCC reads and per-branch serialized atomic commits.
#[derive(Clone)]
pub struct SwarmHarnessStore {
    db: Arc<HarnessDb>,
}

impl SwarmHarnessStore {
    /// Opens or initializes a durable `SwarmHarnessStore` at `data_dir` with explicit [`HarnessConfig`].
    pub fn open(data_dir: impl AsRef<Path>, config: HarnessConfig) -> Result<Self> {
        let db = HarnessDb::open(data_dir, config)?;
        Ok(Self { db: Arc::new(db) })
    }

    /// Opens or initializes a durable `SwarmHarnessStore` at `data_dir` with `Durability::Strict`.
    pub fn open_default(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open(data_dir, HarnessConfig::default())
    }

    /// Wraps an already-opened shared [`HarnessDb`] instance.
    pub fn from_db(db: Arc<HarnessDb>) -> Self {
        Self { db }
    }

    /// Returns a reference to the underlying [`HarnessDb`].
    pub fn db(&self) -> &HarnessDb {
        &self.db
    }

    // ========================================================================
    // 1. Swarm Run <-> Durable Session Lifecycle
    // ========================================================================

    /// Creates a new durable Swarm run mapped 1-to-1 to a `tofu-harness-db` Session.
    ///
    /// Validates any supplied `dag_specs` for cycles via `crate::dag::resolve_execution_order`
    /// before committing the session and seeding `"main"` with initial context, DAG waves,
    /// shared KV state, and shared hybrid memories in ONE atomic `ExecutionFrame`.
    pub fn create_swarm_run(
        &self,
        run: &SwarmRunScope,
        req: CreateSwarmRunRequest,
    ) -> Result<SwarmRunSession> {
        let scope = run.to_harness_scope()?;
        validate_key_segment("run_id", &run.run_id)?;

        let dag_waves = if req.dag_specs.is_empty() {
            Vec::new()
        } else {
            resolve_execution_order(&req.dag_specs).map_err(SwarmStoreError::InvalidDag)?
        };

        let mut session_meta = match req.metadata {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                let mut map = Map::new();
                map.insert("extra".to_owned(), other);
                map
            }
        };
        session_meta.insert(
            "kind".to_owned(),
            Value::String("tofu_swarm_run".to_owned()),
        );
        session_meta.insert("run_id".to_owned(), Value::String(run.run_id.clone()));
        session_meta.insert("dag_wave_count".to_owned(), json!(dag_waves.len()));
        session_meta.insert("dag_spec_count".to_owned(), json!(req.dag_specs.len()));

        let session = self.db.create_session(
            &scope,
            tofu_harness_db::CreateSessionRequest {
                session_id: Some(run.run_id.clone()),
                title: if req.title.is_empty() {
                    format!("Swarm Run {}", run.run_id)
                } else {
                    req.title
                },
                default_branch: Some(DEFAULT_SESSION_BRANCH.to_owned()),
                metadata: Value::Object(session_meta),
            },
        )?;

        let mut kv_puts = req.shared_kv;
        kv_puts.insert(
            SWARM_RUN_META_KV_KEY.to_owned(),
            json!({
                "run_id": &run.run_id,
                "tenant_id": &run.tenant_id,
                "owner_id": &run.owner_id,
                "dag_specs": &req.dag_specs,
                "dag_waves": &dag_waves,
                "created_at_ms": session.created_at_ms,
            }),
        );

        let steps = match req.goal {
            Some(goal) if !goal.trim().is_empty() => {
                vec![StepInput::completed(StepRole::System, goal)]
            }
            _ => Vec::new(),
        };

        let memory_upserts: Vec<MemoryUpsert> = req
            .shared_memories
            .into_iter()
            .map(|m| MemoryUpsert {
                id: m.id,
                namespace: m.namespace,
                text: m.text,
                embedding: m.embedding,
                metadata: m.metadata,
                created_at_ms: m.created_at_ms,
            })
            .collect();

        let frame = ExecutionFrame {
            command_id: Some(format!("swarm-init:{}", run.run_id)),
            steps,
            memory_upserts,
            kv_puts,
            outbox_events: vec![OutboxEventInput {
                event_id: Some(format!("swarm_run_created:{}", run.run_id)),
                topic: SWARM_RUN_CREATED_OUTBOX_TOPIC.to_owned(),
                payload: json!({
                    "run_id": &run.run_id,
                    "dag_waves": &dag_waves,
                }),
            }],
            ..ExecutionFrame::default()
        };

        let initial_receipt =
            self.db
                .commit_frame(&scope, &run.run_id, DEFAULT_SESSION_BRANCH, frame)?;

        Ok(SwarmRunSession {
            scope: run.clone(),
            session,
            main_branch: DEFAULT_SESSION_BRANCH.to_owned(),
            dag_waves,
            initial_receipt,
        })
    }

    /// Fetches the durable session metadata for `run`.
    pub fn get_swarm_run(&self, run: &SwarmRunScope) -> Result<Session> {
        let scope = run.to_harness_scope()?;
        Ok(self.db.get_session(&scope, &run.run_id)?)
    }

    /// Lists all Swarm runs belonging to `(tenant_id, owner_id)`.
    pub fn list_swarm_runs(&self, tenant_id: &str, owner_id: &str) -> Result<Vec<Session>> {
        let scope = Scope::new(tenant_id, owner_id).map_err(HarnessError::from)?;
        Ok(self.db.list_sessions(&scope)?)
    }

    /// Deletes a Swarm run session and all of its worker COW branches.
    pub fn delete_swarm_run(&self, run: &SwarmRunScope) -> Result<()> {
        let scope = run.to_harness_scope()?;
        Ok(self.db.delete_session(&scope, &run.run_id)?)
    }

    // ========================================================================
    // 2. O(1) COW Branch per Swarm Worker / DAG Node
    // ========================================================================

    /// Forks an isolated writable COW branch `worker/{worker_id}` in **O(1)** time.
    ///
    /// Zero B+Tree pages and zero BM25/HNSW index nodes are copied; the worker
    /// immediately inherits the parent branch's shared context and memories while
    /// all subsequent writes stay strictly isolated until verified merge.
    pub fn fork_worker_branch(
        &self,
        run: &SwarmRunScope,
        req: ForkWorkerBranchRequest,
    ) -> Result<WorkerBranchHandle> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(&req.worker_id)?;
        let parent_branch = req
            .parent_branch
            .as_deref()
            .unwrap_or(DEFAULT_SESSION_BRANCH);
        validate_key_segment("parent_branch", parent_branch)?;

        let mut meta = match req.metadata {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                let mut map = Map::new();
                map.insert("extra".to_owned(), other);
                map
            }
        };
        meta.insert("worker_id".to_owned(), Value::String(req.worker_id.clone()));
        meta.insert("role".to_owned(), Value::String(req.role));
        meta.insert("objective".to_owned(), Value::String(req.objective));
        meta.insert("depends_on".to_owned(), json!(req.depends_on));
        meta.insert("forked_at_ms".to_owned(), json!(now_ms()));

        let info = self.db.fork_branch(
            &scope,
            &run.run_id,
            parent_branch,
            &branch,
            Value::Object(meta),
        )?;

        Ok(WorkerBranchHandle {
            run_id: run.run_id.clone(),
            worker_id: req.worker_id,
            branch,
            parent_branch: info.parent_branch.clone(),
            info,
        })
    }

    /// Returns branch metadata and current generation for a single Swarm worker.
    pub fn get_worker_branch(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
    ) -> Result<WorkerBranchHandle> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        let info = self.db.get_branch(&scope, &run.run_id, &branch)?;
        Ok(WorkerBranchHandle {
            run_id: run.run_id.clone(),
            worker_id: worker_id.to_owned(),
            branch,
            parent_branch: info.parent_branch.clone(),
            info,
        })
    }

    /// Lists all active worker COW branches belonging to `run`, sorted by `worker_id`.
    pub fn list_worker_branches(&self, run: &SwarmRunScope) -> Result<Vec<WorkerBranchHandle>> {
        let scope = run.to_harness_scope()?;
        let branches = self.db.list_branches(&scope, &run.run_id)?;
        let mut out = Vec::new();
        for info in branches {
            if let Some(worker_id) = parse_worker_id_from_branch(&info.branch) {
                out.push(WorkerBranchHandle {
                    run_id: run.run_id.clone(),
                    worker_id: worker_id.to_owned(),
                    branch: info.branch.clone(),
                    parent_branch: info.parent_branch.clone(),
                    info,
                });
            }
        }
        out.sort_by(|a, b| a.worker_id.cmp(&b.worker_id));
        Ok(out)
    }

    /// Discards a failed, aborted, or already-merged worker branch with CAS generation fencing.
    ///
    /// When `expected_generation` is `Some(gen)`, enforces strict CAS on `gen`.
    /// When `None`, reads the worker branch's current generation and deletes it cleanly.
    pub fn discard_worker_branch(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
        expected_generation: Option<u64>,
    ) -> Result<()> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        let target_gen = match expected_generation {
            Some(g) => g,
            None => self.db.get_branch(&scope, &run.run_id, &branch)?.generation,
        };
        self.db
            .delete_branch(&scope, &run.run_id, &branch, target_gen)?;
        Ok(())
    }

    /// Computes a structural O(changed_subtrees) COW diff between `"main"` and `worker/{worker_id}`.
    pub fn diff_worker_against_main(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
    ) -> Result<BranchDiffReport> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        Ok(self
            .db
            .diff_branches(&scope, &run.run_id, DEFAULT_SESSION_BRANCH, &branch)?)
    }

    // ========================================================================
    // 3. Atomic Worker Progress & Idempotent Tool Receipts
    // ========================================================================

    /// Atomically commits one worker execution turn inside a single ACID `ExecutionFrame`.
    ///
    /// Combines step append, tool call intents/results, contract-validated swarm messages,
    /// worker-local hybrid memories, deduplicated artifacts, KV outputs, and outbox events
    /// behind idempotency fencing (`command_id`) and optional CAS `expected_branch_generation`.
    pub fn record_worker_step(
        &self,
        run: &SwarmRunScope,
        req: WorkerStepRequest,
    ) -> Result<WorkerStepReceipt> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(&req.worker_id)?;

        // Validate every authored swarm message against ToFu's message contract before any writes.
        let limits = req
            .message_limits
            .clone()
            .unwrap_or_else(default_swarm_message_limits);
        for msg in &req.swarm_messages {
            validate_key_segment("swarm_message.recipient_id", &msg.recipient_id)?;
            validate_message(
                &Value::String(msg.content.clone()),
                &Value::String(msg.kind.clone()),
                &Value::String(msg.idempotency_key.clone()),
                &limits,
            )
            .map_err(SwarmStoreError::InvalidMessage)?;
        }

        // Validate inline artifact keys & MIME types before writing any blobs.
        for art in &req.inline_artifacts {
            validate_key_segment("artifact.key", &art.key)?;
            validate_key_segment("artifact.mime_type", &art.mime_type)?;
        }

        // Validate KV keys upfront.
        for key in req.worker_kv_puts.keys() {
            validate_key_segment("worker_kv_key", key)?;
        }
        for key in req.shared_kv_puts.keys() {
            validate_key_segment("shared_kv_key", key)?;
        }

        // Compute deterministic logical digest BEFORE generating any random ArtifactIds.
        let request_digest = req
            .command_id
            .as_ref()
            .map(|_| compute_worker_step_request_digest(&req));

        // Upload inline artifacts into content-addressed deduplicated chunk storage.
        let mut stored_artifacts: BTreeMap<String, ArtifactRef> = BTreeMap::new();
        let mut all_artifacts = req.artifact_refs;
        let mut kv_puts: BTreeMap<String, Value> = BTreeMap::new();

        for art in req.inline_artifacts {
            let mut art_meta = match art.metadata {
                Value::Object(map) => map,
                Value::Null => Map::new(),
                other => {
                    let mut map = Map::new();
                    map.insert("value".to_owned(), other);
                    map
                }
            };
            art_meta.insert("worker_id".to_owned(), Value::String(req.worker_id.clone()));
            art_meta.insert("artifact_key".to_owned(), Value::String(art.key.clone()));
            art_meta.insert("tags".to_owned(), json!(art.tags));

            let art_ref = self.db.put_artifact(
                &scope,
                &art.bytes,
                &art.mime_type,
                Value::Object(art_meta),
            )?;
            let kv_k = worker_artifact_kv_key(&req.worker_id, &art.key);
            kv_puts.insert(
                kv_k,
                serde_json::to_value(&art_ref).map_err(HarnessError::from)?,
            );
            stored_artifacts.insert(art.key, art_ref.clone());
            all_artifacts.push(art_ref);
        }

        // Merge worker-namespaced KV outputs and shared KV outputs.
        for (k, v) in req.worker_kv_puts {
            kv_puts.insert(worker_kv_key(&req.worker_id, &k), v);
        }
        for (k, v) in req.shared_kv_puts {
            kv_puts.insert(k, v);
        }

        // Stage swarm messages deterministically in branch KV AND transactional outbox.
        let mut outbox_events = req.outbox_events;
        let mut message_keys = Vec::with_capacity(req.swarm_messages.len());
        let msg_ts = req.created_at_ms.unwrap_or_else(now_ms);
        for msg in req.swarm_messages {
            let msg_key = team_message_key(&req.worker_id, &msg.idempotency_key);
            let msg_payload = json!({
                "message_key": &msg_key,
                "sender_worker_id": &req.worker_id,
                "recipient_id": &msg.recipient_id,
                "kind": &msg.kind,
                "content": &msg.content,
                "idempotency_key": &msg.idempotency_key,
                "recorded_at_ms": msg_ts,
            });
            kv_puts.insert(
                worker_message_kv_key(&req.worker_id, &msg_key),
                msg_payload.clone(),
            );
            outbox_events.push(OutboxEventInput {
                event_id: Some(format!("msg_{msg_key}")),
                topic: SWARM_MESSAGE_OUTBOX_TOPIC.to_owned(),
                payload: msg_payload,
            });
            message_keys.push(msg_key);
        }

        let memory_upserts: Vec<MemoryUpsert> = req
            .memories
            .into_iter()
            .map(|m| MemoryUpsert {
                id: m.id,
                namespace: m.namespace,
                text: m.text,
                embedding: m.embedding,
                metadata: enrich_worker_memory_metadata(&req.worker_id, m.metadata),
                created_at_ms: m.created_at_ms,
            })
            .collect();

        let step = StepInput {
            step_id: req.step_id,
            parent_step_id: None,
            role: req.role,
            content: req.content,
            structured_payload: req.structured_payload,
            tool_calls: req.tool_calls,
            artifacts: all_artifacts,
            token_usage: req.token_usage,
            status: req.status,
            created_at_ms: req.created_at_ms,
        };

        let has_cmd_id = req.command_id.is_some();
        let frame = ExecutionFrame {
            command_id: req.command_id,
            request_digest,
            expected_branch_generation: req.expected_branch_generation,
            steps: vec![step],
            tool_effects: req.tool_effects,
            memory_upserts,
            memory_deletes: req.memory_deletes,
            kv_puts,
            kv_deletes: req.kv_deletes,
            outbox_events,
        };

        let frame_receipt = self.db.commit_frame(&scope, &run.run_id, &branch, frame)?;

        // If an idempotent command carried inline artifacts and was replayed, hydrate
        // the authoritative ArtifactRefs committed on the original execution so retries
        // return a 100% identical WorkerStepReceipt.
        if has_cmd_id && !stored_artifacts.is_empty() {
            let keys: Vec<String> = stored_artifacts.keys().cloned().collect();
            for art_key in keys {
                let kv_k = worker_artifact_kv_key(&req.worker_id, &art_key);
                if let Some(val) = self.db.get_kv(&scope, &run.run_id, &branch, &kv_k)? {
                    if let Ok(authoritative) = serde_json::from_value::<ArtifactRef>(val) {
                        stored_artifacts.insert(art_key, authoritative);
                    }
                }
            }
        }

        Ok(WorkerStepReceipt {
            worker_id: req.worker_id,
            branch,
            frame_receipt,
            stored_artifacts,
            message_keys,
        })
    }

    /// Durable pre-execution tool intent log committed on `worker/{worker_id}` before invoking a tool.
    ///
    /// If the process crashes before [`Self::record_tool_result`] commits, [`Self::recover_swarm_run`]
    /// surfaces this call explicitly as `RecoveryDisposition::OutcomeUnknown`.
    pub fn record_tool_intent(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
        command_id: impl Into<String>,
        call: ToolCallRecord,
        idempotency_key: Option<String>,
    ) -> Result<FrameCommitReceipt> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        let effect = ToolEffectRecord {
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            args_hash: call.args_hash,
            state: ToolEffectState::Intent,
            idempotency_key,
        };
        let frame = ExecutionFrame {
            command_id: Some(command_id.into()),
            steps: vec![StepInput {
                step_id: None,
                parent_step_id: None,
                role: StepRole::Assistant,
                content: format!("invoking tool {}", call.tool_name),
                structured_payload: None,
                tool_calls: vec![call],
                artifacts: Vec::new(),
                token_usage: TokenUsage::default(),
                status: StepStatus::Running,
                created_at_ms: None,
            }],
            tool_effects: vec![effect],
            ..ExecutionFrame::default()
        };
        Ok(self.db.commit_frame(&scope, &run.run_id, &branch, frame)?)
    }

    /// Durable post-execution tool outcome committed on `worker/{worker_id}`.
    pub fn record_tool_result(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
        command_id: impl Into<String>,
        effect: ToolEffectRecord,
        summary_content: impl Into<String>,
    ) -> Result<FrameCommitReceipt> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        let step_status = match effect.state {
            ToolEffectState::Completed { .. } => StepStatus::Completed,
            ToolEffectState::Failed { .. } => StepStatus::Failed,
            ToolEffectState::Intent | ToolEffectState::Running => StepStatus::Running,
        };
        let frame = ExecutionFrame {
            command_id: Some(command_id.into()),
            steps: vec![StepInput {
                step_id: None,
                parent_step_id: None,
                role: StepRole::Tool,
                content: summary_content.into(),
                structured_payload: None,
                tool_calls: Vec::new(),
                artifacts: Vec::new(),
                token_usage: TokenUsage::default(),
                status: step_status,
                created_at_ms: None,
            }],
            tool_effects: vec![effect],
            ..ExecutionFrame::default()
        };
        Ok(self.db.commit_frame(&scope, &run.run_id, &branch, frame)?)
    }

    /// Certified O(delta) context continuation on a worker branch.
    pub fn read_worker_context_since(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
        cursor: Option<ContextCursor>,
    ) -> Result<CertifiedContextDelta> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        Ok(self
            .db
            .read_context_since(&scope, &run.run_id, &branch, cursor)?)
    }

    /// Certified O(delta) context continuation on the Swarm `"main"` branch.
    pub fn read_main_context_since(
        &self,
        run: &SwarmRunScope,
        cursor: Option<ContextCursor>,
    ) -> Result<CertifiedContextDelta> {
        let scope = run.to_harness_scope()?;
        Ok(self
            .db
            .read_context_since(&scope, &run.run_id, DEFAULT_SESSION_BRANCH, cursor)?)
    }

    /// Stores a content-addressed deduplicated artifact in `run`'s multi-tenant scope.
    pub fn put_artifact(
        &self,
        run: &SwarmRunScope,
        bytes: &[u8],
        mime_type: &str,
        metadata: Value,
    ) -> Result<ArtifactRef> {
        let scope = run.to_harness_scope()?;
        Ok(self.db.put_artifact(&scope, bytes, mime_type, metadata)?)
    }

    /// Reads and SHA-256 verifies raw bytes for a previously stored artifact.
    pub fn get_artifact(&self, run: &SwarmRunScope, artifact_id: &str) -> Result<Vec<u8>> {
        let scope = run.to_harness_scope()?;
        Ok(self.db.get_artifact(&scope, artifact_id)?)
    }

    /// Reads one KV entry from `"main"`.
    pub fn get_main_kv(&self, run: &SwarmRunScope, key: &str) -> Result<Option<Value>> {
        let scope = run.to_harness_scope()?;
        Ok(self
            .db
            .get_kv(&scope, &run.run_id, DEFAULT_SESSION_BRANCH, key)?)
    }

    /// Lists all structured KV entries on `"main"`.
    pub fn list_main_kv(&self, run: &SwarmRunScope) -> Result<BTreeMap<String, Value>> {
        let scope = run.to_harness_scope()?;
        Ok(self
            .db
            .list_kv(&scope, &run.run_id, DEFAULT_SESSION_BRANCH)?)
    }

    /// Reads one worker-namespaced KV output from `worker/{worker_id}` (or `"main"` after merge).
    pub fn get_worker_kv(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
        key: &str,
    ) -> Result<Option<Value>> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        validate_key_segment("worker_kv_key", key)?;
        Ok(self
            .db
            .get_kv(&scope, &run.run_id, &branch, &worker_kv_key(worker_id, key))?)
    }

    // ========================================================================
    // 4. Branch-Isolated Worker Hybrid Memory (BM25 + HNSW Vector + RRF)
    // ========================================================================

    /// Stores a hybrid memory document (text + optional dense embedding) strictly on `worker/{worker_id}`.
    ///
    /// Invisible to sibling workers and `"main"` until the worker is verified and merged.
    pub fn worker_remember(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
        memory: WorkerMemoryInput,
    ) -> Result<MemoryRecord> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        let upsert = MemoryUpsert {
            id: memory.id,
            namespace: memory.namespace,
            text: memory.text,
            embedding: memory.embedding,
            metadata: enrich_worker_memory_metadata(worker_id, memory.metadata),
            created_at_ms: memory.created_at_ms,
        };
        Ok(self
            .db
            .upsert_memory(&scope, &run.run_id, &branch, upsert)?)
    }

    /// Deletes a memory document strictly from `worker/{worker_id}`'s isolated hybrid index.
    pub fn worker_forget(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
        memory_id: &str,
    ) -> Result<bool> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        Ok(self
            .db
            .delete_memory(&scope, &run.run_id, &branch, memory_id)?)
    }

    /// Queries BM25 + HNSW Vector + RRF hybrid memory strictly within `worker/{worker_id}`'s COW view.
    ///
    /// Sees inherited parent memories PLUS this worker's own memories, with zero cross-worker pollution.
    pub fn worker_recall(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
        query: &HybridQuery,
    ) -> Result<Vec<HybridHit>> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        Ok(self.db.search_memory(&scope, &run.run_id, &branch, query)?)
    }

    /// Queries BM25 + HNSW Vector + RRF hybrid memory on the Swarm's `"main"` branch.
    pub fn main_recall(&self, run: &SwarmRunScope, query: &HybridQuery) -> Result<Vec<HybridHit>> {
        let scope = run.to_harness_scope()?;
        Ok(self
            .db
            .search_memory(&scope, &run.run_id, DEFAULT_SESSION_BRANCH, query)?)
    }

    // ========================================================================
    // 5. Verified Worker Merge into Swarm Main
    // ========================================================================

    /// Atomically 3-way merges a verified worker branch's steps, artifacts, KV outputs,
    /// tool effects, and learned hybrid memories into Swarm `"main"`.
    ///
    /// - Fast-forwards in O(1) when `"main"` has not moved since the worker forked.
    /// - Performs a full 3-way semantic merge (including atomic BM25 + HNSW index
    ///   updates and Merkle step re-chaining) when other winning workers have already
    ///   merged into `"main"`.
    /// - Returns explicit [`BranchMergeConflict`] records on KV/Memory/ToolEffect
    ///   collisions without corrupting `"main"` under `ConflictPolicy::AbortOnConflict`.
    pub fn merge_worker_to_main(
        &self,
        run: &SwarmRunScope,
        req: MergeWorkerRequest,
    ) -> Result<WorkerMergeOutcome> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(&req.worker_id)?;

        let report = self.db.merge_branch(
            &scope,
            &run.run_id,
            &branch,
            DEFAULT_SESSION_BRANCH,
            req.policy,
        )?;

        let mut verification_recorded = false;
        let mut branch_deleted = false;

        if report.merged {
            if let Some(ver) = req.verification {
                let audit_key = worker_merge_audit_kv_key(&req.worker_id);
                let mut kv_puts = BTreeMap::new();
                kv_puts.insert(
                    audit_key,
                    json!({
                        "worker_id": &req.worker_id,
                        "branch": &branch,
                        "verified_by": &ver.verified_by,
                        "summary": &ver.summary,
                        "score": ver.score,
                        "metadata": &ver.metadata,
                        "merged_steps": report.steps_merged,
                        "merged_memories": report.memories_merged,
                        "merged_kv_keys": report.kv_keys_merged,
                        "merged_tool_effects": report.tool_effects_merged,
                        "fast_forward": report.fast_forward,
                        "merged_at_ms": now_ms(),
                    }),
                );
                let audit_frame = ExecutionFrame {
                    command_id: Some(format!(
                        "swarm-merge-audit:{}:{}:{}",
                        run.run_id, req.worker_id, report.dst_generation
                    )),
                    kv_puts,
                    ..ExecutionFrame::default()
                };
                self.db
                    .commit_frame(&scope, &run.run_id, DEFAULT_SESSION_BRANCH, audit_frame)?;
                verification_recorded = true;
            }

            if req.delete_worker_branch_after_merge {
                self.discard_worker_branch(run, &req.worker_id, None)?;
                branch_deleted = true;
            }
        }

        Ok(WorkerMergeOutcome {
            worker_id: req.worker_id,
            branch,
            report,
            verification_recorded,
            branch_deleted,
        })
    }

    // ========================================================================
    // 6. Crash Frontier Recovery & DAG Dependency Evidence Projection
    // ========================================================================

    /// Recovers the exact durable crash frontier for a single worker branch.
    pub fn recover_worker_frontier(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
    ) -> Result<WorkerRecoveryReport> {
        let scope = run.to_harness_scope()?;
        let branch = worker_branch_name(worker_id)?;
        let branch_info = self.db.get_branch(&scope, &run.run_id, &branch)?;
        let frontier = self.db.recover_frontier(&scope, &run.run_id, &branch)?;
        let has_unresolved_actions = !frontier.unresolved_tool_calls.is_empty();
        let reusable_tool_count = frontier.completed_tool_calls.len();
        let reusable_step_count = frontier.reusable_steps.len();

        Ok(WorkerRecoveryReport {
            worker_id: worker_id.to_owned(),
            branch,
            branch_info,
            frontier,
            has_unresolved_actions,
            reusable_tool_count,
            reusable_step_count,
        })
    }

    /// Recovers the complete durable crash frontier across `"main"` AND every worker branch.
    ///
    /// Cryptographically verifies every branch's Merkle step chain and separates completed
    /// reusable tool outputs from `OutcomeUnknown` interrupted worker actions.
    pub fn recover_swarm_run(&self, run: &SwarmRunScope) -> Result<SwarmRecoveryReport> {
        let scope = run.to_harness_scope()?;
        let session = self.db.get_session(&scope, &run.run_id)?;
        let main_frontier =
            self.db
                .recover_frontier(&scope, &run.run_id, DEFAULT_SESSION_BRANCH)?;

        let all_branches = self.db.list_branches(&scope, &run.run_id)?;
        let mut worker_frontiers = BTreeMap::new();
        let mut total_reusable_tool_outputs = main_frontier.completed_tool_calls.len();
        let mut total_unresolved_tool_calls = main_frontier.unresolved_tool_calls.len();
        let mut workers_needing_reconciliation = Vec::new();

        for branch_info in all_branches {
            if let Some(worker_id) = parse_worker_id_from_branch(&branch_info.branch) {
                let frontier =
                    self.db
                        .recover_frontier(&scope, &run.run_id, &branch_info.branch)?;
                let has_unresolved_actions = !frontier.unresolved_tool_calls.is_empty();
                let reusable_tool_count = frontier.completed_tool_calls.len();
                let reusable_step_count = frontier.reusable_steps.len();

                total_reusable_tool_outputs += reusable_tool_count;
                total_unresolved_tool_calls += frontier.unresolved_tool_calls.len();
                if has_unresolved_actions {
                    workers_needing_reconciliation.push(worker_id.to_owned());
                }

                worker_frontiers.insert(
                    worker_id.to_owned(),
                    WorkerRecoveryReport {
                        worker_id: worker_id.to_owned(),
                        branch: branch_info.branch.clone(),
                        branch_info,
                        frontier,
                        has_unresolved_actions,
                        reusable_tool_count,
                        reusable_step_count,
                    },
                );
            }
        }
        workers_needing_reconciliation.sort();

        Ok(SwarmRecoveryReport {
            scope: run.clone(),
            session,
            main_frontier,
            worker_frontiers,
            total_reusable_tool_outputs,
            total_unresolved_tool_calls,
            workers_needing_reconciliation,
        })
    }

    /// Projects a worker branch's latest durable result into [`CompletedDepInfo`]
    /// for direct injection into downstream DAG nodes via `crate::dag::format_dependency_evidence`.
    pub fn project_completed_dep_info(
        &self,
        run: &SwarmRunScope,
        worker_id: &str,
    ) -> Result<CompletedDepInfo> {
        let report = self.recover_worker_frontier(run, worker_id)?;
        let meta = report.branch_info.metadata.as_object();
        let role = meta
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("worker")
            .to_owned();
        let objective = meta
            .and_then(|m| m.get("objective"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let status = if report.has_unresolved_actions {
            "interrupted".to_owned()
        } else if !report.frontier.incomplete_steps.is_empty() {
            "failed".to_owned()
        } else {
            "completed".to_owned()
        };

        let error_message = report
            .frontier
            .failed_tool_calls
            .last()
            .and_then(|tc| match &tc.state {
                ToolEffectState::Failed { error } => Some(error.clone()),
                _ => None,
            })
            .unwrap_or_default();

        let final_answer = report
            .frontier
            .reusable_steps
            .iter()
            .rev()
            .find(|s| s.role == StepRole::Assistant)
            .map(|s| s.content.clone())
            .unwrap_or_default();

        Ok(CompletedDepInfo {
            id: worker_id.to_owned(),
            role,
            objective,
            status,
            error_message,
            final_answer,
        })
    }

    /// Creates a durable point-in-time checkpoint on `"main"` (for O(1) time-travel forks).
    pub fn checkpoint_main(
        &self,
        run: &SwarmRunScope,
        input: CheckpointInput,
    ) -> Result<CheckpointRecord> {
        let scope = run.to_harness_scope()?;
        Ok(self
            .db
            .put_checkpoint(&scope, &run.run_id, DEFAULT_SESSION_BRANCH, input)?)
    }

    /// Flushes active WAL writes to durable storage.
    pub fn sync(&self) -> Result<()> {
        Ok(self.db.sync()?)
    }

    /// Verifies the on-disk store offline via read-only Shadow-VFS with zero mutations.
    pub fn verify_offline(
        data_dir: impl AsRef<Path>,
        key: Option<EncryptionKey>,
    ) -> Result<VerifyReport> {
        Ok(HarnessDb::verify_offline(data_dir, key)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn validates_worker_ids_and_rejects_dag_cycles() {
        assert!(worker_branch_name("").is_err());
        assert!(worker_branch_name("   ").is_err());
        assert!(worker_branch_name("bad/slash").is_err());
        assert!(worker_branch_name("..").is_err());
        assert_eq!(worker_branch_name("worker-01").unwrap(), "worker/worker-01");
        assert_eq!(
            parse_worker_id_from_branch("worker/worker-01"),
            Some("worker-01")
        );
        assert_eq!(parse_worker_id_from_branch("main"), None);

        let dir = TempDir::new().unwrap();
        let store = SwarmHarnessStore::open_default(dir.path()).unwrap();
        let run = SwarmRunScope::new("acme", "alice", "run-cycle");

        let err = store
            .create_swarm_run(
                &run,
                CreateSwarmRunRequest {
                    dag_specs: vec![
                        DagSpecNode {
                            id: "a".into(),
                            priority: 1,
                            depends_on: vec!["b".into()],
                        },
                        DagSpecNode {
                            id: "b".into(),
                            priority: 1,
                            depends_on: vec!["a".into()],
                        },
                    ],
                    ..CreateSwarmRunRequest::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, SwarmStoreError::InvalidDag(_)));
        assert!(store.get_swarm_run(&run).is_err());
    }

    #[test]
    fn enforces_idempotent_replay_and_fails_closed_on_digest_mismatch() {
        let dir = TempDir::new().unwrap();
        let store = SwarmHarnessStore::open_default(dir.path()).unwrap();
        let run = SwarmRunScope::new("acme", "bob", "run-idem");

        store
            .create_swarm_run(
                &run,
                CreateSwarmRunRequest {
                    title: "Idempotency verification".into(),
                    goal: Some("Verify idempotent worker frames".into()),
                    ..CreateSwarmRunRequest::default()
                },
            )
            .unwrap();
        store
            .fork_worker_branch(
                &run,
                ForkWorkerBranchRequest::from_main("w1", "coder", "Generate patch"),
            )
            .unwrap();

        let make_req = |content: &str| {
            let mut req = WorkerStepRequest::completed_assistant("w1", "cmd-w1-step-1", content);
            req.inline_artifacts.push(WorkerArtifactInput {
                key: "patch.diff".into(),
                bytes: b"--- a/lib.rs\n+++ b/lib.rs\n+fixed\n".to_vec(),
                mime_type: "text/x-diff".into(),
                tags: vec!["patch".into()],
                metadata: json!({"lines": 3}),
            });
            req.swarm_messages.push(SwarmMessageDraft {
                recipient_id: "run-idem".into(),
                kind: "reference".into(),
                content: "Patch prepared and tested.".into(),
                idempotency_key: "msg-1".into(),
            });
            req.worker_kv_puts
                .insert("verdict".into(), json!("ready_for_review"));
            req
        };

        let first = store
            .record_worker_step(&run, make_req("Implemented fix cleanly."))
            .unwrap();
        let replay = store
            .record_worker_step(&run, make_req("Implemented fix cleanly."))
            .unwrap();

        assert_eq!(first.frame_receipt, replay.frame_receipt);
        assert_eq!(first.stored_artifacts, replay.stored_artifacts);
        assert_eq!(first.message_keys, replay.message_keys);

        let conflict = store
            .record_worker_step(&run, make_req("Tampered different content!"))
            .unwrap_err();
        assert!(matches!(
            conflict,
            SwarmStoreError::Harness(HarnessError::IdempotencyConflict { .. })
        ));
    }

    #[test]
    fn enforces_multi_tenant_isolation() {
        let dir = TempDir::new().unwrap();
        let store = SwarmHarnessStore::open_default(dir.path()).unwrap();

        let run_a = SwarmRunScope::new("tenant-alpha", "user-1", "shared-run-id");
        let run_b = SwarmRunScope::new("tenant-beta", "user-1", "shared-run-id");

        store
            .create_swarm_run(
                &run_a,
                CreateSwarmRunRequest {
                    title: "Alpha Run".into(),
                    ..CreateSwarmRunRequest::default()
                },
            )
            .unwrap();
        store
            .create_swarm_run(
                &run_b,
                CreateSwarmRunRequest {
                    title: "Beta Run".into(),
                    ..CreateSwarmRunRequest::default()
                },
            )
            .unwrap();

        assert_eq!(store.get_swarm_run(&run_a).unwrap().title, "Alpha Run");
        assert_eq!(store.get_swarm_run(&run_b).unwrap().title, "Beta Run");
        assert_eq!(
            store
                .list_swarm_runs("tenant-alpha", "user-1")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .list_swarm_runs("tenant-beta", "user-1")
                .unwrap()
                .len(),
            1
        );
    }
}
