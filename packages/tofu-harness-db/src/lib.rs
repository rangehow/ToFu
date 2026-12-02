//! `tofu-harness-db` — Standalone pure-Rust Agent Harness Database.
//!
//! ## Architecture & Pillars
//! Composes [`tofu_engine`] (content-addressed COW B+Tree, hash-chained WAL,
//! deduplicated chunked blobs, AES-256-GCM at-rest encryption, O(1) writable
//! branches, Shadow-VFS verify/salvage) with [`tofu_harness_index`] (transactional
//! Okapi BM25 + pure-Rust HNSW dense vector ANN + Reciprocal Rank Fusion) into
//! a single zero-C-SQLite embedded/server database purpose-built for AI agents:
//!
//! 1. **O(1) Writable COW Branches & 3-Way Semantic Merge**: fork sessions into
//!    hundreds of parallel exploration branches in O(1), structurally diff with
//!    O(1) subtree skipping, and 3-way merge steps, KV, tool effects, AND
//!    hybrid BM25+HNSW memories cleanly.
//! 2. **Atomic Execution Frames with Idempotent Receipts**: commit steps, tool
//!    intents/completions, hybrid memory mutations, structured KV, and outbox
//!    events in ONE ACID WAL transaction with CAS anti-ABA generation fencing.
//! 3. **Certified O(delta) Context Continuation**: cryptographically verify
//!    branch history via BLAKE3 Merkle chains and read strictly `ordinal > cursor`
//!    with zero prefix scans — failing safely to verified full rebuild on
//!    compaction, tampering, or branch switches.
//! 4. **Zero-Rework Crash Frontier Recovery**: reconstruct exact completed tool
//!    outputs and reusable steps while flagging unresolved `Intent`/`Running`
//!    tool calls as `OutcomeUnknown` for explicit reconciliation.
//! 5. **Unified Branch-Isolated Hybrid Memory & Time-Travel Checkpoints**:
//!    transactional BM25 + HNSW + RRF search isolated per branch, plus O(1)
//!    historical `time_travel_fork` from any durable workflow checkpoint.
//!
//! ## Safety & Multi-Tenant Invariants
//! - `#![deny(unsafe_code)]` across all core storage, indexing, domain, server,
//!   and CLI code (`#[allow(unsafe_code)]` is isolated strictly to [`ffi`] and
//!   the two mandatory `rusqlite::vtab` trait declarations inside [`sql`]).
//! - Explicit multi-tenant [`Scope`] (`tenant_id`, `owner_id`) on EVERY API.
//! - Zero hardware-based work caps and zero hidden env-var tuning knobs.
//! - The Analytical SQL Engine (`sql` feature) is enabled by default; ultra-minimal
//!   zero-C pure-Rust builds remain available via `--no-default-features`.

#![deny(unsafe_code)]

pub mod db;
pub mod error;
pub mod ffi;
pub mod kv_adapter;
pub mod model;
pub mod server;
#[cfg(feature = "sql")]
pub mod sql;

// Core re-exports for ergonomic single-crate embedding.
pub use db::{
    session_branch_key, HarnessConfig, HarnessDb, DEFAULT_EVENT_CHANNEL_CAPACITY,
    DEFAULT_SESSION_BRANCH,
};
pub use error::{HarnessError, Result};
pub use kv_adapter::{ReadSnapshotKv, WriteTxKv};
pub use model::{
    canonical_json_bytes, compute_chain_digest, compute_frame_request_digest,
    compute_step_content_hash, hash_json_value, now_ms, recompute_step_node_content_hash,
    ArtifactId, ArtifactRef, BranchDiffReport, BranchDiffStats, BranchMergeConflict,
    BranchMergeReport, BranchName, CertifiedContextDelta, CheckpointId, CheckpointInput,
    CheckpointRecord, CommandId, CommitEvent, CompletedToolReuse, ConflictDomain, ContextCursor,
    CreateSessionRequest, ExecutionFrame, FrameCommitReceipt, FrontierRecoveryReport,
    KvModification, MemoryId, MemoryRecord, MemoryUpsert, OutboxEvent, OutboxEventInput,
    RecoveryDisposition, Session, SessionBranchInfo, SessionId, StepId, StepInput, StepNode,
    StepRole, StepStatus, TokenUsage, ToolCallRecord, ToolEffectRecord, ToolEffectState,
    UnresolvedToolCall, ZERO_DIGEST,
};
pub use server::{serve_until_ctrl_c, start_server, RunningServer, ServerConfig};
#[cfg(feature = "sql")]
pub use sql::{SqlQueryResult, SqlScanStats};

// Re-export key storage & hybrid-index primitives so callers only need `tofu-harness-db`.
pub use tofu_engine::{
    BackupReport, CheckpointReport, CloudPullReport, CloudPushReport, ConflictPolicy, Durability,
    EncryptionKey, GcReport, HydrationFilter, LocalObjectStore, MaintenanceStats,
    MemoryObjectStore, ObjectStore, PackReport, RestoreReport, SalvageReport, Scope, VerifyReport,
    WAL_ROTATION_BYTES,
};
#[cfg(feature = "s3")]
pub use tofu_engine::{S3Config, S3ObjectStore};
pub use tofu_harness_index::{
    DistanceMetric, HybridHit, HybridQuery, HybridReadCache, TemporalBoost, VectorQuantization,
    DEFAULT_RRF_K,
};
