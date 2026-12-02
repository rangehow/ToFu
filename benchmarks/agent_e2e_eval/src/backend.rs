//! Pluggable `AgentStorageBackend` trait and backend-agnostic agent harness types.
//!
//! ## Responsibility
//! Defines the exact storage contract shared by `TofuHarnessBackend`,
//! `SqliteWalBackend`, and `JsonlFileBackend` so `AgentOrchestrator<B>` runs
//! byte-for-byte identical orchestration logic across all three backends under
//! matched `Durability::Strict` durability.
//!
//! ## Invariants
//! - Every method takes an explicit multi-tenant [`Scope`] (`tenant_id`, `owner_id`).
//! - Implementations MUST be `Send + Sync` so parallel Tree-of-Thought branch
//!   exploration workers can run concurrently over the exact same trait surface.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tofu_harness_db::{ContextCursor, Scope};

use crate::EvalResult;

/// Logical role of an agent execution step.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStepRole {
    System,
    User,
    Assistant,
    Tool,
}

impl AgentStepRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// Execution lifecycle status of a step.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStepStatus {
    Running,
    Completed,
    Failed,
}

impl AgentStepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

/// Token usage & micro-USD cost attached to an agent step.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_micro_usd: u64,
}

/// Tool call metadata recorded alongside an agent step.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentToolCall {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: Value,
}

/// Lifecycle state of a durable tool side-effect receipt.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentToolEffectState {
    Intent,
    Completed { output: Value },
    Failed { error: String },
}

/// Durable tool side-effect ledger entry.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentToolEffect {
    pub call_id: String,
    pub tool_name: String,
    pub args_hash: [u8; 32],
    pub state: AgentToolEffectState,
    pub idempotency_key: Option<String>,
}

/// Step input submitted inside an atomic [`AgentFrameInput`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentStepInput {
    pub step_id: String,
    pub role: AgentStepRole,
    pub content: String,
    pub tool_calls: Vec<AgentToolCall>,
    pub token_usage: AgentTokenUsage,
    pub status: AgentStepStatus,
}

/// Verified step returned by context assembly.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentStepRecord {
    pub step_id: String,
    pub ordinal: u64,
    pub role: AgentStepRole,
    pub content: String,
    pub status: AgentStepStatus,
}

/// Branch-isolated memory document with lexical text and optional dense embedding.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentMemoryDoc {
    pub id: String,
    pub namespace: String,
    pub text: String,
    pub embedding: Option<Vec<f32>>,
    pub metadata: Value,
    pub created_at_ms: u64,
}

/// Hybrid memory search query (lexical BM25/FTS + optional dense vector + top-k).
#[derive(Clone, Debug)]
pub struct AgentMemoryQuery {
    pub text: Option<String>,
    pub embedding: Option<Vec<f32>>,
    pub top_k: usize,
}

/// Hybrid search result hit returned by a backend.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentMemoryHit {
    pub doc_id: String,
    pub score: f64,
}

/// Atomic execution frame submitted to any [`AgentStorageBackend`].
#[derive(Clone, Debug, Default)]
pub struct AgentFrameInput {
    pub command_id: Option<String>,
    pub steps: Vec<AgentStepInput>,
    pub tool_effects: Vec<AgentToolEffect>,
    pub memory_upserts: Vec<AgentMemoryDoc>,
    pub kv_puts: BTreeMap<String, Value>,
}

/// Opaque backend cursor enabling certified O(delta) continuation where supported.
#[derive(Clone, Debug)]
pub enum AgentCursor {
    /// Cryptographically certified `tofu-harness-db` Merkle cursor.
    Tofu(ContextCursor),
    /// Standard ordinal + chain-digest cursor for SQLite / JSONL baselines.
    Generic {
        branch: String,
        last_ordinal: u64,
        chain_digest: [u8; 32],
        total_steps: u64,
    },
}

/// Durable receipt returned by [`AgentStorageBackend::commit_frame`].
#[derive(Clone, Debug)]
pub struct AgentCommitReceipt {
    pub steps_appended: usize,
    pub last_ordinal: Option<u64>,
    pub cursor: AgentCursor,
}

/// Result of cryptographically verified context assembly.
#[derive(Clone, Debug)]
pub struct AgentContextDelta {
    pub steps: Vec<AgentStepRecord>,
    pub cursor: AgentCursor,
    pub full_rebuild: bool,
    pub steps_scanned: u64,
    pub total_steps: u64,
}

/// Structured branch diff result with logical work counters.
#[derive(Clone, Debug, Default)]
pub struct AgentBranchDiff {
    /// Count of steps present in `target_branch` after diverging from `base_branch`.
    pub steps_diverged: usize,
    /// Count of memories added in `target_branch` relative to `base_branch`.
    pub memories_added: usize,
    /// Count of KV entries added/modified in `target_branch` relative to `base_branch`.
    pub kv_changed: usize,
    /// COW B+Tree pages visited (`tofu-harness-db`), or `0` for non-COW engines.
    pub pages_visited: u64,
    /// COW B+Tree subtrees skipped in O(1) (`tofu-harness-db`), or `0` for non-COW engines.
    pub subtrees_skipped: u64,
    /// Total rows/lines/pages scanned to compute the diff.
    pub records_scanned: u64,
}

/// Structured result of merging a winning candidate branch back into `main`.
#[derive(Clone, Debug, Default)]
pub struct AgentMergeOutcome {
    pub merged: bool,
    pub steps_merged: usize,
    pub memories_merged: usize,
    pub kv_keys_merged: usize,
}

/// Pluggable storage engine interface executed identically by `AgentOrchestrator<B>`.
pub trait AgentStorageBackend: Send + Sync {
    /// Stable human-readable identifier for reports and JSON telemetry.
    fn backend_name(&self) -> &'static str;

    /// Exact total on-disk footprint (bytes) of all storage files currently owned by this store.
    fn disk_footprint_bytes(&self) -> u64;

    /// Creates a session under explicit multi-tenant `scope` with default `"main"` branch.
    fn create_session(&self, scope: &Scope, session_id: &str, title: &str) -> EvalResult<()>;

    /// Forks a new writable isolated branch `new_branch` from `from_branch`.
    fn fork_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        from_branch: &str,
        new_branch: &str,
    ) -> EvalResult<()>;

    /// Atomically commits an execution frame under `Durability::Strict`.
    fn commit_frame(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        frame: AgentFrameInput,
    ) -> EvalResult<AgentCommitReceipt>;

    /// Reads cryptographically verified context since `cursor` (or full history when `None`).
    fn read_context_since(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        cursor: Option<&AgentCursor>,
    ) -> EvalResult<AgentContextDelta>;

    /// Executes a branch-isolated hybrid (lexical + vector + RRF) memory recall query.
    fn search_memory(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        query: &AgentMemoryQuery,
    ) -> EvalResult<Vec<AgentMemoryHit>>;

    /// Reads a structured KV key from `branch`.
    fn get_kv(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        key: &str,
    ) -> EvalResult<Option<Value>>;

    /// Computes a structural diff between `base_branch` and `target_branch`.
    fn diff_branches(
        &self,
        scope: &Scope,
        session_id: &str,
        base_branch: &str,
        target_branch: &str,
    ) -> EvalResult<AgentBranchDiff>;

    /// Merges `src_branch` back into `dst_branch` atomically under `Durability::Strict`.
    fn merge_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        src_branch: &str,
        dst_branch: &str,
    ) -> EvalResult<AgentMergeOutcome>;
}
