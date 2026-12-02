//! Native content-addressed cloud object-storage synchronization protocol
//! (`push_cloud`, `hydrate_from_cloud`, `pull_branch_from_cloud`).
//!
//! ## Responsibility
//! Breaks the single-machine ceiling of [`TofuEngine`] by replicating immutable
//! BLAKE3 content-addressed `BlockEnvelope`s and CAS-fenced store manifests to
//! any [`ObjectStore`] (AWS S3, Cloudflare R2, MinIO, Aliyun OSS, NFS/EFS
//! [`crate::object_store::LocalObjectStore`], or [`crate::object_store::MemoryObjectStore`]).
//!
//! ## Remote Key Layout
//! ```text
//! blocks/<xx>/<64-hex>.blk   — Immutable content-addressed sealed BlockEnvelopes
//!                              (uploaded ONCE ever across all pods and branches;
//!                              end-to-end AES-256-GCM ciphertext preserved!)
//! manifests/latest.json      — CAS-fenced CloudSyncManifest with BLAKE3 integrity
//!                              checksum and monotonic `manifest_generation`
//! ```
//!
//! ## Crash-Safety, Security & Multi-Pod Invariants
//! - **Upload-before-publish**: every reachable block is uploaded via
//!   `head_object` + `put_object_if_absent` BEFORE `manifests/latest.json` is
//!   updated. Crashing mid-push leaves the previous remote manifest 100% intact,
//!   and retrying is fully idempotent.
//! - **Split-brain prevention**: `manifests/latest.json` is published strictly
//!   via [`ObjectStore::put_manifest_cas`] AND verified against the local cloud
//!   sync watermark (`CLOUD_SYNC_STATE.json`). Any concurrent or stale writer
//!   fails closed with [`EngineError::Conflict`].
//! - **End-to-end cryptographic verification**: every downloaded block passes
//!   CRC32C, optional AES-256-GCM AEAD authentication, bounded Zstd
//!   decompression, AND `BLAKE3(plaintext) == BlockId` BEFORE being written to
//!   local storage.
//! - **Single-branch cold-start hydration**: [`HydrationFilter::SingleBranch`]
//!   downloads ONLY the COW B+Tree blocks reachable from that single branch's
//!   root, skipping all unrelated sibling branches in S3.

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::blob;
use crate::block::{BlockId, BlockStore};
use crate::control::{write_control_state, ControlState};
use crate::cow_btree;
use crate::crypto::EncryptionKey;
use crate::engine::{
    BranchDirectoryManifest, BranchInfo, EngineConfig, RegisteredBlob, SegmentManifest,
    SnapshotDirectoryManifest, SnapshotPinInfo, TofuEngine, MAIN_BRANCH,
};
use crate::error::{EngineError, Result};
use crate::object_store::{normalize_etag, ObjectStore};
use crate::scope::{validate_identifier, Scope};
use crate::vfs::{read_file_all, write_file_atomic, RealVfs, Vfs};
use crate::wal::Wal;

/// Format version of [`CloudSyncManifest`].
pub const CLOUD_MANIFEST_FORMAT_VERSION: u32 = 1;
/// Canonical remote key for the CAS-fenced cloud sync manifest.
pub const CLOUD_MANIFEST_KEY: &str = "manifests/latest.json";

const CLOUD_MANIFEST_HASH_DOMAIN: &[u8] = b"tofu-engine:cloud-manifest:v1\0";
const CLOUD_WATERMARK_FILE_NAME: &str = "CLOUD_SYNC_STATE.json";

/// Returns the canonical content-addressed cloud key `blocks/<xx>/<hex>.blk`.
pub fn cloud_block_key(id: &BlockId) -> String {
    format!("blocks/{}/{}.blk", id.bucket_hex(), id.to_hex())
}

/// Branch metadata recorded inside [`CloudSyncManifest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BranchSummary {
    pub scope: Scope,
    pub name: String,
    pub generation: u64,
    pub root_block_id: Option<BlockId>,
    pub parent_branch: Option<String>,
    pub base_root_block_id: Option<BlockId>,
    pub created_seq: u64,
    pub updated_seq: u64,
}

impl From<&BranchInfo> for BranchSummary {
    fn from(info: &BranchInfo) -> Self {
        Self {
            scope: info.scope.clone(),
            name: info.name.clone(),
            generation: info.generation,
            root_block_id: info.root_block_id,
            parent_branch: info.parent_branch.clone(),
            base_root_block_id: info.base_root_block_id,
            created_seq: info.created_seq,
            updated_seq: info.updated_seq,
        }
    }
}

impl From<BranchSummary> for BranchInfo {
    fn from(s: BranchSummary) -> Self {
        Self {
            scope: s.scope,
            name: s.name,
            generation: s.generation,
            root_block_id: s.root_block_id,
            parent_branch: s.parent_branch,
            base_root_block_id: s.base_root_block_id,
            created_seq: s.created_seq,
            updated_seq: s.updated_seq,
        }
    }
}

/// Point-in-time snapshot pin metadata recorded inside [`CloudSyncManifest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SnapshotPinSummary {
    pub scope: Scope,
    pub pin_id: String,
    pub source_branch: String,
    pub root_block_id: Option<BlockId>,
    pub created_seq: u64,
}

impl From<&SnapshotPinInfo> for SnapshotPinSummary {
    fn from(info: &SnapshotPinInfo) -> Self {
        Self {
            scope: info.scope.clone(),
            pin_id: info.pin_id.clone(),
            source_branch: info.source_branch.clone(),
            root_block_id: info.root_block_id,
            created_seq: info.created_seq,
        }
    }
}

impl From<SnapshotPinSummary> for SnapshotPinInfo {
    fn from(s: SnapshotPinSummary) -> Self {
        Self {
            scope: s.scope,
            pin_id: s.pin_id,
            source_branch: s.source_branch,
            root_block_id: s.root_block_id,
            created_seq: s.created_seq,
        }
    }
}

/// Chunked blob registration metadata recorded inside [`CloudSyncManifest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BlobSummary {
    pub scope: Scope,
    pub blob_id: BlockId,
    pub total_bytes: u64,
    pub sha256: [u8; 32],
}

impl From<&RegisteredBlob> for BlobSummary {
    fn from(rec: &RegisteredBlob) -> Self {
        Self {
            scope: rec.scope.clone(),
            blob_id: rec.blob_id,
            total_bytes: rec.total_bytes,
            sha256: rec.sha256,
        }
    }
}

impl From<BlobSummary> for RegisteredBlob {
    fn from(s: BlobSummary) -> Self {
        Self {
            scope: s.scope,
            blob_id: s.blob_id,
            total_bytes: s.total_bytes,
            sha256: s.sha256,
        }
    }
}

/// Authoritative CAS-fenced manifest published at `manifests/latest.json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CloudSyncManifest {
    pub format_version: u32,
    pub store_uuid: Uuid,
    pub manifest_generation: u64,
    pub control_generation: u64,
    pub durable_sequence: u64,
    pub encrypted: bool,
    #[serde(default)]
    pub key_fingerprint: Option<[u8; 8]>,
    pub branches: Vec<BranchSummary>,
    pub snapshot_pins: Vec<SnapshotPinSummary>,
    #[serde(default)]
    pub blobs: Vec<BlobSummary>,
    pub root_block_id: Option<BlockId>,
    pub branch_directory_block_id: Option<BlockId>,
    pub snapshot_directory_block_id: Option<BlockId>,
    pub manifest_checksum_blake3: [u8; 32],
}

impl CloudSyncManifest {
    /// Computes the canonical BLAKE3 checksum of this manifest (with
    /// `manifest_checksum_blake3` zeroed).
    pub fn compute_checksum(&self) -> Result<[u8; 32]> {
        let mut copy = self.clone();
        copy.manifest_checksum_blake3 = [0u8; 32];
        let body = serde_json::to_vec(&copy).map_err(|e| {
            EngineError::InvalidArgument(format!("failed to serialize CloudSyncManifest: {e}"))
        })?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(CLOUD_MANIFEST_HASH_DOMAIN);
        hasher.update(&body);
        Ok(*hasher.finalize().as_bytes())
    }

    /// Populates [`Self::manifest_checksum_blake3`] and returns canonical JSON bytes.
    pub fn seal_and_encode(&mut self) -> Result<Vec<u8>> {
        self.manifest_checksum_blake3 = self.compute_checksum()?;
        serde_json::to_vec_pretty(self).map_err(|e| {
            EngineError::InvalidArgument(format!("failed to encode CloudSyncManifest: {e}"))
        })
    }

    /// Parses and cryptographically verifies a downloaded manifest payload.
    pub fn decode_and_verify(bytes: &[u8]) -> Result<Self> {
        let manifest: Self = serde_json::from_slice(bytes).map_err(|e| {
            EngineError::Corruption(format!("corrupt cloud manifest JSON: {e}"))
        })?;
        if manifest.format_version != CLOUD_MANIFEST_FORMAT_VERSION {
            return Err(EngineError::Corruption(format!(
                "unsupported cloud manifest format_version {}",
                manifest.format_version
            )));
        }
        if manifest.manifest_generation == 0 {
            return Err(EngineError::Corruption(
                "cloud manifest_generation must be >= 1".into(),
            ));
        }
        let expected = manifest.compute_checksum()?;
        if expected != manifest.manifest_checksum_blake3 {
            return Err(EngineError::Corruption(
                "cloud manifest BLAKE3 checksum mismatch".into(),
            ));
        }
        for b in &manifest.branches {
            b.scope.validate()?;
            validate_identifier("branch name", &b.name)?;
        }
        for p in &manifest.snapshot_pins {
            p.scope.validate()?;
            validate_identifier("snapshot pin id", &p.pin_id)?;
        }
        for bl in &manifest.blobs {
            bl.scope.validate()?;
        }
        Ok(manifest)
    }
}

/// Filter controlling which data [`TofuEngine::hydrate_from_cloud`] downloads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HydrationFilter {
    /// Download every branch, snapshot pin, and registered blob in the store.
    FullStore,
    /// **Single-Branch Cold-Start Pod Hydration**: download ONLY the COW B+Tree
    /// blocks reachable from `(scope, branch_name)` — ignoring all unrelated
    /// sibling branches on object storage!
    SingleBranch { scope: Scope, branch_name: String },
}

/// Telemetry report returned by [`TofuEngine::push_cloud`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CloudPushReport {
    pub manifest_generation: u64,
    pub blocks_uploaded: u64,
    pub blocks_skipped_dedup: u64,
    pub bytes_uploaded: u64,
    pub total_reachable_blocks: u64,
}

/// Telemetry report returned by [`TofuEngine::hydrate_from_cloud`] and
/// [`TofuEngine::pull_branch_from_cloud`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CloudPullReport {
    pub manifest_generation: u64,
    pub blocks_downloaded: u64,
    pub blocks_skipped_local: u64,
    pub bytes_downloaded: u64,
    pub branches_hydrated: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LocalCloudWatermark {
    store_uuid: Uuid,
    manifest_generation: u64,
    remote_etag: String,
    #[serde(default)]
    partial_hydration: bool,
}

fn load_watermark(vfs: &dyn Vfs, data_dir: &Path) -> Result<Option<LocalCloudWatermark>> {
    let path = data_dir.join(CLOUD_WATERMARK_FILE_NAME);
    let bytes = match read_file_all(vfs, &path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let wm: LocalCloudWatermark = serde_json::from_slice(&bytes).map_err(|e| {
        EngineError::Corruption(format!("corrupt local cloud sync watermark: {e}"))
    })?;
    Ok(Some(wm))
}

fn save_watermark(vfs: &dyn Vfs, data_dir: &Path, wm: &LocalCloudWatermark) -> Result<()> {
    let path = data_dir.join(CLOUD_WATERMARK_FILE_NAME);
    let bytes = serde_json::to_vec_pretty(wm).map_err(|e| {
        EngineError::InvalidArgument(format!("serialize cloud sync watermark failed: {e}"))
    })?;
    write_file_atomic(vfs, &path, &bytes)?;
    Ok(())
}

fn validate_cloud_encryption(
    encrypted: bool,
    key_fingerprint: Option<[u8; 8]>,
    key: Option<&EncryptionKey>,
) -> Result<()> {
    match (encrypted, key) {
        (false, None) => Ok(()),
        (true, None) => Err(EngineError::EncryptionKeyRequired),
        (false, Some(_)) => Err(EngineError::StoreNotEncrypted),
        (true, Some(k)) => {
            if let Some(expected_fp) = key_fingerprint {
                if expected_fp != k.fingerprint() {
                    return Err(EngineError::EncryptionKeyMismatch);
                }
            }
            Ok(())
        }
    }
}

#[derive(Default)]
struct DownloadStats {
    blocks_downloaded: u64,
    blocks_skipped_local: u64,
    bytes_downloaded: u64,
}

fn download_verified_block(
    store: &dyn ObjectStore,
    block_store: &BlockStore,
    id: &BlockId,
    visited: &mut HashSet<BlockId>,
    staged: &mut Vec<(BlockId, Vec<u8>)>,
    stats: &mut DownloadStats,
) -> Result<Vec<u8>> {
    if !visited.insert(*id) {
        return block_store.get_block(id);
    }
    if block_store.is_persisted(id)? {
        stats.blocks_skipped_local += 1;
        return block_store.get_block(id);
    }
    let key = cloud_block_key(id);
    let envelope = store
        .get_object(&key)?
        .ok_or_else(|| EngineError::BlockNotFound(id.to_hex()))?;
    let plaintext = block_store.verify_and_cache_envelope(id, &envelope)?;
    stats.blocks_downloaded += 1;
    stats.bytes_downloaded += envelope.len() as u64;
    staged.push((*id, envelope));
    Ok(plaintext)
}

fn download_tree_blocks(
    store: &dyn ObjectStore,
    block_store: &BlockStore,
    root: Option<BlockId>,
    visited: &mut HashSet<BlockId>,
    staged: &mut Vec<(BlockId, Vec<u8>)>,
    stats: &mut DownloadStats,
) -> Result<()> {
    let Some(root_id) = root else {
        return Ok(());
    };
    let mut queue = VecDeque::new();
    queue.push_back(root_id);

    while let Some(id) = queue.pop_front() {
        if !visited.insert(id) {
            continue;
        }
        let plaintext = if block_store.is_persisted(&id)? {
            stats.blocks_skipped_local += 1;
            block_store.get_block(&id)?
        } else {
            let key = cloud_block_key(&id);
            let envelope = store
                .get_object(&key)?
                .ok_or_else(|| EngineError::BlockNotFound(id.to_hex()))?;
            let pt = block_store.verify_and_cache_envelope(&id, &envelope)?;
            stats.blocks_downloaded += 1;
            stats.bytes_downloaded += envelope.len() as u64;
            staged.push((id, envelope));
            pt
        };

        for child in cow_btree::extract_child_block_ids(&plaintext)? {
            if !visited.contains(&child) {
                queue.push_back(child);
            }
        }
    }
    Ok(())
}

/// Computes blocks already known to exist remotely by traversing `remote`'s
/// roots locally (best-effort, zero network round trips).
fn collect_known_remote_blocks_locally(
    block_store: &BlockStore,
    remote: &CloudSyncManifest,
) -> HashSet<BlockId> {
    let mut known = HashSet::new();
    if let Some(id) = remote.branch_directory_block_id {
        known.insert(id);
    }
    if let Some(id) = remote.snapshot_directory_block_id {
        known.insert(id);
    }
    if let Some(id) = remote.root_block_id {
        let _ = cow_btree::collect_reachable_blocks(block_store, Some(id), &mut known);
    }
    for b in &remote.branches {
        if let Some(r) = b.root_block_id {
            let _ = cow_btree::collect_reachable_blocks(block_store, Some(r), &mut known);
        }
        if let Some(base) = b.base_root_block_id {
            let _ = cow_btree::collect_reachable_blocks(block_store, Some(base), &mut known);
        }
    }
    for p in &remote.snapshot_pins {
        if let Some(r) = p.root_block_id {
            let _ = cow_btree::collect_reachable_blocks(block_store, Some(r), &mut known);
        }
    }
    for bl in &remote.blobs {
        let _ = blob::collect_blob_blocks(block_store, &bl.blob_id, &mut known);
    }
    known
}

impl TofuEngine {
    /// Incrementally pushes all committed, reachable content-addressed blocks
    /// and a CAS-fenced [`CloudSyncManifest`] to `store`.
    ///
    /// - Runs `checkpoint()` first so every committed block is materialized & reachable.
    /// - Uploads **ONLY blocks not yet present remotely** (zero-RTT skip for blocks
    ///   already in the prior remote manifest + `head_object` + `put_object_if_absent`).
    /// - Preserves at-rest AES-256-GCM ciphertext end-to-end when the store is encrypted.
    /// - Atomically publishes `manifests/latest.json` via [`ObjectStore::put_manifest_cas`],
    ///   rejecting stale/split-brain writers with [`EngineError::Conflict`].
    pub fn push_cloud(&self, store: &dyn ObjectStore) -> Result<CloudPushReport> {
        let mut writer = self.core.writer.lock();

        // 1. Checkpoint so CONTROL + directory manifests + blocks are fully materialized.
        self.core.checkpoint_locked(&mut writer)?;

        // 2. Collect all logically reachable blocks (branches, base roots, snapshot pins,
        //    blobs, and branch/snapshot directory manifests — excluding local-only segment manifest).
        let mut reachable = self.core.collect_reachable_blocks_locked(&writer, false)?;
        if let Some(seg_id) = writer.control.active_segments_manifest_id {
            reachable.remove(&seg_id);
        }

        let local_control = writer.control.clone();
        let (branches, snapshot_pins, blobs) = {
            let st = self.core.state.read();
            let branches: Vec<BranchSummary> =
                st.branches.values().map(BranchSummary::from).collect();
            let snapshot_pins: Vec<SnapshotPinSummary> = st
                .snapshot_pins
                .values()
                .map(SnapshotPinSummary::from)
                .collect();
            let blobs: Vec<BlobSummary> = st.blobs.values().map(BlobSummary::from).collect();
            (branches, snapshot_pins, blobs)
        };

        // 3. Fetch current remote manifest + ETag and verify monotonic CAS watermark.
        let local_wm = load_watermark(self.core.vfs.as_ref(), &self.core.data_dir)?;
        let remote_opt = store.get_object_with_etag(CLOUD_MANIFEST_KEY)?;

        let (expected_etag, next_manifest_gen, known_remote_blocks) = match remote_opt {
            None => (None, 1u64, HashSet::new()),
            Some((remote_bytes, remote_etag)) => {
                let remote_manifest = CloudSyncManifest::decode_and_verify(&remote_bytes)?;
                if remote_manifest.store_uuid != local_control.store_uuid {
                    return Err(EngineError::Conflict(format!(
                        "remote cloud manifest store_uuid {} != local store_uuid {}",
                        remote_manifest.store_uuid, local_control.store_uuid
                    )));
                }
                if local_wm.as_ref().is_some_and(|w| w.partial_hydration) {
                    return Err(EngineError::Conflict(
                        "cannot overwrite full cloud manifest from a single-branch hydrated pod"
                            .into(),
                    ));
                }
                if let Some(ref wm) = local_wm {
                    if wm.store_uuid == local_control.store_uuid
                        && (wm.manifest_generation != remote_manifest.manifest_generation
                            || normalize_etag(&wm.remote_etag) != normalize_etag(&remote_etag))
                    {
                        return Err(EngineError::Conflict(format!(
                            "remote cloud manifest drifted from local watermark gen {} (etag {}) to gen {} (etag {}); split-brain overwrite rejected",
                            wm.manifest_generation,
                            wm.remote_etag,
                            remote_manifest.manifest_generation,
                            remote_etag
                        )));
                    }
                } else if local_control.durable_sequence < remote_manifest.durable_sequence {
                    return Err(EngineError::Conflict(format!(
                        "local durable_sequence {} is behind remote durable_sequence {}",
                        local_control.durable_sequence, remote_manifest.durable_sequence
                    )));
                }

                let known =
                    collect_known_remote_blocks_locally(&self.core.block_store, &remote_manifest);
                (
                    Some(remote_etag),
                    remote_manifest.manifest_generation + 1,
                    known,
                )
            }
        };

        // 4. Upload ONLY missing immutable blocks in deterministic order BEFORE manifest publish.
        let mut sorted_ids: Vec<BlockId> = reachable.into_iter().collect();
        sorted_ids.sort();
        let total_reachable_blocks = sorted_ids.len() as u64;

        let mut blocks_uploaded = 0u64;
        let mut blocks_skipped_dedup = 0u64;
        let mut bytes_uploaded = 0u64;

        for id in &sorted_ids {
            if known_remote_blocks.contains(id) {
                blocks_skipped_dedup += 1;
                continue;
            }
            let key = cloud_block_key(id);
            if store.head_object(&key)? {
                blocks_skipped_dedup += 1;
                continue;
            }
            let envelope = self.core.block_store.get_block_envelope(id)?;
            if store.put_object_if_absent(&key, &envelope)? {
                blocks_uploaded += 1;
                bytes_uploaded += envelope.len() as u64;
            } else {
                blocks_skipped_dedup += 1;
            }
        }

        // 5. Atomically publish CAS-fenced `manifests/latest.json` (split-brain safe!).
        let mut next_manifest = CloudSyncManifest {
            format_version: CLOUD_MANIFEST_FORMAT_VERSION,
            store_uuid: local_control.store_uuid,
            manifest_generation: next_manifest_gen,
            control_generation: local_control.generation,
            durable_sequence: local_control.durable_sequence,
            encrypted: local_control.encrypted,
            key_fingerprint: local_control.key_fingerprint,
            branches,
            snapshot_pins,
            blobs,
            root_block_id: local_control.root_block_id,
            branch_directory_block_id: local_control.branch_directory_block_id,
            snapshot_directory_block_id: local_control.snapshot_directory_block_id,
            manifest_checksum_blake3: [0u8; 32],
        };
        let manifest_bytes = next_manifest.seal_and_encode()?;
        let new_etag =
            store.put_manifest_cas(CLOUD_MANIFEST_KEY, expected_etag.as_deref(), &manifest_bytes)?;

        // 6. Persist local watermark so subsequent pushes detect remote drift immediately.
        let wm = LocalCloudWatermark {
            store_uuid: local_control.store_uuid,
            manifest_generation: next_manifest_gen,
            remote_etag: new_etag,
            partial_hydration: false,
        };
        save_watermark(self.core.vfs.as_ref(), &self.core.data_dir, &wm)?;

        Ok(CloudPushReport {
            manifest_generation: next_manifest_gen,
            blocks_uploaded,
            blocks_skipped_dedup,
            bytes_uploaded,
            total_reachable_blocks,
        })
    }

    /// Hydrates a brand-new local [`TofuEngine`] at `local_dir` from `store`
    /// using [`RealVfs`].
    ///
    /// - [`HydrationFilter::FullStore`] downloads all branches, snapshot pins, and blobs.
    /// - [`HydrationFilter::SingleBranch`] performs **Single-Branch Cold-Start Pod
    ///   Hydration**, downloading ONLY the blocks reachable from that single branch's
    ///   COW root (skipping all sibling branches on S3!).
    /// - Every downloaded block's BLAKE3 content hash (and AEAD tag if encrypted)
    ///   is verified before being written locally.
    pub fn hydrate_from_cloud(
        local_dir: impl AsRef<Path>,
        store: &dyn ObjectStore,
        config: EngineConfig,
        filter: HydrationFilter,
    ) -> Result<(Self, CloudPullReport)> {
        Self::hydrate_from_cloud_with_vfs(
            local_dir.as_ref(),
            Arc::new(RealVfs::new()),
            store,
            config,
            filter,
        )
    }

    /// VFS-parameterized cloud hydration (supports [`crate::vfs::DeterministicVfs`] testing).
    pub fn hydrate_from_cloud_with_vfs(
        local_dir: &Path,
        vfs: Arc<dyn Vfs>,
        store: &dyn ObjectStore,
        config: EngineConfig,
        filter: HydrationFilter,
    ) -> Result<(Self, CloudPullReport)> {
        if vfs.exists(local_dir)? && !vfs.read_dir(local_dir)?.is_empty() {
            return Err(EngineError::BackupError(format!(
                "cloud hydration target directory is not empty: {}",
                local_dir.display()
            )));
        }

        // 1. Fetch and cryptographically verify remote manifest.
        let (manifest_bytes, remote_etag) = store
            .get_object_with_etag(CLOUD_MANIFEST_KEY)?
            .ok_or_else(|| {
                EngineError::ObjectStore(format!(
                    "remote cloud manifest '{CLOUD_MANIFEST_KEY}' not found"
                ))
            })?;
        let manifest = CloudSyncManifest::decode_and_verify(&manifest_bytes)?;
        validate_cloud_encryption(
            manifest.encrypted,
            manifest.key_fingerprint,
            config.encryption_key.as_ref(),
        )?;

        // Validate SingleBranch filter before creating local directories.
        if let HydrationFilter::SingleBranch {
            ref scope,
            ref branch_name,
        } = filter
        {
            scope.validate()?;
            validate_identifier("branch name", branch_name)?;
        }

        // 2. Initialize local directory and BlockStore.
        vfs.create_dir_all(local_dir)?;
        vfs.sync_directory(local_dir)?;
        let block_store = BlockStore::open(
            Arc::clone(&vfs),
            local_dir,
            config.encryption_key.clone(),
            config.block_cache_bytes,
            Some(&[]),
        )?;

        let mut visited: HashSet<BlockId> = HashSet::new();
        let mut staged_envelopes: Vec<(BlockId, Vec<u8>)> = Vec::new();
        let mut stats = DownloadStats::default();

        let (hydrated_branches, hydrated_pins, hydrated_blobs, partial_hydration): (
            Vec<BranchInfo>,
            Vec<SnapshotPinInfo>,
            Vec<RegisteredBlob>,
            bool,
        ) = match filter {
            HydrationFilter::FullStore => {
                let mut branches = Vec::with_capacity(manifest.branches.len());
                for b in manifest.branches {
                    download_tree_blocks(
                        store,
                        &block_store,
                        b.root_block_id,
                        &mut visited,
                        &mut staged_envelopes,
                        &mut stats,
                    )?;
                    if b.base_root_block_id != b.root_block_id {
                        download_tree_blocks(
                            store,
                            &block_store,
                            b.base_root_block_id,
                            &mut visited,
                            &mut staged_envelopes,
                            &mut stats,
                        )?;
                    }
                    branches.push(BranchInfo::from(b));
                }

                let mut pins = Vec::with_capacity(manifest.snapshot_pins.len());
                for p in manifest.snapshot_pins {
                    download_tree_blocks(
                        store,
                        &block_store,
                        p.root_block_id,
                        &mut visited,
                        &mut staged_envelopes,
                        &mut stats,
                    )?;
                    pins.push(SnapshotPinInfo::from(p));
                }

                let mut blobs = Vec::with_capacity(manifest.blobs.len());
                for bl in manifest.blobs {
                    let _ = download_verified_block(
                        store,
                        &block_store,
                        &bl.blob_id,
                        &mut visited,
                        &mut staged_envelopes,
                        &mut stats,
                    )?;
                    let bref = blob::get_blob_ref(&block_store, &bl.blob_id)?;
                    for chunk_id in &bref.chunk_ids {
                        let _ = download_verified_block(
                            store,
                            &block_store,
                            chunk_id,
                            &mut visited,
                            &mut staged_envelopes,
                            &mut stats,
                        )?;
                    }
                    blobs.push(RegisteredBlob::from(bl));
                }

                (branches, pins, blobs, false)
            }
            HydrationFilter::SingleBranch { scope, branch_name } => {
                let found = manifest
                    .branches
                    .into_iter()
                    .find(|b| b.scope == scope && b.name == branch_name);

                let branch_info = match found {
                    Some(summary) => {
                        download_tree_blocks(
                            store,
                            &block_store,
                            summary.root_block_id,
                            &mut visited,
                            &mut staged_envelopes,
                            &mut stats,
                        )?;
                        let mut info = BranchInfo::from(summary);
                        // Re-anchor base_root_block_id to the hydrated root so local
                        // verify_offline & GC never traverse un-hydrated sibling/parent blocks.
                        info.base_root_block_id = info.root_block_id;
                        info
                    }
                    None if branch_name == MAIN_BRANCH => BranchInfo {
                        scope,
                        name: MAIN_BRANCH.to_string(),
                        generation: 0,
                        root_block_id: None,
                        parent_branch: None,
                        base_root_block_id: None,
                        created_seq: 0,
                        updated_seq: 0,
                    },
                    None => {
                        return Err(EngineError::BranchNotFound {
                            scope: scope.to_string(),
                            branch: branch_name,
                        });
                    }
                };

                (vec![branch_info], Vec::new(), Vec::new(), true)
            }
        };

        // Pack all downloaded, cryptographically verified envelopes into ONE immutable
        // `.pseg` segment (1 single sync_data barrier instead of 2*N per-block fsyncs!).
        let _ = block_store.import_verified_envelopes_as_segment(&staged_envelopes)?;

        let branches_hydrated = hydrated_branches.len() as u64;
        let root_block_id = hydrated_branches
            .iter()
            .find(|b| b.name == MAIN_BRANCH)
            .and_then(|b| b.root_block_id);

        // 3. Persist local directory & segment manifest blocks.
        let branch_dir_bytes = serde_json::to_vec(&BranchDirectoryManifest {
            branches: hydrated_branches,
        })
        .map_err(|e| EngineError::InvalidArgument(format!("serialize branch directory: {e}")))?;
        let snap_dir_bytes = serde_json::to_vec(&SnapshotDirectoryManifest {
            pins: hydrated_pins,
            blobs: hydrated_blobs,
        })
        .map_err(|e| EngineError::InvalidArgument(format!("serialize snapshot directory: {e}")))?;
        let seg_manifest_bytes = serde_json::to_vec(&SegmentManifest {
            segments: block_store.active_segment_names(),
            summaries: block_store.active_segment_summaries(),
        })
        .map_err(|e| EngineError::InvalidArgument(format!("serialize segment manifest: {e}")))?;

        let manifest_ids =
            block_store.put_blocks_batch(&[branch_dir_bytes, snap_dir_bytes, seg_manifest_bytes])?;

        // 4. Create clean fresh WAL anchored at `manifest.durable_sequence` and write CONTROL.
        let _wal = Wal::create_fresh(
            vfs.as_ref(),
            local_dir,
            1,
            manifest.durable_sequence,
            [0u8; 32],
            config.durability,
            config.encryption_key.clone(),
        )?;

        let control = ControlState {
            generation: manifest.control_generation.max(1),
            durable_sequence: manifest.durable_sequence,
            checkpoint_sequence: manifest.durable_sequence,
            store_uuid: manifest.store_uuid,
            wal_generation: 1,
            wal_anchor_hash: [0u8; 32],
            root_block_id,
            branch_directory_block_id: Some(manifest_ids[0]),
            snapshot_directory_block_id: Some(manifest_ids[1]),
            active_segments_manifest_id: Some(manifest_ids[2]),
            encrypted: manifest.encrypted,
            key_fingerprint: config.encryption_key.as_ref().map(EncryptionKey::fingerprint),
        };
        write_control_state(vfs.as_ref(), local_dir, &control)?;

        // 5. Record local cloud sync watermark for split-brain protection.
        let wm = LocalCloudWatermark {
            store_uuid: manifest.store_uuid,
            manifest_generation: manifest.manifest_generation,
            remote_etag,
            partial_hydration,
        };
        save_watermark(vfs.as_ref(), local_dir, &wm)?;
        drop(block_store);

        // 6. Open the ready-to-serve local TofuEngine!
        let engine = TofuEngine::open_with_vfs(local_dir, vfs, config)?;
        Ok((
            engine,
            CloudPullReport {
                manifest_generation: manifest.manifest_generation,
                blocks_downloaded: stats.blocks_downloaded,
                blocks_skipped_local: stats.blocks_skipped_local,
                bytes_downloaded: stats.bytes_downloaded,
                branches_hydrated,
            },
        ))
    }

    /// Pulls a remote branch's missing content-addressed blocks from `store`
    /// into this already-open [`TofuEngine`] and mounts or updates it locally as
    /// `local_branch_name` (preserving its 3-way merge base for cross-pod
    /// [`TofuEngine::merge_branch`] workflows!).
    pub fn pull_branch_from_cloud(
        &self,
        store: &dyn ObjectStore,
        scope: Scope,
        remote_branch: &str,
        local_branch_name: &str,
    ) -> Result<CloudPullReport> {
        scope.validate()?;
        validate_identifier("remote branch name", remote_branch)?;
        validate_identifier("local branch name", local_branch_name)?;

        // 1. Fetch & verify remote manifest.
        let (manifest_bytes, _etag) = store
            .get_object_with_etag(CLOUD_MANIFEST_KEY)?
            .ok_or_else(|| {
                EngineError::ObjectStore(format!(
                    "remote cloud manifest '{CLOUD_MANIFEST_KEY}' not found"
                ))
            })?;
        let manifest = CloudSyncManifest::decode_and_verify(&manifest_bytes)?;

        // Validate encryption compatibility with this open engine.
        {
            let w = self.core.writer.lock();
            validate_cloud_encryption(
                manifest.encrypted,
                manifest.key_fingerprint,
                w.encryption_key.as_ref(),
            )?;
        }

        // 2. Locate requested branch in remote manifest.
        let remote_summary = manifest
            .branches
            .into_iter()
            .find(|b| b.scope == scope && b.name == remote_branch);
        let remote_info = match remote_summary {
            Some(s) => BranchInfo::from(s),
            None if remote_branch == MAIN_BRANCH => BranchInfo {
                scope: scope.clone(),
                name: MAIN_BRANCH.to_string(),
                generation: 0,
                root_block_id: None,
                parent_branch: None,
                base_root_block_id: None,
                created_seq: 0,
                updated_seq: 0,
            },
            None => {
                return Err(EngineError::BranchNotFound {
                    scope: scope.to_string(),
                    branch: remote_branch.to_string(),
                });
            }
        };

        // 3. Download ONLY blocks missing from local BlockStore (verifying every block!).
        //    Also pull `base_root_block_id` (if distinct) so 3-way structural merge works cleanly!
        let mut visited: HashSet<BlockId> = HashSet::new();
        let mut staged_envelopes: Vec<(BlockId, Vec<u8>)> = Vec::new();
        let mut stats = DownloadStats::default();
        download_tree_blocks(
            store,
            &self.core.block_store,
            remote_info.root_block_id,
            &mut visited,
            &mut staged_envelopes,
            &mut stats,
        )?;
        if remote_info.base_root_block_id != remote_info.root_block_id {
            download_tree_blocks(
                store,
                &self.core.block_store,
                remote_info.base_root_block_id,
                &mut visited,
                &mut staged_envelopes,
                &mut stats,
            )?;
        }
        self.core
            .block_store
            .put_verified_envelopes_batch(&staged_envelopes)?;

        // 4. Durably mount or update `local_branch_name` in local WAL & EngineState!
        let mut mounted = remote_info;
        mounted.name = local_branch_name.to_string();
        let _ = self.core.mount_cloud_branch(mounted)?;

        Ok(CloudPullReport {
            manifest_generation: manifest.manifest_generation,
            blocks_downloaded: stats.blocks_downloaded,
            blocks_skipped_local: stats.blocks_skipped_local,
            bytes_downloaded: stats.bytes_downloaded,
            branches_hydrated: 1,
        })
    }
}
