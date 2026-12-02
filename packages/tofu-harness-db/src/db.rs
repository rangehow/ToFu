//! Core `HarnessDb` transactional Agent Harness Database engine.
//!
//! ## Responsibility
//! Composes `tofu-engine` (content-addressed COW B+Tree, hash-chained WAL,
//! chunked deduplicated blobs, AES-256-GCM at-rest encryption, O(1) writable
//! branches, snapshot pins, Shadow-VFS verify/salvage) with `tofu-harness-index`
//! (transactional Okapi BM25 + pure-Rust HNSW vector ANN + RRF hybrid search)
//! into a unified, thread-safe, framework-agnostic Agent Harness Database.
//!
//! ## Physical Mapping & Invariants
//! - Every API takes an explicit multi-tenant [`Scope`] (`tenant_id`, `owner_id`);
//!   there are zero hardcoded single-user globals inside `HarnessDb`.
//! - The tenant's default `tofu-engine` `"main"` branch stores the lightweight
//!   session/checkpoint/artifact catalog (`cat/...`).
//! - Every `(Scope, session_id, branch)` maps bijectively to its own isolated
//!   COW B+Tree branch `sb:{session_id.len()}:{session_id}:{branch}` inside
//!   `tofu-engine`. Forking a session branch executes in **O(1)** (zero B+Tree
//!   page copies, zero hybrid-index copies).
//! - Every `ExecutionFrame` commits steps, Merkle hashes, idempotent command
//!   receipts, tool effect ledgers, BM25 + HNSW hybrid memory mutations,
//!   structured agent KV, and transactional outbox events in **ONE ACID WAL
//!   transaction**.
//! - Lock-free MVCC `ReadSnapshot` handles serve reads, O(delta) certified
//!   context continuations, frontier recovery, diffs, and hybrid searches
//!   without blocking writers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tofu_engine::{
    BackupReport, BlockId, BranchOrigin, CheckpointReport, CloudPullReport, CloudPushReport,
    ConflictPolicy, Durability, EncryptionKey, EngineConfig, EngineError, GcReport,
    HydrationFilter, LocalObjectStore, MaintenanceStats, ObjectStore, PackReport, ReadSnapshot,
    RestoreReport, SalvageReport, Scope, TofuEngine, TreeDiff, VerifyReport, Vfs,
    DEFAULT_BLOCK_CACHE_BYTES, MAIN_BRANCH,
};
#[cfg(feature = "s3")]
use tofu_engine::{S3Config, S3ObjectStore};
use tofu_harness_index::{
    DistanceMetric, HybridDoc, HybridHit, HybridIndex, HybridQuery, HybridReadCache, IndexScope,
    VectorQuantization,
};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::error::{HarnessError, Result};
use crate::kv_adapter::{ReadSnapshotKv, WriteTxKv};
use crate::model::{
    compute_chain_digest, compute_frame_request_digest, compute_step_content_hash, now_ms,
    recompute_step_node_content_hash, ArtifactRef, BranchDiffReport, BranchDiffStats,
    BranchMergeConflict, BranchMergeReport, CertifiedContextDelta, CheckpointInput,
    CheckpointRecord, CommitEvent, CompletedToolReuse, ConflictDomain, ContextCursor,
    CreateSessionRequest, ExecutionFrame, FrameCommitReceipt, FrontierRecoveryReport,
    KvModification, MemoryRecord, MemoryUpsert, OutboxEvent, RecoveryDisposition, Session,
    SessionBranchInfo, StepNode, StepRole, StepStatus, TokenUsage, ToolEffectRecord,
    ToolEffectState, UnresolvedToolCall, ZERO_DIGEST,
};

/// Default branch name created for every new session when unspecified.
pub const DEFAULT_SESSION_BRANCH: &str = "main";
/// Default broadcast channel buffer size for commit event subscribers (SSE).
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 4096;

const MAX_SESSION_ID_LEN: usize = 100;
const MAX_BRANCH_NAME_LEN: usize = 120;
const MAX_CHECKPOINT_ID_LEN: usize = 120;

// Catalog branch prefixes (stored in `Scope`'s `"main"` catalog branch).
pub(crate) const CAT_SESSION_PREFIX: &[u8] = b"cat/sessions/";
const CAT_ART_PREFIX: &[u8] = b"cat/art/";

// Per-session-branch COW B+Tree prefixes.
pub(crate) const KEY_BRANCH_HEAD: &[u8] = b"b/head";
pub(crate) const PREFIX_STEP: &[u8] = b"s/step/";
pub(crate) const PREFIX_STEP_END: &[u8] = b"s/step0"; // '0' (0x30) == '/' (0x2f) + 1
const PREFIX_DIGEST: &[u8] = b"s/digest/";
const PREFIX_STEP_ID: &[u8] = b"s/step_id/";
const PREFIX_CMD_RECEIPT: &[u8] = b"r/cmd/";
pub(crate) const PREFIX_TOOL_CALL: &[u8] = b"t/call/";
const PREFIX_TOOL_IDEM: &[u8] = b"t/idem/";
pub(crate) const PREFIX_MEM_DOC: &[u8] = b"m/doc/";
const PREFIX_MEM_INDEX: &[u8] = b"idx/mem";
pub(crate) const PREFIX_KV: &[u8] = b"kv/";
const PREFIX_OUTBOX: &[u8] = b"o/evt/";
pub(crate) const PREFIX_CP_REC: &[u8] = b"cp/rec/";
pub(crate) const PREFIX_CP_ORD: &[u8] = b"cp/ord/";

/// Configuration for opening a [`HarnessDb`] instance.
#[derive(Clone, Debug)]
pub struct HarnessConfig {
    /// WAL durability tier (`Strict` fsyncs every commit; `Normal` buffers until `sync()`/`checkpoint()`).
    pub durability: Durability,
    /// Optional AES-256-GCM 256-bit encryption key for at-rest block & WAL encryption.
    pub encryption_key: Option<EncryptionKey>,
    /// Bounded in-memory block cache budget in bytes.
    pub block_cache_bytes: usize,
    /// Broadcast ring-buffer capacity for real-time commit event subscribers.
    pub event_channel_capacity: usize,
    /// Enables automatic background WAL checkpointing, `.pseg` packing, and GC
    /// whenever uncheckpointed WAL bytes reach [`tofu_engine::WAL_ROTATION_BYTES`] (`16 MiB`).
    ///
    /// Defaults to `false` for deterministic tests; opt in via
    /// [`HarnessConfig::with_auto_maintenance`] for long-running production stores.
    pub auto_maintenance: bool,
    /// Vector quantization format used when indexing new hybrid memory embeddings.
    ///
    /// Defaults to [`VectorQuantization::Sq8`] (~3.6-4x smaller embeddings with
    /// 0.96-1.00 Recall@10); reads remain 100% backward-compatible with FP32 stores.
    pub vector_quantization: VectorQuantization,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            durability: Durability::Strict,
            encryption_key: None,
            block_cache_bytes: DEFAULT_BLOCK_CACHE_BYTES,
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
            auto_maintenance: false,
            vector_quantization: VectorQuantization::Sq8,
        }
    }
}

impl HarnessConfig {
    /// Enables or disables automatic background WAL checkpointing, packing, and GC.
    pub fn with_auto_maintenance(mut self, enabled: bool) -> Self {
        self.auto_maintenance = enabled;
        self
    }

    /// Selects the dense vector storage quantization mode (`Sq8` or `Fp32`).
    pub fn with_vector_quantization(mut self, quantization: VectorQuantization) -> Self {
        self.vector_quantization = quantization;
        self
    }

    fn to_engine_config(&self) -> EngineConfig {
        EngineConfig {
            durability: self.durability,
            encryption_key: self.encryption_key.clone(),
            block_cache_bytes: self.block_cache_bytes,
            auto_maintenance: self.auto_maintenance,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BranchHead {
    pub(crate) epoch_id: Uuid,
    pub(crate) step_count: u64,
    pub(crate) first_ordinal: Option<u64>,
    pub(crate) last_ordinal: Option<u64>,
    pub(crate) last_step_id: Option<String>,
    #[serde(with = "crate::model::hex_bytes32")]
    pub(crate) last_content_hash: [u8; 32],
    #[serde(with = "crate::model::hex_bytes32")]
    pub(crate) chain_digest: [u8; 32],
    pub(crate) next_outbox_seq: u64,
    pub(crate) next_cp_seq: u64,
    pub(crate) latest_checkpoint_id: Option<String>,
}

impl BranchHead {
    fn new_empty() -> Self {
        Self {
            epoch_id: Uuid::new_v4(),
            step_count: 0,
            first_ordinal: None,
            last_ordinal: None,
            last_step_id: None,
            last_content_hash: ZERO_DIGEST,
            chain_digest: ZERO_DIGEST,
            next_outbox_seq: 1,
            next_cp_seq: 1,
            latest_checkpoint_id: None,
        }
    }

    fn cursor(&self, session_id: &str, branch: &str, branch_generation: u64) -> ContextCursor {
        ContextCursor {
            session_id: session_id.to_string(),
            branch: branch.to_string(),
            branch_generation,
            certified_ordinal: self.last_ordinal.unwrap_or(0),
            chain_digest: self.chain_digest,
            epoch_id: self.epoch_id,
            total_steps: self.step_count,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredCommandReceipt {
    #[serde(with = "crate::model::hex_bytes32")]
    request_digest: [u8; 32],
    receipt: FrameCommitReceipt,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BranchCatalogMeta {
    pub(crate) metadata: Value,
    pub(crate) created_at_ms: u64,
}

/// Backward-compatible persistence envelope for tool effects that attaches an
/// optional `created_at_ms` timestamp while remaining wire-compatible with
/// legacy [`ToolEffectRecord`] JSON entries on disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredToolEffect {
    #[serde(flatten)]
    pub(crate) record: ToolEffectRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) created_at_ms: Option<u64>,
}

type BranchLockKey = (Scope, String, String);
type BranchLockMap = HashMap<BranchLockKey, Arc<Mutex<()>>>;

/// Thread-safe, standalone pure-Rust Agent Harness Database.
pub struct HarnessDb {
    data_dir: PathBuf,
    engine: Arc<TofuEngine>,
    events_tx: broadcast::Sender<CommitEvent>,
    branch_locks: Mutex<BranchLockMap>,
    catalog_locks: Mutex<HashMap<Scope, Arc<Mutex<()>>>>,
    vector_quantization: VectorQuantization,
    hybrid_cache: Arc<HybridReadCache>,
}

impl HarnessDb {
    fn from_engine(data_dir: PathBuf, engine: TofuEngine, config: &HarnessConfig) -> Self {
        let cap = config.event_channel_capacity.max(16);
        let (events_tx, _) = broadcast::channel(cap);
        Self {
            data_dir,
            engine: Arc::new(engine),
            events_tx,
            branch_locks: Mutex::new(HashMap::new()),
            catalog_locks: Mutex::new(HashMap::new()),
            vector_quantization: config.vector_quantization,
            hybrid_cache: Arc::new(HybridReadCache::new()),
        }
    }

    /// Opens or initializes a `HarnessDb` at `path` using the local OS filesystem.
    pub fn open(path: impl AsRef<Path>, config: HarnessConfig) -> Result<Self> {
        let engine = TofuEngine::open(path.as_ref(), config.to_engine_config())?;
        Ok(Self::from_engine(path.as_ref().to_path_buf(), engine, &config))
    }

    /// Opens or initializes a `HarnessDb` backed by a custom [`Vfs`] (e.g. `DeterministicVfs`).
    pub fn open_with_vfs(
        path: impl AsRef<Path>,
        vfs: Arc<dyn Vfs>,
        config: HarnessConfig,
    ) -> Result<Self> {
        let engine = TofuEngine::open_with_vfs(path.as_ref(), vfs, config.to_engine_config())?;
        Ok(Self::from_engine(path.as_ref().to_path_buf(), engine, &config))
    }

    /// Returns a cloned handle to the underlying storage engine (used by SQL virtual tables).
    #[cfg(feature = "sql")]
    pub(crate) fn engine(&self) -> Arc<TofuEngine> {
        Arc::clone(&self.engine)
    }

    /// Executes a strictly read-only, multi-tenant-isolated analytical SQL query
    /// over this database's 7 virtual tables (`sessions`, `branches`, `steps`,
    /// `tool_effects`, `memories`, `checkpoints`, `kv_state`).
    ///
    /// - Every virtual table is strictly scoped to `scope` (`tenant_id`, `owner_id`) —
    ///   zero cross-tenant leakage is possible.
    /// - Supports positional `?` parameter binding via `params` to prevent SQL injection.
    /// - Enforces strict read-only execution via SQLite's authorizer and a 30-second
    ///   structural progress-handler timeout.
    #[cfg(feature = "sql")]
    pub fn query_sql(
        &self,
        scope: Scope,
        sql: &str,
        params: &[Value],
    ) -> Result<crate::sql::SqlQueryResult> {
        crate::sql::execute_sql(self, scope, sql, params)
    }

    /// Returns the immutable UUID of the underlying storage engine store.
    pub fn store_uuid(&self) -> Uuid {
        self.engine.store_uuid()
    }

    /// Returns the current monotonic WAL sequence number.
    pub fn current_sequence(&self) -> u64 {
        self.engine.current_sequence()
    }

    /// Returns the store's filesystem directory path.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Subscribes to real-time [`CommitEvent`] notifications for SSE streaming.
    pub fn subscribe_commits(&self) -> broadcast::Receiver<CommitEvent> {
        self.events_tx.subscribe()
    }

    fn branch_lock(&self, scope: &Scope, session_id: &str, branch: &str) -> Arc<Mutex<()>> {
        let key = (scope.clone(), session_id.to_string(), branch.to_string());
        let mut map = self.branch_locks.lock();
        Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
    }

    fn catalog_lock(&self, scope: &Scope) -> Arc<Mutex<()>> {
        let mut map = self.catalog_locks.lock();
        Arc::clone(
            map.entry(scope.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Returns a reference to the COW-root-keyed [`HybridReadCache`] accelerating
    /// [`Self::search_memory`].
    pub fn hybrid_cache(&self) -> &HybridReadCache {
        &self.hybrid_cache
    }

    /// Returns the configured write-path vector quantization mode (`Sq8` or `Fp32`).
    pub fn vector_quantization(&self) -> VectorQuantization {
        self.vector_quantization
    }

    fn hybrid_index(&self) -> Result<HybridIndex> {
        let idx_scope = IndexScope::from_prefix(PREFIX_MEM_INDEX)?;
        Ok(HybridIndex::with_quantization(
            idx_scope,
            DistanceMetric::Cosine,
            self.vector_quantization,
        ))
    }

    // ========================================================================
    // Sessions
    // ========================================================================

    /// Creates a new agent session and initializes its writable default branch.
    pub fn create_session(&self, scope: &Scope, req: CreateSessionRequest) -> Result<Session> {
        scope.validate()?;
        let session_id = match req.session_id {
            Some(id) => id,
            None => format!("sess_{}", Uuid::new_v4().simple()),
        };
        validate_session_id(&session_id)?;
        let default_branch = req
            .default_branch
            .unwrap_or_else(|| DEFAULT_SESSION_BRANCH.to_string());
        validate_branch_name(&default_branch)?;

        let cat_lock = self.catalog_lock(scope);
        let _cat_guard = cat_lock.lock();

        let cat_key = catalog_session_key(&session_id);
        {
            let snap = self.engine.begin_read(scope, MAIN_BRANCH)?;
            if snap.get(&cat_key)?.is_some() {
                return Err(HarnessError::SessionAlreadyExists {
                    scope: scope.to_string(),
                    session_id,
                });
            }
        }

        // Create initial COW branch and write its initial BranchHead with a fresh epoch_id.
        let phys_branch = physical_branch_name(&session_id, &default_branch);
        self.engine
            .create_branch(scope, &phys_branch, BranchOrigin::Empty)?;

        let mut btx = self.engine.begin_tx(scope, &phys_branch)?;
        let head = BranchHead::new_empty();
        btx.put(KEY_BRANCH_HEAD.to_vec(), serde_json::to_vec(&head)?);
        self.engine.commit_tx(btx)?;

        let now = now_ms();
        let session = Session {
            session_id: session_id.clone(),
            title: req.title,
            default_branch: default_branch.clone(),
            metadata: req.metadata,
            created_at_ms: now,
            updated_at_ms: now,
        };

        let mut ctx = self.engine.begin_tx(scope, MAIN_BRANCH)?;
        ctx.put(cat_key, serde_json::to_vec(&session)?);
        ctx.put(
            catalog_branch_meta_key(&session_id, &default_branch),
            serde_json::to_vec(&BranchCatalogMeta {
                metadata: Value::Null,
                created_at_ms: now,
            })?,
        );
        self.engine.commit_tx(ctx)?;

        Ok(session)
    }

    /// Retrieves a session by `session_id` within `scope`.
    pub fn get_session(&self, scope: &Scope, session_id: &str) -> Result<Session> {
        scope.validate()?;
        validate_session_id(session_id)?;
        let snap = self.engine.begin_read(scope, MAIN_BRANCH)?;
        let Some(raw) = snap.get(&catalog_session_key(session_id))? else {
            return Err(HarnessError::SessionNotFound {
                scope: scope.to_string(),
                session_id: session_id.to_string(),
            });
        };
        serde_json::from_slice(&raw)
            .map_err(|e| HarnessError::CorruptData(format!("corrupt session record: {e}")))
    }

    /// Lists all sessions in `scope`, sorted by `session_id`.
    pub fn list_sessions(&self, scope: &Scope) -> Result<Vec<Session>> {
        scope.validate()?;
        let snap = self.engine.begin_read(scope, MAIN_BRANCH)?;
        let rows = snap.scan_prefix(CAT_SESSION_PREFIX)?;
        let mut out = Vec::with_capacity(rows.len());
        for (_, raw) in rows {
            let s: Session = serde_json::from_slice(&raw)
                .map_err(|e| HarnessError::CorruptData(format!("corrupt session record: {e}")))?;
            out.push(s);
        }
        Ok(out)
    }

    /// Deletes a session, all of its writable branches, and its checkpoint snapshot pins.
    pub fn delete_session(&self, scope: &Scope, session_id: &str) -> Result<()> {
        scope.validate()?;
        validate_session_id(session_id)?;
        let _ = self.get_session(scope, session_id)?;

        let cat_lock = self.catalog_lock(scope);
        let _cat_guard = cat_lock.lock();

        // Collect all physical branches belonging to this session.
        let mut session_branches = Vec::new();
        let mut base_roots_to_check: BTreeSet<BlockId> = BTreeSet::new();
        for info in self.engine.list_branches(scope)? {
            if let Some((sid, _bname)) = parse_physical_branch_name(&info.name) {
                if sid == session_id {
                    if let Some(br) = info.base_root_block_id {
                        base_roots_to_check.insert(br);
                    }
                    session_branches.push((info.name, info.generation));
                }
            }
        }
        for (phys, gen) in session_branches {
            let _ = self.engine.delete_branch(scope, &phys, gen);
        }

        // Release all session checkpoint snapshot pins directly from TofuEngine.
        let cp_pin_prefix = checkpoint_pin_session_prefix(session_id);
        for pin in self.engine.list_snapshot_pins(scope)? {
            if pin.pin_id.starts_with(&cp_pin_prefix) {
                let _ = self.engine.release_snapshot_pin(scope, &pin.pin_id);
            }
        }

        // Remove session & branch metadata entries from the catalog.
        let bmeta_prefix = catalog_bmeta_session_prefix(session_id);
        let mut ctx = self.engine.begin_tx(scope, MAIN_BRANCH)?;
        let bmeta_rows = ctx.scan_prefix(&bmeta_prefix)?;
        for (k, _) in bmeta_rows {
            ctx.delete(k);
        }
        ctx.delete(catalog_session_key(session_id));
        self.engine.commit_tx(ctx)?;

        for br in base_roots_to_check {
            self.maybe_release_base_pin(scope, br)?;
        }
        Ok(())
    }

    // ========================================================================
    // O(1) COW Writable Branches, Structural Diff & 3-Way Semantic Merge
    // ========================================================================

    /// Forks a brand-new writable branch from `from_branch` in **O(1)** via COW root cloning.
    ///
    /// Steps, tool ledgers, structured KV, checkpoints, AND the entire BM25 + HNSW
    /// hybrid memory index are forked instantly with zero page copies and complete
    /// branch isolation.
    pub fn fork_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        from_branch: &str,
        new_branch: &str,
        metadata: Value,
    ) -> Result<SessionBranchInfo> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(from_branch)?;
        validate_branch_name(new_branch)?;
        let _ = self.get_session(scope, session_id)?;

        let src_phys = physical_branch_name(session_id, from_branch);
        let dst_phys = physical_branch_name(session_id, new_branch);

        // Ensure source branch exists and pin its merge-base root once (content-addressed, O(1)).
        let src_info = self
            .engine
            .get_branch(scope, &src_phys)
            .map_err(|e| map_branch_err(e, scope, session_id, from_branch))?;
        if let Some(root_id) = src_info.root_block_id {
            self.ensure_base_pin(scope, &src_phys, root_id)?;
        }

        let created = self
            .engine
            .create_branch(scope, &dst_phys, BranchOrigin::Branch(src_phys))
            .map_err(|e| map_branch_err(e, scope, session_id, new_branch))?;

        // Persist optional user metadata in catalog only (keeping forked B+Tree untouched = O(1)!).
        if !metadata.is_null() {
            let cat_lock = self.catalog_lock(scope);
            let _cat_guard = cat_lock.lock();
            let mut ctx = self.engine.begin_tx(scope, MAIN_BRANCH)?;
            ctx.put(
                catalog_branch_meta_key(session_id, new_branch),
                serde_json::to_vec(&BranchCatalogMeta {
                    metadata: metadata.clone(),
                    created_at_ms: now_ms(),
                })?,
            );
            self.engine.commit_tx(ctx)?;
        }

        self.build_branch_info(scope, session_id, new_branch, &created, metadata)
    }

    /// Returns metadata and frontier stats for a branch within a session.
    pub fn get_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
    ) -> Result<SessionBranchInfo> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let info = self
            .engine
            .get_branch(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let meta = self.read_branch_catalog_meta(scope, session_id, branch)?;
        self.build_branch_info(scope, session_id, branch, &info, meta)
    }

    /// Lists all writable branches belonging to `session_id`, sorted by branch name.
    pub fn list_branches(
        &self,
        scope: &Scope,
        session_id: &str,
    ) -> Result<Vec<SessionBranchInfo>> {
        scope.validate()?;
        validate_session_id(session_id)?;
        let _ = self.get_session(scope, session_id)?;

        let cat_snap = self.engine.begin_read(scope, MAIN_BRANCH)?;
        let meta_rows = cat_snap.scan_prefix(&catalog_bmeta_session_prefix(session_id))?;
        let mut meta_map: HashMap<String, Value> = HashMap::new();
        let meta_prefix = catalog_bmeta_session_prefix(session_id);
        for (k, v) in meta_rows {
            if let Some(b_bytes) = k.strip_prefix(meta_prefix.as_slice()) {
                if let Ok(bname) = std::str::from_utf8(b_bytes) {
                    if let Ok(rec) = serde_json::from_slice::<BranchCatalogMeta>(&v) {
                        meta_map.insert(bname.to_string(), rec.metadata);
                    }
                }
            }
        }

        let mut out = Vec::new();
        for info in self.engine.list_branches(scope)? {
            if let Some((sid, bname)) = parse_physical_branch_name(&info.name) {
                if sid == session_id {
                    let meta = meta_map.remove(bname).unwrap_or(Value::Null);
                    out.push(self.build_branch_info(scope, session_id, bname, &info, meta)?);
                }
            }
        }
        out.sort_by(|a, b| a.branch.cmp(&b.branch));
        Ok(out)
    }

    /// Deletes a non-default branch of `session_id`, enforcing CAS on `expected_gen`.
    pub fn delete_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        expected_gen: u64,
    ) -> Result<()> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let session = self.get_session(scope, session_id)?;
        if branch == session.default_branch {
            return Err(HarnessError::CannotDeleteDefaultBranch {
                session_id: session_id.to_string(),
                branch: branch.to_string(),
            });
        }

        let lock = self.branch_lock(scope, session_id, branch);
        let _guard = lock.lock();

        let phys = physical_branch_name(session_id, branch);
        let info = self
            .engine
            .get_branch(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let base_root = info.base_root_block_id;

        self.engine
            .delete_branch(scope, &phys, expected_gen)
            .map_err(|e| match e {
                EngineError::GenerationMismatch {
                    expected, actual, ..
                } => HarnessError::GenerationMismatch {
                    branch: branch.to_string(),
                    expected,
                    actual,
                },
                other => map_branch_err(other, scope, session_id, branch),
            })?;

        let cat_lock = self.catalog_lock(scope);
        let _cat_guard = cat_lock.lock();
        let mut ctx = self.engine.begin_tx(scope, MAIN_BRANCH)?;
        ctx.delete(catalog_branch_meta_key(session_id, branch));
        self.engine.commit_tx(ctx)?;

        if let Some(br) = base_root {
            self.maybe_release_base_pin(scope, br)?;
        }
        Ok(())
    }

    /// Computes a structural COW diff between `base_branch` and `target_branch`,
    /// returning semantic deltas for steps, memories, and KV state plus exact
    /// B+Tree `DiffStats` proving O(1) subtree skipping.
    pub fn diff_branches(
        &self,
        scope: &Scope,
        session_id: &str,
        base_branch: &str,
        target_branch: &str,
    ) -> Result<BranchDiffReport> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(base_branch)?;
        validate_branch_name(target_branch)?;
        let _ = self.get_session(scope, session_id)?;

        let base_phys = physical_branch_name(session_id, base_branch);
        let target_phys = physical_branch_name(session_id, target_branch);
        let _ = self
            .engine
            .get_branch(scope, &base_phys)
            .map_err(|e| map_branch_err(e, scope, session_id, base_branch))?;
        let _ = self
            .engine
            .get_branch(scope, &target_phys)
            .map_err(|e| map_branch_err(e, scope, session_id, target_branch))?;

        let (diffs, stats) = self
            .engine
            .diff_branches(scope, &base_phys, &target_phys)?;

        let mut report = BranchDiffReport {
            session_id: session_id.to_string(),
            base_branch: base_branch.to_string(),
            target_branch: target_branch.to_string(),
            steps_added: Vec::new(),
            steps_removed: Vec::new(),
            steps_modified: Vec::new(),
            memories_added: Vec::new(),
            memories_removed: Vec::new(),
            memories_modified: Vec::new(),
            kv_added: BTreeMap::new(),
            kv_removed: Vec::new(),
            kv_modified: BTreeMap::new(),
            diff_stats: BranchDiffStats::from(stats),
        };

        for diff in diffs {
            let key = diff.key();
            if key.starts_with(PREFIX_STEP) {
                match diff {
                    TreeDiff::Added { value, .. } => {
                        report.steps_added.push(decode_json(&value, "step")?);
                    }
                    TreeDiff::Removed { old_value, .. } => {
                        report.steps_removed.push(decode_json(&old_value, "step")?);
                    }
                    TreeDiff::Modified { new_value, .. } => {
                        report.steps_modified.push(decode_json(&new_value, "step")?);
                    }
                }
            } else if let Some(mem_id_bytes) = key.strip_prefix(PREFIX_MEM_DOC) {
                let mem_id = std::str::from_utf8(mem_id_bytes)
                    .map_err(|e| HarnessError::CorruptData(format!("non-utf8 memory id: {e}")))?
                    .to_string();
                match diff {
                    TreeDiff::Added { value, .. } => {
                        report.memories_added.push(decode_json(&value, "memory")?);
                    }
                    TreeDiff::Removed { .. } => {
                        report.memories_removed.push(mem_id);
                    }
                    TreeDiff::Modified { new_value, .. } => {
                        report
                            .memories_modified
                            .push(decode_json(&new_value, "memory")?);
                    }
                }
            } else if let Some(kv_key_bytes) = key.strip_prefix(PREFIX_KV) {
                let kv_key = std::str::from_utf8(kv_key_bytes)
                    .map_err(|e| HarnessError::CorruptData(format!("non-utf8 kv key: {e}")))?
                    .to_string();
                match diff {
                    TreeDiff::Added { value, .. } => {
                        report.kv_added.insert(kv_key, decode_json(&value, "kv")?);
                    }
                    TreeDiff::Removed { .. } => {
                        report.kv_removed.push(kv_key);
                    }
                    TreeDiff::Modified {
                        old_value,
                        new_value,
                        ..
                    } => {
                        report.kv_modified.insert(
                            kv_key,
                            KvModification {
                                old_value: decode_json(&old_value, "kv")?,
                                new_value: decode_json(&new_value, "kv")?,
                            },
                        );
                    }
                }
            }
        }

        report.steps_added.sort_by_key(|s| s.ordinal);
        report.steps_removed.sort_by_key(|s| s.ordinal);
        report.steps_modified.sort_by_key(|s| s.ordinal);
        Ok(report)
    }

    /// Performs a 3-way structural + semantic COW merge from `src_branch` into `dst_branch`.
    ///
    /// - **Fast-forward**: when `dst_branch` has not diverged from the merge base,
    ///   delegates directly to `tofu-engine`'s O(1) COW root fast-forward merge.
    /// - **Divergent 3-way merge**: uses `diff_branches(dst, src)` with O(1) subtree
    ///   skipping + merge-base lookup to detect exact KV/Memory/ToolEffect conflicts,
    ///   cleanly appends diverged `src` steps onto `dst`'s Merkle chain, and
    ///   transactionally applies merged memories through `HybridIndex` so BM25 postings
    ///   and HNSW vector graphs remain 100% consistent!
    pub fn merge_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        src_branch: &str,
        dst_branch: &str,
        policy: ConflictPolicy,
    ) -> Result<BranchMergeReport> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(src_branch)?;
        validate_branch_name(dst_branch)?;
        if src_branch == dst_branch {
            return Err(HarnessError::InvalidArgument(
                "src_branch and dst_branch must be different".into(),
            ));
        }
        let _ = self.get_session(scope, session_id)?;

        // Acquire locks in canonical branch-name order to prevent deadlock on concurrent reverse merges.
        let (first, second) = if src_branch < dst_branch {
            (src_branch, dst_branch)
        } else {
            (dst_branch, src_branch)
        };
        let lock1 = self.branch_lock(scope, session_id, first);
        let lock2 = self.branch_lock(scope, session_id, second);
        let _g1 = lock1.lock();
        let _g2 = lock2.lock();

        let src_phys = physical_branch_name(session_id, src_branch);
        let dst_phys = physical_branch_name(session_id, dst_branch);

        let src_info = self
            .engine
            .get_branch(scope, &src_phys)
            .map_err(|e| map_branch_err(e, scope, session_id, src_branch))?;
        let dst_info = self
            .engine
            .get_branch(scope, &dst_phys)
            .map_err(|e| map_branch_err(e, scope, session_id, dst_branch))?;

        // No-op if both branches already point to the identical COW root.
        if src_info.root_block_id == dst_info.root_block_id {
            return Ok(BranchMergeReport {
                session_id: session_id.to_string(),
                src_branch: src_branch.to_string(),
                dst_branch: dst_branch.to_string(),
                merged: true,
                fast_forward: true,
                policy,
                dst_generation: dst_info.generation,
                steps_merged: 0,
                memories_merged: 0,
                kv_keys_merged: 0,
                tool_effects_merged: 0,
                conflicts: Vec::new(),
                diff_stats: BranchDiffStats::default(),
            });
        }

        let base_root = if dst_info.parent_branch.as_deref() == Some(src_phys.as_str())
            && src_info.parent_branch.as_deref() != Some(dst_phys.as_str())
        {
            dst_info.base_root_block_id
        } else {
            src_info.base_root_block_id
        };

        let (diffs, raw_stats) = self
            .engine
            .diff_branches(scope, &dst_phys, &src_phys)?;
        let diff_stats = BranchDiffStats::from(raw_stats);

        // Fast-forward path: `dst` did not move since fork point!
        if dst_info.root_block_id == base_root {
            let mut steps_merged = 0usize;
            let mut memories_merged = 0usize;
            let mut kv_keys_merged = 0usize;
            let mut tool_effects_merged = 0usize;
            let mut first_ord: Option<u64> = None;
            let mut last_ord: Option<u64> = None;

            for diff in &diffs {
                let key = diff.key();
                if key.starts_with(PREFIX_STEP) {
                    if let TreeDiff::Added { value, .. } = diff {
                        if let Ok(step) = serde_json::from_slice::<StepNode>(value) {
                            first_ord = Some(first_ord.map_or(step.ordinal, |f| f.min(step.ordinal)));
                            last_ord = Some(last_ord.map_or(step.ordinal, |l| l.max(step.ordinal)));
                        }
                        steps_merged += 1;
                    }
                } else if key.starts_with(PREFIX_MEM_DOC) {
                    memories_merged += 1;
                } else if key.starts_with(PREFIX_KV) {
                    kv_keys_merged += 1;
                } else if key.starts_with(PREFIX_TOOL_CALL) {
                    tool_effects_merged += 1;
                }
            }

            let outcome = self
                .engine
                .merge_branch(scope, &src_phys, &dst_phys, policy)?;
            if let Some(new_root) = outcome.merged_root {
                let _ = self.ensure_base_pin(scope, &dst_phys, new_root);
            }

            if steps_merged > 0 {
                let _ = self.events_tx.send(CommitEvent {
                    scope: scope.clone(),
                    session_id: session_id.to_string(),
                    branch: dst_branch.to_string(),
                    branch_generation: outcome.dst_generation,
                    first_ordinal: first_ord,
                    last_ordinal: last_ord,
                    step_count: steps_merged,
                    command_id: None,
                    timestamp_ms: now_ms(),
                });
            }

            return Ok(BranchMergeReport {
                session_id: session_id.to_string(),
                src_branch: src_branch.to_string(),
                dst_branch: dst_branch.to_string(),
                merged: outcome.merged,
                fast_forward: true,
                policy,
                dst_generation: outcome.dst_generation,
                steps_merged,
                memories_merged,
                kv_keys_merged,
                tool_effects_merged,
                conflicts: Vec::new(),
                diff_stats,
            });
        }

        // Divergent 3-way semantic merge!
        let base_snap = match base_root {
            None => None,
            Some(rid) => {
                let pin_id = base_pin_id(&rid);
                match self.engine.open_snapshot_pin(scope, &pin_id) {
                    Ok(snap) => Some(snap),
                    Err(EngineError::SnapshotPinNotFound { .. }) => None,
                    Err(e) => return Err(e.into()),
                }
            }
        };
        let dst_snap = self.engine.begin_read(scope, &dst_phys)?;

        let base_get = |k: &[u8]| -> Result<Option<Vec<u8>>> {
            match &base_snap {
                Some(s) => Ok(s.get(k)?),
                None => Ok(None),
            }
        };

        let mut conflicts: Vec<BranchMergeConflict> = Vec::new();
        let mut kv_updates: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        let mut mem_upserts: Vec<MemoryRecord> = Vec::new();
        let mut mem_deletes: Vec<String> = Vec::new();
        let mut tool_updates: Vec<(String, Option<StoredToolEffect>)> = Vec::new();
        let mut new_src_steps: Vec<StepNode> = Vec::new();
        let mut new_receipts: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut new_outbox: Vec<OutboxEvent> = Vec::new();
        let mut new_checkpoints: Vec<CheckpointRecord> = Vec::new();

        for diff in diffs {
            let (key, dst_val, src_val) = match diff {
                TreeDiff::Added { key, value } => (key, None, Some(value)),
                TreeDiff::Removed { key, old_value } => (key, Some(old_value), None),
                TreeDiff::Modified {
                    key,
                    old_value,
                    new_value,
                } => (key, Some(old_value), Some(new_value)),
            };

            if let Some(kv_suffix) = key.strip_prefix(PREFIX_KV) {
                let base_val = base_get(&key)?;
                let apply = resolve_3way_bytes(&base_val, &src_val, &dst_val, policy);
                match apply {
                    ThreeWayAction::KeepDst => {}
                    ThreeWayAction::ApplySrc => {
                        kv_updates.push((key, src_val));
                    }
                    ThreeWayAction::Conflict { apply_src } => {
                        let kv_name = String::from_utf8_lossy(kv_suffix).into_owned();
                        conflicts.push(BranchMergeConflict {
                            domain: ConflictDomain::Kv,
                            key: kv_name,
                            base_value: decode_opt_json(base_val.as_deref()),
                            src_value: decode_opt_json(src_val.as_deref()),
                            dst_value: decode_opt_json(dst_val.as_deref()),
                        });
                        if apply_src {
                            kv_updates.push((key, src_val));
                        }
                    }
                }
            } else if let Some(mem_suffix) = key.strip_prefix(PREFIX_MEM_DOC) {
                let mem_id = std::str::from_utf8(mem_suffix)
                    .map_err(|e| HarnessError::CorruptData(format!("non-utf8 memory id: {e}")))?
                    .to_string();
                let base_val = base_get(&key)?;
                let apply = resolve_3way_bytes(&base_val, &src_val, &dst_val, policy);
                match apply {
                    ThreeWayAction::KeepDst => {}
                    ThreeWayAction::ApplySrc => match src_val {
                        Some(raw) => mem_upserts.push(decode_json(&raw, "memory")?),
                        None => mem_deletes.push(mem_id),
                    },
                    ThreeWayAction::Conflict { apply_src } => {
                        conflicts.push(BranchMergeConflict {
                            domain: ConflictDomain::Memory,
                            key: mem_id.clone(),
                            base_value: decode_opt_json(base_val.as_deref()),
                            src_value: decode_opt_json(src_val.as_deref()),
                            dst_value: decode_opt_json(dst_val.as_deref()),
                        });
                        if apply_src {
                            match src_val {
                                Some(raw) => mem_upserts.push(decode_json(&raw, "memory")?),
                                None => mem_deletes.push(mem_id),
                            }
                        }
                    }
                }
            } else if let Some(call_suffix) = key.strip_prefix(PREFIX_TOOL_CALL) {
                let call_id = std::str::from_utf8(call_suffix)
                    .map_err(|e| HarnessError::CorruptData(format!("non-utf8 call id: {e}")))?
                    .to_string();
                let base_val = base_get(&key)?;
                let apply = resolve_3way_bytes(&base_val, &src_val, &dst_val, policy);
                match apply {
                    ThreeWayAction::KeepDst => {}
                    ThreeWayAction::ApplySrc => {
                        let rec = match src_val {
                            Some(raw) => Some(decode_json(&raw, "tool_effect")?),
                            None => None,
                        };
                        tool_updates.push((call_id, rec));
                    }
                    ThreeWayAction::Conflict { apply_src } => {
                        conflicts.push(BranchMergeConflict {
                            domain: ConflictDomain::ToolEffect,
                            key: call_id.clone(),
                            base_value: decode_opt_json(base_val.as_deref()),
                            src_value: decode_opt_json(src_val.as_deref()),
                            dst_value: decode_opt_json(dst_val.as_deref()),
                        });
                        if apply_src {
                            let rec = match src_val {
                                Some(raw) => Some(decode_json(&raw, "tool_effect")?),
                                None => None,
                            };
                            tool_updates.push((call_id, rec));
                        }
                    }
                }
            } else if key.starts_with(PREFIX_STEP) {
                if let Some(raw_src) = src_val {
                    let step: StepNode = decode_json(&raw_src, "step")?;
                    let sid_key = step_id_key(&step.step_id);
                    let in_base = base_get(&sid_key)?.is_some();
                    let in_dst = dst_snap.get(&sid_key)?.is_some();
                    if !in_base && !in_dst {
                        new_src_steps.push(step);
                    }
                }
            } else if key.starts_with(PREFIX_CMD_RECEIPT) {
                if dst_val.is_none() {
                    if let Some(raw_src) = src_val {
                        if base_get(&key)?.is_none() {
                            new_receipts.push((key, raw_src));
                        }
                    }
                }
            } else if key.starts_with(PREFIX_OUTBOX) {
                if let Some(raw_src) = src_val {
                    if base_get(&key)?.is_none() {
                        new_outbox.push(decode_json(&raw_src, "outbox_event")?);
                    }
                }
            } else if key.starts_with(PREFIX_CP_REC) && dst_val.is_none() {
                if let Some(raw_src) = src_val {
                    if base_get(&key)?.is_none() {
                        new_checkpoints.push(decode_json(&raw_src, "checkpoint")?);
                    }
                }
            }
        }

        if policy == ConflictPolicy::AbortOnConflict && !conflicts.is_empty() {
            return Ok(BranchMergeReport {
                session_id: session_id.to_string(),
                src_branch: src_branch.to_string(),
                dst_branch: dst_branch.to_string(),
                merged: false,
                fast_forward: false,
                policy,
                dst_generation: dst_info.generation,
                steps_merged: 0,
                memories_merged: 0,
                kv_keys_merged: 0,
                tool_effects_merged: 0,
                conflicts,
                diff_stats,
            });
        }

        // Apply all merged semantic changes onto `dst_branch` inside ONE ACID transaction!
        let mut tx = self.engine.begin_tx(scope, &dst_phys)?;
        let mut head = read_branch_head_tx(&mut tx)?;

        // 1. Structured KV updates.
        let kv_keys_merged = kv_updates.len();
        for (k, v_opt) in kv_updates {
            match v_opt {
                Some(v) => tx.put(k, v),
                None => tx.delete(k),
            }
        }

        // 2. Tool effects updates.
        let tool_effects_merged = tool_updates.len();
        for (call_id, rec_opt) in tool_updates {
            let key = tool_call_key(&call_id);
            match rec_opt {
                Some(stored) => {
                    if let Some(ref idem) = stored.record.idempotency_key {
                        tx.put(tool_idem_key(idem), call_id.as_bytes().to_vec());
                    }
                    tx.put(key, serde_json::to_vec(&stored)?);
                }
                None => tx.delete(key),
            }
        }

        // 3. Hybrid memory updates (atomic BM25 + HNSW maintenance!).
        let memories_merged = mem_upserts.len() + mem_deletes.len();
        if memories_merged > 0 {
            let index = self.hybrid_index()?;
            for mem_id in mem_deletes {
                tx.delete(mem_doc_key(&mem_id));
                let mut kv = WriteTxKv::new(&mut tx);
                let _ = index.delete(&mut kv, &mem_id)?;
            }
            for rec in mem_upserts {
                tx.put(mem_doc_key(&rec.id), serde_json::to_vec(&rec)?);
                let mut kv = WriteTxKv::new(&mut tx);
                index.upsert(
                    &mut kv,
                    HybridDoc {
                        id: rec.id,
                        text: rec.text,
                        embedding: rec.embedding,
                        namespace: rec.namespace,
                        metadata: rec.metadata,
                        created_at_ms: rec.created_at_ms,
                    },
                )?;
            }
        }

        // 4. Append newly created steps from `src` onto `dst`'s Merkle chain.
        new_src_steps.sort_by_key(|s| s.ordinal);
        let steps_merged = new_src_steps.len();
        let mut first_ord: Option<u64> = None;
        let mut last_ord: Option<u64> = None;
        for mut step in new_src_steps {
            let next_ordinal = head.last_ordinal.map_or(0, |last| last + 1);
            step.ordinal = next_ordinal;
            if step.parent_step_id.is_none() {
                step.parent_step_id = head.last_step_id.clone();
            }
            let content_hash = recompute_step_node_content_hash(&step, &head.last_content_hash);
            let chain_digest = compute_chain_digest(&head.chain_digest, &content_hash);
            step.content_hash = content_hash;
            step.chain_digest = chain_digest;

            tx.put(step_key(next_ordinal), serde_json::to_vec(&step)?);
            tx.put(
                digest_key(next_ordinal),
                encode_digest_entry(&chain_digest, &content_hash),
            );
            tx.put(
                step_id_key(&step.step_id),
                next_ordinal.to_be_bytes().to_vec(),
            );

            if first_ord.is_none() {
                first_ord = Some(next_ordinal);
            }
            last_ord = Some(next_ordinal);
            if head.first_ordinal.is_none() {
                head.first_ordinal = Some(next_ordinal);
            }
            head.last_ordinal = Some(next_ordinal);
            head.step_count += 1;
            head.last_step_id = Some(step.step_id);
            head.last_content_hash = content_hash;
            head.chain_digest = chain_digest;
        }

        // 5. Receipts, outbox events, and checkpoints from `src`.
        for (k, v) in new_receipts {
            tx.put(k, v);
        }
        new_outbox.sort_by_key(|e| e.seq);
        for mut evt in new_outbox {
            let seq = head.next_outbox_seq;
            head.next_outbox_seq += 1;
            evt.seq = seq;
            tx.put(outbox_key(seq), serde_json::to_vec(&evt)?);
        }
        for cp in new_checkpoints {
            let seq = head.next_cp_seq;
            head.next_cp_seq += 1;
            tx.put(cp_rec_key(&cp.checkpoint_id), serde_json::to_vec(&cp)?);
            tx.put(cp_ord_key(seq), cp.checkpoint_id.as_bytes().to_vec());
            head.latest_checkpoint_id = Some(cp.checkpoint_id);
        }

        tx.put(KEY_BRANCH_HEAD.to_vec(), serde_json::to_vec(&head)?);
        let commit_receipt = self.engine.commit_tx(tx)?;

        if steps_merged > 0 {
            let _ = self.events_tx.send(CommitEvent {
                scope: scope.clone(),
                session_id: session_id.to_string(),
                branch: dst_branch.to_string(),
                branch_generation: commit_receipt.branch_generation,
                first_ordinal: first_ord,
                last_ordinal: last_ord,
                step_count: steps_merged,
                command_id: None,
                timestamp_ms: now_ms(),
            });
        }

        Ok(BranchMergeReport {
            session_id: session_id.to_string(),
            src_branch: src_branch.to_string(),
            dst_branch: dst_branch.to_string(),
            merged: true,
            fast_forward: false,
            policy,
            dst_generation: commit_receipt.branch_generation,
            steps_merged,
            memories_merged,
            kv_keys_merged,
            tool_effects_merged,
            conflicts,
            diff_stats,
        })
    }

    // ========================================================================
    // Atomic Execution Frames, Steps, Certified Context & Frontier Recovery
    // ========================================================================

    /// Atomically commits an [`ExecutionFrame`] in ONE ACID WAL transaction.
    ///
    /// Enforces:
    /// 1. Idempotent receipt replay (exact cached receipt on matching digest;
    ///    fail-closed `IdempotencyConflict` on digest mismatch).
    /// 2. Optional strict CAS on `expected_branch_generation`.
    /// 3. Cryptographic Merkle chain append for all `steps`.
    /// 4. Durable tool effect ledger updates, BM25+HNSW memory mutations,
    ///    structured KV mutations, and transactional outbox appends.
    pub fn commit_frame(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        frame: ExecutionFrame,
    ) -> Result<FrameCommitReceipt> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let lock = self.branch_lock(scope, session_id, branch);
        let _guard = lock.lock();

        let phys = physical_branch_name(session_id, branch);
        let mut tx = self
            .engine
            .begin_tx(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let current_gen = tx.base_generation();

        // 1. Idempotency receipt check (runs BEFORE CAS so retrying an already-committed
        //    command with the old `expected_branch_generation` returns its cached receipt!).
        let effective_digest = frame
            .request_digest
            .unwrap_or_else(|| compute_frame_request_digest(&frame));
        if let Some(ref cmd_id) = frame.command_id {
            if cmd_id.is_empty() || cmd_id.as_bytes().contains(&0) {
                return Err(HarnessError::InvalidArgument(
                    "command_id must be non-empty and contain no NUL bytes".into(),
                ));
            }
            if let Some(raw_receipt) = tx.get(&cmd_receipt_key(cmd_id))? {
                let stored: StoredCommandReceipt = decode_json(&raw_receipt, "command_receipt")?;
                if stored.request_digest != effective_digest {
                    return Err(HarnessError::IdempotencyConflict {
                        command_id: cmd_id.clone(),
                        expected_digest: hex::encode(stored.request_digest),
                        actual_digest: hex::encode(effective_digest),
                    });
                }
                return Ok(stored.receipt);
            }
        }

        // 2. CAS anti-ABA generation fencing.
        if let Some(expected_gen) = frame.expected_branch_generation {
            if current_gen != expected_gen {
                return Err(HarnessError::GenerationMismatch {
                    branch: branch.to_string(),
                    expected: expected_gen,
                    actual: current_gen,
                });
            }
            tx = tx.require_exact_generation();
        }

        let mut head = read_branch_head_tx(&mut tx)?;
        let now = now_ms();

        // 3. Append steps atomically to Merkle chain.
        let mut first_ordinal: Option<u64> = None;
        let mut last_ordinal: Option<u64> = None;
        let mut step_ids: Vec<String> = Vec::with_capacity(frame.steps.len());

        for step_in in frame.steps {
            let step_id = match step_in.step_id {
                Some(id) => {
                    if id.is_empty() || id.as_bytes().contains(&0) {
                        return Err(HarnessError::InvalidArgument(
                            "step_id must be non-empty and contain no NUL bytes".into(),
                        ));
                    }
                    id
                }
                None => format!("step_{}", Uuid::new_v4().simple()),
            };
            if tx.get(&step_id_key(&step_id))?.is_some() {
                return Err(HarnessError::InvalidArgument(format!(
                    "duplicate step_id '{step_id}' on branch '{branch}'"
                )));
            }

            let ordinal = head.last_ordinal.map_or(0, |last| last + 1);
            let parent_step_id = step_in.parent_step_id.or_else(|| head.last_step_id.clone());
            let created_at_ms = step_in.created_at_ms.unwrap_or(now);

            let content_hash = compute_step_content_hash(
                &step_id,
                session_id,
                branch,
                ordinal,
                parent_step_id.as_deref(),
                step_in.role,
                &step_in.content,
                step_in.structured_payload.as_ref(),
                &step_in.tool_calls,
                &step_in.artifacts,
                &step_in.token_usage,
                step_in.status,
                created_at_ms,
                &head.last_content_hash,
            );
            let chain_digest = compute_chain_digest(&head.chain_digest, &content_hash);

            let node = StepNode {
                step_id: step_id.clone(),
                session_id: session_id.to_string(),
                branch: branch.to_string(),
                ordinal,
                parent_step_id,
                role: step_in.role,
                content: step_in.content,
                structured_payload: step_in.structured_payload,
                tool_calls: step_in.tool_calls,
                artifacts: step_in.artifacts,
                token_usage: step_in.token_usage,
                status: step_in.status,
                content_hash,
                chain_digest,
                created_at_ms,
            };

            tx.put(step_key(ordinal), serde_json::to_vec(&node)?);
            tx.put(
                digest_key(ordinal),
                encode_digest_entry(&chain_digest, &content_hash),
            );
            tx.put(step_id_key(&step_id), ordinal.to_be_bytes().to_vec());

            if first_ordinal.is_none() {
                first_ordinal = Some(ordinal);
            }
            last_ordinal = Some(ordinal);
            if head.first_ordinal.is_none() {
                head.first_ordinal = Some(ordinal);
            }
            head.last_ordinal = Some(ordinal);
            head.step_count += 1;
            head.last_step_id = Some(step_id.clone());
            head.last_content_hash = content_hash;
            head.chain_digest = chain_digest;
            step_ids.push(step_id);
        }

        // 4. Record tool effect intents/completions/failures.
        let tool_effects_recorded = frame.tool_effects.len();
        for eff in frame.tool_effects {
            if eff.call_id.is_empty() || eff.call_id.as_bytes().contains(&0) {
                return Err(HarnessError::InvalidArgument(
                    "tool effect call_id must be non-empty and contain no NUL bytes".into(),
                ));
            }
            if let Some(ref idem) = eff.idempotency_key {
                if !idem.is_empty() && !idem.as_bytes().contains(&0) {
                    tx.put(tool_idem_key(idem), eff.call_id.as_bytes().to_vec());
                }
            }
            let key = tool_call_key(&eff.call_id);
            let existing_ts = tx
                .get(&key)?
                .and_then(|raw| serde_json::from_slice::<StoredToolEffect>(&raw).ok())
                .and_then(|prev| prev.created_at_ms);
            let stored = StoredToolEffect {
                record: eff,
                created_at_ms: Some(existing_ts.unwrap_or(now)),
            };
            tx.put(key, serde_json::to_vec(&stored)?);
        }

        // 5. Upsert & delete branch-isolated hybrid memories (BM25 + HNSW + canonical doc).
        let memories_upserted = frame.memory_upserts.len();
        let memories_deleted = frame.memory_deletes.len();
        if memories_upserted > 0 || memories_deleted > 0 {
            let index = self.hybrid_index()?;
            for del_id in frame.memory_deletes {
                if del_id.is_empty() || del_id.as_bytes().contains(&0) {
                    return Err(HarnessError::InvalidArgument(
                        "memory delete id must be non-empty and contain no NUL bytes".into(),
                    ));
                }
                tx.delete(mem_doc_key(&del_id));
                let mut kv = WriteTxKv::new(&mut tx);
                let _ = index.delete(&mut kv, &del_id)?;
            }
            for up in frame.memory_upserts {
                let created_at_ms = up.created_at_ms.unwrap_or(now);
                let record = MemoryRecord {
                    id: up.id.clone(),
                    namespace: up.namespace.clone(),
                    text: up.text.clone(),
                    embedding: up.embedding.clone(),
                    metadata: up.metadata.clone(),
                    created_at_ms,
                    updated_at_ms: now,
                };
                {
                    let mut kv = WriteTxKv::new(&mut tx);
                    index.upsert(
                        &mut kv,
                        HybridDoc {
                            id: up.id,
                            text: up.text,
                            embedding: up.embedding,
                            namespace: up.namespace,
                            metadata: up.metadata,
                            created_at_ms,
                        },
                    )?;
                }
                tx.put(mem_doc_key(&record.id), serde_json::to_vec(&record)?);
            }
        }

        // 6. Structured KV puts & deletes.
        let kv_keys_written = frame.kv_puts.len() + frame.kv_deletes.len();
        for (k, v) in frame.kv_puts {
            validate_kv_key(&k)?;
            tx.put(kv_key(&k), serde_json::to_vec(&v)?);
        }
        for k in frame.kv_deletes {
            validate_kv_key(&k)?;
            tx.delete(kv_key(&k));
        }

        // 7. Transactional outbox events.
        let outbox_events_recorded = frame.outbox_events.len();
        for evt_in in frame.outbox_events {
            let seq = head.next_outbox_seq;
            head.next_outbox_seq += 1;
            let evt = OutboxEvent {
                event_id: evt_in
                    .event_id
                    .unwrap_or_else(|| format!("evt_{}", Uuid::new_v4().simple())),
                seq,
                topic: evt_in.topic,
                payload: evt_in.payload,
                created_at_ms: now,
            };
            tx.put(outbox_key(seq), serde_json::to_vec(&evt)?);
        }

        // Always persist updated BranchHead.
        tx.put(KEY_BRANCH_HEAD.to_vec(), serde_json::to_vec(&head)?);

        // Compute exact next generation & store idempotent receipt inside the SAME ACID tx!
        // Because we hold the per-branch lock and always write `KEY_BRANCH_HEAD`,
        // `tofu-engine::commit_tx` deterministically advances `branch_generation` to
        // `current_gen + 1`, making the cached receipt bit-for-bit identical on replay!
        let predicted_gen = current_gen + 1;
        let predicted_cursor = head.cursor(session_id, branch, predicted_gen);
        let mut receipt = FrameCommitReceipt {
            session_id: session_id.to_string(),
            branch: branch.to_string(),
            command_id: frame.command_id.clone(),
            branch_generation: predicted_gen,
            first_ordinal,
            last_ordinal,
            steps_appended: step_ids.len(),
            step_ids,
            tool_effects_recorded,
            memories_upserted,
            memories_deleted,
            kv_keys_written,
            outbox_events_recorded,
            cursor: predicted_cursor,
        };

        if let Some(ref cmd_id) = frame.command_id {
            let stored = StoredCommandReceipt {
                request_digest: effective_digest,
                receipt: receipt.clone(),
            };
            tx.put(cmd_receipt_key(cmd_id), serde_json::to_vec(&stored)?);
        }

        let commit = self.engine.commit_tx(tx).map_err(|e| match e {
            EngineError::GenerationMismatch {
                expected, actual, ..
            } => HarnessError::GenerationMismatch {
                branch: branch.to_string(),
                expected,
                actual,
            },
            other => HarnessError::Engine(other),
        })?;

        receipt.branch_generation = commit.branch_generation;
        receipt.cursor.branch_generation = commit.branch_generation;

        // Emit real-time commit event for SSE listeners.
        let _ = self.events_tx.send(CommitEvent {
            scope: scope.clone(),
            session_id: session_id.to_string(),
            branch: branch.to_string(),
            branch_generation: receipt.branch_generation,
            first_ordinal: receipt.first_ordinal,
            last_ordinal: receipt.last_ordinal,
            step_count: receipt.steps_appended,
            command_id: receipt.command_id.clone(),
            timestamp_ms: now,
        });

        Ok(receipt)
    }

    /// Retrieves a single [`StepNode`] by `step_id` in O(log N) via lock-free MVCC read.
    pub fn get_step(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        step_id: &str,
    ) -> Result<StepNode> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let snap = self
            .engine
            .begin_read(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let Some(ord_bytes) = snap.get(&step_id_key(step_id))? else {
            return Err(HarnessError::StepNotFound {
                session_id: session_id.to_string(),
                branch: branch.to_string(),
                step_id: step_id.to_string(),
            });
        };
        let ordinal = decode_u64_be(&ord_bytes, "step_id ordinal")?;
        let Some(raw) = snap.get(&step_key(ordinal))? else {
            return Err(HarnessError::CorruptData(format!(
                "missing step payload for ordinal {ordinal}"
            )));
        };
        decode_json(&raw, "step")
    }

    /// Lists steps on `branch` starting at `from_ordinal` up to `limit` (O(log N + limit)).
    pub fn list_steps(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        from_ordinal: u64,
        limit: Option<usize>,
    ) -> Result<Vec<StepNode>> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let snap = self
            .engine
            .begin_read(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let start = step_key(from_ordinal);
        let rows = snap.scan_range(Some(&start), Some(PREFIX_STEP_END), limit)?;
        let mut out = Vec::with_capacity(rows.len());
        for (_, raw) in rows {
            out.push(decode_json(&raw, "step")?);
        }
        Ok(out)
    }

    /// Reads structured agent KV state for a single key on `branch`.
    pub fn get_kv(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        key: &str,
    ) -> Result<Option<Value>> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        validate_kv_key(key)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let snap = self
            .engine
            .begin_read(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        match snap.get(&kv_key(key))? {
            Some(raw) => Ok(Some(decode_json(&raw, "kv")?)),
            None => Ok(None),
        }
    }

    /// Lists all structured agent KV entries on `branch`.
    pub fn list_kv(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
    ) -> Result<BTreeMap<String, Value>> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let snap = self
            .engine
            .begin_read(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let rows = snap.scan_prefix(PREFIX_KV)?;
        let mut out = BTreeMap::new();
        for (k, v) in rows {
            if let Some(suffix) = k.strip_prefix(PREFIX_KV) {
                let name = std::str::from_utf8(suffix)
                    .map_err(|e| HarnessError::CorruptData(format!("non-utf8 kv key: {e}")))?;
                out.insert(name.to_string(), decode_json(&v, "kv")?);
            }
        }
        Ok(out)
    }

    /// Certified **O(delta)** context continuation with cryptographic Merkle verification.
    ///
    /// - If `cursor` matches the branch's `(session_id, branch, epoch_id)` AND its
    ///   ancestor `chain_digest` matches the stored digest anchor at
    ///   `cursor.certified_ordinal`, performs a B+Tree range scan strictly for
    ///   `ordinal > cursor.certified_ordinal` (**ZERO prefix scan!**), verifies
    ///   each delta step's `content_hash` and `chain_digest`, and returns
    ///   `full_rebuild: false` with `steps_scanned == delta.len()`.
    /// - If `cursor` is `None`, or if history was compacted (new `epoch_id`), switched
    ///   to another branch, or the cursor's digest/ordinal doesn't match, performs a
    ///   full verified scan of the branch and returns `full_rebuild: true` — NEVER
    ///   silently returning stale context!
    pub fn read_context_since(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        cursor: Option<ContextCursor>,
    ) -> Result<CertifiedContextDelta> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let snap = self
            .engine
            .begin_read(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let head = read_branch_head_snap(&snap)?;
        let branch_gen = snap.branch_generation();
        let fresh_cursor = head.cursor(session_id, branch, branch_gen);

        let invalidation_reason = match cursor {
            None => Some("no cursor supplied".to_string()),
            Some(ref cur) => validate_cursor_against_branch(&snap, &head, session_id, branch, cur)?,
        };

        if invalidation_reason.is_none() {
            let cur = cursor.expect("checked Some above");
            // Determine anchor hashes & starting ordinal for O(delta) range scan.
            let (start_ordinal, mut running_chain, mut prev_content) = if cur.total_steps == 0 {
                (0u64, ZERO_DIGEST, ZERO_DIGEST)
            } else {
                let raw_anchor = snap
                    .get(&digest_key(cur.certified_ordinal))?
                    .ok_or_else(|| {
                        HarnessError::CorruptData(format!(
                            "missing digest anchor for ordinal {}",
                            cur.certified_ordinal
                        ))
                    })?;
                let (anchor_chain, anchor_content) = decode_digest_entry(&raw_anchor)?;
                (
                    cur.certified_ordinal.saturating_add(1),
                    anchor_chain,
                    anchor_content,
                )
            };

            // Fast zero-scan path when cursor is already at the exact durable tip.
            if head.step_count == 0
                || (cur.total_steps > 0
                    && head.last_ordinal.is_some_and(|last| start_ordinal > last))
            {
                if running_chain != head.chain_digest {
                    // Fallback to full verified rebuild if head digest unexpectedly differs.
                    return full_verified_context_rebuild(
                        &snap,
                        &head,
                        fresh_cursor,
                        "tip chain digest mismatch".to_string(),
                    );
                }
                return Ok(CertifiedContextDelta {
                    steps: Vec::new(),
                    cursor: fresh_cursor,
                    full_rebuild: false,
                    steps_scanned: 0,
                    invalidation_reason: None,
                });
            }

            // O(delta) range scan strictly after `certified_ordinal`!
            let start_key = step_key(start_ordinal);
            let rows = snap.scan_range(Some(&start_key), Some(PREFIX_STEP_END), None)?;
            let steps_scanned = rows.len() as u64;
            let mut steps = Vec::with_capacity(rows.len());
            for (_, raw) in rows {
                let step: StepNode = decode_json(&raw, "step")?;
                verify_step_against_chain(&step, &prev_content, &running_chain)?;
                prev_content = step.content_hash;
                running_chain = step.chain_digest;
                steps.push(step);
            }
            if running_chain != head.chain_digest {
                return Err(HarnessError::ChainIntegrityViolation(format!(
                    "delta chain tip {} does not match branch head {}",
                    hex::encode(running_chain),
                    hex::encode(head.chain_digest)
                )));
            }

            return Ok(CertifiedContextDelta {
                steps,
                cursor: fresh_cursor,
                full_rebuild: false,
                steps_scanned,
                invalidation_reason: None,
            });
        }

        full_verified_context_rebuild(
            &snap,
            &head,
            fresh_cursor,
            invalidation_reason.unwrap_or_else(|| "cursor invalidated".to_string()),
        )
    }

    /// Compacts historical steps `<= up_to_ordinal` into a single `StepRole::Compaction`
    /// summary node, re-chains all surviving suffix steps cleanly, and rotates
    /// `BranchHead.epoch_id` (invalidating all pre-compaction `ContextCursor`s).
    pub fn compact_history(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        up_to_ordinal: u64,
        summary_content: String,
    ) -> Result<StepNode> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let lock = self.branch_lock(scope, session_id, branch);
        let _guard = lock.lock();

        let phys = physical_branch_name(session_id, branch);
        let mut tx = self
            .engine
            .begin_tx(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let mut head = read_branch_head_tx(&mut tx)?;

        let all_rows = tx.scan_prefix(PREFIX_STEP)?;
        if all_rows.is_empty() {
            return Err(HarnessError::InvalidArgument(
                "cannot compact an empty branch".into(),
            ));
        }

        let mut all_steps: Vec<StepNode> = Vec::with_capacity(all_rows.len());
        for (_, raw) in all_rows {
            all_steps.push(decode_json(&raw, "step")?);
        }
        all_steps.sort_by_key(|s| s.ordinal);

        if !all_steps.iter().any(|s| s.ordinal <= up_to_ordinal) {
            return Err(HarnessError::InvalidArgument(format!(
                "no steps at or below ordinal {up_to_ordinal}"
            )));
        }

        let mut suffix_steps = Vec::new();
        for s in all_steps {
            if s.ordinal <= up_to_ordinal {
                tx.delete(step_key(s.ordinal));
                tx.delete(digest_key(s.ordinal));
                tx.delete(step_id_key(&s.step_id));
            } else {
                suffix_steps.push(s);
            }
        }

        // Insert compaction summary node at `up_to_ordinal` anchored at ZERO_DIGEST.
        let now = now_ms();
        let comp_step_id = format!("compact_{}", Uuid::new_v4().simple());
        let comp_content_hash = compute_step_content_hash(
            &comp_step_id,
            session_id,
            branch,
            up_to_ordinal,
            None,
            StepRole::Compaction,
            &summary_content,
            None,
            &[],
            &[],
            &TokenUsage::default(),
            StepStatus::Completed,
            now,
            &ZERO_DIGEST,
        );
        let comp_chain_digest = compute_chain_digest(&ZERO_DIGEST, &comp_content_hash);
        let comp_node = StepNode {
            step_id: comp_step_id.clone(),
            session_id: session_id.to_string(),
            branch: branch.to_string(),
            ordinal: up_to_ordinal,
            parent_step_id: None,
            role: StepRole::Compaction,
            content: summary_content,
            structured_payload: None,
            tool_calls: Vec::new(),
            artifacts: Vec::new(),
            token_usage: TokenUsage::default(),
            status: StepStatus::Completed,
            content_hash: comp_content_hash,
            chain_digest: comp_chain_digest,
            created_at_ms: now,
        };

        tx.put(step_key(up_to_ordinal), serde_json::to_vec(&comp_node)?);
        tx.put(
            digest_key(up_to_ordinal),
            encode_digest_entry(&comp_chain_digest, &comp_content_hash),
        );
        tx.put(
            step_id_key(&comp_step_id),
            up_to_ordinal.to_be_bytes().to_vec(),
        );

        // Re-chain surviving suffix steps cleanly so the compacted branch stays self-verifying.
        let mut prev_content = comp_content_hash;
        let mut running_chain = comp_chain_digest;
        let mut last_ord = up_to_ordinal;
        let mut last_sid = comp_step_id;
        let total_surviving = 1 + suffix_steps.len() as u64;

        for (idx, mut step) in suffix_steps.into_iter().enumerate() {
            if idx == 0 {
                step.parent_step_id = Some(comp_node.step_id.clone());
            }
            let ch = recompute_step_node_content_hash(&step, &prev_content);
            let cd = compute_chain_digest(&running_chain, &ch);
            step.content_hash = ch;
            step.chain_digest = cd;
            tx.put(step_key(step.ordinal), serde_json::to_vec(&step)?);
            tx.put(digest_key(step.ordinal), encode_digest_entry(&cd, &ch));
            prev_content = ch;
            running_chain = cd;
            last_ord = step.ordinal;
            last_sid = step.step_id;
        }

        // Rotate epoch_id so ALL pre-compaction cursors are immediately invalidated!
        head.epoch_id = Uuid::new_v4();
        head.first_ordinal = Some(up_to_ordinal);
        head.last_ordinal = Some(last_ord);
        head.step_count = total_surviving;
        head.last_step_id = Some(last_sid);
        head.last_content_hash = prev_content;
        head.chain_digest = running_chain;
        tx.put(KEY_BRANCH_HEAD.to_vec(), serde_json::to_vec(&head)?);

        self.engine.commit_tx(tx)?;
        Ok(comp_node)
    }

    /// Inspects the exact durable frontier of a branch after a crash or restart.
    ///
    /// Separates completed/reusable steps & tool outputs (enabling zero-rework
    /// resume without re-running completed tools or re-paying LLM tokens) from
    /// unresolved `Intent`/`Running` tool calls (explicitly marked `OutcomeUnknown`).
    pub fn recover_frontier(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
    ) -> Result<FrontierRecoveryReport> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let snap = self
            .engine
            .begin_read(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let head = read_branch_head_snap(&snap)?;
        let branch_gen = snap.branch_generation();
        let resume_cursor = head.cursor(session_id, branch, branch_gen);

        // Scan & verify all steps, separating completed/reusable from incomplete.
        let step_rows = snap.scan_prefix(PREFIX_STEP)?;
        let mut reusable_steps = Vec::new();
        let mut incomplete_steps = Vec::new();
        let mut prev_content = ZERO_DIGEST;
        let mut running_chain = ZERO_DIGEST;
        for (_, raw) in step_rows {
            let step: StepNode = decode_json(&raw, "step")?;
            verify_step_against_chain(&step, &prev_content, &running_chain)?;
            prev_content = step.content_hash;
            running_chain = step.chain_digest;
            if step.status == StepStatus::Completed {
                reusable_steps.push(step);
            } else {
                incomplete_steps.push(step);
            }
        }
        if running_chain != head.chain_digest {
            return Err(HarnessError::ChainIntegrityViolation(format!(
                "frontier chain digest mismatch: computed {}, head {}",
                hex::encode(running_chain),
                hex::encode(head.chain_digest)
            )));
        }

        // Scan tool effects ledger and classify Completed / Failed / Unresolved (OutcomeUnknown).
        let tool_rows = snap.scan_prefix(PREFIX_TOOL_CALL)?;
        let mut completed_tool_calls: BTreeMap<String, CompletedToolReuse> = BTreeMap::new();
        let mut failed_tool_calls: Vec<ToolEffectRecord> = Vec::new();
        let mut unresolved_tool_calls: Vec<UnresolvedToolCall> = Vec::new();

        for (_, raw) in tool_rows {
            let rec: ToolEffectRecord = decode_json(&raw, "tool_effect")?;
            match rec.state {
                ToolEffectState::Completed {
                    output,
                    output_artifact_id,
                } => {
                    completed_tool_calls.insert(
                        rec.call_id.clone(),
                        CompletedToolReuse {
                            call_id: rec.call_id,
                            tool_name: rec.tool_name,
                            args_hash: rec.args_hash,
                            output,
                            output_artifact_id,
                            idempotency_key: rec.idempotency_key,
                        },
                    );
                }
                ToolEffectState::Failed { .. } => {
                    failed_tool_calls.push(rec);
                }
                ToolEffectState::Intent | ToolEffectState::Running => {
                    unresolved_tool_calls.push(UnresolvedToolCall {
                        record: rec,
                        disposition: RecoveryDisposition::OutcomeUnknown,
                    });
                }
            }
        }

        // Latest checkpoint (if any).
        let latest_checkpoint = match &head.latest_checkpoint_id {
            Some(cp_id) => snap
                .get(&cp_rec_key(cp_id))?
                .map(|raw| decode_json(&raw, "checkpoint"))
                .transpose()?,
            None => None,
        };

        // Committed outbox events.
        let outbox_rows = snap.scan_prefix(PREFIX_OUTBOX)?;
        let mut outbox_events = Vec::with_capacity(outbox_rows.len());
        for (_, raw) in outbox_rows {
            outbox_events.push(decode_json(&raw, "outbox_event")?);
        }

        Ok(FrontierRecoveryReport {
            session_id: session_id.to_string(),
            branch: branch.to_string(),
            branch_generation: branch_gen,
            resume_cursor,
            total_steps: head.step_count,
            reusable_steps,
            incomplete_steps,
            completed_tool_calls,
            failed_tool_calls,
            unresolved_tool_calls,
            latest_checkpoint,
            outbox_events,
        })
    }

    // ========================================================================
    // Unified Branch-Isolated Hybrid Memory (BM25 + HNSW Vector + RRF)
    // ========================================================================

    /// Atomically upserts a memory document into `branch`'s isolated BM25 + HNSW index.
    pub fn upsert_memory(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        mem: MemoryUpsert,
    ) -> Result<MemoryRecord> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let lock = self.branch_lock(scope, session_id, branch);
        let _guard = lock.lock();

        let phys = physical_branch_name(session_id, branch);
        let mut tx = self
            .engine
            .begin_tx(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let now = now_ms();
        let created_at_ms = mem.created_at_ms.unwrap_or(now);
        let record = MemoryRecord {
            id: mem.id.clone(),
            namespace: mem.namespace.clone(),
            text: mem.text.clone(),
            embedding: mem.embedding.clone(),
            metadata: mem.metadata.clone(),
            created_at_ms,
            updated_at_ms: now,
        };

        let index = self.hybrid_index()?;
        {
            let mut kv = WriteTxKv::new(&mut tx);
            index.upsert(
                &mut kv,
                HybridDoc {
                    id: mem.id,
                    text: mem.text,
                    embedding: mem.embedding,
                    namespace: mem.namespace,
                    metadata: mem.metadata,
                    created_at_ms,
                },
            )?;
        }
        tx.put(mem_doc_key(&record.id), serde_json::to_vec(&record)?);
        self.engine.commit_tx(tx)?;
        Ok(record)
    }

    /// Deletes a memory document from `branch`'s isolated BM25 + HNSW index.
    pub fn delete_memory(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        mem_id: &str,
    ) -> Result<bool> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let lock = self.branch_lock(scope, session_id, branch);
        let _guard = lock.lock();

        let phys = physical_branch_name(session_id, branch);
        let mut tx = self
            .engine
            .begin_tx(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let existed = tx.get(&mem_doc_key(mem_id))?.is_some();
        tx.delete(mem_doc_key(mem_id));

        let index = self.hybrid_index()?;
        let removed_idx = {
            let mut kv = WriteTxKv::new(&mut tx);
            index.delete(&mut kv, mem_id)?
        };
        if existed || removed_idx {
            self.engine.commit_tx(tx)?;
        }
        Ok(existed || removed_idx)
    }

    /// Executes a lock-free MVCC hybrid search (Okapi BM25 + HNSW Vector + RRF +
    /// metadata filtering + optional temporal boost) strictly scoped to `branch`'s COW root!
    ///
    /// Automatically accelerates repeated queries on an unchanged branch root via
    /// the COW-root-keyed [`HybridReadCache`] with O(1) cryptographic invalidation
    /// and zero stale reads.
    pub fn search_memory(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        query: &HybridQuery,
    ) -> Result<Vec<HybridHit>> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let snap = self
            .engine
            .begin_read(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let index = self.hybrid_index()?;
        let kv = ReadSnapshotKv::new(&snap);
        let Some(root_id) = snap.root_block_id() else {
            // Empty branch (no root block yet): still validate query params and return empty hits.
            return Ok(index.search(&kv, query)?);
        };
        let hits = index.search_cached(&kv, &self.hybrid_cache, *root_id.as_bytes(), query)?;
        Ok(hits)
    }

    // ========================================================================
    // Checkpoints (LangGraph / Durable Workflow Native) & Time-Travel Fork
    // ========================================================================

    /// Atomically persists a durable checkpoint on `branch` and pins its exact
    /// COW root in O(1) for instant historical `time_travel_fork`.
    pub fn put_checkpoint(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        checkpoint: CheckpointInput,
    ) -> Result<CheckpointRecord> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let checkpoint_id = match checkpoint.checkpoint_id {
            Some(id) => id,
            None => format!("cp_{}", Uuid::new_v4().simple()),
        };
        validate_checkpoint_id(&checkpoint_id)?;

        let lock = self.branch_lock(scope, session_id, branch);
        let _guard = lock.lock();

        let phys = physical_branch_name(session_id, branch);
        let mut tx = self
            .engine
            .begin_tx(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let mut head = read_branch_head_tx(&mut tx)?;

        let pin_id = checkpoint_pin_id(session_id, &checkpoint_id);
        let parent_checkpoint_id = checkpoint
            .parent_checkpoint_id
            .or_else(|| head.latest_checkpoint_id.clone());
        let now = now_ms();
        let next_gen = tx.base_generation() + 1;

        let record = CheckpointRecord {
            checkpoint_id: checkpoint_id.clone(),
            session_id: session_id.to_string(),
            branch: branch.to_string(),
            parent_checkpoint_id,
            namespace: checkpoint.namespace,
            step_ordinal: head.last_ordinal,
            branch_generation: next_gen,
            snapshot_pin_id: pin_id.clone(),
            state: checkpoint.state,
            metadata: checkpoint.metadata,
            created_at_ms: now,
        };

        let cp_seq = head.next_cp_seq;
        head.next_cp_seq += 1;
        head.latest_checkpoint_id = Some(checkpoint_id.clone());

        tx.put(cp_rec_key(&checkpoint_id), serde_json::to_vec(&record)?);
        tx.put(cp_ord_key(cp_seq), checkpoint_id.as_bytes().to_vec());
        tx.put(KEY_BRANCH_HEAD.to_vec(), serde_json::to_vec(&head)?);
        let commit = self.engine.commit_tx(tx)?;

        // While still holding the branch lock, pin the exact committed COW root in O(1)!
        self.engine.create_snapshot_pin(scope, &pin_id, &phys)?;

        let mut final_rec = record;
        final_rec.branch_generation = commit.branch_generation;
        Ok(final_rec)
    }

    /// Retrieves a specific checkpoint by `checkpoint_id`, or the latest checkpoint when `None`.
    pub fn get_checkpoint(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        checkpoint_id: Option<&str>,
    ) -> Result<Option<CheckpointRecord>> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let snap = self
            .engine
            .begin_read(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;

        let target_id = match checkpoint_id {
            Some(id) => {
                validate_checkpoint_id(id)?;
                id.to_string()
            }
            None => {
                let head = read_branch_head_snap(&snap)?;
                match head.latest_checkpoint_id {
                    Some(id) => id,
                    None => return Ok(None),
                }
            }
        };

        match snap.get(&cp_rec_key(&target_id))? {
            Some(raw) => Ok(Some(decode_json(&raw, "checkpoint")?)),
            None => Ok(None),
        }
    }

    /// Lists checkpoints on `branch` in chronological order (optionally bounded to last `limit`).
    pub fn list_checkpoints(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        limit: Option<usize>,
    ) -> Result<Vec<CheckpointRecord>> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let _ = self.get_session(scope, session_id)?;

        let phys = physical_branch_name(session_id, branch);
        let snap = self
            .engine
            .begin_read(scope, &phys)
            .map_err(|e| map_branch_err(e, scope, session_id, branch))?;
        let ord_rows = snap.scan_prefix(PREFIX_CP_ORD)?;
        let start_idx = match limit {
            Some(lim) if lim < ord_rows.len() => ord_rows.len() - lim,
            _ => 0,
        };
        let mut out = Vec::with_capacity(ord_rows.len() - start_idx);
        for (_, id_bytes) in &ord_rows[start_idx..] {
            let cp_id = std::str::from_utf8(id_bytes)
                .map_err(|e| HarnessError::CorruptData(format!("non-utf8 cp id: {e}")))?;
            if let Some(raw) = snap.get(&cp_rec_key(cp_id))? {
                out.push(decode_json(&raw, "checkpoint")?);
            }
        }
        Ok(out)
    }

    /// Creates a brand-new writable COW branch directly from ANY historical checkpoint in O(1)!
    pub fn time_travel_fork(
        &self,
        scope: &Scope,
        session_id: &str,
        checkpoint_id: &str,
        new_branch: &str,
    ) -> Result<SessionBranchInfo> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_checkpoint_id(checkpoint_id)?;
        validate_branch_name(new_branch)?;
        let _ = self.get_session(scope, session_id)?;

        let pin_id = checkpoint_pin_id(session_id, checkpoint_id);
        let new_phys = physical_branch_name(session_id, new_branch);
        let created = self
            .engine
            .create_branch(scope, &new_phys, BranchOrigin::SnapshotPin(pin_id))
            .map_err(|e| match e {
                EngineError::SnapshotPinNotFound { .. } => HarnessError::CheckpointNotFound {
                    session_id: session_id.to_string(),
                    checkpoint_id: checkpoint_id.to_string(),
                },
                other => map_branch_err(other, scope, session_id, new_branch),
            })?;

        if let Some(root_id) = created.root_block_id {
            self.ensure_base_pin(scope, &new_phys, root_id)?;
        }

        self.build_branch_info(scope, session_id, new_branch, &created, Value::Null)
    }

    // ========================================================================
    // Content-Addressed Deduplicated Artifacts (1 MiB Zstd Chunks + SHA-256)
    // ========================================================================

    /// Stores arbitrary bytes as deduplicated 1 MiB Zstd chunks via `tofu-engine::blob`.
    pub fn put_artifact(
        &self,
        scope: &Scope,
        bytes: &[u8],
        mime_type: &str,
        metadata: Value,
    ) -> Result<ArtifactRef> {
        scope.validate()?;
        if mime_type.trim().is_empty() {
            return Err(HarnessError::InvalidArgument(
                "mime_type must not be empty".into(),
            ));
        }

        let blob_ref = self.engine.put_blob(scope, bytes)?;
        let artifact = ArtifactRef {
            artifact_id: format!("art_{}", Uuid::new_v4().simple()),
            blob_id: blob_ref.id.to_hex(),
            mime_type: mime_type.to_string(),
            byte_len: blob_ref.total_bytes,
            sha256_hex: hex::encode(blob_ref.sha256),
            metadata,
            created_at_ms: now_ms(),
        };

        let cat_lock = self.catalog_lock(scope);
        let _cat_guard = cat_lock.lock();
        let mut ctx = self.engine.begin_tx(scope, MAIN_BRANCH)?;
        ctx.put(
            catalog_artifact_key(&artifact.artifact_id),
            serde_json::to_vec(&artifact)?,
        );
        self.engine.commit_tx(ctx)?;

        Ok(artifact)
    }

    /// Reads artifact metadata descriptor for `artifact_id` within `scope`.
    pub fn get_artifact_ref(&self, scope: &Scope, artifact_id: &str) -> Result<ArtifactRef> {
        scope.validate()?;
        if artifact_id.is_empty() || artifact_id.as_bytes().contains(&0) {
            return Err(HarnessError::InvalidArgument(
                "artifact_id must be non-empty and contain no NUL bytes".into(),
            ));
        }
        let cat_snap = self.engine.begin_read(scope, MAIN_BRANCH)?;
        let Some(raw) = cat_snap.get(&catalog_artifact_key(artifact_id))? else {
            return Err(HarnessError::ArtifactNotFound {
                scope: scope.to_string(),
                artifact_id: artifact_id.to_string(),
            });
        };
        decode_json(&raw, "artifact_ref")
    }

    /// Reads and SHA-256 verifies raw artifact bytes registered in `scope`.
    pub fn get_artifact(&self, scope: &Scope, artifact_id: &str) -> Result<Vec<u8>> {
        let art = self.get_artifact_ref(scope, artifact_id)?;
        let blob_id = BlockId::from_hex(&art.blob_id)?;
        let Some(bytes) = self.engine.get_blob(scope, &blob_id)? else {
            return Err(HarnessError::ArtifactNotFound {
                scope: scope.to_string(),
                artifact_id: artifact_id.to_string(),
            });
        };
        Ok(bytes)
    }

    // ========================================================================
    // Operational Excellence (Checkpoint, GC, Backup/Restore, Verify/Salvage)
    // ========================================================================

    /// Flushes active WAL writes to durable storage.
    pub fn sync(&self) -> Result<()> {
        Ok(self.engine.sync()?)
    }

    /// Materializes superblock manifests and rotates the active WAL cleanly.
    pub fn checkpoint_storage(&self) -> Result<CheckpointReport> {
        Ok(self.engine.checkpoint()?)
    }

    /// Packs loose content-addressed blocks into immutable `.pseg` Bloom-indexed segments.
    pub fn pack_segments(&self) -> Result<PackReport> {
        Ok(self.engine.pack_segments()?)
    }

    /// Runs exact mark-and-sweep garbage collection across all live branches,
    /// merge-base roots, snapshot pins, active MVCC handles, and blobs.
    pub fn collect_garbage(&self) -> Result<GcReport> {
        Ok(self.engine.collect_garbage()?)
    }

    /// Performs a crash-safe incremental backup into `backup_dir`.
    pub fn backup_incremental(&self, backup_dir: impl AsRef<Path>) -> Result<BackupReport> {
        Ok(self.engine.backup_incremental(backup_dir)?)
    }

    /// Verifies `backup_dir` via read-only Shadow-VFS and restores a clean store into `target_dir`.
    pub fn restore_backup(
        backup_dir: impl AsRef<Path>,
        target_dir: impl AsRef<Path>,
        key: Option<EncryptionKey>,
    ) -> Result<RestoreReport> {
        Ok(TofuEngine::restore_backup(backup_dir, target_dir, key)?)
    }

    /// Verifies every superblock, WAL frame, packed segment, B+Tree page, and blob
    /// offline through `ReadOnlyShadowVfs` with ZERO mutations to `data_dir`.
    pub fn verify_offline(
        data_dir: impl AsRef<Path>,
        key: Option<EncryptionKey>,
    ) -> Result<VerifyReport> {
        Ok(TofuEngine::verify_offline(data_dir, key)?)
    }

    /// Salvages all intact branches, pins, and blobs offline through `ReadOnlyShadowVfs`
    /// into a clean compacted store at `output_dir`.
    pub fn salvage_offline(
        data_dir: impl AsRef<Path>,
        output_dir: impl AsRef<Path>,
        key: Option<EncryptionKey>,
    ) -> Result<SalvageReport> {
        Ok(TofuEngine::salvage_offline(data_dir, output_dir, key)?)
    }

    // ========================================================================
    // Auto-Maintenance Telemetry & Cloud Object-Storage Synchronization
    // ========================================================================

    /// Returns cumulative counters recorded by the automatic background maintenance worker.
    pub fn maintenance_stats(&self) -> MaintenanceStats {
        self.engine.maintenance_stats()
    }

    /// Incrementally pushes all committed, reachable content-addressed blocks and a
    /// CAS-fenced cloud manifest to `store` (S3, R2, MinIO, OSS, or local/NFS directory).
    pub fn push_cloud(&self, store: &dyn ObjectStore) -> Result<CloudPushReport> {
        Ok(self.engine.push_cloud(store)?)
    }

    /// Hydrates a brand-new local `HarnessDb` at `local_dir` from `store`.
    ///
    /// - [`HydrationFilter::FullStore`] downloads every session, branch, checkpoint pin,
    ///   and deduplicated artifact in the remote store.
    /// - [`HydrationFilter::SingleBranch`] performs Single-Branch Cold-Start Pod Hydration,
    ///   downloading ONLY the blocks reachable from that branch's COW root and seeding a
    ///   lightweight local session catalog entry if it maps to a `(session_id, branch)` pair.
    pub fn hydrate_from_cloud(
        local_dir: impl AsRef<Path>,
        store: &dyn ObjectStore,
        config: HarnessConfig,
        filter: HydrationFilter,
    ) -> Result<(Self, CloudPullReport)> {
        let engine_cfg = config.to_engine_config();
        let (engine, report) = TofuEngine::hydrate_from_cloud(
            local_dir.as_ref(),
            store,
            engine_cfg,
            filter.clone(),
        )?;
        let db = Self::from_engine(local_dir.as_ref().to_path_buf(), engine, &config);

        if let HydrationFilter::SingleBranch { scope, branch_name } = filter {
            if let Some((session_id, branch)) = parse_physical_branch_name(&branch_name) {
                db.ensure_hydrated_session_catalog(&scope, session_id, branch)?;
            }
        }
        Ok((db, report))
    }

    /// Single-branch cold-start pod hydration convenience wrapper.
    ///
    /// Computes the bijective internal branch key via [`session_branch_key`] and
    /// downloads ONLY the COW B+Tree blocks reachable from `(scope, session_id, branch)`,
    /// skipping all unrelated sibling branches on object storage.
    pub fn hydrate_session_branch(
        local_dir: impl AsRef<Path>,
        store: &dyn ObjectStore,
        config: HarnessConfig,
        scope: Scope,
        session_id: &str,
        branch: &str,
    ) -> Result<(Self, CloudPullReport)> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(branch)?;
        let branch_name = session_branch_key(session_id, branch);
        Self::hydrate_from_cloud(
            local_dir,
            store,
            config,
            HydrationFilter::SingleBranch {
                scope: scope.clone(),
                branch_name,
            },
        )
        .map_err(|e| match e {
            HarnessError::Engine(eng) => map_branch_err(eng, &scope, session_id, branch),
            other => other,
        })
    }

    /// Pulls a remote session branch's missing content-addressed blocks from `store`
    /// into this already-open `HarnessDb` and mounts or updates it as `local_branch`,
    /// ensuring local session and branch catalog metadata are registered cleanly.
    pub fn pull_branch_from_cloud(
        &self,
        store: &dyn ObjectStore,
        scope: Scope,
        session_id: &str,
        remote_branch: &str,
        local_branch: &str,
    ) -> Result<CloudPullReport> {
        scope.validate()?;
        validate_session_id(session_id)?;
        validate_branch_name(remote_branch)?;
        validate_branch_name(local_branch)?;

        let remote_phys = session_branch_key(session_id, remote_branch);
        let local_phys = session_branch_key(session_id, local_branch);

        let lock = self.branch_lock(&scope, session_id, local_branch);
        let _guard = lock.lock();

        let report = self
            .engine
            .pull_branch_from_cloud(store, scope.clone(), &remote_phys, &local_phys)
            .map_err(|e| map_branch_err(e, &scope, session_id, remote_branch))?;

        self.ensure_hydrated_session_catalog(&scope, session_id, local_branch)?;
        Ok(report)
    }

    // ========================================================================
    // Internal Helpers
    // ========================================================================

    fn ensure_hydrated_session_catalog(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
    ) -> Result<()> {
        let cat_lock = self.catalog_lock(scope);
        let _cat_guard = cat_lock.lock();

        let cat_key = catalog_session_key(session_id);
        let bmeta_key = catalog_branch_meta_key(session_id, branch);
        let mut ctx = self.engine.begin_tx(scope, MAIN_BRANCH)?;
        let now = now_ms();
        let mut mutated = false;

        if ctx.get(&cat_key)?.is_none() {
            let session = Session {
                session_id: session_id.to_string(),
                title: String::new(),
                default_branch: branch.to_string(),
                metadata: Value::Null,
                created_at_ms: now,
                updated_at_ms: now,
            };
            ctx.put(cat_key, serde_json::to_vec(&session)?);
            mutated = true;
        }
        if ctx.get(&bmeta_key)?.is_none() {
            ctx.put(
                bmeta_key,
                serde_json::to_vec(&BranchCatalogMeta {
                    metadata: Value::Null,
                    created_at_ms: now,
                })?,
            );
            mutated = true;
        }
        if mutated {
            self.engine.commit_tx(ctx)?;
        }
        Ok(())
    }

    fn ensure_base_pin(&self, scope: &Scope, phys_branch: &str, root_id: BlockId) -> Result<()> {
        let pin_id = base_pin_id(&root_id);
        match self.engine.create_snapshot_pin(scope, &pin_id, phys_branch) {
            Ok(_) | Err(EngineError::SnapshotPinAlreadyExists { .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn maybe_release_base_pin(&self, scope: &Scope, root_id: BlockId) -> Result<()> {
        let still_referenced = self
            .engine
            .list_branches(scope)?
            .into_iter()
            .any(|b| b.base_root_block_id == Some(root_id));
        if !still_referenced {
            let pin_id = base_pin_id(&root_id);
            let _ = self.engine.release_snapshot_pin(scope, &pin_id);
        }
        Ok(())
    }

    fn read_branch_catalog_meta(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
    ) -> Result<Value> {
        let snap = self.engine.begin_read(scope, MAIN_BRANCH)?;
        match snap.get(&catalog_branch_meta_key(session_id, branch))? {
            Some(raw) => {
                let rec: BranchCatalogMeta = decode_json(&raw, "branch_catalog_meta")?;
                Ok(rec.metadata)
            }
            None => Ok(Value::Null),
        }
    }

    fn build_branch_info(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        info: &tofu_engine::BranchInfo,
        metadata: Value,
    ) -> Result<SessionBranchInfo> {
        let snap = self.engine.begin_read(scope, &info.name)?;
        let head = read_branch_head_snap(&snap)?;
        let parent_branch = info
            .parent_branch
            .as_deref()
            .and_then(parse_physical_branch_name)
            .map(|(_, b)| b.to_string());

        Ok(SessionBranchInfo {
            session_id: session_id.to_string(),
            branch: branch.to_string(),
            generation: info.generation,
            parent_branch,
            root_block_id: info.root_block_id.map(|r| r.to_hex()),
            step_count: head.step_count,
            last_ordinal: head.last_ordinal,
            metadata,
            created_seq: info.created_seq,
            updated_seq: info.updated_seq,
        })
    }
}

// ============================================================================
// Pure Helper Functions (Validation, Key Encoding, Chain Verification, 3-Way)
// ============================================================================

pub(crate) fn validate_session_id(session_id: &str) -> Result<()> {
    if session_id.is_empty() || session_id.trim().is_empty() {
        return Err(HarnessError::InvalidArgument(
            "session_id must not be empty".into(),
        ));
    }
    if session_id.len() > MAX_SESSION_ID_LEN {
        return Err(HarnessError::InvalidArgument(format!(
            "session_id exceeds maximum length of {MAX_SESSION_ID_LEN} bytes"
        )));
    }
    if session_id.as_bytes().contains(&0) {
        return Err(HarnessError::InvalidArgument(
            "session_id must not contain NUL bytes".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_branch_name(branch: &str) -> Result<()> {
    if branch.is_empty() || branch.trim().is_empty() {
        return Err(HarnessError::InvalidArgument(
            "branch name must not be empty".into(),
        ));
    }
    if branch.len() > MAX_BRANCH_NAME_LEN {
        return Err(HarnessError::InvalidArgument(format!(
            "branch name exceeds maximum length of {MAX_BRANCH_NAME_LEN} bytes"
        )));
    }
    if branch.as_bytes().contains(&0) {
        return Err(HarnessError::InvalidArgument(
            "branch name must not contain NUL bytes".into(),
        ));
    }
    Ok(())
}

fn validate_checkpoint_id(cp_id: &str) -> Result<()> {
    if cp_id.is_empty() || cp_id.trim().is_empty() {
        return Err(HarnessError::InvalidArgument(
            "checkpoint_id must not be empty".into(),
        ));
    }
    if cp_id.len() > MAX_CHECKPOINT_ID_LEN {
        return Err(HarnessError::InvalidArgument(format!(
            "checkpoint_id exceeds maximum length of {MAX_CHECKPOINT_ID_LEN} bytes"
        )));
    }
    if cp_id.as_bytes().contains(&0) {
        return Err(HarnessError::InvalidArgument(
            "checkpoint_id must not contain NUL bytes".into(),
        ));
    }
    Ok(())
}

fn validate_kv_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(HarnessError::InvalidArgument(
            "kv key must not be empty".into(),
        ));
    }
    if key.as_bytes().contains(&0) {
        return Err(HarnessError::InvalidArgument(
            "kv key must not contain NUL bytes".into(),
        ));
    }
    Ok(())
}

/// Computes the bijective physical branch name in `TofuEngine` for a `(session_id, branch)` pair:
/// `sb:{session_id.len()}:{session_id}:{branch}`.
pub fn session_branch_key(session_id: &str, branch: &str) -> String {
    physical_branch_name(session_id, branch)
}

/// Bijective physical branch name in `TofuEngine`: `sb:{session_id.len()}:{session_id}:{branch}`.
pub(crate) fn physical_branch_name(session_id: &str, branch: &str) -> String {
    format!("sb:{}:{session_id}:{branch}", session_id.len())
}

/// Deserializable S3-compatible object store specification used by HTTP and C-ABI cloud endpoints.
#[derive(Deserialize)]
pub(crate) struct S3StoreSpec {
    pub(crate) endpoint: String,
    pub(crate) region: String,
    pub(crate) bucket: String,
    #[serde(default)]
    pub(crate) prefix: String,
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: String,
    #[serde(default)]
    pub(crate) session_token: Option<String>,
    #[serde(default)]
    pub(crate) force_path_style: bool,
}

/// Deserializable cloud object store target accepting EITHER `local_store` OR `s3`.
#[derive(Deserialize)]
pub(crate) struct CloudStoreTargetSpec {
    #[serde(default)]
    pub(crate) local_store: Option<String>,
    #[serde(default)]
    pub(crate) s3: Option<S3StoreSpec>,
}

/// Constructs a boxed [`ObjectStore`] from a validated [`CloudStoreTargetSpec`].
pub(crate) fn open_object_store_from_spec(
    spec: CloudStoreTargetSpec,
) -> Result<Box<dyn ObjectStore>> {
    match (spec.local_store, spec.s3) {
        (Some(dir), None) => {
            if dir.trim().is_empty() {
                return Err(HarnessError::InvalidArgument(
                    "local_store path must not be empty".into(),
                ));
            }
            Ok(Box::new(LocalObjectStore::open(dir)?))
        }
        (None, Some(s3_spec)) => {
            #[cfg(feature = "s3")]
            {
                let cfg = S3Config {
                    endpoint: s3_spec.endpoint,
                    region: s3_spec.region,
                    bucket: s3_spec.bucket,
                    prefix: s3_spec.prefix,
                    access_key_id: s3_spec.access_key_id,
                    secret_access_key: s3_spec.secret_access_key,
                    session_token: s3_spec.session_token,
                    force_path_style: s3_spec.force_path_style,
                };
                Ok(Box::new(S3ObjectStore::new(cfg)?))
            }
            #[cfg(not(feature = "s3"))]
            {
                let _ = (
                    s3_spec.endpoint,
                    s3_spec.region,
                    s3_spec.bucket,
                    s3_spec.prefix,
                    s3_spec.access_key_id,
                    s3_spec.secret_access_key,
                    s3_spec.session_token,
                    s3_spec.force_path_style,
                );
                Err(HarnessError::InvalidArgument(
                    "S3 cloud sync requires compiling tofu-harness-db with the 's3' feature".into(),
                ))
            }
        }
        (Some(_), Some(_)) => Err(HarnessError::InvalidArgument(
            "specify either 'local_store' or 's3', not both".into(),
        )),
        (None, None) => Err(HarnessError::InvalidArgument(
            "missing required cloud target: specify either 'local_store' or 's3'".into(),
        )),
    }
}

pub(crate) fn parse_physical_branch_name(phys: &str) -> Option<(&str, &str)> {
    let rest = phys.strip_prefix("sb:")?;
    let colon = rest.find(':')?;
    let sid_len: usize = rest[..colon].parse().ok()?;
    let after_len = &rest[colon + 1..];
    if after_len.len() <= sid_len {
        return None;
    }
    if !after_len.is_char_boundary(sid_len) {
        return None;
    }
    let sid = &after_len[..sid_len];
    let remainder = after_len[sid_len..].strip_prefix(':')?;
    Some((sid, remainder))
}

fn base_pin_id(root_id: &BlockId) -> String {
    format!("bp:{}", root_id.to_hex())
}

fn checkpoint_pin_session_prefix(session_id: &str) -> String {
    format!("cp:{}:{session_id}:", session_id.len())
}

fn checkpoint_pin_id(session_id: &str, checkpoint_id: &str) -> String {
    format!("{}{checkpoint_id}", checkpoint_pin_session_prefix(session_id))
}

pub(crate) fn catalog_session_key(session_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(CAT_SESSION_PREFIX.len() + session_id.len());
    k.extend_from_slice(CAT_SESSION_PREFIX);
    k.extend_from_slice(session_id.as_bytes());
    k
}

pub(crate) fn catalog_bmeta_session_prefix(session_id: &str) -> Vec<u8> {
    format!("cat/bmeta/{}:{session_id}:", session_id.len()).into_bytes()
}

pub(crate) fn catalog_branch_meta_key(session_id: &str, branch: &str) -> Vec<u8> {
    let mut k = catalog_bmeta_session_prefix(session_id);
    k.extend_from_slice(branch.as_bytes());
    k
}

fn catalog_artifact_key(artifact_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(CAT_ART_PREFIX.len() + artifact_id.len());
    k.extend_from_slice(CAT_ART_PREFIX);
    k.extend_from_slice(artifact_id.as_bytes());
    k
}

pub(crate) fn step_key(ordinal: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_STEP.len() + 8);
    k.extend_from_slice(PREFIX_STEP);
    k.extend_from_slice(&ordinal.to_be_bytes());
    k
}

fn digest_key(ordinal: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_DIGEST.len() + 8);
    k.extend_from_slice(PREFIX_DIGEST);
    k.extend_from_slice(&ordinal.to_be_bytes());
    k
}

pub(crate) fn step_id_key(step_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_STEP_ID.len() + step_id.len());
    k.extend_from_slice(PREFIX_STEP_ID);
    k.extend_from_slice(step_id.as_bytes());
    k
}

fn cmd_receipt_key(command_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_CMD_RECEIPT.len() + command_id.len());
    k.extend_from_slice(PREFIX_CMD_RECEIPT);
    k.extend_from_slice(command_id.as_bytes());
    k
}

pub(crate) fn tool_call_key(call_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_TOOL_CALL.len() + call_id.len());
    k.extend_from_slice(PREFIX_TOOL_CALL);
    k.extend_from_slice(call_id.as_bytes());
    k
}

fn tool_idem_key(idem_key: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_TOOL_IDEM.len() + idem_key.len());
    k.extend_from_slice(PREFIX_TOOL_IDEM);
    k.extend_from_slice(idem_key.as_bytes());
    k
}

pub(crate) fn mem_doc_key(mem_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_MEM_DOC.len() + mem_id.len());
    k.extend_from_slice(PREFIX_MEM_DOC);
    k.extend_from_slice(mem_id.as_bytes());
    k
}

pub(crate) fn kv_key(key: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_KV.len() + key.len());
    k.extend_from_slice(PREFIX_KV);
    k.extend_from_slice(key.as_bytes());
    k
}

fn outbox_key(seq: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_OUTBOX.len() + 8);
    k.extend_from_slice(PREFIX_OUTBOX);
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

pub(crate) fn cp_rec_key(cp_id: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_CP_REC.len() + cp_id.len());
    k.extend_from_slice(PREFIX_CP_REC);
    k.extend_from_slice(cp_id.as_bytes());
    k
}

fn cp_ord_key(seq: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(PREFIX_CP_ORD.len() + 8);
    k.extend_from_slice(PREFIX_CP_ORD);
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

fn encode_digest_entry(chain_digest: &[u8; 32], content_hash: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(chain_digest);
    out.extend_from_slice(content_hash);
    out
}

fn decode_digest_entry(bytes: &[u8]) -> Result<([u8; 32], [u8; 32])> {
    if bytes.len() != 64 {
        return Err(HarnessError::CorruptData(format!(
            "expected 64-byte digest entry, got {}",
            bytes.len()
        )));
    }
    let mut chain = [0u8; 32];
    let mut content = [0u8; 32];
    chain.copy_from_slice(&bytes[0..32]);
    content.copy_from_slice(&bytes[32..64]);
    Ok((chain, content))
}

pub(crate) fn decode_u64_be(bytes: &[u8], label: &str) -> Result<u64> {
    if bytes.len() != 8 {
        return Err(HarnessError::CorruptData(format!(
            "expected 8 bytes for {label}, got {}",
            bytes.len()
        )));
    }
    let mut arr = [0u8; 8];
    arr.copy_from_slice(bytes);
    Ok(u64::from_be_bytes(arr))
}

fn decode_json<T: for<'de> Deserialize<'de>>(bytes: &[u8], label: &str) -> Result<T> {
    serde_json::from_slice(bytes)
        .map_err(|e| HarnessError::CorruptData(format!("corrupt {label} payload: {e}")))
}

fn decode_opt_json(bytes: Option<&[u8]>) -> Option<Value> {
    bytes.map(|raw| {
        serde_json::from_slice(raw)
            .unwrap_or_else(|_| Value::String(format!("0x{}", hex::encode(raw))))
    })
}

pub(crate) fn read_branch_head_snap(snap: &ReadSnapshot) -> Result<BranchHead> {
    match snap.get(KEY_BRANCH_HEAD)? {
        Some(raw) => decode_json(&raw, "branch_head"),
        None => Ok(BranchHead::new_empty()),
    }
}

fn read_branch_head_tx(tx: &mut tofu_engine::WriteTx) -> Result<BranchHead> {
    match tx.get(KEY_BRANCH_HEAD)? {
        Some(raw) => decode_json(&raw, "branch_head"),
        None => Ok(BranchHead::new_empty()),
    }
}

fn map_branch_err(e: EngineError, scope: &Scope, session_id: &str, branch: &str) -> HarnessError {
    match e {
        EngineError::BranchNotFound { .. } => HarnessError::BranchNotFound {
            scope: scope.to_string(),
            session_id: session_id.to_string(),
            branch: branch.to_string(),
        },
        EngineError::BranchAlreadyExists { .. } => HarnessError::BranchAlreadyExists {
            scope: scope.to_string(),
            session_id: session_id.to_string(),
            branch: branch.to_string(),
        },
        other => HarnessError::Engine(other),
    }
}

fn validate_cursor_against_branch(
    snap: &ReadSnapshot,
    head: &BranchHead,
    session_id: &str,
    branch: &str,
    cur: &ContextCursor,
) -> Result<Option<String>> {
    if cur.session_id != session_id {
        return Ok(Some(format!(
            "session_id mismatch: cursor='{}', target='{session_id}'",
            cur.session_id
        )));
    }
    if cur.branch != branch {
        return Ok(Some(format!(
            "branch switched: cursor='{}', target='{branch}'",
            cur.branch
        )));
    }
    if cur.epoch_id != head.epoch_id {
        return Ok(Some(format!(
            "epoch_id changed (compaction or rewrite): cursor={}, current={}",
            cur.epoch_id, head.epoch_id
        )));
    }
    if cur.total_steps > head.step_count {
        return Ok(Some(format!(
            "cursor step count {} ahead of branch {}",
            cur.total_steps, head.step_count
        )));
    }

    if cur.total_steps == 0 {
        if cur.chain_digest != ZERO_DIGEST || cur.certified_ordinal != 0 {
            return Ok(Some(
                "empty cursor carries non-zero digest or ordinal".to_string(),
            ));
        }
        return Ok(None);
    }

    // Verify ancestor digest anchor in O(log N) via single 64-byte point lookup (NO prefix scan!).
    if head
        .last_ordinal
        .is_none_or(|last| cur.certified_ordinal > last)
    {
        return Ok(Some(format!(
            "cursor ordinal {} ahead of branch tip {:?}",
            cur.certified_ordinal, head.last_ordinal
        )));
    }
    let Some(raw_anchor) = snap.get(&digest_key(cur.certified_ordinal))? else {
        return Ok(Some(format!(
            "cursor anchor ordinal {} no longer exists on branch",
            cur.certified_ordinal
        )));
    };
    let (stored_chain, _) = decode_digest_entry(&raw_anchor)?;
    if stored_chain != cur.chain_digest {
        return Ok(Some(
            "cursor chain_digest does not match durable branch anchor".to_string(),
        ));
    }
    Ok(None)
}

fn verify_step_against_chain(
    step: &StepNode,
    prev_content_hash: &[u8; 32],
    prev_chain_digest: &[u8; 32],
) -> Result<()> {
    let expected_content = recompute_step_node_content_hash(step, prev_content_hash);
    if expected_content != step.content_hash {
        return Err(HarnessError::ChainIntegrityViolation(format!(
            "step '{}' (ordinal {}) content_hash mismatch: expected {}, stored {}",
            step.step_id,
            step.ordinal,
            hex::encode(expected_content),
            hex::encode(step.content_hash)
        )));
    }
    let expected_chain = compute_chain_digest(prev_chain_digest, &expected_content);
    if expected_chain != step.chain_digest {
        return Err(HarnessError::ChainIntegrityViolation(format!(
            "step '{}' (ordinal {}) chain_digest mismatch: expected {}, stored {}",
            step.step_id,
            step.ordinal,
            hex::encode(expected_chain),
            hex::encode(step.chain_digest)
        )));
    }
    Ok(())
}

fn full_verified_context_rebuild(
    snap: &ReadSnapshot,
    head: &BranchHead,
    fresh_cursor: ContextCursor,
    reason: String,
) -> Result<CertifiedContextDelta> {
    let rows = snap.scan_prefix(PREFIX_STEP)?;
    let steps_scanned = rows.len() as u64;
    let mut steps = Vec::with_capacity(rows.len());
    let mut prev_content = ZERO_DIGEST;
    let mut running_chain = ZERO_DIGEST;
    for (_, raw) in rows {
        let step: StepNode = decode_json(&raw, "step")?;
        verify_step_against_chain(&step, &prev_content, &running_chain)?;
        prev_content = step.content_hash;
        running_chain = step.chain_digest;
        steps.push(step);
    }
    if running_chain != head.chain_digest {
        return Err(HarnessError::ChainIntegrityViolation(format!(
            "full rebuild chain tip {} does not match branch head {}",
            hex::encode(running_chain),
            hex::encode(head.chain_digest)
        )));
    }

    Ok(CertifiedContextDelta {
        steps,
        cursor: fresh_cursor,
        full_rebuild: true,
        steps_scanned,
        invalidation_reason: Some(reason),
    })
}

enum ThreeWayAction {
    KeepDst,
    ApplySrc,
    Conflict { apply_src: bool },
}

fn resolve_3way_bytes(
    base: &Option<Vec<u8>>,
    src: &Option<Vec<u8>>,
    dst: &Option<Vec<u8>>,
    policy: ConflictPolicy,
) -> ThreeWayAction {
    if src == base {
        return ThreeWayAction::KeepDst;
    }
    if dst == base {
        return ThreeWayAction::ApplySrc;
    }
    // Both src and dst changed away from base to different values!
    let apply_src = matches!(policy, ConflictPolicy::SourceWins);
    ThreeWayAction::Conflict { apply_src }
}
