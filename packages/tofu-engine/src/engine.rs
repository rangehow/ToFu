//! Unified `TofuEngine` transactional storage engine API.
//!
//! ## Responsibility
//! Coordinates [`Vfs`], [`BlockStore`], [`crate::control`], [`Wal`],
//! [`crate::cow_btree`], and [`crate::blob`] into a cohesive pure-Rust embedded
//! database supporting:
//! - Explicit multi-tenant [`Scope`] isolation on every operation.
//! - O(1) COW writable branching (`create_branch`, `diff_branches`, `merge_branch`).
//! - Lock-free MVCC read snapshots (`begin_read`) with automatic GC root pinning.
//! - Optimistic Concurrency Control transactions (`begin_tx` / `commit_tx`)
//!   with read-your-writes, point read-set, prefix/range phantom witnesses, and
//!   optional strict branch-generation CAS.
//! - Point-in-time snapshot pins (`create_snapshot_pin`, `open_snapshot_pin`,
//!   `release_snapshot_pin`).
//! - Deduplicated chunked blob storage (`put_blob`, `get_blob`, `delete_blob`).
//! - Crash-safe checkpointing, segment packing, exact mark-and-sweep GC,
//!   incremental backup/restore, and zero-source-mutation offline verify/salvage
//!   via [`ReadOnlyShadowVfs`].
//!
//! ## Invariants
//! - **Atomic WAL-inline durability (single-fsync commits)**: newly created COW
//!   B+Tree pages are sealed (`BlockEnvelope`: Zstd + optional AES-256-GCM +
//!   CRC32C) and bundled inline inside the referencing `TWB1` WAL frame so every
//!   `Durability::Strict` commit executes at most ONE `fdatasync` (oversized
//!   batches > 32 MiB spill cleanly to `BlockStore::put_blocks_batch` BEFORE WAL
//!   append). `checkpoint()` materializes WAL-resident blocks to loose storage
//!   (and `pack_segments()` packs them directly into `.pseg` segments) BEFORE
//!   rotating `CONTROL` and unlinking the prior WAL.
//! - **Lock-driven Leader-Follower group commit**: concurrent writers on
//!   disjoint branches pre-compute COW B+Tree pages & sealed envelopes in
//!   parallel outside the writer mutex, and the active leader coalesces queued
//!   WAL frames into ONE contiguous `write_all_at` + ONE `sync_data` barrier
//!   with zero artificial delay, zero speculative dirty reads, and zero
//!   weakening of `Durability::Strict`.
//! - **GC safety**: `collect_garbage()` checkpoints first and marks every live
//!   branch root, branch merge-base root, snapshot pin root, live in-memory
//!   `ReadSnapshot`/`WriteTx` root, registered blob (manifest + chunks), and
//!   current `CONTROL` manifest block.
//! - **Zero hardware limits / zero env-var knobs**: all behavior is controlled
//!   explicitly via [`EngineConfig`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::{Condvar, Mutex, RwLock};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::blob::{self, BlobRef};
use crate::block::{BlockId, BlockStore, SegmentSummary, WalBlockLoc, DEFAULT_BLOCK_CACHE_BYTES};
use crate::control::{
    control_path, read_control_state, write_control_state, ControlState, CONTROL_FILE_NAME,
};
use crate::cow_btree::{
    self, ConflictPolicy, DiffStats, MergeConflict, TreeDiff,
};
use crate::crypto::EncryptionKey;
use crate::error::{EngineError, Result};
use crate::maintenance::{
    MaintenanceSignal, MaintenanceStats, MaintenanceWorker, WAL_ROTATION_BYTES,
};
use crate::scope::{validate_identifier, Scope};
use crate::vfs::{
    read_file_all, write_file_atomic, OpenRequest, ReadOnlyShadowVfs, RealVfs, Vfs, VfsFile,
};
use crate::wal::{Durability, Wal, MAX_INLINE_WAL_PAYLOAD_LEN};

/// Name of the default branch present in every [`Scope`].
pub const MAIN_BRANCH: &str = "main";
const LOCK_FILE_NAME: &str = "LOCK";
const BACKUP_MANIFEST_NAME: &str = "BACKUP_MANIFEST.json";

/// Engine configuration passed to [`TofuEngine::open`] and [`TofuEngine::open_with_vfs`].
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// WAL durability tier (`Strict` flushes `sync_data` before commit ACK).
    pub durability: Durability,
    /// Optional 256-bit AES-256-GCM encryption key.
    pub encryption_key: Option<EncryptionKey>,
    /// Bounded in-memory block cache budget in bytes.
    pub block_cache_bytes: usize,
    /// Enables automatic background WAL checkpointing, `.pseg` packing, and GC
    /// whenever uncheckpointed WAL bytes exceed [`WAL_ROTATION_BYTES`] (`16 MiB`).
    ///
    /// Defaults to `false` so deterministic simulations and tests retain exact
    /// step-by-step control over WAL rotation; opt in explicitly via
    /// [`EngineConfig::with_auto_maintenance`] for long-running production stores.
    pub auto_maintenance: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            durability: Durability::Strict,
            encryption_key: None,
            block_cache_bytes: DEFAULT_BLOCK_CACHE_BYTES,
            auto_maintenance: false,
        }
    }
}

impl EngineConfig {
    /// Enables or disables automatic background maintenance.
    pub fn with_auto_maintenance(mut self, enabled: bool) -> Self {
        self.auto_maintenance = enabled;
        self
    }
}

/// Starting point when creating a new branch via [`TofuEngine::create_branch`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BranchOrigin {
    /// Create a brand-new empty branch (`root = None`).
    Empty,
    /// O(1) COW fork from an existing branch in the same [`Scope`].
    Branch(String),
    /// O(1) COW fork from a point-in-time snapshot pin in the same [`Scope`].
    SnapshotPin(String),
}

/// Public metadata describing a branch within a [`Scope`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub scope: Scope,
    pub name: String,
    pub generation: u64,
    pub root_block_id: Option<BlockId>,
    pub parent_branch: Option<String>,
    pub base_root_block_id: Option<BlockId>,
    pub created_seq: u64,
    pub updated_seq: u64,
}

/// Public metadata describing a point-in-time snapshot pin.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SnapshotPinInfo {
    pub scope: Scope,
    pub pin_id: String,
    pub source_branch: String,
    pub root_block_id: Option<BlockId>,
    pub created_seq: u64,
}

/// Receipt returned after a successful [`TofuEngine::commit_tx`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommitReceipt {
    pub sequence: u64,
    pub branch_generation: u64,
    pub root_block_id: Option<BlockId>,
    pub keys_written: usize,
}

/// Outcome returned by [`TofuEngine::merge_branch`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MergeOutcome {
    pub merged: bool,
    pub sequence: u64,
    pub dst_generation: u64,
    pub merged_root: Option<BlockId>,
    pub applied_from_src: u64,
    pub conflicts: Vec<MergeConflict>,
    pub src_diff_stats: DiffStats,
    pub dst_diff_stats: DiffStats,
}

/// Report returned by [`TofuEngine::checkpoint`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CheckpointReport {
    pub control_generation: u64,
    pub durable_sequence: u64,
    pub wal_generation: u64,
}

/// Report returned by [`TofuEngine::pack_segments`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PackReport {
    pub segment_name: Option<String>,
    pub blocks_packed: u64,
    pub loose_files_removed: u64,
    pub bytes_packed: u64,
}

/// Report returned by [`TofuEngine::collect_garbage`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GcReport {
    pub reachable_blocks: u64,
    pub loose_blocks_removed: u64,
    pub segments_compacted: u64,
    pub segments_removed: u64,
    pub bytes_reclaimed: u64,
}

/// Report returned by [`TofuEngine::backup_incremental`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BackupReport {
    pub store_uuid: Uuid,
    pub control_generation: u64,
    pub durable_sequence: u64,
    pub blocks_copied: u64,
    pub blocks_skipped: u64,
    pub segments_copied: u64,
    pub segments_skipped: u64,
    pub bytes_copied: u64,
    pub bytes_skipped: u64,
}

/// Report returned by [`TofuEngine::restore_backup`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub store_uuid: Uuid,
    pub control_generation: u64,
    pub durable_sequence: u64,
    pub files_restored: u64,
    pub bytes_restored: u64,
}

/// Report returned by [`TofuEngine::verify_offline`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub store_uuid: Uuid,
    pub control_generation: u64,
    pub durable_sequence: u64,
    pub valid_control_slots: usize,
    pub wal_frames_replayed: u64,
    pub torn_wal_tail_bytes: u64,
    pub branches_verified: u64,
    pub snapshot_pins_verified: u64,
    pub blobs_verified: u64,
    pub blocks_verified: u64,
    pub segments_verified: u64,
}

/// Report returned by [`TofuEngine::salvage_offline`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SalvageReport {
    pub branches_salvaged: u64,
    pub branches_corrupted: u64,
    pub snapshot_pins_salvaged: u64,
    pub blobs_salvaged: u64,
    pub blobs_corrupted: u64,
    pub keys_salvaged: u64,
}

// ============================================================================
// Persistent Directory Manifests & WAL Operations
// ============================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct BranchDirectoryManifest {
    pub(crate) branches: Vec<BranchInfo>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct RegisteredBlob {
    pub(crate) scope: Scope,
    pub(crate) blob_id: BlockId,
    pub(crate) total_bytes: u64,
    pub(crate) sha256: [u8; 32],
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct SnapshotDirectoryManifest {
    pub(crate) pins: Vec<SnapshotPinInfo>,
    pub(crate) blobs: Vec<RegisteredBlob>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct SegmentManifest {
    pub(crate) segments: Vec<String>,
    #[serde(default)]
    pub(crate) summaries: Vec<SegmentSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum WalOp {
    CommitBranch {
        scope: Scope,
        branch: String,
        new_generation: u64,
        new_root: Option<BlockId>,
    },
    CreateBranch {
        info: BranchInfo,
    },
    DeleteBranch {
        scope: Scope,
        branch: String,
    },
    MergeBranch {
        scope: Scope,
        src_branch: String,
        dst_branch: String,
        dst_new_generation: u64,
        merged_root: Option<BlockId>,
        update_src_base: Option<Option<BlockId>>,
    },
    CreateSnapshotPin {
        info: SnapshotPinInfo,
    },
    ReleaseSnapshotPin {
        scope: Scope,
        pin_id: String,
    },
    RegisterBlob {
        record: RegisteredBlob,
    },
    DeleteBlob {
        scope: Scope,
        blob_id: BlockId,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BackupManifestFile {
    store_uuid: Uuid,
    control_generation: u64,
    durable_sequence: u64,
    control_blake3_hex: String,
    blocks_copied: u64,
    blocks_skipped: u64,
    segments_copied: u64,
    segments_skipped: u64,
}

// ============================================================================
// Active In-Memory Root Pins (Protects Open ReadSnapshots / WriteTxs from GC)
// ============================================================================

#[derive(Default)]
struct ActiveRootRegistry {
    next_id: AtomicU64,
    pins: Mutex<HashMap<u64, BlockId>>,
}

impl ActiveRootRegistry {
    fn pin(self: &Arc<Self>, root: Option<BlockId>) -> Option<ActiveRootPin> {
        let root_id = root?;
        let pin_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.pins.lock().insert(pin_id, root_id);
        Some(ActiveRootPin {
            registry: Arc::clone(self),
            pin_id,
        })
    }

    fn snapshot_pinned_roots(&self) -> Vec<BlockId> {
        self.pins.lock().values().copied().collect()
    }
}

struct ActiveRootPin {
    registry: Arc<ActiveRootRegistry>,
    pin_id: u64,
}

impl Drop for ActiveRootPin {
    fn drop(&mut self) {
        self.registry.pins.lock().remove(&self.pin_id);
    }
}

// ============================================================================
// Lock-Free MVCC ReadSnapshot & OCC WriteTx
// ============================================================================

/// Lock-free MVCC point-in-time read handle.
///
/// Cloning the branch's root `BlockId` takes O(1) time; all reads operate
/// directly against immutable blocks in [`BlockStore`] without blocking or
/// being blocked by concurrent writers.
pub struct ReadSnapshot {
    block_store: Arc<BlockStore>,
    root: Option<BlockId>,
    branch_generation: u64,
    _pin: Option<ActiveRootPin>,
}

impl ReadSnapshot {
    /// Point lookup of `key` in this immutable snapshot.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        cow_btree::get(&self.block_store, self.root, key)
    }

    /// Scans all `(key, value)` pairs beginning with `prefix` in sorted order.
    pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        cow_btree::scan_prefix(&self.block_store, self.root, prefix)
    }

    /// Scans `(key, value)` pairs in `[start, end)` up to `limit`.
    pub fn scan_range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        cow_btree::scan_range(&self.block_store, self.root, start, end, limit)
    }

    /// Immutable content-addressed root `BlockId` of this snapshot.
    pub fn root_block_id(&self) -> Option<BlockId> {
        self.root
    }

    /// Branch generation observed when this snapshot was created (`0` for snapshot pins).
    pub fn branch_generation(&self) -> u64 {
        self.branch_generation
    }
}

#[derive(Clone, Debug)]
struct PrefixWitness {
    prefix: Vec<u8>,
    observed: Vec<(Vec<u8>, Vec<u8>)>,
}

#[derive(Clone, Debug)]
struct RangeWitness {
    start: Option<Vec<u8>>,
    end: Option<Vec<u8>>,
    limit: Option<usize>,
    observed: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Optimistic Concurrency Control (OCC) write transaction with read-your-writes
/// and automatic read-set + prefix/range phantom witness tracking.
pub struct WriteTx {
    scope: Scope,
    branch_name: String,
    base_generation: u64,
    base_root: Option<BlockId>,
    block_store: Arc<BlockStore>,
    _pin: Option<ActiveRootPin>,

    /// Buffered writes: `Some(val)` = upsert, `None` = delete.
    writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Point read witnesses observed from `base_root`.
    point_reads: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Prefix scan witnesses observed from `base_root` (phantom detection).
    prefix_scans: Vec<PrefixWitness>,
    /// Range scan witnesses observed from `base_root` (phantom detection).
    range_scans: Vec<RangeWitness>,
    /// If `true`, commit requires exact branch generation CAS equality.
    strict_generation: bool,
}

impl WriteTx {
    /// Stages an upsert of `key -> value` (immediately visible to subsequent reads in this tx).
    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) {
        self.writes.insert(key.into(), Some(value.into()));
    }

    /// Stages a tombstone-free deletion of `key` (immediately visible to subsequent reads in this tx).
    pub fn delete(&mut self, key: impl Into<Vec<u8>>) {
        self.writes.insert(key.into(), None);
    }

    /// Reads `key` with read-your-writes semantics, recording an OCC point witness
    /// if the key was not already written in this transaction.
    pub fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(staged) = self.writes.get(key) {
            return Ok(staged.clone());
        }
        if let Some(cached) = self.point_reads.get(key) {
            return Ok(cached.clone());
        }
        let val = cow_btree::get(&self.block_store, self.base_root, key)?;
        self.point_reads.insert(key.to_vec(), val.clone());
        Ok(val)
    }

    /// Prefix scan with read-your-writes semantics, recording an OCC prefix
    /// witness to detect concurrent phantom inserts/deletes in `prefix`.
    pub fn scan_prefix(&mut self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let base_rows = cow_btree::scan_prefix(&self.block_store, self.base_root, prefix)?;
        self.prefix_scans.push(PrefixWitness {
            prefix: prefix.to_vec(),
            observed: base_rows.clone(),
        });

        let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = base_rows.into_iter().collect();
        for (k, v) in &self.writes {
            if k.starts_with(prefix) {
                match v {
                    Some(val) => {
                        merged.insert(k.clone(), val.clone());
                    }
                    None => {
                        merged.remove(k);
                    }
                }
            }
        }
        Ok(merged.into_iter().collect())
    }

    /// Range scan over `[start, end)` up to `limit` with read-your-writes
    /// semantics and OCC range phantom tracking.
    pub fn scan_range(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        limit: Option<usize>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        if let (Some(s), Some(e)) = (start, end) {
            if s >= e {
                return Ok(Vec::new());
            }
        }

        // If staged deletes exist in `[start, end)` and `limit` is Some, scan
        // the full base range so post-overlay `limit` returns exact rows.
        let has_staged_in_range = self.writes.keys().any(|k| {
            let ge_start = start.is_none_or(|s| k.as_slice() >= s);
            let lt_end = end.is_none_or(|e| k.as_slice() < e);
            ge_start && lt_end
        });
        let witness_limit = if has_staged_in_range { None } else { limit };
        let base_rows =
            cow_btree::scan_range(&self.block_store, self.base_root, start, end, witness_limit)?;
        self.range_scans.push(RangeWitness {
            start: start.map(|s| s.to_vec()),
            end: end.map(|e| e.to_vec()),
            limit: witness_limit,
            observed: base_rows.clone(),
        });

        let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = base_rows.into_iter().collect();
        for (k, v) in &self.writes {
            let ge_start = start.is_none_or(|s| k.as_slice() >= s);
            let lt_end = end.is_none_or(|e| k.as_slice() < e);
            if ge_start && lt_end {
                match v {
                    Some(val) => {
                        merged.insert(k.clone(), val.clone());
                    }
                    None => {
                        merged.remove(k);
                    }
                }
            }
        }
        let mut out: Vec<(Vec<u8>, Vec<u8>)> = merged.into_iter().collect();
        if let Some(lim) = limit {
            out.truncate(lim);
        }
        Ok(out)
    }

    /// Requires that branch generation has NOT changed at all since `begin_tx`
    /// (strict CAS on `branch.generation`, even for disjoint writes).
    pub fn require_exact_generation(mut self) -> Self {
        self.strict_generation = true;
        self
    }

    /// Multi-tenant scope of this transaction.
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// Target branch name of this transaction.
    pub fn branch_name(&self) -> &str {
        &self.branch_name
    }

    /// Branch generation observed when this transaction began.
    pub fn base_generation(&self) -> u64 {
        self.base_generation
    }

    /// Number of staged mutations currently buffered in this transaction.
    pub fn pending_write_count(&self) -> usize {
        self.writes.len()
    }
}

// ============================================================================
// In-Memory Engine State & Unified TofuEngine
// ============================================================================

#[derive(Clone, Debug, Default)]
pub(crate) struct EngineState {
    pub(crate) branches: BTreeMap<(Scope, String), BranchInfo>,
    pub(crate) snapshot_pins: BTreeMap<(Scope, String), SnapshotPinInfo>,
    pub(crate) blobs: BTreeMap<(Scope, BlockId), RegisteredBlob>,
    pub(crate) current_seq: u64,
    pub(crate) wal_tip_hash: [u8; 32],
}

impl EngineState {
    fn resolve_branch(&self, scope: &Scope, name: &str) -> Result<BranchInfo> {
        if let Some(info) = self.branches.get(&(scope.clone(), name.to_string())) {
            return Ok(info.clone());
        }
        if name == MAIN_BRANCH {
            return Ok(virtual_main_branch(scope));
        }
        Err(EngineError::BranchNotFound {
            scope: scope.to_string(),
            branch: name.to_string(),
        })
    }

    fn apply_wal_op(&mut self, seq: u64, op: WalOp) {
        self.current_seq = seq;
        match op {
            WalOp::CommitBranch {
                scope,
                branch,
                new_generation,
                new_root,
            } => {
                let entry = self
                    .branches
                    .entry((scope.clone(), branch.clone()))
                    .or_insert_with(|| BranchInfo {
                        scope,
                        name: branch,
                        generation: 0,
                        root_block_id: None,
                        parent_branch: None,
                        base_root_block_id: None,
                        created_seq: seq,
                        updated_seq: seq,
                    });
                entry.generation = new_generation;
                entry.root_block_id = new_root;
                entry.updated_seq = seq;
            }
            WalOp::CreateBranch { info } => {
                self.branches
                    .insert((info.scope.clone(), info.name.clone()), info);
            }
            WalOp::DeleteBranch { scope, branch } => {
                self.branches.remove(&(scope, branch));
            }
            WalOp::MergeBranch {
                scope,
                src_branch,
                dst_branch,
                dst_new_generation,
                merged_root,
                update_src_base,
            } => {
                let dst = self
                    .branches
                    .entry((scope.clone(), dst_branch.clone()))
                    .or_insert_with(|| BranchInfo {
                        scope: scope.clone(),
                        name: dst_branch,
                        generation: 0,
                        root_block_id: None,
                        parent_branch: None,
                        base_root_block_id: None,
                        created_seq: seq,
                        updated_seq: seq,
                    });
                dst.generation = dst_new_generation;
                dst.root_block_id = merged_root;
                dst.updated_seq = seq;

                if let Some(new_base) = update_src_base {
                    if let Some(src) = self.branches.get_mut(&(scope, src_branch)) {
                        src.base_root_block_id = new_base;
                    }
                }
            }
            WalOp::CreateSnapshotPin { info } => {
                self.snapshot_pins
                    .insert((info.scope.clone(), info.pin_id.clone()), info);
            }
            WalOp::ReleaseSnapshotPin { scope, pin_id } => {
                self.snapshot_pins.remove(&(scope, pin_id));
            }
            WalOp::RegisterBlob { record } => {
                self.blobs
                    .insert((record.scope.clone(), record.blob_id), record);
            }
            WalOp::DeleteBlob { scope, blob_id } => {
                self.blobs.remove(&(scope, blob_id));
            }
        }
    }
}

fn virtual_main_branch(scope: &Scope) -> BranchInfo {
    BranchInfo {
        scope: scope.clone(),
        name: MAIN_BRANCH.to_string(),
        generation: 0,
        root_block_id: None,
        parent_branch: None,
        base_root_block_id: None,
        created_seq: 0,
        updated_seq: 0,
    }
}

const WAL_BUNDLE_MAGIC: &[u8; 4] = b"TWB1";

struct PreparedBlock {
    id: BlockId,
    plaintext: Vec<u8>,
    envelope: Vec<u8>,
}

struct PrecomputedCommit {
    expected_root: Option<BlockId>,
    new_root: Option<BlockId>,
    prepared_blocks: Vec<PreparedBlock>,
}

enum GroupWriteRequest {
    CommitTx {
        tx: Box<WriteTx>,
        precomputed: Option<PrecomputedCommit>,
    },
    CreateBranch {
        scope: Scope,
        name: String,
        from: BranchOrigin,
    },
    DeleteBranch {
        scope: Scope,
        name: String,
        expected_gen: u64,
    },
    MergeBranch {
        scope: Scope,
        src_branch: String,
        dst_branch: String,
        policy: ConflictPolicy,
    },
    CreateSnapshotPin {
        scope: Scope,
        pin_id: String,
        branch_name: String,
    },
    ReleaseSnapshotPin {
        scope: Scope,
        pin_id: String,
    },
    RegisterBlob {
        record: RegisteredBlob,
    },
    DeleteBlob {
        scope: Scope,
        blob_id: BlockId,
    },
}

enum GroupWriteReply {
    CommitTx(Result<CommitReceipt>),
    CreateBranch(Result<BranchInfo>),
    DeleteBranch(Result<()>),
    MergeBranch(Result<MergeOutcome>),
    CreateSnapshotPin(Result<SnapshotPinInfo>),
    ReleaseSnapshotPin(Result<()>),
    RegisterBlob(Result<()>),
    DeleteBlob(Result<bool>),
}

enum SlotState {
    Waiting,
    PromotedToLeader,
    Done(GroupWriteReply),
}

enum SlotEvent {
    PromotedToLeader,
    Done(GroupWriteReply),
}

struct ReplySlot {
    state: Mutex<SlotState>,
    ready: Condvar,
}

impl ReplySlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(SlotState::Waiting),
            ready: Condvar::new(),
        }
    }

    fn complete(&self, reply: GroupWriteReply) {
        let mut st = self.state.lock();
        *st = SlotState::Done(reply);
        self.ready.notify_one();
    }

    fn promote_to_leader(&self) {
        let mut st = self.state.lock();
        if matches!(*st, SlotState::Waiting) {
            *st = SlotState::PromotedToLeader;
            self.ready.notify_one();
        }
    }

    fn wait_for_event(&self) -> SlotEvent {
        let mut st = self.state.lock();
        loop {
            match std::mem::replace(&mut *st, SlotState::Waiting) {
                SlotState::Waiting => {
                    self.ready.wait(&mut st);
                }
                SlotState::PromotedToLeader => {
                    return SlotEvent::PromotedToLeader;
                }
                SlotState::Done(reply) => {
                    return SlotEvent::Done(reply);
                }
            }
        }
    }
}

struct QueuedWrite {
    request: GroupWriteRequest,
    slot: Arc<ReplySlot>,
}

struct StagedWalEntry {
    op: WalOp,
    blocks: Vec<PreparedBlock>,
    inner_locs: Vec<(BlockId, u32, u32)>,
    reply_builder: StagedReplyBuilder,
    slot: Arc<ReplySlot>,
}

enum StagedReplyBuilder {
    CommitTx {
        branch_generation: u64,
        root_block_id: Option<BlockId>,
        keys_written: usize,
    },
    CreateBranch {
        info: BranchInfo,
    },
    DeleteBranch,
    MergeBranch {
        dst_generation: u64,
        merged_root: Option<BlockId>,
        applied_from_src: u64,
        conflicts: Vec<MergeConflict>,
        src_diff_stats: DiffStats,
        dst_diff_stats: DiffStats,
    },
    CreateSnapshotPin {
        info: SnapshotPinInfo,
    },
    ReleaseSnapshotPin,
    RegisterBlob,
    DeleteBlob,
}

#[derive(Default)]
struct PendingQueueState {
    leader_active: bool,
    pending: VecDeque<QueuedWrite>,
}

pub(crate) struct WriterRuntime {
    pub(crate) wal: Wal,
    pub(crate) control: ControlState,
    pub(crate) durability: Durability,
    pub(crate) encryption_key: Option<EncryptionKey>,
}

pub(crate) struct EngineCore {
    pub(crate) data_dir: PathBuf,
    pub(crate) vfs: Arc<dyn Vfs>,
    pub(crate) block_store: Arc<BlockStore>,
    pub(crate) state: RwLock<EngineState>,
    pub(crate) writer: Mutex<WriterRuntime>,
    commit_queue: Mutex<PendingQueueState>,
    active_roots: Arc<ActiveRootRegistry>,
    maintenance_signal: Option<Arc<MaintenanceSignal>>,
}

/// Standalone pure-Rust embedded storage engine.
pub struct TofuEngine {
    // Dropped FIRST so the background maintenance daemon joins cleanly
    // BEFORE `core` drops and BEFORE `_lock_file` releases the OS advisory lock.
    _maintenance: Option<MaintenanceWorker>,
    pub(crate) core: Arc<EngineCore>,
    _lock_file: Box<dyn VfsFile>,
}

impl TofuEngine {
    /// Opens or initializes a `TofuEngine` store at `path` backed by [`RealVfs`].
    pub fn open(path: impl AsRef<Path>, config: EngineConfig) -> Result<Self> {
        Self::open_with_vfs(path, Arc::new(RealVfs::new()), config)
    }

    /// Opens or initializes a `TofuEngine` store at `path` backed by any [`Vfs`]
    /// (such as [`crate::vfs::DeterministicVfs`] or [`ReadOnlyShadowVfs`]).
    pub fn open_with_vfs(
        path: impl AsRef<Path>,
        vfs: Arc<dyn Vfs>,
        config: EngineConfig,
    ) -> Result<Self> {
        let (engine, _meta) = Self::open_internal(path.as_ref(), vfs, config)?;
        Ok(engine)
    }

    fn open_internal(
        data_dir: &Path,
        vfs: Arc<dyn Vfs>,
        config: EngineConfig,
    ) -> Result<(Self, OpenRecoveryMeta)> {
        let dir_existed = vfs.exists(data_dir)?;
        if !dir_existed {
            vfs.create_dir_all(data_dir)?;
            vfs.sync_directory(data_dir)?;
            if let Some(parent) = data_dir.parent() {
                if !parent.as_os_str().is_empty() && vfs.exists(parent)? {
                    let _ = vfs.sync_directory(parent);
                }
            }
        }

        // Acquire exclusive advisory store lock.
        let lock_path = data_dir.join(LOCK_FILE_NAME);
        let lock_existed = if dir_existed {
            vfs.exists(&lock_path)?
        } else {
            false
        };
        let lock_file = vfs.open(&lock_path, OpenRequest::read_write_create())?;
        lock_file.lock_exclusive().map_err(|e| {
            EngineError::StoreLocked(format!("{}: {e}", lock_path.display()))
        })?;
        if !lock_existed {
            lock_file.sync_data()?;
            vfs.sync_directory(data_dir)?;
        }

        let control_opt = read_control_state(vfs.as_ref(), data_dir)?;
        let (control, valid_control_slots, is_new) = match control_opt {
            None => {
                let fp = config.encryption_key.as_ref().map(EncryptionKey::fingerprint);
                let init = ControlState::initial(config.encryption_key.is_some(), fp);
                (init, 1, true)
            }
            Some(rec) => {
                validate_encryption_config(&rec.state, config.encryption_key.as_ref())?;
                (rec.state, rec.valid_slots, false)
            }
        };

        let maintenance_signal = if config.auto_maintenance {
            Some(Arc::new(MaintenanceSignal::new()))
        } else {
            None
        };

        if is_new {
            let block_store = Arc::new(BlockStore::open(
                Arc::clone(&vfs),
                data_dir,
                config.encryption_key.clone(),
                config.block_cache_bytes,
                Some(&[]),
            )?);

            let wal = Wal::create_fresh(
                vfs.as_ref(),
                data_dir,
                control.wal_generation,
                control.checkpoint_sequence,
                control.wal_anchor_hash,
                config.durability,
                config.encryption_key.clone(),
            )?;
            block_store.bind_active_wal(wal.generation(), wal.file_handle());
            write_control_state(vfs.as_ref(), data_dir, &control)?;

            let core = Arc::new(EngineCore {
                data_dir: data_dir.to_path_buf(),
                vfs,
                block_store,
                state: RwLock::new(EngineState::default()),
                writer: Mutex::new(WriterRuntime {
                    wal,
                    control,
                    durability: config.durability,
                    encryption_key: config.encryption_key,
                }),
                commit_queue: Mutex::new(PendingQueueState::default()),
                active_roots: Arc::new(ActiveRootRegistry::default()),
                maintenance_signal: maintenance_signal.clone(),
            });
            let maintenance = spawn_maintenance_if_enabled(&core, &maintenance_signal, 0)?;

            let engine = Self {
                _maintenance: maintenance,
                core,
                _lock_file: lock_file,
            };
            return Ok((
                engine,
                OpenRecoveryMeta {
                    valid_control_slots,
                    wal_frames_replayed: 0,
                    torn_wal_tail_bytes: 0,
                },
            ));
        }

        // Existing store fast cold-open: skip eager `blocks/` and `segments/` scans
        // and load active `.pseg` files directly from CONTROL's authenticated manifest.
        let block_store = Arc::new(BlockStore::open_existing_fast(
            Arc::clone(&vfs),
            data_dir,
            config.encryption_key.clone(),
            config.block_cache_bytes,
        ));

        if let Some(seg_manifest_id) = control.active_segments_manifest_id {
            let raw = match block_store.get_block(&seg_manifest_id) {
                Ok(bytes) => bytes,
                Err(EngineError::BlockNotFound(_)) => {
                    // Fallback when the manifest block itself was packed into a `.pseg`.
                    block_store.discover_segments()?;
                    block_store.get_block(&seg_manifest_id)?
                }
                Err(err) => return Err(err),
            };
            let manifest: SegmentManifest = serde_json::from_slice(&raw).map_err(|e| {
                EngineError::Corruption(format!("corrupt segment manifest: {e}"))
            })?;
            block_store.load_segments_with_summaries(&manifest.segments, &manifest.summaries)?;
        } else if control.checkpoint_sequence > 0 {
            block_store.discover_segments()?;
        }

        // Load checkpointed directories.
        let mut engine_state = EngineState {
            current_seq: control.checkpoint_sequence,
            wal_tip_hash: control.wal_anchor_hash,
            ..Default::default()
        };

        if let Some(branch_dir_id) = control.branch_directory_block_id {
            let raw = block_store.get_block(&branch_dir_id)?;
            let dir: BranchDirectoryManifest = serde_json::from_slice(&raw).map_err(|e| {
                EngineError::Corruption(format!("corrupt branch directory: {e}"))
            })?;
            for info in dir.branches {
                info.scope.validate()?;
                engine_state
                    .branches
                    .insert((info.scope.clone(), info.name.clone()), info);
            }
        }

        if let Some(snap_dir_id) = control.snapshot_directory_block_id {
            let raw = block_store.get_block(&snap_dir_id)?;
            let dir: SnapshotDirectoryManifest = serde_json::from_slice(&raw).map_err(|e| {
                EngineError::Corruption(format!("corrupt snapshot directory: {e}"))
            })?;
            for pin in dir.pins {
                pin.scope.validate()?;
                engine_state
                    .snapshot_pins
                    .insert((pin.scope.clone(), pin.pin_id.clone()), pin);
            }
            for blob_rec in dir.blobs {
                blob_rec.scope.validate()?;
                engine_state
                    .blobs
                    .insert((blob_rec.scope.clone(), blob_rec.blob_id), blob_rec);
            }
        }

        // Recover & replay active WAL from checkpoint anchor.
        let wal_rec = Wal::recover(
            Arc::clone(&vfs),
            data_dir,
            control.wal_generation,
            control.checkpoint_sequence,
            control.durable_sequence,
            control.wal_anchor_hash,
            config.durability,
            config.encryption_key.clone(),
        )?;

        let initial_wal_bytes = wal_rec.wal.write_offset();
        let active_wal_gen = wal_rec.wal.generation();
        block_store.bind_active_wal(active_wal_gen, wal_rec.wal.file_handle());

        let wal_frames_replayed = wal_rec.frames.len() as u64;
        for frame in wal_rec.frames {
            let (op, locs) =
                decode_wal_record(frame.seq, frame.frame_offset, frame.frame_len, &frame.payload)?;
            if !locs.is_empty() {
                block_store.register_wal_blocks(
                    active_wal_gen,
                    locs.into_iter().map(|(id, loc)| (id, loc, None)).collect(),
                );
            }
            engine_state.apply_wal_op(frame.seq, op);
        }
        engine_state.current_seq = wal_rec.recovered_seq;
        engine_state.wal_tip_hash = wal_rec.tip_hash;

        let core = Arc::new(EngineCore {
            data_dir: data_dir.to_path_buf(),
            vfs,
            block_store,
            state: RwLock::new(engine_state),
            writer: Mutex::new(WriterRuntime {
                wal: wal_rec.wal,
                control,
                durability: config.durability,
                encryption_key: config.encryption_key,
            }),
            commit_queue: Mutex::new(PendingQueueState::default()),
            active_roots: Arc::new(ActiveRootRegistry::default()),
            maintenance_signal: maintenance_signal.clone(),
        });
        let maintenance = spawn_maintenance_if_enabled(&core, &maintenance_signal, initial_wal_bytes)?;

        let engine = Self {
            _maintenance: maintenance,
            core,
            _lock_file: lock_file,
        };

        Ok((
            engine,
            OpenRecoveryMeta {
                valid_control_slots,
                wal_frames_replayed,
                torn_wal_tail_bytes: wal_rec.truncated_tail_bytes,
            },
        ))
    }

    /// Returns this store's immutable UUID.
    pub fn store_uuid(&self) -> Uuid {
        self.core.writer.lock().control.store_uuid
    }

    /// Returns the store's current monotonic WAL sequence number.
    pub fn current_sequence(&self) -> u64 {
        self.core.state.read().current_seq
    }

    /// Returns telemetry counters for automatic background maintenance.
    pub fn maintenance_stats(&self) -> MaintenanceStats {
        self.core
            .maintenance_signal
            .as_ref()
            .map(|sig| sig.stats())
            .unwrap_or_default()
    }

    /// Returns the current byte length of the active uncheckpointed WAL file.
    pub fn wal_size_bytes(&self) -> u64 {
        self.core.wal_size_bytes()
    }

    // ------------------------------------------------------------------------
    // Multi-Tenant O(1) COW Branching
    // ------------------------------------------------------------------------

    /// Creates a new writable branch in `scope` in O(1) time via COW root cloning.
    pub fn create_branch(
        &self,
        scope: &Scope,
        name: &str,
        from: BranchOrigin,
    ) -> Result<BranchInfo> {
        scope.validate()?;
        validate_identifier("branch name", name)?;
        if name == MAIN_BRANCH {
            return Err(EngineError::BranchAlreadyExists {
                scope: scope.to_string(),
                branch: name.to_string(),
            });
        }
        match &from {
            BranchOrigin::Empty => {}
            BranchOrigin::Branch(src_name) => {
                validate_identifier("source branch name", src_name)?;
            }
            BranchOrigin::SnapshotPin(pin_id) => {
                validate_identifier("snapshot pin id", pin_id)?;
            }
        }

        match self.core.submit_group_write(GroupWriteRequest::CreateBranch {
            scope: scope.clone(),
            name: name.to_string(),
            from,
        }) {
            GroupWriteReply::CreateBranch(res) => res,
            _ => unreachable!("mismatched group write reply for CreateBranch"),
        }
    }

    /// Returns metadata for `name` within `scope`.
    pub fn get_branch(&self, scope: &Scope, name: &str) -> Result<BranchInfo> {
        scope.validate()?;
        validate_identifier("branch name", name)?;
        self.core.state.read().resolve_branch(scope, name)
    }

    /// Lists all branches visible in `scope` (always including `"main"`), sorted by name.
    pub fn list_branches(&self, scope: &Scope) -> Result<Vec<BranchInfo>> {
        scope.validate()?;
        let st = self.core.state.read();
        let mut out: BTreeMap<String, BranchInfo> = BTreeMap::new();
        out.insert(MAIN_BRANCH.to_string(), virtual_main_branch(scope));
        for ((s, name), info) in &st.branches {
            if s == scope {
                out.insert(name.clone(), info.clone());
            }
        }
        Ok(out.into_values().collect())
    }

    /// Deletes a non-`"main"` branch in `scope`, requiring CAS equality on `expected_gen`.
    pub fn delete_branch(&self, scope: &Scope, name: &str, expected_gen: u64) -> Result<()> {
        scope.validate()?;
        validate_identifier("branch name", name)?;
        if name == MAIN_BRANCH {
            return Err(EngineError::CannotDeleteMainBranch);
        }

        match self.core.submit_group_write(GroupWriteRequest::DeleteBranch {
            scope: scope.clone(),
            name: name.to_string(),
            expected_gen,
        }) {
            GroupWriteReply::DeleteBranch(res) => res,
            _ => unreachable!("mismatched group write reply for DeleteBranch"),
        }
    }

    // ------------------------------------------------------------------------
    // Lock-Free MVCC Reads & OCC Transactions
    // ------------------------------------------------------------------------

    /// Opens a lock-free MVCC [`ReadSnapshot`] of `branch_name` in `scope`.
    pub fn begin_read(&self, scope: &Scope, branch_name: &str) -> Result<ReadSnapshot> {
        scope.validate()?;
        validate_identifier("branch name", branch_name)?;
        let info = self.core.state.read().resolve_branch(scope, branch_name)?;
        let pin = self.core.active_roots.pin(info.root_block_id);
        Ok(ReadSnapshot {
            block_store: Arc::clone(&self.core.block_store),
            root: info.root_block_id,
            branch_generation: info.generation,
            _pin: pin,
        })
    }

    /// Begins an optimistic read/write transaction on `branch_name` in `scope`.
    pub fn begin_tx(&self, scope: &Scope, branch_name: &str) -> Result<WriteTx> {
        scope.validate()?;
        validate_identifier("branch name", branch_name)?;
        let info = self.core.state.read().resolve_branch(scope, branch_name)?;
        let pin = self.core.active_roots.pin(info.root_block_id);
        Ok(WriteTx {
            scope: scope.clone(),
            branch_name: branch_name.to_string(),
            base_generation: info.generation,
            base_root: info.root_block_id,
            block_store: Arc::clone(&self.core.block_store),
            _pin: pin,
            writes: BTreeMap::new(),
            point_reads: BTreeMap::new(),
            prefix_scans: Vec::new(),
            range_scans: Vec::new(),
            strict_generation: false,
        })
    }

    /// Validates OCC witnesses / CAS generation, builds COW B+Tree pages, logs
    /// to WAL (with inline blocks & concurrent group commit), syncs according to
    /// `Durability`, and atomically advances the branch.
    pub fn commit_tx(&self, tx: WriteTx) -> Result<CommitReceipt> {
        // Pre-compute COW B+Tree pages & sealed block envelopes OUTSIDE the commit
        // lock so concurrent workers on distinct branches scale across CPU cores!
        let precomputed = if !tx.writes.is_empty() {
            let staged =
                cow_btree::apply_batch_staged(&self.core.block_store, tx.base_root, &tx.writes)?;
            let prepared_blocks = self.core.prepare_blocks_for_wal(staged.new_blocks)?;
            Some(PrecomputedCommit {
                expected_root: tx.base_root,
                new_root: staged.new_root,
                prepared_blocks,
            })
        } else {
            None
        };

        match self.core.submit_group_write(GroupWriteRequest::CommitTx {
            tx: Box::new(tx),
            precomputed,
        }) {
            GroupWriteReply::CommitTx(res) => res,
            _ => unreachable!("mismatched group write reply for CommitTx"),
        }
    }

    // ------------------------------------------------------------------------
    // Structural Diff & 3-Way Merge
    // ------------------------------------------------------------------------

    /// Computes a structural COW diff between `from_branch` and `to_branch` in `scope`,
    /// skipping identical subtrees in O(1).
    pub fn diff_branches(
        &self,
        scope: &Scope,
        from_branch: &str,
        to_branch: &str,
    ) -> Result<(Vec<TreeDiff>, DiffStats)> {
        scope.validate()?;
        validate_identifier("from_branch", from_branch)?;
        validate_identifier("to_branch", to_branch)?;

        let (left_root, right_root, _p1, _p2) = {
            let st = self.core.state.read();
            let left = st.resolve_branch(scope, from_branch)?;
            let right = st.resolve_branch(scope, to_branch)?;
            let p1 = self.core.active_roots.pin(left.root_block_id);
            let p2 = self.core.active_roots.pin(right.root_block_id);
            (left.root_block_id, right.root_block_id, p1, p2)
        };

        cow_btree::diff_trees(&self.core.block_store, left_root, right_root)
    }

    /// Performs a 3-way structural COW merge from `src_branch` into `dst_branch` in `scope`.
    pub fn merge_branch(
        &self,
        scope: &Scope,
        src_branch: &str,
        dst_branch: &str,
        policy: ConflictPolicy,
    ) -> Result<MergeOutcome> {
        scope.validate()?;
        validate_identifier("src_branch", src_branch)?;
        validate_identifier("dst_branch", dst_branch)?;

        match self.core.submit_group_write(GroupWriteRequest::MergeBranch {
            scope: scope.clone(),
            src_branch: src_branch.to_string(),
            dst_branch: dst_branch.to_string(),
            policy,
        }) {
            GroupWriteReply::MergeBranch(res) => res,
            _ => unreachable!("mismatched group write reply for MergeBranch"),
        }
    }

    // ------------------------------------------------------------------------
    // Point-in-Time Snapshot Pins (Time-Travel)
    // ------------------------------------------------------------------------

    /// Pins the current immutable root of `branch_name` under `pin_id` for time-travel reads.
    pub fn create_snapshot_pin(
        &self,
        scope: &Scope,
        pin_id: &str,
        branch_name: &str,
    ) -> Result<SnapshotPinInfo> {
        scope.validate()?;
        validate_identifier("snapshot pin id", pin_id)?;
        validate_identifier("branch name", branch_name)?;

        // Fast read-lock pre-check (avoids entering commit queue on idempotent pin checks!).
        if self
            .core
            .state
            .read()
            .snapshot_pins
            .contains_key(&(scope.clone(), pin_id.to_string()))
        {
            return Err(EngineError::SnapshotPinAlreadyExists {
                scope: scope.to_string(),
                pin_id: pin_id.to_string(),
            });
        }

        match self
            .core
            .submit_group_write(GroupWriteRequest::CreateSnapshotPin {
                scope: scope.clone(),
                pin_id: pin_id.to_string(),
                branch_name: branch_name.to_string(),
            }) {
            GroupWriteReply::CreateSnapshotPin(res) => res,
            _ => unreachable!("mismatched group write reply for CreateSnapshotPin"),
        }
    }

    /// Opens a lock-free [`ReadSnapshot`] for a previously created snapshot pin.
    pub fn open_snapshot_pin(&self, scope: &Scope, pin_id: &str) -> Result<ReadSnapshot> {
        scope.validate()?;
        validate_identifier("snapshot pin id", pin_id)?;
        let st = self.core.state.read();
        let pin = st
            .snapshot_pins
            .get(&(scope.clone(), pin_id.to_string()))
            .ok_or_else(|| EngineError::SnapshotPinNotFound {
                scope: scope.to_string(),
                pin_id: pin_id.to_string(),
            })?;
        let active_pin = self.core.active_roots.pin(pin.root_block_id);
        Ok(ReadSnapshot {
            block_store: Arc::clone(&self.core.block_store),
            root: pin.root_block_id,
            branch_generation: 0,
            _pin: active_pin,
        })
    }

    /// Lists all active snapshot pins in `scope`, sorted by `pin_id`.
    pub fn list_snapshot_pins(&self, scope: &Scope) -> Result<Vec<SnapshotPinInfo>> {
        scope.validate()?;
        let st = self.core.state.read();
        Ok(st
            .snapshot_pins
            .iter()
            .filter(|((s, _), _)| s == scope)
            .map(|(_, info)| info.clone())
            .collect())
    }

    /// Releases a snapshot pin so unreferenced blocks become eligible for GC.
    pub fn release_snapshot_pin(&self, scope: &Scope, pin_id: &str) -> Result<()> {
        scope.validate()?;
        validate_identifier("snapshot pin id", pin_id)?;

        match self
            .core
            .submit_group_write(GroupWriteRequest::ReleaseSnapshotPin {
                scope: scope.clone(),
                pin_id: pin_id.to_string(),
            }) {
            GroupWriteReply::ReleaseSnapshotPin(res) => res,
            _ => unreachable!("mismatched group write reply for ReleaseSnapshotPin"),
        }
    }

    // ------------------------------------------------------------------------
    // Content-Addressed Chunked Blobs (Auto-Tracked for GC & Multi-Tenant)
    // ------------------------------------------------------------------------

    /// Stores `data` as content-addressed 1 MiB chunks + manifest and registers
    /// it in `scope` for GC tracking and cross-branch/cross-session deduplication.
    pub fn put_blob(&self, scope: &Scope, data: &[u8]) -> Result<BlobRef> {
        scope.validate()?;
        // Write & sync chunks + manifest block BEFORE logging to WAL!
        let blob_ref = blob::put_blob(&self.core.block_store, data)?;

        if self
            .core
            .state
            .read()
            .blobs
            .contains_key(&(scope.clone(), blob_ref.id))
        {
            return Ok(blob_ref);
        }

        let record = RegisteredBlob {
            scope: scope.clone(),
            blob_id: blob_ref.id,
            total_bytes: blob_ref.total_bytes,
            sha256: blob_ref.sha256,
        };
        match self
            .core
            .submit_group_write(GroupWriteRequest::RegisterBlob { record })
        {
            GroupWriteReply::RegisterBlob(res) => res?,
            _ => unreachable!("mismatched group write reply for RegisterBlob"),
        }
        Ok(blob_ref)
    }

    /// Reads and SHA-256 verifies a blob registered in `scope`.
    pub fn get_blob(&self, scope: &Scope, blob_id: &BlockId) -> Result<Option<Vec<u8>>> {
        scope.validate()?;
        let owned = self
            .core
            .state
            .read()
            .blobs
            .contains_key(&(scope.clone(), *blob_id));
        if !owned {
            return Ok(None);
        }
        Ok(Some(blob::get_blob(&self.core.block_store, blob_id)?))
    }

    /// Reads only the [`BlobRef`] manifest for a blob registered in `scope`.
    pub fn get_blob_ref(&self, scope: &Scope, blob_id: &BlockId) -> Result<Option<BlobRef>> {
        scope.validate()?;
        let owned = self
            .core
            .state
            .read()
            .blobs
            .contains_key(&(scope.clone(), *blob_id));
        if !owned {
            return Ok(None);
        }
        Ok(Some(blob::get_blob_ref(&self.core.block_store, blob_id)?))
    }

    /// Deregisters a blob in `scope` so its unique chunks can be reclaimed by GC.
    pub fn delete_blob(&self, scope: &Scope, blob_id: &BlockId) -> Result<bool> {
        scope.validate()?;
        if !self
            .core
            .state
            .read()
            .blobs
            .contains_key(&(scope.clone(), *blob_id))
        {
            return Ok(false);
        }
        match self.core.submit_group_write(GroupWriteRequest::DeleteBlob {
            scope: scope.clone(),
            blob_id: *blob_id,
        }) {
            GroupWriteReply::DeleteBlob(res) => res,
            _ => unreachable!("mismatched group write reply for DeleteBlob"),
        }
    }

    // ------------------------------------------------------------------------
    // Sync, Checkpoint, Segment Packing & Exact Mark-and-Sweep GC
    // ------------------------------------------------------------------------

    /// Explicitly flushes active WAL writes to durable storage (useful under `Durability::Normal`).
    pub fn sync(&self) -> Result<()> {
        let writer = self.core.writer.lock();
        writer.wal.sync()
    }

    /// Materializes current branch/snapshot/segment manifests, rotates the WAL,
    /// and writes the next alternating `CONTROL` superblock slot.
    pub fn checkpoint(&self) -> Result<CheckpointReport> {
        self.core.checkpoint()
    }

    /// Packs loose and WAL-resident content-addressed blocks into an immutable
    /// `.pseg` segment, checkpoints `CONTROL`'s segment manifest, and removes the
    /// now-packed loose files.
    pub fn pack_segments(&self) -> Result<PackReport> {
        self.core.pack_segments()
    }

    /// Exact mark-and-sweep garbage collection across ALL live branches (including
    /// 3-way merge-base roots), ALL snapshot pins, ALL open in-memory snapshots,
    /// ALL registered blobs, and `CONTROL` manifest blocks.
    pub fn collect_garbage(&self) -> Result<GcReport> {
        self.core.collect_garbage()
    }

    // ------------------------------------------------------------------------
    // Incremental Backup & Restore
    // ------------------------------------------------------------------------

    /// Performs a crash-safe incremental backup into `target_dir` using [`RealVfs`].
    ///
    /// Immutable content-addressed `.blk` and `.pseg` files already present in
    /// `target_dir` are skipped without re-copying.
    pub fn backup_incremental(&self, target_dir: impl AsRef<Path>) -> Result<BackupReport> {
        self.backup_incremental_with_vfs(target_dir.as_ref(), Arc::new(RealVfs::new()))
    }

    /// Performs an incremental backup into `target_dir` on `target_vfs`.
    pub fn backup_incremental_with_vfs(
        &self,
        target_dir: &Path,
        target_vfs: Arc<dyn Vfs>,
    ) -> Result<BackupReport> {
        let mut writer = self.core.writer.lock();
        // Checkpoint so backup captures a clean, self-contained CONTROL + empty WAL + blocks/segments.
        self.core.checkpoint_locked(&mut writer)?;

        target_vfs.create_dir_all(&target_dir.join("blocks"))?;
        target_vfs.create_dir_all(&target_dir.join("segments"))?;
        target_vfs.sync_directory(&target_dir.join("blocks"))?;
        target_vfs.sync_directory(&target_dir.join("segments"))?;
        target_vfs.sync_directory(target_dir)?;

        let mut report = BackupReport {
            store_uuid: writer.control.store_uuid,
            control_generation: writer.control.generation,
            durable_sequence: writer.control.durable_sequence,
            blocks_copied: 0,
            blocks_skipped: 0,
            segments_copied: 0,
            segments_skipped: 0,
            bytes_copied: 0,
            bytes_skipped: 0,
        };

        // 1. Copy only missing immutable loose blocks.
        let mut created_buckets: BTreeSet<String> = BTreeSet::new();
        for (bucket, file_name, src_path) in self.core.block_store.list_loose_files()? {
            let dst_bucket = target_dir.join("blocks").join(&bucket);
            if !target_vfs.exists(&dst_bucket)? {
                target_vfs.create_dir_all(&dst_bucket)?;
                created_buckets.insert(bucket.clone());
            }
            let dst_path = dst_bucket.join(&file_name);
            let src_len = self.core.vfs.metadata(&src_path)?.len;
            if target_vfs.exists(&dst_path)? && target_vfs.metadata(&dst_path)?.len == src_len {
                report.blocks_skipped += 1;
                report.bytes_skipped += src_len;
                continue;
            }
            let bytes = read_file_all(self.core.vfs.as_ref(), &src_path)?;
            write_file_atomic(target_vfs.as_ref(), &dst_path, &bytes)?;
            report.blocks_copied += 1;
            report.bytes_copied += bytes.len() as u64;
        }
        if !created_buckets.is_empty() {
            target_vfs.sync_directory(&target_dir.join("blocks"))?;
        }

        // 2. Copy only missing immutable active packed segments.
        for (seg_name, src_path) in self.core.block_store.list_active_segment_files() {
            let dst_path = target_dir.join("segments").join(&seg_name);
            let src_len = self.core.vfs.metadata(&src_path)?.len;
            if target_vfs.exists(&dst_path)? && target_vfs.metadata(&dst_path)?.len == src_len {
                report.segments_skipped += 1;
                report.bytes_skipped += src_len;
                continue;
            }
            let bytes = read_file_all(self.core.vfs.as_ref(), &src_path)?;
            write_file_atomic(target_vfs.as_ref(), &dst_path, &bytes)?;
            report.segments_copied += 1;
            report.bytes_copied += bytes.len() as u64;
        }

        // 3. Copy active WAL file.
        let wal_name = Wal::file_name(writer.control.wal_generation);
        let src_wal = self.core.data_dir.join(&wal_name);
        let wal_bytes = read_file_all(self.core.vfs.as_ref(), &src_wal)?;
        write_file_atomic(target_vfs.as_ref(), &target_dir.join(&wal_name), &wal_bytes)?;
        report.bytes_copied += wal_bytes.len() as u64;

        // 4. Copy CONTROL last (atomic commit point of the backup!).
        let ctrl_bytes = read_file_all(self.core.vfs.as_ref(), &control_path(&self.core.data_dir))?;
        let control_blake3_hex = blake3::hash(&ctrl_bytes).to_hex().to_string();
        write_file_atomic(target_vfs.as_ref(), &control_path(target_dir), &ctrl_bytes)?;
        report.bytes_copied += ctrl_bytes.len() as u64;

        // 5. Write human-readable backup manifest.
        let manifest = BackupManifestFile {
            store_uuid: report.store_uuid,
            control_generation: report.control_generation,
            durable_sequence: report.durable_sequence,
            control_blake3_hex,
            blocks_copied: report.blocks_copied,
            blocks_skipped: report.blocks_skipped,
            segments_copied: report.segments_copied,
            segments_skipped: report.segments_skipped,
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| {
            EngineError::BackupError(format!("serialize backup manifest failed: {e}"))
        })?;
        write_file_atomic(
            target_vfs.as_ref(),
            &target_dir.join(BACKUP_MANIFEST_NAME),
            &manifest_bytes,
        )?;

        Ok(report)
    }

    /// Verifies `backup_dir` offline (read-only!) and restores a clean runnable
    /// store into empty `target_dir`.
    pub fn restore_backup(
        backup_dir: impl AsRef<Path>,
        target_dir: impl AsRef<Path>,
        key: Option<EncryptionKey>,
    ) -> Result<RestoreReport> {
        let vfs: Arc<dyn Vfs> = Arc::new(RealVfs::new());
        Self::restore_backup_with_vfs(
            backup_dir.as_ref(),
            Arc::clone(&vfs),
            target_dir.as_ref(),
            vfs,
            key,
        )
    }

    /// VFS-parameterized backup restoration.
    pub fn restore_backup_with_vfs(
        backup_dir: &Path,
        backup_vfs: Arc<dyn Vfs>,
        target_dir: &Path,
        target_vfs: Arc<dyn Vfs>,
        key: Option<EncryptionKey>,
    ) -> Result<RestoreReport> {
        if target_vfs.exists(target_dir)? && !target_vfs.read_dir(target_dir)?.is_empty() {
            return Err(EngineError::BackupError(format!(
                "restore target directory is not empty: {}",
                target_dir.display()
            )));
        }

        // Fail-closed: verify backup integrity completely via ReadOnlyShadowVfs BEFORE restoring!
        let verify = Self::verify_offline_with_vfs(backup_dir, Arc::clone(&backup_vfs), key)?;

        // Check backup manifest checksum if present.
        let manifest_path = backup_dir.join(BACKUP_MANIFEST_NAME);
        let ctrl_bytes = read_file_all(backup_vfs.as_ref(), &control_path(backup_dir))?;
        if backup_vfs.exists(&manifest_path)? {
            let raw = read_file_all(backup_vfs.as_ref(), &manifest_path)?;
            let manifest: BackupManifestFile = serde_json::from_slice(&raw).map_err(|e| {
                EngineError::BackupError(format!("corrupt backup manifest: {e}"))
            })?;
            let actual_hex = blake3::hash(&ctrl_bytes).to_hex().to_string();
            if actual_hex != manifest.control_blake3_hex {
                return Err(EngineError::BackupError(
                    "CONTROL checksum mismatch with BACKUP_MANIFEST.json".into(),
                ));
            }
        }

        target_vfs.create_dir_all(&target_dir.join("blocks"))?;
        target_vfs.create_dir_all(&target_dir.join("segments"))?;

        let mut files_restored = 0u64;
        let mut bytes_restored = 0u64;

        // Copy blocks/<xx>/*.blk
        let src_blocks = backup_dir.join("blocks");
        if backup_vfs.exists(&src_blocks)? {
            for bucket in backup_vfs.read_dir(&src_blocks)? {
                if bucket.kind != crate::vfs::FileKind::Directory {
                    continue;
                }
                let dst_bucket = target_dir.join("blocks").join(&bucket.file_name);
                target_vfs.create_dir_all(&dst_bucket)?;
                for file in backup_vfs.read_dir(&bucket.path)? {
                    if file.kind == crate::vfs::FileKind::File && file.file_name.ends_with(".blk") {
                        let bytes = read_file_all(backup_vfs.as_ref(), &file.path)?;
                        write_file_atomic(
                            target_vfs.as_ref(),
                            &dst_bucket.join(&file.file_name),
                            &bytes,
                        )?;
                        files_restored += 1;
                        bytes_restored += bytes.len() as u64;
                    }
                }
            }
            target_vfs.sync_directory(&target_dir.join("blocks"))?;
        }

        // Copy segments/*.pseg
        let src_segs = backup_dir.join("segments");
        if backup_vfs.exists(&src_segs)? {
            for file in backup_vfs.read_dir(&src_segs)? {
                if file.kind == crate::vfs::FileKind::File && file.file_name.ends_with(".pseg") {
                    let bytes = read_file_all(backup_vfs.as_ref(), &file.path)?;
                    write_file_atomic(
                        target_vfs.as_ref(),
                        &target_dir.join("segments").join(&file.file_name),
                        &bytes,
                    )?;
                    files_restored += 1;
                    bytes_restored += bytes.len() as u64;
                }
            }
            target_vfs.sync_directory(&target_dir.join("segments"))?;
        }

        // Copy active WAL and CONTROL.
        let rec = read_control_state(backup_vfs.as_ref(), backup_dir)?
            .ok_or_else(|| EngineError::ControlCorrupted("missing CONTROL in backup".into()))?;
        let wal_name = Wal::file_name(rec.state.wal_generation);
        let src_wal = backup_dir.join(&wal_name);
        if backup_vfs.exists(&src_wal)? {
            let wal_bytes = read_file_all(backup_vfs.as_ref(), &src_wal)?;
            write_file_atomic(target_vfs.as_ref(), &target_dir.join(&wal_name), &wal_bytes)?;
            files_restored += 1;
            bytes_restored += wal_bytes.len() as u64;
        }

        write_file_atomic(target_vfs.as_ref(), &control_path(target_dir), &ctrl_bytes)?;
        files_restored += 1;
        bytes_restored += ctrl_bytes.len() as u64;
        target_vfs.sync_directory(target_dir)?;

        Ok(RestoreReport {
            store_uuid: verify.store_uuid,
            control_generation: verify.control_generation,
            durable_sequence: verify.durable_sequence,
            files_restored,
            bytes_restored,
        })
    }

    // ------------------------------------------------------------------------
    // Offline Verify & Salvage (ReadOnlyShadowVfs — ZERO Source Disk Writes!)
    // ------------------------------------------------------------------------

    /// Verifies every superblock slot, WAL frame, packed segment, B+Tree page,
    /// and chunked blob in `data_dir` WITHOUT mutating a single byte of `data_dir`.
    pub fn verify_offline(
        data_dir: impl AsRef<Path>,
        key: Option<EncryptionKey>,
    ) -> Result<VerifyReport> {
        Self::verify_offline_with_vfs(data_dir.as_ref(), Arc::new(RealVfs::new()), key)
    }

    /// VFS-parameterized offline verification wrapped in [`ReadOnlyShadowVfs`].
    pub fn verify_offline_with_vfs(
        data_dir: &Path,
        source_vfs: Arc<dyn Vfs>,
        key: Option<EncryptionKey>,
    ) -> Result<VerifyReport> {
        let shadow = Arc::new(ReadOnlyShadowVfs::new(source_vfs));
        if !shadow.exists(&control_path(data_dir))? {
            return Err(EngineError::ControlCorrupted(format!(
                "{CONTROL_FILE_NAME} not found in {}",
                data_dir.display()
            )));
        }

        let (engine, meta) = Self::open_internal(
            data_dir,
            shadow,
            EngineConfig {
                durability: Durability::Strict,
                encryption_key: key,
                block_cache_bytes: 0, // Force direct disk verification.
                auto_maintenance: false,
            },
        )?;

        let segments_verified = engine.core.block_store.verify_active_segments()?;
        let mut verified_blocks: HashSet<BlockId> = HashSet::new();

        let (control_gen, durable_seq, store_uuid) = {
            let w = engine.core.writer.lock();
            for id in [
                w.control.branch_directory_block_id,
                w.control.snapshot_directory_block_id,
                w.control.active_segments_manifest_id,
            ]
            .into_iter()
            .flatten()
            {
                if verified_blocks.insert(id) {
                    let _ = engine.core.block_store.get_block_uncached(&id)?;
                }
            }
            (
                w.control.generation,
                w.control.durable_sequence,
                w.control.store_uuid,
            )
        };

        let (branches, pins, blobs) = {
            let st = engine.core.state.read();
            (
                st.branches.values().cloned().collect::<Vec<_>>(),
                st.snapshot_pins.values().cloned().collect::<Vec<_>>(),
                st.blobs.values().cloned().collect::<Vec<_>>(),
            )
        };

        for branch in &branches {
            cow_btree::verify_tree(
                &engine.core.block_store,
                branch.root_block_id,
                &mut verified_blocks,
            )?;
            if branch.base_root_block_id != branch.root_block_id {
                cow_btree::verify_tree(
                    &engine.core.block_store,
                    branch.base_root_block_id,
                    &mut verified_blocks,
                )?;
            }
        }
        for pin in &pins {
            cow_btree::verify_tree(
                &engine.core.block_store,
                pin.root_block_id,
                &mut verified_blocks,
            )?;
        }
        for blob_rec in &blobs {
            blob::verify_blob(
                &engine.core.block_store,
                &blob_rec.blob_id,
                &mut verified_blocks,
            )?;
        }

        Ok(VerifyReport {
            store_uuid,
            control_generation: control_gen,
            durable_sequence: durable_seq,
            valid_control_slots: meta.valid_control_slots,
            wal_frames_replayed: meta.wal_frames_replayed,
            torn_wal_tail_bytes: meta.torn_wal_tail_bytes,
            branches_verified: branches.len() as u64,
            snapshot_pins_verified: pins.len() as u64,
            blobs_verified: blobs.len() as u64,
            blocks_verified: verified_blocks.len() as u64,
            segments_verified,
        })
    }

    /// Salvages all intact branches, snapshot pins, and blobs from `data_dir`
    /// (read strictly through [`ReadOnlyShadowVfs`], zero source mutations!)
    /// into a brand-new, clean, compacted store at `output_dir`.
    pub fn salvage_offline(
        data_dir: impl AsRef<Path>,
        output_dir: impl AsRef<Path>,
        key: Option<EncryptionKey>,
    ) -> Result<SalvageReport> {
        let vfs: Arc<dyn Vfs> = Arc::new(RealVfs::new());
        Self::salvage_offline_with_vfs(
            data_dir.as_ref(),
            Arc::clone(&vfs),
            output_dir.as_ref(),
            vfs,
            key,
        )
    }

    /// VFS-parameterized offline salvage wrapping `source_vfs` in [`ReadOnlyShadowVfs`].
    pub fn salvage_offline_with_vfs(
        data_dir: &Path,
        source_vfs: Arc<dyn Vfs>,
        output_dir: &Path,
        target_vfs: Arc<dyn Vfs>,
        key: Option<EncryptionKey>,
    ) -> Result<SalvageReport> {
        if target_vfs.exists(output_dir)? && !target_vfs.read_dir(output_dir)?.is_empty() {
            return Err(EngineError::BackupError(format!(
                "salvage output directory is not empty: {}",
                output_dir.display()
            )));
        }

        let shadow = Arc::new(ReadOnlyShadowVfs::new(source_vfs));
        let (src_engine, _) = Self::open_internal(
            data_dir,
            shadow,
            EngineConfig {
                durability: Durability::Strict,
                encryption_key: key.clone(),
                block_cache_bytes: 0,
                auto_maintenance: false,
            },
        )?;

        let dst_engine = Self::open_with_vfs(
            output_dir,
            target_vfs,
            EngineConfig {
                durability: Durability::Strict,
                encryption_key: key,
                block_cache_bytes: DEFAULT_BLOCK_CACHE_BYTES,
                auto_maintenance: false,
            },
        )?;

        let mut report = SalvageReport {
            branches_salvaged: 0,
            branches_corrupted: 0,
            snapshot_pins_salvaged: 0,
            blobs_salvaged: 0,
            blobs_corrupted: 0,
            keys_salvaged: 0,
        };

        let (branches, pins, blobs) = {
            let st = src_engine.core.state.read();
            (
                st.branches.values().cloned().collect::<Vec<_>>(),
                st.snapshot_pins.values().cloned().collect::<Vec<_>>(),
                st.blobs.values().cloned().collect::<Vec<_>>(),
            )
        };

        // Salvage branches one by one (best-effort isolation if a specific branch is damaged).
        for branch in &branches {
            let mut verified = HashSet::new();
            let scan_res = cow_btree::verify_tree(
                &src_engine.core.block_store,
                branch.root_block_id,
                &mut verified,
            )
            .and_then(|_| {
                cow_btree::scan_range(
                    &src_engine.core.block_store,
                    branch.root_block_id,
                    None,
                    None,
                    None,
                )
            });

            match scan_res {
                Ok(rows) => {
                    if branch.name != MAIN_BRANCH {
                        dst_engine.create_branch(
                            &branch.scope,
                            &branch.name,
                            BranchOrigin::Empty,
                        )?;
                    }
                    if !rows.is_empty() {
                        let mut tx = dst_engine.begin_tx(&branch.scope, &branch.name)?;
                        for (k, v) in &rows {
                            tx.put(k.clone(), v.clone());
                        }
                        dst_engine.commit_tx(tx)?;
                        report.keys_salvaged += rows.len() as u64;
                    }
                    report.branches_salvaged += 1;
                }
                Err(_) => {
                    report.branches_corrupted += 1;
                }
            }
        }

        // Salvage intact snapshot pins.
        for pin in &pins {
            let mut verified = HashSet::new();
            if cow_btree::verify_tree(
                &src_engine.core.block_store,
                pin.root_block_id,
                &mut verified,
            )
            .is_ok()
            {
                if let Ok(rows) = cow_btree::scan_range(
                    &src_engine.core.block_store,
                    pin.root_block_id,
                    None,
                    None,
                    None,
                ) {
                    let temp_branch = format!("__salvage_pin_{}", uuid::Uuid::new_v4().simple());
                    dst_engine.create_branch(&pin.scope, &temp_branch, BranchOrigin::Empty)?;
                    if !rows.is_empty() {
                        let mut tx = dst_engine.begin_tx(&pin.scope, &temp_branch)?;
                        for (k, v) in rows {
                            tx.put(k, v);
                        }
                        dst_engine.commit_tx(tx)?;
                    }
                    dst_engine.create_snapshot_pin(&pin.scope, &pin.pin_id, &temp_branch)?;
                    let binfo = dst_engine.get_branch(&pin.scope, &temp_branch)?;
                    dst_engine.delete_branch(&pin.scope, &temp_branch, binfo.generation)?;
                    report.snapshot_pins_salvaged += 1;
                }
            }
        }

        // Salvage intact blobs.
        for blob_rec in &blobs {
            match blob::get_blob(&src_engine.core.block_store, &blob_rec.blob_id) {
                Ok(bytes) => {
                    let _ = dst_engine.put_blob(&blob_rec.scope, &bytes)?;
                    report.blobs_salvaged += 1;
                }
                Err(_) => {
                    report.blobs_corrupted += 1;
                }
            }
        }

        dst_engine.collect_garbage()?;
        Ok(report)
    }
}

fn spawn_maintenance_if_enabled(
    core: &Arc<EngineCore>,
    signal: &Option<Arc<MaintenanceSignal>>,
    initial_wal_bytes: u64,
) -> Result<Option<MaintenanceWorker>> {
    let Some(sig) = signal else {
        return Ok(None);
    };
    if initial_wal_bytes >= WAL_ROTATION_BYTES {
        sig.notify();
    }
    let core_clone = Arc::clone(core);
    let worker = MaintenanceWorker::spawn(Arc::clone(sig), move |s| {
        core_clone.run_background_maintenance_cycle(s);
    })?;
    Ok(Some(worker))
}

impl EngineCore {
    pub(crate) fn wal_size_bytes(&self) -> u64 {
        self.writer.lock().wal.write_offset()
    }

    fn run_background_maintenance_cycle(&self, signal: &MaintenanceSignal) {
        while !signal.is_shutdown() {
            let wal_bytes_before = self.wal_size_bytes();
            if wal_bytes_before < WAL_ROTATION_BYTES {
                break;
            }

            // Pack WAL-resident & loose blocks directly into an immutable `.pseg` segment
            // and checkpoint CONTROL (rotating & unlinking the large WAL without loose churn).
            match self.pack_segments() {
                Ok(pack) => {
                    if pack.segment_name.is_some() {
                        signal.record_checkpoint(wal_bytes_before);
                        signal.record_pack();
                    } else {
                        if self.checkpoint().is_ok() {
                            signal.record_checkpoint(wal_bytes_before);
                        }
                        if pack.loose_files_removed > 0 {
                            signal.record_pack();
                        }
                    }
                }
                Err(_) => {
                    if self.checkpoint().is_ok() {
                        signal.record_checkpoint(wal_bytes_before);
                    }
                    break;
                }
            }

            if signal.is_shutdown() {
                break;
            }

            if self.collect_garbage().is_ok() {
                signal.record_gc();
            }
        }
    }

    fn validate_occ_witnesses(&self, tx: &WriteTx, current_root: Option<BlockId>) -> Result<()> {
        // 1. Point-read set check.
        for (key, expected_val) in &tx.point_reads {
            let actual = cow_btree::get(&self.block_store, current_root, key)?;
            if &actual != expected_val {
                return Err(EngineError::OccConflict {
                    branch: tx.branch_name.clone(),
                    reason: format!("point-read key changed concurrently ({} bytes)", key.len()),
                });
            }
        }
        // 2. Prefix scan phantom check.
        for pw in &tx.prefix_scans {
            let actual = cow_btree::scan_prefix(&self.block_store, current_root, &pw.prefix)?;
            if actual != pw.observed {
                return Err(EngineError::OccConflict {
                    branch: tx.branch_name.clone(),
                    reason: format!(
                        "prefix scan phantom conflict ({} bytes)",
                        pw.prefix.len()
                    ),
                });
            }
        }
        // 3. Range scan phantom check.
        for rw in &tx.range_scans {
            let actual = cow_btree::scan_range(
                &self.block_store,
                current_root,
                rw.start.as_deref(),
                rw.end.as_deref(),
                rw.limit,
            )?;
            if actual != rw.observed {
                return Err(EngineError::OccConflict {
                    branch: tx.branch_name.clone(),
                    reason: "range scan phantom conflict".into(),
                });
            }
        }
        // 4. Write-write conflict check against keys modified since tx.base_root.
        for key in tx.writes.keys() {
            let base_v = cow_btree::get(&self.block_store, tx.base_root, key)?;
            let curr_v = cow_btree::get(&self.block_store, current_root, key)?;
            if base_v != curr_v {
                return Err(EngineError::OccConflict {
                    branch: tx.branch_name.clone(),
                    reason: format!("write-write conflict on key ({} bytes)", key.len()),
                });
            }
        }
        Ok(())
    }

    fn prepare_blocks_for_wal(
        &self,
        raw_blocks: Vec<(BlockId, Vec<u8>)>,
    ) -> Result<Vec<PreparedBlock>> {
        let mut out = Vec::with_capacity(raw_blocks.len());
        let mut seen = HashSet::with_capacity(raw_blocks.len());
        for (id, plaintext) in raw_blocks {
            if !seen.insert(id) || self.block_store.is_persisted(&id)? {
                continue;
            }
            let envelope = self.block_store.encode_envelope(&id, &plaintext)?;
            out.push(PreparedBlock {
                id,
                plaintext,
                envelope,
            });
        }
        Ok(out)
    }

    fn submit_group_write(&self, request: GroupWriteRequest) -> GroupWriteReply {
        let slot = Arc::new(ReplySlot::new());
        let become_leader = {
            let mut q = self.commit_queue.lock();
            q.pending.push_back(QueuedWrite {
                request,
                slot: Arc::clone(&slot),
            });
            if !q.leader_active {
                q.leader_active = true;
                true
            } else {
                false
            }
        };

        if become_leader {
            self.run_as_leader();
        }

        loop {
            match slot.wait_for_event() {
                SlotEvent::Done(reply) => return reply,
                SlotEvent::PromotedToLeader => {
                    self.run_as_leader();
                }
            }
        }
    }

    fn run_as_leader(&self) {
        struct LeaderDropGuard<'a> {
            queue: &'a Mutex<PendingQueueState>,
            handed_off: bool,
        }
        impl Drop for LeaderDropGuard<'_> {
            fn drop(&mut self) {
                if !self.handed_off {
                    let mut q = self.queue.lock();
                    if let Some(front) = q.pending.front() {
                        front.slot.promote_to_leader();
                    } else {
                        q.leader_active = false;
                    }
                }
            }
        }

        let wal_bytes_after = {
            let mut guard = LeaderDropGuard {
                queue: &self.commit_queue,
                handed_off: false,
            };

            let mut writer = self.writer.lock();

            let batch: Vec<QueuedWrite> = {
                let mut q = self.commit_queue.lock();
                q.pending.drain(..).collect()
            };

            if !batch.is_empty() {
                self.execute_commit_batch(&mut writer, batch);
            }
            let wal_bytes = writer.wal.write_offset();

            // Hand off leadership to the next waiting thread (if any arrived while we
            // were in `sync_data()`), then drop `writer` so this thread returns IMMEDIATELY.
            {
                let mut q = self.commit_queue.lock();
                if let Some(front) = q.pending.front() {
                    front.slot.promote_to_leader();
                } else {
                    q.leader_active = false;
                }
                guard.handed_off = true;
            }
            wal_bytes
        };

        if let Some(ref sig) = self.maintenance_signal {
            if wal_bytes_after >= WAL_ROTATION_BYTES {
                sig.notify();
            }
        }
    }

    fn execute_commit_batch(&self, writer: &mut WriterRuntime, mut pending: Vec<QueuedWrite>) {
        // Loop in sub-batches if two queued ops in the same wave touch overlapping
        // branches/pins/blobs so the second sees the first's committed blocks cleanly.
        while !pending.is_empty() {
            let mut deferred: Vec<QueuedWrite> = Vec::new();
            let mut modified_branches: HashSet<(Scope, String)> = HashSet::new();
            let mut read_branches: HashSet<(Scope, String)> = HashSet::new();
            let mut modified_pins: HashSet<(Scope, String)> = HashSet::new();
            let mut read_pins: HashSet<(Scope, String)> = HashSet::new();
            let mut modified_blobs: HashSet<(Scope, BlockId)> = HashSet::new();

            let mut staged_entries: Vec<StagedWalEntry> = Vec::with_capacity(pending.len());
            let mut wal_payloads: Vec<Vec<u8>> = Vec::with_capacity(pending.len());
            let mut batch_inlined_blocks: HashSet<BlockId> = HashSet::new();
            let mut next_seq = writer.wal.last_seq();

            for item in pending {
                // Check intra-batch dependency conflicts; defer conflicting second op to next sub-batch.
                let conflicts_with_wave = match &item.request {
                    GroupWriteRequest::CommitTx { tx, .. } => {
                        let key = (tx.scope.clone(), tx.branch_name.clone());
                        modified_branches.contains(&key) || read_branches.contains(&key)
                    }
                    GroupWriteRequest::CreateBranch { scope, name, from } => {
                        let dst_key = (scope.clone(), name.clone());
                        let dst_hit =
                            modified_branches.contains(&dst_key) || read_branches.contains(&dst_key);
                        let src_hit = match from {
                            BranchOrigin::Empty => false,
                            BranchOrigin::Branch(src) => {
                                modified_branches.contains(&(scope.clone(), src.clone()))
                            }
                            BranchOrigin::SnapshotPin(pin) => {
                                modified_pins.contains(&(scope.clone(), pin.clone()))
                            }
                        };
                        dst_hit || src_hit
                    }
                    GroupWriteRequest::DeleteBranch { scope, name, .. } => {
                        let key = (scope.clone(), name.clone());
                        modified_branches.contains(&key) || read_branches.contains(&key)
                    }
                    GroupWriteRequest::MergeBranch {
                        scope,
                        src_branch,
                        dst_branch,
                        ..
                    } => {
                        let src_key = (scope.clone(), src_branch.clone());
                        let dst_key = (scope.clone(), dst_branch.clone());
                        modified_branches.contains(&src_key)
                            || read_branches.contains(&src_key)
                            || modified_branches.contains(&dst_key)
                            || read_branches.contains(&dst_key)
                    }
                    GroupWriteRequest::CreateSnapshotPin {
                        scope,
                        pin_id,
                        branch_name,
                    } => {
                        let pkey = (scope.clone(), pin_id.clone());
                        let bkey = (scope.clone(), branch_name.clone());
                        modified_pins.contains(&pkey)
                            || read_pins.contains(&pkey)
                            || modified_branches.contains(&bkey)
                    }
                    GroupWriteRequest::ReleaseSnapshotPin { scope, pin_id } => {
                        let pkey = (scope.clone(), pin_id.clone());
                        modified_pins.contains(&pkey) || read_pins.contains(&pkey)
                    }
                    GroupWriteRequest::RegisterBlob { record } => {
                        modified_blobs.contains(&(record.scope.clone(), record.blob_id))
                    }
                    GroupWriteRequest::DeleteBlob { scope, blob_id } => {
                        modified_blobs.contains(&(scope.clone(), *blob_id))
                    }
                };

                if conflicts_with_wave {
                    deferred.push(item);
                    continue;
                }

                let QueuedWrite { request, slot } = item;
                match request {
                    GroupWriteRequest::CommitTx { tx, precomputed } => {
                        let res: Result<Option<(WalOp, Vec<PreparedBlock>, StagedReplyBuilder)>> =
                            (|| {
                                let (current_gen, current_root, current_seq) = {
                                    let st = self.state.read();
                                    let info = st.resolve_branch(&tx.scope, &tx.branch_name)?;
                                    (info.generation, info.root_block_id, st.current_seq)
                                };

                                if current_gen != tx.base_generation {
                                    if tx.strict_generation {
                                        return Err(EngineError::GenerationMismatch {
                                            branch: tx.branch_name.clone(),
                                            expected: tx.base_generation,
                                            actual: current_gen,
                                        });
                                    }
                                    self.validate_occ_witnesses(&tx, current_root)?;
                                }

                                if tx.writes.is_empty() {
                                    slot.complete(GroupWriteReply::CommitTx(Ok(CommitReceipt {
                                        sequence: current_seq,
                                        branch_generation: current_gen,
                                        root_block_id: current_root,
                                        keys_written: 0,
                                    })));
                                    return Ok(None);
                                }

                                let (new_root, prepared_blocks) = match precomputed {
                                    Some(pre)
                                        if current_gen == tx.base_generation
                                            && current_root == pre.expected_root =>
                                    {
                                        (pre.new_root, pre.prepared_blocks)
                                    }
                                    _ => {
                                        let staged = cow_btree::apply_batch_staged(
                                            &self.block_store,
                                            current_root,
                                            &tx.writes,
                                        )?;
                                        let prepped =
                                            self.prepare_blocks_for_wal(staged.new_blocks)?;
                                        (staged.new_root, prepped)
                                    }
                                };

                                let new_generation = current_gen + 1;
                                let keys_written = tx.writes.len();
                                let bkey = (tx.scope.clone(), tx.branch_name.clone());
                                modified_branches.insert(bkey);

                                let op = WalOp::CommitBranch {
                                    scope: tx.scope,
                                    branch: tx.branch_name,
                                    new_generation,
                                    new_root,
                                };
                                Ok(Some((
                                    op,
                                    prepared_blocks,
                                    StagedReplyBuilder::CommitTx {
                                        branch_generation: new_generation,
                                        root_block_id: new_root,
                                        keys_written,
                                    },
                                )))
                            })();

                        match res {
                            Ok(Some((op, blocks, rb))) => {
                                if let Err(e) = self.stage_wal_frame(
                                    op,
                                    blocks,
                                    rb,
                                    slot,
                                    &mut next_seq,
                                    &mut batch_inlined_blocks,
                                    &mut wal_payloads,
                                    &mut staged_entries,
                                ) {
                                    let _ = e;
                                }
                            }
                            Ok(None) => {}
                            Err(err) => slot.complete(GroupWriteReply::CommitTx(Err(err))),
                        }
                    }

                    GroupWriteRequest::CreateBranch { scope, name, from } => {
                        let res: Result<(WalOp, StagedReplyBuilder)> = (|| {
                            let (root_block_id, parent_branch) = {
                                let st = self.state.read();
                                if st.branches.contains_key(&(scope.clone(), name.clone())) {
                                    return Err(EngineError::BranchAlreadyExists {
                                        scope: scope.to_string(),
                                        branch: name.clone(),
                                    });
                                }
                                match from {
                                    BranchOrigin::Empty => (None, None),
                                    BranchOrigin::Branch(src_name) => {
                                        let src = st.resolve_branch(&scope, &src_name)?;
                                        read_branches.insert((scope.clone(), src_name.clone()));
                                        (src.root_block_id, Some(src_name))
                                    }
                                    BranchOrigin::SnapshotPin(pin_id) => {
                                        let pin = st
                                            .snapshot_pins
                                            .get(&(scope.clone(), pin_id.clone()))
                                            .ok_or_else(|| EngineError::SnapshotPinNotFound {
                                                scope: scope.to_string(),
                                                pin_id: pin_id.clone(),
                                            })?;
                                        read_pins.insert((scope.clone(), pin_id));
                                        (pin.root_block_id, Some(pin.source_branch.clone()))
                                    }
                                }
                            };

                            let assigned_seq = next_seq + 1;
                            let info = BranchInfo {
                                scope: scope.clone(),
                                name: name.clone(),
                                generation: 1,
                                root_block_id,
                                parent_branch,
                                base_root_block_id: root_block_id,
                                created_seq: assigned_seq,
                                updated_seq: assigned_seq,
                            };
                            modified_branches.insert((scope, name));
                            Ok((
                                WalOp::CreateBranch { info: info.clone() },
                                StagedReplyBuilder::CreateBranch { info },
                            ))
                        })();

                        match res {
                            Ok((op, rb)) => {
                                let _ = self.stage_wal_frame(
                                    op,
                                    Vec::new(),
                                    rb,
                                    slot,
                                    &mut next_seq,
                                    &mut batch_inlined_blocks,
                                    &mut wal_payloads,
                                    &mut staged_entries,
                                );
                            }
                            Err(err) => slot.complete(GroupWriteReply::CreateBranch(Err(err))),
                        }
                    }

                    GroupWriteRequest::DeleteBranch {
                        scope,
                        name,
                        expected_gen,
                    } => {
                        let res: Result<WalOp> = (|| {
                            let st = self.state.read();
                            let info = st.resolve_branch(&scope, &name)?;
                            if info.generation != expected_gen {
                                return Err(EngineError::GenerationMismatch {
                                    branch: name.clone(),
                                    expected: expected_gen,
                                    actual: info.generation,
                                });
                            }
                            modified_branches.insert((scope.clone(), name.clone()));
                            Ok(WalOp::DeleteBranch {
                                scope,
                                branch: name,
                            })
                        })();

                        match res {
                            Ok(op) => {
                                let _ = self.stage_wal_frame(
                                    op,
                                    Vec::new(),
                                    StagedReplyBuilder::DeleteBranch,
                                    slot,
                                    &mut next_seq,
                                    &mut batch_inlined_blocks,
                                    &mut wal_payloads,
                                    &mut staged_entries,
                                );
                            }
                            Err(err) => slot.complete(GroupWriteReply::DeleteBranch(Err(err))),
                        }
                    }

                    GroupWriteRequest::MergeBranch {
                        scope,
                        src_branch,
                        dst_branch,
                        policy,
                    } => {
                        let res: Result<Option<(WalOp, Vec<PreparedBlock>, StagedReplyBuilder)>> =
                            (|| {
                                let (src, dst, current_seq) = {
                                    let st = self.state.read();
                                    let src = st.resolve_branch(&scope, &src_branch)?;
                                    let dst = st.resolve_branch(&scope, &dst_branch)?;
                                    (src, dst, st.current_seq)
                                };

                                let base_root = if dst.parent_branch.as_deref()
                                    == Some(src_branch.as_str())
                                    && src.parent_branch.as_deref() != Some(dst_branch.as_str())
                                {
                                    dst.base_root_block_id
                                } else {
                                    src.base_root_block_id
                                };

                                let cow_btree::StagedMerge {
                                    result: merge_res,
                                    new_blocks,
                                } = cow_btree::merge_trees_staged(
                                    &self.block_store,
                                    base_root,
                                    src.root_block_id,
                                    dst.root_block_id,
                                    policy,
                                )?;

                                if merge_res.aborted {
                                    slot.complete(GroupWriteReply::MergeBranch(Ok(
                                        MergeOutcome {
                                            merged: false,
                                            sequence: current_seq,
                                            dst_generation: dst.generation,
                                            merged_root: dst.root_block_id,
                                            applied_from_src: 0,
                                            conflicts: merge_res.conflicts,
                                            src_diff_stats: merge_res.src_diff_stats,
                                            dst_diff_stats: merge_res.dst_diff_stats,
                                        },
                                    )));
                                    return Ok(None);
                                }

                                let prepared_blocks = self.prepare_blocks_for_wal(new_blocks)?;
                                let dst_new_generation = dst.generation + 1;
                                let update_src_base =
                                    if src.parent_branch.as_deref() == Some(dst_branch.as_str()) {
                                        modified_branches
                                            .insert((scope.clone(), src_branch.clone()));
                                        Some(src.root_block_id)
                                    } else {
                                        read_branches.insert((scope.clone(), src_branch.clone()));
                                        None
                                    };
                                modified_branches.insert((scope.clone(), dst_branch.clone()));

                                let op = WalOp::MergeBranch {
                                    scope,
                                    src_branch,
                                    dst_branch,
                                    dst_new_generation,
                                    merged_root: merge_res.merged_root,
                                    update_src_base,
                                };
                                Ok(Some((
                                    op,
                                    prepared_blocks,
                                    StagedReplyBuilder::MergeBranch {
                                        dst_generation: dst_new_generation,
                                        merged_root: merge_res.merged_root,
                                        applied_from_src: merge_res.applied_from_src,
                                        conflicts: merge_res.conflicts,
                                        src_diff_stats: merge_res.src_diff_stats,
                                        dst_diff_stats: merge_res.dst_diff_stats,
                                    },
                                )))
                            })();

                        match res {
                            Ok(Some((op, blocks, rb))) => {
                                let _ = self.stage_wal_frame(
                                    op,
                                    blocks,
                                    rb,
                                    slot,
                                    &mut next_seq,
                                    &mut batch_inlined_blocks,
                                    &mut wal_payloads,
                                    &mut staged_entries,
                                );
                            }
                            Ok(None) => {}
                            Err(err) => slot.complete(GroupWriteReply::MergeBranch(Err(err))),
                        }
                    }

                    GroupWriteRequest::CreateSnapshotPin {
                        scope,
                        pin_id,
                        branch_name,
                    } => {
                        let res: Result<(WalOp, StagedReplyBuilder)> = (|| {
                            let root_block_id = {
                                let st = self.state.read();
                                if st
                                    .snapshot_pins
                                    .contains_key(&(scope.clone(), pin_id.clone()))
                                {
                                    return Err(EngineError::SnapshotPinAlreadyExists {
                                        scope: scope.to_string(),
                                        pin_id: pin_id.clone(),
                                    });
                                }
                                st.resolve_branch(&scope, &branch_name)?.root_block_id
                            };

                            let assigned_seq = next_seq + 1;
                            let info = SnapshotPinInfo {
                                scope: scope.clone(),
                                pin_id: pin_id.clone(),
                                source_branch: branch_name.clone(),
                                root_block_id,
                                created_seq: assigned_seq,
                            };
                            read_branches.insert((scope.clone(), branch_name));
                            modified_pins.insert((scope, pin_id));
                            Ok((
                                WalOp::CreateSnapshotPin { info: info.clone() },
                                StagedReplyBuilder::CreateSnapshotPin { info },
                            ))
                        })();

                        match res {
                            Ok((op, rb)) => {
                                let _ = self.stage_wal_frame(
                                    op,
                                    Vec::new(),
                                    rb,
                                    slot,
                                    &mut next_seq,
                                    &mut batch_inlined_blocks,
                                    &mut wal_payloads,
                                    &mut staged_entries,
                                );
                            }
                            Err(err) => {
                                slot.complete(GroupWriteReply::CreateSnapshotPin(Err(err)))
                            }
                        }
                    }

                    GroupWriteRequest::ReleaseSnapshotPin { scope, pin_id } => {
                        let res: Result<WalOp> = (|| {
                            let st = self.state.read();
                            if !st
                                .snapshot_pins
                                .contains_key(&(scope.clone(), pin_id.clone()))
                            {
                                return Err(EngineError::SnapshotPinNotFound {
                                    scope: scope.to_string(),
                                    pin_id: pin_id.clone(),
                                });
                            }
                            modified_pins.insert((scope.clone(), pin_id.clone()));
                            Ok(WalOp::ReleaseSnapshotPin { scope, pin_id })
                        })();

                        match res {
                            Ok(op) => {
                                let _ = self.stage_wal_frame(
                                    op,
                                    Vec::new(),
                                    StagedReplyBuilder::ReleaseSnapshotPin,
                                    slot,
                                    &mut next_seq,
                                    &mut batch_inlined_blocks,
                                    &mut wal_payloads,
                                    &mut staged_entries,
                                );
                            }
                            Err(err) => {
                                slot.complete(GroupWriteReply::ReleaseSnapshotPin(Err(err)))
                            }
                        }
                    }

                    GroupWriteRequest::RegisterBlob { record } => {
                        let already = self
                            .state
                            .read()
                            .blobs
                            .contains_key(&(record.scope.clone(), record.blob_id));
                        if already {
                            slot.complete(GroupWriteReply::RegisterBlob(Ok(())));
                        } else {
                            modified_blobs.insert((record.scope.clone(), record.blob_id));
                            let op = WalOp::RegisterBlob { record };
                            let _ = self.stage_wal_frame(
                                op,
                                Vec::new(),
                                StagedReplyBuilder::RegisterBlob,
                                slot,
                                &mut next_seq,
                                &mut batch_inlined_blocks,
                                &mut wal_payloads,
                                &mut staged_entries,
                            );
                        }
                    }

                    GroupWriteRequest::DeleteBlob { scope, blob_id } => {
                        let present = self
                            .state
                            .read()
                            .blobs
                            .contains_key(&(scope.clone(), blob_id));
                        if !present {
                            slot.complete(GroupWriteReply::DeleteBlob(Ok(false)));
                        } else {
                            modified_blobs.insert((scope.clone(), blob_id));
                            let op = WalOp::DeleteBlob { scope, blob_id };
                            let _ = self.stage_wal_frame(
                                op,
                                Vec::new(),
                                StagedReplyBuilder::DeleteBlob,
                                slot,
                                &mut next_seq,
                                &mut batch_inlined_blocks,
                                &mut wal_payloads,
                                &mut staged_entries,
                            );
                        }
                    }
                }
            }

            // Flush all staged WAL frames in ONE contiguous pwrite + ONE Strict fdatasync!
            if !staged_entries.is_empty() {
                let wal_gen = writer.wal.generation();
                match writer.wal.append_batch(&wal_payloads) {
                    Ok(metas) => {
                        debug_assert_eq!(metas.len(), staged_entries.len());

                        // 1. Register inline WAL blocks in BlockStore BEFORE publishing EngineState!
                        let mut wal_block_registrations: Vec<(
                            BlockId,
                            WalBlockLoc,
                            Option<Vec<u8>>,
                        )> = Vec::new();
                        for (entry, meta) in staged_entries.iter_mut().zip(metas.iter()) {
                            for (block, &(_, inner_offset, envelope_len)) in
                                entry.blocks.drain(..).zip(entry.inner_locs.iter())
                            {
                                wal_block_registrations.push((
                                    block.id,
                                    WalBlockLoc {
                                        frame_offset: meta.frame_offset,
                                        frame_len: meta.frame_len,
                                        inner_offset,
                                        envelope_len,
                                    },
                                    Some(block.plaintext),
                                ));
                            }
                        }
                        if !wal_block_registrations.is_empty() {
                            self.block_store
                                .register_wal_blocks(wal_gen, wal_block_registrations);
                        }

                        // 2. Atomically publish all committed state mutations!
                        {
                            let mut st = self.state.write();
                            for (entry, meta) in staged_entries.iter().zip(metas.iter()) {
                                st.apply_wal_op(meta.seq, entry.op.clone());
                                st.wal_tip_hash = meta.record_hash;
                            }
                        }

                        // 3. Wake every caller in the commit group with its exact receipt!
                        for (entry, meta) in staged_entries.into_iter().zip(metas) {
                            let reply = match entry.reply_builder {
                                StagedReplyBuilder::CommitTx {
                                    branch_generation,
                                    root_block_id,
                                    keys_written,
                                } => GroupWriteReply::CommitTx(Ok(CommitReceipt {
                                    sequence: meta.seq,
                                    branch_generation,
                                    root_block_id,
                                    keys_written,
                                })),
                                StagedReplyBuilder::CreateBranch { mut info } => {
                                    info.created_seq = meta.seq;
                                    info.updated_seq = meta.seq;
                                    GroupWriteReply::CreateBranch(Ok(info))
                                }
                                StagedReplyBuilder::DeleteBranch => {
                                    GroupWriteReply::DeleteBranch(Ok(()))
                                }
                                StagedReplyBuilder::MergeBranch {
                                    dst_generation,
                                    merged_root,
                                    applied_from_src,
                                    conflicts,
                                    src_diff_stats,
                                    dst_diff_stats,
                                } => GroupWriteReply::MergeBranch(Ok(MergeOutcome {
                                    merged: true,
                                    sequence: meta.seq,
                                    dst_generation,
                                    merged_root,
                                    applied_from_src,
                                    conflicts,
                                    src_diff_stats,
                                    dst_diff_stats,
                                })),
                                StagedReplyBuilder::CreateSnapshotPin { mut info } => {
                                    info.created_seq = meta.seq;
                                    GroupWriteReply::CreateSnapshotPin(Ok(info))
                                }
                                StagedReplyBuilder::ReleaseSnapshotPin => {
                                    GroupWriteReply::ReleaseSnapshotPin(Ok(()))
                                }
                                StagedReplyBuilder::RegisterBlob => {
                                    GroupWriteReply::RegisterBlob(Ok(()))
                                }
                                StagedReplyBuilder::DeleteBlob => {
                                    GroupWriteReply::DeleteBlob(Ok(true))
                                }
                            };
                            entry.slot.complete(reply);
                        }
                    }
                    Err(wal_err) => {
                        // WAL write or fdatasync failed -> DO NOT publish any state; fail every op in batch!
                        let total = staged_entries.len();
                        let mut first_err = Some(wal_err);
                        for (idx, entry) in staged_entries.into_iter().enumerate() {
                            let err = if idx + 1 == total {
                                first_err
                                    .take()
                                    .expect("first_err present on final entry")
                            } else {
                                clone_engine_error(
                                    first_err.as_ref().expect("first_err present"),
                                )
                            };
                            complete_slot_with_err(&entry.slot, &entry.reply_builder, err);
                        }
                    }
                }
            }

            pending = deferred;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_wal_frame(
        &self,
        op: WalOp,
        blocks: Vec<PreparedBlock>,
        reply_builder: StagedReplyBuilder,
        slot: Arc<ReplySlot>,
        next_seq: &mut u64,
        batch_inlined_blocks: &mut HashSet<BlockId>,
        wal_payloads: &mut Vec<Vec<u8>>,
        staged_entries: &mut Vec<StagedWalEntry>,
    ) -> Result<()> {
        // Deduplicate against blocks already inlined by earlier frames in this same group.
        let mut unique_blocks = Vec::with_capacity(blocks.len());
        let mut est_inline_bytes = 0usize;
        for b in blocks {
            if batch_inlined_blocks.contains(&b.id) {
                continue;
            }
            est_inline_bytes += 36 + b.envelope.len();
            unique_blocks.push(b);
        }

        // Giant-batch safety valve: if inline blocks exceed 32 MiB, flush to loose
        // storage before appending a compact JSON WalOp frame (zero hard size limit!).
        let inline_blocks = if est_inline_bytes > MAX_INLINE_WAL_PAYLOAD_LEN {
            let plaintexts: Vec<Vec<u8>> =
                unique_blocks.into_iter().map(|b| b.plaintext).collect();
            if let Err(err) = self.block_store.put_blocks_batch(&plaintexts) {
                complete_slot_with_err(&slot, &reply_builder, err);
                return Ok(());
            }
            Vec::new()
        } else {
            unique_blocks
        };

        let (payload, inner_locs) = match encode_wal_record(&op, &inline_blocks) {
            Ok(v) => v,
            Err(err) => {
                complete_slot_with_err(&slot, &reply_builder, err);
                return Ok(());
            }
        };

        for b in &inline_blocks {
            batch_inlined_blocks.insert(b.id);
        }
        *next_seq += 1;
        wal_payloads.push(payload);
        staged_entries.push(StagedWalEntry {
            op,
            blocks: inline_blocks,
            inner_locs,
            reply_builder,
            slot,
        });
        Ok(())
    }

    pub(crate) fn checkpoint(&self) -> Result<CheckpointReport> {
        let mut writer = self.writer.lock();
        self.checkpoint_locked(&mut writer)
    }

    pub(crate) fn checkpoint_locked(
        &self,
        writer: &mut WriterRuntime,
    ) -> Result<CheckpointReport> {
        // Ensure all active WAL frames are durable before advancing checkpoint.
        writer.wal.sync()?;

        // Materialize any WAL-inline blocks not yet in packed segments or loose storage
        // BEFORE rotating CONTROL and removing the old WAL file!
        self.block_store.flush_wal_blocks_to_loose()?;

        let (branch_manifest, snap_manifest, root_block_id, cur_seq, tip_hash) = {
            let st = self.state.read();
            let branch_manifest = BranchDirectoryManifest {
                branches: st.branches.values().cloned().collect(),
            };
            let snap_manifest = SnapshotDirectoryManifest {
                pins: st.snapshot_pins.values().cloned().collect(),
                blobs: st.blobs.values().cloned().collect(),
            };
            let root_block_id = st
                .branches
                .iter()
                .find(|((_, name), _)| name == MAIN_BRANCH)
                .and_then(|(_, b)| b.root_block_id);
            (
                branch_manifest,
                snap_manifest,
                root_block_id,
                st.current_seq,
                st.wal_tip_hash,
            )
        };

        let branch_dir_bytes = serde_json::to_vec(&branch_manifest).map_err(|e| {
            EngineError::InvalidArgument(format!("serialize branch directory failed: {e}"))
        })?;
        let snap_dir_bytes = serde_json::to_vec(&snap_manifest).map_err(|e| {
            EngineError::InvalidArgument(format!("serialize snapshot directory failed: {e}"))
        })?;
        let seg_manifest = SegmentManifest {
            segments: self.block_store.active_segment_names(),
            summaries: self.block_store.active_segment_summaries(),
        };
        let seg_manifest_bytes = serde_json::to_vec(&seg_manifest).map_err(|e| {
            EngineError::InvalidArgument(format!("serialize segment manifest failed: {e}"))
        })?;

        // Persist all manifest blocks durably BEFORE rotating CONTROL!
        let manifest_ids = self.block_store.put_blocks_batch(&[
            branch_dir_bytes,
            snap_dir_bytes,
            seg_manifest_bytes,
        ])?;
        let branch_dir_id = manifest_ids[0];
        let snap_dir_id = manifest_ids[1];
        let seg_manifest_id = manifest_ids[2];

        let old_wal_gen = writer.wal.generation();
        let new_wal_gen = old_wal_gen + 1;
        let new_wal = Wal::create_fresh(
            self.vfs.as_ref(),
            &self.data_dir,
            new_wal_gen,
            cur_seq,
            tip_hash,
            writer.durability,
            writer.encryption_key.clone(),
        )?;

        let next_control = ControlState {
            generation: writer.control.generation + 1,
            durable_sequence: cur_seq,
            checkpoint_sequence: cur_seq,
            store_uuid: writer.control.store_uuid,
            wal_generation: new_wal_gen,
            wal_anchor_hash: tip_hash,
            root_block_id,
            branch_directory_block_id: Some(branch_dir_id),
            snapshot_directory_block_id: Some(snap_dir_id),
            active_segments_manifest_id: Some(seg_manifest_id),
            encrypted: writer.control.encrypted,
            key_fingerprint: writer.control.key_fingerprint,
        };
        write_control_state(self.vfs.as_ref(), &self.data_dir, &next_control)?;

        self.block_store
            .bind_active_wal(new_wal.generation(), new_wal.file_handle());
        let old_wal_path = Wal::path_for(&self.data_dir, old_wal_gen);
        writer.wal = new_wal;
        writer.control = next_control.clone();

        if self.vfs.exists(&old_wal_path)? {
            let _ = self.vfs.remove_file(&old_wal_path);
            let _ = self.vfs.sync_directory(&self.data_dir);
        }

        Ok(CheckpointReport {
            control_generation: next_control.generation,
            durable_sequence: next_control.durable_sequence,
            wal_generation: next_control.wal_generation,
        })
    }

    pub(crate) fn pack_segments(&self) -> Result<PackReport> {
        let mut writer = self.writer.lock();
        let plan = self.block_store.pack_loose_blocks()?;
        if plan.total_blocks_packed == 0 && plan.packed_block_ids.is_empty() {
            return Ok(PackReport::default());
        }

        // Persist updated active segment manifest in CONTROL BEFORE removing loose files!
        if plan.segment_name.is_some() {
            self.checkpoint_locked(&mut writer)?;
        }
        let removed = self
            .block_store
            .remove_loose_blocks(&plan.packed_block_ids)?;

        Ok(PackReport {
            segment_name: plan.segment_name,
            blocks_packed: plan.total_blocks_packed,
            loose_files_removed: removed,
            bytes_packed: plan.bytes_packed,
        })
    }

    pub(crate) fn collect_reachable_blocks_locked(
        &self,
        writer: &WriterRuntime,
        include_active_pins: bool,
    ) -> Result<HashSet<BlockId>> {
        // Note: only flat manifest blocks are inserted directly; all B+Tree
        // roots (including `control.root_block_id`) MUST be traversed via
        // `collect_reachable_blocks` so their descendants are visited!
        let mut reachable: HashSet<BlockId> = HashSet::new();
        if let Some(id) = writer.control.branch_directory_block_id {
            reachable.insert(id);
        }
        if let Some(id) = writer.control.snapshot_directory_block_id {
            reachable.insert(id);
        }
        if let Some(id) = writer.control.active_segments_manifest_id {
            reachable.insert(id);
        }
        if let Some(id) = writer.control.root_block_id {
            cow_btree::collect_reachable_blocks(&self.block_store, Some(id), &mut reachable)?;
        }

        let (branch_roots, pin_roots, blob_ids) = {
            let st = self.state.read();
            let mut b_roots = Vec::new();
            for b in st.branches.values() {
                if let Some(r) = b.root_block_id {
                    b_roots.push(r);
                }
                if let Some(base) = b.base_root_block_id {
                    b_roots.push(base);
                }
            }
            let p_roots: Vec<BlockId> = st
                .snapshot_pins
                .values()
                .filter_map(|p| p.root_block_id)
                .collect();
            let blobs: Vec<BlockId> = st.blobs.values().map(|b| b.blob_id).collect();
            (b_roots, p_roots, blobs)
        };

        for root in branch_roots {
            cow_btree::collect_reachable_blocks(&self.block_store, Some(root), &mut reachable)?;
        }
        for root in pin_roots {
            cow_btree::collect_reachable_blocks(&self.block_store, Some(root), &mut reachable)?;
        }
        if include_active_pins {
            for root in self.active_roots.snapshot_pinned_roots() {
                cow_btree::collect_reachable_blocks(&self.block_store, Some(root), &mut reachable)?;
            }
        }
        for blob_id in blob_ids {
            blob::collect_blob_blocks(&self.block_store, &blob_id, &mut reachable)?;
        }
        Ok(reachable)
    }

    pub(crate) fn collect_garbage(&self) -> Result<GcReport> {
        let mut writer = self.writer.lock();

        // Step 1: Checkpoint first so CONTROL reflects exact live metadata and WAL is empty.
        self.checkpoint_locked(&mut writer)?;

        // Step 2: Mark all reachable blocks.
        let reachable = self.collect_reachable_blocks_locked(&writer, true)?;

        // Step 3: Sweep unreachable loose blocks & compact dead packed segments.
        let gc = self.block_store.remove_unreachable_blocks(&reachable)?;

        // Step 4: If packed segments changed, checkpoint updated manifest BEFORE unlinking old .pseg files!
        let segments_removed = if !gc.retired_segment_names.is_empty() {
            self.checkpoint_locked(&mut writer)?;
            self.block_store
                .remove_segment_files(&gc.retired_segment_names)?
        } else {
            0
        };

        Ok(GcReport {
            reachable_blocks: reachable.len() as u64,
            loose_blocks_removed: gc.loose_blocks_removed,
            segments_compacted: gc.segments_compacted,
            segments_removed,
            bytes_reclaimed: gc.loose_bytes_reclaimed + gc.retired_segment_bytes,
        })
    }

    /// Atomically mounts or updates a branch pulled from cloud object storage,
    /// durably logging a `CreateBranch` record to WAL after all branch blocks
    /// have already been verified and persisted locally.
    pub(crate) fn mount_cloud_branch(&self, mut info: BranchInfo) -> Result<BranchInfo> {
        let mut writer = self.writer.lock();
        let (existing_gen, next_seq) = {
            let st = self.state.read();
            let ex_gen = st
                .branches
                .get(&(info.scope.clone(), info.name.clone()))
                .map(|b| b.generation)
                .unwrap_or(0);
            (ex_gen, writer.wal.last_seq() + 1)
        };
        if existing_gen > 0 {
            info.generation = existing_gen.max(info.generation) + 1;
        } else {
            info.generation = info.generation.max(1);
        }
        info.updated_seq = next_seq;
        if info.created_seq == 0 {
            info.created_seq = next_seq;
        }

        let op = WalOp::CreateBranch { info: info.clone() };
        let (payload, _) = encode_wal_record(&op, &[])?;
        let (seq, record_hash) = writer.wal.append(&payload)?;
        {
            let mut st = self.state.write();
            st.apply_wal_op(seq, op);
            st.wal_tip_hash = record_hash;
        }
        Ok(info)
    }
}

struct OpenRecoveryMeta {
    valid_control_slots: usize,
    wal_frames_replayed: u64,
    torn_wal_tail_bytes: u64,
}

type InnerBlockLoc = (BlockId, u32, u32);
type EncodedWalRecord = (Vec<u8>, Vec<InnerBlockLoc>);

/// Encodes `op` and any inline sealed block envelopes into a WAL frame payload.
///
/// Frames without inline blocks remain plain UTF-8 JSON (100% backward compatible);
/// frames carrying inline COW blocks use the compact binary `TWB1` bundle prefix.
fn encode_wal_record(op: &WalOp, blocks: &[PreparedBlock]) -> Result<EncodedWalRecord> {
    let op_json = serde_json::to_vec(op)
        .map_err(|e| EngineError::InvalidArgument(format!("serialize WalOp failed: {e}")))?;
    if blocks.is_empty() {
        return Ok((op_json, Vec::new()));
    }

    let total_env_bytes: usize = blocks.iter().map(|b| 36 + b.envelope.len()).sum();
    let total_len = 4 + 4 + op_json.len() + 4 + total_env_bytes;
    let mut payload = Vec::with_capacity(total_len);
    payload.extend_from_slice(WAL_BUNDLE_MAGIC);
    payload.extend_from_slice(&(op_json.len() as u32).to_le_bytes());
    payload.extend_from_slice(&op_json);
    payload.extend_from_slice(&(blocks.len() as u32).to_le_bytes());

    let mut locs = Vec::with_capacity(blocks.len());
    for b in blocks {
        payload.extend_from_slice(b.id.as_bytes());
        payload.extend_from_slice(&(b.envelope.len() as u32).to_le_bytes());
        let inner_offset = payload.len() as u32;
        payload.extend_from_slice(&b.envelope);
        locs.push((b.id, inner_offset, b.envelope.len() as u32));
    }
    Ok((payload, locs))
}

/// Decodes either a plain JSON `WalOp` frame or a `TWB1` WAL-inline block bundle.
fn decode_wal_record(
    seq: u64,
    frame_offset: u64,
    frame_len: u32,
    payload: &[u8],
) -> Result<(WalOp, Vec<(BlockId, WalBlockLoc)>)> {
    if payload.starts_with(WAL_BUNDLE_MAGIC) {
        if payload.len() < 12 {
            return Err(EngineError::WalCorruption(format!(
                "truncated TWB1 WAL frame at seq {seq}"
            )));
        }
        let op_len = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
        let op_end = 8usize.checked_add(op_len).ok_or_else(|| {
            EngineError::WalCorruption(format!("TWB1 op_len overflow at seq {seq}"))
        })?;
        if op_end + 4 > payload.len() {
            return Err(EngineError::WalCorruption(format!(
                "truncated TWB1 op JSON at seq {seq}"
            )));
        }
        let op: WalOp = serde_json::from_slice(&payload[8..op_end]).map_err(|e| {
            EngineError::WalCorruption(format!("corrupt TWB1 WalOp JSON at seq {seq}: {e}"))
        })?;
        let block_count =
            u32::from_le_bytes(payload[op_end..op_end + 4].try_into().unwrap()) as usize;
        let mut cursor = op_end + 4;
        let mut locs = Vec::with_capacity(block_count);
        for _ in 0..block_count {
            if cursor + 36 > payload.len() {
                return Err(EngineError::WalCorruption(format!(
                    "truncated TWB1 block header at seq {seq}"
                )));
            }
            let mut id_bytes = [0u8; 32];
            id_bytes.copy_from_slice(&payload[cursor..cursor + 32]);
            let id = BlockId::from_bytes(id_bytes);
            let env_len =
                u32::from_le_bytes(payload[cursor + 32..cursor + 36].try_into().unwrap()) as usize;
            cursor += 36;
            let inner_offset = cursor as u32;
            let env_end = cursor.checked_add(env_len).ok_or_else(|| {
                EngineError::WalCorruption(format!("TWB1 block length overflow at seq {seq}"))
            })?;
            if env_end > payload.len() {
                return Err(EngineError::WalCorruption(format!(
                    "truncated TWB1 block envelope at seq {seq}"
                )));
            }
            locs.push((
                id,
                WalBlockLoc {
                    frame_offset,
                    frame_len,
                    inner_offset,
                    envelope_len: env_len as u32,
                },
            ));
            cursor = env_end;
        }
        if cursor != payload.len() {
            return Err(EngineError::WalCorruption(format!(
                "trailing bytes in TWB1 WAL frame at seq {seq}"
            )));
        }
        Ok((op, locs))
    } else {
        let op: WalOp = serde_json::from_slice(payload).map_err(|e| {
            EngineError::WalCorruption(format!("corrupt WAL record payload at seq {seq}: {e}"))
        })?;
        Ok((op, Vec::new()))
    }
}

fn complete_slot_with_err(slot: &ReplySlot, builder: &StagedReplyBuilder, err: EngineError) {
    let reply = match builder {
        StagedReplyBuilder::CommitTx { .. } => GroupWriteReply::CommitTx(Err(err)),
        StagedReplyBuilder::CreateBranch { .. } => GroupWriteReply::CreateBranch(Err(err)),
        StagedReplyBuilder::DeleteBranch => GroupWriteReply::DeleteBranch(Err(err)),
        StagedReplyBuilder::MergeBranch { .. } => GroupWriteReply::MergeBranch(Err(err)),
        StagedReplyBuilder::CreateSnapshotPin { .. } => {
            GroupWriteReply::CreateSnapshotPin(Err(err))
        }
        StagedReplyBuilder::ReleaseSnapshotPin => GroupWriteReply::ReleaseSnapshotPin(Err(err)),
        StagedReplyBuilder::RegisterBlob => GroupWriteReply::RegisterBlob(Err(err)),
        StagedReplyBuilder::DeleteBlob => GroupWriteReply::DeleteBlob(Err(err)),
    };
    slot.complete(reply);
}

fn clone_engine_error(err: &EngineError) -> EngineError {
    match err {
        EngineError::Io(io_err) => {
            EngineError::Io(std::io::Error::new(io_err.kind(), io_err.to_string()))
        }
        EngineError::InvalidArgument(s) => EngineError::InvalidArgument(s.clone()),
        EngineError::EncryptionFailed(s) => EngineError::EncryptionFailed(s.clone()),
        EngineError::DecryptionFailed(s) => EngineError::DecryptionFailed(s.clone()),
        EngineError::EncryptionKeyRequired => EngineError::EncryptionKeyRequired,
        EngineError::EncryptionKeyMismatch => EngineError::EncryptionKeyMismatch,
        EngineError::StoreNotEncrypted => EngineError::StoreNotEncrypted,
        EngineError::ControlCorrupted(s) => EngineError::ControlCorrupted(s.clone()),
        EngineError::WalTruncatedBelowDurable {
            recovered_seq,
            durable_sequence,
        } => EngineError::WalTruncatedBelowDurable {
            recovered_seq: *recovered_seq,
            durable_sequence: *durable_sequence,
        },
        EngineError::WalCorruption(s) => EngineError::WalCorruption(s.clone()),
        EngineError::BlockNotFound(s) => EngineError::BlockNotFound(s.clone()),
        EngineError::Corruption(s) => EngineError::Corruption(s.clone()),
        EngineError::BranchNotFound { scope, branch } => EngineError::BranchNotFound {
            scope: scope.clone(),
            branch: branch.clone(),
        },
        EngineError::BranchAlreadyExists { scope, branch } => EngineError::BranchAlreadyExists {
            scope: scope.clone(),
            branch: branch.clone(),
        },
        EngineError::CannotDeleteMainBranch => EngineError::CannotDeleteMainBranch,
        EngineError::SnapshotPinNotFound { scope, pin_id } => EngineError::SnapshotPinNotFound {
            scope: scope.clone(),
            pin_id: pin_id.clone(),
        },
        EngineError::SnapshotPinAlreadyExists { scope, pin_id } => {
            EngineError::SnapshotPinAlreadyExists {
                scope: scope.clone(),
                pin_id: pin_id.clone(),
            }
        }
        EngineError::BlobNotFound { scope, blob_id } => EngineError::BlobNotFound {
            scope: scope.clone(),
            blob_id: blob_id.clone(),
        },
        EngineError::OccConflict { branch, reason } => EngineError::OccConflict {
            branch: branch.clone(),
            reason: reason.clone(),
        },
        EngineError::GenerationMismatch {
            branch,
            expected,
            actual,
        } => EngineError::GenerationMismatch {
            branch: branch.clone(),
            expected: *expected,
            actual: *actual,
        },
        EngineError::StoreLocked(s) => EngineError::StoreLocked(s.clone()),
        EngineError::BackupError(s) => EngineError::BackupError(s.clone()),
        EngineError::Conflict(s) => EngineError::Conflict(s.clone()),
        EngineError::ObjectStore(s) => EngineError::ObjectStore(s.clone()),
    }
}

fn validate_encryption_config(control: &ControlState, key: Option<&EncryptionKey>) -> Result<()> {
    match (control.encrypted, key) {
        (false, None) => Ok(()),
        (true, None) => Err(EngineError::EncryptionKeyRequired),
        (false, Some(_)) => Err(EngineError::StoreNotEncrypted),
        (true, Some(k)) => {
            if control.key_fingerprint == Some(k.fingerprint()) {
                Ok(())
            } else {
                Err(EngineError::EncryptionKeyMismatch)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{DeterministicVfs, DirEntry, FileMetadata};

    /// Paranoid guard VFS that panics if ANY mutating operation reaches it.
    struct PanicOnMutateVfs {
        inner: Arc<dyn Vfs>,
    }

    impl Vfs for PanicOnMutateVfs {
        fn open(&self, path: &Path, req: OpenRequest) -> std::io::Result<Box<dyn VfsFile>> {
            assert!(
                !req.write && !req.create && !req.create_new && !req.truncate,
                "mutation attempted on ReadOnly source via open({path:?}, {req:?})"
            );
            self.inner.open(path, req)
        }
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            panic!("mutation attempted: create_dir_all({path:?})");
        }
        fn sync_directory(&self, path: &Path) -> std::io::Result<()> {
            panic!("mutation attempted: sync_directory({path:?})");
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            panic!("mutation attempted: rename({from:?}, {to:?})");
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            panic!("mutation attempted: remove_file({path:?})");
        }
        fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
            self.inner.read_dir(path)
        }
        fn exists(&self, path: &Path) -> std::io::Result<bool> {
            self.inner.exists(path)
        }
        fn metadata(&self, path: &Path) -> std::io::Result<FileMetadata> {
            self.inner.metadata(path)
        }
    }

    #[test]
    fn full_lifecycle_mvcc_occ_branch_diff_merge_blob_gc_backup_verify_salvage() {
        let dir = tempfile::tempdir().unwrap();
        let backup_dir = tempfile::tempdir().unwrap();
        let restore_dir = tempfile::tempdir().unwrap();
        let salvage_dir = tempfile::tempdir().unwrap();

        let key = EncryptionKey::generate().unwrap();
        let scope_a = Scope::new("tenant-alpha", "alice").unwrap();
        let scope_b = Scope::new("tenant-beta", "bob").unwrap();

        let engine = TofuEngine::open(
            dir.path(),
            EngineConfig {
                durability: Durability::Strict,
                encryption_key: Some(key.clone()),
                block_cache_bytes: 8 * 1024 * 1024,
                auto_maintenance: false,
            },
        )
        .unwrap();

        // Write initial keys on main in scope_a.
        let mut tx = engine.begin_tx(&scope_a, MAIN_BRANCH).unwrap();
        for i in 0..120u32 {
            tx.put(format!("item:{i:04}"), format!("v0:{i:04}"));
        }
        assert_eq!(tx.get(b"item:0005").unwrap(), Some(b"v0:0005".to_vec()));
        let receipt = engine.commit_tx(tx).unwrap();
        assert_eq!(receipt.branch_generation, 1);

        // Multi-tenant isolation: scope_b sees empty main!
        let snap_b = engine.begin_read(&scope_b, MAIN_BRANCH).unwrap();
        assert_eq!(snap_b.get(b"item:0005").unwrap(), None);

        // MVCC snapshot isolation: snapshot taken BEFORE mutation sees old data!
        let snap_before = engine.begin_read(&scope_a, MAIN_BRANCH).unwrap();

        // OCC: two concurrent txs with disjoint keys BOTH succeed!
        let mut tx1 = engine.begin_tx(&scope_a, MAIN_BRANCH).unwrap();
        let mut tx2 = engine.begin_tx(&scope_a, MAIN_BRANCH).unwrap();
        assert_eq!(tx1.get(b"item:0001").unwrap(), Some(b"v0:0001".to_vec()));
        assert_eq!(tx2.get(b"item:0002").unwrap(), Some(b"v0:0002".to_vec()));
        tx1.put(b"item:0001".to_vec(), b"tx1".to_vec());
        tx2.put(b"item:0002".to_vec(), b"tx2".to_vec());
        engine.commit_tx(tx1).unwrap();
        engine.commit_tx(tx2).unwrap();

        // OCC: prefix phantom conflict MUST abort!
        let mut tx_scan = engine.begin_tx(&scope_a, MAIN_BRANCH).unwrap();
        let _ = tx_scan.scan_prefix(b"item:001").unwrap();
        let mut tx_insert = engine.begin_tx(&scope_a, MAIN_BRANCH).unwrap();
        tx_insert.put(b"item:001z".to_vec(), b"phantom".to_vec());
        engine.commit_tx(tx_insert).unwrap();
        tx_scan.put(b"other".to_vec(), b"val".to_vec());
        let occ_err = engine.commit_tx(tx_scan).unwrap_err();
        assert!(matches!(occ_err, EngineError::OccConflict { .. }));

        // MVCC snapshot still sees v0!
        assert_eq!(
            snap_before.get(b"item:0001").unwrap(),
            Some(b"v0:0001".to_vec())
        );
        drop(snap_before);

        // Snapshot pin (time-travel).
        engine
            .create_snapshot_pin(&scope_a, "v1-pin", MAIN_BRANCH)
            .unwrap();

        // O(1) COW fork, concurrent edits, structural diff, 3-way merge.
        engine
            .create_branch(
                &scope_a,
                "agent-exp",
                BranchOrigin::Branch(MAIN_BRANCH.into()),
            )
            .unwrap();
        let mut tx_exp = engine.begin_tx(&scope_a, "agent-exp").unwrap();
        tx_exp.put(b"item:0050".to_vec(), b"exp-edit".to_vec());
        tx_exp.put(b"item:0060".to_vec(), b"conflict-exp".to_vec());
        engine.commit_tx(tx_exp).unwrap();

        let mut tx_main = engine.begin_tx(&scope_a, MAIN_BRANCH).unwrap();
        tx_main.put(b"item:0060".to_vec(), b"conflict-main".to_vec());
        tx_main.put(b"item:0070".to_vec(), b"main-edit".to_vec());
        engine.commit_tx(tx_main).unwrap();

        let (diffs, dstats) = engine
            .diff_branches(&scope_a, MAIN_BRANCH, "agent-exp")
            .unwrap();
        assert_eq!(diffs.len(), 3);
        assert!(dstats.subtrees_skipped > 0);

        let abort_merge = engine
            .merge_branch(&scope_a, "agent-exp", MAIN_BRANCH, ConflictPolicy::AbortOnConflict)
            .unwrap();
        assert!(!abort_merge.merged);
        assert_eq!(abort_merge.conflicts.len(), 1);

        let merge_ok = engine
            .merge_branch(&scope_a, "agent-exp", MAIN_BRANCH, ConflictPolicy::SourceWins)
            .unwrap();
        assert!(merge_ok.merged);

        let main_now = engine.begin_read(&scope_a, MAIN_BRANCH).unwrap();
        assert_eq!(main_now.get(b"item:0050").unwrap(), Some(b"exp-edit".to_vec()));
        assert_eq!(
            main_now.get(b"item:0060").unwrap(),
            Some(b"conflict-exp".to_vec())
        );
        assert_eq!(
            main_now.get(b"item:0070").unwrap(),
            Some(b"main-edit".to_vec())
        );

        // Time-travel pin still sees pre-merge state!
        let pin_snap = engine.open_snapshot_pin(&scope_a, "v1-pin").unwrap();
        assert_eq!(pin_snap.get(b"item:0050").unwrap(), Some(b"v0:0050".to_vec()));

        // Chunked blob storage (> 1 MiB) + tenant isolation.
        let blob_bytes = vec![0x5Au8; 1_200_000];
        let bref = engine.put_blob(&scope_a, &blob_bytes).unwrap();
        assert_eq!(bref.chunk_ids.len(), 2);
        assert_eq!(
            engine.get_blob(&scope_a, &bref.id).unwrap(),
            Some(blob_bytes.clone())
        );
        assert_eq!(engine.get_blob(&scope_b, &bref.id).unwrap(), None);

        // Pack segments + GC + incremental backup (run twice to verify skip on 2nd run!).
        let pack = engine.pack_segments().unwrap();
        assert!(pack.segment_name.is_some());

        let gc = engine.collect_garbage().unwrap();
        assert!(gc.reachable_blocks > 0);

        let b1 = engine.backup_incremental(backup_dir.path()).unwrap();
        assert!(b1.segments_copied >= 1 || b1.blocks_copied >= 1);
        let b2 = engine.backup_incremental(backup_dir.path()).unwrap();
        assert_eq!(b2.segments_copied, 0);
        assert!(b2.segments_skipped >= 1);

        drop(main_now);
        drop(pin_snap);
        drop(engine);

        // Verify offline with PanicOnMutateVfs -> PROVES zero writes reach source!
        let guarded = Arc::new(PanicOnMutateVfs {
            inner: Arc::new(RealVfs::new()),
        });
        let verify_res =
            TofuEngine::verify_offline_with_vfs(dir.path(), guarded.clone(), Some(key.clone()))
                .unwrap();
        assert!(verify_res.branches_verified >= 2);
        assert_eq!(verify_res.snapshot_pins_verified, 1);
        assert_eq!(verify_res.blobs_verified, 1);

        // Salvage offline with PanicOnMutateVfs -> PROVES zero writes reach source!
        let salvage_res = TofuEngine::salvage_offline_with_vfs(
            dir.path(),
            guarded,
            salvage_dir.path(),
            Arc::new(RealVfs::new()),
            Some(key.clone()),
        )
        .unwrap();
        assert!(salvage_res.branches_salvaged >= 2);
        assert_eq!(salvage_res.branches_corrupted, 0);
        assert_eq!(salvage_res.blobs_salvaged, 1);

        // Restore from backup and verify restored store opens cleanly!
        let rest =
            TofuEngine::restore_backup(backup_dir.path(), restore_dir.path(), Some(key.clone()))
                .unwrap();
        assert!(rest.files_restored > 0);

        let restored = TofuEngine::open(
            restore_dir.path(),
            EngineConfig {
                encryption_key: Some(key.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            restored
                .begin_read(&scope_a, MAIN_BRANCH)
                .unwrap()
                .get(b"item:0060")
                .unwrap(),
            Some(b"conflict-exp".to_vec())
        );
        assert_eq!(
            restored.get_blob(&scope_a, &bref.id).unwrap(),
            Some(blob_bytes)
        );

        // Wrong key or missing key fails closed!
        drop(restored);
        assert!(matches!(
            TofuEngine::open(restore_dir.path(), EngineConfig::default()),
            Err(EngineError::EncryptionKeyRequired)
        ));
        assert!(matches!(
            TofuEngine::open(
                restore_dir.path(),
                EngineConfig {
                    encryption_key: Some(EncryptionKey::generate().unwrap()),
                    ..Default::default()
                }
            ),
            Err(EngineError::EncryptionKeyMismatch)
        ));
    }

    #[test]
    fn offline_verify_handles_torn_wal_tail_without_modifying_source() {
        let vfs = Arc::new(DeterministicVfs::with_durable_root("/db"));
        let scope = Scope::new("t1", "u1").unwrap();
        let eng = TofuEngine::open_with_vfs(Path::new("/db"), vfs.clone(), EngineConfig::default())
            .unwrap();
        let mut tx = eng.begin_tx(&scope, MAIN_BRANCH).unwrap();
        tx.put(b"k1".to_vec(), b"v1".to_vec());
        eng.commit_tx(tx).unwrap();
        drop(eng);

        let wal_path = Path::new("/db/active_1.wal");
        let crashed = Arc::new(vfs.crash_fork_with_torn_tail(wal_path, b"TORN-TAIL-GARBAGE"));
        let before_wal = crashed.working_bytes(wal_path).unwrap();

        let guarded: Arc<dyn Vfs> = Arc::new(PanicOnMutateVfs {
            inner: crashed.clone(),
        });
        let report =
            TofuEngine::verify_offline_with_vfs(Path::new("/db"), guarded, None).unwrap();
        assert_eq!(report.wal_frames_replayed, 1);
        assert_eq!(report.torn_wal_tail_bytes, b"TORN-TAIL-GARBAGE".len() as u64);
        // Source WAL is byte-for-byte unchanged!
        assert_eq!(crashed.working_bytes(wal_path).unwrap(), before_wal);
    }
}
