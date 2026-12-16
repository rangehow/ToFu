//! Production O(1) Copy-on-Write (COW) Writable Branching over `EntityDatabase`.
//!
//! # Responsibility
//! Provides Git-like, multi-tenant, crash-safe writable branches directly over
//! `EntityDatabase`'s immutable, content-addressed COW B+Tree pages without
//! altering the existing on-disk block/page/WAL/CONTROL format:
//! - O(1) fork from `LiveMain`, another branch, or a verified COW root block
//!   with zero page copying of existing data.
//! - Isolated read-only MVCC views (`BranchReadView`) pinned in the database's
//!   snapshot pin registry.
//! - Atomic CAS branch commits (`commit_branch_mutations`) guarded by a strictly
//!   monotonic per-branch `generation` counter to prevent lost updates and ABA
//!   races, persisting new COW B+Tree pages and the updated `BranchRecord` in
//!   one `Engine` WAL + CONTROL transaction.
//! - O(changed_subtrees) structural COW diff (`diff_branches`) that walks two
//!   B+Trees of arbitrary heights/splits in lockstep and immediately prunes any
//!   subtree whose content-addressed `BlockId` matches on both sides.
//! - 3-way structural COW merge (`merge_branch`, `merge_branch_with_base`) with
//!   explicit conflict detection and `AbortOnConflict` / `SourceWins` /
//!   `DestinationWins` policies.
//! - Full GC, backup, and verification reachability integration via
//!   `expand_entity_graph_node` and `ReachabilityNode::discovers_persistent_roots`.
//!
//! # Invariants & Boundaries
//! - Multi-tenant / owner isolation is mandatory: every operation takes an
//!   explicit [`BranchScope`] (`tenant_id`, `owner_id`) with positive IDs
//!   strictly below `AUTHORITY_INTERNAL_ID`. Cross-tenant or cross-owner reads,
//!   writes, forks, diffs, merges, and deletes fail closed.
//! - Branch metadata (`BranchRecord`) is stored inside `EntityDatabase` under
//!   `(AUTHORITY_INTERNAL_ID, AUTHORITY_INTERNAL_ID, BRANCH_RECORD_NAMESPACE)`,
//!   keyed by `[tenant_id: 8 BE][owner_id: 8 BE][branch_id: UTF-8]`. Because it
//!   lives under `AUTHORITY_INTERNAL_ID`, user transactions can never read,
//!   mutate, or retire branch metadata, and `diff_branches` / `merge_branch`
//!   strictly scope traversal to `[scope_start, scope_end)`.
//! - Every branch metadata mutation commits tree-synchronously through
//!   `EntityDatabase::publish_atomic_root_commit` after draining any pending
//!   write overlay. As a result, `authority_state_root` always contains every
//!   live `BranchRecord`, guaranteeing offline GC (`authority_gc`), online GC
//!   (`authority_gc_online`), backup (`backup`), and verify (`verify`) always
//!   discover every live branch's `base_root_block_id` and `head_root_block_id`.
//! - Deleting a branch writes a tombstone for its `BranchRecord`, immediately
//!   making its exclusive COW pages unreachable so GC can reclaim them once
//!   history retaining the old WAL references retires, while preserving all
//!   pages still shared with `main` or sibling branches.
//! - Zero panics on untrusted input: every identifier, scope, JSON payload,
//!   decoded binary record, and root block is explicitly validated.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::block::BlockId;
use crate::entity::{
    invalid_data, EntityDatabase, EntityKey, Page, RootNode, SnapshotPin, TombstoneReclaim, Tree,
    AUTHORITY_INTERNAL_ID,
};
use crate::generated_tofudb_ir::{MAX_ENTITY_INLINE_VALUE_BYTES, MAX_ENTITY_RANGE_ROWS};

/// Dedicated reserved entity namespace holding durable `BranchRecord` entries
/// under `(AUTHORITY_INTERNAL_ID, AUTHORITY_INTERNAL_ID)`.
pub const BRANCH_RECORD_NAMESPACE: &str = "__tofu_branches_v1__";

/// Maximum UTF-8 byte length of a canonical branch identifier.
pub const MAX_BRANCH_ID_BYTES: usize = 128;

/// Maximum UTF-8 byte length of optional `metadata_json` stored on a branch.
pub const MAX_BRANCH_METADATA_JSON_BYTES: usize = 4096;

const BRANCH_RECORD_MAGIC: &[u8; 8] = b"TDBBRN01";
const BRANCH_RECORD_VERSION: u32 = 1;
const BRANCH_FLAG_HAS_PARENT: u32 = 1 << 0;
const BRANCH_FLAG_HAS_METADATA: u32 = 1 << 1;
const BRANCH_VALID_FLAGS_MASK: u32 = BRANCH_FLAG_HAS_PARENT | BRANCH_FLAG_HAS_METADATA;
const BRANCH_KEY_SCOPE_PREFIX_BYTES: usize = 16;
const BRANCH_RECORD_FIXED_BYTES: usize = 8 + 4 + 4 + 8 + 8 + 8 + 32 + 32 + 2 + 2 + 2;
const MAX_DIRECTORY_UNWRAP_DEPTH: usize = 16;

// Compile-time check that the largest valid BranchRecord always fits inside one
// inline entity value without requiring blob indirection.
const _: () = assert!(
    BRANCH_RECORD_FIXED_BYTES
        + MAX_BRANCH_ID_BYTES
        + MAX_BRANCH_ID_BYTES
        + MAX_BRANCH_METADATA_JSON_BYTES
        <= MAX_ENTITY_INLINE_VALUE_BYTES
);

/// Explicit tenant + owner isolation boundary for all COW branch operations.
///
/// Never relies on single-user globals: every branch lookup, creation, read,
/// commit, diff, merge, and delete is strictly confined to this scope.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct BranchScope {
    pub tenant_id: u64,
    pub owner_id: u64,
}

impl BranchScope {
    /// Constructs and validates a tenant/owner branch scope.
    pub fn new(tenant_id: u64, owner_id: u64) -> Result<Self, BranchError> {
        let scope = Self {
            tenant_id,
            owner_id,
        };
        scope.validate()?;
        Ok(scope)
    }

    /// Validates that tenant and owner IDs are positive and do not collide
    /// with `AUTHORITY_INTERNAL_ID`.
    pub fn validate(self) -> Result<(), BranchError> {
        if self.tenant_id == 0
            || self.owner_id == 0
            || self.tenant_id == AUTHORITY_INTERNAL_ID
            || self.owner_id == AUTHORITY_INTERNAL_ID
        {
            return Err(BranchError::InvalidInput(
                "branch scope tenant_id and owner_id must be positive and non-internal".to_owned(),
            ));
        }
        Ok(())
    }

    /// Exact `[start, end)` encoded key bounds covering all user `EntityKey`s
    /// belonging to this `(tenant_id, owner_id)` and excluding every other
    /// tenant, owner, and `AUTHORITY_INTERNAL_ID` namespace.
    fn key_bounds(self) -> ([u8; 16], [u8; 16]) {
        let mut start = [0_u8; 16];
        start[..8].copy_from_slice(&self.tenant_id.to_be_bytes());
        start[8..16].copy_from_slice(&self.owner_id.to_be_bytes());

        let mut end = [0_u8; 16];
        end[..8].copy_from_slice(&self.tenant_id.to_be_bytes());
        // Validated owner_id < u64::MAX, so owner_id + 1 never overflows and
        // stays strictly within this tenant's prefix space.
        end[8..16].copy_from_slice(&(self.owner_id + 1).to_be_bytes());
        (start, end)
    }

    /// Checks whether `key` belongs to this exact tenant and owner scope.
    pub fn contains_key(self, key: &EntityKey) -> bool {
        key.tenant_id() == self.tenant_id && key.owner_user_id() == self.owner_id
    }

    fn ensure_key(self, key: &EntityKey) -> Result<(), BranchError> {
        if !self.contains_key(key) {
            return Err(BranchError::PermissionDenied(format!(
                "entity key ({}, {}) is outside branch scope ({}, {})",
                key.tenant_id(),
                key.owner_user_id(),
                self.tenant_id,
                self.owner_id
            )));
        }
        Ok(())
    }

    fn ensure_range(self, start: &EntityKey, end: &EntityKey) -> Result<(), BranchError> {
        self.ensure_key(start)?;
        self.ensure_key(end)?;
        if start >= end {
            return Err(BranchError::InvalidInput(
                "branch scan range start must be strictly less than end".to_owned(),
            ));
        }
        Ok(())
    }
}

mod serde_block_id_hex {
    use crate::block::BlockId;
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S>(id: &BlockId, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&id.to_hex())
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<BlockId, D::Error>
    where
        D: Deserializer<'de>,
    {
        let hex = String::deserialize(deserializer)?;
        if hex.len() != 64 {
            return Err(D::Error::custom("BlockId hex string must be 64 characters"));
        }
        let mut bytes = [0_u8; 32];
        let raw = hex.as_bytes();
        for i in 0..32 {
            let hi = decode_nibble(raw[i * 2]).ok_or_else(|| D::Error::custom("invalid hex"))?;
            let lo =
                decode_nibble(raw[i * 2 + 1]).ok_or_else(|| D::Error::custom("invalid hex"))?;
            bytes[i] = (hi << 4) | lo;
        }
        Ok(BlockId(bytes))
    }

    fn decode_nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
}

/// Durable branch metadata stored inside `EntityDatabase` under
/// `BRANCH_RECORD_NAMESPACE`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BranchRecord {
    pub branch_id: String,
    pub parent_branch_id: Option<String>,
    #[serde(with = "serde_block_id_hex")]
    pub base_root_block_id: BlockId,
    #[serde(with = "serde_block_id_hex")]
    pub head_root_block_id: BlockId,
    pub generation: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub metadata_json: Option<String>,
}

/// Source root from which a new branch is forked in O(1).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchSource<'a> {
    /// Fork from the live `EntityDatabase` main tree after flushing any
    /// pending write overlay so every committed mutation is materialized.
    LiveMain,
    /// Fork from an existing named branch within the same `BranchScope` by
    /// copying its `head_root_block_id` directly with zero page duplication.
    Branch(&'a str),
    /// Fork directly from an existing, verified immutable COW B+Tree root.
    RootBlock(BlockId),
}

/// Target root selector for [`diff_branches`] and [`merge_branch_with_base`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchTarget<'a> {
    /// Current `head_root_block_id` of a named branch in `scope`.
    Branch(&'a str),
    /// Fork-point `base_root_block_id` of a named branch in `scope`.
    BranchBase(&'a str),
    /// Explicit immutable COW B+Tree root `BlockId`.
    RootBlock(BlockId),
    /// Current live `EntityDatabase` main state (including any unmerged write
    /// overlay entries within `scope`).
    LiveMain,
}

/// Single key-level mutation applied atomically to a branch head.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchMutation {
    Put { key: EntityKey, value: Vec<u8> },
    Delete { key: EntityKey },
}

impl BranchMutation {
    pub fn put(key: EntityKey, value: Vec<u8>) -> Self {
        Self::Put { key, value }
    }

    pub fn delete(key: EntityKey) -> Self {
        Self::Delete { key }
    }
}

/// One logical key difference between two COW B+Tree states inside a scope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchDiffEntry {
    Added {
        key: EntityKey,
        value: Vec<u8>,
    },
    Modified {
        key: EntityKey,
        old_value: Vec<u8>,
        new_value: Vec<u8>,
    },
    Deleted {
        key: EntityKey,
        old_value: Vec<u8>,
    },
}

impl BranchDiffEntry {
    pub fn key(&self) -> &EntityKey {
        match self {
            Self::Added { key, .. } | Self::Modified { key, .. } | Self::Deleted { key, .. } => key,
        }
    }
}

/// Observability counters proving structural COW subtree pruning in `diff_branches`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffStats {
    /// Distinct COW B+Tree pages decoded/visited during the diff walk.
    pub pages_visited: u64,
    /// Identical internal or leaf subtrees (`left_block_id == right_block_id`)
    /// pruned immediately without reading their contents.
    pub subtrees_skipped: u64,
}

/// Output of [`diff_branches`]: exact key-ordered diff entries plus structural
/// traversal counters.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BranchDiff {
    pub entries: Vec<BranchDiffEntry>,
    pub stats: DiffStats,
}

/// Write-write conflict resolution policy for 3-way structural COW merge.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MergeConflictPolicy {
    /// Reject the merge without modifying destination if any write-write
    /// conflict is detected.
    AbortOnConflict,
    /// Resolve write-write conflicts by adopting the source branch's value
    /// (or deletion) while still reporting every conflict in [`MergeReceipt`].
    SourceWins,
    /// Resolve write-write conflicts by keeping the destination branch's value
    /// (or deletion) while still reporting every conflict in [`MergeReceipt`].
    DestinationWins,
}

/// Detailed description of one 3-way write-write conflict on `key`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeConflict {
    pub key: EntityKey,
    pub base_value: Option<Vec<u8>>,
    pub source_value: Option<Vec<u8>>,
    pub destination_value: Option<Vec<u8>>,
}

/// Atomic commit receipt returned by [`merge_branch`] / [`merge_branch_with_base`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeReceipt {
    pub new_dst_root: BlockId,
    pub new_dst_generation: u64,
    pub applied_count: usize,
    pub conflicts: Vec<MergeConflict>,
    pub src_diff_stats: DiffStats,
    pub dst_diff_stats: DiffStats,
}

/// Optimistic CAS generation mismatch error rejecting stale or ABA commits.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BranchConflictError {
    pub branch_id: String,
    pub expected_generation: u64,
    pub actual_generation: u64,
}

impl fmt::Display for BranchConflictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "branch '{}' generation conflict: expected {}, actual {}",
            self.branch_id, self.expected_generation, self.actual_generation
        )
    }
}

impl std::error::Error for BranchConflictError {}

/// Explicit error type for all COW writable branch operations.
#[derive(Debug)]
pub enum BranchError {
    InvalidInput(String),
    PermissionDenied(String),
    EmptySourceTree,
    AlreadyExists { branch_id: String },
    NotFound { branch_id: String },
    Conflict(BranchConflictError),
    MergeConflicts(Vec<MergeConflict>),
    Io(io::Error),
}

impl BranchError {
    /// Converts this branch error into an `io::Error` with an appropriate kind.
    pub fn into_io_error(self) -> io::Error {
        match self {
            Self::InvalidInput(msg) => io::Error::new(io::ErrorKind::InvalidInput, msg),
            Self::PermissionDenied(msg) => io::Error::new(io::ErrorKind::PermissionDenied, msg),
            Self::EmptySourceTree => io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot fork a branch from an empty entity tree",
            ),
            Self::AlreadyExists { branch_id } => io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("branch '{branch_id}' already exists"),
            ),
            Self::NotFound { branch_id } => io::Error::new(
                io::ErrorKind::NotFound,
                format!("branch '{branch_id}' not found"),
            ),
            Self::Conflict(err) => io::Error::new(io::ErrorKind::WouldBlock, err.to_string()),
            Self::MergeConflicts(conflicts) => io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("merge aborted with {} conflict(s)", conflicts.len()),
            ),
            Self::Io(err) => err,
        }
    }
}

impl fmt::Display for BranchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid branch input: {msg}"),
            Self::PermissionDenied(msg) => write!(f, "branch permission denied: {msg}"),
            Self::EmptySourceTree => {
                write!(f, "cannot fork a branch from an empty entity tree")
            }
            Self::AlreadyExists { branch_id } => {
                write!(f, "branch '{branch_id}' already exists")
            }
            Self::NotFound { branch_id } => write!(f, "branch '{branch_id}' not found"),
            Self::Conflict(err) => fmt::Display::fmt(err, f),
            Self::MergeConflicts(conflicts) => {
                write!(
                    f,
                    "merge aborted with {} write-write conflict(s)",
                    conflicts.len()
                )
            }
            Self::Io(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl std::error::Error for BranchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Conflict(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for BranchError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::PermissionDenied => Self::PermissionDenied(error.to_string()),
            _ => Self::Io(error),
        }
    }
}

/// Read-only MVCC view directly over a branch's immutable COW B+Tree pages.
///
/// Holds a transient `SnapshotPin` on `head_root_block_id` for its lifetime so
/// concurrent online GC or branch deletion cannot reclaim pages while readers
/// traverse them.
pub struct BranchReadView<'a> {
    database: &'a EntityDatabase,
    scope: BranchScope,
    branch: BranchRecord,
    _pin: SnapshotPin,
}

impl<'a> BranchReadView<'a> {
    pub fn branch(&self) -> &BranchRecord {
        &self.branch
    }

    pub fn scope(&self) -> BranchScope {
        self.scope
    }

    pub fn head_root_block_id(&self) -> BlockId {
        self.branch.head_root_block_id
    }

    /// Reads a single key directly from this branch's immutable COW B+Tree.
    pub fn get(&self, key: &EntityKey) -> Result<Option<Vec<u8>>, BranchError> {
        self.database.require_usable_authority()?;
        self.scope.ensure_key(key)?;
        let entity = self
            .database
            .cow_tree()
            .get(Some(self.branch.head_root_block_id), key.encoded())?;
        Ok(entity.and_then(|value| value.value))
    }

    /// Scans up to `limit` live entries matching `(scope, namespace, key_prefix)`.
    pub fn scan_prefix(
        &self,
        namespace: &str,
        key_prefix: &[u8],
        limit: usize,
    ) -> Result<Vec<(EntityKey, Vec<u8>)>, BranchError> {
        let (start, end) = EntityKey::prefix_range(
            self.scope.tenant_id,
            self.scope.owner_id,
            namespace,
            key_prefix,
        )
        .map_err(|e| BranchError::InvalidInput(e.to_string()))?;
        self.scan_range(&start, &end, limit)
    }

    /// Scans up to `limit` live entries in `[start, end)` in ascending key order.
    pub fn scan_range(
        &self,
        start: &EntityKey,
        end: &EntityKey,
        limit: usize,
    ) -> Result<Vec<(EntityKey, Vec<u8>)>, BranchError> {
        self.database.require_usable_authority()?;
        self.scope.ensure_range(start, end)?;
        if limit == 0 {
            return Err(BranchError::InvalidInput(
                "branch scan limit must be positive".to_owned(),
            ));
        }
        let tree = self.database.cow_tree();
        let mut results = Vec::new();
        let mut cursor = start.encoded().to_vec();
        let end_bytes = end.encoded();
        while results.len() < limit && cursor.as_slice() < end_bytes {
            let remaining = limit - results.len();
            let chunk_limit = remaining.min(MAX_ENTITY_RANGE_ROWS);
            let (rows, _) = tree.scan(
                Some(self.branch.head_root_block_id),
                &cursor,
                end_bytes,
                chunk_limit,
                &mut 0,
            )?;
            let count = rows.len();
            if count == 0 {
                break;
            }
            let mut last_key = Vec::new();
            for (raw_key, entity_value) in rows {
                last_key = raw_key.clone();
                if let Some(value) = entity_value.value {
                    results.push((EntityKey::from_verified_encoded(raw_key), value));
                }
            }
            if count < chunk_limit {
                break;
            }
            last_key.push(0);
            cursor = last_key;
        }
        Ok(results)
    }

    /// Scans up to `limit` live entries in `[start, end)` in descending key order.
    pub fn scan_range_reverse(
        &self,
        start: &EntityKey,
        end: &EntityKey,
        limit: usize,
    ) -> Result<Vec<(EntityKey, Vec<u8>)>, BranchError> {
        self.database.require_usable_authority()?;
        self.scope.ensure_range(start, end)?;
        if limit == 0 {
            return Err(BranchError::InvalidInput(
                "branch scan limit must be positive".to_owned(),
            ));
        }
        let tree = self.database.cow_tree();
        let mut results = Vec::new();
        let start_bytes = start.encoded();
        let mut cursor_end = end.encoded().to_vec();
        while results.len() < limit && start_bytes < cursor_end.as_slice() {
            let remaining = limit - results.len();
            let chunk_limit = remaining.min(MAX_ENTITY_RANGE_ROWS);
            let (rows, _) = tree.scan_reverse(
                Some(self.branch.head_root_block_id),
                start_bytes,
                &cursor_end,
                chunk_limit,
                &mut 0,
            )?;
            let count = rows.len();
            if count == 0 {
                break;
            }
            let mut last_key = Vec::new();
            for (raw_key, entity_value) in rows {
                last_key = raw_key.clone();
                if let Some(value) = entity_value.value {
                    results.push((EntityKey::from_verified_encoded(raw_key), value));
                }
            }
            if count < chunk_limit {
                break;
            }
            cursor_end = last_key;
        }
        Ok(results)
    }
}

// ── Validation & Canonical Encoding ──────────────────────────────────────────

/// Validates a canonical branch identifier.
///
/// Permits ASCII alphanumeric characters plus `-`, `_`, `.`, and `/` (for
/// hierarchical names like `agent/run-42/hyp-1`), while rejecting empty names,
/// leading/trailing `/`, consecutive `//`, path-traversal `..`, `.`, control
/// characters, whitespace, and lengths exceeding `MAX_BRANCH_ID_BYTES`.
pub fn validate_branch_id(branch_id: &str) -> Result<(), BranchError> {
    if branch_id.is_empty() || branch_id.len() > MAX_BRANCH_ID_BYTES {
        return Err(BranchError::InvalidInput(format!(
            "branch_id length must be in 1..={MAX_BRANCH_ID_BYTES}"
        )));
    }
    if branch_id == "."
        || branch_id == ".."
        || branch_id.starts_with('/')
        || branch_id.ends_with('/')
        || branch_id.contains("//")
        || branch_id.split('/').any(|seg| seg == "." || seg == "..")
    {
        return Err(BranchError::InvalidInput(format!(
            "branch_id '{branch_id}' is not canonical"
        )));
    }
    if !branch_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
    {
        return Err(BranchError::InvalidInput(format!(
            "branch_id '{branch_id}' contains forbidden characters"
        )));
    }
    Ok(())
}

fn validate_metadata_json(metadata_json: Option<&str>) -> Result<(), BranchError> {
    let Some(raw) = metadata_json else {
        return Ok(());
    };
    if raw.len() > MAX_BRANCH_METADATA_JSON_BYTES {
        return Err(BranchError::InvalidInput(format!(
            "branch metadata_json exceeds {MAX_BRANCH_METADATA_JSON_BYTES} bytes"
        )));
    }
    serde_json::from_str::<serde_json::Value>(raw)
        .map_err(|err| BranchError::InvalidInput(format!("invalid branch metadata_json: {err}")))?;
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

fn branch_record_key(scope: BranchScope, branch_id: &str) -> Result<EntityKey, BranchError> {
    scope.validate()?;
    validate_branch_id(branch_id)?;
    let mut raw = Vec::with_capacity(BRANCH_KEY_SCOPE_PREFIX_BYTES + branch_id.len());
    raw.extend_from_slice(&scope.tenant_id.to_be_bytes());
    raw.extend_from_slice(&scope.owner_id.to_be_bytes());
    raw.extend_from_slice(branch_id.as_bytes());
    EntityKey::new(
        AUTHORITY_INTERNAL_ID,
        AUTHORITY_INTERNAL_ID,
        BRANCH_RECORD_NAMESPACE,
        &raw,
    )
    .map_err(|e| BranchError::InvalidInput(e.to_string()))
}

fn branch_scope_range(scope: BranchScope) -> Result<(EntityKey, EntityKey), BranchError> {
    scope.validate()?;
    let mut prefix = Vec::with_capacity(BRANCH_KEY_SCOPE_PREFIX_BYTES);
    prefix.extend_from_slice(&scope.tenant_id.to_be_bytes());
    prefix.extend_from_slice(&scope.owner_id.to_be_bytes());
    EntityKey::prefix_range(
        AUTHORITY_INTERNAL_ID,
        AUTHORITY_INTERNAL_ID,
        BRANCH_RECORD_NAMESPACE,
        &prefix,
    )
    .map_err(|e| BranchError::InvalidInput(e.to_string()))
}

fn all_branches_range() -> io::Result<(EntityKey, EntityKey)> {
    EntityKey::prefix_range(
        AUTHORITY_INTERNAL_ID,
        AUTHORITY_INTERNAL_ID,
        BRANCH_RECORD_NAMESPACE,
        b"",
    )
}

fn encode_branch_record(record: &BranchRecord) -> Result<Vec<u8>, BranchError> {
    validate_branch_id(&record.branch_id)?;
    if let Some(parent) = record.parent_branch_id.as_deref() {
        validate_branch_id(parent)?;
    }
    validate_metadata_json(record.metadata_json.as_deref())?;
    if record.generation == 0 {
        return Err(BranchError::InvalidInput(
            "branch generation must be >= 1".to_owned(),
        ));
    }
    let parent_bytes = record
        .parent_branch_id
        .as_deref()
        .map_or(&[][..], str::as_bytes);
    let metadata_bytes = record
        .metadata_json
        .as_deref()
        .map_or(&[][..], str::as_bytes);
    let branch_bytes = record.branch_id.as_bytes();
    let total_len =
        BRANCH_RECORD_FIXED_BYTES + branch_bytes.len() + parent_bytes.len() + metadata_bytes.len();
    if total_len > MAX_ENTITY_INLINE_VALUE_BYTES {
        return Err(BranchError::InvalidInput(
            "encoded branch record exceeds inline entity value bound".to_owned(),
        ));
    }
    let mut flags = 0_u32;
    if record.parent_branch_id.is_some() {
        flags |= BRANCH_FLAG_HAS_PARENT;
    }
    if record.metadata_json.is_some() {
        flags |= BRANCH_FLAG_HAS_METADATA;
    }
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(BRANCH_RECORD_MAGIC);
    out.extend_from_slice(&BRANCH_RECORD_VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&record.generation.to_le_bytes());
    out.extend_from_slice(&record.created_at_ms.to_le_bytes());
    out.extend_from_slice(&record.updated_at_ms.to_le_bytes());
    out.extend_from_slice(&record.base_root_block_id.0);
    out.extend_from_slice(&record.head_root_block_id.0);
    out.extend_from_slice(&(branch_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(branch_bytes);
    out.extend_from_slice(&(parent_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(parent_bytes);
    out.extend_from_slice(&(metadata_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(metadata_bytes);
    debug_assert_eq!(out.len(), total_len);
    Ok(out)
}

fn read_slice<'a>(bytes: &'a [u8], offset: &mut usize, len: usize) -> io::Result<&'a [u8]> {
    let end = offset
        .checked_add(len)
        .ok_or_else(|| invalid_data("branch record offset overflow"))?;
    let slice = bytes
        .get(*offset..end)
        .ok_or_else(|| invalid_data("truncated branch record"))?;
    *offset = end;
    Ok(slice)
}

fn read_u16_le(bytes: &[u8], offset: &mut usize) -> io::Result<usize> {
    let raw: [u8; 2] = read_slice(bytes, offset, 2)?
        .try_into()
        .map_err(|_| invalid_data("truncated branch u16"))?;
    Ok(u16::from_le_bytes(raw) as usize)
}

fn read_u32_le(bytes: &[u8], offset: &mut usize) -> io::Result<u32> {
    let raw: [u8; 4] = read_slice(bytes, offset, 4)?
        .try_into()
        .map_err(|_| invalid_data("truncated branch u32"))?;
    Ok(u32::from_le_bytes(raw))
}

fn read_u64_le(bytes: &[u8], offset: &mut usize) -> io::Result<u64> {
    let raw: [u8; 8] = read_slice(bytes, offset, 8)?
        .try_into()
        .map_err(|_| invalid_data("truncated branch u64"))?;
    Ok(u64::from_le_bytes(raw))
}

fn decode_branch_record(bytes: &[u8]) -> io::Result<BranchRecord> {
    if bytes.len() < BRANCH_RECORD_FIXED_BYTES || bytes.len() > MAX_ENTITY_INLINE_VALUE_BYTES {
        return Err(invalid_data("invalid branch record length"));
    }
    if &bytes[..8] != BRANCH_RECORD_MAGIC {
        return Err(invalid_data("invalid branch record magic"));
    }
    let mut offset = 8;
    let version = read_u32_le(bytes, &mut offset)?;
    if version != BRANCH_RECORD_VERSION {
        return Err(invalid_data("unsupported branch record version"));
    }
    let flags = read_u32_le(bytes, &mut offset)?;
    if (flags & !BRANCH_VALID_FLAGS_MASK) != 0 {
        return Err(invalid_data("unknown branch record flags"));
    }
    let generation = read_u64_le(bytes, &mut offset)?;
    if generation == 0 {
        return Err(invalid_data("branch record has generation zero"));
    }
    let created_at_ms = read_u64_le(bytes, &mut offset)?;
    let updated_at_ms = read_u64_le(bytes, &mut offset)?;
    let base_bytes: [u8; 32] = read_slice(bytes, &mut offset, 32)?
        .try_into()
        .map_err(|_| invalid_data("truncated branch base root"))?;
    let head_bytes: [u8; 32] = read_slice(bytes, &mut offset, 32)?
        .try_into()
        .map_err(|_| invalid_data("truncated branch head root"))?;
    let base_root_block_id = BlockId(base_bytes);
    let head_root_block_id = BlockId(head_bytes);

    let branch_len = read_u16_le(bytes, &mut offset)?;
    if branch_len == 0 || branch_len > MAX_BRANCH_ID_BYTES {
        return Err(invalid_data("invalid branch_id length in branch record"));
    }
    let branch_id = std::str::from_utf8(read_slice(bytes, &mut offset, branch_len)?)
        .map_err(|_| invalid_data("non-UTF-8 branch_id in branch record"))?
        .to_owned();
    validate_branch_id(&branch_id).map_err(|e| invalid_data(e.to_string()))?;

    let parent_len = read_u16_le(bytes, &mut offset)?;
    let has_parent = (flags & BRANCH_FLAG_HAS_PARENT) != 0;
    let parent_branch_id = if has_parent {
        if parent_len == 0 || parent_len > MAX_BRANCH_ID_BYTES {
            return Err(invalid_data(
                "invalid parent_branch_id length in branch record",
            ));
        }
        let parent = std::str::from_utf8(read_slice(bytes, &mut offset, parent_len)?)
            .map_err(|_| invalid_data("non-UTF-8 parent_branch_id in branch record"))?
            .to_owned();
        validate_branch_id(&parent).map_err(|e| invalid_data(e.to_string()))?;
        Some(parent)
    } else {
        if parent_len != 0 {
            return Err(invalid_data("unexpected parent bytes in branch record"));
        }
        None
    };

    let metadata_len = read_u16_le(bytes, &mut offset)?;
    let has_metadata = (flags & BRANCH_FLAG_HAS_METADATA) != 0;
    let metadata_json = if has_metadata {
        if metadata_len > MAX_BRANCH_METADATA_JSON_BYTES {
            return Err(invalid_data("branch metadata_json exceeds bound"));
        }
        let metadata = std::str::from_utf8(read_slice(bytes, &mut offset, metadata_len)?)
            .map_err(|_| invalid_data("non-UTF-8 metadata_json in branch record"))?
            .to_owned();
        Some(metadata)
    } else {
        if metadata_len != 0 {
            return Err(invalid_data("unexpected metadata bytes in branch record"));
        }
        None
    };

    if offset != bytes.len() {
        return Err(invalid_data("branch record has trailing bytes"));
    }
    Ok(BranchRecord {
        branch_id,
        parent_branch_id,
        base_root_block_id,
        head_root_block_id,
        generation,
        created_at_ms,
        updated_at_ms,
        metadata_json,
    })
}

// ── GC / Backup / Verify Reachability Hooks (called from entity.rs) ──────────

/// Returns `true` if `encoded` is a valid key inside `BRANCH_RECORD_NAMESPACE`.
/// Returns `Err(InvalidData)` if the key uses `BRANCH_RECORD_NAMESPACE` with a
/// malformed scope or branch identifier.
pub(crate) fn is_branch_record_key(encoded: &[u8]) -> io::Result<bool> {
    if encoded.len() < 17 {
        return Ok(false);
    }
    let internal_id = AUTHORITY_INTERNAL_ID.to_be_bytes();
    if encoded[..8] != internal_id || encoded[8..16] != internal_id {
        return Ok(false);
    }
    let namespace_len = encoded[16] as usize;
    let namespace_end = 17_usize
        .checked_add(namespace_len)
        .ok_or_else(|| invalid_data("branch key length overflow"))?;
    let namespace = encoded
        .get(17..namespace_end)
        .ok_or_else(|| invalid_data("truncated authority-internal entity key"))?;
    if namespace != BRANCH_RECORD_NAMESPACE.as_bytes() {
        return Ok(false);
    }
    let identity = encoded
        .get(namespace_end..)
        .ok_or_else(|| invalid_data("truncated branch key identity"))?;
    if identity.len() <= BRANCH_KEY_SCOPE_PREFIX_BYTES {
        return Err(invalid_data("invalid branch record key"));
    }
    let tenant_bytes: [u8; 8] = identity[..8]
        .try_into()
        .map_err(|_| invalid_data("truncated branch tenant id"))?;
    let owner_bytes: [u8; 8] = identity[8..16]
        .try_into()
        .map_err(|_| invalid_data("truncated branch owner id"))?;
    let tenant_id = u64::from_be_bytes(tenant_bytes);
    let owner_id = u64::from_be_bytes(owner_bytes);
    if tenant_id == 0
        || owner_id == 0
        || tenant_id == AUTHORITY_INTERNAL_ID
        || owner_id == AUTHORITY_INTERNAL_ID
    {
        return Err(invalid_data("invalid branch record owner scope"));
    }
    let branch_id_bytes = &identity[BRANCH_KEY_SCOPE_PREFIX_BYTES..];
    let branch_id = std::str::from_utf8(branch_id_bytes)
        .map_err(|_| invalid_data("non-UTF-8 branch_id in key"))?;
    validate_branch_id(branch_id).map_err(|e| invalid_data(e.to_string()))?;
    Ok(true)
}

/// Decodes a live `BranchRecord` leaf entry during graph reachability walks
/// (offline GC, online GC, backup, verify) and verifies key/value consistency.
pub(crate) fn decode_branch_roots_for_reachability(
    key: &[u8],
    value: &[u8],
) -> io::Result<(BlockId, BlockId)> {
    let record = decode_branch_record(value)?;
    let namespace_len = key[16] as usize;
    let key_branch_id = &key[17 + namespace_len + BRANCH_KEY_SCOPE_PREFIX_BYTES..];
    if record.branch_id.as_bytes() != key_branch_id {
        return Err(invalid_data(
            "branch record payload branch_id disagrees with key",
        ));
    }
    Ok((record.base_root_block_id, record.head_root_block_id))
}

// ── Internal Tree & Commit Helpers ───────────────────────────────────────────

fn apply_tree_writes(
    tree: &Tree<'_>,
    base_tree_root: Option<BlockId>,
    writes: Vec<(Vec<u8>, Option<Vec<u8>>, u64)>,
    written_block_ids: &mut Vec<BlockId>,
) -> io::Result<Option<BlockId>> {
    let mut directory = tree.split_root(base_tree_root)?;
    directory.materialized = None;
    let (new_base, blocks) = tree.apply_batch(
        directory.base_root,
        writes,
        TombstoneReclaim {
            below: 0,
            mounts: &directory.mounts,
        },
    )?;
    written_block_ids.extend(blocks);
    directory.base_root = new_base;
    let next_root = if directory.mounts.is_empty() {
        directory.base_root
    } else {
        Some(tree.store_directory(&directory, written_block_ids)?)
    };
    if let Some(root) = next_root {
        written_block_ids.push(root);
    }
    Ok(next_root)
}

fn read_branch_record_raw(
    db: &EntityDatabase,
    key: &EntityKey,
) -> Result<Option<BranchRecord>, BranchError> {
    let visible = db.current_snapshot();
    if db.overlay_has_entries()? {
        let overlay = db.overlay_view_at(visible.sequence)?;
        if let Some((_, maybe_val)) = overlay.resolve_versioned(key.encoded(), visible.sequence) {
            return match maybe_val {
                Some(bytes) => Ok(Some(decode_branch_record(&bytes)?)),
                None => Ok(None),
            };
        }
    }
    let Some(entity) = db.cow_tree().get(visible.root, key.encoded())? else {
        return Ok(None);
    };
    let Some(bytes) = entity.value else {
        return Ok(None);
    };
    Ok(Some(decode_branch_record(&bytes)?))
}

fn scan_branch_records_in_range(
    db: &EntityDatabase,
    start: &EntityKey,
    end: &EntityKey,
) -> io::Result<Vec<BranchRecord>> {
    let visible = db.current_snapshot();
    let tree = db.cow_tree();
    let mut by_key: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
    let mut cursor = start.encoded().to_vec();
    let end_bytes = end.encoded();
    while cursor.as_slice() < end_bytes {
        let (rows, _) = tree.scan(
            visible.root,
            &cursor,
            end_bytes,
            MAX_ENTITY_RANGE_ROWS,
            &mut 0,
        )?;
        let count = rows.len();
        if count == 0 {
            break;
        }
        let mut last_key = Vec::new();
        for (raw_key, entity_val) in rows {
            last_key = raw_key.clone();
            if entity_val.value.is_some() {
                by_key.insert(raw_key, entity_val.value);
            }
        }
        if count < MAX_ENTITY_RANGE_ROWS {
            break;
        }
        last_key.push(0);
        cursor = last_key;
    }
    if db.overlay_has_entries()? {
        let overlay = db.overlay_view_at(visible.sequence)?;
        for (key, value) in overlay.range(start.encoded(), end_bytes, visible.sequence, false) {
            match value {
                Some(bytes) => {
                    by_key.insert(key.clone(), Some(bytes.clone()));
                }
                None => {
                    by_key.remove(key);
                }
            }
        }
    }
    let mut records = Vec::with_capacity(by_key.len());
    for (_, value) in by_key {
        if let Some(bytes) = value {
            records.push(decode_branch_record(&bytes)?);
        }
    }
    Ok(records)
}

fn commit_branch_record_update(
    db: &mut EntityDatabase,
    branch_key: EntityKey,
    record_bytes: Option<Vec<u8>>,
    extra_written_blocks: Vec<BlockId>,
    commit_sequence: u64,
) -> io::Result<u64> {
    let mut written_block_ids = extra_written_blocks;
    let next_main_root = {
        let tree = db.cow_tree();
        apply_tree_writes(
            &tree,
            db.current_snapshot().root,
            vec![(branch_key.encoded().to_vec(), record_bytes, commit_sequence)],
            &mut written_block_ids,
        )?
    };
    written_block_ids.sort_unstable();
    written_block_ids.dedup();
    if u32::try_from(written_block_ids.len()).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "branch commit block count exceeds u32 representation",
        ));
    }
    db.publish_atomic_root_commit(next_main_root, &written_block_ids, commit_sequence)
}

// ── Core Public Operations ───────────────────────────────────────────────────

/// Creates a new writable COW branch in O(1) with zero copying of existing
/// B+Tree data pages.
pub fn create_branch(
    db: &mut EntityDatabase,
    scope: BranchScope,
    name: &str,
    from_source: BranchSource<'_>,
    metadata_json: Option<String>,
) -> Result<BranchRecord, BranchError> {
    db.require_usable_authority()?;
    let _ = db.writer_engine()?;
    scope.validate()?;
    validate_branch_id(name)?;
    validate_metadata_json(metadata_json.as_deref())?;

    // Drain any pending write overlay before capturing LiveMain or committing
    // the tree-synchronous BranchRecord so authority_state_root stays complete.
    db.merge_overlay_fully()?;

    let key = branch_record_key(scope, name)?;
    if read_branch_record_raw(db, &key)?.is_some() {
        return Err(BranchError::AlreadyExists {
            branch_id: name.to_owned(),
        });
    }

    let (source_root, parent_branch_id) = match from_source {
        BranchSource::LiveMain => {
            let root = db
                .current_snapshot()
                .root
                .ok_or(BranchError::EmptySourceTree)?;
            (root, None)
        }
        BranchSource::Branch(parent_name) => {
            validate_branch_id(parent_name)?;
            let parent_key = branch_record_key(scope, parent_name)?;
            let parent =
                read_branch_record_raw(db, &parent_key)?.ok_or_else(|| BranchError::NotFound {
                    branch_id: parent_name.to_owned(),
                })?;
            (parent.head_root_block_id, Some(parent.branch_id))
        }
        BranchSource::RootBlock(block_id) => {
            // Verify block exists, passes checksum/content-hash, and decodes
            // as a valid entity root before persisting a durable reference.
            db.cow_tree().load_root(block_id)?;
            (block_id, None)
        }
    };

    let timestamp = now_ms();
    let record = BranchRecord {
        branch_id: name.to_owned(),
        parent_branch_id,
        base_root_block_id: source_root,
        head_root_block_id: source_root,
        generation: 1,
        created_at_ms: timestamp,
        updated_at_ms: timestamp,
        metadata_json,
    };
    let encoded = encode_branch_record(&record)?;
    let commit_sequence = db.writer_engine()?.next_sequence()?;
    // Include source_root so Engine verifies durability/presence atomically.
    commit_branch_record_update(db, key, Some(encoded), vec![source_root], commit_sequence)?;
    Ok(record)
}

/// Returns the durable [`BranchRecord`] for `(scope, name)`, or `Ok(None)` if
/// absent in this scope.
pub fn get_branch(
    db: &EntityDatabase,
    scope: BranchScope,
    name: &str,
) -> Result<Option<BranchRecord>, BranchError> {
    db.require_usable_authority()?;
    let key = branch_record_key(scope, name)?;
    read_branch_record_raw(db, &key)
}

/// Lists all live branches visible inside `scope` in canonical `branch_id` order.
pub fn list_branches(
    db: &EntityDatabase,
    scope: BranchScope,
) -> Result<Vec<BranchRecord>, BranchError> {
    db.require_usable_authority()?;
    let (start, end) = branch_scope_range(scope)?;
    Ok(scan_branch_records_in_range(db, &start, &end)?)
}

/// Opens a pinned, read-only MVCC view directly over a branch's immutable
/// `head_root_block_id` COW B+Tree pages.
pub fn begin_branch_read<'a>(
    db: &'a EntityDatabase,
    scope: BranchScope,
    name: &str,
) -> Result<BranchReadView<'a>, BranchError> {
    db.require_usable_authority()?;
    let key = branch_record_key(scope, name)?;
    let branch = read_branch_record_raw(db, &key)?.ok_or_else(|| BranchError::NotFound {
        branch_id: name.to_owned(),
    })?;
    // Verify the head root is readable before handing out the view.
    db.cow_tree().load_root(branch.head_root_block_id)?;
    let pin = db.pin_root_snapshot(branch.head_root_block_id)?;
    Ok(BranchReadView {
        database: db,
        scope,
        branch,
        _pin: pin,
    })
}

/// Atomically applies `mutations` directly onto a branch's COW B+Tree head,
/// guarded by CAS on `expected_generation` to prevent lost updates and ABA races.
///
/// Shares all untouched B+Tree subtrees with the prior head, sibling branches,
/// and `main`, and persists the new pages plus the updated `BranchRecord` in
/// one atomic `Engine` WAL + CONTROL transaction.
pub fn commit_branch_mutations(
    db: &mut EntityDatabase,
    scope: BranchScope,
    name: &str,
    expected_generation: u64,
    mutations: Vec<BranchMutation>,
) -> Result<BranchRecord, BranchError> {
    db.require_usable_authority()?;
    let _ = db.writer_engine()?;
    scope.validate()?;
    validate_branch_id(name)?;

    // Validate all mutations upfront before touching any page or flushing.
    let mut coalesced: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
    for mutation in mutations {
        match mutation {
            BranchMutation::Put { key, value } => {
                scope.ensure_key(&key)?;
                if value.len() > MAX_ENTITY_INLINE_VALUE_BYTES {
                    return Err(BranchError::InvalidInput(format!(
                        "entity value exceeds {} bytes; use a blob reference",
                        MAX_ENTITY_INLINE_VALUE_BYTES
                    )));
                }
                coalesced.insert(key.encoded().to_vec(), Some(value));
            }
            BranchMutation::Delete { key } => {
                scope.ensure_key(&key)?;
                coalesced.insert(key.encoded().to_vec(), None);
            }
        }
    }

    db.merge_overlay_fully()?;

    let branch_key = branch_record_key(scope, name)?;
    let current =
        read_branch_record_raw(db, &branch_key)?.ok_or_else(|| BranchError::NotFound {
            branch_id: name.to_owned(),
        })?;
    if current.generation != expected_generation {
        return Err(BranchError::Conflict(BranchConflictError {
            branch_id: current.branch_id,
            expected_generation,
            actual_generation: current.generation,
        }));
    }
    let next_generation = current
        .generation
        .checked_add(1)
        .ok_or_else(|| BranchError::InvalidInput("branch generation overflow".to_owned()))?;

    let commit_sequence = db.writer_engine()?.next_sequence()?;
    let mut staged_blocks = Vec::new();
    let new_head_root = if coalesced.is_empty() {
        staged_blocks.push(current.head_root_block_id);
        current.head_root_block_id
    } else {
        let writes: Vec<(Vec<u8>, Option<Vec<u8>>, u64)> = coalesced
            .into_iter()
            .map(|(k, v)| (k, v, commit_sequence))
            .collect();
        let tree = db.cow_tree();
        apply_tree_writes(
            &tree,
            Some(current.head_root_block_id),
            writes,
            &mut staged_blocks,
        )?
        .ok_or_else(|| invalid_data("branch mutation unexpectedly emptied COW root"))?
    };

    let updated = BranchRecord {
        branch_id: current.branch_id,
        parent_branch_id: current.parent_branch_id,
        base_root_block_id: current.base_root_block_id,
        head_root_block_id: new_head_root,
        generation: next_generation,
        created_at_ms: current.created_at_ms,
        updated_at_ms: now_ms().max(current.updated_at_ms),
        metadata_json: current.metadata_json,
    };
    let encoded = encode_branch_record(&updated)?;
    commit_branch_record_update(
        db,
        branch_key,
        Some(encoded),
        staged_blocks,
        commit_sequence,
    )?;
    Ok(updated)
}

/// Atomically deletes a branch record (CAS-checked against `expected_generation`),
/// dropping reachability of its exclusive COW pages so GC can reclaim them.
pub fn delete_branch(
    db: &mut EntityDatabase,
    scope: BranchScope,
    name: &str,
    expected_generation: u64,
) -> Result<BranchRecord, BranchError> {
    db.require_usable_authority()?;
    let _ = db.writer_engine()?;
    scope.validate()?;
    validate_branch_id(name)?;
    db.merge_overlay_fully()?;

    let branch_key = branch_record_key(scope, name)?;
    let current =
        read_branch_record_raw(db, &branch_key)?.ok_or_else(|| BranchError::NotFound {
            branch_id: name.to_owned(),
        })?;
    if current.generation != expected_generation {
        return Err(BranchError::Conflict(BranchConflictError {
            branch_id: current.branch_id,
            expected_generation,
            actual_generation: current.generation,
        }));
    }

    let commit_sequence = db.writer_engine()?.next_sequence()?;
    commit_branch_record_update(db, branch_key, None, Vec::new(), commit_sequence)?;
    Ok(current)
}

// ── O(changed_subtrees) Structural COW Diff ──────────────────────────────────

enum DiffNode {
    Subtree {
        block_id: BlockId,
        level: Option<u8>,
        lower: Option<Vec<u8>>,
        upper: Option<Vec<u8>>,
        preloaded: Option<Arc<RootNode>>,
    },
    LeafCursor {
        node: Arc<RootNode>,
        index: usize,
        end_index: usize,
    },
}

impl DiffNode {
    fn leaf_entry(&self) -> (&[u8], &[u8]) {
        match self {
            Self::LeafCursor { node, index, .. } => match &**node {
                RootNode::Page(Page::Leaf(leaf)) => (
                    leaf.key_at(*index),
                    leaf.value_at(*index)
                        .expect("LeafCursor always advances onto a live entry"),
                ),
                _ => unreachable!("LeafCursor always wraps RootNode::Page(Page::Leaf)"),
            },
            Self::Subtree { .. } => unreachable!("expected LeafCursor"),
        }
    }

    /// Advances a `LeafCursor` to the next live (non-tombstone) entry; returns
    /// `false` if the cursor is exhausted and should be popped.
    fn advance_leaf(&mut self) -> bool {
        match self {
            Self::LeafCursor {
                node,
                index,
                end_index,
            } => {
                let RootNode::Page(Page::Leaf(leaf)) = &**node else {
                    unreachable!("LeafCursor always wraps RootNode::Page(Page::Leaf)");
                };
                *index += 1;
                while *index < *end_index && leaf.value_at(*index).is_none() {
                    *index += 1;
                }
                *index < *end_index
            }
            Self::Subtree { .. } => unreachable!("expected LeafCursor"),
        }
    }
}

enum UnwrappedRoot {
    Empty,
    Page {
        block_id: BlockId,
        node: Arc<RootNode>,
    },
    MountedDirectory,
}

fn unwrap_plain_root(
    tree: &Tree<'_>,
    root: Option<BlockId>,
    stats: &mut DiffStats,
) -> io::Result<UnwrappedRoot> {
    let mut current = root;
    for _ in 0..=MAX_DIRECTORY_UNWRAP_DEPTH {
        let Some(block_id) = current else {
            return Ok(UnwrappedRoot::Empty);
        };
        let node = tree.load_node(block_id)?;
        stats.pages_visited += 1;
        match &*node {
            RootNode::Page(_) => {
                return Ok(UnwrappedRoot::Page { block_id, node });
            }
            RootNode::Directory(directory) if directory.mounts.is_empty() => {
                current = directory.base_root;
            }
            RootNode::Directory(_) => {
                return Ok(UnwrappedRoot::MountedDirectory);
            }
        }
    }
    Err(invalid_data("entity root directory exceeds maximum depth"))
}

fn expand_diff_subtree(
    tree: &Tree<'_>,
    subtree: DiffNode,
    scope_start: &[u8],
    scope_end: &[u8],
    stack: &mut Vec<DiffNode>,
    stats: &mut DiffStats,
) -> io::Result<()> {
    let DiffNode::Subtree {
        block_id,
        upper,
        preloaded,
        ..
    } = subtree
    else {
        unreachable!("expand_diff_subtree requires DiffNode::Subtree");
    };
    let node = match preloaded {
        Some(node) => node,
        None => {
            stats.pages_visited += 1;
            tree.load_node(block_id)?
        }
    };
    match &*node {
        RootNode::Page(Page::Internal(internal)) => {
            let (lo, hi) = internal.overlap_range(scope_start, scope_end);
            let child_level = internal.level.checked_sub(1);
            for index in (lo..hi).rev() {
                let child_lower = internal.key_at(index);
                let child_upper = if index + 1 < internal.len() {
                    Some(internal.key_at(index + 1).to_vec())
                } else {
                    upper.clone()
                };
                if child_lower >= scope_end {
                    continue;
                }
                if child_upper.as_deref().is_some_and(|u| u <= scope_start) {
                    continue;
                }
                stack.push(DiffNode::Subtree {
                    block_id: internal.block_id_at(index),
                    level: child_level,
                    lower: Some(child_lower.to_vec()),
                    upper: child_upper,
                    preloaded: None,
                });
            }
        }
        RootNode::Page(Page::Leaf(leaf)) => {
            let (mut lo, hi) = leaf.range_bounds(scope_start, scope_end);
            while lo < hi && leaf.value_at(lo).is_none() {
                lo += 1;
            }
            if lo < hi {
                stack.push(DiffNode::LeafCursor {
                    node,
                    index: lo,
                    end_index: hi,
                });
            }
        }
        RootNode::Directory(_) => {
            return Err(invalid_data(
                "unexpected root directory below entity B+Tree root",
            ));
        }
    }
    Ok(())
}

fn scan_all_live_in_scope(
    tree: &Tree<'_>,
    root: Option<BlockId>,
    scope_start: &[u8],
    scope_end: &[u8],
    stats: &mut DiffStats,
) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut rows_out = Vec::new();
    let Some(root_id) = root else {
        return Ok(rows_out);
    };
    let mut cursor = scope_start.to_vec();
    while cursor.as_slice() < scope_end {
        let (rows, leaves) = tree.scan(
            Some(root_id),
            &cursor,
            scope_end,
            MAX_ENTITY_RANGE_ROWS,
            &mut 0,
        )?;
        stats.pages_visited += leaves.len() as u64;
        let count = rows.len();
        if count == 0 {
            break;
        }
        let mut last_key = Vec::new();
        for (raw_key, entity_value) in rows {
            last_key = raw_key.clone();
            if let Some(value) = entity_value.value {
                rows_out.push((raw_key, value));
            }
        }
        if count < MAX_ENTITY_RANGE_ROWS {
            break;
        }
        last_key.push(0);
        cursor = last_key;
    }
    Ok(rows_out)
}

fn diff_sorted_vectors(
    left: Vec<(Vec<u8>, Vec<u8>)>,
    right: Vec<(Vec<u8>, Vec<u8>)>,
) -> Vec<BranchDiffEntry> {
    let mut entries = Vec::new();
    let mut li = left.into_iter().peekable();
    let mut ri = right.into_iter().peekable();
    loop {
        match (li.peek(), ri.peek()) {
            (Some((lk, _)), Some((rk, _))) => match lk.cmp(rk) {
                Ordering::Less => {
                    if let Some((k, v)) = li.next() {
                        entries.push(BranchDiffEntry::Deleted {
                            key: EntityKey::from_verified_encoded(k),
                            old_value: v,
                        });
                    }
                }
                Ordering::Greater => {
                    if let Some((k, v)) = ri.next() {
                        entries.push(BranchDiffEntry::Added {
                            key: EntityKey::from_verified_encoded(k),
                            value: v,
                        });
                    }
                }
                Ordering::Equal => {
                    if let (Some((k, lv)), Some((_, rv))) = (li.next(), ri.next()) {
                        if lv != rv {
                            entries.push(BranchDiffEntry::Modified {
                                key: EntityKey::from_verified_encoded(k),
                                old_value: lv,
                                new_value: rv,
                            });
                        }
                    }
                }
            },
            (Some(_), None) => {
                for (k, v) in li {
                    entries.push(BranchDiffEntry::Deleted {
                        key: EntityKey::from_verified_encoded(k),
                        old_value: v,
                    });
                }
                break;
            }
            (None, Some(_)) => {
                for (k, v) in ri {
                    entries.push(BranchDiffEntry::Added {
                        key: EntityKey::from_verified_encoded(k),
                        value: v,
                    });
                }
                break;
            }
            (None, None) => break,
        }
    }
    entries
}

/// Core structural COW B+Tree diff over `[scope_start, scope_end)`.
///
/// Walks `left_root` and `right_root` in lockstep across arbitrary B+Tree
/// heights and split boundaries, immediately pruning any internal or leaf
/// subtree where `left_block_id == right_block_id`.
fn diff_tree_roots(
    tree: &Tree<'_>,
    left_root: Option<BlockId>,
    right_root: Option<BlockId>,
    scope_start: &[u8],
    scope_end: &[u8],
) -> io::Result<BranchDiff> {
    let mut stats = DiffStats::default();
    if left_root == right_root {
        if left_root.is_some() {
            stats.subtrees_skipped += 1;
        }
        return Ok(BranchDiff {
            entries: Vec::new(),
            stats,
        });
    }

    let left_unwrapped = unwrap_plain_root(tree, left_root, &mut stats)?;
    let right_unwrapped = unwrap_plain_root(tree, right_root, &mut stats)?;

    let mut left_stack: Vec<DiffNode> = Vec::new();
    let mut right_stack: Vec<DiffNode> = Vec::new();

    match (left_unwrapped, right_unwrapped) {
        (UnwrappedRoot::MountedDirectory, _) | (_, UnwrappedRoot::MountedDirectory) => {
            let left_rows =
                scan_all_live_in_scope(tree, left_root, scope_start, scope_end, &mut stats)?;
            let right_rows =
                scan_all_live_in_scope(tree, right_root, scope_start, scope_end, &mut stats)?;
            return Ok(BranchDiff {
                entries: diff_sorted_vectors(left_rows, right_rows),
                stats,
            });
        }
        (UnwrappedRoot::Empty, UnwrappedRoot::Empty) => {
            return Ok(BranchDiff {
                entries: Vec::new(),
                stats,
            });
        }
        (
            UnwrappedRoot::Page {
                block_id: lid,
                node: lnode,
            },
            UnwrappedRoot::Page {
                block_id: rid,
                node: rnode,
            },
        ) => {
            if lid == rid {
                stats.subtrees_skipped += 1;
                return Ok(BranchDiff {
                    entries: Vec::new(),
                    stats,
                });
            }
            let (llevel, lfirst) = match &*lnode {
                RootNode::Page(p) => (p.level(), p.first_key()?),
                RootNode::Directory(_) => unreachable!(),
            };
            let (rlevel, rfirst) = match &*rnode {
                RootNode::Page(p) => (p.level(), p.first_key()?),
                RootNode::Directory(_) => unreachable!(),
            };
            left_stack.push(DiffNode::Subtree {
                block_id: lid,
                level: Some(llevel),
                lower: Some(lfirst),
                upper: None,
                preloaded: Some(lnode),
            });
            right_stack.push(DiffNode::Subtree {
                block_id: rid,
                level: Some(rlevel),
                lower: Some(rfirst),
                upper: None,
                preloaded: Some(rnode),
            });
        }
        (
            UnwrappedRoot::Page {
                block_id: lid,
                node: lnode,
            },
            UnwrappedRoot::Empty,
        ) => {
            let (llevel, lfirst) = match &*lnode {
                RootNode::Page(p) => (p.level(), p.first_key()?),
                RootNode::Directory(_) => unreachable!(),
            };
            left_stack.push(DiffNode::Subtree {
                block_id: lid,
                level: Some(llevel),
                lower: Some(lfirst),
                upper: None,
                preloaded: Some(lnode),
            });
        }
        (
            UnwrappedRoot::Empty,
            UnwrappedRoot::Page {
                block_id: rid,
                node: rnode,
            },
        ) => {
            let (rlevel, rfirst) = match &*rnode {
                RootNode::Page(p) => (p.level(), p.first_key()?),
                RootNode::Directory(_) => unreachable!(),
            };
            right_stack.push(DiffNode::Subtree {
                block_id: rid,
                level: Some(rlevel),
                lower: Some(rfirst),
                upper: None,
                preloaded: Some(rnode),
            });
        }
    }

    let mut entries = Vec::new();
    loop {
        match (left_stack.last(), right_stack.last()) {
            (None, None) => break,
            (Some(_), None) => {
                let Some(node) = left_stack.pop() else {
                    break;
                };
                match node {
                    node @ DiffNode::Subtree { .. } => {
                        expand_diff_subtree(
                            tree,
                            node,
                            scope_start,
                            scope_end,
                            &mut left_stack,
                            &mut stats,
                        )?;
                    }
                    mut cursor @ DiffNode::LeafCursor { .. } => loop {
                        let (k, v) = cursor.leaf_entry();
                        entries.push(BranchDiffEntry::Deleted {
                            key: EntityKey::from_verified_encoded(k.to_vec()),
                            old_value: v.to_vec(),
                        });
                        if !cursor.advance_leaf() {
                            break;
                        }
                    },
                }
            }
            (None, Some(_)) => {
                let Some(node) = right_stack.pop() else {
                    break;
                };
                match node {
                    node @ DiffNode::Subtree { .. } => {
                        expand_diff_subtree(
                            tree,
                            node,
                            scope_start,
                            scope_end,
                            &mut right_stack,
                            &mut stats,
                        )?;
                    }
                    mut cursor @ DiffNode::LeafCursor { .. } => loop {
                        let (k, v) = cursor.leaf_entry();
                        entries.push(BranchDiffEntry::Added {
                            key: EntityKey::from_verified_encoded(k.to_vec()),
                            value: v.to_vec(),
                        });
                        if !cursor.advance_leaf() {
                            break;
                        }
                    },
                }
            }
            // Case 1: Identical content-addressed subtree on both sides -> O(1) prune!
            (
                Some(DiffNode::Subtree { block_id: l_id, .. }),
                Some(DiffNode::Subtree { block_id: r_id, .. }),
            ) if l_id == r_id => {
                left_stack.pop();
                right_stack.pop();
                stats.subtrees_skipped += 1;
            }
            // Case 2: Both tops are live leaf cursors -> exact key/value comparison.
            (Some(DiffNode::LeafCursor { .. }), Some(DiffNode::LeafCursor { .. })) => {
                let cmp = match (left_stack.last(), right_stack.last()) {
                    (Some(l), Some(r)) => l.leaf_entry().0.cmp(r.leaf_entry().0),
                    _ => break,
                };
                match cmp {
                    Ordering::Less => {
                        if let Some(top) = left_stack.last_mut() {
                            let (lk, lv) = top.leaf_entry();
                            entries.push(BranchDiffEntry::Deleted {
                                key: EntityKey::from_verified_encoded(lk.to_vec()),
                                old_value: lv.to_vec(),
                            });
                            if !top.advance_leaf() {
                                left_stack.pop();
                            }
                        }
                    }
                    Ordering::Greater => {
                        if let Some(top) = right_stack.last_mut() {
                            let (rk, rv) = top.leaf_entry();
                            entries.push(BranchDiffEntry::Added {
                                key: EntityKey::from_verified_encoded(rk.to_vec()),
                                value: rv.to_vec(),
                            });
                            if !top.advance_leaf() {
                                right_stack.pop();
                            }
                        }
                    }
                    Ordering::Equal => {
                        if let (Some(l), Some(r)) = (left_stack.last(), right_stack.last()) {
                            let (lk, lv) = l.leaf_entry();
                            let (_, rv) = r.leaf_entry();
                            if lv != rv {
                                entries.push(BranchDiffEntry::Modified {
                                    key: EntityKey::from_verified_encoded(lk.to_vec()),
                                    old_value: lv.to_vec(),
                                    new_value: rv.to_vec(),
                                });
                            }
                        }
                        if left_stack.last_mut().is_some_and(|top| !top.advance_leaf()) {
                            left_stack.pop();
                        }
                        if right_stack
                            .last_mut()
                            .is_some_and(|top| !top.advance_leaf())
                        {
                            right_stack.pop();
                        }
                    }
                }
            }
            // Case 3a: Left is Subtree, Right is LeafCursor.
            // If Right's current key lies strictly before Left's subtree lower bound,
            // emit Right without expanding Left so Left stays intact for future pruning.
            (Some(DiffNode::Subtree { lower: l_lower, .. }), Some(DiffNode::LeafCursor { .. })) => {
                let right_before_left = l_lower.as_deref().is_some_and(|l_low| {
                    right_stack
                        .last()
                        .is_some_and(|top| top.leaf_entry().0 < l_low)
                });
                if right_before_left {
                    if let Some(top) = right_stack.last_mut() {
                        let (rk, rv) = top.leaf_entry();
                        entries.push(BranchDiffEntry::Added {
                            key: EntityKey::from_verified_encoded(rk.to_vec()),
                            value: rv.to_vec(),
                        });
                        if !top.advance_leaf() {
                            right_stack.pop();
                        }
                    }
                } else if let Some(node) = left_stack.pop() {
                    expand_diff_subtree(
                        tree,
                        node,
                        scope_start,
                        scope_end,
                        &mut left_stack,
                        &mut stats,
                    )?;
                }
            }
            // Case 3b: Left is LeafCursor, Right is Subtree.
            (Some(DiffNode::LeafCursor { .. }), Some(DiffNode::Subtree { lower: r_lower, .. })) => {
                let left_before_right = r_lower.as_deref().is_some_and(|r_low| {
                    left_stack
                        .last()
                        .is_some_and(|top| top.leaf_entry().0 < r_low)
                });
                if left_before_right {
                    if let Some(top) = left_stack.last_mut() {
                        let (lk, lv) = top.leaf_entry();
                        entries.push(BranchDiffEntry::Deleted {
                            key: EntityKey::from_verified_encoded(lk.to_vec()),
                            old_value: lv.to_vec(),
                        });
                        if !top.advance_leaf() {
                            left_stack.pop();
                        }
                    }
                } else if let Some(node) = right_stack.pop() {
                    expand_diff_subtree(
                        tree,
                        node,
                        scope_start,
                        scope_end,
                        &mut right_stack,
                        &mut stats,
                    )?;
                }
            }
            // Case 3c: Both tops are distinct Subtrees.
            // Expand the side with the smaller lower bound first; on equal lower
            // bounds, expand the higher-level subtree so lower-level shared
            // subtrees stay unexpanded and get pruned by Case 1.
            (
                Some(DiffNode::Subtree {
                    lower: l_lower,
                    level: l_level,
                    ..
                }),
                Some(DiffNode::Subtree {
                    lower: r_lower,
                    level: r_level,
                    ..
                }),
            ) => {
                let expand_side = match l_lower.as_deref().cmp(&r_lower.as_deref()) {
                    Ordering::Less => 1_u8,    // expand left
                    Ordering::Greater => 2_u8, // expand right
                    Ordering::Equal => match l_level.cmp(r_level) {
                        Ordering::Greater => 1_u8,
                        Ordering::Less => 2_u8,
                        Ordering::Equal => 3_u8, // expand both
                    },
                };
                if (expand_side & 1) != 0 {
                    if let Some(node) = left_stack.pop() {
                        expand_diff_subtree(
                            tree,
                            node,
                            scope_start,
                            scope_end,
                            &mut left_stack,
                            &mut stats,
                        )?;
                    }
                }
                if (expand_side & 2) != 0 {
                    if let Some(node) = right_stack.pop() {
                        expand_diff_subtree(
                            tree,
                            node,
                            scope_start,
                            scope_end,
                            &mut right_stack,
                            &mut stats,
                        )?;
                    }
                }
            }
        }
    }

    Ok(BranchDiff { entries, stats })
}

struct ResolvedTarget {
    root: Option<BlockId>,
    is_live_main: bool,
}

fn resolve_target(
    db: &EntityDatabase,
    scope: BranchScope,
    target: BranchTarget<'_>,
) -> Result<ResolvedTarget, BranchError> {
    match target {
        BranchTarget::Branch(name) => {
            let key = branch_record_key(scope, name)?;
            let branch =
                read_branch_record_raw(db, &key)?.ok_or_else(|| BranchError::NotFound {
                    branch_id: name.to_owned(),
                })?;
            Ok(ResolvedTarget {
                root: Some(branch.head_root_block_id),
                is_live_main: false,
            })
        }
        BranchTarget::BranchBase(name) => {
            let key = branch_record_key(scope, name)?;
            let branch =
                read_branch_record_raw(db, &key)?.ok_or_else(|| BranchError::NotFound {
                    branch_id: name.to_owned(),
                })?;
            Ok(ResolvedTarget {
                root: Some(branch.base_root_block_id),
                is_live_main: false,
            })
        }
        BranchTarget::RootBlock(block_id) => {
            db.cow_tree().load_root(block_id)?;
            Ok(ResolvedTarget {
                root: Some(block_id),
                is_live_main: false,
            })
        }
        BranchTarget::LiveMain => Ok(ResolvedTarget {
            root: db.current_snapshot().root,
            is_live_main: true,
        }),
    }
}

/// Computes the exact structural COW diff from `base` to `target` within `scope`.
///
/// Walks both B+Tree roots in lockstep and prunes any identical subtree
/// (`left_block_id == right_block_id`) in O(1), reporting exact `DiffStats`.
pub fn diff_branches(
    db: &EntityDatabase,
    scope: BranchScope,
    base: BranchTarget<'_>,
    target: BranchTarget<'_>,
) -> Result<BranchDiff, BranchError> {
    db.require_usable_authority()?;
    scope.validate()?;
    let left = resolve_target(db, scope, base)?;
    let right = resolve_target(db, scope, target)?;
    let (scope_start, scope_end) = scope.key_bounds();
    let tree = db.cow_tree();

    if left.is_live_main && right.is_live_main {
        return Ok(BranchDiff {
            entries: Vec::new(),
            stats: DiffStats {
                pages_visited: 0,
                subtrees_skipped: u64::from(left.root.is_some()),
            },
        });
    }

    let mut diff = diff_tree_roots(&tree, left.root, right.root, &scope_start, &scope_end)?;

    // If either side refers to LiveMain while the deferred write overlay holds
    // uncommitted-to-tree mutations inside this scope, fold only those pending
    // overlay keys into the diff so callers always observe the exact logical state.
    if (left.is_live_main || right.is_live_main) && db.overlay_has_entries()? {
        let visible_seq = db.current_snapshot().sequence;
        let overlay = db.overlay_view_at(visible_seq)?;
        let overlay_entries: Vec<(Vec<u8>, Option<Vec<u8>>)> = overlay
            .range(&scope_start, &scope_end, visible_seq, false)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !overlay_entries.is_empty() {
            let mut merged: BTreeMap<Vec<u8>, BranchDiffEntry> = diff
                .entries
                .into_iter()
                .map(|entry| (entry.key().encoded().to_vec(), entry))
                .collect();
            for (raw_key, overlay_val) in overlay_entries {
                let (left_val, right_val) = if left.is_live_main {
                    let r = tree.get(right.root, &raw_key)?.and_then(|v| v.value);
                    (overlay_val, r)
                } else {
                    let l = tree.get(left.root, &raw_key)?.and_then(|v| v.value);
                    (l, overlay_val)
                };
                match (left_val, right_val) {
                    (None, None) => {
                        merged.remove(&raw_key);
                    }
                    (Some(lv), Some(rv)) if lv == rv => {
                        merged.remove(&raw_key);
                    }
                    (None, Some(rv)) => {
                        merged.insert(
                            raw_key.clone(),
                            BranchDiffEntry::Added {
                                key: EntityKey::from_verified_encoded(raw_key),
                                value: rv,
                            },
                        );
                    }
                    (Some(lv), None) => {
                        merged.insert(
                            raw_key.clone(),
                            BranchDiffEntry::Deleted {
                                key: EntityKey::from_verified_encoded(raw_key),
                                old_value: lv,
                            },
                        );
                    }
                    (Some(lv), Some(rv)) => {
                        merged.insert(
                            raw_key.clone(),
                            BranchDiffEntry::Modified {
                                key: EntityKey::from_verified_encoded(raw_key),
                                old_value: lv,
                                new_value: rv,
                            },
                        );
                    }
                }
            }
            diff.entries = merged.into_values().collect();
        }
    }

    Ok(diff)
}

// ── 3-Way Structural COW Merge ───────────────────────────────────────────────

/// Performs a 3-way structural COW merge of `src_name` into `dst_name` using
/// `src.base_root_block_id` as the Lowest Common Ancestor (LCA).
pub fn merge_branch(
    db: &mut EntityDatabase,
    scope: BranchScope,
    src_name: &str,
    dst_name: &str,
    expected_dst_gen: u64,
    policy: MergeConflictPolicy,
) -> Result<MergeReceipt, BranchError> {
    merge_branch_with_base(
        db,
        scope,
        BranchTarget::BranchBase(src_name),
        src_name,
        dst_name,
        expected_dst_gen,
        policy,
    )
}

/// Performs a 3-way structural COW merge of `src_name` into `dst_name` using an
/// explicit common ancestor `base`.
pub fn merge_branch_with_base(
    db: &mut EntityDatabase,
    scope: BranchScope,
    base: BranchTarget<'_>,
    src_name: &str,
    dst_name: &str,
    expected_dst_gen: u64,
    policy: MergeConflictPolicy,
) -> Result<MergeReceipt, BranchError> {
    db.require_usable_authority()?;
    let _ = db.writer_engine()?;
    scope.validate()?;
    validate_branch_id(src_name)?;
    validate_branch_id(dst_name)?;
    if src_name == dst_name {
        return Err(BranchError::InvalidInput(
            "cannot merge a branch into itself".to_owned(),
        ));
    }

    db.merge_overlay_fully()?;

    let src_key = branch_record_key(scope, src_name)?;
    let dst_key = branch_record_key(scope, dst_name)?;
    let src = read_branch_record_raw(db, &src_key)?.ok_or_else(|| BranchError::NotFound {
        branch_id: src_name.to_owned(),
    })?;
    let dst = read_branch_record_raw(db, &dst_key)?.ok_or_else(|| BranchError::NotFound {
        branch_id: dst_name.to_owned(),
    })?;
    if dst.generation != expected_dst_gen {
        return Err(BranchError::Conflict(BranchConflictError {
            branch_id: dst.branch_id,
            expected_generation: expected_dst_gen,
            actual_generation: dst.generation,
        }));
    }

    let base_resolved = resolve_target(db, scope, base)?;
    let (scope_start, scope_end) = scope.key_bounds();
    let tree = db.cow_tree();

    let src_diff = diff_tree_roots(
        &tree,
        base_resolved.root,
        Some(src.head_root_block_id),
        &scope_start,
        &scope_end,
    )?;
    let dst_diff = diff_tree_roots(
        &tree,
        base_resolved.root,
        Some(dst.head_root_block_id),
        &scope_start,
        &scope_end,
    )?;

    let mut dst_changes: BTreeMap<Vec<u8>, BranchDiffEntry> = dst_diff
        .entries
        .into_iter()
        .map(|entry| (entry.key().encoded().to_vec(), entry))
        .collect();

    let mut conflicts = Vec::new();
    let mut mutations: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();

    for src_entry in src_diff.entries {
        let raw_key = src_entry.key().encoded().to_vec();
        let (src_base_val, src_new_val) = match src_entry {
            BranchDiffEntry::Added { value, .. } => (None, Some(value)),
            BranchDiffEntry::Modified {
                old_value,
                new_value,
                ..
            } => (Some(old_value), Some(new_value)),
            BranchDiffEntry::Deleted { old_value, .. } => (Some(old_value), None),
        };

        match dst_changes.remove(&raw_key) {
            None => {
                // Disjoint change on source only -> apply cleanly to destination.
                mutations.insert(raw_key, src_new_val);
            }
            Some(dst_entry) => {
                let dst_new_val = match dst_entry {
                    BranchDiffEntry::Added { value, .. } => Some(value),
                    BranchDiffEntry::Modified { new_value, .. } => Some(new_value),
                    BranchDiffEntry::Deleted { .. } => None,
                };
                if src_new_val == dst_new_val {
                    // Identical convergence on both branches -> no conflict, no write needed.
                    continue;
                }
                conflicts.push(MergeConflict {
                    key: EntityKey::from_verified_encoded(raw_key.clone()),
                    base_value: src_base_val,
                    source_value: src_new_val.clone(),
                    destination_value: dst_new_val,
                });
                match policy {
                    MergeConflictPolicy::AbortOnConflict => {}
                    MergeConflictPolicy::SourceWins => {
                        mutations.insert(raw_key, src_new_val);
                    }
                    MergeConflictPolicy::DestinationWins => {
                        // Destination keeps its existing state.
                    }
                }
            }
        }
    }

    if !conflicts.is_empty() && policy == MergeConflictPolicy::AbortOnConflict {
        return Err(BranchError::MergeConflicts(conflicts));
    }

    let next_dst_generation = dst
        .generation
        .checked_add(1)
        .ok_or_else(|| BranchError::InvalidInput("branch generation overflow".to_owned()))?;
    let applied_count = mutations.len();
    let commit_sequence = db.writer_engine()?.next_sequence()?;
    let mut staged_blocks = Vec::new();
    let new_dst_root = if mutations.is_empty() {
        staged_blocks.push(dst.head_root_block_id);
        dst.head_root_block_id
    } else {
        let writes: Vec<(Vec<u8>, Option<Vec<u8>>, u64)> = mutations
            .into_iter()
            .map(|(k, v)| (k, v, commit_sequence))
            .collect();
        let tree = db.cow_tree();
        apply_tree_writes(
            &tree,
            Some(dst.head_root_block_id),
            writes,
            &mut staged_blocks,
        )?
        .ok_or_else(|| invalid_data("branch merge unexpectedly emptied COW root"))?
    };

    let updated_dst = BranchRecord {
        branch_id: dst.branch_id,
        parent_branch_id: dst.parent_branch_id,
        base_root_block_id: dst.base_root_block_id,
        head_root_block_id: new_dst_root,
        generation: next_dst_generation,
        created_at_ms: dst.created_at_ms,
        updated_at_ms: now_ms().max(dst.updated_at_ms),
        metadata_json: dst.metadata_json,
    };
    let encoded = encode_branch_record(&updated_dst)?;
    commit_branch_record_update(db, dst_key, Some(encoded), staged_blocks, commit_sequence)?;

    Ok(MergeReceipt {
        new_dst_root,
        new_dst_generation: next_dst_generation,
        applied_count,
        conflicts,
        src_diff_stats: src_diff.stats,
        dst_diff_stats: dst_diff.stats,
    })
}

// ── EntityDatabase Inherent Ergonomic Methods ────────────────────────────────

impl EntityDatabase {
    /// Creates a new writable COW branch in `scope` (O(1) fork).
    pub fn create_branch(
        &mut self,
        scope: BranchScope,
        name: &str,
        from_source: BranchSource<'_>,
        metadata_json: Option<String>,
    ) -> Result<BranchRecord, BranchError> {
        create_branch(self, scope, name, from_source, metadata_json)
    }

    /// Lists all active branches in `scope`.
    pub fn list_branches(&self, scope: BranchScope) -> Result<Vec<BranchRecord>, BranchError> {
        list_branches(self, scope)
    }

    /// Looks up one branch in `scope`.
    pub fn get_branch(
        &self,
        scope: BranchScope,
        name: &str,
    ) -> Result<Option<BranchRecord>, BranchError> {
        get_branch(self, scope, name)
    }

    /// Opens a pinned read-only MVCC view over `name`'s current COW head.
    pub fn begin_branch_read(
        &self,
        scope: BranchScope,
        name: &str,
    ) -> Result<BranchReadView<'_>, BranchError> {
        begin_branch_read(self, scope, name)
    }

    /// Atomically applies mutations to a branch head with CAS on `expected_generation`.
    pub fn commit_branch_mutations(
        &mut self,
        scope: BranchScope,
        name: &str,
        expected_generation: u64,
        mutations: Vec<BranchMutation>,
    ) -> Result<BranchRecord, BranchError> {
        commit_branch_mutations(self, scope, name, expected_generation, mutations)
    }

    /// Computes an O(changed_subtrees) structural COW diff within `scope`.
    pub fn diff_branches(
        &self,
        scope: BranchScope,
        base: BranchTarget<'_>,
        target: BranchTarget<'_>,
    ) -> Result<BranchDiff, BranchError> {
        diff_branches(self, scope, base, target)
    }

    /// Performs a 3-way structural COW merge from `src_name` into `dst_name`.
    pub fn merge_branch(
        &mut self,
        scope: BranchScope,
        src_name: &str,
        dst_name: &str,
        expected_dst_gen: u64,
        policy: MergeConflictPolicy,
    ) -> Result<MergeReceipt, BranchError> {
        merge_branch(self, scope, src_name, dst_name, expected_dst_gen, policy)
    }

    /// Performs a 3-way structural COW merge with an explicit LCA `base`.
    #[allow(clippy::too_many_arguments)]
    pub fn merge_branch_with_base(
        &mut self,
        scope: BranchScope,
        base: BranchTarget<'_>,
        src_name: &str,
        dst_name: &str,
        expected_dst_gen: u64,
        policy: MergeConflictPolicy,
    ) -> Result<MergeReceipt, BranchError> {
        merge_branch_with_base(
            self,
            scope,
            base,
            src_name,
            dst_name,
            expected_dst_gen,
            policy,
        )
    }

    /// Atomically deletes a branch record so GC can reclaim its exclusive pages.
    pub fn delete_branch(
        &mut self,
        scope: BranchScope,
        name: &str,
        expected_generation: u64,
    ) -> Result<BranchRecord, BranchError> {
        delete_branch(self, scope, name, expected_generation)
    }

    /// Returns the sorted, deduplicated set of all `base_root_block_id` and
    /// `head_root_block_id` blocks referenced by active branches across all
    /// scopes. Matches the exact branch root set discovered by
    /// `expand_entity_graph_node` during offline/online GC, backup, and verify.
    pub fn reachable_branch_roots(&self) -> io::Result<Vec<BlockId>> {
        self.require_usable_authority()?;
        let (start, end) = all_branches_range()?;
        let records = scan_branch_records_in_range(self, &start, &end)?;
        let mut roots = Vec::with_capacity(records.len() * 2);
        for record in records {
            roots.push(record.base_root_block_id);
            if record.head_root_block_id != record.base_root_block_id {
                roots.push(record.head_root_block_id);
            }
        }
        roots.sort_unstable();
        roots.dedup();
        Ok(roots)
    }
}

// ── Executable Specifications & Fault-Injection Tests ────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority_gc::{
        AuthorityGarbageCollectionBudget, AuthorityGarbageCollectionSession,
    };
    use crate::entity::{
        visit_entity_page_graph_with_values, visit_entity_page_graphs_once_batched, LeafBatching,
    };
    use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Operation, Vfs};
    use std::collections::BTreeSet;
    use std::path::Path;

    fn scope(tenant: u64, owner: u64) -> BranchScope {
        BranchScope::new(tenant, owner).unwrap()
    }

    fn key(tenant: u64, owner: u64, ns: &str, k: &str) -> EntityKey {
        EntityKey::new(tenant, owner, ns, k.as_bytes()).unwrap()
    }

    fn numbered_key(scope: BranchScope, index: u32) -> EntityKey {
        let raw = format!("item-{index:06}");
        EntityKey::new(scope.tenant_id, scope.owner_id, "workspace", raw.as_bytes()).unwrap()
    }

    fn count_loose_blocks(db: &EntityDatabase) -> usize {
        let mut total = 0_usize;
        db.block_store_shared()
            .visit_block_shards(|_, ids| {
                total += ids.len();
                Ok(())
            })
            .unwrap();
        total
    }

    fn collect_tree_pages(db: &EntityDatabase, root: BlockId) -> BTreeSet<BlockId> {
        let mut pages = BTreeSet::new();
        visit_entity_page_graph_with_values(
            Some(root),
            |id| db.block_store_shared().get(id),
            |id, _| {
                pages.insert(id);
                Ok(())
            },
            |_, _| Ok(()),
        )
        .unwrap();
        pages
    }

    fn seed_multi_level_tree(db: &mut EntityDatabase, s: BranchScope, count: u32) {
        // 256-byte values over 2,000+ keys (~512 KiB+) produce a multi-level
        // COW B+Tree with 130+ leaf pages and multiple internal levels.
        let batch_size = 500_u32;
        let mut start = 0_u32;
        while start < count {
            let end = (start + batch_size).min(count);
            let mut tx = db.begin(s.tenant_id, s.owner_id).unwrap();
            for i in start..end {
                let mut val = vec![(i % 251) as u8; 256];
                val[..4].copy_from_slice(&i.to_be_bytes());
                db.put(&mut tx, numbered_key(s, i), val).unwrap();
            }
            db.commit(tx).unwrap();
            start = end;
        }
        db.merge_overlay_fully().unwrap();
    }

    fn latest_commit_new_blocks(db: &EntityDatabase, already_present: &BTreeSet<BlockId>) -> usize {
        let seq = db.current_snapshot().sequence;
        let tx = db
            .writer_engine()
            .unwrap()
            .transaction_at(seq)
            .unwrap()
            .unwrap();
        tx.envelope
            .block_ids
            .iter()
            .filter(|id| !already_present.contains(*id))
            .count()
    }

    #[test]
    fn fork_256_parallel_branches_proves_o1_sharing_isolation_and_structural_diff_skipping() {
        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let mut db = EntityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        let s = scope(7, 11);
        let key_count = 2_048_u32;
        seed_multi_level_tree(&mut db, s, key_count);

        let main_root = db.current_snapshot().root.unwrap();
        let main_tree_pages = collect_tree_pages(&db, main_root);
        assert!(
            main_tree_pages.len() >= 100,
            "expected multi-level tree with >=100 pages, got {}",
            main_tree_pages.len()
        );

        // Fork base branch from LiveMain, then 255 parallel branches from it
        // (total 256 parallel branches). Measure exact newly written COW blocks
        // from the WAL transaction envelope (which records every staged block,
        // including WAL-carried pages before checkpoint!).
        let root_branch = create_branch(
            &mut db,
            s,
            "exp/b-000",
            BranchSource::LiveMain,
            Some(r#"{"agent":"planner","branch":0}"#.to_owned()),
        )
        .unwrap();
        assert_eq!(root_branch.generation, 1);
        assert_eq!(root_branch.base_root_block_id, main_root);
        assert_eq!(root_branch.head_root_block_id, main_root);

        let single_fork_new_blocks = latest_commit_new_blocks(&db, &main_tree_pages);
        // O(tree_depth) metadata write only (3-4 blocks) — strictly << tree page count (~150)!
        assert!(
            single_fork_new_blocks > 0 && single_fork_new_blocks <= 6,
            "single fork wrote {single_fork_new_blocks} new COW blocks (tree has {} pages) — must be O(1)!",
            main_tree_pages.len()
        );

        let mut total_fork_staged_blocks = single_fork_new_blocks;
        for i in 1..256_u32 {
            let name = format!("exp/b-{i:03}");
            let rec = create_branch(
                &mut db,
                s,
                &name,
                BranchSource::Branch("exp/b-000"),
                Some(format!(r#"{{"branch":{i}}}"#)),
            )
            .unwrap();
            assert_eq!(rec.generation, 1);
            assert_eq!(rec.parent_branch_id.as_deref(), Some("exp/b-000"));
            assert_eq!(rec.base_root_block_id, main_root);
            assert_eq!(rec.head_root_block_id, main_root);
            let fork_blocks = latest_commit_new_blocks(&db, &main_tree_pages);
            assert!(
                fork_blocks <= 6,
                "fork {name} wrote {fork_blocks} new COW blocks (tree has {} pages)",
                main_tree_pages.len()
            );
            total_fork_staged_blocks += fork_blocks;
        }

        // 256 forks MUST NOT duplicate the 150-page tree 256 times (>38,400 blocks);
        // every fork writes only O(tree_depth) metadata path blocks!
        assert!(
            total_fork_staged_blocks < main_tree_pages.len() * 8,
            "256 forks staged {total_fork_staged_blocks} blocks vs tree_pages={}",
            main_tree_pages.len()
        );

        assert_eq!(list_branches(&db, s).unwrap().len(), 256);

        // Apply independent mutations to ALL 256 branches:
        // - modify 1 unique existing key per branch
        // - delete 1 unique existing key per branch
        // - insert 1 unique new key per branch
        let mut total_pages_visited = 0_u64;
        let mut total_subtrees_skipped = 0_u64;
        for i in 0..256_u32 {
            let name = format!("exp/b-{i:03}");
            let mod_key = numbered_key(s, i * 4);
            let del_key = numbered_key(s, i * 4 + 1);
            let add_key = numbered_key(s, key_count + i);
            let updated_val = format!("branch-{i}-modified").into_bytes();
            let added_val = format!("branch-{i}-added").into_bytes();

            let committed = commit_branch_mutations(
                &mut db,
                s,
                &name,
                1,
                vec![
                    BranchMutation::put(mod_key.clone(), updated_val.clone()),
                    BranchMutation::delete(del_key.clone()),
                    BranchMutation::put(add_key.clone(), added_val.clone()),
                ],
            )
            .unwrap();
            assert_eq!(committed.generation, 2);
            assert_eq!(committed.base_root_block_id, main_root);
            assert_ne!(committed.head_root_block_id, main_root);

            // Structural diff against base proves O(changed_subtrees) skipping!
            let diff = diff_branches(
                &db,
                s,
                BranchTarget::BranchBase(&name),
                BranchTarget::Branch(&name),
            )
            .unwrap();
            assert_eq!(diff.entries.len(), 3);
            assert!(
                diff.stats.subtrees_skipped > 0,
                "branch {name} diff must structurally skip unchanged subtrees"
            );
            assert!(
                (diff.stats.pages_visited as usize) < main_tree_pages.len(),
                "branch {name} diff visited {} pages vs {} total tree pages",
                diff.stats.pages_visited,
                main_tree_pages.len()
            );
            total_pages_visited += diff.stats.pages_visited;
            total_subtrees_skipped += diff.stats.subtrees_skipped;
        }

        // Cross-check isolation on every branch + main (zero cross-contamination!).
        let mut main_tx = db.begin(s.tenant_id, s.owner_id).unwrap();
        assert_eq!(
            db.get(&mut main_tx, &numbered_key(s, key_count)).unwrap(),
            None
        );
        let orig_k0 = db.get(&mut main_tx, &numbered_key(s, 0)).unwrap().unwrap();
        assert_eq!(&orig_k0[..4], &0_u32.to_be_bytes());
        drop(main_tx);

        for i in [0_u32, 1, 63, 127, 255] {
            let name = format!("exp/b-{i:03}");
            let sibling = (i + 1) % 256;
            let view = begin_branch_read(&db, s, &name).unwrap();
            assert_eq!(
                view.get(&numbered_key(s, i * 4)).unwrap(),
                Some(format!("branch-{i}-modified").into_bytes())
            );
            assert_eq!(view.get(&numbered_key(s, i * 4 + 1)).unwrap(), None);
            assert_eq!(
                view.get(&numbered_key(s, key_count + i)).unwrap(),
                Some(format!("branch-{i}-added").into_bytes())
            );
            // Sibling's added key MUST NOT exist here; sibling's deleted key MUST still exist!
            assert_eq!(
                view.get(&numbered_key(s, key_count + sibling)).unwrap(),
                None
            );
            assert!(view
                .get(&numbered_key(s, sibling * 4 + 1))
                .unwrap()
                .is_some());

            // Verify paginated prefix scan returns exact 2048 live keys (2048 - 1 deleted + 1 added).
            let all = view.scan_prefix("workspace", b"", 5_000).unwrap();
            assert_eq!(all.len(), key_count as usize);
        }

        // Pairwise sibling diff across distant branches proves massive subtree skipping.
        let sibling_diff = diff_branches(
            &db,
            s,
            BranchTarget::Branch("exp/b-000"),
            BranchTarget::Branch("exp/b-255"),
        )
        .unwrap();
        assert_eq!(sibling_diff.entries.len(), 6);
        assert!(sibling_diff.stats.subtrees_skipped > 100);
        assert!((sibling_diff.stats.pages_visited as usize) < main_tree_pages.len());

        // Checkpoint and verify reopening preserves all 256 branches & counts physical blocks.
        db.writer_engine_mut().unwrap().checkpoint().unwrap();
        let total_physical_blocks = count_loose_blocks(&db);
        drop(db);
        let reopened = EntityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap();
        assert_eq!(reopened.list_branches(s).unwrap().len(), 256);
        assert_eq!(
            reopened
                .begin_branch_read(s, "exp/b-255")
                .unwrap()
                .get(&numbered_key(s, key_count + 255))
                .unwrap(),
            Some(b"branch-255-added".to_vec())
        );

        eprintln!(
            "[256-branch metrics] tree_pages={} single_fork_new_blocks={} \
             total_256_fork_staged_blocks={} total_physical_blocks_after_512_commits={} \
             avg_diff_pages_visited={:.1} avg_diff_subtrees_skipped={:.1} \
             sibling_diff_visited={} sibling_diff_skipped={}",
            main_tree_pages.len(),
            single_fork_new_blocks,
            total_fork_staged_blocks,
            total_physical_blocks,
            total_pages_visited as f64 / 256.0,
            total_subtrees_skipped as f64 / 256.0,
            sibling_diff.stats.pages_visited,
            sibling_diff.stats.subtrees_skipped,
        );
    }

    #[test]
    fn cas_generation_conflict_and_aba_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = EntityDatabase::initialize(dir.path()).unwrap();
        let s = scope(1, 2);
        let mut tx = db.begin(s.tenant_id, s.owner_id).unwrap();
        db.put(&mut tx, key(1, 2, "kv", "a"), b"v0".to_vec())
            .unwrap();
        db.commit(tx).unwrap();

        let b = create_branch(&mut db, s, "agent-1", BranchSource::LiveMain, None).unwrap();
        assert_eq!(b.generation, 1);

        // Writer 1 advances gen 1 -> 2 (a = "v1").
        let b2 = commit_branch_mutations(
            &mut db,
            s,
            "agent-1",
            1,
            vec![BranchMutation::put(key(1, 2, "kv", "a"), b"v1".to_vec())],
        )
        .unwrap();
        assert_eq!(b2.generation, 2);

        // Writer 2 restores a = "v0" (classic ABA value restoration!), advancing gen 2 -> 3.
        let b3 = commit_branch_mutations(
            &mut db,
            s,
            "agent-1",
            2,
            vec![BranchMutation::put(key(1, 2, "kv", "a"), b"v0".to_vec())],
        )
        .unwrap();
        assert_eq!(b3.generation, 3);

        // Stale writer still holding expected_generation = 1 MUST be rejected even though
        // the logical value of key "a" returned to "v0"!
        let err = commit_branch_mutations(
            &mut db,
            s,
            "agent-1",
            1,
            vec![BranchMutation::put(key(1, 2, "kv", "a"), b"stale".to_vec())],
        )
        .unwrap_err();
        match err {
            BranchError::Conflict(conflict) => {
                assert_eq!(conflict.branch_id, "agent-1");
                assert_eq!(conflict.expected_generation, 1);
                assert_eq!(conflict.actual_generation, 3);
            }
            other => panic!("expected BranchError::Conflict, got {other:?}"),
        }

        // Stale delete with expected_generation = 2 MUST also be rejected.
        let del_err = delete_branch(&mut db, s, "agent-1", 2).unwrap_err();
        assert!(matches!(
            del_err,
            BranchError::Conflict(BranchConflictError {
                expected_generation: 2,
                actual_generation: 3,
                ..
            })
        ));

        // Duplicate branch name is rejected.
        assert!(matches!(
            create_branch(&mut db, s, "agent-1", BranchSource::LiveMain, None),
            Err(BranchError::AlreadyExists { .. })
        ));
    }

    #[test]
    fn three_way_merge_disjoint_convergent_abort_source_wins_and_destination_wins() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = EntityDatabase::initialize(dir.path()).unwrap();
        let s = scope(3, 5);
        let mut seed = db.begin(s.tenant_id, s.owner_id).unwrap();
        db.put(&mut seed, key(3, 5, "doc", "shared"), b"base".to_vec())
            .unwrap();
        db.put(&mut seed, key(3, 5, "doc", "same"), b"base-same".to_vec())
            .unwrap();
        db.put(&mut seed, key(3, 5, "doc", "to-del"), b"gone".to_vec())
            .unwrap();
        db.put(&mut seed, key(3, 5, "doc", "mod-del"), b"alive".to_vec())
            .unwrap();
        db.commit(seed).unwrap();

        // 1. Clean disjoint merge + identical convergence
        let dst = create_branch(&mut db, s, "dst-clean", BranchSource::LiveMain, None).unwrap();
        let src = create_branch(
            &mut db,
            s,
            "src-clean",
            BranchSource::Branch("dst-clean"),
            None,
        )
        .unwrap();

        let dst = commit_branch_mutations(
            &mut db,
            s,
            "dst-clean",
            dst.generation,
            vec![
                BranchMutation::put(key(3, 5, "doc", "dst-only"), b"D".to_vec()),
                BranchMutation::put(key(3, 5, "doc", "same"), b"converged".to_vec()),
                BranchMutation::delete(key(3, 5, "doc", "to-del")),
            ],
        )
        .unwrap();
        let _src = commit_branch_mutations(
            &mut db,
            s,
            "src-clean",
            src.generation,
            vec![
                BranchMutation::put(key(3, 5, "doc", "src-only"), b"S".to_vec()),
                BranchMutation::put(key(3, 5, "doc", "same"), b"converged".to_vec()),
                BranchMutation::delete(key(3, 5, "doc", "to-del")),
            ],
        )
        .unwrap();

        let receipt = merge_branch(
            &mut db,
            s,
            "src-clean",
            "dst-clean",
            dst.generation,
            MergeConflictPolicy::AbortOnConflict,
        )
        .unwrap();
        assert!(receipt.conflicts.is_empty());
        assert_eq!(receipt.applied_count, 1); // only src-only; same & to-del converged!
        assert_eq!(receipt.new_dst_generation, dst.generation + 1);
        let view = begin_branch_read(&db, s, "dst-clean").unwrap();
        assert_eq!(
            view.get(&key(3, 5, "doc", "src-only")).unwrap(),
            Some(b"S".to_vec())
        );
        assert_eq!(
            view.get(&key(3, 5, "doc", "dst-only")).unwrap(),
            Some(b"D".to_vec())
        );
        assert_eq!(
            view.get(&key(3, 5, "doc", "same")).unwrap(),
            Some(b"converged".to_vec())
        );
        assert_eq!(view.get(&key(3, 5, "doc", "to-del")).unwrap(), None);
        drop(view);

        // 2. Conflicting branches: modify/modify on "shared", modify/delete on "mod-del",
        //    add/add on "new-conflict", plus disjoint "src-clean-key".
        let make_conflict_pair = |db: &mut EntityDatabase, suffix: &str| {
            let dst_name = format!("dst-{suffix}");
            let src_name = format!("src-{suffix}");
            let d = create_branch(db, s, &dst_name, BranchSource::LiveMain, None).unwrap();
            let c = create_branch(db, s, &src_name, BranchSource::Branch(&dst_name), None).unwrap();
            let d = commit_branch_mutations(
                db,
                s,
                &dst_name,
                d.generation,
                vec![
                    BranchMutation::put(key(3, 5, "doc", "shared"), b"dst-val".to_vec()),
                    BranchMutation::delete(key(3, 5, "doc", "mod-del")),
                    BranchMutation::put(key(3, 5, "doc", "new-conflict"), b"dst-add".to_vec()),
                ],
            )
            .unwrap();
            let _c = commit_branch_mutations(
                db,
                s,
                &src_name,
                c.generation,
                vec![
                    BranchMutation::put(key(3, 5, "doc", "shared"), b"src-val".to_vec()),
                    BranchMutation::put(key(3, 5, "doc", "mod-del"), b"src-mod".to_vec()),
                    BranchMutation::put(key(3, 5, "doc", "new-conflict"), b"src-add".to_vec()),
                    BranchMutation::put(key(3, 5, "doc", "src-extra"), b"ok".to_vec()),
                ],
            )
            .unwrap();
            (dst_name, src_name, d)
        };

        // 2a. AbortOnConflict leaves destination completely untouched!
        let (dst_a, src_a, d_a) = make_conflict_pair(&mut db, "abort");
        let abort_err = merge_branch(
            &mut db,
            s,
            &src_a,
            &dst_a,
            d_a.generation,
            MergeConflictPolicy::AbortOnConflict,
        )
        .unwrap_err();
        match abort_err {
            BranchError::MergeConflicts(conflicts) => {
                assert_eq!(conflicts.len(), 3);
            }
            other => panic!("expected MergeConflicts, got {other:?}"),
        }
        let after_abort = get_branch(&db, s, &dst_a).unwrap().unwrap();
        assert_eq!(after_abort.generation, d_a.generation);
        assert_eq!(after_abort.head_root_block_id, d_a.head_root_block_id);
        assert_eq!(
            begin_branch_read(&db, s, &dst_a)
                .unwrap()
                .get(&key(3, 5, "doc", "src-extra"))
                .unwrap(),
            None
        );

        // 2b. SourceWins applies source values for conflicts + disjoint additions
        let (dst_s, src_s, d_s) = make_conflict_pair(&mut db, "srcwins");
        let rec_s = merge_branch(
            &mut db,
            s,
            &src_s,
            &dst_s,
            d_s.generation,
            MergeConflictPolicy::SourceWins,
        )
        .unwrap();
        assert_eq!(rec_s.conflicts.len(), 3);
        assert_eq!(rec_s.applied_count, 4);
        let view_s = begin_branch_read(&db, s, &dst_s).unwrap();
        assert_eq!(
            view_s.get(&key(3, 5, "doc", "shared")).unwrap(),
            Some(b"src-val".to_vec())
        );
        assert_eq!(
            view_s.get(&key(3, 5, "doc", "mod-del")).unwrap(),
            Some(b"src-mod".to_vec())
        );
        assert_eq!(
            view_s.get(&key(3, 5, "doc", "new-conflict")).unwrap(),
            Some(b"src-add".to_vec())
        );
        assert_eq!(
            view_s.get(&key(3, 5, "doc", "src-extra")).unwrap(),
            Some(b"ok".to_vec())
        );
        drop(view_s);

        // 2c. DestinationWins preserves destination values on conflicts, still merges disjoint!
        let (dst_d, src_d, d_d) = make_conflict_pair(&mut db, "dstwins");
        let rec_d = merge_branch(
            &mut db,
            s,
            &src_d,
            &dst_d,
            d_d.generation,
            MergeConflictPolicy::DestinationWins,
        )
        .unwrap();
        assert_eq!(rec_d.conflicts.len(), 3);
        assert_eq!(rec_d.applied_count, 1);
        let view_d = begin_branch_read(&db, s, &dst_d).unwrap();
        assert_eq!(
            view_d.get(&key(3, 5, "doc", "shared")).unwrap(),
            Some(b"dst-val".to_vec())
        );
        assert_eq!(view_d.get(&key(3, 5, "doc", "mod-del")).unwrap(), None);
        assert_eq!(
            view_d.get(&key(3, 5, "doc", "new-conflict")).unwrap(),
            Some(b"dst-add".to_vec())
        );
        assert_eq!(
            view_d.get(&key(3, 5, "doc", "src-extra")).unwrap(),
            Some(b"ok".to_vec())
        );
    }

    #[test]
    fn multi_tenant_and_owner_isolation_is_strictly_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = EntityDatabase::initialize(dir.path()).unwrap();
        let s1 = scope(1, 1);
        let s2 = scope(2, 2);
        let s1_other_owner = scope(1, 99);

        let mut tx1 = db.begin(1, 1).unwrap();
        db.put(&mut tx1, key(1, 1, "secret", "k"), b"t1-secret".to_vec())
            .unwrap();
        db.commit(tx1).unwrap();

        let mut tx2 = db.begin(2, 2).unwrap();
        db.put(&mut tx2, key(2, 2, "secret", "k"), b"t2-secret".to_vec())
            .unwrap();
        db.commit(tx2).unwrap();

        let b2 = create_branch(&mut db, s2, "private", BranchSource::LiveMain, None).unwrap();
        assert_eq!(b2.generation, 1);

        // Tenant 1 / Owner 1 cannot list, get, read, fork, commit, diff, merge, or delete Tenant 2's branch!
        assert!(list_branches(&db, s1).unwrap().is_empty());
        assert!(get_branch(&db, s1, "private").unwrap().is_none());
        assert!(matches!(
            begin_branch_read(&db, s1, "private"),
            Err(BranchError::NotFound { .. })
        ));
        assert!(matches!(
            create_branch(&mut db, s1, "hijack", BranchSource::Branch("private"), None),
            Err(BranchError::NotFound { .. })
        ));
        assert!(matches!(
            commit_branch_mutations(&mut db, s1, "private", 1, vec![]),
            Err(BranchError::NotFound { .. })
        ));
        assert!(matches!(
            delete_branch(&mut db, s1, "private", 1),
            Err(BranchError::NotFound { .. })
        ));

        // Same tenant, different owner is ALSO strictly isolated.
        assert!(get_branch(&db, s1_other_owner, "private")
            .unwrap()
            .is_none());

        // Even when Tenant 1 forks LiveMain (which shares the same physical tree root),
        // Tenant 1 CANNOT read or mutate Tenant 2's keys through its own branch!
        let b1 = create_branch(&mut db, s1, "t1-branch", BranchSource::LiveMain, None).unwrap();
        let view1 = begin_branch_read(&db, s1, "t1-branch").unwrap();
        assert_eq!(
            view1.get(&key(1, 1, "secret", "k")).unwrap(),
            Some(b"t1-secret".to_vec())
        );
        assert!(matches!(
            view1.get(&key(2, 2, "secret", "k")),
            Err(BranchError::PermissionDenied(_))
        ));
        drop(view1);

        assert!(matches!(
            commit_branch_mutations(
                &mut db,
                s1,
                "t1-branch",
                b1.generation,
                vec![BranchMutation::put(
                    key(2, 2, "secret", "k"),
                    b"pwned".to_vec()
                )]
            ),
            Err(BranchError::PermissionDenied(_))
        ));

        // Tenant 2 modifies its own branch; Tenant 1 diffing against LiveMain sees ZERO changes from Tenant 2!
        commit_branch_mutations(
            &mut db,
            s2,
            "private",
            b2.generation,
            vec![BranchMutation::put(
                key(2, 2, "secret", "k"),
                b"t2-updated".to_vec(),
            )],
        )
        .unwrap();
        let t1_diff = diff_branches(
            &db,
            s1,
            BranchTarget::Branch("t1-branch"),
            BranchTarget::LiveMain,
        )
        .unwrap();
        assert!(t1_diff.entries.is_empty());

        // Internal authority IDs are rejected in BranchScope.
        assert!(BranchScope::new(0, 1).is_err());
        assert!(BranchScope::new(1, 0).is_err());
        assert!(BranchScope::new(AUTHORITY_INTERNAL_ID, 1).is_err());
        assert!(BranchScope::new(1, AUTHORITY_INTERNAL_ID).is_err());
    }

    #[test]
    fn deterministic_vfs_crash_recovery_and_fault_injection_across_create_commit_merge() {
        let s = scope(7, 11);

        let init_vfs = || -> (Arc<DeterministicVfs>, EntityDatabase) {
            let vfs = Arc::new(DeterministicVfs::new(None));
            vfs.create_dir(Path::new("/data")).unwrap();
            vfs.sync_directory(Path::new("/")).unwrap();
            let mut db =
                EntityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
            let mut tx = db.begin(s.tenant_id, s.owner_id).unwrap();
            for i in 0..40_u32 {
                db.put(&mut tx, numbered_key(s, i), vec![(i + 1) as u8; 256])
                    .unwrap();
            }
            db.commit(tx).unwrap();
            db.merge_overlay_fully().unwrap();
            (vfs, db)
        };

        // Exhaustively inject ErrorBefore and ShortWrite at EVERY I/O operation
        // for create_branch, commit_branch_mutations, and merge_branch, taking
        // a power-loss snapshot via `fork_durable()` BEFORE dropping the database!
        let run_fault_matrix =
            |setup: &dyn Fn(&mut EntityDatabase),
             op: &dyn Fn(&mut EntityDatabase) -> Result<(), BranchError>,
             verify: &dyn Fn(&EntityDatabase) -> bool| {
                let (base_vfs, mut base_db) = init_vfs();
                setup(&mut base_db);
                base_vfs.arm_fault(None).unwrap();
                op(&mut base_db).unwrap();
                let trace = base_vfs.trace().unwrap();
                let post_vfs = Arc::new(base_vfs.fork_durable().unwrap());
                drop(base_db);
                let reopened = EntityDatabase::open_with_vfs(Path::new("/data"), post_vfs).unwrap();
                assert!(
                    verify(&reopened),
                    "baseline post-op state must be committed"
                );

                let mut saw_pre = false;
                let mut saw_post = false;
                for (index, operation) in trace.iter().enumerate() {
                    let mut actions = vec![FaultAction::ErrorBefore(io::ErrorKind::Interrupted)];
                    if operation == &Operation::Write {
                        actions.push(FaultAction::ShortWrite(7));
                    }
                    for action in actions {
                        let (vfs, mut db) = init_vfs();
                        setup(&mut db);
                        vfs.arm_fault(Some(FaultRule {
                            operation_number: index as u64 + 1,
                            action,
                        }))
                        .unwrap();
                        let _ = op(&mut db);
                        // Power-loss snapshot BEFORE drop so destructors cannot rescue unsynced writes.
                        let crashed = Arc::new(vfs.fork_durable().unwrap());
                        drop(db);
                        let recovered =
                            EntityDatabase::open_with_vfs(Path::new("/data"), crashed).unwrap();
                        // Verify full entity + branch graph integrity on every recovered image.
                        visit_entity_page_graph_with_values(
                            recovered.current_snapshot().root,
                            |id| recovered.block_store_shared().get(id),
                            |_, _| Ok(()),
                            |_, _| Ok(()),
                        )
                        .unwrap();
                        if verify(&recovered) {
                            saw_post = true;
                        } else {
                            saw_pre = true;
                        }
                    }
                }
                assert!(
                saw_pre && saw_post,
                "fault matrix must observe both pre-op ({saw_pre}) and post-op ({saw_post}) outcomes"
            );
            };

        // 1. Fault-inject create_branch
        run_fault_matrix(
            &|_| {},
            &|db| {
                create_branch(
                    db,
                    s,
                    "feat/crash-test",
                    BranchSource::LiveMain,
                    Some(r#"{"kind":"create"}"#.to_owned()),
                )?;
                Ok(())
            },
            &|db| match get_branch(db, s, "feat/crash-test").unwrap() {
                None => false,
                Some(b) => {
                    assert_eq!(b.generation, 1);
                    let view = begin_branch_read(db, s, "feat/crash-test").unwrap();
                    assert_eq!(
                        view.get(&numbered_key(s, 0)).unwrap(),
                        Some(vec![1_u8; 256])
                    );
                    assert_eq!(
                        view.get(&numbered_key(s, 39)).unwrap(),
                        Some(vec![40_u8; 256])
                    );
                    true
                }
            },
        );

        // 2. Fault-inject commit_branch_mutations
        run_fault_matrix(
            &|db| {
                create_branch(db, s, "feat/commit", BranchSource::LiveMain, None).unwrap();
            },
            &|db| {
                commit_branch_mutations(
                    db,
                    s,
                    "feat/commit",
                    1,
                    vec![
                        BranchMutation::put(numbered_key(s, 0), vec![0xAA; 256]),
                        BranchMutation::delete(numbered_key(s, 10)),
                        BranchMutation::put(numbered_key(s, 999), b"new-key".to_vec()),
                    ],
                )?;
                Ok(())
            },
            &|db| {
                let b = get_branch(db, s, "feat/commit").unwrap().unwrap();
                let view = begin_branch_read(db, s, "feat/commit").unwrap();
                if b.generation == 1 {
                    assert_eq!(
                        view.get(&numbered_key(s, 0)).unwrap(),
                        Some(vec![1_u8; 256])
                    );
                    assert_eq!(
                        view.get(&numbered_key(s, 10)).unwrap(),
                        Some(vec![11_u8; 256])
                    );
                    assert_eq!(view.get(&numbered_key(s, 999)).unwrap(), None);
                    false
                } else {
                    assert_eq!(b.generation, 2);
                    assert_eq!(
                        view.get(&numbered_key(s, 0)).unwrap(),
                        Some(vec![0xAA; 256])
                    );
                    assert_eq!(view.get(&numbered_key(s, 10)).unwrap(), None);
                    assert_eq!(
                        view.get(&numbered_key(s, 999)).unwrap(),
                        Some(b"new-key".to_vec())
                    );
                    true
                }
            },
        );

        // 3. Fault-inject merge_branch
        run_fault_matrix(
            &|db| {
                create_branch(db, s, "dst", BranchSource::LiveMain, None).unwrap();
                create_branch(db, s, "src", BranchSource::Branch("dst"), None).unwrap();
                commit_branch_mutations(
                    db,
                    s,
                    "dst",
                    1,
                    vec![BranchMutation::put(numbered_key(s, 5), vec![0xDD; 256])],
                )
                .unwrap();
                commit_branch_mutations(
                    db,
                    s,
                    "src",
                    1,
                    vec![
                        BranchMutation::put(numbered_key(s, 6), vec![0x55; 256]),
                        BranchMutation::delete(numbered_key(s, 7)),
                    ],
                )
                .unwrap();
            },
            &|db| {
                merge_branch(db, s, "src", "dst", 2, MergeConflictPolicy::AbortOnConflict)?;
                Ok(())
            },
            &|db| {
                let dst = get_branch(db, s, "dst").unwrap().unwrap();
                let view = begin_branch_read(db, s, "dst").unwrap();
                assert_eq!(
                    view.get(&numbered_key(s, 5)).unwrap(),
                    Some(vec![0xDD; 256])
                );
                if dst.generation == 2 {
                    assert_eq!(
                        view.get(&numbered_key(s, 6)).unwrap(),
                        Some(vec![7_u8; 256])
                    );
                    assert_eq!(
                        view.get(&numbered_key(s, 7)).unwrap(),
                        Some(vec![8_u8; 256])
                    );
                    false
                } else {
                    assert_eq!(dst.generation, 3);
                    assert_eq!(
                        view.get(&numbered_key(s, 6)).unwrap(),
                        Some(vec![0x55; 256])
                    );
                    assert_eq!(view.get(&numbered_key(s, 7)).unwrap(), None);
                    true
                }
            },
        );
    }

    #[test]
    fn gc_preserves_live_branch_pages_and_reclaims_them_after_branch_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = EntityDatabase::initialize(dir.path()).unwrap();
        db.set_write_overlay_enabled(false);
        let s = scope(7, 11);

        // 1. Write 128 keys on main (multiple leaf pages).
        let mut tx = db.begin(s.tenant_id, s.owner_id).unwrap();
        for i in 0..128_u32 {
            db.put(&mut tx, numbered_key(s, i), vec![(i % 200) as u8; 512])
                .unwrap();
        }
        db.commit(tx).unwrap();
        let orig_root = db.current_snapshot().root.unwrap();
        let orig_pages = collect_tree_pages(&db, orig_root);
        assert!(orig_pages.len() > 10);

        // 2. Fork two sibling branches sharing the same base root, each with its
        //    own exclusive mutation so we verify partial + full GC reclamation!
        let b1 = create_branch(&mut db, s, "keep-alive-1", BranchSource::LiveMain, None).unwrap();
        let b2 = create_branch(
            &mut db,
            s,
            "keep-alive-2",
            BranchSource::Branch("keep-alive-1"),
            None,
        )
        .unwrap();
        let b1 = commit_branch_mutations(
            &mut db,
            s,
            "keep-alive-1",
            b1.generation,
            vec![BranchMutation::put(numbered_key(s, 9998), vec![0xE1; 1024])],
        )
        .unwrap();
        let b2 = commit_branch_mutations(
            &mut db,
            s,
            "keep-alive-2",
            b2.generation,
            vec![BranchMutation::put(numbered_key(s, 9999), vec![0xE2; 1024])],
        )
        .unwrap();
        let branch = b1;
        let branch_head_pages = collect_tree_pages(&db, branch.head_root_block_id);
        let reachable = db.reachable_branch_roots().unwrap();
        assert!(reachable.contains(&branch.base_root_block_id));
        assert!(reachable.contains(&branch.head_root_block_id));
        assert!(reachable.contains(&b2.head_root_block_id));

        // 3. Overwrite and delete ALL original keys on main so NONE of the original
        //    leaf pages remain reachable from main's own user tree!
        let mut overwrite = db.begin(s.tenant_id, s.owner_id).unwrap();
        for i in 0..64_u32 {
            db.put(&mut overwrite, numbered_key(s, i), vec![0xFF; 512])
                .unwrap();
        }
        for i in 64..128_u32 {
            db.delete(&mut overwrite, numbered_key(s, i)).unwrap();
        }
        db.commit(overwrite).unwrap();

        // Checkpoint & retire old history segments so ONLY live graph reachability
        // protects the branch's pages!
        let rotate_and_compact = |db: &mut EntityDatabase, marker: u8| {
            db.writer_engine_mut().unwrap().checkpoint().unwrap();
            let mut noop = db.begin(s.tenant_id, s.owner_id).unwrap();
            db.put(&mut noop, key(7, 11, "gc_marker", "m"), vec![marker; 32])
                .unwrap();
            db.commit(noop).unwrap();
            db.writer_engine_mut().unwrap().checkpoint().unwrap();
            db.writer_engine_mut().unwrap().compact_history(1).unwrap();
        };
        rotate_and_compact(&mut db, 1);

        let run_full_gc = |db: &mut EntityDatabase| -> u32 {
            let mut removed = 0_u32;
            let budget = AuthorityGarbageCollectionBudget::conservative();
            let mut session =
                AuthorityGarbageCollectionSession::new(db.writer_engine_mut().unwrap(), budget)
                    .unwrap();
            for _ in 0..32 {
                let metrics = session.collect().unwrap();
                removed += metrics.removed_blocks;
                if !metrics.more_candidates {
                    break;
                }
            }
            session.finish().unwrap();
            removed
        };

        // 4. Run offline GC while branch is LIVE.
        let _ = run_full_gc(&mut db);

        // Also verify online GC's exact batched multi-root walker sees all branch pages
        // and deduplicates shared pages.
        let mut online_marked = BTreeSet::new();
        let blocks = db.block_store_shared();
        let mut read_leaves =
            |ids: &[BlockId], visit: &mut dyn FnMut(BlockId, Vec<u8>) -> io::Result<()>| {
                for &id in ids {
                    visit(id, blocks.get(id)?)?;
                }
                Ok(())
            };
        let mut expanded = || Ok(());
        let walk = visit_entity_page_graphs_once_batched(
            &[db.current_snapshot().root],
            LeafBatching {
                read: &mut read_leaves,
                expanded: &mut expanded,
            },
            |id| blocks.get(id),
            |id, _| {
                online_marked.insert(id);
                Ok(())
            },
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(
            walk.skipped_pages > 0,
            "online GC walk must deduplicate shared branch pages"
        );
        for &id in orig_pages.iter().chain(branch_head_pages.iter()) {
            assert!(
                online_marked.contains(&id),
                "online GC missed live branch block {}",
                id.to_hex()
            );
        }

        // Disable page cache and verify BOTH live sibling branches STILL read
        // EVERY original key AND their exclusive keys intact from disk after GC!
        db.set_page_cache_capacity_bytes(0).unwrap();
        {
            let view1 = begin_branch_read(&db, s, "keep-alive-1").unwrap();
            let view2 = begin_branch_read(&db, s, "keep-alive-2").unwrap();
            for i in 0..128_u32 {
                assert_eq!(
                    view1.get(&numbered_key(s, i)).unwrap(),
                    Some(vec![(i % 200) as u8; 512])
                );
                assert_eq!(
                    view2.get(&numbered_key(s, i)).unwrap(),
                    Some(vec![(i % 200) as u8; 512])
                );
            }
            assert_eq!(
                view1.get(&numbered_key(s, 9998)).unwrap(),
                Some(vec![0xE1; 1024])
            );
            assert_eq!(
                view2.get(&numbered_key(s, 9999)).unwrap(),
                Some(vec![0xE2; 1024])
            );
        }

        // 5. Delete sibling #1 ONLY, rotate & compact history, run GC:
        //    - sibling #1's exclusive head root MUST be reclaimed
        //    - shared base root + sibling #2 MUST remain 100% intact!
        let deleted1 = delete_branch(&mut db, s, "keep-alive-1", branch.generation).unwrap();
        assert_eq!(deleted1.branch_id, "keep-alive-1");
        rotate_and_compact(&mut db, 2);
        let reclaimed_partial = run_full_gc(&mut db);
        assert!(
            reclaimed_partial > 0,
            "GC must reclaim deleted sibling #1's exclusive pages"
        );
        assert_eq!(
            db.block_store_shared()
                .get(branch.head_root_block_id)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        // Shared base root & sibling #2 MUST still be live and readable from disk!
        {
            let view2 = begin_branch_read(&db, s, "keep-alive-2").unwrap();
            for i in 0..128_u32 {
                assert_eq!(
                    view2.get(&numbered_key(s, i)).unwrap(),
                    Some(vec![(i % 200) as u8; 512])
                );
            }
            assert_eq!(
                view2.get(&numbered_key(s, 9999)).unwrap(),
                Some(vec![0xE2; 1024])
            );
        }

        // 6. Delete sibling #2 (last reference to shared base pages), compact, run GC:
        //    NOW both the shared base root AND sibling #2's head root MUST be reclaimed!
        let deleted2 = delete_branch(&mut db, s, "keep-alive-2", b2.generation).unwrap();
        assert_eq!(deleted2.branch_id, "keep-alive-2");
        assert!(db.reachable_branch_roots().unwrap().is_empty());
        rotate_and_compact(&mut db, 3);

        let reclaimed_final = run_full_gc(&mut db);
        assert!(
            reclaimed_final > 0,
            "GC must reclaim shared base + sibling #2 pages after last branch deletion"
        );
        assert_eq!(
            db.block_store_shared()
                .get(branch.base_root_block_id)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            db.block_store_shared()
                .get(b2.head_root_block_id)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        // Reopen database after GC to prove clean durability and main integrity!
        drop(db);
        let reopened = EntityDatabase::open(dir.path()).unwrap();
        assert!(list_branches(&reopened, s).unwrap().is_empty());
        let mut tx = reopened.begin(s.tenant_id, s.owner_id).unwrap();
        assert_eq!(
            reopened.get(&mut tx, &numbered_key(s, 0)).unwrap(),
            Some(vec![0xFF; 512])
        );
        assert_eq!(reopened.get(&mut tx, &numbered_key(s, 64)).unwrap(), None);
    }

    #[test]
    fn branch_record_codec_rejects_corrupt_and_untrusted_inputs_without_panicking() {
        // Invalid branch names
        for bad in [
            "",
            ".",
            "..",
            "/a",
            "a/",
            "a//b",
            "a/../b",
            "bad space",
            "bad\0nul",
        ] {
            assert!(
                validate_branch_id(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
        let too_long = "a".repeat(MAX_BRANCH_ID_BYTES + 1);
        assert!(validate_branch_id(&too_long).is_err());

        // Invalid metadata JSON
        assert!(validate_metadata_json(Some("{not json")).is_err());
        let huge_json = format!("\"{}\"", "x".repeat(MAX_BRANCH_METADATA_JSON_BYTES));
        assert!(validate_metadata_json(Some(&huge_json)).is_err());

        // Valid round-trip
        let valid = BranchRecord {
            branch_id: "agent/run-1/hyp_2.0".to_owned(),
            parent_branch_id: Some("main".to_owned()),
            base_root_block_id: BlockId([0x11; 32]),
            head_root_block_id: BlockId([0x22; 32]),
            generation: 7,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_005_000,
            metadata_json: Some(r#"{"hypothesis":"try-cow"}"#.to_owned()),
        };
        let encoded = encode_branch_record(&valid).unwrap();
        assert_eq!(decode_branch_record(&encoded).unwrap(), valid);

        // Truncated prefixes, bit flips, trailing bytes must never panic.
        for cut in 0..encoded.len() {
            assert!(decode_branch_record(&encoded[..cut]).is_err());
        }
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_branch_record(&trailing).is_err());
        let mut bad_flags = encoded.clone();
        bad_flags[12] |= 0x80;
        assert!(decode_branch_record(&bad_flags).is_err());
        let mut bad_magic = encoded.clone();
        bad_magic[0] ^= 0xFF;
        assert!(decode_branch_record(&bad_magic).is_err());
    }

    #[test]
    fn diff_branches_matches_bruteforce_oracle_across_height_changes_and_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = EntityDatabase::initialize(dir.path()).unwrap();
        let s = scope(9, 13);

        // Start with a tiny single-leaf tree (height 0).
        let mut tx = db.begin(s.tenant_id, s.owner_id).unwrap();
        for i in 0..5_u32 {
            db.put(&mut tx, numbered_key(s, i), vec![i as u8; 64])
                .unwrap();
        }
        db.commit(tx).unwrap();
        let small = create_branch(&mut db, s, "small", BranchSource::LiveMain, None).unwrap();
        let grown =
            create_branch(&mut db, s, "grown", BranchSource::Branch("small"), None).unwrap();

        // Grow "grown" to height 2 (600+ keys), delete some original keys (tombstones),
        // modify some, and also delete a non-existent key (tombstone for absent key!).
        let mut muts = Vec::new();
        for i in 5..600_u32 {
            muts.push(BranchMutation::put(
                numbered_key(s, i),
                vec![(i % 250) as u8; 256],
            ));
        }
        muts.push(BranchMutation::put(
            numbered_key(s, 2),
            b"changed-2".to_vec(),
        ));
        muts.push(BranchMutation::delete(numbered_key(s, 3)));
        muts.push(BranchMutation::delete(numbered_key(s, 99999))); // tombstone for never-existing key
        commit_branch_mutations(&mut db, s, "grown", grown.generation, muts).unwrap();

        // Diff small (height 0) -> grown (height >= 2) and reverse!
        let forward = diff_branches(
            &db,
            s,
            BranchTarget::Branch("small"),
            BranchTarget::Branch("grown"),
        )
        .unwrap();
        let backward = diff_branches(
            &db,
            s,
            BranchTarget::Branch("grown"),
            BranchTarget::Branch("small"),
        )
        .unwrap();

        // Compare against brute-force scan oracle.
        let left_map: BTreeMap<Vec<u8>, Vec<u8>> = begin_branch_read(&db, s, "small")
            .unwrap()
            .scan_prefix("workspace", b"", 2_000)
            .unwrap()
            .into_iter()
            .map(|(k, v)| (k.encoded().to_vec(), v))
            .collect();
        let right_map: BTreeMap<Vec<u8>, Vec<u8>> = begin_branch_read(&db, s, "grown")
            .unwrap()
            .scan_prefix("workspace", b"", 2_000)
            .unwrap()
            .into_iter()
            .map(|(k, v)| (k.encoded().to_vec(), v))
            .collect();
        let expected_fwd = diff_sorted_vectors(
            left_map.clone().into_iter().collect(),
            right_map.clone().into_iter().collect(),
        );
        let expected_bwd = diff_sorted_vectors(
            right_map.into_iter().collect(),
            left_map.into_iter().collect(),
        );
        assert_eq!(forward.entries, expected_fwd);
        assert_eq!(backward.entries, expected_bwd);

        // Deleting a non-existent key MUST NOT show up in the diff!
        assert!(!forward
            .entries
            .iter()
            .any(|e| e.key() == &numbered_key(s, 99999)));

        // Identical root diff skips immediately with 0 pages visited!
        let self_diff = diff_branches(
            &db,
            s,
            BranchTarget::RootBlock(small.head_root_block_id),
            BranchTarget::RootBlock(small.head_root_block_id),
        )
        .unwrap();
        assert!(self_diff.entries.is_empty());
        assert_eq!(self_diff.stats.pages_visited, 0);
        assert_eq!(self_diff.stats.subtrees_skipped, 1);

        // Diff against LiveMain with pending write overlay entries is exact!
        db.set_write_overlay_enabled(true);
        let mut ov_tx = db.begin(s.tenant_id, s.owner_id).unwrap();
        db.put(&mut ov_tx, numbered_key(s, 0), b"overlay-mod-0".to_vec())
            .unwrap();
        db.delete(&mut ov_tx, numbered_key(s, 1)).unwrap();
        db.put(&mut ov_tx, numbered_key(s, 777), b"overlay-add".to_vec())
            .unwrap();
        db.commit(ov_tx).unwrap();
        assert!(db.overlay_has_entries().unwrap());

        let vs_live = diff_branches(
            &db,
            s,
            BranchTarget::Branch("small"),
            BranchTarget::LiveMain,
        )
        .unwrap();
        assert_eq!(vs_live.entries.len(), 3);
        assert_eq!(
            vs_live.entries[0],
            BranchDiffEntry::Modified {
                key: numbered_key(s, 0),
                old_value: vec![0_u8; 64],
                new_value: b"overlay-mod-0".to_vec(),
            }
        );
        assert_eq!(
            vs_live.entries[1],
            BranchDiffEntry::Deleted {
                key: numbered_key(s, 1),
                old_value: vec![1_u8; 64],
            }
        );
        assert_eq!(
            vs_live.entries[2],
            BranchDiffEntry::Added {
                key: numbered_key(s, 777),
                value: b"overlay-add".to_vec(),
            }
        );
    }

    #[test]
    fn root_block_source_scans_explicit_lca_serde_and_verify_authority() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = EntityDatabase::initialize(dir.path()).unwrap();
        let s = scope(4, 8);

        // Forking an empty DB fails explicitly instead of creating a dangling root.
        assert!(matches!(
            db.create_branch(s, "empty", BranchSource::LiveMain, None),
            Err(BranchError::EmptySourceTree)
        ));

        // Seed keys and create branches using both LiveMain and explicit RootBlock.
        let mut tx = db.begin(s.tenant_id, s.owner_id).unwrap();
        for i in 0..10_u32 {
            db.put(&mut tx, numbered_key(s, i), format!("v-{i}").into_bytes())
                .unwrap();
        }
        db.commit(tx).unwrap();
        db.merge_overlay_fully().unwrap();
        let seeded_root = db.current_snapshot().root.unwrap();

        // Nonexistent RootBlock is rejected before persisting any branch record.
        assert!(db
            .create_branch(
                s,
                "bad-root",
                BranchSource::RootBlock(BlockId([0xAB; 32])),
                None
            )
            .is_err());
        assert!(db.get_branch(s, "bad-root").unwrap().is_none());

        // Valid RootBlock succeeds and round-trips via serde JSON cleanly.
        let b_root = db
            .create_branch(
                s,
                "from-root",
                BranchSource::RootBlock(seeded_root),
                Some(r#"{"source":"root_block"}"#.to_owned()),
            )
            .unwrap();
        let json = serde_json::to_string(&b_root).unwrap();
        let decoded: BranchRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, b_root);

        // Verify scan_range, scan_range_reverse, and boundary validation.
        {
            let view = db.begin_branch_read(s, "from-root").unwrap();
            let fwd = view
                .scan_range(&numbered_key(s, 2), &numbered_key(s, 6), 10)
                .unwrap();
            assert_eq!(fwd.len(), 4);
            assert_eq!(fwd[0].0, numbered_key(s, 2));
            assert_eq!(fwd[3].0, numbered_key(s, 5));

            let rev = view
                .scan_range_reverse(&numbered_key(s, 2), &numbered_key(s, 6), 2)
                .unwrap();
            assert_eq!(rev.len(), 2);
            assert_eq!(rev[0].0, numbered_key(s, 5));
            assert_eq!(rev[1].0, numbered_key(s, 4));

            assert!(matches!(
                view.scan_range(&numbered_key(s, 5), &numbered_key(s, 5), 10),
                Err(BranchError::InvalidInput(_))
            ));
            assert!(matches!(
                view.scan_range(&numbered_key(s, 2), &numbered_key(s, 6), 0),
                Err(BranchError::InvalidInput(_))
            ));
        }

        // Self-merge is rejected; explicit LCA merge_branch_with_base works.
        assert!(matches!(
            db.merge_branch(
                s,
                "from-root",
                "from-root",
                b_root.generation,
                MergeConflictPolicy::AbortOnConflict
            ),
            Err(BranchError::InvalidInput(_))
        ));
        let b_other = db
            .create_branch(s, "other", BranchSource::RootBlock(seeded_root), None)
            .unwrap();
        let b_root = db
            .commit_branch_mutations(
                s,
                "from-root",
                b_root.generation,
                vec![BranchMutation::put(
                    numbered_key(s, 0),
                    b"root-edit".to_vec(),
                )],
            )
            .unwrap();
        let b_other = db
            .commit_branch_mutations(
                s,
                "other",
                b_other.generation,
                vec![BranchMutation::put(
                    numbered_key(s, 9),
                    b"other-edit".to_vec(),
                )],
            )
            .unwrap();
        let receipt = db
            .merge_branch_with_base(
                s,
                BranchTarget::RootBlock(seeded_root),
                "other",
                "from-root",
                b_root.generation,
                MergeConflictPolicy::AbortOnConflict,
            )
            .unwrap();
        assert_eq!(receipt.applied_count, 1);
        assert!(receipt.conflicts.is_empty());
        assert_eq!(b_other.generation, 2);

        // Close and run real-disk offline `verify_authority` over the store containing
        // multiple live branches: every branch root & page must verify cleanly!
        drop(db);
        let report = crate::verify::verify_authority(dir.path()).unwrap();
        assert_eq!(report.verdict, "ok", "verify report failed: {report:?}");
        assert!(report.graph.pages_verified >= 3);
        assert!(report.graph.missing_block_ids.is_empty());
    }
}
