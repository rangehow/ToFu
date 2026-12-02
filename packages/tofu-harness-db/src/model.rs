//! Strongly typed, framework-agnostic Agent Harness domain model and Merkle chain codec.
//!
//! ## Responsibility
//! Defines every request, record, receipt, cursor, recovery report, diff/merge
//! report, checkpoint, artifact, and commit event surfaced by `tofu-harness-db`,
//! together with deterministic canonical hashing for tamper-evident execution
//! step chains and idempotent command digests.
//!
//! ## Invariants
//! - Every [`StepNode`] carries a BLAKE3 `content_hash` over its canonical
//!   content + parent hash AND a running `chain_digest` committing to the entire
//!   branch prefix `0..=ordinal`.
//! - `[u8; 32]` digests serialize as 64-character lowercase hexadecimal strings in
//!   JSON (while accepting either 64-char hex strings or 32-byte arrays on input)
//!   so Rust callers keep fixed-size stack arrays while HTTP/FFI clients get clean
//!   human-readable strings.
//! - Canonical JSON encoding recursively sorts map keys so hashes are bit-for-bit
//!   reproducible across platforms and feature flags.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tofu_engine::{ConflictPolicy, DiffStats, Scope};
use uuid::Uuid;

/// Unique logical identifier for an agent session within a [`Scope`].
pub type SessionId = String;
/// Unique identifier for an immutable execution step within a branch.
pub type StepId = String;
/// Writable COW branch name within a session (default `"main"`).
pub type BranchName = String;
/// Caller-supplied idempotency key for atomic [`ExecutionFrame`] commits.
pub type CommandId = String;
/// Content-addressed artifact handle within a [`Scope`].
pub type ArtifactId = String;
/// Memory document identifier within a session branch.
pub type MemoryId = String;
/// Durable workflow/graph checkpoint identifier within a session.
pub type CheckpointId = String;

/// Zero 32-byte digest used as the Merkle chain anchor before step 0.
pub const ZERO_DIGEST: [u8; 32] = [0u8; 32];

const STEP_CONTENT_DOMAIN: &[u8] = b"tofu-harness-db:step-content:v1\0";
const STEP_CHAIN_DOMAIN: &[u8] = b"tofu-harness-db:step-chain:v1\0";
const FRAME_DIGEST_DOMAIN: &[u8] = b"tofu-harness-db:frame-digest:v1\0";

/// Returns current wall-clock time in Unix epoch milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Custom serde codec for `[u8; 32]` as 64-char lowercase hex (accepting hex string or byte array).
pub mod hex_bytes32 {
    use serde::{de, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = [u8; 32];

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a 64-character hex string or 32-element byte array")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let raw = hex::decode(v).map_err(E::custom)?;
                if raw.len() != 32 {
                    return Err(E::invalid_length(raw.len(), &"32 bytes (64 hex chars)"));
                }
                let mut out = [0u8; 32];
                out.copy_from_slice(&raw);
                Ok(out)
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = [0u8; 32];
                for (idx, slot) in out.iter_mut().enumerate() {
                    *slot = seq
                        .next_element()?
                        .ok_or_else(|| de::Error::invalid_length(idx, &"32 bytes"))?;
                }
                if seq.next_element::<u8>()?.is_some() {
                    return Err(de::Error::invalid_length(33, &"32 bytes"));
                }
                Ok(out)
            }
        }
        d.deserialize_any(Visitor)
    }
}

/// Custom serde codec for `Option<[u8; 32]>` using [`hex_bytes32`].
pub mod opt_hex_bytes32 {
    use serde::{Deserialize, Deserializer, Serializer};

    #[derive(Deserialize)]
    struct Wrapper(#[serde(with = "super::hex_bytes32")] [u8; 32]);

    pub fn serialize<S: Serializer>(opt: &Option<[u8; 32]>, s: S) -> Result<S::Ok, S::Error> {
        match opt {
            Some(bytes) => super::hex_bytes32::serialize(bytes, s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<[u8; 32]>, D::Error> {
        let opt = Option::<Wrapper>::deserialize(d)?;
        Ok(opt.map(|w| w.0))
    }
}

// ============================================================================
// Sessions
// ============================================================================

/// Top-level agent session metadata stored in the tenant/owner catalog.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub session_id: SessionId,
    pub title: String,
    pub default_branch: BranchName,
    pub metadata: Value,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Input parameters for creating a new session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    /// Optional explicit session ID (auto-generated UUIDv4 if omitted).
    #[serde(default)]
    pub session_id: Option<SessionId>,
    /// Human-readable session title.
    #[serde(default)]
    pub title: String,
    /// Name of the initial branch (defaults to `"main"`).
    #[serde(default)]
    pub default_branch: Option<BranchName>,
    /// Arbitrary framework/application metadata.
    #[serde(default)]
    pub metadata: Value,
}

// ============================================================================
// Execution DAG Steps, Tool Calls, Token Usage & Artifacts
// ============================================================================

/// Logical role of an immutable execution step.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepRole {
    System,
    User,
    Assistant,
    Tool,
    Checkpoint,
    Compaction,
}

impl StepRole {
    /// Returns the canonical snake_case wire/SQL name for this step role.
    pub const fn as_str(self) -> &'static str {
        match self {
            StepRole::System => "system",
            StepRole::User => "user",
            StepRole::Assistant => "assistant",
            StepRole::Tool => "tool",
            StepRole::Checkpoint => "checkpoint",
            StepRole::Compaction => "compaction",
        }
    }

    fn tag_byte(self) -> u8 {
        match self {
            StepRole::System => 1,
            StepRole::User => 2,
            StepRole::Assistant => 3,
            StepRole::Tool => 4,
            StepRole::Checkpoint => 5,
            StepRole::Compaction => 6,
        }
    }
}

/// Execution lifecycle status of a step.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    #[default]
    Completed,
    Failed,
    Interrupted,
}

impl StepStatus {
    /// Returns the canonical snake_case wire/SQL name for this step status.
    pub const fn as_str(self) -> &'static str {
        match self {
            StepStatus::Pending => "pending",
            StepStatus::Running => "running",
            StepStatus::Completed => "completed",
            StepStatus::Failed => "failed",
            StepStatus::Interrupted => "interrupted",
        }
    }

    fn tag_byte(self) -> u8 {
        match self {
            StepStatus::Pending => 1,
            StepStatus::Running => 2,
            StepStatus::Completed => 3,
            StepStatus::Failed => 4,
            StepStatus::Interrupted => 5,
        }
    }
}

/// Exact token accounting and micro-USD cost tracking attached to a step.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cost_micro_usd: u64,
}

/// Structured tool invocation recorded on a [`StepNode`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub call_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(with = "hex_bytes32")]
    pub args_hash: [u8; 32],
}

impl ToolCallRecord {
    /// Helper that computes canonical `args_hash = BLAKE3(canonical_json(arguments))`.
    pub fn new(call_id: impl Into<String>, tool_name: impl Into<String>, arguments: Value) -> Self {
        let args_hash = hash_json_value(&arguments);
        Self {
            call_id: call_id.into(),
            tool_name: tool_name.into(),
            arguments,
            args_hash,
        }
    }
}

/// Content-addressed artifact descriptor backed by `tofu-engine`'s chunked blob store.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub artifact_id: ArtifactId,
    /// Hex-encoded `tofu_engine::BlockId` of the deduplicated blob manifest.
    pub blob_id: String,
    pub mime_type: String,
    pub byte_len: u64,
    pub sha256_hex: String,
    #[serde(default)]
    pub metadata: Value,
    pub created_at_ms: u64,
}

/// Immutable, tamper-evident execution DAG node stored per session branch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepNode {
    pub step_id: StepId,
    pub session_id: SessionId,
    pub branch: BranchName,
    pub ordinal: u64,
    pub parent_step_id: Option<StepId>,
    pub role: StepRole,
    pub content: String,
    pub structured_payload: Option<Value>,
    pub tool_calls: Vec<ToolCallRecord>,
    pub artifacts: Vec<ArtifactRef>,
    pub token_usage: TokenUsage,
    pub status: StepStatus,
    /// BLAKE3 over canonical step content + parent hash (tamper-evident Merkle node).
    #[serde(with = "hex_bytes32")]
    pub content_hash: [u8; 32],
    /// Running BLAKE3 chain digest from genesis `0..=ordinal`.
    #[serde(with = "hex_bytes32")]
    pub chain_digest: [u8; 32],
    pub created_at_ms: u64,
}

/// Caller-provided step payload inside an [`ExecutionFrame`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepInput {
    /// Optional explicit step ID (auto-generated UUIDv4 if omitted).
    #[serde(default)]
    pub step_id: Option<StepId>,
    /// Optional explicit DAG parent step ID (auto-linked to previous branch tip if omitted).
    #[serde(default)]
    pub parent_step_id: Option<StepId>,
    pub role: StepRole,
    pub content: String,
    #[serde(default)]
    pub structured_payload: Option<Value>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRecord>,
    #[serde(default)]
    pub artifacts: Vec<ArtifactRef>,
    #[serde(default)]
    pub token_usage: TokenUsage,
    #[serde(default)]
    pub status: StepStatus,
    #[serde(default)]
    pub created_at_ms: Option<u64>,
}

impl StepInput {
    /// Convenience constructor for a completed text step with default empty metadata.
    pub fn completed(role: StepRole, content: impl Into<String>) -> Self {
        Self {
            step_id: None,
            parent_step_id: None,
            role,
            content: content.into(),
            structured_payload: None,
            tool_calls: Vec::new(),
            artifacts: Vec::new(),
            token_usage: TokenUsage::default(),
            status: StepStatus::Completed,
            created_at_ms: None,
        }
    }
}

// ============================================================================
// Tool Effects, Hybrid Memory & Outbox Events (Atomic ExecutionFrame)
// ============================================================================

/// Durable lifecycle state of an external tool side-effect.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolEffectState {
    /// Pre-execution intent logged durably before invoking an external tool.
    Intent,
    /// External tool execution is currently in flight.
    Running,
    /// Tool completed durably; output can be reused across retries/restarts with zero rework.
    Completed {
        output: Value,
        #[serde(default)]
        output_artifact_id: Option<ArtifactId>,
    },
    /// Tool failed deterministically with an explicit error payload.
    Failed { error: String },
}

impl ToolEffectState {
    /// Returns the canonical snake_case state kind tag for this tool effect.
    pub const fn kind_str(&self) -> &'static str {
        match self {
            ToolEffectState::Intent => "intent",
            ToolEffectState::Running => "running",
            ToolEffectState::Completed { .. } => "completed",
            ToolEffectState::Failed { .. } => "failed",
        }
    }
}

/// Durable ledger entry tracking one tool call's intent or completion outcome.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolEffectRecord {
    pub call_id: String,
    pub tool_name: String,
    #[serde(with = "hex_bytes32")]
    pub args_hash: [u8; 32],
    pub state: ToolEffectState,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// Input document for branch-isolated BM25 + HNSW vector hybrid memory upsert.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryUpsert {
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

/// Canonical persisted memory record (stored alongside its transactional BM25+HNSW postings).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: MemoryId,
    pub namespace: String,
    pub text: String,
    pub embedding: Option<Vec<f32>>,
    pub metadata: Value,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Input event staged into a branch's transactional outbox inside an [`ExecutionFrame`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutboxEventInput {
    #[serde(default)]
    pub event_id: Option<String>,
    pub topic: String,
    #[serde(default)]
    pub payload: Value,
}

/// Persisted transactional outbox event committed atomically with its execution frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutboxEvent {
    pub event_id: String,
    pub seq: u64,
    pub topic: String,
    pub payload: Value,
    pub created_at_ms: u64,
}

/// Atomic unit of durable agent progress committed in ONE ACID WAL transaction.
///
/// Combines idempotent receipt fencing, optional CAS branch-generation fencing,
/// step appends, tool intent/completion effects, BM25+HNSW memory mutations,
/// structured agent KV state, and transactional outbox events.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ExecutionFrame {
    /// Optional idempotency command ID. Replaying the same `command_id` with the
    /// same digest returns the exact cached [`FrameCommitReceipt`] without duplication;
    /// replaying with a mismatched digest fails closed with `IdempotencyConflict`.
    #[serde(default)]
    pub command_id: Option<CommandId>,
    /// Optional explicit 32-byte request digest (auto-computed canonically if omitted).
    #[serde(default, with = "opt_hex_bytes32")]
    pub request_digest: Option<[u8; 32]>,
    /// Optional CAS anti-ABA fence on the target branch's current generation.
    #[serde(default)]
    pub expected_branch_generation: Option<u64>,
    /// Zero or more sequential steps appended atomically to the branch Merkle chain.
    #[serde(default)]
    pub steps: Vec<StepInput>,
    /// Tool effect intents, updates, completions, or failures recorded atomically.
    #[serde(default)]
    pub tool_effects: Vec<ToolEffectRecord>,
    /// Hybrid memory documents upserted into this branch's transactional BM25+HNSW index.
    #[serde(default)]
    pub memory_upserts: Vec<MemoryUpsert>,
    /// Hybrid memory document IDs deleted from this branch's BM25+HNSW index.
    #[serde(default)]
    pub memory_deletes: Vec<MemoryId>,
    /// Structured agent state KV upserts committed atomically.
    #[serde(default)]
    pub kv_puts: BTreeMap<String, Value>,
    /// Structured agent state KV keys deleted atomically.
    #[serde(default)]
    pub kv_deletes: Vec<String>,
    /// Transactional outbox events committed atomically with this frame.
    #[serde(default)]
    pub outbox_events: Vec<OutboxEventInput>,
}

/// Receipt returned after committing (or idempotently replaying) an [`ExecutionFrame`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameCommitReceipt {
    pub session_id: SessionId,
    pub branch: BranchName,
    pub command_id: Option<CommandId>,
    pub branch_generation: u64,
    pub first_ordinal: Option<u64>,
    pub last_ordinal: Option<u64>,
    pub step_ids: Vec<StepId>,
    pub steps_appended: usize,
    pub tool_effects_recorded: usize,
    pub memories_upserted: usize,
    pub memories_deleted: usize,
    pub kv_keys_written: usize,
    pub outbox_events_recorded: usize,
    pub cursor: ContextCursor,
}

// ============================================================================
// Certified O(delta) Context Continuation
// ============================================================================

/// Cryptographically certified cursor pointing to a verified branch frontier.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContextCursor {
    pub session_id: SessionId,
    pub branch: BranchName,
    pub branch_generation: u64,
    pub certified_ordinal: u64,
    #[serde(with = "hex_bytes32")]
    pub chain_digest: [u8; 32],
    pub epoch_id: Uuid,
    pub total_steps: u64,
}

/// Result of `read_context_since`: either an O(delta) verified suffix or a full verified rebuild.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CertifiedContextDelta {
    pub steps: Vec<StepNode>,
    pub cursor: ContextCursor,
    /// `false` when the supplied cursor was cryptographically valid and only delta steps
    /// were scanned; `true` when no cursor was given or cursor invalidation triggered a full rebuild.
    pub full_rebuild: bool,
    /// Exact number of step records scanned from storage (O(delta) on valid continuation).
    pub steps_scanned: u64,
    /// Diagnostic explanation when `full_rebuild == true`.
    pub invalidation_reason: Option<String>,
}

// ============================================================================
// Crash Frontier Recovery
// ============================================================================

/// Explicit recovery disposition for tool calls left unresolved at crash time.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryDisposition {
    /// Tool execution was logged as `Intent` or `Running` prior to crash; external
    /// side-effect outcome is unknown and requires explicit reconciliation or retry.
    OutcomeUnknown,
}

/// Reusable completed tool output recovered from the durable frontier.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompletedToolReuse {
    pub call_id: String,
    pub tool_name: String,
    #[serde(with = "hex_bytes32")]
    pub args_hash: [u8; 32],
    pub output: Value,
    pub output_artifact_id: Option<ArtifactId>,
    pub idempotency_key: Option<String>,
}

/// Unresolved tool call requiring explicit reconciliation after a crash or interruption.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnresolvedToolCall {
    pub record: ToolEffectRecord,
    pub disposition: RecoveryDisposition,
}

/// Exact durable frontier recovery report produced after a crash or restart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrontierRecoveryReport {
    pub session_id: SessionId,
    pub branch: BranchName,
    pub branch_generation: u64,
    pub resume_cursor: ContextCursor,
    pub total_steps: u64,
    /// Completed steps safe to reuse directly without re-paying LLM tokens.
    pub reusable_steps: Vec<StepNode>,
    /// Steps in `Pending`, `Running`, `Interrupted`, or `Failed` state at the frontier.
    pub incomplete_steps: Vec<StepNode>,
    /// Completed tool outputs keyed by `call_id` for zero-rework replay.
    pub completed_tool_calls: BTreeMap<String, CompletedToolReuse>,
    /// Deterministically failed tool calls.
    pub failed_tool_calls: Vec<ToolEffectRecord>,
    /// Unresolved `Intent` / `Running` tool calls flagged `OutcomeUnknown`.
    pub unresolved_tool_calls: Vec<UnresolvedToolCall>,
    /// Most recent durable checkpoint on this branch, if any.
    pub latest_checkpoint: Option<CheckpointRecord>,
    /// Committed transactional outbox events present on this branch.
    pub outbox_events: Vec<OutboxEvent>,
}

// ============================================================================
// Branches, Structural Diff & 3-Way Semantic Merge
// ============================================================================

/// Public metadata describing a writable COW branch within a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionBranchInfo {
    pub session_id: SessionId,
    pub branch: BranchName,
    pub generation: u64,
    pub parent_branch: Option<BranchName>,
    pub root_block_id: Option<String>,
    pub step_count: u64,
    pub last_ordinal: Option<u64>,
    pub metadata: Value,
    pub created_seq: u64,
    pub updated_seq: u64,
}

/// Underlying COW B+Tree diff telemetry proving O(1) subtree skipping.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BranchDiffStats {
    pub pages_visited: u64,
    pub subtrees_skipped: u64,
    pub added: u64,
    pub removed: u64,
    pub modified: u64,
}

impl From<DiffStats> for BranchDiffStats {
    fn from(s: DiffStats) -> Self {
        Self {
            pages_visited: s.blocks_read,
            subtrees_skipped: s.subtrees_skipped,
            added: s.added,
            removed: s.removed,
            modified: s.modified,
        }
    }
}

/// Before/after structured KV modification captured by `diff_branches`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KvModification {
    pub old_value: Value,
    pub new_value: Value,
}

/// Structured semantic diff between two branches of a session, paired with COW B+Tree telemetry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BranchDiffReport {
    pub session_id: SessionId,
    pub base_branch: BranchName,
    pub target_branch: BranchName,
    pub steps_added: Vec<StepNode>,
    pub steps_removed: Vec<StepNode>,
    pub steps_modified: Vec<StepNode>,
    pub memories_added: Vec<MemoryRecord>,
    pub memories_removed: Vec<MemoryId>,
    pub memories_modified: Vec<MemoryRecord>,
    pub kv_added: BTreeMap<String, Value>,
    pub kv_removed: Vec<String>,
    pub kv_modified: BTreeMap<String, KvModification>,
    pub diff_stats: BranchDiffStats,
}

/// Domain category of a 3-way branch merge conflict.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictDomain {
    Kv,
    Memory,
    ToolEffect,
}

/// Exact conflict encountered during 3-way branch merge.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BranchMergeConflict {
    pub domain: ConflictDomain,
    pub key: String,
    pub base_value: Option<Value>,
    pub src_value: Option<Value>,
    pub dst_value: Option<Value>,
}

/// Outcome of a 3-way structural + semantic branch merge (`merge_branch`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BranchMergeReport {
    pub session_id: SessionId,
    pub src_branch: BranchName,
    pub dst_branch: BranchName,
    pub merged: bool,
    pub fast_forward: bool,
    pub policy: ConflictPolicy,
    pub dst_generation: u64,
    pub steps_merged: usize,
    pub memories_merged: usize,
    pub kv_keys_merged: usize,
    pub tool_effects_merged: usize,
    pub conflicts: Vec<BranchMergeConflict>,
    pub diff_stats: BranchDiffStats,
}

// ============================================================================
// Durable Workflow / LangGraph Checkpoints & Time-Travel
// ============================================================================

/// Input payload for creating a durable point-in-time checkpoint on a branch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CheckpointInput {
    /// Optional explicit checkpoint ID (auto-generated UUIDv4 if omitted).
    #[serde(default)]
    pub checkpoint_id: Option<CheckpointId>,
    /// Optional explicit parent checkpoint ID (auto-links to branch's previous checkpoint if omitted).
    #[serde(default)]
    pub parent_checkpoint_id: Option<CheckpointId>,
    /// Workflow/subgraph namespace (e.g. LangGraph checkpoint namespace).
    #[serde(default)]
    pub namespace: String,
    /// Arbitrary durable graph/channel state payload.
    #[serde(default)]
    pub state: Value,
    /// Arbitrary checkpoint metadata.
    #[serde(default)]
    pub metadata: Value,
}

/// Persisted checkpoint pinned in O(1) via `tofu-engine`'s snapshot pin mechanism.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub checkpoint_id: CheckpointId,
    pub session_id: SessionId,
    pub branch: BranchName,
    pub parent_checkpoint_id: Option<CheckpointId>,
    pub namespace: String,
    pub step_ordinal: Option<u64>,
    pub branch_generation: u64,
    pub snapshot_pin_id: String,
    pub state: Value,
    pub metadata: Value,
    pub created_at_ms: u64,
}

// ============================================================================
// Real-Time Commit Broadcast Events (SSE)
// ============================================================================

/// Typed event emitted on `HarnessDb::subscribe_commits()` after every durable frame commit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommitEvent {
    pub scope: Scope,
    pub session_id: SessionId,
    pub branch: BranchName,
    pub branch_generation: u64,
    pub first_ordinal: Option<u64>,
    pub last_ordinal: Option<u64>,
    pub step_count: usize,
    pub command_id: Option<CommandId>,
    pub timestamp_ms: u64,
}

// ============================================================================
// Deterministic Canonical JSON & Merkle Step Hashing
// ============================================================================

/// Encodes any [`serde_json::Value`] deterministically with sorted object keys.
pub fn canonical_json_bytes(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical_json(value, &mut out);
    out
}

fn write_canonical_json(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_vec(s) {
                out.extend_from_slice(&encoded);
            }
        }
        Value::Array(arr) => {
            out.push(b'[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            out.push(b'{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                if let Ok(encoded) = serde_json::to_vec(key) {
                    out.extend_from_slice(&encoded);
                }
                out.push(b':');
                if let Some(val) = map.get(key) {
                    write_canonical_json(val, out);
                }
            }
            out.push(b'}');
        }
    }
}

/// Computes `BLAKE3(canonical_json(value))` for deterministic argument/payload digests.
pub fn hash_json_value(value: &Value) -> [u8; 32] {
    let canonical = canonical_json_bytes(value);
    *blake3::hash(&canonical).as_bytes()
}

fn update_len_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

/// Computes the tamper-evident BLAKE3 `content_hash` for a [`StepNode`] bound to `parent_hash`.
#[allow(clippy::too_many_arguments)]
pub fn compute_step_content_hash(
    step_id: &str,
    session_id: &str,
    branch: &str,
    ordinal: u64,
    parent_step_id: Option<&str>,
    role: StepRole,
    content: &str,
    structured_payload: Option<&Value>,
    tool_calls: &[ToolCallRecord],
    artifacts: &[ArtifactRef],
    token_usage: &TokenUsage,
    status: StepStatus,
    created_at_ms: u64,
    parent_content_hash: &[u8; 32],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(STEP_CONTENT_DOMAIN);
    h.update(parent_content_hash);
    update_len_prefixed(&mut h, step_id.as_bytes());
    update_len_prefixed(&mut h, session_id.as_bytes());
    update_len_prefixed(&mut h, branch.as_bytes());
    h.update(&ordinal.to_be_bytes());
    match parent_step_id {
        Some(p) => {
            h.update(&[1]);
            update_len_prefixed(&mut h, p.as_bytes());
        }
        None => {
            h.update(&[0]);
        }
    }
    h.update(&[role.tag_byte()]);
    update_len_prefixed(&mut h, content.as_bytes());
    match structured_payload {
        Some(v) => {
            h.update(&[1]);
            let bytes = canonical_json_bytes(v);
            update_len_prefixed(&mut h, &bytes);
        }
        None => {
            h.update(&[0]);
        }
    }
    h.update(&(tool_calls.len() as u64).to_be_bytes());
    for tc in tool_calls {
        update_len_prefixed(&mut h, tc.call_id.as_bytes());
        update_len_prefixed(&mut h, tc.tool_name.as_bytes());
        h.update(&tc.args_hash);
        let arg_bytes = canonical_json_bytes(&tc.arguments);
        update_len_prefixed(&mut h, &arg_bytes);
    }
    h.update(&(artifacts.len() as u64).to_be_bytes());
    for art in artifacts {
        update_len_prefixed(&mut h, art.artifact_id.as_bytes());
        update_len_prefixed(&mut h, art.blob_id.as_bytes());
        update_len_prefixed(&mut h, art.mime_type.as_bytes());
        h.update(&art.byte_len.to_be_bytes());
        update_len_prefixed(&mut h, art.sha256_hex.as_bytes());
    }
    h.update(&token_usage.input_tokens.to_be_bytes());
    h.update(&token_usage.output_tokens.to_be_bytes());
    h.update(&token_usage.cached_tokens.to_be_bytes());
    h.update(&token_usage.cost_micro_usd.to_be_bytes());
    h.update(&[status.tag_byte()]);
    h.update(&created_at_ms.to_be_bytes());
    *h.finalize().as_bytes()
}

/// Computes the running Merkle `chain_digest` chaining `prev_chain_digest` with `content_hash`.
#[inline]
pub fn compute_chain_digest(prev_chain_digest: &[u8; 32], content_hash: &[u8; 32]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(STEP_CHAIN_DOMAIN);
    h.update(prev_chain_digest);
    h.update(content_hash);
    *h.finalize().as_bytes()
}

/// Recomputes `content_hash` for an existing [`StepNode`] given its predecessor's `content_hash`.
pub fn recompute_step_node_content_hash(
    step: &StepNode,
    parent_content_hash: &[u8; 32],
) -> [u8; 32] {
    compute_step_content_hash(
        &step.step_id,
        &step.session_id,
        &step.branch,
        step.ordinal,
        step.parent_step_id.as_deref(),
        step.role,
        &step.content,
        step.structured_payload.as_ref(),
        &step.tool_calls,
        &step.artifacts,
        &step.token_usage,
        step.status,
        step.created_at_ms,
        parent_content_hash,
    )
}

/// Deterministically computes the canonical request digest for an [`ExecutionFrame`]
/// (used for idempotency checks when `frame.request_digest` is omitted).
pub fn compute_frame_request_digest(frame: &ExecutionFrame) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(FRAME_DIGEST_DOMAIN);
    // Serialize the deterministic semantic payload fields via canonical JSON.
    let payload = serde_json::json!({
        "steps": &frame.steps,
        "tool_effects": &frame.tool_effects,
        "memory_upserts": &frame.memory_upserts,
        "memory_deletes": &frame.memory_deletes,
        "kv_puts": &frame.kv_puts,
        "kv_deletes": &frame.kv_deletes,
        "outbox_events": &frame.outbox_events,
    });
    let canonical = canonical_json_bytes(&payload);
    h.update(&canonical);
    *h.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_json_and_hex_bytes32_roundtrip() {
        let a = json!({"b": 1, "a": {"z": true, "m": [3, 2, 1]}});
        let b = json!({"a": {"m": [3, 2, 1], "z": true}, "b": 1});
        assert_eq!(canonical_json_bytes(&a), canonical_json_bytes(&b));
        assert_eq!(hash_json_value(&a), hash_json_value(&b));

        let cursor = ContextCursor {
            session_id: "s1".into(),
            branch: "main".into(),
            branch_generation: 3,
            certified_ordinal: 42,
            chain_digest: [0xAB; 32],
            epoch_id: Uuid::new_v4(),
            total_steps: 43,
        };
        let encoded = serde_json::to_string(&cursor).unwrap();
        assert!(encoded.contains(&"ab".repeat(32)));
        let decoded: ContextCursor = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, cursor);
    }
}
