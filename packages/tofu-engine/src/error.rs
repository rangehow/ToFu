//! Explicit error taxonomy for `tofu-engine`.
//!
//! ## Responsibility
//! Defines every failure mode surfaced across the VFS, cryptographic envelope,
//! block store, superblock (`CONTROL`), WAL, COW B+Tree, chunked blob store,
//! and transactional engine layers.
//!
//! ## Invariants
//! - All untrusted disk bytes produce explicit typed errors (`Corruption`,
//!   `DecryptionFailed`, `ControlCorrupted`, `WalTruncatedBelowDurable`, etc.)
//!   and NEVER panic.
//! - Concurrency/OCC failures (`OccConflict`, `GenerationMismatch`) are distinct
//!   from I/O and corruption errors so callers can retry cleanly.

use std::io;

use thiserror::Error;

/// Crate-wide `Result` alias.
pub type Result<T> = std::result::Result<T, EngineError>;

/// Structured error type returned by `tofu-engine` operations.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Underlying filesystem or VFS I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// Caller supplied an invalid argument (e.g., empty scope/branch name).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Cryptographic random number generation or AEAD sealing failed.
    #[error("encryption failed: {0}")]
    EncryptionFailed(String),

    /// AEAD authentication or ciphertext envelope parsing failed.
    #[error("decryption failed: {0}")]
    DecryptionFailed(String),

    /// Attempted to open an encrypted store without providing an encryption key.
    #[error("store is encrypted and requires an encryption key")]
    EncryptionKeyRequired,

    /// Encryption key fingerprint did not match the store's `CONTROL` witness.
    #[error("encryption key mismatch with store superblock")]
    EncryptionKeyMismatch,

    /// Attempted to open a plaintext store while providing an encryption key.
    #[error("store is not encrypted, but an encryption key was provided")]
    StoreNotEncrypted,

    /// Both alternating `CONTROL` superblock slots are corrupt or unreadable.
    #[error("CONTROL superblock corrupted: {0}")]
    ControlCorrupted(String),

    /// WAL recovery failed to reach `CONTROL.durable_sequence` (fail-closed).
    #[error("WAL recovered sequence {recovered_seq} is behind durable sequence {durable_sequence}")]
    WalTruncatedBelowDurable {
        recovered_seq: u64,
        durable_sequence: u64,
    },

    /// WAL hash chain or structural framing integrity violation.
    #[error("WAL integrity violation: {0}")]
    WalCorruption(String),

    /// Requested content-addressed block was not found in loose files or segments.
    #[error("block not found: {0}")]
    BlockNotFound(String),

    /// Block, segment, B+Tree page, or blob failed checksum/hash/format validation.
    #[error("data corruption: {0}")]
    Corruption(String),

    /// Referenced branch does not exist in the specified `Scope`.
    #[error("branch not found: {branch} in scope {scope}")]
    BranchNotFound { scope: String, branch: String },

    /// Branch already exists in the specified `Scope`.
    #[error("branch already exists: {branch} in scope {scope}")]
    BranchAlreadyExists { scope: String, branch: String },

    /// The default `"main"` branch cannot be deleted.
    #[error("cannot delete default branch 'main'")]
    CannotDeleteMainBranch,

    /// Referenced snapshot pin does not exist in the specified `Scope`.
    #[error("snapshot pin not found: {pin_id} in scope {scope}")]
    SnapshotPinNotFound { scope: String, pin_id: String },

    /// Snapshot pin already exists in the specified `Scope`.
    #[error("snapshot pin already exists: {pin_id} in scope {scope}")]
    SnapshotPinAlreadyExists { scope: String, pin_id: String },

    /// Referenced blob was not found in the specified `Scope`.
    #[error("blob not found: {blob_id} in scope {scope}")]
    BlobNotFound { scope: String, blob_id: String },

    /// Optimistic concurrency control conflict during transaction commit.
    #[error("OCC conflict on branch '{branch}': {reason}")]
    OccConflict { branch: String, reason: String },

    /// Strict generation compare-and-swap check failed.
    #[error("generation mismatch on branch '{branch}': expected {expected}, actual {actual}")]
    GenerationMismatch {
        branch: String,
        expected: u64,
        actual: u64,
    },

    /// Store is already exclusively locked by another live handle/process.
    #[error("store is locked by another process: {0}")]
    StoreLocked(String),

    /// Backup or restore target directory failed precondition checks.
    #[error("backup/restore error: {0}")]
    BackupError(String),

    /// Compare-and-swap or distributed manifest conflict (prevents split-brain writes).
    #[error("conflict: {0}")]
    Conflict(String),

    /// Cloud object store transport, protocol, or remote I/O error.
    #[error("object store error: {0}")]
    ObjectStore(String),
}
