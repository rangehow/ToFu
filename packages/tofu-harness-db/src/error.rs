//! Explicit error taxonomy for `tofu-harness-db`.
//!
//! ## Responsibility
//! Maps every storage, index, concurrency, integrity, authorization, and domain
//! validation failure into a structured [`HarnessError`] with stable machine
//! error codes and HTTP status mappings.
//!
//! ## Invariants
//! - Untrusted caller payloads or corrupted on-disk bytes ALWAYS surface an
//!   explicit typed error and NEVER panic.
//! - Concurrency/idempotency conflicts (`GenerationMismatch`, `IdempotencyConflict`,
//!   `MergeConflict`) remain distinct from data corruption (`ChainIntegrityViolation`,
//!   `CorruptData`) so agent harnesses can retry or reconcile cleanly.

use thiserror::Error;
use tofu_engine::EngineError;
use tofu_harness_index::IndexError;

/// Crate-wide `Result` alias for `tofu-harness-db`.
pub type Result<T> = std::result::Result<T, HarnessError>;

/// Structured error type returned across the core DB, HTTP server, CLI, and C ABI.
#[derive(Debug, Error)]
pub enum HarnessError {
    /// Underlying `tofu-engine` transactional storage failure.
    #[error("storage engine error: {0}")]
    Engine(#[from] EngineError),

    /// Underlying `tofu-harness-index` BM25 / HNSW hybrid search failure.
    #[error("hybrid index error: {0}")]
    Index(#[from] IndexError),

    /// JSON serialization or deserialization failure.
    #[error("json codec error: {0}")]
    Json(#[from] serde_json::Error),

    /// Local filesystem or network I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Caller supplied an invalid argument or malformed request.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Session does not exist within the caller's multi-tenant `Scope`.
    #[error("session not found: '{session_id}' in scope {scope}")]
    SessionNotFound { scope: String, session_id: String },

    /// Session already exists within the caller's `Scope`.
    #[error("session already exists: '{session_id}' in scope {scope}")]
    SessionAlreadyExists { scope: String, session_id: String },

    /// Branch does not exist for the target session.
    #[error("branch '{branch}' not found in session '{session_id}' (scope {scope})")]
    BranchNotFound {
        scope: String,
        session_id: String,
        branch: String,
    },

    /// Branch already exists for the target session.
    #[error("branch '{branch}' already exists in session '{session_id}' (scope {scope})")]
    BranchAlreadyExists {
        scope: String,
        session_id: String,
        branch: String,
    },

    /// Attempted to delete a session's default branch.
    #[error("cannot delete default branch '{branch}' of session '{session_id}'")]
    CannotDeleteDefaultBranch { session_id: String, branch: String },

    /// Step does not exist on the requested branch.
    #[error("step '{step_id}' not found on branch '{branch}' of session '{session_id}'")]
    StepNotFound {
        session_id: String,
        branch: String,
        step_id: String,
    },

    /// Checkpoint does not exist for the requested session.
    #[error("checkpoint '{checkpoint_id}' not found in session '{session_id}'")]
    CheckpointNotFound {
        session_id: String,
        checkpoint_id: String,
    },

    /// Content-addressed artifact does not exist in the caller's `Scope`.
    #[error("artifact '{artifact_id}' not found in scope {scope}")]
    ArtifactNotFound { scope: String, artifact_id: String },

    /// Same `command_id` was replayed with a different request digest (fail closed!).
    #[error(
        "idempotency conflict for command '{command_id}': expected digest {expected_digest}, got {actual_digest}"
    )]
    IdempotencyConflict {
        command_id: String,
        expected_digest: String,
        actual_digest: String,
    },

    /// Compare-and-swap generation fence failed on a branch.
    #[error("branch generation mismatch on '{branch}': expected {expected}, actual {actual}")]
    GenerationMismatch {
        branch: String,
        expected: u64,
        actual: u64,
    },

    /// Execution step Merkle hash chain failed cryptographic verification.
    #[error("step chain integrity violation: {0}")]
    ChainIntegrityViolation(String),

    /// Corrupted or inconsistent internal record stored in KV.
    #[error("corrupt harness metadata: {0}")]
    CorruptData(String),

    /// Authentication or bearer token check failed.
    #[error("unauthorized: {0}")]
    Unauthorized(String),

    /// Read-only SQL authorizer denied a disallowed SQL action (DML, DDL, PRAGMA, ATTACH, etc.).
    #[error("SQL operation denied by read-only authorizer: {0}")]
    SqlAuthorizerDenied(String),

    /// Analytical SQL syntax, binding, or execution failure.
    #[error("SQL error: {0}")]
    SqlError(String),

    /// Analytical SQL statement exceeded its structural execution deadline.
    #[error("SQL statement deadline exceeded: {0}")]
    SqlTimeout(String),
}

impl HarnessError {
    /// Returns the stable machine-readable error code for JSON/HTTP/FFI callers.
    pub fn error_code(&self) -> &'static str {
        match self {
            HarnessError::Engine(e) => match e {
                EngineError::InvalidArgument(_) => "invalid_argument",
                EngineError::BranchNotFound { .. } => "branch_not_found",
                EngineError::BranchAlreadyExists { .. } => "branch_already_exists",
                EngineError::CannotDeleteMainBranch => "cannot_delete_default_branch",
                EngineError::SnapshotPinNotFound { .. } => "checkpoint_not_found",
                EngineError::SnapshotPinAlreadyExists { .. } => "checkpoint_already_exists",
                EngineError::BlobNotFound { .. } => "artifact_not_found",
                EngineError::OccConflict { .. } => "occ_conflict",
                EngineError::GenerationMismatch { .. } => "generation_mismatch",
                EngineError::StoreLocked(_) => "store_locked",
                EngineError::Conflict(_) => "cloud_sync_conflict",
                EngineError::ObjectStore(_) => "object_store_error",
                EngineError::BackupError(_) => "backup_error",
                EngineError::EncryptionKeyRequired
                | EngineError::EncryptionKeyMismatch
                | EngineError::StoreNotEncrypted => "encryption_error",
                _ => "storage_error",
            },
            HarnessError::Index(e) => match e {
                IndexError::InvalidArgument(_)
                | IndexError::DimensionMismatch { .. }
                | IndexError::InvalidVector(_)
                | IndexError::MetricMismatch { .. } => "invalid_index_argument",
                IndexError::Codec(_) => "corrupt_index",
                IndexError::Storage(_) => "storage_error",
            },
            HarnessError::Json(_) => "invalid_json",
            HarnessError::Io(_) => "io_error",
            HarnessError::InvalidArgument(_) => "invalid_argument",
            HarnessError::SessionNotFound { .. } => "session_not_found",
            HarnessError::SessionAlreadyExists { .. } => "session_already_exists",
            HarnessError::BranchNotFound { .. } => "branch_not_found",
            HarnessError::BranchAlreadyExists { .. } => "branch_already_exists",
            HarnessError::CannotDeleteDefaultBranch { .. } => "cannot_delete_default_branch",
            HarnessError::StepNotFound { .. } => "step_not_found",
            HarnessError::CheckpointNotFound { .. } => "checkpoint_not_found",
            HarnessError::ArtifactNotFound { .. } => "artifact_not_found",
            HarnessError::IdempotencyConflict { .. } => "idempotency_conflict",
            HarnessError::GenerationMismatch { .. } => "generation_mismatch",
            HarnessError::ChainIntegrityViolation(_) => "chain_integrity_violation",
            HarnessError::CorruptData(_) => "corrupt_data",
            HarnessError::Unauthorized(_) => "unauthorized",
            HarnessError::SqlAuthorizerDenied(_) => "sql_authorizer_denied",
            HarnessError::SqlError(_) => "sql_error",
            HarnessError::SqlTimeout(_) => "sql_timeout",
        }
    }

    /// Maps this error to its canonical HTTP status code.
    pub fn http_status(&self) -> u16 {
        match self {
            HarnessError::Unauthorized(_) => 401,
            HarnessError::SqlAuthorizerDenied(_) => 403,
            HarnessError::SqlTimeout(_) => 408,
            HarnessError::InvalidArgument(_)
            | HarnessError::Json(_)
            | HarnessError::SqlError(_)
            | HarnessError::CannotDeleteDefaultBranch { .. } => 400,
            HarnessError::Index(
                IndexError::InvalidArgument(_)
                | IndexError::DimensionMismatch { .. }
                | IndexError::InvalidVector(_)
                | IndexError::MetricMismatch { .. },
            ) => 400,
            HarnessError::SessionNotFound { .. }
            | HarnessError::BranchNotFound { .. }
            | HarnessError::StepNotFound { .. }
            | HarnessError::CheckpointNotFound { .. }
            | HarnessError::ArtifactNotFound { .. } => 404,
            HarnessError::SessionAlreadyExists { .. }
            | HarnessError::BranchAlreadyExists { .. }
            | HarnessError::IdempotencyConflict { .. }
            | HarnessError::GenerationMismatch { .. } => 409,
            HarnessError::Engine(e) => match e {
                EngineError::InvalidArgument(_)
                | EngineError::CannotDeleteMainBranch
                | EngineError::BackupError(_) => 400,
                EngineError::BranchNotFound { .. }
                | EngineError::SnapshotPinNotFound { .. }
                | EngineError::BlobNotFound { .. } => 404,
                EngineError::BranchAlreadyExists { .. }
                | EngineError::SnapshotPinAlreadyExists { .. }
                | EngineError::OccConflict { .. }
                | EngineError::GenerationMismatch { .. }
                | EngineError::StoreLocked(_)
                | EngineError::Conflict(_) => 409,
                EngineError::ObjectStore(_) => 502,
                _ => 500,
            },
            HarnessError::ChainIntegrityViolation(_)
            | HarnessError::CorruptData(_)
            | HarnessError::Io(_)
            | HarnessError::Index(_) => 500,
        }
    }
}
