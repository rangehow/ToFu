//! Pure-Rust PyO3 native extension (`tofu_harness_db._native`) over [`tofu_harness_db::HarnessDb`].
//!
//! ## Responsibility
//! Exposes the full multi-tenant `HarnessDb` storage, O(1) COW branching,
//! atomic execution frame, certified O(delta) context continuation, crash
//! frontier recovery, transactional BM25+HNSW hybrid memory, time-travel
//! checkpoints, raw-bytes deduplicated artifacts, and operational maintenance
//! surface directly into CPython (ABI3 >= 3.10) with **zero subprocess or HTTP
//! overhead**.
//!
//! ## Safety & Concurrency Invariants
//! - `#![forbid(unsafe_code)]`: 100% safe pure Rust.
//! - **GIL Release on ALL I/O**: every blocking database operation detaches
//!   from the Python GIL via `py.detach(...)` so `asyncio.to_thread(...)` and
//!   multi-threaded Python agent loops achieve true concurrent native execution.
//! - **Explicit Multi-Tenant Scope**: every data-plane operation takes explicit
//!   `(tenant_id, owner_id)` identifiers mapped directly to `tofu_engine::Scope`;
//!   there are zero single-user globals baked into this extension.
//! - **Deterministic Handle Lifecycle**: `NativeHarnessDb` stores an
//!   `RwLock<Option<Arc<HarnessDb>>>` so `.close()` deterministically drops the
//!   underlying handle and releases OS store locks without waiting for CPython GC.
//! - **Zero Panics on Untrusted Input**: malformed JSON, invalid hex keys,
//!   unknown durability/conflict policies, or closed handles always return typed
//!   Python exceptions (`HarnessDbError`, `BranchConflictError`, `NotFoundError`,
//!   `IdempotencyConflictError`).

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use pyo3::create_exception;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use serde::Deserialize;
use serde_json::Value;
use tofu_engine::EngineError;
use tofu_harness_db::{
    hash_json_value, CheckpointInput, ConflictPolicy, ContextCursor, CreateSessionRequest,
    Durability, EncryptionKey, ExecutionFrame, HarnessConfig, HarnessDb, HarnessError,
    HybridQuery, HydrationFilter, LocalObjectStore, MemoryUpsert, Scope, TemporalBoost,
    VectorQuantization, DEFAULT_RRF_K, DEFAULT_SESSION_BRANCH,
};

// ============================================================================
// Typed Python Exception Hierarchy
// ============================================================================

create_exception!(
    _native,
    HarnessDbError,
    PyException,
    "Base exception for all tofu-harness-db native errors."
);
create_exception!(
    _native,
    BranchConflictError,
    HarnessDbError,
    "Raised on branch/session existence conflicts, CAS generation mismatches, OCC conflicts, or store locks."
);
create_exception!(
    _native,
    NotFoundError,
    HarnessDbError,
    "Raised when a requested session, branch, step, checkpoint, or artifact does not exist."
);
create_exception!(
    _native,
    IdempotencyConflictError,
    HarnessDbError,
    "Raised when a command_id is replayed with a mismatched request digest."
);
create_exception!(
    _native,
    SqlAuthorizerDeniedError,
    HarnessDbError,
    "Raised when a read-only SQL query attempts a disallowed DDL/DML/PRAGMA/ATTACH action."
);

fn harness_err_to_py(err: HarnessError) -> PyErr {
    let msg = format!("[{}] {err}", err.error_code());
    match err {
        HarnessError::IdempotencyConflict { .. } => IdempotencyConflictError::new_err(msg),
        HarnessError::SqlAuthorizerDenied(_) => SqlAuthorizerDeniedError::new_err(msg),
        HarnessError::SessionNotFound { .. }
        | HarnessError::BranchNotFound { .. }
        | HarnessError::StepNotFound { .. }
        | HarnessError::CheckpointNotFound { .. }
        | HarnessError::ArtifactNotFound { .. } => NotFoundError::new_err(msg),
        HarnessError::GenerationMismatch { .. }
        | HarnessError::SessionAlreadyExists { .. }
        | HarnessError::BranchAlreadyExists { .. } => BranchConflictError::new_err(msg),
        HarnessError::Engine(ref eng) => match eng {
            EngineError::BranchNotFound { .. }
            | EngineError::SnapshotPinNotFound { .. }
            | EngineError::BlobNotFound { .. } => NotFoundError::new_err(msg),
            EngineError::BranchAlreadyExists { .. }
            | EngineError::SnapshotPinAlreadyExists { .. }
            | EngineError::OccConflict { .. }
            | EngineError::GenerationMismatch { .. }
            | EngineError::StoreLocked(_)
            | EngineError::Conflict(_) => BranchConflictError::new_err(msg),
            _ => HarnessDbError::new_err(msg),
        },
        _ => HarnessDbError::new_err(msg),
    }
}

fn json_err_to_py(context: &str, err: serde_json::Error) -> PyErr {
    HarnessDbError::new_err(format!("[invalid_json] {context}: {err}"))
}

fn parse_scope(tenant_id: &str, owner_id: &str) -> PyResult<Scope> {
    Scope::new(tenant_id, owner_id)
        .map_err(HarnessError::Engine)
        .map_err(harness_err_to_py)
}

fn parse_durability(raw: &str) -> PyResult<Durability> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "strict" => Ok(Durability::Strict),
        "normal" => Ok(Durability::Normal),
        other => Err(HarnessDbError::new_err(format!(
            "[invalid_argument] unsupported durability '{other}' (expected 'strict' or 'normal')"
        ))),
    }
}

fn parse_quantization(raw: &str) -> PyResult<VectorQuantization> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "sq8" => Ok(VectorQuantization::Sq8),
        "fp32" => Ok(VectorQuantization::Fp32),
        other => Err(HarnessDbError::new_err(format!(
            "[invalid_argument] unsupported quantization '{other}' (expected 'sq8' or 'fp32')"
        ))),
    }
}

fn parse_conflict_policy(raw: &str) -> PyResult<ConflictPolicy> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "abort" | "abort_on_conflict" | "abortonconflict" => Ok(ConflictPolicy::AbortOnConflict),
        "source" | "source_wins" | "sourcewins" | "src_wins" => Ok(ConflictPolicy::SourceWins),
        "destination" | "destination_wins" | "destinationwins" | "dest_wins" | "dst_wins" => {
            Ok(ConflictPolicy::DestinationWins)
        }
        other => Err(HarnessDbError::new_err(format!(
            "[invalid_argument] unsupported merge policy '{other}' (expected 'abort', 'source_wins', or 'destination_wins')"
        ))),
    }
}

fn parse_optional_key(key_hex: Option<&str>) -> PyResult<Option<EncryptionKey>> {
    let Some(hex_str) = key_hex else {
        return Ok(None);
    };
    let trimmed = hex_str.trim();
    let decoded = hex::decode(trimmed).map_err(|e| {
        HarnessDbError::new_err(format!(
            "[invalid_argument] encryption_key_hex must be valid 64-char hex: {e}"
        ))
    })?;
    if decoded.len() != 32 {
        return Err(HarnessDbError::new_err(format!(
            "[invalid_argument] encryption_key_hex must decode to 32 bytes, got {}",
            decoded.len()
        )));
    }
    let mut key_bytes = [0u8; 32];
    key_bytes.copy_from_slice(&decoded);
    Ok(Some(EncryptionKey::from_bytes(key_bytes)))
}

fn encode_json<T: serde::Serialize>(value: &T) -> PyResult<String> {
    serde_json::to_string(value)
        .map_err(|e| HarnessDbError::new_err(format!("[serialize_error] {e}")))
}

/// Permissive serde input for `HybridQuery` so Python callers may omit optional fields.
#[derive(Deserialize)]
struct HybridQueryInput {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    embedding: Option<Vec<f32>>,
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    metadata_eq: BTreeMap<String, Value>,
    #[serde(default = "default_query_limit")]
    limit: usize,
    #[serde(default = "default_rrf_k")]
    rrf_k: f32,
    #[serde(default)]
    temporal_boost: Option<TemporalBoost>,
}

fn default_query_limit() -> usize {
    10
}

fn default_rrf_k() -> f32 {
    DEFAULT_RRF_K
}

impl From<HybridQueryInput> for HybridQuery {
    fn from(input: HybridQueryInput) -> Self {
        Self {
            text: input.text,
            embedding: input.embedding,
            namespace: input.namespace,
            metadata_eq: input.metadata_eq,
            limit: input.limit,
            rrf_k: input.rrf_k,
            temporal_boost: input.temporal_boost,
        }
    }
}

// ============================================================================
// NativeHarnessDb PyO3 Class
// ============================================================================

/// Thread-safe native handle to an embedded pure-Rust [`HarnessDb`].
#[pyclass(module = "tofu_harness_db._native")]
pub struct NativeHarnessDb {
    inner: RwLock<Option<Arc<HarnessDb>>>,
}

impl NativeHarnessDb {
    fn db_handle(&self) -> PyResult<Arc<HarnessDb>> {
        let guard = self.inner.read().map_err(|_| {
            HarnessDbError::new_err("[internal_error] database handle lock poisoned")
        })?;
        guard
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| HarnessDbError::new_err("[closed] HarnessDb handle is closed"))
    }
}

#[pymethods]
impl NativeHarnessDb {
    /// Opens or initializes a `HarnessDb` store at `path`.
    #[staticmethod]
    #[pyo3(signature = (path, durability="strict", encryption_key_hex=None, auto_maintenance=false, quantization="sq8"))]
    fn open(
        py: Python<'_>,
        path: String,
        durability: &str,
        encryption_key_hex: Option<String>,
        auto_maintenance: bool,
        quantization: &str,
    ) -> PyResult<Self> {
        let dur = parse_durability(durability)?;
        let key = parse_optional_key(encryption_key_hex.as_deref())?;
        let vector_quantization = parse_quantization(quantization)?;
        let cfg = HarnessConfig {
            durability: dur,
            encryption_key: key,
            auto_maintenance,
            vector_quantization,
            ..HarnessConfig::default()
        };
        let db = py
            .detach(move || HarnessDb::open(&path, cfg))
            .map_err(harness_err_to_py)?;
        Ok(Self {
            inner: RwLock::new(Some(Arc::new(db))),
        })
    }

    /// Deterministically closes this handle and releases underlying store locks.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let dropped = {
            let mut guard = self.inner.write().map_err(|_| {
                HarnessDbError::new_err("[internal_error] database handle lock poisoned")
            })?;
            guard.take()
        };
        if let Some(arc_db) = dropped {
            py.detach(move || drop(arc_db));
        }
        Ok(())
    }

    /// Returns `True` if `.close()` has already been called on this handle.
    #[getter]
    fn is_closed(&self) -> bool {
        self.inner.read().map(|g| g.is_none()).unwrap_or(true)
    }

    /// Returns the immutable UUID of the underlying storage engine store.
    fn store_uuid(&self) -> PyResult<String> {
        let db = self.db_handle()?;
        Ok(db.store_uuid().to_string())
    }

    /// Returns the current monotonic WAL sequence number.
    fn current_sequence(&self) -> PyResult<u64> {
        let db = self.db_handle()?;
        Ok(db.current_sequence())
    }

    /// Returns the store directory path as UTF-8.
    fn data_dir(&self) -> PyResult<String> {
        let db = self.db_handle()?;
        Ok(db.data_dir().to_string_lossy().into_owned())
    }

    // ------------------------------------------------------------------------
    // Sessions
    // ------------------------------------------------------------------------

    #[pyo3(signature = (tenant_id, owner_id, request_json="{}"))]
    fn create_session(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        request_json: &str,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let req: CreateSessionRequest = serde_json::from_str(request_json)
            .map_err(|e| json_err_to_py("create_session request", e))?;
        let session = py
            .detach(move || db.create_session(&scope, req))
            .map_err(harness_err_to_py)?;
        encode_json(&session)
    }

    fn get_session(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let session = py
            .detach(move || db.get_session(&scope, &session_id))
            .map_err(harness_err_to_py)?;
        encode_json(&session)
    }

    fn list_sessions(&self, py: Python<'_>, tenant_id: &str, owner_id: &str) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let sessions = py
            .detach(move || db.list_sessions(&scope))
            .map_err(harness_err_to_py)?;
        encode_json(&sessions)
    }

    fn delete_session(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
    ) -> PyResult<()> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        py.detach(move || db.delete_session(&scope, &session_id))
            .map_err(harness_err_to_py)
    }

    // ------------------------------------------------------------------------
    // O(1) COW Branches, Structural Diff & 3-Way Semantic Merge
    // ------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (tenant_id, owner_id, session_id, from_branch, new_branch, metadata_json="null"))]
    fn fork_branch(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        from_branch: String,
        new_branch: String,
        metadata_json: &str,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let metadata: Value = serde_json::from_str(metadata_json)
            .map_err(|e| json_err_to_py("fork_branch metadata", e))?;
        let info = py
            .detach(move || {
                db.fork_branch(&scope, &session_id, &from_branch, &new_branch, metadata)
            })
            .map_err(harness_err_to_py)?;
        encode_json(&info)
    }

    fn get_branch(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let info = py
            .detach(move || db.get_branch(&scope, &session_id, &branch))
            .map_err(harness_err_to_py)?;
        encode_json(&info)
    }

    fn list_branches(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let branches = py
            .detach(move || db.list_branches(&scope, &session_id))
            .map_err(harness_err_to_py)?;
        encode_json(&branches)
    }

    fn delete_branch(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        expected_generation: u64,
    ) -> PyResult<()> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        py.detach(move || db.delete_branch(&scope, &session_id, &branch, expected_generation))
            .map_err(harness_err_to_py)
    }

    fn diff_branches(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        base_branch: String,
        target_branch: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let report = py
            .detach(move || db.diff_branches(&scope, &session_id, &base_branch, &target_branch))
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (tenant_id, owner_id, session_id, src_branch, dst_branch, policy="abort"))]
    fn merge_branch(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        src_branch: String,
        dst_branch: String,
        policy: &str,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let conflict_policy = parse_conflict_policy(policy)?;
        let report = py
            .detach(move || {
                db.merge_branch(&scope, &session_id, &src_branch, &dst_branch, conflict_policy)
            })
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    // ------------------------------------------------------------------------
    // Atomic Execution Frames, Steps, KV, Context Continuation & Recovery
    // ------------------------------------------------------------------------

    fn commit_frame(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        frame_json: &str,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let frame: ExecutionFrame = serde_json::from_str(frame_json)
            .map_err(|e| json_err_to_py("commit_frame payload", e))?;
        let receipt = py
            .detach(move || db.commit_frame(&scope, &session_id, &branch, frame))
            .map_err(harness_err_to_py)?;
        encode_json(&receipt)
    }

    fn get_step(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        step_id: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let step = py
            .detach(move || db.get_step(&scope, &session_id, &branch, &step_id))
            .map_err(harness_err_to_py)?;
        encode_json(&step)
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (tenant_id, owner_id, session_id, branch, from_ordinal=0, limit=None))]
    fn list_steps(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        from_ordinal: u64,
        limit: Option<usize>,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let steps = py
            .detach(move || db.list_steps(&scope, &session_id, &branch, from_ordinal, limit))
            .map_err(harness_err_to_py)?;
        encode_json(&steps)
    }

    fn get_kv(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        key: String,
    ) -> PyResult<Option<String>> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let val_opt = py
            .detach(move || db.get_kv(&scope, &session_id, &branch, &key))
            .map_err(harness_err_to_py)?;
        val_opt.map(|v| encode_json(&v)).transpose()
    }

    fn list_kv(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let map = py
            .detach(move || db.list_kv(&scope, &session_id, &branch))
            .map_err(harness_err_to_py)?;
        encode_json(&map)
    }

    #[pyo3(signature = (tenant_id, owner_id, session_id, branch, cursor_json=None))]
    fn read_context_since(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        cursor_json: Option<&str>,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let cursor: Option<ContextCursor> = match cursor_json {
            Some(raw) if !raw.trim().is_empty() && raw.trim() != "null" => {
                Some(serde_json::from_str(raw).map_err(|e| json_err_to_py("context cursor", e))?)
            }
            _ => None,
        };
        let delta = py
            .detach(move || db.read_context_since(&scope, &session_id, &branch, cursor))
            .map_err(harness_err_to_py)?;
        encode_json(&delta)
    }

    #[allow(clippy::too_many_arguments)]
    fn compact_history(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        up_to_ordinal: u64,
        summary_content: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let step = py
            .detach(move || {
                db.compact_history(&scope, &session_id, &branch, up_to_ordinal, summary_content)
            })
            .map_err(harness_err_to_py)?;
        encode_json(&step)
    }

    fn recover_frontier(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let report = py
            .detach(move || db.recover_frontier(&scope, &session_id, &branch))
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    // ------------------------------------------------------------------------
    // Unified Branch-Isolated Hybrid Memory (BM25 + HNSW Vector + RRF)
    // ------------------------------------------------------------------------

    fn upsert_memory(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        memory_json: &str,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let mem: MemoryUpsert = serde_json::from_str(memory_json)
            .map_err(|e| json_err_to_py("upsert_memory payload", e))?;
        let record = py
            .detach(move || db.upsert_memory(&scope, &session_id, &branch, mem))
            .map_err(harness_err_to_py)?;
        encode_json(&record)
    }

    fn delete_memory(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        memory_id: String,
    ) -> PyResult<bool> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        py.detach(move || db.delete_memory(&scope, &session_id, &branch, &memory_id))
            .map_err(harness_err_to_py)
    }

    fn search_memory(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        query_json: &str,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let query_in: HybridQueryInput = serde_json::from_str(query_json)
            .map_err(|e| json_err_to_py("search_memory query", e))?;
        let query: HybridQuery = query_in.into();
        let hits = py
            .detach(move || db.search_memory(&scope, &session_id, &branch, &query))
            .map_err(harness_err_to_py)?;
        encode_json(&hits)
    }

    // ------------------------------------------------------------------------
    // Durable Workflow / LangGraph Checkpoints & O(1) Time-Travel Fork
    // ------------------------------------------------------------------------

    #[pyo3(signature = (tenant_id, owner_id, session_id, branch, checkpoint_json="{}"))]
    fn put_checkpoint(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        checkpoint_json: &str,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let input: CheckpointInput = serde_json::from_str(checkpoint_json)
            .map_err(|e| json_err_to_py("put_checkpoint payload", e))?;
        let record = py
            .detach(move || db.put_checkpoint(&scope, &session_id, &branch, input))
            .map_err(harness_err_to_py)?;
        encode_json(&record)
    }

    #[pyo3(signature = (tenant_id, owner_id, session_id, branch, checkpoint_id=None))]
    fn get_checkpoint(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        checkpoint_id: Option<String>,
    ) -> PyResult<Option<String>> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let rec_opt = py
            .detach(move || {
                db.get_checkpoint(&scope, &session_id, &branch, checkpoint_id.as_deref())
            })
            .map_err(harness_err_to_py)?;
        rec_opt.map(|r| encode_json(&r)).transpose()
    }

    #[pyo3(signature = (tenant_id, owner_id, session_id, branch, limit=None))]
    fn list_checkpoints(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        branch: String,
        limit: Option<usize>,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let list = py
            .detach(move || db.list_checkpoints(&scope, &session_id, &branch, limit))
            .map_err(harness_err_to_py)?;
        encode_json(&list)
    }

    fn time_travel_fork(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        session_id: String,
        checkpoint_id: String,
        new_branch: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let info = py
            .detach(move || db.time_travel_fork(&scope, &session_id, &checkpoint_id, &new_branch))
            .map_err(harness_err_to_py)?;
        encode_json(&info)
    }

    // ------------------------------------------------------------------------
    // Deduplicated Content-Addressed Artifacts (Raw `bytes` Zero-Overhead!)
    // ------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (tenant_id, owner_id, data, mime_type="application/octet-stream", metadata_json="null"))]
    fn put_artifact(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        data: &[u8],
        mime_type: &str,
        metadata_json: &str,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let metadata: Value = serde_json::from_str(metadata_json)
            .map_err(|e| json_err_to_py("put_artifact metadata", e))?;
        let raw = data.to_vec();
        let mime_owned = mime_type.to_string();
        let art = py
            .detach(move || db.put_artifact(&scope, &raw, &mime_owned, metadata))
            .map_err(harness_err_to_py)?;
        encode_json(&art)
    }

    fn get_artifact(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        artifact_id: String,
    ) -> PyResult<Py<PyBytes>> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let bytes = py
            .detach(move || db.get_artifact(&scope, &artifact_id))
            .map_err(harness_err_to_py)?;
        Ok(PyBytes::new(py, &bytes).unbind())
    }

    fn get_artifact_ref(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        artifact_id: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let art = py
            .detach(move || db.get_artifact_ref(&scope, &artifact_id))
            .map_err(harness_err_to_py)?;
        encode_json(&art)
    }

    // ------------------------------------------------------------------------
    // Declarative Read-Only Analytical SQL
    // ------------------------------------------------------------------------

    #[pyo3(signature = (tenant_id, owner_id, sql, params_json="[]"))]
    fn query_sql(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        sql: String,
        params_json: &str,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let params: Vec<Value> = serde_json::from_str(params_json)
            .map_err(|e| json_err_to_py("query_sql params", e))?;
        let result = py
            .detach(move || db.query_sql(scope, &sql, &params))
            .map_err(harness_err_to_py)?;
        encode_json(&result)
    }

    // ------------------------------------------------------------------------
    // Cloud Object-Storage Synchronization & Auto-Maintenance Telemetry
    // ------------------------------------------------------------------------

    fn maintenance_stats(&self) -> PyResult<String> {
        let db = self.db_handle()?;
        encode_json(&db.maintenance_stats())
    }

    fn push_cloud_local(&self, py: Python<'_>, store_dir: String) -> PyResult<String> {
        let db = self.db_handle()?;
        let report = py
            .detach(move || -> tofu_harness_db::Result<_> {
                let store = LocalObjectStore::open(&store_dir)?;
                db.push_cloud(&store)
            })
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    #[staticmethod]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (local_dir, store_dir, durability="strict", encryption_key_hex=None, auto_maintenance=false, quantization="sq8", tenant_id=None, owner_id=None, session_id=None, branch=None))]
    fn hydrate_from_cloud_local(
        py: Python<'_>,
        local_dir: String,
        store_dir: String,
        durability: &str,
        encryption_key_hex: Option<String>,
        auto_maintenance: bool,
        quantization: &str,
        tenant_id: Option<String>,
        owner_id: Option<String>,
        session_id: Option<String>,
        branch: Option<String>,
    ) -> PyResult<(Self, String)> {
        let dur = parse_durability(durability)?;
        let key = parse_optional_key(encryption_key_hex.as_deref())?;
        let vector_quantization = parse_quantization(quantization)?;
        let cfg = HarnessConfig {
            durability: dur,
            encryption_key: key,
            auto_maintenance,
            vector_quantization,
            ..HarnessConfig::default()
        };

        let (db, report) = if let Some(sid) = session_id {
            let tenant = tenant_id.as_deref().unwrap_or("default");
            let owner = owner_id.as_deref().unwrap_or("local");
            let scope = parse_scope(tenant, owner)?;
            let target_branch = branch.unwrap_or_else(|| DEFAULT_SESSION_BRANCH.to_string());
            py.detach(move || -> tofu_harness_db::Result<_> {
                let store = LocalObjectStore::open(&store_dir)?;
                HarnessDb::hydrate_session_branch(
                    &local_dir,
                    &store,
                    cfg,
                    scope,
                    &sid,
                    &target_branch,
                )
            })
            .map_err(harness_err_to_py)?
        } else {
            if branch.is_some() {
                return Err(HarnessDbError::new_err(
                    "[invalid_argument] branch requires session_id for single-branch hydration",
                ));
            }
            py.detach(move || -> tofu_harness_db::Result<_> {
                let store = LocalObjectStore::open(&store_dir)?;
                HarnessDb::hydrate_from_cloud(&local_dir, &store, cfg, HydrationFilter::FullStore)
            })
            .map_err(harness_err_to_py)?
        };

        let report_json = encode_json(&report)?;
        Ok((
            Self {
                inner: RwLock::new(Some(Arc::new(db))),
            },
            report_json,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn pull_branch_from_cloud_local(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        owner_id: &str,
        store_dir: String,
        session_id: String,
        remote_branch: String,
        local_branch: String,
    ) -> PyResult<String> {
        let db = self.db_handle()?;
        let scope = parse_scope(tenant_id, owner_id)?;
        let report = py
            .detach(move || -> tofu_harness_db::Result<_> {
                let store = LocalObjectStore::open(&store_dir)?;
                db.pull_branch_from_cloud(
                    &store,
                    scope,
                    &session_id,
                    &remote_branch,
                    &local_branch,
                )
            })
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    // ------------------------------------------------------------------------
    // Operational Excellence (Sync, Checkpoint, Pack, GC, Backup/Restore, Verify)
    // ------------------------------------------------------------------------

    fn sync(&self, py: Python<'_>) -> PyResult<()> {
        let db = self.db_handle()?;
        py.detach(move || db.sync()).map_err(harness_err_to_py)
    }

    fn checkpoint_storage(&self, py: Python<'_>) -> PyResult<String> {
        let db = self.db_handle()?;
        let report = py
            .detach(move || db.checkpoint_storage())
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    fn pack_segments(&self, py: Python<'_>) -> PyResult<String> {
        let db = self.db_handle()?;
        let report = py
            .detach(move || db.pack_segments())
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    fn collect_garbage(&self, py: Python<'_>) -> PyResult<String> {
        let db = self.db_handle()?;
        let report = py
            .detach(move || db.collect_garbage())
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    fn backup_incremental(&self, py: Python<'_>, backup_dir: String) -> PyResult<String> {
        let db = self.db_handle()?;
        let report = py
            .detach(move || db.backup_incremental(&backup_dir))
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    #[staticmethod]
    #[pyo3(signature = (backup_dir, target_dir, encryption_key_hex=None))]
    fn restore_backup(
        py: Python<'_>,
        backup_dir: String,
        target_dir: String,
        encryption_key_hex: Option<String>,
    ) -> PyResult<String> {
        let key = parse_optional_key(encryption_key_hex.as_deref())?;
        let report = py
            .detach(move || HarnessDb::restore_backup(&backup_dir, &target_dir, key))
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    #[staticmethod]
    #[pyo3(signature = (data_dir, encryption_key_hex=None))]
    fn verify_offline(
        py: Python<'_>,
        data_dir: String,
        encryption_key_hex: Option<String>,
    ) -> PyResult<String> {
        let key = parse_optional_key(encryption_key_hex.as_deref())?;
        let report = py
            .detach(move || HarnessDb::verify_offline(&data_dir, key))
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }

    #[staticmethod]
    #[pyo3(signature = (data_dir, output_dir, encryption_key_hex=None))]
    fn salvage_offline(
        py: Python<'_>,
        data_dir: String,
        output_dir: String,
        encryption_key_hex: Option<String>,
    ) -> PyResult<String> {
        let key = parse_optional_key(encryption_key_hex.as_deref())?;
        let report = py
            .detach(move || HarnessDb::salvage_offline(&data_dir, &output_dir, key))
            .map_err(harness_err_to_py)?;
        encode_json(&report)
    }
}

/// Computes canonical `BLAKE3(canonical_json(value))` hex digest matching Rust `hash_json_value`.
#[pyfunction]
fn hash_json(json_str: &str) -> PyResult<String> {
    let val: Value =
        serde_json::from_str(json_str).map_err(|e| json_err_to_py("hash_json input", e))?;
    Ok(hex::encode(hash_json_value(&val)))
}

/// Python native extension entrypoint (`tofu_harness_db._native`).
#[pymodule(name = "_native")]
fn tofu_harness_py(py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<NativeHarnessDb>()?;
    m.add_function(wrap_pyfunction!(hash_json, m)?)?;
    m.add("HarnessDbError", py.get_type::<HarnessDbError>())?;
    m.add("BranchConflictError", py.get_type::<BranchConflictError>())?;
    m.add("NotFoundError", py.get_type::<NotFoundError>())?;
    m.add(
        "IdempotencyConflictError",
        py.get_type::<IdempotencyConflictError>(),
    )?;
    m.add(
        "SqlAuthorizerDeniedError",
        py.get_type::<SqlAuthorizerDeniedError>(),
    )?;
    Ok(())
}
