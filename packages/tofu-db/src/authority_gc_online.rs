//! Online, epoch-based physical garbage collection (docs/TOFUDB_ONLINE_GC.md).
//!
//! The daemon runs this collector on a dedicated thread. Each epoch takes a
//! frozen mark snapshot under a short authority hold, builds marks and scans
//! for suspects off-mutex, and deletes only what two consecutive marks prove
//! dead, what the relink fence shows untouched, and what the catalog still
//! confirms. Every long operation (graph traversal, directory scans, segment
//! rebuild, fsync chains) happens outside the authority mutex; holds are
//! O(in-memory capture), O(one bounded publish) or one loose-file unlink.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use uuid::Uuid;

mod subtree_cache;
use subtree_cache::{
    ActiveSubtreeRead, EpochMarks, PendingInternalNode, PendingSubtreeWrite, SubtreeCacheKey,
    SubtreeMarkStore, SUBTREE_CACHE_DIRECTORY,
};

use crate::authority::{AuthorityDatabase, OnlineGcCapture};
#[cfg(test)]
use crate::authority_gc::MAX_AUTHORITY_GC_PAYLOAD_SEGMENTS_SCANNED;
use crate::authority_gc::{
    AuthorityGarbageCollectionBudget, MIN_AUTHORITY_GC_PAYLOAD_COMPACTION_BLOCKS,
};
use crate::backup::visit_semantic_value_references_deferring_blob;
use crate::backup_gc::{is_spill_entry_name, SpillMarkSet};
use crate::blob::BlobReference;
use crate::block::{
    BlockId, BlockRemovalMetrics, BlockStore, BlockTemporaryFileCandidate, LooseRemoval,
};
use crate::engine::OnlineGcMarkSnapshot;
#[cfg(test)]
use crate::entity::visit_entity_page_graphs_once_batched;
use crate::entity::{visit_entity_page_graphs_incremental, LeafBatching};
use crate::payload_manifest::{PayloadSegmentReference, MAX_PAYLOAD_SEGMENTS};
use crate::payload_segment::{
    PayloadSegment, PayloadSegmentOrphanCandidate, MAX_SEGMENT_BLOCKS, MAX_SEGMENT_PAYLOAD_BYTES,
};
use crate::vfs::{sync_directory_barrier, FileKind, Vfs};

/// Two consecutive marks must both prove a suspect dead before deletion;
/// this floor between mark snapshots bounds how long a staged-but-
/// uncommitted write can straddle the two scans (rule S1/S4). Any ordinary
/// transaction or upload staging completes far below this interval.
pub const ONLINE_GC_MIN_EPOCH_INTERVAL: Duration = Duration::from_secs(120);
/// Idle backoff cap after an epoch that reclaimed nothing.
const ONLINE_GC_MAX_IDLE_INTERVAL: Duration = Duration::from_secs(3600);

const WORK_DIRECTORY: &str = "authority-gc/online";
const MARKS_DIRECTORY: &str = "marks";
const PREVIOUS_MARKS_DIRECTORY: &str = "marks-prev";
const SUSPECTS_DIRECTORIES: [&str; 2] = ["suspects-0", "suspects-1"];

/// Digest of a segment's dead set: its sorted block IDs absent from the sorted
/// retained ones. Two marks confirm a segment's dead blocks when their digests
/// agree; 32 bytes per segment replace the sets themselves, so confirmation
/// tracks every catalogued segment without a count.
#[cfg(test)]
fn dead_set_digest(block_ids: &[BlockId], retained_ids: &[BlockId]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tofu-db:online-gc:segment-dead-set:v1\0");
    for block_id in block_ids {
        if retained_ids.binary_search(block_id).is_err() {
            hasher.update(&block_id.0);
        }
    }
    *hasher.finalize().as_bytes()
}

/// Bitset-driven equivalent of `dead_set_digest`: computes the identical BLAKE3
/// digest directly from a packed 1-bit-per-position `live_bits` slice without
/// cloning or allocating a `retained_ids` vector.
fn dead_set_digest_from_live_bits(block_ids: &[BlockId], live_bits: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tofu-db:online-gc:segment-dead-set:v1\0");
    for (pos, block_id) in block_ids.iter().enumerate() {
        let is_live = live_bits
            .get(pos >> 3)
            .is_some_and(|byte| (byte & (1_u8 << (pos & 7))) != 0);
        if !is_live {
            hasher.update(&block_id.0);
        }
    }
    *hasher.finalize().as_bytes()
}

fn would_block(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, message)
}

fn ensure_directory(path: &Path, parent: &Path, vfs: &dyn Vfs) -> io::Result<()> {
    match vfs.metadata(path) {
        Ok(FileKind::Directory) => Ok(()),
        Ok(FileKind::File) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "online GC work path is a file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            vfs.create_dir(path)?;
            sync_directory_barrier(vfs, parent)
        }
        Err(error) => Err(error),
    }
}

/// Marks what the entity graphs of `roots` reach: every page, the blocks
/// their values name, and blob manifests with their chunks. Roots share
/// almost every page, so each page is read and marked once, by the first root
/// or pin walk that reaches it. Each walk reads its leaves, then the blob
/// manifests their values name, in one batch (docs/TOFUDB_ONLINE_GC.md,
/// "Leaves read in one batch"): a history-resident block read alone costs
/// one routing page per level. `stopped` runs before every read and every
/// insert: a read may be a network-volume round trip and an insert may flush
/// a mark run.
/// Common mark query interface implemented by both per-epoch [`EpochMarks`]
/// and standalone [`SpillMarkSet`] (used by unit specs).
pub(crate) trait MarkSetQuery {
    fn live_bits_per_segment(&self, segments: &[Vec<BlockId>]) -> io::Result<Vec<Vec<u8>>>;
    fn mark_fingerprint(&self) -> Option<[u8; 32]> {
        None
    }
}

impl MarkSetQuery for SpillMarkSet {
    fn live_bits_per_segment(&self, segments: &[Vec<BlockId>]) -> io::Result<Vec<Vec<u8>>> {
        SpillMarkSet::live_bits_per_segment(self, segments)
    }
}

impl MarkSetQuery for EpochMarks {
    fn live_bits_per_segment(&self, segments: &[Vec<BlockId>]) -> io::Result<Vec<Vec<u8>>> {
        EpochMarks::live_bits_per_segment(self, segments)
    }

    fn mark_fingerprint(&self) -> Option<[u8; 32]> {
        Some(EpochMarks::mark_fingerprint(self))
    }
}

/// Exact in-memory persistent state fingerprint captured at epoch boundaries.
/// When an authority finishes a settled epoch with zero pending confirmable
/// work and no subsequent durable state mutation changes any component of this
/// fingerprint, the next epoch skips full-tree mark-and-sweep in O(1).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SettledStateFingerprint {
    pub authority_state_root: Option<BlockId>,
    pub pinned_roots_digest: [u8; 32],
    pub history_and_wal_digest: [u8; 32],
    pub payload_manifest_block_id: Option<BlockId>,
    pub payload_manifest_fingerprint: [u8; 32],
    pub loose_block_fingerprint: u64,
}

/// Zero-overhead event wakeup signal shared between write paths (`BlockStore`
/// / `AuthorityDatabase`) and the online GC driver thread so a quiescent
/// collector sleeps with zero CPU and wakes immediately on a real write.
#[derive(Clone)]
pub(crate) struct OnlineGcStateChangeSignal {
    generation: Arc<AtomicU64>,
    quiescent: Arc<AtomicBool>,
    driver_thread: Arc<Mutex<Option<std::thread::Thread>>>,
    epoch_active: Arc<AtomicBool>,
}

impl OnlineGcStateChangeSignal {
    pub(crate) fn notify(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        if self.quiescent.load(Ordering::Acquire) && self.quiescent.swap(false, Ordering::AcqRel) {
            if let Ok(guard) = self.driver_thread.lock() {
                if let Some(driver) = guard.as_ref() {
                    driver.unpark();
                }
            }
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) fn epoch_active(&self) -> bool {
        self.epoch_active.load(Ordering::Acquire)
    }
}

#[cfg(test)]
#[cfg(test)]
fn mark_entity_graphs(
    roots: &[Option<BlockId>],
    reader: &crate::block::TraversalReader<'_>,
    stopped: &dyn Fn() -> io::Result<()>,
    insert: &dyn Fn(BlockId) -> io::Result<()>,
) -> io::Result<crate::entity::EntityPageGraphsWalk> {
    let manifests = RefCell::new(Vec::<(BlockId, u64, u64, BlobReference, Vec<u8>)>::new());
    let resolve_manifests = || -> io::Result<()> {
        let mut pending = std::mem::take(&mut *manifests.borrow_mut());
        if pending.is_empty() {
            return Ok(());
        }
        pending.sort_unstable_by_key(|(manifest, ..)| *manifest);
        let mut ids: Vec<BlockId> = pending.iter().map(|(manifest, ..)| *manifest).collect();
        ids.dedup();
        reader.get_batch(&ids, stopped, &mut |id, bytes| {
            let first = pending.partition_point(|(manifest, ..)| *manifest < id);
            for (_, tenant_id, owner_user_id, reference, key_bytes) in pending[first..]
                .iter()
                .take_while(|(manifest, ..)| *manifest == id)
            {
                crate::blob::visit_read_blob_references(
                    *tenant_id,
                    *owner_user_id,
                    reference,
                    &bytes,
                    |block_id| {
                        stopped()?;
                        insert(block_id)
                    },
                )
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "{error} (entity key={} owner={owner_user_id})",
                            hex::encode(key_bytes)
                        ),
                    )
                })?;
            }
            Ok(())
        })
    };
    let mut read_leaves =
        |ids: &[BlockId], visit: &mut dyn FnMut(BlockId, Vec<u8>) -> io::Result<()>| {
            reader.get_batch(ids, stopped, visit)
        };
    let mut expanded = || resolve_manifests();
    let graphs = visit_entity_page_graphs_once_batched(
        roots,
        LeafBatching {
            read: &mut read_leaves,
            expanded: &mut expanded,
        },
        |block_id| {
            stopped()?;
            reader.get(block_id)
        },
        |block_id, _| {
            stopped()?;
            insert(block_id)
        },
        |key, value| {
            visit_semantic_value_references_deferring_blob(
                key,
                value,
                |block_id| {
                    stopped()?;
                    insert(block_id)
                },
                |reference| {
                    manifests.borrow_mut().push((
                        reference.manifest_block_id,
                        key.tenant_id(),
                        key.owner_user_id(),
                        reference,
                        key.encoded().to_vec(),
                    ));
                    Ok(())
                },
            )
        },
    )?;
    // Values of pages read in place (a root that is a leaf) whose walk
    // deferred no leaf.
    resolve_manifests()?;
    Ok(graphs)
}

/// Incremental cross-epoch entity-graph marker. Unchanged Merkle subtrees
/// present in `subtree_store` are verified against their level and key-range
/// witnesses and skipped in O(1) without reading their pages or re-spilling
/// their marks; newly walked subtrees are attributed per subtree so each
/// complete closure can be appended to `subtree_store` in one batch.
struct IncrementalMarkOutcome {
    walked_pages: usize,
    skipped_pages: u64,
    cross_epoch_skipped_pages: u64,
    reused_subtrees: Vec<SubtreeCacheKey>,
    streamed_leaf_keys: HashSet<SubtreeCacheKey>,
    streamed_spill_bytes: u64,
    bumped_epoch_seq: bool,
    new_internals: Vec<PendingInternalNode>,
}

/// Enumerates every block the live graphs rooted at `roots` reach — pages,
/// semantic value references, and blob manifests/chunks — passing each ID to
/// `insert`. No subtree cache and no GC epoch: callers that need a live set
/// inside their own authority hold use this (checkpoint window liveness,
/// R5-SP stage 2). Readers answer staged payloads first, so a root whose
/// pages are still staged walks correctly.
pub(crate) fn visit_live_graph_blocks(
    roots: &[Option<BlockId>],
    reader: &crate::block::TraversalReader<'_>,
    stopped: &dyn Fn() -> io::Result<()>,
    insert: &dyn Fn(BlockId) -> io::Result<()>,
) -> io::Result<()> {
    mark_entity_graphs_incremental(roots, reader, None, stopped, insert, &|_| {}).map(|_| ())
}

fn mark_entity_graphs_incremental(
    roots: &[Option<BlockId>],
    reader: &crate::block::TraversalReader<'_>,
    subtree_store: Option<&mut SubtreeMarkStore>,
    stopped: &dyn Fn() -> io::Result<()>,
    insert_delta: &dyn Fn(BlockId) -> io::Result<()>,
    on_new_subtree_block: &dyn Fn(BlockId),
) -> io::Result<IncrementalMarkOutcome> {
    let manifests = RefCell::new(Vec::<(
        BlockId,
        Option<usize>,
        u64,
        u64,
        BlobReference,
        Vec<u8>,
    )>::new());
    let has_store = subtree_store.is_some();
    let store_cell = RefCell::new(subtree_store);
    let subtree_ids = RefCell::new(HashMap::<usize, (Vec<BlockId>, u64)>::new());
    let pending_flush = RefCell::new((Vec::<PendingSubtreeWrite>::new(), 0_usize));
    let streamed_leaf_keys = RefCell::new(HashSet::<SubtreeCacheKey>::new());
    let streamed_spill_bytes = RefCell::new(0_u64);
    let bumped_epoch_seq = RefCell::new(false);
    let reused_subtrees = RefCell::new(Vec::<SubtreeCacheKey>::new());
    let reused_seen = RefCell::new(HashSet::<SubtreeCacheKey>::new());

    let record_ref = |owner_subtree: Option<usize>, block_id: BlockId| -> io::Result<()> {
        stopped()?;
        match owner_subtree {
            Some(sid) => {
                let mut buffers = subtree_ids.borrow_mut();
                let entry = buffers.entry(sid).or_insert_with(|| (Vec::new(), 0));
                entry.0.push(block_id);
                entry.1 = entry.1.saturating_add(1);
                Ok(())
            }
            None => insert_delta(block_id),
        }
    };

    let flush_pending_subtrees = || -> io::Result<()> {
        let batch = {
            let mut pending = pending_flush.borrow_mut();
            if pending.0.is_empty() {
                return Ok(());
            }
            pending.1 = 0;
            std::mem::take(&mut pending.0)
        };
        let mut store_ref = store_cell.borrow_mut();
        let Some(store) = store_ref.as_deref_mut() else {
            return Ok(());
        };
        if !*bumped_epoch_seq.borrow() {
            // Advance `epoch_seq` BEFORE the first streamed append so even an
            // aborted mark invalidates dirty-segment reuse next epoch.
            store.bump_epoch_seq();
            *bumped_epoch_seq.borrow_mut() = true;
        }
        {
            let mut keys = streamed_leaf_keys.borrow_mut();
            for item in &batch {
                let key = SubtreeCacheKey {
                    root: item.summary.block_id,
                    discover_persistent_roots: item.summary.discover_persistent_roots,
                };
                if !store.contains_leaf(&key) {
                    for &block_id in &item.block_ids {
                        on_new_subtree_block(block_id);
                    }
                }
                keys.insert(key);
            }
        }
        let (_, written_bytes) = store.append_batch(batch)?;
        let mut total = streamed_spill_bytes.borrow_mut();
        *total = total.saturating_add(written_bytes);
        Ok(())
    };

    let resolve_manifests = || -> io::Result<()> {
        let mut pending = std::mem::take(&mut *manifests.borrow_mut());
        if pending.is_empty() {
            return Ok(());
        }
        pending.sort_unstable_by_key(|(manifest, ..)| *manifest);
        let mut ids: Vec<BlockId> = pending.iter().map(|(manifest, ..)| *manifest).collect();
        ids.dedup();
        reader.get_batch(&ids, stopped, &mut |id, bytes| {
            let first = pending.partition_point(|(manifest, ..)| *manifest < id);
            for (_, owner_subtree, tenant_id, owner_user_id, reference, key_bytes) in pending
                [first..]
                .iter()
                .take_while(|(manifest, ..)| *manifest == id)
            {
                crate::blob::visit_read_blob_references(
                    *tenant_id,
                    *owner_user_id,
                    reference,
                    &bytes,
                    |block_id| record_ref(*owner_subtree, block_id),
                )
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "{error} (entity key={} owner={owner_user_id})",
                            hex::encode(key_bytes)
                        ),
                    )
                })?;
            }
            Ok(())
        })
    };

    let mut read_leaves =
        |ids: &[BlockId], visit: &mut dyn FnMut(BlockId, Vec<u8>) -> io::Result<()>| {
            reader.get_batch(ids, stopped, visit)
        };
    let mut expanded = || resolve_manifests();
    let graphs = visit_entity_page_graphs_incremental(
        roots,
        LeafBatching {
            read: &mut read_leaves,
            expanded: &mut expanded,
        },
        |block_id, discover| {
            store_cell
                .borrow()
                .as_deref()
                .and_then(|store| store.lookup(block_id, discover))
                .map(|(_, summary)| summary)
        },
        |block_id, discover| {
            let key = SubtreeCacheKey {
                root: block_id,
                discover_persistent_roots: discover,
            };
            if reused_seen.borrow_mut().insert(key) {
                reused_subtrees.borrow_mut().push(key);
            }
            Ok(())
        },
        |block_id| {
            stopped()?;
            reader.get(block_id)
        },
        |owner_subtree, block_id, _| record_ref(owner_subtree, block_id),
        |owner_subtree, key, value| {
            visit_semantic_value_references_deferring_blob(
                key,
                value,
                |block_id| record_ref(owner_subtree, block_id),
                |reference| {
                    manifests.borrow_mut().push((
                        reference.manifest_block_id,
                        owner_subtree,
                        key.tenant_id(),
                        key.owner_user_id(),
                        reference,
                        key.encoded().to_vec(),
                    ));
                    Ok(())
                },
            )
        },
        |sid, built| {
            if !manifests.borrow().is_empty() {
                resolve_manifests()?;
            }
            let Some((ids, raw_references)) = subtree_ids.borrow_mut().remove(&sid) else {
                return Ok(());
            };
            if built.complete_for_cache && !ids.is_empty() && has_store {
                let should_flush = {
                    let mut pending = pending_flush.borrow_mut();
                    pending.1 = pending.1.saturating_add(ids.len());
                    pending.0.push(PendingSubtreeWrite {
                        summary: built.summary.clone(),
                        block_ids: ids,
                        raw_references,
                    });
                    pending.1 >= crate::backup_gc::IDS_PER_RUN
                };
                if should_flush {
                    flush_pending_subtrees()?;
                }
            } else {
                for block_id in ids {
                    stopped()?;
                    insert_delta(block_id)?;
                }
            }
            Ok(())
        },
    )?;
    resolve_manifests()?;
    // Drain any residual unclosed entry (defensive; `visit_entity_page_graphs_incremental`
    // closes every built subtree before returning).
    let mut remaining_buffers = subtree_ids.into_inner();
    for (sid, built) in graphs.built_subtrees.into_iter().enumerate() {
        let Some((ids, raw_references)) = remaining_buffers.remove(&sid) else {
            continue;
        };
        if built.complete_for_cache && !ids.is_empty() && has_store {
            let mut pending = pending_flush.borrow_mut();
            pending.1 = pending.1.saturating_add(ids.len());
            pending.0.push(PendingSubtreeWrite {
                summary: built.summary,
                block_ids: ids,
                raw_references,
            });
        } else {
            for block_id in ids {
                stopped()?;
                insert_delta(block_id)?;
            }
        }
    }
    flush_pending_subtrees()?;

    let new_internals = if has_store {
        graphs
            .built_internals
            .into_iter()
            .filter(|node| node.complete_for_cache)
            .map(|node| PendingInternalNode {
                summary: node.summary,
                children: node
                    .children
                    .into_iter()
                    .map(|(root, discover_persistent_roots)| SubtreeCacheKey {
                        root,
                        discover_persistent_roots,
                    })
                    .collect(),
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(IncrementalMarkOutcome {
        walked_pages: graphs.walked_pages,
        skipped_pages: graphs.skipped_pages,
        cross_epoch_skipped_pages: graphs.cross_epoch_skipped_pages,
        reused_subtrees: reused_subtrees.into_inner(),
        streamed_leaf_keys: streamed_leaf_keys.into_inner(),
        streamed_spill_bytes: streamed_spill_bytes.into_inner(),
        bumped_epoch_seq: bumped_epoch_seq.into_inner(),
        new_internals,
    })
}

/// Cumulative online-collector state surfaced through `system.metrics` and
/// `system.reclaim`. All values are process-local.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct OnlineGarbageCollectionMetrics {
    pub epochs_completed: u64,
    pub marks_built: u64,
    pub deferred_epochs: u64,
    pub epoch_in_progress: bool,
    /// The owner's storage-reclaim scheduler task is disabled: no epoch
    /// starts, doorbells included, and the epoch running when it was
    /// disabled stopped (docs/STORAGE_OPERATIONS.md, "Pausing backups and
    /// reclamation").
    pub held: bool,
    /// The driver's latest runtime volume observation: free space on the
    /// authority volume fell below the writable minimum after launch.
    /// Pressure only expedites epoch starts; it never changes what an
    /// epoch may reclaim.
    pub volume_pressure: bool,
    pub last_epoch_duration_ms: u64,
    pub last_epoch_reclaimed_bytes: u64,
    pub total_reclaimed_bytes: u64,
    pub total_reclaimed_blocks: u64,
    pub total_temporary_files_removed: u64,
    pub total_orphan_segments_removed: u64,
    pub total_segments_rewritten: u64,
    pub total_segments_retired: u64,
    pub total_compacted_blocks: u64,
    /// Payload segments loose-block compaction published.
    pub total_compaction_segments: u64,
    /// Loose copies of live blocks the scan found already catalogued, removed
    /// one hold each (compaction's own copies are not counted here).
    pub total_redundant_copies_removed: u64,
    pub total_consolidations: u64,
    pub total_consolidated_victims: u64,
    /// Segment-lane passes that ended with an error other than a stop or
    /// deferral; block marks still ran in those epochs.
    pub segment_lane_failures: u64,
    /// The latest such error, cleared by the next pass that completes.
    pub segment_lane_error: Option<String>,
    /// Epochs that ended with an error other than a stop; `deferred_epochs`
    /// counts them too.
    pub failed_epochs: u64,
    /// The latest such error, cleared by the next epoch that completes.
    pub epoch_error: Option<String>,
    /// How long the latest and the slowest epoch capture waited for the
    /// database mutex, and how long it then held it, in microseconds: the
    /// cost the capture adds to the mutex's other holders.
    pub last_capture_wait_us: u64,
    pub max_capture_wait_us: u64,
    pub last_capture_hold_us: u64,
    pub max_capture_hold_us: u64,
    /// Scheduled epochs skipped in O(1) by the persistent state-change gate
    /// because no durable state changed since the previous settled epoch.
    pub skipped_idle_epochs: u64,
    /// Cumulative entity pages avoided via cross-epoch Merkle subtree reuse.
    pub total_incremental_skipped_pages: u64,
}

/// What the driver loop learns from one `run_epoch` call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnlineGarbageCollectionOutcome {
    /// A full epoch finished (possibly reclaiming nothing).
    EpochComplete,
    /// The epoch could not start or finish; the collector already scheduled
    /// the next attempt. Contention is always resolved in the foreground's
    /// favour.
    Deferred,
}

/// One epoch's off-mutex working state.
struct Epoch {
    started: Instant,
    capture: OnlineGcCapture,
    authority_admission: Option<Arc<crate::authority_admission::AuthorityAdmission>>,
    deferred_foreground: bool,
    marks: Option<EpochMarks>,
    suspects_directory: PathBuf,
    suspects_next: Option<SpillMarkSet>,
    temp_candidate_next: Option<PathBuf>,
    /// Digest of each catalogued segment's nonempty dead set under this
    /// epoch's mark (`dead_set_digest`); kept for deterministic observation.
    segment_dead_next: BTreeMap<Uuid, [u8; 32]>,
    /// Compact per-segment dead-position bitset (1 bit per segment index
    /// entry, <= 8 KiB) recorded under this epoch's mark so the next epoch can
    /// confirm `dead_prev ∩ dead_curr` monotonically even when additional
    /// blocks die between epochs under continuous live writes.
    segment_dead_bits_next: BTreeMap<Uuid, Vec<u8>>,
    /// Every block whose file this epoch's loose deletion hold removed, or
    /// may have removed.
    unlinked_loose: Vec<BlockId>,
    confirmed_temp: Option<BlockTemporaryFileCandidate>,
    /// Every catalogued segment whose dead set two marks confirmed, in catalog
    /// order; the deletion phase rewrites or retires each one in turn.
    rewrite_victims: Vec<PayloadSegmentReference>,
    /// The open compaction segment: at most one segment's blocks, because
    /// the scan packs each segment the format limits close before admitting
    /// the next block.
    compaction_ids: Vec<BlockId>,
    /// The first error other than a stop that ended one of the scan's lanes
    /// (loose compaction, redundant-copy removal, victim deletion). Each lane
    /// closes on its own error and the scan completes; the epoch then reports
    /// this first error before any catalog publication. A failed hold can
    /// leave the authority uncertain, so later lanes' errors are consequences.
    scan_failure: Option<io::Error>,
    confirmed_loose_planned: bool,
    rewrite_planned: bool,
    compaction_planned: bool,
    tracked_suspects: u64,
    /// Loose suspects observed for the first time in this epoch (not already
    /// in `previous.suspects` or recreated after unlink), so the next epoch
    /// must run to confirm them. Already-seen suspects that deletion holds
    /// kept (staged/pinned) do not increment this counter.
    newly_observed_loose_suspects: u64,
    /// True iff at least one catalogued segment has newly dead unconfirmed
    /// blocks that would trigger retirement, rewrite, or pressure
    /// consolidation once confirmed by the next epoch.
    has_confirmable_segment_work: bool,
    /// Entity pages avoided via cross-epoch Merkle subtree reuse in this epoch.
    cross_epoch_skipped_pages: u64,
    reclaimed_bytes: u64,
    reclaimed_blocks: u64,
    temporary_files_removed: u64,
    segments_rewritten: u64,
    segments_retired: u64,
    compacted_blocks: u64,
    compaction_segments: u64,
    redundant_copies_removed: u64,
    consolidations: u64,
    consolidated_victims: u64,
    consolidations_planned: Vec<ConsolidationPlan>,
    /// Consolidation candidates: `(reference, confirmed_retained_blocks,
    /// confirmed_dead_blocks, confirmed_live_bytes)`.
    pressure_candidates: Vec<(PayloadSegmentReference, usize, usize, u64)>,
    /// Exact fingerprint of this epoch's live mark set (excluding
    /// `payload_manifest_block_id`) for cross-epoch unchanged-segment skipping.
    mark_fingerprint: Option<[u8; 32]>,
    /// `(instance_id, epoch_seq)` of `SubtreeMarkStore` after this epoch's
    /// `build_marks` completed; promoted into `PreviousEpoch` only at Phase 5.
    subtree_state_next: Option<(Uuid, u64)>,
    /// True when `dirty_segments` + `covered_location_segments` accurately
    /// bound every segment whose liveness could have changed since `PreviousEpoch`.
    dirty_segments_valid: bool,
    /// Segments in `covered_location_segments` containing at least one block
    /// from `(L_{N-1} △ L_N) ∪ (D_{N-1} △ D_N) ∪ manifest changes`.
    dirty_segments: HashSet<Uuid>,
    /// Exact segment witnesses indexed by the `CatalogLocationTable` used to
    /// compute `dirty_segments`; any segment absent or differing is treated as dirty.
    covered_location_segments: HashMap<Uuid, PayloadSegmentReference>,
    /// Per-segment exact scan summaries produced by this epoch, carried into
    /// `PreviousEpoch` so unchanged immutable segments skip re-scanning in O(1)
    /// when `mark_fingerprint` is unchanged or exact dirty-segment tracking
    /// proves the segment untouched.
    segment_scan_cache_next: BTreeMap<Uuid, CachedSegmentScan>,
    /// Two-mark-confirmed dead-position bitsets for planned consolidation and
    /// rewrite victims so Phase 4 builds replacements without re-reading marks.
    planned_confirmed_dead_bits: BTreeMap<Uuid, Vec<u8>>,
}

/// Cached immutable-segment liveness summary from the previous epoch's mark
/// set, keyed by `(segment_id, reference witnesses)` and valid whenever
/// `mark_fingerprint` is unchanged.
#[derive(Clone, Debug)]
struct CachedSegmentScan {
    file_bytes: u64,
    block_count: u32,
    first_block_id: BlockId,
    last_block_id: BlockId,
    digest: [u8; 32],
    dead_bits: Vec<u8>,
    dead_blocks: usize,
    live_blocks: usize,
    total_dead_bytes: u64,
    total_live_bytes: u64,
    contains_protected_manifest: bool,
}

/// What one completed mark walked and recorded; logged once per mark
/// (`online_gc` `step=mark_built`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MarkShape {
    pub roots: usize,
    /// Distinct entity pages walked, each read once.
    pub walked_pages: usize,
    /// Page references not followed because an earlier walk covered them.
    pub skipped_pages: u64,
    /// Mark inserts, duplicates included; each adds at most 32 spill bytes.
    pub references: u64,
    pub spill_runs: u32,
    pub spill_bytes: u64,
}

/// What the mark-independent segment lane did in one epoch.
#[derive(Default)]
struct SegmentReclaim {
    observed_orphans: usize,
    /// Orphan segment files observed for the first time (or with a changed
    /// size) in this pass, requiring a second observation to confirm.
    newly_observed_orphans: usize,
    removed_orphans: u64,
    removed_bytes: u64,
    /// The error that ended this pass early, if any; marks still run.
    failure: Option<io::Error>,
}

/// One pressure-mode consolidation: several small/dead-heavy segments
/// merge into a single replacement, freeing catalog slots.
/// Victims of one consolidation; their retained blocks are read again from
/// the epoch's mark when it is built (`retained_window`).
struct ConsolidationPlan {
    victims: Vec<PayloadSegmentReference>,
}

/// One catalog segment under an epoch's mark (`retained_window`).
struct WindowSegment {
    /// Count of blocks that must be retained when rewriting/consolidating this
    /// segment (`all \ (dead_prev ∩ dead_curr)`).
    confirmed_retained_blocks: usize,
    digest: [u8; 32],
    /// Current-epoch dead bitset (1 bit per segment index position).
    dead_bits: Vec<u8>,
    /// Two-mark-confirmed dead bitset (`dead_prev ∩ dead_curr`).
    confirmed_dead_bits: Vec<u8>,
    dead_blocks: usize,
    confirmed_dead_blocks: usize,
    confirmed_dead_bytes: u64,
    confirmed_live_bytes: u64,
    /// Total currently-dead bytes in this segment under this epoch's mark
    /// (both previously dead and newly dead).
    total_dead_bytes: u64,
    /// Total currently-live bytes in this segment under this epoch's mark.
    total_live_bytes: u64,
    /// Total currently-live blocks in this segment under this epoch's mark.
    live_blocks: usize,
    contains_protected_manifest: bool,
}

/// A consolidation with its victims' retained blocks, ready to build.
struct ConsolidationPlanBuild {
    victims: Vec<PayloadSegmentReference>,
    retained_per_victim: Vec<Vec<BlockId>>,
}

/// Previous epoch's retained memory for two-mark confirmation (rule S1).
struct PreviousEpoch {
    suspects: Option<SpillMarkSet>,
    /// Sorted blocks a deletion hold unlinked, or may have unlinked, after
    /// `suspects` was observed. A later write can recreate such a block
    /// under the same content-addressed name without any relink decision,
    /// so `suspects` never confirms them (rule S10).
    unlinked_loose: Vec<BlockId>,
    temp_candidate: Option<PathBuf>,
    /// Orphan segment files (name -> size) seen by the last segment lane
    /// observation; marks play no part in their confirmation.
    orphan_observation: BTreeMap<String, u64>,
    segment_dead: BTreeMap<Uuid, [u8; 32]>,
    segment_dead_bits: BTreeMap<Uuid, Vec<u8>>,
    mark_fingerprint: Option<[u8; 32]>,
    payload_manifest_block_id: Option<BlockId>,
    segment_scan_cache: BTreeMap<Uuid, CachedSegmentScan>,
    /// Completed delta spill relocated into `marks-prev/gc-runs` from the last
    /// finished epoch, enabling exact symmetric diff (`D_{N-1} △ D_N`).
    delta_marks: Option<SpillMarkSet>,
    /// `(instance_id, epoch_seq)` of `SubtreeMarkStore` at the last completed
    /// epoch; mismatches after any aborted/failed epoch fall back to full scan.
    subtree_state: Option<(Uuid, u64)>,
}

/// Existing foreground signals sampled at safe GC boundaries: a queued
/// `AuthorityAdmission` FIFO waiter, or growth of this authority's admitted
/// foreground wait total since the previous boundary. That counter is owned by
/// the authority's `AuthorityAdmission` and advances only when a foreground
/// request genuinely queued behind another claimant or blocked on the authority
/// mutex — never on the uncontended fast path, replica construction, another
/// authority's contention, or collector publication holds. No timer, threshold
/// or tuning knob is introduced.
struct ForegroundYield {
    admission: Option<Arc<crate::authority_admission::AuthorityAdmission>>,
    observed_wait_nanos: u64,
}

impl ForegroundYield {
    fn new(admission: Option<Arc<crate::authority_admission::AuthorityAdmission>>) -> Self {
        let observed_wait_nanos = admission
            .as_ref()
            .map_or(0, |admission| admission.foreground_wait_nanos());
        Self {
            admission,
            observed_wait_nanos,
        }
    }

    fn pressure(&mut self) -> bool {
        let Some(admission) = self.admission.as_ref() else {
            return false;
        };
        let waited = admission.foreground_wait_nanos();
        let grew = waited > self.observed_wait_nanos;
        self.observed_wait_nanos = waited;
        admission.has_waiters() || grew
    }

    fn yield_to_foreground(&mut self) -> bool {
        if self.pressure() {
            std::thread::yield_now();
            true
        } else {
            false
        }
    }
}

/// One run of single-file deletion holds (docs/TOFUDB_ONLINE_GC.md, "One
/// file per deletion hold" and "Collector holds wait for the mutex"). Each
/// hold validates and unlinks one loose file. Off the mutex, a shard's
/// directory barrier runs once the run leaves that shard, and every attempt
/// waits until the collector has stayed off the mutex at least as long as its
/// previous hold took: a run holds the authority at most half of its time,
/// the collector's 50% duty-cycle rule applied to its holds. The attempt then
/// waits for the mutex. A retry after a refused (`WouldBlock`) hold also waits
/// at least as long as the run has already been refused, so retries back off
/// geometrically from the loop's own cost. Every pause wakes on `stop`.
struct SingleFileHolds<'a> {
    blocks: &'a BlockStore,
    stop: &'a AtomicBool,
    /// A block of the shard whose unlinks no barrier made durable yet.
    unsynced: Option<BlockId>,
    previous_hold: Duration,
    released: Instant,
    /// When the run's current streak of refused attempts began.
    retrying_since: Option<Instant>,
    removed: BlockRemovalMetrics,
}

impl<'a> SingleFileHolds<'a> {
    fn new(blocks: &'a BlockStore, previous_hold: Duration, stop: &'a AtomicBool) -> Self {
        Self {
            blocks,
            stop,
            unsynced: None,
            previous_hold,
            released: Instant::now(),
            retrying_since: None,
            removed: BlockRemovalMetrics::default(),
        }
    }

    /// The barrier of the shard the run leaves before `next`.
    fn sync_left_shard(&mut self, next: BlockId) -> io::Result<()> {
        match self.unsynced {
            Some(unsynced) if unsynced.0[0] != next.0[0] => self.finish(),
            _ => Ok(()),
        }
    }

    /// Runs `operation` under one short hold, after the run's pause. The hold
    /// waits for the mutex instead of sampling it: a holder that keeps the
    /// mutex most of the time and lets go only briefly would fail most
    /// samples, and a wait that doubles after each failure then never ends in
    /// expectation. A stop raised meanwhile ends the run with `WouldBlock`
    /// before the hold acts. Every collector hold that waits for the
    /// authority goes through here.
    fn attempt<D: OnlineGcDatabase, T>(
        &mut self,
        database: &Arc<Mutex<D>>,
        operation: impl FnOnce(&mut AuthorityDatabase) -> io::Result<T>,
    ) -> io::Result<T> {
        let duty = self.previous_hold.saturating_sub(self.released.elapsed());
        let backoff = self
            .retrying_since
            .map_or(Duration::ZERO, |since| since.elapsed());
        self.pause(duty.max(backoff));
        #[cfg(test)]
        tests_short_holds::before_single_file_hold(self.previous_hold, self.released.elapsed());
        if self.stop.load(Ordering::Acquire) {
            return Err(would_block("online GC epoch stopped"));
        }
        let mut database_guard = database
            .lock()
            .map_err(|_| io::Error::other("online GC database mutex poisoned"))?;
        let acquired = Instant::now();
        let result = if self.stop.load(Ordering::Acquire) {
            Err(would_block("online GC epoch stopped"))
        } else {
            database_guard.gc_database_mut().and_then(operation)
        };
        drop(database_guard);
        self.released = Instant::now();
        let held = self.released.saturating_duration_since(acquired);
        // A refused hold is retried only by runs that wait for a publication
        // to move both CONTROL slots, so it backs off geometrically.
        match &result {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                self.retrying_since.get_or_insert(self.released);
            }
            _ => self.retrying_since = None,
        }
        // A hold that failed never shortens the pause, so a retried
        // `WouldBlock` never polls faster than the run's unlinks.
        self.previous_hold = if result.is_ok() {
            held
        } else {
            self.previous_hold.max(held)
        };
        result
    }

    /// Waits `pause` off the mutex, or until a stop: the driver unparks this
    /// thread when it raises the flag.
    fn pause(&self, pause: Duration) {
        let deadline = Instant::now() + pause;
        while !self.stop.load(Ordering::Acquire) {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            std::thread::park_timeout(deadline - now);
        }
    }

    /// Runs `remove` for `block_id` under one short hold (`attempt`).
    fn remove<D: OnlineGcDatabase>(
        &mut self,
        database: &Arc<Mutex<D>>,
        block_id: BlockId,
        remove: impl FnOnce(&mut AuthorityDatabase) -> io::Result<LooseRemoval>,
    ) -> io::Result<()> {
        match self.attempt(database, remove)? {
            LooseRemoval::Kept => {}
            LooseRemoval::Missing => self.removed.blocks_removed += 1,
            LooseRemoval::Unlinked { bytes } => {
                self.removed.blocks_removed += 1;
                self.removed.bytes_removed += bytes;
                self.unsynced = Some(block_id);
            }
        }
        Ok(())
    }

    /// The barrier of the last shard the run unlinked in. A crash before a
    /// barrier can only bring back a file that is garbage or whose block a
    /// published segment holds.
    fn finish(&mut self) -> io::Result<()> {
        match self.unsynced.take() {
            Some(unsynced) => self.blocks.sync_block_shard(unsynced),
            None => Ok(()),
        }
    }
}

/// Publishes one off-mutex-built catalog change (consolidation or segment
/// rewrite) under one short hold, which waits for a contended authority like
/// every other collector hold instead of failing the epoch and stranding the
/// built segment. The publication's own `WouldBlock` (physical lane busy,
/// catalog moved, relink fence) and a stop both return `WouldBlock`, which
/// proves nothing was published: the caller discards the built segment.
fn publish_under_hold<D: OnlineGcDatabase, T>(
    database: &Arc<Mutex<D>>,
    blocks: &BlockStore,
    stop: &AtomicBool,
    publish: impl FnOnce(&mut AuthorityDatabase) -> io::Result<T>,
) -> io::Result<T> {
    SingleFileHolds::new(blocks, Duration::ZERO, stop).attempt(database, publish)
}

/// The online collector. One instance per daemon, driven by a dedicated
/// thread; all state is collector-local except the shared metrics.
/// First-epoch grace after daemon start: startup is the latency-sensitive
/// phase, and there can be no meaningful garbage in the first minute.
pub const ONLINE_GC_BOOT_GRACE: Duration = Duration::from_secs(30);

/// A database protected by the owner's existing mutex. Projection and source
/// share the collector algorithm, while every mark and delete stays local.
pub trait OnlineGcDatabase: Send + 'static {
    fn gc_database(&self) -> io::Result<&AuthorityDatabase>;
    fn gc_database_mut(&mut self) -> io::Result<&mut AuthorityDatabase>;
    /// The path whose free space the driver re-observes at runtime.
    /// Defaults to the wrapped authority's directory; `None` keeps the
    /// launch-time pressure verdict for the driver's whole life.
    fn gc_volume_probe_path(&self) -> Option<std::path::PathBuf> {
        self.gc_database()
            .ok()
            .and_then(|database| database.gc_volume_probe_path())
    }
    fn gc_budget(
        &self,
        budget: AuthorityGarbageCollectionBudget,
    ) -> io::Result<AuthorityGarbageCollectionBudget> {
        Ok(budget)
    }
    fn install_gc_handle(&mut self, handle: OnlineGarbageCollectionHandle) -> io::Result<()>;
}
impl OnlineGcDatabase for AuthorityDatabase {
    fn gc_database(&self) -> io::Result<&AuthorityDatabase> {
        Ok(self)
    }
    fn gc_volume_probe_path(&self) -> Option<std::path::PathBuf> {
        self.writer_data_dir()
    }
    fn gc_database_mut(&mut self) -> io::Result<&mut AuthorityDatabase> {
        Ok(self)
    }
    fn install_gc_handle(&mut self, handle: OnlineGarbageCollectionHandle) -> io::Result<()> {
        self.set_online_garbage_collection(handle);
        Ok(())
    }
}

pub struct OnlineGarbageCollector {
    budget: AuthorityGarbageCollectionBudget,
    catalog_pressure_floor: usize,
    catalog_expedite_floor: usize,
    metrics: Arc<RwLock<OnlineGarbageCollectionMetrics>>,
    expedite: Arc<AtomicBool>,
    driver_thread: Arc<Mutex<Option<std::thread::Thread>>>,
    state_change_generation: Arc<AtomicU64>,
    quiescent: Arc<AtomicBool>,
    epoch_active: Arc<AtomicBool>,
    catalog_wake_blocks: Option<std::sync::Weak<BlockStore>>,
    previous: PreviousEpoch,
    /// Persistent, BLAKE3-verified cross-epoch Merkle subtree mark cache.
    subtree_store: Arc<Mutex<Option<SubtreeMarkStore>>>,
    #[cfg(test)]
    use_subtree_cache: bool,
    /// Persistent state fingerprint recorded once an epoch settles with zero
    /// remaining confirmable work; matching this fingerprint skips the next
    /// epoch in O(1) without touching entity pages or mark spills.
    settled_state: Option<SettledStateFingerprint>,
    /// Whether transient snapshot/backup pins were active when `settled_state`
    /// was recorded; true keeps timer polling active so pin release is noticed.
    settled_has_pins: bool,
    /// Mutation generation observed when `settled_state` was recorded.
    settled_mutation_generation: u64,
    suspects_parity: usize,
    next_epoch_not_before: Instant,
    min_epoch_interval: Duration,
    idle_interval: Duration,
    /// Hard pacing state (2026-09-21 FUSE brownout): doorbells and volume
    /// pressure may accelerate the idle backoff, but no path may start
    /// epochs faster than `min_epoch_interval` by start time, and the
    /// collector never exceeds a 50% duty cycle. On a degraded mount an
    /// unthrottled epoch train is a self-inflicted denial of service
    /// against the foreground (the app rings `system.reclaim` every 30 s
    /// while reclaim reports a backlog, and one full-store epoch takes
    /// minutes over FUSE — without this floor the collector ran
    /// back-to-back epochs indefinitely).
    last_epoch_started: Option<Instant>,
    last_epoch_ended: Option<Instant>,
    last_epoch_duration: Duration,
}

/// Cloneable doorbell + read model for the daemon's online collector.
/// `system.reclaim` rings the doorbell; `system.health`/`system.metrics`
/// read the metrics. Neither ever blocks on physical work.
#[derive(Clone)]
pub struct OnlineGarbageCollectionHandle {
    metrics: Arc<RwLock<OnlineGarbageCollectionMetrics>>,
    expedite: Arc<AtomicBool>,
    driver_thread: Arc<Mutex<Option<std::thread::Thread>>>,
    state_change_generation: Arc<AtomicU64>,
    quiescent: Arc<AtomicBool>,
    epoch_active: Arc<AtomicBool>,
}

impl OnlineGarbageCollectionHandle {
    pub fn metrics(&self) -> OnlineGarbageCollectionMetrics {
        self.metrics
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn request_expedited_epoch(&self) {
        self.expedite.store(true, Ordering::Release);
        self.quiescent.store(false, Ordering::Release);
        if let Ok(guard) = self.driver_thread.lock() {
            if let Some(driver) = guard.as_ref() {
                driver.unpark();
            }
        }
    }

    pub(crate) fn has_expedite_request(&self) -> bool {
        self.expedite.load(Ordering::Acquire)
    }

    pub(crate) fn state_change_signal(&self) -> OnlineGcStateChangeSignal {
        OnlineGcStateChangeSignal {
            generation: Arc::clone(&self.state_change_generation),
            quiescent: Arc::clone(&self.quiescent),
            driver_thread: Arc::clone(&self.driver_thread),
            epoch_active: Arc::clone(&self.epoch_active),
        }
    }

    pub fn notify_state_changed(&self) {
        self.state_change_signal().notify();
    }
}

impl OnlineGarbageCollector {
    pub fn new(budget: AuthorityGarbageCollectionBudget) -> Self {
        Self::with_min_epoch_interval(budget, ONLINE_GC_MIN_EPOCH_INTERVAL)
    }

    /// Collector with an explicit two-mark snapshot floor. The 120 s
    /// default bounds how long staged-but-uncommitted writes can straddle
    /// the two scans (rule S4); tests shrink it to keep epochs observable.
    pub fn with_min_epoch_interval(
        budget: AuthorityGarbageCollectionBudget,
        min_epoch_interval: Duration,
    ) -> Self {
        Self {
            budget,
            catalog_pressure_floor: MAX_PAYLOAD_SEGMENTS * 75 / 100,
            catalog_expedite_floor: (MAX_PAYLOAD_SEGMENTS * 90).div_ceil(100),
            metrics: Arc::new(RwLock::new(OnlineGarbageCollectionMetrics::default())),
            expedite: Arc::new(AtomicBool::new(false)),
            driver_thread: Arc::new(Mutex::new(None)),
            state_change_generation: Arc::new(AtomicU64::new(0)),
            quiescent: Arc::new(AtomicBool::new(false)),
            epoch_active: Arc::new(AtomicBool::new(false)),
            catalog_wake_blocks: None,
            previous: PreviousEpoch {
                suspects: None,
                unlinked_loose: Vec::new(),
                temp_candidate: None,
                orphan_observation: BTreeMap::new(),
                segment_dead: BTreeMap::new(),
                segment_dead_bits: BTreeMap::new(),
                mark_fingerprint: None,
                payload_manifest_block_id: None,
                segment_scan_cache: BTreeMap::new(),
                delta_marks: None,
                subtree_state: None,
            },
            subtree_store: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            use_subtree_cache: true,
            settled_state: None,
            settled_has_pins: false,
            settled_mutation_generation: 0,
            suspects_parity: 0,
            next_epoch_not_before: Instant::now(),
            min_epoch_interval,
            idle_interval: min_epoch_interval,
            last_epoch_started: None,
            last_epoch_ended: None,
            last_epoch_duration: Duration::ZERO,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_without_subtree_cache(budget: AuthorityGarbageCollectionBudget) -> Self {
        let mut collector = Self::new(budget);
        collector.use_subtree_cache = false;
        collector
    }

    /// Defers the first epoch (daemon boot grace): startup is the
    /// latency-sensitive phase and a fresh authority has no garbage.
    pub(crate) fn defer_first_epoch(&mut self, grace: Duration) {
        self.next_epoch_not_before = Instant::now() + grace;
    }

    pub fn handle(&self) -> OnlineGarbageCollectionHandle {
        OnlineGarbageCollectionHandle {
            metrics: Arc::clone(&self.metrics),
            expedite: Arc::clone(&self.expedite),
            driver_thread: Arc::clone(&self.driver_thread),
            state_change_generation: Arc::clone(&self.state_change_generation),
            quiescent: Arc::clone(&self.quiescent),
            epoch_active: Arc::clone(&self.epoch_active),
        }
    }

    pub(crate) fn state_change_signal(&self) -> OnlineGcStateChangeSignal {
        OnlineGcStateChangeSignal {
            generation: Arc::clone(&self.state_change_generation),
            quiescent: Arc::clone(&self.quiescent),
            driver_thread: Arc::clone(&self.driver_thread),
            epoch_active: Arc::clone(&self.epoch_active),
        }
    }

    /// True when the collector is settled with zero pending work and zero
    /// active snapshot pins, so the driver thread can park quiescently until
    /// woken by a real durable write, doorbell, hold change, or stop signal.
    fn can_sleep_quiescently(&self, volume_pressure: bool) -> bool {
        self.settled_state.is_some()
            && !self.settled_has_pins
            && !volume_pressure
            && !self.has_expedite_request()
            && self.state_change_generation.load(Ordering::Acquire)
                == self.settled_mutation_generation
    }

    /// `system.reclaim` asks for the next epoch to start as soon as the
    /// driver notices; it never waits for physical work.
    pub fn request_expedited_epoch(&self) {
        self.expedite.store(true, Ordering::Release);
        self.quiescent.store(false, Ordering::Release);
        if let Ok(guard) = self.driver_thread.lock() {
            if let Some(driver) = guard.as_ref() {
                driver.unpark();
            }
        }
    }

    pub(crate) fn has_expedite_request(&self) -> bool {
        self.expedite.load(Ordering::Acquire)
    }

    /// Earliest instant the hard pacing floors (`min_epoch_interval` and
    /// 50% duty cycle) allow the next epoch to begin.
    fn pacing_floor(&self) -> Option<Instant> {
        let mut floor: Option<Instant> = None;
        if let Some(started) = self.last_epoch_started {
            let min_due = started + self.min_epoch_interval;
            floor = Some(floor.map_or(min_due, |f| f.max(min_due)));
        }
        if let Some(ended) = self.last_epoch_ended {
            let duty_due = ended + self.last_epoch_duration;
            floor = Some(floor.map_or(duty_due, |f| f.max(duty_due)));
        }
        floor
    }

    /// Exact next instant an epoch may start given current pressure / expedite
    /// state, so the driver sleeps directly to `next_due` instead of polling.
    fn next_due(&self, volume_pressure: bool) -> Instant {
        let floor = self.pacing_floor();
        if volume_pressure || self.has_expedite_request() {
            floor.unwrap_or_else(Instant::now)
        } else {
            floor.map_or(self.next_epoch_not_before, |f| {
                self.next_epoch_not_before.max(f)
            })
        }
    }

    /// Whether the driver should start an epoch now. Volume pressure is
    /// evaluated by the driver and passed here directly. Whatever the
    /// trigger — doorbell, pressure, or idle timer — the hard pacing floor
    /// applies: epoch starts are at least `min_epoch_interval` apart and
    /// never closer than the previous epoch's own duration (≤50% duty).
    pub fn should_run_now(&mut self, volume_pressure: bool) -> bool {
        let now = Instant::now();
        let expedited = self.expedite.swap(false, Ordering::AcqRel);
        if !(volume_pressure || expedited || now >= self.next_epoch_not_before) {
            return false;
        }
        if let Some(started) = self.last_epoch_started {
            if now.duration_since(started) < self.min_epoch_interval {
                return false;
            }
        }
        if let Some(ended) = self.last_epoch_ended {
            if now < ended + self.last_epoch_duration {
                return false;
            }
        }
        true
    }

    fn set_in_progress(&self, in_progress: bool) {
        self.epoch_active.store(in_progress, Ordering::Release);
        if let Ok(mut metrics) = self.metrics.write() {
            metrics.epoch_in_progress = in_progress;
        }
    }

    /// Segment-lane removals count immediately: they stand even when the
    /// block mark of the same epoch later aborts.
    fn note_segment_reclaim(&self, reclaim: &SegmentReclaim) {
        if let Ok(mut metrics) = self.metrics.write() {
            metrics.total_orphan_segments_removed += reclaim.removed_orphans;
            metrics.total_reclaimed_bytes += reclaim.removed_bytes;
        }
    }

    /// Records how the segment lane's pass ended. A failure counts and stays
    /// visible until a later pass completes; a log line marks each change of
    /// the reported error, so a persistent failure is logged once, not once
    /// per epoch.
    fn note_segment_lane_outcome(&self, failure: Option<&io::Error>) {
        let error = failure.map(ToString::to_string);
        let changed = {
            let mut metrics = self
                .metrics
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            metrics.segment_lane_failures += u64::from(error.is_some());
            let changed = metrics.segment_lane_error != error;
            metrics.segment_lane_error = error.clone();
            changed
        };
        match (changed, failure) {
            (true, Some(failure)) => crate::engine_log::warn(
                "online_gc",
                &format!(
                    "segment lane failed; block marks continue: kind={:?} error={failure}",
                    failure.kind()
                ),
            ),
            (true, None) => crate::engine_log::info("online_gc", "segment lane recovered"),
            (false, _) => {}
        }
    }

    /// Records an epoch that ended with an error other than a stop. The error
    /// stays in `epoch_error` until an epoch completes; a log line marks each
    /// change of it, so an epoch that keeps failing the same way logs once.
    fn note_epoch_failure(&self, error: &io::Error) {
        let message = format!("kind={:?} error={error}", error.kind());
        let changed = {
            let mut metrics = self
                .metrics
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            metrics.failed_epochs += 1;
            let changed = metrics.epoch_error.as_deref() != Some(message.as_str());
            metrics.epoch_error = Some(message.clone());
            changed
        };
        if changed {
            crate::engine_log::warn(
                "online_gc",
                &format!("epoch failed; the next epoch retries: {message}"),
            );
        }
    }

    fn note_epoch_finished(
        &self,
        duration: Duration,
        epoch: &Epoch,
        segment_reclaim: &SegmentReclaim,
    ) {
        crate::engine_log::info("online_gc", &format!(
            "step=epoch_complete elapsed_ms={} reclaimed_bytes={} reclaimed_blocks={} orphan_segments_removed={} \
             segments_rewritten={} segments_retired={} consolidations={} compacted_blocks={} redundant_copies_removed={}",
            duration.as_millis(),
            epoch.reclaimed_bytes + segment_reclaim.removed_bytes,
            epoch.reclaimed_blocks,
            segment_reclaim.removed_orphans,
            epoch.segments_rewritten,
            epoch.segments_retired,
            epoch.consolidations,
            epoch.compacted_blocks,
            epoch.redundant_copies_removed,
        ));
        if let Ok(mut metrics) = self.metrics.write() {
            if metrics.epoch_error.take().is_some() {
                crate::engine_log::info("online_gc", "epoch completed after failed epochs");
            }
            metrics.epochs_completed += 1;
            metrics.marks_built += 1;
            metrics.epoch_in_progress = false;
            metrics.last_epoch_duration_ms = duration.as_millis() as u64;
            metrics.last_epoch_reclaimed_bytes =
                epoch.reclaimed_bytes + segment_reclaim.removed_bytes;
            metrics.total_reclaimed_bytes += epoch.reclaimed_bytes;
            metrics.total_reclaimed_blocks += epoch.reclaimed_blocks;
            metrics.total_temporary_files_removed += epoch.temporary_files_removed;
            metrics.total_segments_rewritten += epoch.segments_rewritten;
            metrics.total_segments_retired += epoch.segments_retired;
            metrics.total_compacted_blocks += epoch.compacted_blocks;
            metrics.total_compaction_segments += epoch.compaction_segments;
            metrics.total_redundant_copies_removed += epoch.redundant_copies_removed;
            metrics.total_consolidations += epoch.consolidations;
            metrics.total_consolidated_victims += epoch.consolidated_victims;
            metrics.total_incremental_skipped_pages += epoch.cross_epoch_skipped_pages;
        }
    }

    fn note_idle_epoch_skipped(&self, duration: Duration) {
        if let Ok(mut metrics) = self.metrics.write() {
            metrics.epochs_completed += 1;
            metrics.skipped_idle_epochs += 1;
            metrics.epoch_in_progress = false;
            metrics.last_epoch_duration_ms = duration.as_millis() as u64;
            metrics.last_epoch_reclaimed_bytes = 0;
        }
    }

    /// Records whether the owner's disabled storage-reclaim task holds the
    /// collector; the driver calls it on each change.
    fn note_volume_pressure(&self, pressure: bool) {
        if let Ok(mut metrics) = self.metrics.write() {
            metrics.volume_pressure = pressure;
        }
        crate::engine_log::info(
            "online_gc",
            &format!(
                "step=volume_pressure pressure={}",
                if pressure { "on" } else { "off" }
            ),
        );
    }

    pub(crate) fn note_held(&self, held: bool) {
        if let Ok(mut metrics) = self.metrics.write() {
            metrics.held = held;
        }
        crate::engine_log::info(
            "online_gc",
            &format!(
                "epochs={} reason=scheduler-task system_key={}",
                if held { "held" } else { "released" },
                crate::generated_storage_v2::ONLINE_GC_SCHEDULER_SYSTEM_KEY,
            ),
        );
    }

    fn note_capture(&self, waited: Duration, held: Duration) {
        if let Ok(mut metrics) = self.metrics.write() {
            let waited = u64::try_from(waited.as_micros()).unwrap_or(u64::MAX);
            let held = u64::try_from(held.as_micros()).unwrap_or(u64::MAX);
            metrics.last_capture_wait_us = waited;
            metrics.max_capture_wait_us = metrics.max_capture_wait_us.max(waited);
            metrics.last_capture_hold_us = held;
            metrics.max_capture_hold_us = metrics.max_capture_hold_us.max(held);
        }
    }

    fn note_deferred(&self) {
        if let Ok(mut metrics) = self.metrics.write() {
            metrics.deferred_epochs += 1;
            metrics.epoch_in_progress = false;
        }
    }

    /// Runs one full epoch. Short authority holds are taken through
    /// `database`; everything expensive runs off-mutex on the caller's
    /// thread. `stop` requests prompt, safe abandonment between phases.
    pub fn run_epoch<D: OnlineGcDatabase>(
        &mut self,
        database: &Arc<Mutex<D>>,
        stop: &AtomicBool,
    ) -> io::Result<OnlineGarbageCollectionOutcome> {
        let started = Instant::now();
        self.last_epoch_started = Some(started);
        self.set_in_progress(true);
        let launch_budget = self.budget;
        let outcome = self.run_epoch_inner(database, stop);
        self.budget = launch_budget;
        if let Err(error) = &outcome {
            if !stop.load(Ordering::Acquire) {
                self.note_epoch_failure(error);
            }
        }
        let ended = Instant::now();
        self.last_epoch_ended = Some(ended);
        self.last_epoch_duration = ended.saturating_duration_since(started);
        match outcome {
            Ok((OnlineGarbageCollectionOutcome::EpochComplete, found_work)) => {
                if found_work {
                    self.idle_interval = self.min_epoch_interval;
                } else {
                    self.idle_interval = (self.idle_interval * 2).min(ONLINE_GC_MAX_IDLE_INTERVAL);
                }
                self.next_epoch_not_before = ended + self.idle_interval;
            }
            Ok((OnlineGarbageCollectionOutcome::Deferred, _)) | Err(_) => {
                self.idle_interval = self.min_epoch_interval;
                self.next_epoch_not_before = ended + self.idle_interval;
            }
        }
        // The 50% duty bound applies to every later trigger, including
        // doorbells and volume pressure (see should_run_now).
        let duty_floor = ended + self.last_epoch_duration;
        if self.next_epoch_not_before < duty_floor {
            self.next_epoch_not_before = duty_floor;
        }
        self.set_in_progress(false);
        // One wake after the active window: catalog derivations suppressed
        // during the epoch now catch up to the latest installed catalog.
        if let Some(blocks) = self
            .catalog_wake_blocks
            .take()
            .and_then(|blocks| blocks.upgrade())
        {
            blocks.notify_catalog_location_wake();
        }
        // Return freed epoch scratch arenas back to the OS promptly after every
        // executed epoch (skip on O(1) IdleSkip which allocates nothing).
        if !matches!(
            outcome,
            Ok((OnlineGarbageCollectionOutcome::EpochComplete, false))
        ) || self.settled_state.is_none()
        {
            crate::reclaim_allocator_memory();
        }
        outcome.map(|(outcome, _)| outcome)
    }

    fn run_epoch_inner<D: OnlineGcDatabase>(
        &mut self,
        database: &Arc<Mutex<D>>,
        stop: &AtomicBool,
    ) -> io::Result<(OnlineGarbageCollectionOutcome, bool)> {
        if stop.load(Ordering::Acquire) {
            self.note_deferred();
            return Ok((OnlineGarbageCollectionOutcome::Deferred, false));
        }
        // Phase 1: snapshot hold. O(in-memory capture) plus the fence re-arm.
        // The capture waits for the mutex like every later hold: a holder that
        // keeps it almost all the time (the search worker on its index) made a
        // sampled capture defer every epoch, so nothing was ever reclaimed
        // (docs/TOFUDB_ONLINE_GC.md, "The capture waits for the mutex").
        let capture_requested = Instant::now();
        let mutation_gen_at_capture = self.state_change_generation.load(Ordering::Acquire);
        enum CaptureDecision {
            IdleSkip {
                sweep_parked: bool,
                blocks: Arc<BlockStore>,
            },
            Run(
                Box<(
                    OnlineGcCapture,
                    (BTreeSet<Uuid>, bool),
                    SettledStateFingerprint,
                    bool,
                    Arc<crate::authority_admission::AuthorityAdmission>,
                )>,
            ),
        }
        let decision = {
            let database_guard = match database.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    self.note_deferred();
                    return Ok((OnlineGarbageCollectionOutcome::Deferred, false));
                }
            };
            // A stop raised while the capture waited ends the epoch before it
            // captures anything.
            if stop.load(Ordering::Acquire) {
                drop(database_guard);
                self.note_deferred();
                return Ok((OnlineGarbageCollectionOutcome::Deferred, false));
            }
            let capture_held = Instant::now();
            let captured = database_guard.gc_budget(self.budget).and_then(|budget| {
                self.budget = budget;
                let database = database_guard.gc_database()?;
                let (capture_fingerprint, catalog_segments_len, has_pinned_roots) =
                    database.online_gc_state_fingerprint()?;
                let blocks_shared = database.block_store_shared();
                self.catalog_wake_blocks = Some(Arc::downgrade(&blocks_shared));
                let authority_admission = database.authority_admission();
                let has_parked = blocks_shared.has_parked_segment_retirements();
                if self.settled_state.as_ref() == Some(&capture_fingerprint)
                    && !self.catalog_pressure_expedited(catalog_segments_len)
                {
                    return Ok(CaptureDecision::IdleSkip {
                        sweep_parked: has_parked,
                        blocks: blocks_shared,
                    });
                }
                let orphan_observation_inputs = database.online_gc_orphan_observation_inputs()?;
                // Last: a successful capture opens the relink window, which
                // every later path of this epoch closes.
                Ok(CaptureDecision::Run(Box::new((
                    database.online_gc_capture(self.budget.maximum_temporary_bytes)?,
                    orphan_observation_inputs,
                    capture_fingerprint,
                    has_pinned_roots,
                    authority_admission,
                ))))
            });
            drop(database_guard);
            self.note_capture(capture_held - capture_requested, capture_held.elapsed());
            match captured {
                Ok(decision) => decision,
                Err(error) => {
                    self.note_deferred();
                    return Err(error);
                }
            }
        };
        let (
            capture,
            orphan_observation_inputs,
            capture_fingerprint,
            has_pinned_roots,
            authority_admission,
        ) = match decision {
            CaptureDecision::IdleSkip {
                sweep_parked,
                blocks,
            } => {
                if sweep_parked {
                    let _ = blocks.sweep_deferred_segment_retirements(
                        crate::payload_segment::segment_retirement_delay(),
                    );
                }
                self.settled_mutation_generation = mutation_gen_at_capture;
                self.note_idle_epoch_skipped(capture_requested.elapsed());
                return Ok((OnlineGarbageCollectionOutcome::EpochComplete, false));
            }
            CaptureDecision::Run(boxed) => *boxed,
        };
        // State changed or pending work remains; clear settled gate until this
        // epoch finishes cleanly.
        self.settled_state = None;
        self.settled_has_pins = false;
        let suspects_directory = capture
            .data_dir
            .join(WORK_DIRECTORY)
            .join(SUSPECTS_DIRECTORIES[self.suspects_parity]);
        let mut epoch = Epoch {
            started: Instant::now(),
            capture,
            authority_admission: Some(authority_admission),
            deferred_foreground: false,
            marks: None,
            suspects_directory,
            suspects_next: None,
            temp_candidate_next: None,
            segment_dead_next: BTreeMap::new(),
            segment_dead_bits_next: BTreeMap::new(),
            unlinked_loose: Vec::new(),
            confirmed_temp: None,
            rewrite_victims: Vec::new(),
            compaction_ids: Vec::new(),
            scan_failure: None,
            confirmed_loose_planned: false,
            rewrite_planned: false,
            compaction_planned: false,
            tracked_suspects: 0,
            newly_observed_loose_suspects: 0,
            has_confirmable_segment_work: false,
            cross_epoch_skipped_pages: 0,
            reclaimed_bytes: 0,
            reclaimed_blocks: 0,
            temporary_files_removed: 0,
            segments_rewritten: 0,
            segments_retired: 0,
            compacted_blocks: 0,
            compaction_segments: 0,
            redundant_copies_removed: 0,
            consolidations: 0,
            consolidated_victims: 0,
            consolidations_planned: Vec::new(),
            pressure_candidates: Vec::new(),
            mark_fingerprint: None,
            subtree_state_next: None,
            dirty_segments_valid: false,
            dirty_segments: HashSet::new(),
            covered_location_segments: HashMap::new(),
            segment_scan_cache_next: BTreeMap::new(),
            planned_confirmed_dead_bits: BTreeMap::new(),
        };

        // Phase 1b: superseded segment files. Their proof is the catalog,
        // the protected sets and CONTROL, never a block mark, so this runs
        // before (and regardless of) the mark build. Only a stop or another
        // deferral abandons the epoch here; any other lane failure is
        // recorded and the block marks still run.
        let blocks = Arc::clone(&epoch.capture.blocks);
        let segment_reclaim = match self.reclaim_superseded_segments(
            database,
            &blocks,
            orphan_observation_inputs,
            stop,
        ) {
            Ok(reclaim) => reclaim,
            Err(error) => {
                self.cleanup_epoch(&mut epoch);
                self.note_deferred();
                return Err(error);
            }
        };
        self.note_segment_lane_outcome(segment_reclaim.failure.as_ref());
        // Phase 2: mark build, off-mutex.
        if let Err(error) = self.build_marks(&mut epoch, stop) {
            self.cleanup_epoch(&mut epoch);
            self.note_deferred();
            return Err(error);
        }
        // Phase 3: scan + two-mark confirm, off-mutex.
        if let Err(error) = self.scan(database, &mut epoch, stop) {
            // The next epoch still confirms from the older suspects, observed
            // before this scan's unlinks: none of those may confirm (S10).
            self.previous
                .unlinked_loose
                .append(&mut epoch.unlinked_loose);
            self.previous.unlinked_loose.sort_unstable();
            self.previous.unlinked_loose.dedup();
            self.cleanup_epoch(&mut epoch);
            self.note_deferred();
            return Err(error);
        }
        // Phase 4: deletion holds, then the catalog size the epoch ends with.
        let deleted = self
            .delete_confirmed(database, &mut epoch, stop)
            .and_then(|()| blocks.installed_payload_manifest());
        epoch.capture.blocks.end_relink_observation();
        // The scan finished, so its suspects are a complete observation
        // whatever the holds did. The next epoch confirms from them and never
        // from an older set, whose entries this epoch's unlinks may have made
        // stale, minus exactly the blocks this epoch unlinked (rule S10).
        let mut unlinked_loose = std::mem::take(&mut epoch.unlinked_loose);
        unlinked_loose.sort_unstable();
        self.previous.suspects = epoch.suspects_next.take();
        self.previous.unlinked_loose = unlinked_loose;
        self.suspects_parity = 1 - self.suspects_parity;
        let ending_catalog_segments = match deleted {
            Ok(catalog) => catalog.map_or(0, |catalog| catalog.segments.len()),
            Err(error) => {
                self.cleanup_epoch(&mut epoch);
                self.note_deferred();
                return Err(error);
            }
        };

        // Phase 5: rotate epoch memory and publish metrics.
        // Strictly distinguish genuine reclaimable progress and first-time
        // confirmable work from non-reclaimable/pinned suspects so unactionable
        // suspects (e.g. segments with dead_bytes < live_bytes outside catalog
        // pressure, or kept staged/fenced suspects) never pin `found_work = true`
        // and never break exponential backoff or quiescent sleep.
        let has_unconfirmed_temp =
            epoch.temp_candidate_next.is_some() && epoch.confirmed_temp.is_none();
        self.previous.temp_candidate = epoch.temp_candidate_next.take();
        self.previous.segment_dead = std::mem::take(&mut epoch.segment_dead_next);
        self.previous.segment_dead_bits = std::mem::take(&mut epoch.segment_dead_bits_next);
        self.previous.mark_fingerprint = epoch.mark_fingerprint;
        self.previous.payload_manifest_block_id = epoch.capture.snapshot.payload_manifest_block_id;
        self.previous.segment_scan_cache = std::mem::take(&mut epoch.segment_scan_cache_next);
        self.previous.subtree_state = epoch.subtree_state_next;
        if let Some(marks) = epoch.marks.take() {
            let mut curr_delta = marks.into_delta();
            let work_directory = epoch.capture.data_dir.join(WORK_DIRECTORY);
            let prev_marks_dir = work_directory.join(PREVIOUS_MARKS_DIRECTORY);
            let prev_marks_runs = prev_marks_dir.join("gc-runs");
            let relocated =
                ensure_directory(&prev_marks_dir, &work_directory, epoch.capture.vfs.as_ref())
                    .and_then(|()| {
                        ensure_directory(
                            &prev_marks_runs,
                            &prev_marks_dir,
                            epoch.capture.vfs.as_ref(),
                        )
                    })
                    .and_then(|()| curr_delta.relocate_to(&prev_marks_dir));
            match relocated {
                Ok(()) => {
                    self.previous.delta_marks = Some(curr_delta);
                }
                Err(_) => {
                    let _ = curr_delta.cleanup();
                    if let Some(old) = self.previous.delta_marks.take() {
                        let _ = old.cleanup();
                    }
                }
            }
        }
        let catalog_expedited = self.catalog_pressure_expedited(ending_catalog_segments);
        let made_reclaim_progress = epoch.reclaimed_bytes > 0
            || epoch.reclaimed_blocks > 0
            || epoch.redundant_copies_removed > 0
            || epoch.temporary_files_removed > 0
            || segment_reclaim.removed_orphans > 0
            || segment_reclaim.removed_bytes > 0
            || epoch.segments_rewritten > 0
            || epoch.segments_retired > 0
            || epoch.compacted_blocks > 0
            || epoch.consolidations > 0;
        let has_pending_confirmation = epoch.newly_observed_loose_suspects > 0
            || segment_reclaim.newly_observed_orphans > 0
            || has_unconfirmed_temp
            || epoch.has_confirmable_segment_work
            || epoch.deferred_foreground
            || segment_reclaim.failure.is_some();
        let found_work = catalog_expedited || made_reclaim_progress || has_pending_confirmation;

        // An idle authority settles as soon as no confirmable work remains —
        // including right after GC's own consolidation/reclaim/delete pass
        // completes with zero concurrent user writes — so GC's own manifest
        // updates and parked segment retirements never self-trigger another
        // full mark-and-sweep epoch. Parked retirements are swept lock-free
        // after their reader grace expires without running an epoch.
        // When `previous.unlinked_loose` is non-empty, allow one clean O(1)
        // cached follow-up epoch to drain the S10 rebirth guard before settling.
        let unmergeable_under_pressure = self.catalog_pressure(ending_catalog_segments)
            && epoch.consolidations == 0
            && epoch.rewrite_victims.is_empty();
        let more_pressure_consolidation =
            self.catalog_pressure(ending_catalog_segments) && epoch.consolidations > 0;
        let can_settle = !has_pending_confirmation
            && !more_pressure_consolidation
            && (!catalog_expedited || unmergeable_under_pressure);
        let mut pruned_query_cache = false;
        if can_settle {
            if !made_reclaim_progress {
                self.settled_state = Some(capture_fingerprint);
                self.settled_has_pins = has_pinned_roots;
                self.settled_mutation_generation = mutation_gen_at_capture;
            } else if self.previous.unlinked_loose.is_empty()
                && self.state_change_generation.load(Ordering::Acquire) == mutation_gen_at_capture
            {
                if let Ok(guard) = database.lock() {
                    if let Ok(db) = guard.gc_database() {
                        db.online_gc_prune_stale_query_cache();
                        pruned_query_cache = true;
                        if let Ok((post_fp, post_segments, post_pins)) =
                            db.online_gc_state_fingerprint()
                        {
                            let user_state_unchanged =
                                self.state_change_generation.load(Ordering::Acquire)
                                    == mutation_gen_at_capture
                                    && post_fp.authority_state_root
                                        == capture_fingerprint.authority_state_root
                                    && post_fp.history_and_wal_digest
                                        == capture_fingerprint.history_and_wal_digest
                                    && post_fp.pinned_roots_digest
                                        == capture_fingerprint.pinned_roots_digest;
                            let post_catalog_settled = !self
                                .catalog_pressure_expedited(post_segments)
                                || (self.catalog_pressure(post_segments)
                                    && epoch.consolidations == 0
                                    && epoch.rewrite_victims.is_empty());
                            if user_state_unchanged && post_catalog_settled {
                                self.settled_state = Some(post_fp);
                                self.settled_has_pins = post_pins;
                                self.settled_mutation_generation = mutation_gen_at_capture;
                            }
                        }
                    }
                }
            }
        }
        if !pruned_query_cache {
            if let Ok(guard) = database.try_lock() {
                if let Ok(db) = guard.gc_database() {
                    db.online_gc_prune_stale_query_cache();
                }
            }
        }
        self.note_epoch_finished(epoch.started.elapsed(), &epoch, &segment_reclaim);
        Ok((OnlineGarbageCollectionOutcome::EpochComplete, found_work))
    }

    fn cleanup_epoch(&self, epoch: &mut Epoch) {
        epoch.capture.blocks.end_relink_observation();
        if let Some(marks) = epoch.marks.take() {
            let _ = marks.cleanup();
        }
        if let Some(suspects) = epoch.suspects_next.take() {
            let _ = suspects.cleanup();
        }
    }

    /// Mark-independent segment lane (docs/TOFUDB_ONLINE_GC.md, "Superseded
    /// payload-segment reclamation independent of block marks"). Unlinks
    /// parked retirements whose reader floor expired, observes every orphan
    /// segment file (checking `stop` before each file operation), and
    /// removes each one the previous observation saw with the same name and
    /// size. Every removal re-validates the catalog, protected sets and both
    /// CONTROL slots under its own short authority hold; a contended or
    /// refused hold is retried after the run's backoff, so every confirmed
    /// file goes in this pass. One directory barrier makes the batch of
    /// unlinks durable.
    /// `Err` is a stop or another `WouldBlock`, which abandons the epoch; any
    /// other error ends only this pass and is returned in `failure`. A failed
    /// observation, removal or barrier clears the observation memory, so
    /// confirmation restarts from two fresh observations.
    fn reclaim_superseded_segments<D: OnlineGcDatabase>(
        &mut self,
        database: &Arc<Mutex<D>>,
        blocks: &BlockStore,
        (referenced_segment_ids, skip_temporary): (BTreeSet<Uuid>, bool),
        stop: &AtomicBool,
    ) -> io::Result<SegmentReclaim> {
        let previous = std::mem::take(&mut self.previous.orphan_observation);
        // Parked files are named by neither CONTROL slot; only the reader
        // floor protects them. Publications also sweep, but an idle or
        // mark-starved authority must not depend on another publication. A
        // failed unlink keeps its park for the next sweep and is reported.
        let mut reclaim = SegmentReclaim {
            failure: blocks
                .sweep_deferred_segment_retirements(
                    crate::payload_segment::segment_retirement_delay(),
                )
                .err(),
            ..SegmentReclaim::default()
        };
        let Ok(store) = blocks.payload_segment_store() else {
            return Ok(reclaim);
        };
        let observed =
            match store.observe_orphan_files(&referenced_segment_ids, skip_temporary, || {
                if stop.load(Ordering::Acquire) {
                    return Err(would_block("online GC epoch stopped"));
                }
                Ok(())
            }) {
                Ok(observed) => observed,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Err(error),
                Err(error) => {
                    reclaim.failure = Some(error);
                    return Ok(reclaim);
                }
            };
        reclaim.observed_orphans = observed.len();
        reclaim.newly_observed_orphans = observed
            .iter()
            .filter(|candidate| previous.get(&candidate.file_name) != Some(&candidate.file_bytes))
            .count();
        let mut outcome = Ok(());
        // One paced run of single-file holds: a contended authority is waited
        // for, and a refused hold (a publication owns the physical lane, or
        // the CONTROL slots are briefly apart) postpones the next attempt by
        // the run's backoff. Only a stop or an error ends the pass.
        let mut holds = SingleFileHolds::new(blocks, Duration::ZERO, stop);
        'candidates: for candidate in observed
            .iter()
            .filter(|candidate| previous.get(&candidate.file_name) == Some(&candidate.file_bytes))
        {
            loop {
                if stop.load(Ordering::Acquire) {
                    outcome = Err(would_block("online GC epoch stopped"));
                    break 'candidates;
                }
                match holds.attempt(database, |database| {
                    database.online_gc_remove_observed_orphan(candidate)
                }) {
                    Ok(Some(bytes)) => {
                        reclaim.removed_orphans += 1;
                        reclaim.removed_bytes += bytes;
                        break;
                    }
                    Ok(None) => break,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        outcome = Err(error);
                        break 'candidates;
                    }
                }
            }
        }
        if reclaim.removed_orphans > 0 {
            // A crash before this barrier can only resurrect unreferenced
            // files, which later observations collect again.
            let synced = store.sync_root();
            if outcome.is_ok() {
                outcome = synced;
            }
        }
        self.note_segment_reclaim(&reclaim);
        match outcome {
            Ok(()) => {
                self.previous.orphan_observation = observed
                    .into_iter()
                    .map(|candidate| (candidate.file_name, candidate.file_bytes))
                    .collect();
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Err(error),
            Err(error) => reclaim.failure = Some(error),
        }
        Ok(reclaim)
    }

    fn build_marks(&self, epoch: &mut Epoch, stop: &AtomicBool) -> io::Result<MarkShape> {
        // The entity graphs are marked by `mark_entity_graphs`; everything
        // else a mark holds (history, manifests, committed and pinned
        // blocks) is marked below.
        let build_started = Instant::now();
        let selected_history_metadata = epoch.capture.snapshot.selected_history_metadata.take();
        let snapshot: &OnlineGcMarkSnapshot = &epoch.capture.snapshot;
        let blocks = Arc::clone(&epoch.capture.blocks);
        let gc_root = epoch.capture.data_dir.join("authority-gc");
        ensure_directory(
            &gc_root,
            &epoch.capture.data_dir,
            epoch.capture.vfs.as_ref(),
        )?;
        let work_directory = epoch.capture.data_dir.join(WORK_DIRECTORY);
        ensure_directory(&work_directory, &gc_root, epoch.capture.vfs.as_ref())?;
        let marks_directory = work_directory.join(MARKS_DIRECTORY);
        ensure_directory(
            &marks_directory,
            &work_directory,
            epoch.capture.vfs.as_ref(),
        )?;
        let marks_runs = marks_directory.join("gc-runs");
        ensure_directory(&marks_runs, &marks_directory, epoch.capture.vfs.as_ref())?;
        let subtree_cache_enabled = {
            #[cfg(test)]
            {
                self.use_subtree_cache
            }
            #[cfg(not(test))]
            {
                true
            }
        };
        let mut store_guard = self
            .subtree_store
            .lock()
            .map_err(|_| io::Error::other("online GC subtree cache lock poisoned"))?;
        if subtree_cache_enabled {
            let subtree_cache_dir = work_directory.join(SUBTREE_CACHE_DIRECTORY);
            ensure_directory(
                &subtree_cache_dir,
                &work_directory,
                epoch.capture.vfs.as_ref(),
            )?;
            let subtree_cache_runs = subtree_cache_dir.join("gc-runs");
            ensure_directory(
                &subtree_cache_runs,
                &subtree_cache_dir,
                epoch.capture.vfs.as_ref(),
            )?;
            if store_guard
                .as_ref()
                .is_none_or(|store| store.directory() != subtree_cache_runs)
            {
                *store_guard = Some(SubtreeMarkStore::initialize(
                    &subtree_cache_dir,
                    Arc::clone(&epoch.capture.vfs),
                )?);
            }
        }
        let mut live = SpillMarkSet::initialize(&marks_directory, Arc::clone(&epoch.capture.vfs))?;
        let mark_result = (|| -> io::Result<(
            MarkShape,
            Option<(PathBuf, Arc<dyn Vfs>, Vec<ActiveSubtreeRead>, u64, u64)>,
            u64,
            [u8; 32],
            Option<(Uuid, u64)>,
            bool,
            HashSet<Uuid>,
            HashMap<Uuid, PayloadSegmentReference>,
        )> {
            // Each catalogued segment index is read once here, instead of a
            // witness walk plus a verified index open per block (TraversalReader).
            let stopped = || -> io::Result<()> {
                if stop.load(Ordering::Acquire) {
                    return Err(would_block("online GC epoch stopped"));
                }
                Ok(())
            };
            let reader = blocks.traversal_reader(stopped)?;
            let (located_blocks, unindexed_segments, table_bytes) = reader.location_table_shape();
            if table_bytes > 0 {
                crate::engine_log::info("online_gc", &format!(
                    "step=mark_location_table located_blocks={located_blocks} \
                     unindexed_segments={unindexed_segments} resident_bytes={table_bytes} elapsed_ms={}",
                    build_started.elapsed().as_millis(),
                ));
            }
            let live_cell = RefCell::new(&mut live);
            // The mark has no wall-clock budget (docs/TOFUDB_ONLINE_GC.md,
            // "Marks run to completion"): it holds nothing while it builds,
            // and a restart would repeat the same work. Each read may be a
            // network-volume round trip and each insert may flush a run, so
            // both observe the stop flag first.
            let mut covered_location_segments = HashMap::new();
            let can_track_dirty = match (
                store_guard.as_ref(),
                self.previous.delta_marks.as_ref(),
                reader.location_table(),
            ) {
                (Some(store), Some(_), Some(locations))
                    if self.previous.subtree_state
                        == Some((store.instance_id(), store.epoch_seq()))
                        && !self.previous.segment_scan_cache.is_empty() =>
                {
                    covered_location_segments = locations
                        .segments()
                        .iter()
                        .map(|reference| (reference.segment_id, *reference))
                        .collect();
                    true
                }
                _ => false,
            };
            let total_covered = covered_location_segments.len();
            let streamed_dirty = RefCell::new(HashSet::<Uuid>::new());
            let mut roots = vec![snapshot.authority_state_root];
            roots.extend(snapshot.pinned_roots.iter().map(|root| Some(*root)));
            let graphs = mark_entity_graphs_incremental(
                &roots,
                &reader,
                store_guard.as_mut(),
                &stopped,
                &|block_id| live_cell.borrow_mut().insert(block_id),
                &|block_id| {
                    if !can_track_dirty {
                        return;
                    }
                    let mut dirty = streamed_dirty.borrow_mut();
                    if dirty.len() >= total_covered {
                        return;
                    }
                    if let Some(locations) = reader.location_table() {
                        for (_, reference, _) in locations.candidates(block_id) {
                            dirty.insert(reference.segment_id);
                        }
                    }
                },
            )?;
            if let Some(manifest_id) = snapshot.history_manifest_block_id {
                live_cell.borrow_mut().insert(manifest_id)?;
            }
            for reference in &snapshot.history_segments {
                stopped()?;
                live_cell.borrow_mut().insert(reference.block_id)?;
                // A complete segment index answers the segment's references
                // from one small verified block; the segment-body decode is
                // the fallback for unindexed and version-1 segments.
                crate::history_payload::visit_segment_referenced_block_ids(
                    &mut |id| reader.get(id),
                    reference,
                    &mut |block_id| live_cell.borrow_mut().insert(block_id),
                )?;
            }
            for id in &snapshot.history_payload_metadata_ids {
                live_cell.borrow_mut().insert(*id)?;
            }
            if let Some(selection) = selected_history_metadata {
                // Resolve the same captured manifest after releasing authority.
                // A moved current catalog never substitutes another root. Any
                // source/decode failure aborts the whole partial mark before scan.
                blocks.visit_history_payload_metadata_selection(selection, |id| {
                    #[cfg(test)]
                    tests_capture::before_selected_metadata_visit();
                    stopped()?;
                    live_cell.borrow_mut().insert(id)?;
                    #[cfg(test)]
                    tests_capture::after_selected_metadata_insert();
                    // Insertion may flush a mark run. An in-progress write
                    // may finish, but stopping during it cannot start the
                    // selected root's next fresh-source read.
                    if stop.load(Ordering::Acquire) {
                        return Err(would_block("online GC epoch stopped"));
                    }
                    Ok(())
                })?;
            }
            for reference in &snapshot.staged_history {
                live_cell.borrow_mut().insert(reference.block_id)?;
            }
            for block_id in &snapshot.committed_block_ids {
                live_cell.borrow_mut().insert(*block_id)?;
            }

            // Expand reused hierarchical Merkle cache hits before finishing
            // `delta` so every skipped Level >= 2 internal page ID is recorded
            // in `delta` and its descendant Level-0/1 spilled subtrees remain
            // active.
            let (mut active_leaf_keys, mut active_internal_keys) =
                if let Some(store) = store_guard.as_ref() {
                    store.expand_active_keys(&graphs.reused_subtrees, |internal_id| {
                        stopped()?;
                        live_cell.borrow_mut().insert(internal_id)
                    })?
                } else {
                    (HashSet::new(), HashSet::new())
                };
            let delta_metrics = live_cell.borrow_mut().finish()?;
            let delta_run_digests = live_cell.borrow().run_digests();
            let manifest_ref_count = u64::from(snapshot.payload_manifest_block_id.is_some());

            // Exact dirty-segment invalidation: compute the superset of all
            // catalogued segments containing any block in
            // `(L_{N-1} △ L_N) ∪ (D_{N-1} △ D_N) ∪ manifest changes` BEFORE
            // `store.retain_only` evicts `L_{N-1} \ L_N`. Any mismatch (first
            // epoch, aborted previous epoch, missing location table, or spill
            // read error) leaves `dirty_segments_valid = false` and falls back
            // cleanly to full-catalog scanning.
            let mut dirty_segments_valid = false;
            let mut dirty_segments = streamed_dirty.into_inner();
            if can_track_dirty {
                if let (Some(store), Some(prev_delta), Some(locations)) = (
                    store_guard.as_ref(),
                    self.previous.delta_marks.as_ref(),
                    reader.location_table(),
                ) {
                    let mut all_active_leaf_keys = active_leaf_keys.clone();
                    all_active_leaf_keys.extend(graphs.streamed_leaf_keys.iter().copied());
                    let evicted_reads = store.evicted_reads(&all_active_leaf_keys);
                    let mark_dirty =
                        |dirty: &mut HashSet<Uuid>, block_id: BlockId| -> io::Result<bool> {
                            if dirty.len() >= total_covered {
                                return Ok(false);
                            }
                            for (_, reference, _) in locations.candidates(block_id) {
                                dirty.insert(reference.segment_id);
                            }
                            Ok(dirty.len() < total_covered)
                        };
                    let diff_ok = (|| -> io::Result<()> {
                        if dirty_segments.len() < total_covered {
                            store.visit_subtrees(&evicted_reads, &mut |id| {
                                mark_dirty(&mut dirty_segments, id)
                            })?;
                        }
                        if dirty_segments.len() < total_covered {
                            SpillMarkSet::visit_symmetric_diff(
                                prev_delta,
                                &live_cell.borrow(),
                                &mut |id| mark_dirty(&mut dirty_segments, id),
                            )?;
                        }
                        if snapshot.payload_manifest_block_id
                            != self.previous.payload_manifest_block_id
                        {
                            if let Some(id) = snapshot.payload_manifest_block_id {
                                let _ = mark_dirty(&mut dirty_segments, id)?;
                            }
                            if let Some(id) = self.previous.payload_manifest_block_id {
                                let _ = mark_dirty(&mut dirty_segments, id)?;
                            }
                        }
                        Ok(())
                    })();
                    if diff_ok.is_ok() {
                        dirty_segments_valid = true;
                    } else {
                        dirty_segments.clear();
                        covered_location_segments.clear();
                    }
                }
            }

            let (
                subtree_attachment,
                total_references,
                total_new_spill_bytes,
                mark_fingerprint,
                subtree_state_next,
            ) = if let Some(store) = store_guard.as_mut() {
                // Advance `epoch_seq` BEFORE mutating `store` if streaming did
                // not already advance it, so even a failed compaction
                // invalidates dirty-segment reuse next epoch.
                if !graphs.bumped_epoch_seq {
                    store.bump_epoch_seq();
                }
                let new_subtree_spill_bytes = graphs.streamed_spill_bytes;
                active_leaf_keys.extend(graphs.streamed_leaf_keys);
                store.insert_internals(
                    graphs.new_internals,
                    &active_leaf_keys,
                    &mut active_internal_keys,
                );
                store.retain_only(&active_leaf_keys, &active_internal_keys)?;
                store.persist_index()?;
                let subtree_state_next = Some((store.instance_id(), store.epoch_seq()));
                let mut sorted_leaf_keys: Vec<SubtreeCacheKey> =
                    active_leaf_keys.iter().copied().collect();
                sorted_leaf_keys
                    .sort_unstable_by_key(|k| (k.root, k.discover_persistent_roots));
                let mut fp_hasher = blake3::Hasher::new();
                fp_hasher.update(b"tofu-db:online-gc:mark-fp:v1\0");
                fp_hasher.update(&(sorted_leaf_keys.len() as u64).to_le_bytes());
                for key in &sorted_leaf_keys {
                    fp_hasher.update(&key.root.0);
                    fp_hasher.update(&[u8::from(key.discover_persistent_roots)]);
                }
                fp_hasher.update(&(delta_run_digests.len() as u64).to_le_bytes());
                for digest in &delta_run_digests {
                    fp_hasher.update(digest);
                }
                let mark_fingerprint = *fp_hasher.finalize().as_bytes();

                let mut active_reads: Vec<ActiveSubtreeRead> =
                    Vec::with_capacity(sorted_leaf_keys.len());
                let mut subtree_references = 0_u64;
                for key in &sorted_leaf_keys {
                    if let Some((read, raw_refs)) = store.active_read(*key) {
                        active_reads.push(read);
                        subtree_references = subtree_references.saturating_add(raw_refs);
                    }
                }
                let total_refs = delta_metrics
                    .references
                    .saturating_add(subtree_references)
                    .saturating_add(manifest_ref_count);
                let total_spill = delta_metrics
                    .spill_bytes
                    .saturating_add(new_subtree_spill_bytes);
                let attachment = (!active_reads.is_empty()).then(|| {
                    (
                        store.path().to_path_buf(),
                        store.vfs(),
                        active_reads,
                        subtree_references,
                        new_subtree_spill_bytes,
                    )
                });
                (
                    attachment,
                    total_refs,
                    total_spill,
                    mark_fingerprint,
                    subtree_state_next,
                )
            } else {
                let mut fp_hasher = blake3::Hasher::new();
                fp_hasher.update(b"tofu-db:online-gc:mark-fp:v1\0");
                fp_hasher.update(&0_u64.to_le_bytes());
                fp_hasher.update(&(delta_run_digests.len() as u64).to_le_bytes());
                for digest in &delta_run_digests {
                    fp_hasher.update(digest);
                }
                let mark_fingerprint = *fp_hasher.finalize().as_bytes();
                (
                    None,
                    delta_metrics.references.saturating_add(manifest_ref_count),
                    delta_metrics.spill_bytes,
                    mark_fingerprint,
                    None,
                )
            };
            Ok((
                MarkShape {
                    roots: roots.len(),
                    walked_pages: graphs.walked_pages,
                    skipped_pages: graphs.skipped_pages,
                    references: total_references,
                    spill_runs: delta_metrics.run_count,
                    spill_bytes: total_new_spill_bytes,
                },
                subtree_attachment,
                graphs.cross_epoch_skipped_pages,
                mark_fingerprint,
                subtree_state_next,
                dirty_segments_valid,
                dirty_segments,
                covered_location_segments,
            ))
        })();
        drop(store_guard);
        match mark_result {
            Ok((
                shape,
                subtree_attachment,
                cross_epoch_skipped_pages,
                mark_fingerprint,
                subtree_state_next,
                dirty_segments_valid,
                dirty_segments,
                covered_location_segments,
            )) => {
                let payload_manifest_block_id = epoch.capture.snapshot.payload_manifest_block_id;
                let epoch_marks = match subtree_attachment {
                    Some((
                        spill_path,
                        spill_vfs,
                        active_reads,
                        subtree_references,
                        new_subtree_spill_bytes,
                    )) => EpochMarks::new(
                        live,
                        payload_manifest_block_id,
                        Some(spill_path),
                        Some(spill_vfs),
                        active_reads,
                        mark_fingerprint,
                        subtree_references,
                        new_subtree_spill_bytes,
                        Some(Arc::clone(&self.subtree_store)),
                    ),
                    None => EpochMarks::from_delta_only(
                        live,
                        payload_manifest_block_id,
                        mark_fingerprint,
                    ),
                };
                crate::engine_log::info(
                    "online_gc",
                    &format!(
                        "step=mark_built roots={} walked_pages={} skipped_pages={} \
                     references={} spill_runs={} spill_bytes={} elapsed_ms={}",
                        shape.roots,
                        shape.walked_pages,
                        shape.skipped_pages,
                        shape.references,
                        shape.spill_runs,
                        shape.spill_bytes,
                        build_started.elapsed().as_millis(),
                    ),
                );
                epoch.cross_epoch_skipped_pages = cross_epoch_skipped_pages;
                epoch.mark_fingerprint = Some(mark_fingerprint);
                epoch.subtree_state_next = subtree_state_next;
                epoch.dirty_segments_valid = dirty_segments_valid;
                epoch.dirty_segments = dirty_segments;
                epoch.covered_location_segments = covered_location_segments;
                epoch.marks = Some(epoch_marks);
                Ok(shape)
            }
            Err(error) => {
                let _ = live.cleanup();
                Err(error)
            }
        }
    }

    fn scan<D: OnlineGcDatabase>(
        &self,
        database: &Arc<Mutex<D>>,
        epoch: &mut Epoch,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        let blocks = Arc::clone(&epoch.capture.blocks);
        let marks = epoch.marks.take().expect("marks are built before scan");

        // Temporary block files: two-epoch confirmation by exact path.
        let temporary_plan = blocks.plan_temporary_file()?;
        if let Some(candidate) = temporary_plan.candidate {
            if self.previous.temp_candidate.as_ref() == Some(&candidate.path) {
                epoch.confirmed_temp = Some(candidate.clone());
            }
            epoch.temp_candidate_next = Some(candidate.path);
        }

        // Loose shard scan: suspects feed the next epoch; previous suspects
        // that stay unmarked are confirmed victims (bounded).
        ensure_directory(
            &epoch.suspects_directory,
            &epoch.capture.data_dir.join(WORK_DIRECTORY),
            epoch.capture.vfs.as_ref(),
        )?;
        let suspects_runs = epoch.suspects_directory.join("gc-runs");
        ensure_directory(
            &suspects_runs,
            &epoch.suspects_directory,
            epoch.capture.vfs.as_ref(),
        )?;
        let mut suspects_next =
            SpillMarkSet::initialize(&epoch.suspects_directory, Arc::clone(&epoch.capture.vfs))?;
        let scan_result = self
            .scan_loose_shards(database, epoch, &mut suspects_next, &blocks, &marks, stop)
            .and_then(|()| suspects_next.finish())
            .map(|suspect_metrics| {
                epoch.tracked_suspects = suspect_metrics.references;
            });
        if let Err(error) = scan_result {
            let _ = suspects_next.cleanup();
            return Err(error);
        }
        epoch.suspects_next = Some(suspects_next);

        // Payload segment window scan: dead sets confirm across epochs.
        self.scan_segment_window(epoch, &blocks, &marks, stop)?;
        epoch.marks = Some(marks);
        Ok(())
    }

    fn scan_loose_shards<D: OnlineGcDatabase>(
        &self,
        database: &Arc<Mutex<D>>,
        epoch: &mut Epoch,
        suspects_next: &mut SpillMarkSet,
        blocks: &Arc<BlockStore>,
        marks: &EpochMarks,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        let current_payload_manifest = epoch.capture.snapshot.payload_manifest_block_id;
        let mut compaction_open = self.compaction_has_catalog_slot(blocks)?;
        let compaction_byte_limit = self
            .budget
            .maximum_temporary_bytes
            .min(MAX_SEGMENT_PAYLOAD_BYTES);
        let mut compaction_bytes = 0_u64;
        let mut copies_open = true;
        let mut victims_open = true;
        // One paced run for every unlink of the scan, redundant copies and
        // confirmed victims alike, so together they keep the 50% duty rule.
        let mut holds = SingleFileHolds::new(blocks, Duration::ZERO, stop);
        let mut copies_removed = BlockRemovalMetrics::default();
        let mut victims_removed = BlockRemovalMetrics::default();
        // Batch non-empty loose shards up to `MAX_SEGMENT_BLOCKS` IDs so
        // checking all loose files across 256 shards reads `EpochMarks` at
        // most once (and zero times when no loose files exist) instead of
        // scanning every small Level-1 subtree 256 separate times.
        let mut pending_shards: Vec<(u8, Vec<BlockId>)> = Vec::new();
        let mut pending_total = 0_usize;
        let mut flush_batch = |pending: &mut Vec<(u8, Vec<BlockId>)>,
                               pending_len: &mut usize|
         -> io::Result<()> {
            if pending.is_empty() {
                return Ok(());
            }
            if stop.load(Ordering::Acquire) {
                return Err(would_block("online GC epoch stopped"));
            }
            let batch = std::mem::take(pending);
            *pending_len = 0;
            let (batch_shards, batch_ids): (Vec<u8>, Vec<Vec<BlockId>>) = batch.into_iter().unzip();
            let live_bits_per_shard = marks.live_bits_per_segment(&batch_ids)?;
            for ((shard, block_ids), live_bits) in batch_shards
                .into_iter()
                .zip(batch_ids)
                .zip(live_bits_per_shard)
            {
                if stop.load(Ordering::Acquire) {
                    return Err(would_block("online GC epoch stopped"));
                }
                let previous_for_shard = match self.previous.suspects.as_ref() {
                    Some(previous) => previous.live_for_shard(shard)?,
                    None => Vec::new(),
                };
                // Live blocks of this shard whose loose file is a redundant
                // copy, with the catalogued segment that holds each.
                let mut redundant_copies = Vec::new();
                let mut victims = Vec::new();
                for (pos, block_id) in block_ids.into_iter().enumerate() {
                    if stop.load(Ordering::Acquire) {
                        return Err(would_block("online GC epoch stopped"));
                    }
                    let is_live = live_bits
                        .get(pos >> 3)
                        .is_some_and(|byte| (byte & (1_u8 << (pos & 7))) != 0);
                    if current_payload_manifest == Some(block_id) || is_live {
                        // One exact membership probe per live block while
                        // either of its uses is open: a block the catalog
                        // already holds is a redundant copy; any other is a
                        // compaction candidate once its size fits a segment,
                        // and only compaction sizes a block.
                        if !(copies_open || compaction_open) {
                            continue;
                        }
                        if let Some(segment_id) = blocks.catalogued_payload_segment(block_id)? {
                            if copies_open {
                                redundant_copies.push((block_id, segment_id));
                            }
                            continue;
                        }
                        if compaction_open {
                            let block_bytes = blocks.block_file_bytes(block_id)?;
                            if block_bytes <= compaction_byte_limit {
                                // A block the open segment cannot take closes
                                // it: pack that segment, then open the next.
                                if epoch.compaction_ids.len() == MAX_SEGMENT_BLOCKS
                                    || compaction_bytes + block_bytes > compaction_byte_limit
                                {
                                    // Any error but a stop ends compaction
                                    // only; the suspects still complete.
                                    compaction_open = match self
                                        .pack_compaction_segment(database, epoch, blocks, stop)
                                    {
                                        Err(error) if !stop.load(Ordering::Acquire) => {
                                            epoch.scan_failure.get_or_insert(error);
                                            false
                                        }
                                        packed => packed?,
                                    };
                                    compaction_bytes = 0;
                                }
                                if compaction_open {
                                    epoch.compaction_ids.push(block_id);
                                    compaction_bytes += block_bytes;
                                }
                            }
                        }
                        continue;
                    }
                    suspects_next.insert(block_id)?;
                    // A block unlinked after `previous` was observed can be
                    // listed again only as a fresh write, which no relink
                    // decision records; it confirms from this scan instead.
                    if previous_for_shard.binary_search(&block_id).is_err()
                        || self
                            .previous
                            .unlinked_loose
                            .binary_search(&block_id)
                            .is_ok()
                    {
                        epoch.newly_observed_loose_suspects += 1;
                        continue;
                    }
                    victims.push(block_id);
                }
                // The shard's redundant copies and confirmed victims go before
                // the next shard is listed, so their IDs never outgrow one
                // shard and no count bounds what one epoch reclaims.
                if !redundant_copies.is_empty() && copies_open {
                    let before = holds.removed;
                    let removed =
                        self.remove_loose_copies(database, &mut holds, redundant_copies, stop);
                    copies_removed.blocks_removed +=
                        holds.removed.blocks_removed - before.blocks_removed;
                    copies_removed.bytes_removed +=
                        holds.removed.bytes_removed - before.bytes_removed;
                    if let Err(error) = removed {
                        if stop.load(Ordering::Acquire) {
                            return Err(error);
                        }
                        // Any error but a stop ends copy removal only; the
                        // suspects still complete.
                        epoch.scan_failure.get_or_insert(error);
                        copies_open = false;
                    }
                }
                if !victims.is_empty() && victims_open {
                    epoch.confirmed_loose_planned = true;
                    let before = holds.removed;
                    let deleted = self.delete_victims(
                        database,
                        &mut holds,
                        victims,
                        &mut epoch.unlinked_loose,
                        stop,
                    );
                    victims_removed.blocks_removed +=
                        holds.removed.blocks_removed - before.blocks_removed;
                    victims_removed.bytes_removed +=
                        holds.removed.bytes_removed - before.bytes_removed;
                    if let Err(error) = deleted {
                        if stop.load(Ordering::Acquire) {
                            return Err(error);
                        }
                        // Any error but a stop ends victim deletion only; the
                        // suspects still complete, and the victims it left
                        // confirm again next epoch.
                        epoch.scan_failure.get_or_insert(error);
                        victims_open = false;
                    }
                }
            }
            Ok(())
        };
        let result = blocks
            .visit_block_shards(|shard, mut block_ids| {
                if stop.load(Ordering::Acquire) {
                    return Err(would_block("online GC epoch stopped"));
                }
                if block_ids.is_empty() {
                    return Ok(());
                }
                block_ids.sort_unstable();
                block_ids.dedup();
                for chunk in block_ids.chunks(MAX_SEGMENT_BLOCKS) {
                    if pending_total > 0 && pending_total + chunk.len() > MAX_SEGMENT_BLOCKS {
                        flush_batch(&mut pending_shards, &mut pending_total)?;
                    }
                    pending_total += chunk.len();
                    pending_shards.push((shard, chunk.to_vec()));
                    if pending_total >= MAX_SEGMENT_BLOCKS {
                        flush_batch(&mut pending_shards, &mut pending_total)?;
                    }
                }
                Ok(())
            })
            .and_then(|()| flush_batch(&mut pending_shards, &mut pending_total));
        epoch.redundant_copies_removed = copies_removed.blocks_removed;
        epoch.reclaimed_blocks += victims_removed.blocks_removed;
        epoch.reclaimed_bytes += copies_removed.bytes_removed + victims_removed.bytes_removed;
        result?;
        // The compaction floor mirrors the offline collector; it applies to
        // the trailing segment only, every closed one was full.
        if epoch.compaction_ids.len() < MIN_AUTHORITY_GC_PAYLOAD_COMPACTION_BLOCKS {
            epoch.compaction_ids.clear();
        }
        epoch.compaction_planned = !epoch.compaction_ids.is_empty();
        Ok(())
    }

    /// Catalog pressure mode engages at 75% of the 4,096-entry ceiling. At
    /// 90% (`catalog_pressure_expedited`) its consolidation work counts as
    /// pending: an epoch that ends there keeps the minimum interval instead
    /// of backing off (`run_epoch`); the start and duty floors still apply.
    fn catalog_pressure(&self, segments_len: usize) -> bool {
        segments_len >= self.catalog_pressure_floor
    }

    #[cfg(test)]
    pub(crate) fn set_catalog_pressure_floor_for_test(&mut self, floor: usize) {
        self.catalog_pressure_floor = floor;
    }

    #[cfg(test)]
    pub(crate) fn set_catalog_expedite_floor_for_test(&mut self, floor: usize) {
        self.catalog_expedite_floor = floor;
    }

    pub(crate) fn catalog_pressure_expedited(&self, segments_len: usize) -> bool {
        segments_len >= self.catalog_expedite_floor
    }

    /// Packs one consolidation wave of disjoint format-bounded replacement
    /// segments (up to `MAX_SEGMENT_BLOCKS` and `byte_limit` per group, and up
    /// to `MAX_DEFERRED_RETIREMENTS` total victims per wave) until the
    /// projected catalog count drops below `catalog_pressure_floor` or no
    /// further mergeable pair exists. Unconsumed candidates remain in
    /// `epoch.pressure_candidates` so `reclaim_planned_segments` can sweep
    /// expired retirements and schedule subsequent waves within the same epoch.
    fn plan_consolidation(&self, epoch: &mut Epoch, segments_len: usize) {
        if !self.catalog_pressure(segments_len) || !epoch.consolidations_planned.is_empty() {
            return;
        }
        let mut remaining = std::mem::take(&mut epoch.pressure_candidates);
        // Prefer fully-dead and lowest-retained-byte segments first so catalog
        // pressure frees maximum segment slots and disk space per consolidation.
        remaining.sort_by_key(|(reference, _retained, _dead, live_bytes)| {
            (*live_bytes, reference.file_bytes)
        });
        let byte_limit = self
            .budget
            .maximum_temporary_bytes
            .min(MAX_SEGMENT_PAYLOAD_BYTES);
        let max_total_victims = crate::payload_segment::MAX_DEFERRED_RETIREMENTS;
        let mut plans: Vec<ConsolidationPlan> = Vec::new();
        let mut projected_segments = segments_len;
        let mut total_planned_victims = 0_usize;

        while self.catalog_pressure(projected_segments)
            && remaining.len() >= 2
            && total_planned_victims + 2 <= max_total_victims
        {
            let group_victim_cap = max_total_victims - total_planned_victims;
            let mut victims = Vec::new();
            let mut chosen_indices = Vec::new();
            let mut retained_bytes = 0_u64;
            let mut retained_blocks = 0_usize;
            for (index, (reference, retained, _, live_bytes)) in remaining.iter().enumerate() {
                let next_bytes = if *retained == 0 {
                    retained_bytes
                } else {
                    retained_bytes.saturating_add(*live_bytes)
                };
                let next_blocks = retained_blocks + *retained;
                if *retained != 0 && (next_bytes > byte_limit || next_blocks > MAX_SEGMENT_BLOCKS) {
                    continue;
                }
                victims.push(*reference);
                chosen_indices.push(index);
                retained_bytes = next_bytes;
                retained_blocks = next_blocks;
                let replacement_slots = usize::from(retained_blocks > 0);
                let next_projected = projected_segments
                    .saturating_sub(victims.len())
                    .saturating_add(replacement_slots);
                if victims.len() >= group_victim_cap
                    || (victims.len() >= 2 && !self.catalog_pressure(next_projected))
                {
                    break;
                }
            }
            if victims.len() >= 2 {
                let replacement_slots = usize::from(retained_blocks > 0);
                projected_segments = projected_segments
                    .saturating_sub(victims.len())
                    .saturating_add(replacement_slots);
                total_planned_victims += victims.len();
                for index in chosen_indices.into_iter().rev() {
                    remaining.remove(index);
                }
                plans.push(ConsolidationPlan { victims });
            } else if let Some(&unpairable) = chosen_indices.first() {
                // This candidate cannot pair with any remaining candidate
                // within format limits; drop it from consideration and try the
                // remaining candidates.
                remaining.remove(unpairable);
            } else {
                break;
            }
        }
        epoch.pressure_candidates =
            if !plans.is_empty() || self.catalog_pressure(projected_segments) {
                remaining
            } else {
                Vec::new()
            };
        if !plans.is_empty() {
            let consolidated_ids: HashSet<Uuid> = plans
                .iter()
                .flat_map(|plan| plan.victims.iter().map(|victim| victim.segment_id))
                .collect();
            // Consolidation subsumes any rewrite that shares a victim; never
            // run both against the same segment in one epoch.
            epoch
                .rewrite_victims
                .retain(|reference| !consolidated_ids.contains(&reference.segment_id));
            epoch.rewrite_planned = !epoch.rewrite_victims.is_empty();
            epoch.consolidations_planned = plans;
        }
        // Keep confirmed dead bitsets needed by this wave, later waves'
        // remaining pressure candidates, and planned rewrite victims.
        let planned_ids: HashSet<Uuid> = epoch
            .consolidations_planned
            .iter()
            .flat_map(|plan| plan.victims.iter().map(|v| v.segment_id))
            .chain(
                epoch
                    .pressure_candidates
                    .iter()
                    .map(|(reference, ..)| reference.segment_id),
            )
            .chain(epoch.rewrite_victims.iter().map(|r| r.segment_id))
            .collect();
        epoch
            .planned_confirmed_dead_bits
            .retain(|id, _| planned_ids.contains(id));
    }

    /// Each segment's liveness summary under `marks` (the installed catalog's
    /// protected manifest block always retained) and the digest of its dead
    /// set, for one budget-bounded batch of segments: one pass over the mark
    /// runs answers the whole batch with O(1) hash-table probes per live ID
    /// without cloning segment ID vectors.
    fn retained_window<M: MarkSetQuery>(
        &self,
        epoch: &Epoch,
        blocks: &Arc<BlockStore>,
        marks: &M,
        selected: &[PayloadSegmentReference],
        stop: &AtomicBool,
    ) -> io::Result<Vec<WindowSegment>> {
        let mut window = Vec::with_capacity(selected.len());
        let mut lengths = Vec::with_capacity(selected.len());
        let store = blocks.payload_segment_store()?;
        for reference in selected {
            if stop.load(Ordering::Acquire) {
                return Err(would_block("online GC epoch stopped"));
            }
            let (block_ids, segment_lengths) =
                store.verified_index_block_ids_and_lengths(reference)?;
            window.push(block_ids);
            lengths.push(segment_lengths);
        }
        if stop.load(Ordering::Acquire) {
            return Err(would_block("online GC epoch stopped"));
        }
        let live_bits_per_segment = marks.live_bits_per_segment(&window)?;
        Ok(selected
            .iter()
            .zip(window.into_iter().zip(live_bits_per_segment).zip(lengths))
            .map(|(reference, ((block_ids, mut live_bits), lengths))| {
                let mut contains_protected_manifest = false;
                if let Some(protected) = epoch.capture.snapshot.payload_manifest_block_id {
                    if let Ok(position) = block_ids.binary_search(&protected) {
                        contains_protected_manifest = true;
                        live_bits[position >> 3] |= 1_u8 << (position & 7);
                    }
                }
                let digest = dead_set_digest_from_live_bits(&block_ids, &live_bits);
                let prev_bits = self.previous.segment_dead_bits.get(&reference.segment_id);
                let bitset_len = block_ids.len().div_ceil(8);
                let mut dead_bits = vec![0_u8; bitset_len];
                let mut confirmed_dead_bits = vec![0_u8; bitset_len];
                let mut confirmed_retained_blocks = 0_usize;
                let mut dead_blocks = 0_usize;
                let mut live_blocks = 0_usize;
                let mut confirmed_dead_blocks = 0_usize;
                let mut confirmed_dead_bytes = 0_u64;
                let mut confirmed_live_bytes = 0_u64;
                let mut total_dead_bytes = 0_u64;
                let mut total_live_bytes = 0_u64;
                for (pos, length) in lengths.into_iter().enumerate() {
                    let is_live_now = (live_bits[pos >> 3] & (1_u8 << (pos & 7))) != 0;
                    if is_live_now {
                        live_blocks += 1;
                        total_live_bytes += u64::from(length);
                        confirmed_retained_blocks += 1;
                        confirmed_live_bytes += u64::from(length);
                    } else {
                        dead_blocks += 1;
                        total_dead_bytes += u64::from(length);
                        dead_bits[pos >> 3] |= 1_u8 << (pos & 7);
                        let was_dead_prev = prev_bits
                            .and_then(|bits| bits.get(pos >> 3))
                            .is_some_and(|byte| (byte & (1_u8 << (pos & 7))) != 0);
                        if was_dead_prev {
                            confirmed_dead_blocks += 1;
                            confirmed_dead_bytes += u64::from(length);
                            confirmed_dead_bits[pos >> 3] |= 1_u8 << (pos & 7);
                        } else {
                            // First-mark dead only: retain safely until confirmed
                            // dead by a second consecutive mark (rule S1).
                            confirmed_retained_blocks += 1;
                            confirmed_live_bytes += u64::from(length);
                        }
                    }
                }
                WindowSegment {
                    confirmed_retained_blocks,
                    digest,
                    dead_bits,
                    confirmed_dead_bits,
                    dead_blocks,
                    confirmed_dead_blocks,
                    confirmed_dead_bytes,
                    confirmed_live_bytes,
                    total_dead_bytes,
                    total_live_bytes,
                    live_blocks,
                    contains_protected_manifest,
                }
            })
            .collect())
    }

    /// Reconstructs exact confirmed retained `BlockId`s for one planned Phase-4
    /// victim directly from its verified segment index and the confirmed dead
    /// bitset recorded during `scan_segment_window` (zero re-reads of
    /// `EpochMarks`).
    fn retained_ids_for_victim<M: MarkSetQuery>(
        &self,
        epoch: &Epoch,
        blocks: &Arc<BlockStore>,
        marks: &M,
        reference: &PayloadSegmentReference,
        stop: &AtomicBool,
    ) -> io::Result<Vec<BlockId>> {
        if stop.load(Ordering::Acquire) {
            return Err(would_block("online GC epoch stopped"));
        }
        let store = blocks.payload_segment_store()?;
        let (block_ids, _) = store.verified_index_block_ids_and_lengths(reference)?;
        let confirmed_dead_bits = if let Some(bits) =
            epoch.planned_confirmed_dead_bits.get(&reference.segment_id)
        {
            bits.clone()
        } else {
            let mut window =
                self.retained_window(epoch, blocks, marks, std::slice::from_ref(reference), stop)?;
            window
                .pop()
                .map(|segment| segment.confirmed_dead_bits)
                .unwrap_or_default()
        };
        let protected = epoch.capture.snapshot.payload_manifest_block_id;
        let mut retained = Vec::with_capacity(block_ids.len());
        for (pos, block_id) in block_ids.into_iter().enumerate() {
            let confirmed_dead = confirmed_dead_bits
                .get(pos >> 3)
                .is_some_and(|byte| (byte & (1_u8 << (pos & 7))) != 0);
            if !confirmed_dead || protected == Some(block_id) {
                retained.push(block_id);
            }
        }
        Ok(retained)
    }

    /// Plans reclamation over the whole installed catalog:
    /// 1. When `marks.mark_fingerprint()` matches the previous epoch, unchanged
    ///    immutable segments reuse their exact cached liveness summary in O(1)
    ///    (zero `EpochMarks` reads, zero segment index reads).
    /// 2. Uncached segments are scanned in budget-sized batches (bounded by
    ///    `self.budget.maximum_temporary_bytes`) using O(1) hash-table probes
    ///    instead of re-reading the full mark spill once every 16 segments.
    fn scan_segment_window<M: MarkSetQuery>(
        &self,
        epoch: &mut Epoch,
        blocks: &Arc<BlockStore>,
        marks: &M,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        let Some(manifest) = blocks.installed_payload_manifest()? else {
            return Ok(());
        };
        let manifest_segments_len = manifest.segments.len();
        let references = manifest.segments;
        let can_reuse_scan_cache = marks.mark_fingerprint().is_some()
            && marks.mark_fingerprint() == self.previous.mark_fingerprint;
        let curr_manifest_id = epoch.capture.snapshot.payload_manifest_block_id;
        // `PayloadManifest` blocks are written loose, so in the normal case
        // `catalogued_payload_segment` answers `None` in O(1) via the packed
        // filter / location table without false-positive hash-range overlaps.
        let curr_manifest_is_packed = match curr_manifest_id {
            Some(id) => blocks.catalogued_payload_segment(id)?.is_some(),
            None => false,
        };

        let mut uncached: Vec<PayloadSegmentReference> = Vec::new();
        let record_segment = |epoch: &mut Epoch,
                              reference: &PayloadSegmentReference,
                              segment: WindowSegment| {
            let WindowSegment {
                confirmed_retained_blocks,
                digest,
                dead_bits,
                confirmed_dead_bits,
                dead_blocks: dead,
                confirmed_dead_blocks,
                confirmed_dead_bytes,
                confirmed_live_bytes,
                total_dead_bytes,
                total_live_bytes,
                live_blocks,
                contains_protected_manifest,
            } = segment;
            epoch.segment_scan_cache_next.insert(
                reference.segment_id,
                CachedSegmentScan {
                    file_bytes: reference.file_bytes,
                    block_count: reference.block_count,
                    first_block_id: reference.first_block_id,
                    last_block_id: reference.last_block_id,
                    digest,
                    dead_bits: dead_bits.clone(),
                    dead_blocks: dead,
                    live_blocks,
                    total_dead_bytes,
                    total_live_bytes,
                    contains_protected_manifest,
                },
            );
            let confirmed = confirmed_dead_blocks > 0;
            if dead != 0 {
                epoch.segment_dead_next.insert(reference.segment_id, digest);
                epoch
                    .segment_dead_bits_next
                    .insert(reference.segment_id, dead_bits);
            }
            // Only count newly dead blocks as pending confirmation when
            // confirming them would actually make this segment eligible
            // for retirement, rewrite, or catalog-pressure consolidation.
            let unconfirmed_dead = dead > confirmed_dead_blocks;
            let actionable_when_confirmed = live_blocks == 0
                || (total_dead_bytes >= total_live_bytes
                    && total_live_bytes <= self.budget.maximum_temporary_bytes)
                || self.catalog_pressure(manifest_segments_len);
            if unconfirmed_dead && actionable_when_confirmed {
                epoch.has_confirmable_segment_work = true;
            }
            // Small segments are eligible under catalog pressure even when
            // they have unconfirmed first-mark-dead blocks: consolidation
            // copies `confirmed_retained_blocks` (rule S1), so unconfirmed
            // blocks are safely retained until a second mark confirms them.
            let is_pressure_candidate = self.catalog_pressure(manifest_segments_len)
                && (confirmed || reference.file_bytes <= self.budget.maximum_temporary_bytes / 4);
            if is_pressure_candidate {
                epoch.pressure_candidates.push((
                    *reference,
                    confirmed_retained_blocks,
                    confirmed_dead_blocks,
                    confirmed_live_bytes,
                ));
            }
            let is_rewrite_victim = confirmed
                && (confirmed_retained_blocks == 0
                    || (confirmed_dead_bytes >= confirmed_live_bytes
                        && confirmed_live_bytes <= self.budget.maximum_temporary_bytes));
            if is_rewrite_victim {
                epoch.rewrite_planned = true;
                epoch.rewrite_victims.push(*reference);
            }
            if is_pressure_candidate || is_rewrite_victim {
                epoch
                    .planned_confirmed_dead_bits
                    .insert(reference.segment_id, confirmed_dead_bits);
            }
        };

        for reference in &references {
            if stop.load(Ordering::Acquire) {
                return Err(would_block("online GC epoch stopped"));
            }
            let segment_clean = (can_reuse_scan_cache && !curr_manifest_is_packed)
                || (epoch.dirty_segments_valid
                    && epoch.covered_location_segments.get(&reference.segment_id)
                        == Some(reference)
                    && !epoch.dirty_segments.contains(&reference.segment_id));
            let cached_hit = if segment_clean {
                self.previous
                    .segment_scan_cache
                    .get(&reference.segment_id)
                    .filter(|cached| {
                        !cached.contains_protected_manifest
                            && cached.file_bytes == reference.file_bytes
                            && cached.block_count == reference.block_count
                            && cached.first_block_id == reference.first_block_id
                            && cached.last_block_id == reference.last_block_id
                            && (cached.dead_blocks == 0
                                || self.previous.segment_dead_bits.get(&reference.segment_id)
                                    == Some(&cached.dead_bits))
                    })
            } else {
                None
            };
            if let Some(cached) = cached_hit {
                // Live set for this segment is proven bit-for-bit identical to
                // the previous epoch, so every dead block in `cached.dead_bits`
                // is confirmed by two consecutive marks in O(1).
                let segment = WindowSegment {
                    confirmed_retained_blocks: cached.live_blocks,
                    digest: cached.digest,
                    dead_bits: cached.dead_bits.clone(),
                    confirmed_dead_bits: cached.dead_bits.clone(),
                    dead_blocks: cached.dead_blocks,
                    confirmed_dead_blocks: cached.dead_blocks,
                    confirmed_dead_bytes: cached.total_dead_bytes,
                    confirmed_live_bytes: cached.total_live_bytes,
                    total_dead_bytes: cached.total_dead_bytes,
                    total_live_bytes: cached.total_live_bytes,
                    live_blocks: cached.live_blocks,
                    contains_protected_manifest: false,
                };
                record_segment(epoch, reference, segment);
            } else {
                uncached.push(*reference);
            }
        }

        // Release dirty-tracking scratch maps immediately before scanning
        // uncached segments.
        epoch.dirty_segments = HashSet::new();
        epoch.covered_location_segments = HashMap::new();

        // Size uncached segment batches to `self.budget.maximum_temporary_bytes`
        // using the exact structural size per candidate across `window` +
        // `lengths` + borrowed `CandidateMarkIndex`.
        let max_blocks_per_batch = (self.budget.maximum_temporary_bytes
            / crate::backup_gc::WINDOW_CANDIDATE_STRUCTURAL_BYTES)
            .max(MAX_SEGMENT_BLOCKS as u64);
        let mut cursor = 0_usize;
        while cursor < uncached.len() {
            let mut end = cursor;
            let mut batch_blocks = 0_u64;
            while end < uncached.len() {
                let seg_blocks = u64::from(uncached[end].block_count);
                if end > cursor && batch_blocks.saturating_add(seg_blocks) > max_blocks_per_batch {
                    break;
                }
                batch_blocks = batch_blocks.saturating_add(seg_blocks);
                end += 1;
            }
            let selected = &uncached[cursor..end];
            let window = self.retained_window(epoch, blocks, marks, selected, stop)?;
            for (reference, segment) in selected.iter().zip(window) {
                record_segment(epoch, reference, segment);
            }
            cursor = end;
        }
        self.plan_consolidation(epoch, manifest_segments_len);
        Ok(())
    }

    fn delete_confirmed<D: OnlineGcDatabase>(
        &self,
        database: &Arc<Mutex<D>>,
        epoch: &mut Epoch,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        let blocks = Arc::clone(&epoch.capture.blocks);

        // Confirmed temporary files need no hold: the exact `.new-*` name
        // can only belong to the crashed writer that left it behind.
        if let Some(candidate) = epoch.confirmed_temp.take() {
            match blocks.remove_temporary_file(&candidate) {
                Ok(bytes) => {
                    epoch.temporary_files_removed += 1;
                    epoch.reclaimed_bytes += bytes;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }

        // A scan lane that failed ends the epoch before any catalog
        // publication, with the scan's first error.
        if let Some(error) = epoch.scan_failure.take() {
            return Err(error);
        }

        // The marks the scan planned with answer the victims' retained
        // blocks again here, one window at a time, so a plan holds only
        // segment references. Each window's digests must still match what
        // the scan confirmed; the marks are unchanged, so they always do.
        let Some(marks) = epoch.marks.take() else {
            return Ok(());
        };
        let reclaimed = self.reclaim_planned_segments(database, epoch, &blocks, &marks, stop);
        epoch.marks = Some(marks);
        reclaimed?;

        // Loose compaction: the scan packed every segment the format limits
        // closed; the trailing one packs here.
        if !epoch.deferred_foreground && !epoch.compaction_ids.is_empty() {
            self.pack_compaction_segment(database, epoch, &blocks, stop)?;
        }
        Ok(())
    }

    /// Catalog-pressure consolidation first (it subsumes rewrites sharing a
    /// victim, removed at planning), then every confirmed segment in catalog
    /// order: each is built off-mutex and published under its own hold, so
    /// temporary disk and memory stay one segment and one window.
    fn reclaim_planned_segments<D: OnlineGcDatabase, M: MarkSetQuery>(
        &self,
        database: &Arc<Mutex<D>>,
        epoch: &mut Epoch,
        blocks: &Arc<BlockStore>,
        marks: &M,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        // Reuse one paced `SingleFileHolds` across consolidation waves so
        // multi-wave pressure draining keeps the 50% authority-mutex duty rule
        // while draining past a single `MAX_DEFERRED_RETIREMENTS` window.
        let mut consolidation_holds = SingleFileHolds::new(blocks, Duration::ZERO, stop);
        let mut foreground = ForegroundYield::new(epoch.authority_admission.clone());
        'waves: loop {
            let planned_consolidations = std::mem::take(&mut epoch.consolidations_planned);
            if planned_consolidations.is_empty() {
                break;
            }
            let mut wave_consolidated = 0_u64;
            for plan in planned_consolidations {
                if stop.load(Ordering::Acquire) {
                    return Err(would_block("online GC epoch stopped"));
                }
                if foreground.yield_to_foreground() {
                    epoch.deferred_foreground = true;
                    break 'waves;
                }
                let mut retained_per_victim = Vec::with_capacity(plan.victims.len());
                for victim in &plan.victims {
                    if foreground.yield_to_foreground() {
                        epoch.deferred_foreground = true;
                        break 'waves;
                    }
                    retained_per_victim
                        .push(self.retained_ids_for_victim(epoch, blocks, marks, victim, stop)?);
                }
                let plan = ConsolidationPlanBuild {
                    victims: plan.victims,
                    retained_per_victim,
                };
                let built = self.build_consolidation_segment(blocks, &plan)?;
                let built_reference = built.as_ref().map(|built| built.1);
                let publish = consolidation_holds.attempt(database, |database| {
                    database.online_gc_finish_consolidation(
                        &plan.victims,
                        &plan.retained_per_victim,
                        built_reference,
                    )
                });
                match publish {
                    Ok(metrics) => {
                        epoch.reclaimed_bytes += metrics.retired_file_bytes;
                        epoch.consolidations += 1;
                        epoch.consolidated_victims += u64::from(metrics.victims);
                        wave_consolidated += 1;
                    }
                    Err(error) => {
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
                        ) {
                            if let Some((segment, _)) = built {
                                self.discard_built_segment(blocks, &segment);
                            }
                        } else {
                            return Err(error);
                        }
                    }
                }
            }
            let _ = blocks.sweep_deferred_segment_retirements(
                crate::payload_segment::segment_retirement_delay(),
            );
            if wave_consolidated == 0
                || stop.load(Ordering::Acquire)
                || epoch.pressure_candidates.len() < 2
            {
                break;
            }
            let current_segments = blocks
                .installed_payload_manifest()?
                .map_or(0, |manifest| manifest.segments.len());
            if !self.catalog_pressure(current_segments) {
                break;
            }
            self.plan_consolidation(epoch, current_segments);
        }
        if epoch.deferred_foreground {
            return Ok(());
        }
        epoch.pressure_candidates.clear();
        let rewrite_ids: HashSet<Uuid> = epoch
            .rewrite_victims
            .iter()
            .map(|reference| reference.segment_id)
            .collect();
        epoch
            .planned_confirmed_dead_bits
            .retain(|id, _| rewrite_ids.contains(id));

        let victims = std::mem::take(&mut epoch.rewrite_victims);
        for reference in &victims {
            if stop.load(Ordering::Acquire) {
                return Err(would_block("online GC epoch stopped"));
            }
            if foreground.yield_to_foreground() {
                epoch.deferred_foreground = true;
                return Ok(());
            }
            let confirmed_retained_ids =
                self.retained_ids_for_victim(epoch, blocks, marks, reference, stop)?;
            if confirmed_retained_ids.len() == reference.block_count as usize {
                continue;
            }
            // Segment rewrite: build off-mutex, publish under one hold.
            let built =
                self.build_replacement_segment(blocks, reference, &confirmed_retained_ids)?;
            let built_reference = built.as_ref().map(|built| built.1);
            let publish = publish_under_hold(database, blocks, stop, |database| {
                database.online_gc_finish_segment_reclaim(
                    reference.segment_id,
                    reference,
                    &confirmed_retained_ids,
                    built_reference,
                )
            });
            match publish {
                Ok(metrics) => {
                    epoch.reclaimed_bytes += metrics.retired_file_bytes;
                    if metrics.replacement_segment_id.is_some() {
                        epoch.segments_rewritten += 1;
                    } else {
                        epoch.segments_retired += 1;
                    }
                }
                Err(error) => {
                    // WouldBlock or NotFound (victim concurrently merged or
                    // replaced by pack adoption/history promotion) proves
                    // our replacement was never published, so discard the
                    // built segment and continue reclaiming the remaining
                    // victims without aborting the epoch.
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
                    ) {
                        if let Some((segment, _)) = built {
                            self.discard_built_segment(blocks, &segment);
                        }
                    } else {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    /// Compaction is optional work: it takes a catalog slot only while the
    /// catalog stays below the pressure floor afterwards, so it never
    /// consumes the slots history promotion and pack adoption need, nor
    /// creates pressure that consolidation would have to undo.
    fn compaction_has_catalog_slot(&self, blocks: &BlockStore) -> io::Result<bool> {
        let segments = blocks
            .installed_payload_manifest()?
            .map_or(0, |manifest| manifest.segments.len());
        Ok(!self.catalog_pressure(segments + 1))
    }

    /// Packs the open compaction segment (`epoch.compaction_ids`): built and
    /// verified off the authority mutex, published under one short hold
    /// through the physical publication lane, which returns once both CONTROL
    /// slots name the new catalog; then each loose copy goes under its own
    /// short hold (`remove_loose_copies`). `Ok(false)`
    /// ends this epoch's compaction without an error: no catalog slot is
    /// left below the pressure floor, or the hold, the publication lane or
    /// the catalog was contended. Only `WouldBlock` proves that nothing was
    /// published, so only then is the built file discarded; any other error
    /// may follow a durable publish (the rewrite path's rule).
    fn pack_compaction_segment<D: OnlineGcDatabase>(
        &self,
        database: &Arc<Mutex<D>>,
        epoch: &mut Epoch,
        blocks: &Arc<BlockStore>,
        stop: &AtomicBool,
    ) -> io::Result<bool> {
        let mut compaction_ids = std::mem::take(&mut epoch.compaction_ids);
        if stop.load(Ordering::Acquire) {
            return Err(would_block("online GC epoch stopped"));
        }
        if !self.compaction_has_catalog_slot(blocks)? {
            return Ok(false);
        }
        compaction_ids.sort_unstable();
        compaction_ids.dedup();
        let (segment, reference) = self.build_compaction_segment(blocks, &compaction_ids, stop)?;
        // The publish waits for a contended authority like every collector
        // hold, instead of discarding the segment it just built; its copies
        // then go in the same run, paced by the publish hold.
        let mut holds = SingleFileHolds::new(blocks, Duration::ZERO, stop);
        let publish = holds.attempt(database, |database| {
            if !self.compaction_has_catalog_slot(blocks)? {
                return Err(would_block(
                    "online GC compaction catalog reached the pressure floor",
                ));
            }
            database.online_gc_finish_compaction(&compaction_ids, reference)
        });
        match publish {
            Ok(metrics) => {
                epoch.compacted_blocks += u64::from(metrics.blocks_packed);
                epoch.compaction_segments += 1;
                self.remove_loose_copies(
                    database,
                    &mut holds,
                    compaction_ids
                        .iter()
                        .map(|&copy| (copy, metrics.segment_id)),
                    stop,
                )?;
                epoch.reclaimed_bytes += holds.removed.bytes_removed;
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                self.discard_built_segment(blocks, &segment);
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Unlinks loose copies of blocks that catalogued segments hold, one short
    /// hold per copy (`online_gc_remove_redundant_copy`) in the caller's run,
    /// whose `removed` counts them, then makes the last shard's unlinks
    /// durable: the copies of a segment `pack_compaction_segment` just
    /// published, or one shard's copies the scan found already catalogued (one
    /// run across the scan, so its pause also spans shards). A contended
    /// authority is waited for and `WouldBlock` (CONTROL slots briefly apart
    /// while a publication owns the lane) is retried; neither ends the batch,
    /// only a stop or an error, and a copy an ended batch leaves waits for the
    /// next scan. The copies are live
    /// in this epoch's mark, so none of them is a suspect the next epoch
    /// confirms from, and rule S10 needs no record of their unlinks.
    fn remove_loose_copies<D: OnlineGcDatabase>(
        &self,
        database: &Arc<Mutex<D>>,
        holds: &mut SingleFileHolds<'_>,
        copies: impl IntoIterator<Item = (BlockId, Uuid)>,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        let mut removed = Ok(());
        'copies: for (copy, segment_id) in copies {
            if let Err(error) = holds.sync_left_shard(copy) {
                removed = Err(error);
                break;
            }
            loop {
                if stop.load(Ordering::Acquire) {
                    removed = Err(would_block("online GC epoch stopped"));
                    break 'copies;
                }
                match holds.remove(database, copy, |database| {
                    database.online_gc_remove_redundant_copy(segment_id, copy)
                }) {
                    Ok(()) => break,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        removed = Err(error);
                        break 'copies;
                    }
                }
            }
        }
        let synced = holds.finish();
        removed.and(synced)
    }

    /// Unlinks one shard's confirmed loose victims, one short hold each in
    /// the scan's paced run: every hold decides the staged copy, the relink
    /// fence and both CONTROL slots again and reports the victim when it
    /// unlinked, or may have unlinked, its file (rule S10). A contended
    /// authority is waited for and a refused hold (a publication owns the
    /// physical lane) is retried after the run's backoff, as for redundant
    /// copies; only a stop or an error ends deletion, and the victims it
    /// leaves stay suspects that confirm again next epoch.
    fn delete_victims<D: OnlineGcDatabase>(
        &self,
        database: &Arc<Mutex<D>>,
        holds: &mut SingleFileHolds<'_>,
        victims: Vec<BlockId>,
        unlinked: &mut Vec<BlockId>,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        let mut deleted = Ok(());
        'victims: for victim in victims {
            if let Err(error) = holds.sync_left_shard(victim) {
                deleted = Err(error);
                break;
            }
            loop {
                if stop.load(Ordering::Acquire) {
                    deleted = Err(would_block("online GC epoch stopped"));
                    break 'victims;
                }
                match holds.remove(database, victim, |database| {
                    database.online_gc_delete_loose_victim(victim, unlinked)
                }) {
                    Ok(()) => break,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        deleted = Err(error);
                        break 'victims;
                    }
                }
            }
        }
        let synced = holds.finish();
        deleted.and(synced)
    }

    /// Builds the replacement segment off-mutex. Returns the built segment
    /// (kept open so the file cannot be reclaimed by a racing orphan scan)
    /// and its catalog reference; `None` for a fully-dead victim.
    fn build_replacement_segment(
        &self,
        blocks: &Arc<BlockStore>,
        reference: &PayloadSegmentReference,
        retained_ids: &[BlockId],
    ) -> io::Result<Option<(PayloadSegment, PayloadSegmentReference)>> {
        if retained_ids.is_empty() {
            return Ok(None);
        }
        let store = blocks.payload_segment_store()?;
        let retired_segment = store.open_segment(reference.segment_id)?;
        let replacement_id = Uuid::new_v4();
        let replacement = store.create(replacement_id, retained_ids.to_vec(), |block_id| {
            store
                .get_with_handle(&retired_segment, block_id)?
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "online reclaim source block is missing",
                    )
                })
        })?;
        let replacement_reference = PayloadSegmentReference::new(
            replacement.metadata(),
            replacement.first_block_id(),
            replacement.last_block_id(),
        )?;
        blocks.verify_payload_segment(&replacement_reference)?;
        Ok(Some((replacement, replacement_reference)))
    }

    /// Builds the consolidation replacement off-mutex: the union of every
    /// victim's retained blocks in one new segment (`None` when every
    /// victim is fully dead, which frees all their slots). Opens each victim
    /// with retained blocks once and reads payloads directly from it instead
    /// of repeating full catalog lookups per block.
    fn build_consolidation_segment(
        &self,
        blocks: &Arc<BlockStore>,
        plan: &ConsolidationPlanBuild,
    ) -> io::Result<Option<(PayloadSegment, PayloadSegmentReference)>> {
        let store = blocks.payload_segment_store()?;
        let total_retained: usize = plan.retained_per_victim.iter().map(Vec::len).sum();
        if total_retained == 0 {
            return Ok(None);
        }
        let mut opened_victims: Vec<PayloadSegment> = Vec::new();
        let mut source_by_id: HashMap<BlockId, usize> = HashMap::with_capacity(total_retained);
        let mut retained: Vec<BlockId> = Vec::with_capacity(total_retained);
        for (victim, victim_retained) in plan.victims.iter().zip(&plan.retained_per_victim) {
            if victim_retained.is_empty() {
                continue;
            }
            let source_idx = opened_victims.len();
            opened_victims.push(store.open_segment(victim.segment_id)?);
            for &block_id in victim_retained {
                if source_by_id.entry(block_id).or_insert(source_idx) == &source_idx {
                    retained.push(block_id);
                }
            }
        }
        retained.sort_unstable();
        retained.dedup();
        let segment_id = Uuid::new_v4();
        let segment = store.create(segment_id, retained, |block_id| {
            if let Some(&source_idx) = source_by_id.get(&block_id) {
                if let Some(payload) =
                    store.get_with_handle(&opened_victims[source_idx], block_id)?
                {
                    return Ok(payload);
                }
            }
            blocks.get_traversal(block_id)
        })?;
        drop(opened_victims);
        drop(source_by_id);
        let reference = PayloadSegmentReference::new(
            segment.metadata(),
            segment.first_block_id(),
            segment.last_block_id(),
        )?;
        blocks.verify_payload_segment(&reference)?;
        Ok(Some((segment, reference)))
    }

    fn build_compaction_segment(
        &self,
        blocks: &Arc<BlockStore>,
        sorted_ids: &[BlockId],
        stop: &AtomicBool,
    ) -> io::Result<(PayloadSegment, PayloadSegmentReference)> {
        let segment_id = Uuid::new_v4();
        let segment = blocks.payload_segment_store()?.create(
            segment_id,
            sorted_ids.to_vec(),
            |block_id| {
                if stop.load(Ordering::Acquire) {
                    return Err(would_block("online GC epoch stopped"));
                }
                blocks.get_traversal(block_id)
            },
        )?;
        let reference = PayloadSegmentReference::new(
            segment.metadata(),
            segment.first_block_id(),
            segment.last_block_id(),
        )?;
        blocks.verify_payload_segment(&reference)?;
        Ok((segment, reference))
    }

    /// Best-effort cleanup of a segment we built but never published; the
    /// file matches the orphan naming rules, so removal reuses them.
    fn discard_built_segment(&self, blocks: &Arc<BlockStore>, segment: &PayloadSegment) {
        let metadata = segment.metadata();
        let candidate = PayloadSegmentOrphanCandidate {
            file_name: format!("{}.pseg", metadata.segment_id.simple()),
            segment_id: Some(metadata.segment_id),
            file_bytes: metadata.file_bytes,
        };
        if let Ok(store) = blocks.payload_segment_store() {
            let _ = store.remove_orphan_file(&candidate);
        }
    }
}

/// Best-effort removal of the online collector's ephemeral per-epoch spill
/// runs. Only files the collector itself names are touched; anything else is
/// left in place. The BLAKE3-verified `subtree-cache` is preserved across
/// clean restarts so epoch 1 skips unchanged Merkle subtrees instead of
/// cold-walking the full tree.
pub(crate) fn wipe_work_directories(data_dir: &Path, vfs: &dyn Vfs) {
    let work = data_dir.join(WORK_DIRECTORY);
    for leaf in [
        MARKS_DIRECTORY,
        PREVIOUS_MARKS_DIRECTORY,
        SUSPECTS_DIRECTORIES[0],
        SUSPECTS_DIRECTORIES[1],
    ] {
        let runs = work.join(leaf).join("gc-runs");
        let Ok(entries) = vfs.read_directory(&runs) else {
            continue;
        };
        for path in entries {
            let removable = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_spill_entry_name);
            if removable {
                let _ = vfs.remove_file(&path);
            }
        }
        let _ = sync_directory_barrier(vfs, &runs);
    }
}

/// Health/metrics observer shared through `control_ops::ControlObservers`.
#[derive(Clone)]
pub struct OnlineGarbageCollectionObserver {
    handle: OnlineGarbageCollectionHandle,
    stopped: Arc<AtomicBool>,
}

impl OnlineGarbageCollectionObserver {
    pub fn metrics(&self) -> OnlineGarbageCollectionMetrics {
        self.handle.metrics()
    }

    pub fn require_healthy(&self) -> io::Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(io::Error::other(
                "online garbage collector stopped unexpectedly",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        handle: OnlineGarbageCollectionHandle,
        stopped: Arc<AtomicBool>,
    ) -> Self {
        Self { handle, stopped }
    }
}

/// Dedicated `tofu-db-online-gc` thread. The epoch's capture and every later
/// hold wait for the mutex (holds after the collector's duty pause), so the
/// foreground waits for at most one short hold (docs/TOFUDB_ONLINE_GC.md,
/// "Collector holds wait for the mutex", "The capture waits for the mutex").
pub struct OnlineGarbageCollectionDriver<D: OnlineGcDatabase = AuthorityDatabase> {
    stop: Arc<AtomicBool>,
    /// The owner's storage-reclaim task: a stop also raises its interrupt,
    /// the stop flag of the running epoch (`scheduler::SystemTaskWatch`).
    watch: Option<Arc<crate::scheduler::SystemTaskWatch>>,
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    observer: OnlineGarbageCollectionObserver,
    database: Arc<Mutex<D>>,
}

/// The cache/write-path budget fields a refresh may re-apply, in
/// `DaemonResourceBudget` order.
type ResourceBudgetKey = (usize, usize, usize, u64, u64, usize, usize);

/// Epoch-end budget refresh: cache sizes derive from the launch probe,
/// but host headroom at 03:00 need not match launch. Re-observe and
/// re-derive on the epoch cadence (never a timer of its own) and apply
/// only when a derived value actually changed — equality-triggered, so
/// no new threshold exists. Failures keep the last applied budget; the
/// next epoch retries.
fn refresh_resource_budgets<D: OnlineGcDatabase>(
    database: &Arc<Mutex<D>>,
    probe_path: &Option<std::path::PathBuf>,
    applied: &mut Option<ResourceBudgetKey>,
) {
    let Some(path) = probe_path else { return };
    let snapshot = crate::resource_probe::probe_launch_resources(path);
    let budget = crate::resource_probe::DaemonResourceBudget::from_snapshot_with_volume_class(
        snapshot,
        Some(crate::resource_probe::volume_class(path)),
    );
    let key: ResourceBudgetKey = (
        budget.block_cache_bytes,
        budget.entity_page_cache_bytes,
        budget.overlay_budget_bytes,
        budget.overlay_wal_watermark_bytes,
        budget.checkpoint_materialize_batch_bytes,
        budget.payload_segment_cache_bytes,
        budget.resident_projections_max_bytes,
    );
    if *applied == Some(key) {
        return;
    }
    let Ok(mut guard) = database.lock() else {
        return;
    };
    let Ok(authority) = guard.gc_database_mut() else {
        return;
    };
    authority.configure_resident_projections_budget(budget.resident_projections_max_bytes);
    if authority
        .configure_hot_data_caches(budget.block_cache_bytes, budget.entity_page_cache_bytes)
        .is_ok()
        && authority
            .configure_write_path_budgets(
                budget.overlay_budget_bytes,
                budget.overlay_wal_watermark_bytes,
                budget.checkpoint_materialize_batch_bytes,
                budget.payload_segment_cache_bytes,
            )
            .is_ok()
    {
        *applied = Some(key);
    }
}

/// Marks the observer stopped on every thread exit, panic included: a
/// panicked driver must read as unhealthy, not idle, until the supervisor
/// recycles the process (the loop's own store covers the graceful path).
struct DriverStoppedSignal(Arc<AtomicBool>);

impl Drop for DriverStoppedSignal {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct DriverExitSignal(Arc<(Mutex<bool>, Condvar)>);

impl Drop for DriverExitSignal {
    fn drop(&mut self) {
        let (done, cvar) = &*self.0;
        *done.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        cvar.notify_all();
    }
}

const DRIVER_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The block store whose first catalog location table the driver publishes:
/// the cached one while it lives (weak, so a replaced search index is not
/// kept alive), else resolved under a non-blocking hold.
fn catalog_location_store<D: OnlineGcDatabase>(
    cached: &mut Option<std::sync::Weak<crate::block::BlockStore>>,
    database: &Mutex<D>,
) -> Option<Arc<crate::block::BlockStore>> {
    if let Some(blocks) = cached.as_ref().and_then(std::sync::Weak::upgrade) {
        return Some(blocks);
    }
    let guard = database.try_lock().ok()?;
    let blocks = guard.gc_database().ok()?.block_store_shared();
    drop(guard);
    *cached = Some(Arc::downgrade(&blocks));
    Some(blocks)
}

/// Builds the store's first catalog location table and its packed filter
/// (unbuilt after a clean open, or saturated) off the authority mutex. Both
/// are read-path structures that reclaim nothing: cold packed reads, writer
/// dedupe probes and membership probes resolve through them
/// (docs/TOFUDB_BLOCK_READ_PATH.md). So they are built whether or not the
/// owner's storage-reclaim task holds epochs, and only the driver's own stop
/// ends a build, checked before every segment index it reads. A failed or
/// stopped build is retried at the next due check.
fn build_read_path<D: OnlineGcDatabase>(
    cached: &mut Option<std::sync::Weak<crate::block::BlockStore>>,
    database: &Mutex<D>,
    stop: &AtomicBool,
    pause_packed_filter_build: bool,
) {
    let Some(blocks) = catalog_location_store(cached, database) else {
        return;
    };
    let running = || {
        if stop.load(Ordering::Acquire) {
            return Err(would_block("online GC driver stopped"));
        }
        Ok(())
    };
    let _ = blocks.publish_first_catalog_locations(running);
    let _ = blocks.build_packed_filter_pausing(running, pause_packed_filter_build);
}
const DRIVER_STACK_BYTES: usize = 1024 * 1024;
pub(crate) const DRIVER_STOP_JOIN_BUDGET: Duration = Duration::from_secs(5);

impl<D: OnlineGcDatabase> OnlineGarbageCollectionDriver<D> {
    pub fn start(
        database: &Arc<Mutex<D>>,
        budget: AuthorityGarbageCollectionBudget,
        volume_pressure: bool,
    ) -> io::Result<Self> {
        Self::start_with_hold(database, budget, volume_pressure, None)
    }

    /// `start`, gated by the owner's storage-reclaim scheduler task when
    /// `watch` names it: while the task is disabled no epoch starts,
    /// doorbells included, and disabling it stops the running epoch
    /// (`scheduler::SystemTaskHolds`).
    pub(crate) fn start_with_hold(
        database: &Arc<Mutex<D>>,
        budget: AuthorityGarbageCollectionBudget,
        volume_pressure: bool,
        watch: Option<Arc<crate::scheduler::SystemTaskWatch>>,
    ) -> io::Result<Self> {
        let mut collector = OnlineGarbageCollector::new(budget);
        collector.defer_first_epoch(ONLINE_GC_BOOT_GRACE);
        Self::start_with_collector_and_hold(database, collector, volume_pressure, watch)
    }

    pub fn start_with_collector(
        database: &Arc<Mutex<D>>,
        collector: OnlineGarbageCollector,
        volume_pressure: bool,
    ) -> io::Result<Self> {
        Self::start_with_collector_and_hold(database, collector, volume_pressure, None)
    }

    pub(crate) fn start_with_collector_and_hold(
        database: &Arc<Mutex<D>>,
        mut collector: OnlineGarbageCollector,
        volume_pressure: bool,
        watch: Option<Arc<crate::scheduler::SystemTaskWatch>>,
    ) -> io::Result<Self> {
        let handle = collector.handle();
        let driver_slot = Arc::clone(&collector.driver_thread);
        let mut catalog_blocks = {
            let mut guard = database
                .lock()
                .map_err(|_| io::Error::other("authority mutex poisoned"))?;
            guard.install_gc_handle(handle.clone())?;
            // A search index still opening is resolved when an epoch is due.
            guard
                .gc_database()
                .ok()
                .map(|database| Arc::downgrade(&database.block_store_shared()))
        };
        let probe_path = {
            let guard = database
                .lock()
                .map_err(|_| io::Error::other("authority mutex poisoned"))?;
            guard.gc_volume_probe_path()
        };
        collector.note_volume_pressure(volume_pressure);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let thread = std::thread::Builder::new()
            .name("tofu-db-online-gc".to_owned())
            .stack_size(DRIVER_STACK_BYTES)
            .spawn({
                let stop = Arc::clone(&stop);
                let stopped = Arc::clone(&stopped);
                let done = Arc::clone(&done);
                let database = Arc::clone(database);
                let watch = watch.clone();
                let probe_path = probe_path.clone();
                move || {
                    let _stopped_signal = DriverStoppedSignal(stopped);
                    let _exit_signal = DriverExitSignal(done);
                    crate::fsync_stats::set_current_component(
                        crate::fsync_stats::COMPONENT_ONLINE_GC,
                    );
                    let pause_packed_filter_build = crate::block::packed_filter_build_pause_armed();
                    let mut reported_held = false;
                    let mut reported_pressure = volume_pressure;
                    let mut applied_resource_budget: Option<ResourceBudgetKey> = None;
                    // While epochs are held, the read-path builds keep the
                    // epoch timer's floors on a clock of their own: a held
                    // driver neither consumes a doorbell nor moves the
                    // cadence its epochs resume on.
                    let mut held_builds_due = collector.next_epoch_not_before;
                    loop {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        // While the owner's storage-reclaim task is disabled,
                        // or its row could not be read (read again here), no
                        // epoch starts, doorbells included.
                        if let Some(watch) = &watch {
                            watch.refresh_if_unread();
                        }
                        let held = watch.as_ref().is_some_and(|watch| watch.held());
                        if held != reported_held {
                            collector.note_held(held);
                            reported_held = held;
                        }
                        let now = Instant::now();
                        let mut next_due = if held {
                            if now >= held_builds_due {
                                build_read_path(
                                    &mut catalog_blocks,
                                    &database,
                                    &stop,
                                    pause_packed_filter_build,
                                );
                                crate::reclaim_thread_allocator_on_park();
                                let ended = Instant::now();
                                held_builds_due = (now + collector.min_epoch_interval)
                                    .max(ended + ended.saturating_duration_since(now));
                            }
                            held_builds_due
                        } else {
                            // A real write transaction while quiescent invalidates
                            // the idle backoff so reclamation runs as soon as the
                            // hard pacing floors (`min_epoch_interval` and 50% duty)
                            // allow, rather than waiting out a 1-hour idle interval.
                            if collector.settled_state.is_some()
                                && collector.state_change_signal().generation()
                                    != collector.settled_mutation_generation
                            {
                                collector.next_epoch_not_before =
                                    collector.next_epoch_not_before.min(now);
                            }
                            let floor = collector.pacing_floor();
                            let expedited = collector.has_expedite_request();
                            let timer_due = now >= collector.next_epoch_not_before;
                            let floor_passed = floor.is_none_or(|f| now >= f);
                            if floor_passed && (reported_pressure || expedited || timer_due) {
                                // Probe volume free space only on write-side/expedite wake,
                                // active pressure, or reached epoch deadline — never 4 Hz
                                // while idle.
                                if let Some(path) = &probe_path {
                                    if let Ok(free) = fs2::available_space(path) {
                                        let pressure = free
                                            < crate::resource_probe::MIN_WRITABLE_VOLUME_FREE_BYTES;
                                        if pressure != reported_pressure {
                                            collector.note_volume_pressure(pressure);
                                            reported_pressure = pressure;
                                        }
                                    }
                                }
                                if collector.should_run_now(reported_pressure)
                                    && !watch
                                        .as_ref()
                                        .is_some_and(|watch| watch.begin_epoch(&stop))
                                {
                                    // A disable published once the epoch has begun
                                    // stops it at its next stop check, like the
                                    // driver's stop.
                                    let epoch_stop: &AtomicBool = watch
                                        .as_deref()
                                        .map_or(&*stop, crate::scheduler::SystemTaskWatch::interrupt);
                                    // Built before the capture, so even an epoch whose
                                    // capture then defers under foreground contention
                                    // leaves the read path built.
                                    build_read_path(
                                        &mut catalog_blocks,
                                        &database,
                                        &stop,
                                        pause_packed_filter_build,
                                    );
                                    // Epoch errors are already accounted as deferred;
                                    // the driver stays alive and retries on cadence.
                                    let outcome = collector.run_epoch(&database, epoch_stop);
                                    refresh_resource_budgets(
                                        &database,
                                        &probe_path,
                                        &mut applied_resource_budget,
                                    );
                                    if !stop.load(Ordering::Acquire)
                                        && epoch_stop.load(Ordering::Acquire)
                                        && !matches!(
                                            outcome,
                                            Ok(OnlineGarbageCollectionOutcome::EpochComplete)
                                        )
                                    {
                                        crate::engine_log::info(
                                            "online_gc",
                                            &format!(
                                                "epoch=paused reason=scheduler-task system_key={}",
                                                crate::generated_storage_v2::ONLINE_GC_SCHEDULER_SYSTEM_KEY,
                                            ),
                                        );
                                    }
                                }
                            }
                            collector.next_due(reported_pressure)
                        };
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let watch_unread = watch.as_ref().is_some_and(|w| w.is_unread());
                        if !held && !watch_unread && collector.can_sleep_quiescently(reported_pressure)
                        {
                            // Sweep any parked segment retirements whose reader
                            // grace elapsed lock-free without running an epoch;
                            // if some are still within their grace window, wait
                            // only for that delay and sweep again before parking
                            // indefinitely at 0% CPU.
                            let still_parked =
                                catalog_location_store(&mut catalog_blocks, &database)
                                    .is_some_and(|blocks| {
                                        if blocks.has_parked_segment_retirements() {
                                            let _ = blocks.sweep_deferred_segment_retirements(
                                                crate::payload_segment::segment_retirement_delay(),
                                            );
                                        }
                                        blocks.has_parked_segment_retirements()
                                    });
                            // Release freed pages from this thread's mimalloc
                            // heap (including forced collection after bulk
                            // drops on other threads) before parking quiescent.
                            crate::reclaim_thread_allocator_on_park();
                            // True event-driven quiescent sleep: arm the flag
                            // and re-check every wake condition before parking
                            // so no concurrent write or doorbell can be missed.
                            collector.quiescent.store(true, Ordering::Release);
                            if !stop.load(Ordering::Acquire)
                                && !collector.has_expedite_request()
                                && collector.can_sleep_quiescently(reported_pressure)
                                && !watch.as_ref().is_some_and(|w| w.is_unread())
                            {
                                if still_parked {
                                    std::thread::park_timeout(
                                        crate::payload_segment::segment_retirement_delay(),
                                    );
                                } else {
                                    std::thread::park();
                                }
                            }
                            collector.quiescent.store(false, Ordering::Release);
                            continue;
                        }
                        if watch_unread {
                            next_due = next_due.min(Instant::now() + DRIVER_POLL_INTERVAL);
                        }
                        let wait = next_due.saturating_duration_since(Instant::now());
                        if !wait.is_zero() {
                            std::thread::park_timeout(wait);
                        }
                    }
                    // `_stopped_signal` marks the observer stopped on drop.
                }
            })?;
        if let Ok(mut slot) = driver_slot.lock() {
            *slot = Some(thread.thread().clone());
        }
        if handle.has_expedite_request() {
            thread.thread().unpark();
        }
        if let Some(watch) = &watch {
            watch.set_driver(thread.thread().clone());
        }
        Ok(Self {
            stop,
            watch,
            done,
            thread: Mutex::new(Some(thread)),
            observer: OnlineGarbageCollectionObserver { handle, stopped },
            database: Arc::clone(database),
        })
    }

    pub fn observer(&self) -> OnlineGarbageCollectionObserver {
        self.observer.clone()
    }

    pub(crate) fn signal_stop(&self) {
        // Set before the interrupt: `SystemTaskWatch::begin_epoch` relies on it.
        self.stop.store(true, Ordering::SeqCst);
        if let Some(watch) = &self.watch {
            watch.raise_for_stop();
        }
        if let Ok(guard) = self.thread.lock() {
            if let Some(thread) = guard.as_ref() {
                thread.thread().unpark();
            }
        }
    }

    pub fn stop_and_join(&self) -> io::Result<()> {
        self.signal_stop();
        let thread = self
            .thread
            .lock()
            .map_err(|_| io::Error::other("online driver thread lock poisoned"))?
            .take();
        if let Some(thread) = thread {
            // A run paused by its backoff or idle poll wakes immediately.
            thread.thread().unpark();
            // Bounded join: every epoch phase is crash-safe at any
            // interruption point, so a slow phase never stalls shutdown.
            let (done, cvar) = &*self.done;
            let guard = done.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (finished, _) = cvar
                .wait_timeout_while(guard, DRIVER_STOP_JOIN_BUDGET, |finished| !*finished)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !*finished {
                // Detach: the thread exits at its next phase boundary
                // and takes nothing the shutdown path still needs.
                return Ok(());
            }
            drop(finished);
            thread
                .join()
                .map_err(|_| io::Error::other("online GC driver panicked"))?;
        }
        // Spill runs are reconstructible scratch, never authority: wipe the
        // work directories so a graceful stop leaves no GC residue behind.
        if let Ok(database) = self.database.lock() {
            if let Ok(database) = database.gc_database() {
                let _ = database.wipe_online_gc_work_directories();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_fault;

#[cfg(test)]
mod tests_capture;
#[cfg(test)]
mod tests_fallback_slot;
#[cfg(test)]
mod tests_incremental_gc;
#[cfg(test)]
mod tests_listing;
#[cfg(test)]
mod tests_mark_cost;
#[cfg(test)]
mod tests_publication_window;
#[cfg(test)]
mod tests_rebirth;
#[cfg(test)]
mod tests_reclaim_throughput;
#[cfg(test)]
mod tests_redundant_copies;
#[cfg(test)]
mod tests_segment_reads;
#[cfg(test)]
mod tests_segment_reclaim;
#[cfg(test)]
mod tests_short_holds;
