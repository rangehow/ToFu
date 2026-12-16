//! Cross-epoch content-addressed Merkle subtree mark cache for online GC.
//!
//! Each entity page in TofuDB is content-addressed by its BLAKE3 [`BlockId`],
//! so the set of all blocks transitively reachable from an entity subtree root
//! (pages, semantic value references, blob manifests, blob chunks, stream
//! segments, plus persistent-root discovery tallies and deferred pin roots) is
//! a pure, immutable function of `(subtree_root, discover_persistent_roots)`.
//!
//! Storing each self-contained partition subtree's sorted unique `BlockId`s in
//! a process-local, BLAKE3-verified spill file under
//! `authority-gc/online/subtree-cache/gc-runs/spill.mark` lets subsequent GC
//! epochs skip every unchanged Merkle subtree in O(1) without re-reading its
//! pages or re-spilling its marks, while guaranteeing exact reachability under
//! content-addressed deduplication (shared blocks remain present in every
//! live subtree that references them).
//!
//! No tuning hyperparameters are introduced: spill compaction triggers at the
//! same 50% dead-to-live byte ratio (`dead_file_bytes >= live_file_bytes`)
//! used by payload segment reclamation.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use uuid::Uuid;

#[cfg(test)]
use crate::backup_gc::MarkMetrics;
use crate::backup_gc::SpillMarkSet;
use crate::block::BlockId;
use crate::entity::CachedSubtreeSummary;
use crate::vfs::{sync_all_barrier, sync_directory_barrier, FileKind, OpenRequest, Vfs, VfsFile};
use crate::FORMAT_VERSION;

pub(crate) const SUBTREE_CACHE_DIRECTORY: &str = "subtree-cache";
const SUBTREE_MAGIC: &[u8; 8] = b"TDBSUB01";
const SUBTREE_HEADER_BYTES: usize = 8 + 4 + 4;
const SUBTREE_FOOTER_BYTES: usize = 32;
const SHARDS: usize = u8::MAX as usize + 1;

/// Key for one cached immutable Merkle subtree.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct SubtreeCacheKey {
    pub root: BlockId,
    pub discover_persistent_roots: bool,
}

/// Optional per-shard index for subtrees with more IDs than shards (`> 256`),
/// allowing `live_for_shard` to read and verify only one shard's slice instead
/// of the entire subtree record.
#[derive(Clone, Debug)]
struct SubtreeShardIndex {
    shard_starts: [u32; SHARDS + 1],
    shard_digests: [[u8; 32]; SHARDS],
}

/// Verified read descriptor for one active subtree inside `spill.mark`.
#[derive(Clone, Debug)]
pub(crate) struct ActiveSubtreeRead {
    offset: u64,
    id_count: u32,
    digest: [u8; 32],
    shard_index: Option<Arc<SubtreeShardIndex>>,
}

impl ActiveSubtreeRead {
    fn encoded_bytes(&self) -> u64 {
        SUBTREE_HEADER_BYTES as u64 + u64::from(self.id_count) * 32 + SUBTREE_FOOTER_BYTES as u64
    }
}

#[derive(Clone, Debug)]
struct CachedSubtreeEntry {
    read: ActiveSubtreeRead,
    summary: CachedSubtreeSummary,
    raw_references: u64,
}

/// A newly walked, self-contained subtree ready to be persisted into
/// [`SubtreeMarkStore`] in one batched write/fsync at the end of `build_marks`.
pub(crate) struct PendingSubtreeWrite {
    pub summary: CachedSubtreeSummary,
    pub block_ids: Vec<BlockId>,
    pub raw_references: u64,
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn encode_header(id_count: u32) -> [u8; SUBTREE_HEADER_BYTES] {
    let mut header = [0_u8; SUBTREE_HEADER_BYTES];
    header[..8].copy_from_slice(SUBTREE_MAGIC);
    header[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&id_count.to_le_bytes());
    header
}

fn encode_subtree_record(sorted_unique_ids: &[BlockId]) -> io::Result<(Vec<u8>, [u8; 32])> {
    let count = u32::try_from(sorted_unique_ids.len())
        .map_err(|_| invalid_data("subtree cache id count overflow"))?;
    let total = SUBTREE_HEADER_BYTES + sorted_unique_ids.len() * 32 + SUBTREE_FOOTER_BYTES;
    let mut encoded = Vec::with_capacity(total);
    encoded.extend_from_slice(&encode_header(count));
    for id in sorted_unique_ids {
        encoded.extend_from_slice(&id.0);
    }
    let digest = *blake3::hash(&encoded).as_bytes();
    encoded.extend_from_slice(&digest);
    Ok((encoded, digest))
}

fn build_shard_index(sorted_unique_ids: &[BlockId]) -> Option<Arc<SubtreeShardIndex>> {
    if sorted_unique_ids.len() <= SHARDS {
        return None;
    }
    let mut shard_starts = [0_u32; SHARDS + 1];
    for id in sorted_unique_ids {
        shard_starts[usize::from(id.0[0]) + 1] += 1;
    }
    for shard in 0..SHARDS {
        shard_starts[shard + 1] += shard_starts[shard];
    }
    let shard_digests = std::array::from_fn(|shard| {
        let start = shard_starts[shard] as usize;
        let end = shard_starts[shard + 1] as usize;
        let mut hasher = blake3::Hasher::new();
        for id in &sorted_unique_ids[start..end] {
            hasher.update(&id.0);
        }
        *hasher.finalize().as_bytes()
    });
    Some(Arc::new(SubtreeShardIndex {
        shard_starts,
        shard_digests,
    }))
}

fn read_exact_at(file: &mut dyn VfsFile, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    file.read_exact_at(offset, bytes)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => invalid_data("subtree cache spill record is truncated"),
            _ => error,
        })
}

fn decode_verified_subtree_ids(
    encoded: &[u8],
    expected: &ActiveSubtreeRead,
) -> io::Result<Vec<BlockId>> {
    let expected_len = expected.encoded_bytes() as usize;
    if encoded.len() != expected_len {
        return Err(invalid_data("subtree cache record length mismatch"));
    }
    if encoded[..SUBTREE_HEADER_BYTES] != encode_header(expected.id_count) {
        return Err(invalid_data("subtree cache record header mismatch"));
    }
    let payload_end = encoded.len() - SUBTREE_FOOTER_BYTES;
    let footer = &encoded[payload_end..];
    if footer != expected.digest {
        return Err(invalid_data("subtree cache record footer mismatch"));
    }
    if blake3::hash(&encoded[..payload_end]).as_bytes() != &expected.digest {
        return Err(invalid_data("subtree cache record BLAKE3 mismatch"));
    }
    let mut ids = Vec::with_capacity(expected.id_count as usize);
    for chunk in encoded[SUBTREE_HEADER_BYTES..payload_end]
        .as_chunks::<32>()
        .0
    {
        let id = BlockId(*chunk);
        if ids.last().is_some_and(|previous| *previous >= id) {
            return Err(invalid_data(
                "subtree cache record IDs are not strictly sorted",
            ));
        }
        ids.push(id);
    }
    Ok(ids)
}

/// Process-local persistent spill store for content-addressed entity subtrees.
pub(crate) struct SubtreeMarkStore {
    instance_id: Uuid,
    directory: PathBuf,
    path: PathBuf,
    vfs: Arc<dyn Vfs>,
    entries: HashMap<SubtreeCacheKey, CachedSubtreeEntry>,
    file_len: u64,
    live_file_bytes: u64,
    dead_file_bytes: u64,
    spill_opened: bool,
}

impl Drop for SubtreeMarkStore {
    fn drop(&mut self) {
        let _ = self.cleanup_file();
    }
}

impl SubtreeMarkStore {
    pub(crate) fn initialize(cache_root: &Path, vfs: Arc<dyn Vfs>) -> io::Result<Self> {
        let directory = cache_root.join("gc-runs");
        if vfs.metadata(&directory)? != FileKind::Directory {
            return Err(invalid_data("subtree cache run path is not a directory"));
        }
        let instance_id = Uuid::new_v4();
        let path = directory.join(format!("run-subtree-{}.mark", instance_id.simple()));
        Ok(Self {
            instance_id,
            directory,
            path,
            vfs,
            entries: HashMap::new(),
            file_len: 0,
            live_file_bytes: 0,
            dead_file_bytes: 0,
            spill_opened: false,
        })
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn vfs(&self) -> Arc<dyn Vfs> {
        Arc::clone(&self.vfs)
    }

    /// Look up a cached subtree. A subtree walked with `discover == true`
    /// covers `discover == false` as well because it marks the exact same
    /// pages and semantic references.
    pub(crate) fn lookup(
        &self,
        root: BlockId,
        discover_persistent_roots: bool,
    ) -> Option<(SubtreeCacheKey, CachedSubtreeSummary)> {
        let exact = SubtreeCacheKey {
            root,
            discover_persistent_roots,
        };
        if let Some(entry) = self.entries.get(&exact) {
            return Some((exact, entry.summary.clone()));
        }
        if !discover_persistent_roots {
            let discovered = SubtreeCacheKey {
                root,
                discover_persistent_roots: true,
            };
            if let Some(entry) = self.entries.get(&discovered) {
                return Some((discovered, entry.summary.clone()));
            }
        }
        None
    }

    pub(crate) fn active_read(&self, key: SubtreeCacheKey) -> Option<(ActiveSubtreeRead, u64)> {
        self.entries
            .get(&key)
            .map(|entry| (entry.read.clone(), entry.raw_references))
    }

    /// Appends all newly walked, self-contained subtrees in one sequential
    /// write + single fsync barrier. Returns `(appended_keys, newly_written_bytes)`.
    pub(crate) fn append_batch(
        &mut self,
        pending: Vec<PendingSubtreeWrite>,
    ) -> io::Result<(Vec<(SubtreeCacheKey, ActiveSubtreeRead, u64)>, u64)> {
        if pending.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let mut batch_bytes = Vec::new();
        let mut staged: Vec<(SubtreeCacheKey, CachedSubtreeEntry)> =
            Vec::with_capacity(pending.len());
        let mut next_offset = self.file_len;
        let mut seen_in_batch = HashSet::new();

        for mut item in pending {
            let key = SubtreeCacheKey {
                root: item.summary.block_id,
                discover_persistent_roots: item.summary.discover_persistent_roots,
            };
            if self.entries.contains_key(&key) || !seen_in_batch.insert(key) {
                continue;
            }
            item.block_ids.sort_unstable();
            item.block_ids.dedup();
            let (encoded, digest) = encode_subtree_record(&item.block_ids)?;
            let id_count = u32::try_from(item.block_ids.len())
                .map_err(|_| invalid_data("subtree cache id count overflow"))?;
            let shard_index = build_shard_index(&item.block_ids);
            let encoded_len = encoded.len() as u64;
            let read = ActiveSubtreeRead {
                offset: next_offset,
                id_count,
                digest,
                shard_index,
            };
            batch_bytes.extend_from_slice(&encoded);
            next_offset = next_offset
                .checked_add(encoded_len)
                .ok_or_else(|| invalid_data("subtree cache offset overflow"))?;
            staged.push((
                key,
                CachedSubtreeEntry {
                    read,
                    summary: item.summary,
                    raw_references: item.raw_references,
                },
            ));
        }

        if staged.is_empty() {
            return Ok((Vec::new(), 0));
        }

        let start_offset = self.file_len;
        let written_bytes = batch_bytes.len() as u64;
        let first_open = !self.spill_opened;
        self.spill_opened = true;
        let mut file = self.vfs.open(
            &self.path,
            OpenRequest {
                write: true,
                create: true,
                ..OpenRequest::default()
            },
        )?;
        file.write_all_at(start_offset, &batch_bytes)?;
        sync_all_barrier(file.as_mut())?;
        drop(file);
        if first_open {
            sync_directory_barrier(self.vfs.as_ref(), &self.directory)?;
        }

        self.file_len = next_offset;
        self.live_file_bytes = self
            .live_file_bytes
            .checked_add(written_bytes)
            .ok_or_else(|| invalid_data("subtree cache live byte overflow"))?;

        let mut added = Vec::with_capacity(staged.len());
        for (key, entry) in staged {
            added.push((key, entry.read.clone(), entry.raw_references));
            self.entries.insert(key, entry);
        }
        Ok((added, written_bytes))
    }

    /// Evicts cached subtrees no longer referenced by the latest completed
    /// mark and compacts the spill file whenever dead bytes reach live bytes
    /// (same 50% live-ratio invariant as payload segment reclamation).
    pub(crate) fn retain_only(&mut self, active_keys: &HashSet<SubtreeCacheKey>) -> io::Result<()> {
        let mut evicted_bytes = 0_u64;
        self.entries.retain(|key, entry| {
            if active_keys.contains(key) {
                true
            } else {
                evicted_bytes = evicted_bytes.saturating_add(entry.read.encoded_bytes());
                false
            }
        });
        self.live_file_bytes = self.live_file_bytes.saturating_sub(evicted_bytes);
        self.dead_file_bytes = self.dead_file_bytes.saturating_add(evicted_bytes);

        if self.entries.is_empty() {
            if self.spill_opened {
                self.cleanup_file()?;
            }
            self.file_len = 0;
            self.live_file_bytes = 0;
            self.dead_file_bytes = 0;
            return Ok(());
        }

        if self.dead_file_bytes >= self.live_file_bytes && self.dead_file_bytes > 0 {
            self.compact_spill_file()?;
        }
        Ok(())
    }

    fn compact_spill_file(&mut self) -> io::Result<()> {
        let mut live_keys: Vec<(u64, SubtreeCacheKey)> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.read.offset, *key))
            .collect();
        live_keys.sort_unstable_by_key(|(offset, _)| *offset);

        let mut source = self.vfs.open(
            &self.path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )?;
        let next_id = Uuid::new_v4();
        let temp_path = self
            .directory
            .join(format!(".run-new-subtree-{}", next_id.simple()));
        let next_path = self
            .directory
            .join(format!("run-subtree-{}.mark", next_id.simple()));
        let _ = self.vfs.remove_file(&temp_path);
        let mut dest = self.vfs.open(
            &temp_path,
            OpenRequest {
                write: true,
                create: true,
                truncate: true,
                ..OpenRequest::default()
            },
        )?;

        let mut buf = Vec::new();
        let mut new_offsets = Vec::with_capacity(live_keys.len());
        let mut write_offset = 0_u64;
        for (_, key) in &live_keys {
            let entry = &self.entries[key];
            let len = entry.read.encoded_bytes() as usize;
            buf.resize(len, 0);
            read_exact_at(source.as_mut(), entry.read.offset, &mut buf)?;
            // Re-verify before copying so corruption is never carried forward.
            let payload_end = len - SUBTREE_FOOTER_BYTES;
            if buf[payload_end..] != entry.read.digest
                || blake3::hash(&buf[..payload_end]).as_bytes() != &entry.read.digest
            {
                drop(dest);
                let _ = self.vfs.remove_file(&temp_path);
                return Err(invalid_data(
                    "subtree cache record failed verification during compaction",
                ));
            }
            dest.write_all_at(write_offset, &buf)?;
            new_offsets.push((*key, write_offset));
            write_offset = write_offset
                .checked_add(len as u64)
                .ok_or_else(|| invalid_data("subtree cache compaction offset overflow"))?;
        }
        drop(source);
        sync_all_barrier(dest.as_mut())?;
        drop(dest);
        // Publish to a fresh generation path so `rename` never overwrites an
        // existing destination (portable across POSIX and `DeterministicVfs`),
        // then unlink the superseded generation.
        self.vfs.rename(&temp_path, &next_path)?;
        sync_directory_barrier(self.vfs.as_ref(), &self.directory)?;
        let old_path = std::mem::replace(&mut self.path, next_path);
        self.instance_id = next_id;
        match self.vfs.remove_file(&old_path) {
            Ok(()) => sync_directory_barrier(self.vfs.as_ref(), &self.directory)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        for (key, offset) in new_offsets {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.read.offset = offset;
            }
        }
        self.file_len = write_offset;
        self.live_file_bytes = write_offset;
        self.dead_file_bytes = 0;
        self.spill_opened = true;
        Ok(())
    }

    fn cleanup_file(&mut self) -> io::Result<()> {
        if !self.spill_opened {
            return Ok(());
        }
        self.spill_opened = false;
        match self.vfs.remove_file(&self.path) {
            Ok(()) => sync_directory_barrier(self.vfs.as_ref(), &self.directory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

/// Complete live mark set for one online GC epoch:
/// - `delta`: spine pages, newly-walked incomplete subtrees, history, manifests,
///   and WAL/publication-window block IDs;
/// - `subtrees`: active immutable subtree descriptors inside the cross-epoch
///   [`SubtreeMarkStore`].
pub(crate) struct EpochMarks {
    delta: SpillMarkSet,
    subtree_spill_path: Option<PathBuf>,
    subtree_vfs: Option<Arc<dyn Vfs>>,
    active_subtrees: Vec<ActiveSubtreeRead>,
    #[cfg_attr(not(test), allow(dead_code))]
    subtree_references: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    subtree_new_spill_bytes: u64,
    /// When a read fails due to spill corruption, marks the shared cache for
    /// invalidation so the next epoch rebuilds cleanly from source blocks.
    cache_slot: Option<Arc<Mutex<Option<SubtreeMarkStore>>>>,
}

impl EpochMarks {
    pub(crate) fn from_delta_only(delta: SpillMarkSet) -> Self {
        Self {
            delta,
            subtree_spill_path: None,
            subtree_vfs: None,
            active_subtrees: Vec::new(),
            subtree_references: 0,
            subtree_new_spill_bytes: 0,
            cache_slot: None,
        }
    }

    pub(crate) fn new(
        delta: SpillMarkSet,
        subtree_spill_path: Option<PathBuf>,
        subtree_vfs: Option<Arc<dyn Vfs>>,
        mut active_subtrees: Vec<ActiveSubtreeRead>,
        subtree_references: u64,
        subtree_new_spill_bytes: u64,
        cache_slot: Option<Arc<Mutex<Option<SubtreeMarkStore>>>>,
    ) -> Self {
        // Sort by file offset so sequential segment scans read `spill.mark` in
        // strictly ascending file order.
        active_subtrees.sort_unstable_by_key(|entry| entry.offset);
        Self {
            delta,
            subtree_spill_path,
            subtree_vfs,
            active_subtrees,
            subtree_references,
            subtree_new_spill_bytes,
            cache_slot,
        }
    }

    #[cfg(test)]
    pub(crate) fn finish(&mut self) -> io::Result<MarkMetrics> {
        let delta_metrics = self.delta.finish()?;
        Ok(MarkMetrics {
            references: delta_metrics
                .references
                .saturating_add(self.subtree_references),
            run_count: delta_metrics.run_count,
            spill_bytes: delta_metrics
                .spill_bytes
                .saturating_add(self.subtree_new_spill_bytes),
        })
    }

    pub(crate) fn live_for_shard(&self, shard: u8) -> io::Result<Vec<BlockId>> {
        let mut live = self.delta.live_for_shard(shard)?;
        if self.active_subtrees.is_empty() {
            return Ok(live);
        }
        let (Some(path), Some(vfs)) = (&self.subtree_spill_path, &self.subtree_vfs) else {
            return Ok(live);
        };
        let result = (|| -> io::Result<()> {
            let mut file = vfs.open(
                path,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )?;
            let shard_idx = usize::from(shard);
            let mut header = [0_u8; SUBTREE_HEADER_BYTES];
            let mut bytes = Vec::new();
            for entry in &self.active_subtrees {
                if let Some(index) = &entry.shard_index {
                    let start = index.shard_starts[shard_idx] as usize;
                    let end = index.shard_starts[shard_idx + 1] as usize;
                    if start == end {
                        continue;
                    }
                    read_exact_at(file.as_mut(), entry.offset, &mut header)?;
                    if header != encode_header(entry.id_count) {
                        return Err(invalid_data("subtree cache header mismatch"));
                    }
                    let slice_bytes = (end - start) * 32;
                    bytes.resize(slice_bytes, 0);
                    read_exact_at(
                        file.as_mut(),
                        entry.offset + SUBTREE_HEADER_BYTES as u64 + (start as u64) * 32,
                        &mut bytes,
                    )?;
                    if blake3::hash(&bytes).as_bytes() != &index.shard_digests[shard_idx] {
                        return Err(invalid_data("subtree cache shard BLAKE3 mismatch"));
                    }
                    for chunk in bytes.as_chunks::<32>().0 {
                        live.push(BlockId(*chunk));
                    }
                } else {
                    let total_len = entry.encoded_bytes() as usize;
                    bytes.resize(total_len, 0);
                    read_exact_at(file.as_mut(), entry.offset, &mut bytes)?;
                    let ids = decode_verified_subtree_ids(&bytes, entry)?;
                    for id in ids {
                        if id.0[0] == shard {
                            live.push(id);
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.invalidate_shared_cache();
            return Err(error);
        }
        live.sort_unstable();
        live.dedup();
        Ok(live)
    }

    #[cfg(test)]
    pub(crate) fn retain_live_ids(&self, block_ids: &mut Vec<BlockId>) -> io::Result<()> {
        self.retain_live_ids_per_segment(std::slice::from_mut(block_ids))
    }

    pub(crate) fn retain_live_ids_per_segment(
        &self,
        segments: &mut [Vec<BlockId>],
    ) -> io::Result<()> {
        if segments.iter().all(Vec::is_empty) {
            return Ok(());
        }
        if self.active_subtrees.is_empty() {
            return self.delta.retain_live_ids_per_segment(segments);
        }
        // Intersect with delta marks first on a copy of each segment, then
        // check remaining unmatched IDs against the verified active subtrees.
        let mut retained = segments
            .iter()
            .map(|ids| vec![false; ids.len()])
            .collect::<Vec<_>>();
        let mut delta_hits = segments.to_vec();
        self.delta.retain_live_ids_per_segment(&mut delta_hits)?;
        let mut remaining_unmarked: Vec<usize> = segments.iter().map(Vec::len).collect();
        for ((orig, hits), (flags, remaining)) in segments
            .iter()
            .zip(&delta_hits)
            .zip(retained.iter_mut().zip(remaining_unmarked.iter_mut()))
        {
            let mut pos = 0_usize;
            for hit in hits {
                while pos < orig.len() && orig[pos] < *hit {
                    pos += 1;
                }
                if pos < orig.len() && orig[pos] == *hit {
                    if !flags[pos] {
                        flags[pos] = true;
                        *remaining -= 1;
                    }
                    pos += 1;
                }
            }
        }

        if remaining_unmarked.iter().any(|&rem| rem > 0) {
            let (Some(path), Some(vfs)) = (&self.subtree_spill_path, &self.subtree_vfs) else {
                return Err(invalid_data(
                    "subtree cache path missing for active subtrees",
                ));
            };
            let result = (|| -> io::Result<()> {
                let mut file = vfs.open(
                    path,
                    OpenRequest {
                        read: true,
                        ..OpenRequest::default()
                    },
                )?;
                let mut encoded = Vec::new();
                for entry in &self.active_subtrees {
                    if remaining_unmarked.iter().all(|&rem| rem == 0) {
                        break;
                    }
                    let total_len = entry.encoded_bytes() as usize;
                    encoded.resize(total_len, 0);
                    read_exact_at(file.as_mut(), entry.offset, &mut encoded)?;
                    let live_ids = decode_verified_subtree_ids(&encoded, entry)?;
                    for ((block_ids, flags), remaining) in segments
                        .iter()
                        .zip(retained.iter_mut())
                        .zip(remaining_unmarked.iter_mut())
                    {
                        if *remaining == 0 {
                            continue;
                        }
                        let mut candidate = 0_usize;
                        for live_id in &live_ids {
                            while candidate < block_ids.len() && block_ids[candidate] < *live_id {
                                candidate += 1;
                            }
                            if candidate == block_ids.len() {
                                break;
                            }
                            if block_ids[candidate] == *live_id {
                                if !flags[candidate] {
                                    flags[candidate] = true;
                                    *remaining -= 1;
                                }
                                candidate += 1;
                            }
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                self.invalidate_shared_cache();
                return Err(error);
            }
        }

        for (block_ids, flags) in segments.iter_mut().zip(retained) {
            let mut index = 0_usize;
            block_ids.retain(|_| {
                let keep = flags[index];
                index += 1;
                keep
            });
        }
        Ok(())
    }

    pub(crate) fn cleanup(&self) -> io::Result<()> {
        // Only remove the per-epoch delta spill; the cross-epoch subtree cache
        // survives across epochs and is wiped on daemon start/stop.
        self.delta.cleanup()
    }

    fn invalidate_shared_cache(&self) {
        if let Some(slot) = &self.cache_slot {
            if let Ok(mut guard) = slot.lock() {
                *guard = None;
            }
        }
    }
}
