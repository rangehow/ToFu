#![forbid(unsafe_code)]
//! `tofu-engine` — Standalone pure-Rust embedded storage engine.
//!
//! ## Architecture
//! `tofu-engine` is a self-contained, zero-C-SQLite, zero-ToFu-coupling embedded
//! storage engine built from clean composable storage primitives:
//!
//! - [`vfs`]: Safe filesystem abstraction (`Vfs` / `VfsFile`), single-fsync
//!   positional `RealVfs`, three-layer POSIX `DeterministicVfs` simulator with
//!   `crash_fork()` and fault injection, and `ReadOnlyShadowVfs` copy-up overlay.
//! - [`crypto`]: Crash-safe, nonce-reuse-free AES-256-GCM at-rest encryption
//!   with fresh random 96-bit CSPRNG nonces per block/frame and domain-bound AAD.
//! - [`block`]: Content-addressed BLAKE3 immutable block store with transparent
//!   Zstd compression, packed `.pseg` segments with 64-bit Bloom filters +
//!   binary-search indexes, and a concurrent bounded clock-LRU cache.
//! - [`control`]: Alternating dual-slot 4 KiB checksummed `CONTROL` superblock.
//! - [`wal`]: Hash-chained append-only WAL with `Durability::Strict` /
//!   `Durability::Normal`, atomic AEAD frames, and fail-closed torn-tail recovery.
//! - [`cow_btree`]: Persistent content-addressed Copy-on-Write B+Tree (`B = 32`,
//!   front-coded keys, tombstone-free COW deletion, O(1)-subtree-skipping
//!   structural diff, and 3-way structural merge).
//! - [`blob`]: Content-addressed 1 MiB chunked blob store with end-to-end
//!   SHA-256 verification and automatic cross-branch deduplication.
//! - [`engine`]: Unified [`TofuEngine`] API with explicit multi-tenant [`Scope`],
//!   O(1) writable COW branches, lock-free MVCC [`ReadSnapshot`], OCC [`WriteTx`],
//!   time-travel snapshot pins, mark-and-sweep GC, incremental backup/restore,
//!   and zero-source-mutation offline verify/salvage.
//! - [`object_store`]: Cloud & shared object-storage trait ([`ObjectStore`]) with
//!   [`LocalObjectStore`], fault-injectable [`MemoryObjectStore`], and pure-Rust
//!   AWS Signature V4 [`S3ObjectStore`] (feature `s3`, enabled by default).
//! - [`cloud_sync`]: Content-addressed cloud replication (`push_cloud`,
//!   `hydrate_from_cloud` with [`HydrationFilter::SingleBranch`] cold-start pod
//!   hydration, and cross-pod `pull_branch_from_cloud`).
//! - [`maintenance`]: `Condvar`-driven automatic background maintenance daemon
//!   bounding WAL length and reopen latency automatically.
//! - [`dst`]: Deterministic Simulation Testing harness (`ChaCha8Rng` +
//!   `DeterministicVfs::crash_fork()` + `BTreeMap` oracle).

pub mod blob;
pub mod block;
pub mod cloud_sync;
pub mod control;
pub mod cow_btree;
pub mod crypto;
pub mod dst;
pub mod engine;
pub mod error;
pub mod maintenance;
pub mod object_store;
pub mod scope;
pub mod vfs;
pub mod wal;

pub use blob::{BlobRef, BLOB_CHUNK_SIZE};
pub use block::{BlockId, BlockStore, SegmentSummary, DEFAULT_BLOCK_CACHE_BYTES};
pub use cloud_sync::{
    cloud_block_key, BlobSummary, BranchSummary, CloudPullReport, CloudPushReport,
    CloudSyncManifest, HydrationFilter, SnapshotPinSummary, CLOUD_MANIFEST_FORMAT_VERSION,
    CLOUD_MANIFEST_KEY,
};
pub use control::{ControlRecovery, ControlState};
pub use cow_btree::{
    ConflictPolicy, DiffStats, MergeConflict, TreeDiff, TreeMergeResult, TreeVerifyStats,
};
pub use crypto::EncryptionKey;
pub use dst::{run_dst_simulation, DstConfig, DstReport};
pub use engine::{
    BackupReport, BranchInfo, BranchOrigin, CheckpointReport, CommitReceipt, EngineConfig,
    GcReport, MergeOutcome, PackReport, ReadSnapshot, RestoreReport, SalvageReport,
    SnapshotPinInfo, TofuEngine, VerifyReport, WriteTx, MAIN_BRANCH,
};
pub use error::{EngineError, Result};
pub use maintenance::{MaintenanceStats, WAL_ROTATION_BYTES};
pub use object_store::{
    blake3_etag, normalize_etag, LocalObjectStore, MemoryObjectStore, MemoryObjectStoreStats,
    ObjectStore,
};
#[cfg(feature = "s3")]
pub use object_store::{
    aws_uri_encode, sha256_hex, sign_aws_sigv4, S3Config, S3ObjectStore, SigV4SignedHeaders,
};
pub use scope::Scope;
pub use vfs::{
    DeterministicVfs, DirEntry, FaultAction, FaultRule, FileKind, FileMetadata, OpenRequest,
    ReadOnlyShadowVfs, RealVfs, Vfs, VfsFile, VfsOp,
};
pub use wal::Durability;
