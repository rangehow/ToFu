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
use crate::backup_gc::{CandidateMarkIndex, SpillMarkSet, IDS_PER_RUN};
use crate::block::BlockId;
use crate::entity::CachedSubtreeSummary;
use crate::vfs::{sync_all_barrier, sync_directory_barrier, FileKind, OpenRequest, Vfs, VfsFile};
use crate::FORMAT_VERSION;

pub(crate) const SUBTREE_CACHE_DIRECTORY: &str = "subtree-cache";
const SUBTREE_MAGIC: &[u8; 8] = b"TDBSUB01";
const SUBTREE_HEADER_BYTES: usize = 8 + 4 + 4;
const SUBTREE_FOOTER_BYTES: usize = 32;
/// Coalesced sequential read buffer ceiling derived from the spill run size
/// (`IDS_PER_RUN * 32` = 2 MiB; reuses `backup_gc::IDS_PER_RUN`, zero new knobs).
const SUBTREE_COALESCE_READ_BYTES: usize = IDS_PER_RUN * 32;

/// Key for one cached immutable Merkle subtree.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct SubtreeCacheKey {
    pub root: BlockId,
    pub discover_persistent_roots: bool,
}

/// Verified read descriptor for one active subtree inside `spill.mark`.
#[derive(Clone, Debug)]
pub(crate) struct ActiveSubtreeRead {
    offset: u64,
    id_count: u32,
    digest: [u8; 32],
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

#[derive(Clone, Debug)]
struct CachedInternalNode {
    summary: CachedSubtreeSummary,
    children: Vec<SubtreeCacheKey>,
}

/// A newly walked, self-contained Level-0/1 subtree ready to be persisted into
/// [`SubtreeMarkStore`] in one batched write/fsync at the end of `build_marks`.
pub(crate) struct PendingSubtreeWrite {
    pub summary: CachedSubtreeSummary,
    pub block_ids: Vec<BlockId>,
    pub raw_references: u64,
}

/// A newly walked higher internal node (`level >= 2`) ready to enter the
/// in-memory hierarchical Merkle index of [`SubtreeMarkStore`].
pub(crate) struct PendingInternalNode {
    pub summary: CachedSubtreeSummary,
    pub children: Vec<SubtreeCacheKey>,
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

fn read_exact_at(file: &mut dyn VfsFile, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    file.read_exact_at(offset, bytes)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => invalid_data("subtree cache spill record is truncated"),
            _ => error,
        })
}

fn verify_subtree_payload_slice<'a>(
    encoded: &'a [u8],
    expected: &ActiveSubtreeRead,
) -> io::Result<&'a [u8]> {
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
    let payload = &encoded[SUBTREE_HEADER_BYTES..payload_end];
    let chunks = payload.as_chunks::<32>().0;
    for pair in chunks.windows(2) {
        if pair[0] >= pair[1] {
            return Err(invalid_data(
                "subtree cache record IDs are not strictly sorted",
            ));
        }
    }
    Ok(payload)
}

/// Process-local persistent spill store for content-addressed entity subtrees,
/// paired with an in-memory hierarchical index of higher internal pages
/// (`level >= 2`) so unchanged roots/upper branches skip in O(1) without
/// duplicating `BlockId`s on disk.
pub(crate) struct SubtreeMarkStore {
    instance_id: Uuid,
    /// Monotonically bumped before every mutation (`append_batch`/`retain_only`)
    /// so `OnlineGarbageCollector` can prove whether `SubtreeMarkStore` still
    /// matches the exact state of `PreviousEpoch::segment_scan_cache`.
    epoch_seq: u64,
    directory: PathBuf,
    path: PathBuf,
    vfs: Arc<dyn Vfs>,
    entries: HashMap<SubtreeCacheKey, CachedSubtreeEntry>,
    internal_nodes: HashMap<SubtreeCacheKey, CachedInternalNode>,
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
            epoch_seq: 0,
            directory,
            path,
            vfs,
            entries: HashMap::new(),
            internal_nodes: HashMap::new(),
            file_len: 0,
            live_file_bytes: 0,
            dead_file_bytes: 0,
            spill_opened: false,
        })
    }

    pub(crate) fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    pub(crate) fn epoch_seq(&self) -> u64 {
        self.epoch_seq
    }

    pub(crate) fn bump_epoch_seq(&mut self) {
        self.epoch_seq = self.epoch_seq.wrapping_add(1);
    }

    pub(crate) fn contains_leaf(&self, key: &SubtreeCacheKey) -> bool {
        self.entries.contains_key(key)
    }

    /// Returns verified read descriptors for all currently cached leaf subtrees
    /// NOT present in `active_leaf_keys` (i.e. `L_{N-1} \ L_N`), sorted in
    /// ascending spill-file offset order for coalesced sequential reading.
    pub(crate) fn evicted_reads(
        &self,
        active_leaf_keys: &HashSet<SubtreeCacheKey>,
    ) -> Vec<ActiveSubtreeRead> {
        let mut evicted: Vec<ActiveSubtreeRead> = self
            .entries
            .iter()
            .filter(|(key, _)| !active_leaf_keys.contains(key))
            .map(|(_, entry)| entry.read.clone())
            .collect();
        evicted.sort_unstable_by_key(|read| read.offset);
        evicted
    }

    /// Streams verified `BlockId`s from a sorted slice of `ActiveSubtreeRead`
    /// descriptors using 2 MiB coalesced reads. Stops early when `visit`
    /// returns `Ok(false)`.
    pub(crate) fn visit_subtrees(
        &self,
        reads: &[ActiveSubtreeRead],
        mut visit: impl FnMut(BlockId) -> io::Result<bool>,
    ) -> io::Result<()> {
        if reads.is_empty() || !self.spill_opened {
            return Ok(());
        }
        let mut file = self.vfs.open(
            &self.path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )?;
        let mut buf = Vec::new();
        let mut idx = 0_usize;
        while idx < reads.len() {
            let first = &reads[idx];
            let span_start = first.offset;
            let mut span_end = first.offset + first.encoded_bytes();
            let mut end_idx = idx + 1;
            while end_idx < reads.len() {
                let next = &reads[end_idx];
                if next.offset != span_end {
                    break;
                }
                let next_len = next.encoded_bytes();
                if (span_end - span_start).saturating_add(next_len)
                    > SUBTREE_COALESCE_READ_BYTES as u64
                {
                    break;
                }
                span_end += next_len;
                end_idx += 1;
            }
            buf.resize((span_end - span_start) as usize, 0);
            read_exact_at(file.as_mut(), span_start, &mut buf)?;
            let mut cursor = 0_usize;
            for entry in &reads[idx..end_idx] {
                let rec_len = entry.encoded_bytes() as usize;
                let payload = verify_subtree_payload_slice(&buf[cursor..cursor + rec_len], entry)?;
                for chunk in payload.as_chunks::<32>().0 {
                    if !visit(BlockId(*chunk))? {
                        return Ok(());
                    }
                }
                cursor += rec_len;
            }
            idx = end_idx;
        }
        Ok(())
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

    /// Look up a cached subtree or internal summary. A node walked with
    /// `discover == true` covers `discover == false` as well because it marks
    /// the exact same pages and semantic references.
    pub(crate) fn lookup(
        &self,
        root: BlockId,
        discover_persistent_roots: bool,
    ) -> Option<(SubtreeCacheKey, CachedSubtreeSummary)> {
        let exact = SubtreeCacheKey {
            root,
            discover_persistent_roots,
        };
        if let Some(node) = self.internal_nodes.get(&exact) {
            return Some((exact, node.summary.clone()));
        }
        if let Some(entry) = self.entries.get(&exact) {
            return Some((exact, entry.summary.clone()));
        }
        if !discover_persistent_roots {
            let discovered = SubtreeCacheKey {
                root,
                discover_persistent_roots: true,
            };
            if let Some(node) = self.internal_nodes.get(&discovered) {
                return Some((discovered, node.summary.clone()));
            }
            if let Some(entry) = self.entries.get(&discovered) {
                return Some((discovered, entry.summary.clone()));
            }
        }
        None
    }

    /// Expands a set of reused cache hits (which may include higher `level >= 2`
    /// internal nodes and/or Level-0/1 leaf subtrees) into the exact active
    /// `(leaf_keys, internal_keys)` sets, invoking `visit_internal_page` for
    /// every skipped internal page `BlockId` so it is recorded in `delta`.
    pub(crate) fn expand_active_keys(
        &self,
        reused_roots: &[SubtreeCacheKey],
        mut visit_internal_page: impl FnMut(BlockId) -> io::Result<()>,
    ) -> io::Result<(HashSet<SubtreeCacheKey>, HashSet<SubtreeCacheKey>)> {
        let mut active_leaf_keys = HashSet::new();
        let mut active_internal_keys = HashSet::new();
        let mut stack: Vec<SubtreeCacheKey> = reused_roots.to_vec();
        while let Some(key) = stack.pop() {
            if let Some(node) = self.internal_nodes.get(&key) {
                if active_internal_keys.insert(key) {
                    visit_internal_page(node.summary.block_id)?;
                    stack.extend(node.children.iter().copied());
                }
            } else if self.entries.contains_key(&key) {
                active_leaf_keys.insert(key);
            }
        }
        Ok((active_leaf_keys, active_internal_keys))
    }

    /// Inserts newly walked complete Level >= 2 internal nodes (in ascending
    /// level order so children are always active before parents).
    pub(crate) fn insert_internals(
        &mut self,
        mut pending: Vec<PendingInternalNode>,
        active_leaf_keys: &HashSet<SubtreeCacheKey>,
        active_internal_keys: &mut HashSet<SubtreeCacheKey>,
    ) {
        pending.sort_unstable_by_key(|node| node.summary.level);
        for node in pending {
            let key = SubtreeCacheKey {
                root: node.summary.block_id,
                discover_persistent_roots: node.summary.discover_persistent_roots,
            };
            let all_children_active = !node.children.is_empty()
                && node.children.iter().all(|child| {
                    active_leaf_keys.contains(child) || active_internal_keys.contains(child)
                });
            if !all_children_active {
                continue;
            }
            active_internal_keys.insert(key);
            self.internal_nodes
                .entry(key)
                .or_insert(CachedInternalNode {
                    summary: node.summary,
                    children: node.children,
                });
        }
    }

    pub(crate) fn active_read(&self, key: SubtreeCacheKey) -> Option<(ActiveSubtreeRead, u64)> {
        self.entries
            .get(&key)
            .map(|entry| (entry.read.clone(), entry.raw_references))
    }

    /// Appends all newly walked, self-contained subtrees in bounded coalesced
    /// chunks + a single fsync barrier, dropping each item's `block_ids` as it
    /// is encoded so cold-mark memory stays bounded. Returns
    /// `(appended_keys, newly_written_bytes)`.
    pub(crate) fn append_batch(
        &mut self,
        pending: Vec<PendingSubtreeWrite>,
    ) -> io::Result<(Vec<(SubtreeCacheKey, ActiveSubtreeRead, u64)>, u64)> {
        if pending.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let mut staged: Vec<(SubtreeCacheKey, CachedSubtreeEntry)> =
            Vec::with_capacity(pending.len());
        let mut next_offset = self.file_len;
        let mut seen_in_batch = HashSet::new();
        let mut chunk_buf: Vec<u8> = Vec::new();
        let mut chunk_offset = self.file_len;
        let mut file: Option<Box<dyn VfsFile>> = None;
        let first_open = !self.spill_opened;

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
            drop(item.block_ids);
            let encoded_len = encoded.len() as u64;
            let read = ActiveSubtreeRead {
                offset: next_offset,
                id_count,
                digest,
            };
            if !chunk_buf.is_empty()
                && chunk_buf.len().saturating_add(encoded.len()) > SUBTREE_COALESCE_READ_BYTES
            {
                let opened = match file.as_deref_mut() {
                    Some(existing) => existing,
                    None => {
                        self.spill_opened = true;
                        let opened = self.vfs.open(
                            &self.path,
                            OpenRequest {
                                write: true,
                                create: true,
                                ..OpenRequest::default()
                            },
                        )?;
                        file.insert(opened).as_mut()
                    }
                };
                opened.write_all_at(chunk_offset, &chunk_buf)?;
                chunk_offset = chunk_offset
                    .checked_add(chunk_buf.len() as u64)
                    .ok_or_else(|| invalid_data("subtree cache offset overflow"))?;
                chunk_buf.clear();
            }
            chunk_buf.extend_from_slice(&encoded);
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

        let written_bytes = next_offset - self.file_len;
        let mut opened = match file {
            Some(existing) => existing,
            None => {
                self.spill_opened = true;
                self.vfs.open(
                    &self.path,
                    OpenRequest {
                        write: true,
                        create: true,
                        ..OpenRequest::default()
                    },
                )?
            }
        };
        if !chunk_buf.is_empty() {
            opened.write_all_at(chunk_offset, &chunk_buf)?;
        }
        drop(chunk_buf);
        sync_all_barrier(opened.as_mut())?;
        drop(opened);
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

    /// Evicts cached subtrees and internal summaries no longer referenced by
    /// the latest completed mark and compacts the spill file whenever dead
    /// bytes reach live bytes (same 50% live-ratio invariant as payload
    /// segment reclamation).
    pub(crate) fn retain_only(
        &mut self,
        active_leaf_keys: &HashSet<SubtreeCacheKey>,
        active_internal_keys: &HashSet<SubtreeCacheKey>,
    ) -> io::Result<()> {
        self.internal_nodes
            .retain(|key, _| active_internal_keys.contains(key));
        let mut evicted_bytes = 0_u64;
        self.entries.retain(|key, entry| {
            if active_leaf_keys.contains(key) {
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
            self.entries = HashMap::new();
            self.internal_nodes = HashMap::new();
            self.file_len = 0;
            self.live_file_bytes = 0;
            self.dead_file_bytes = 0;
            return Ok(());
        }
        if self.entries.capacity() > self.entries.len().saturating_mul(4) {
            self.entries.shrink_to_fit();
        }
        if self.internal_nodes.capacity() > self.internal_nodes.len().saturating_mul(4) {
            self.internal_nodes.shrink_to_fit();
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

    #[cfg(test)]
    pub(crate) fn internal_entry_count(&self) -> usize {
        self.internal_nodes.len()
    }
}

/// Complete live mark set for one online GC epoch:
/// - `delta`: spine pages, newly-walked incomplete subtrees, history, manifests
///   (excluding `payload_manifest_block_id`), and WAL/publication-window block IDs;
/// - `payload_manifest_block_id`: active payload catalog root tracked separately
///   so GC's own manifest publications never churn `mark_fingerprint`;
/// - `subtrees`: active immutable Level-0/1 subtree descriptors inside the
///   cross-epoch [`SubtreeMarkStore`];
/// - `mark_fingerprint`: exact BLAKE3 digest of `(sorted active_leaf_keys, delta runs)`
///   used by `scan_segment_window` to skip re-scanning unchanged immutable segments.
pub(crate) struct EpochMarks {
    delta: SpillMarkSet,
    payload_manifest_block_id: Option<BlockId>,
    subtree_spill_path: Option<PathBuf>,
    subtree_vfs: Option<Arc<dyn Vfs>>,
    active_subtrees: Vec<ActiveSubtreeRead>,
    mark_fingerprint: [u8; 32],
    #[cfg_attr(not(test), allow(dead_code))]
    subtree_references: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    subtree_new_spill_bytes: u64,
    /// When a read fails due to spill corruption, marks the shared cache for
    /// invalidation so the next epoch rebuilds cleanly from source blocks.
    cache_slot: Option<Arc<Mutex<Option<SubtreeMarkStore>>>>,
}

impl EpochMarks {
    pub(crate) fn from_delta_only(
        delta: SpillMarkSet,
        payload_manifest_block_id: Option<BlockId>,
        mark_fingerprint: [u8; 32],
    ) -> Self {
        Self {
            delta,
            payload_manifest_block_id,
            subtree_spill_path: None,
            subtree_vfs: None,
            active_subtrees: Vec::new(),
            mark_fingerprint,
            subtree_references: 0,
            subtree_new_spill_bytes: 0,
            cache_slot: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        delta: SpillMarkSet,
        payload_manifest_block_id: Option<BlockId>,
        subtree_spill_path: Option<PathBuf>,
        subtree_vfs: Option<Arc<dyn Vfs>>,
        mut active_subtrees: Vec<ActiveSubtreeRead>,
        mark_fingerprint: [u8; 32],
        subtree_references: u64,
        subtree_new_spill_bytes: u64,
        cache_slot: Option<Arc<Mutex<Option<SubtreeMarkStore>>>>,
    ) -> Self {
        // Sort by file offset so sequential segment scans read `spill.mark` in
        // strictly ascending file order and coalesce adjacent records.
        active_subtrees.sort_unstable_by_key(|entry| entry.offset);
        Self {
            delta,
            payload_manifest_block_id,
            subtree_spill_path,
            subtree_vfs,
            active_subtrees,
            mark_fingerprint,
            subtree_references,
            subtree_new_spill_bytes,
            cache_slot,
        }
    }

    pub(crate) fn mark_fingerprint(&self) -> [u8; 32] {
        self.mark_fingerprint
    }

    #[cfg(test)]
    pub(crate) fn finish(&mut self) -> io::Result<MarkMetrics> {
        let delta_metrics = self.delta.finish()?;
        Ok(MarkMetrics {
            references: delta_metrics
                .references
                .saturating_add(self.subtree_references)
                .saturating_add(u64::from(self.payload_manifest_block_id.is_some())),
            run_count: delta_metrics.run_count,
            spill_bytes: delta_metrics
                .spill_bytes
                .saturating_add(self.subtree_new_spill_bytes),
        })
    }

    #[cfg(test)]
    pub(crate) fn live_for_shard(&self, shard: u8) -> io::Result<Vec<BlockId>> {
        let mut live = self.delta.live_for_shard(shard)?;
        if let Some(manifest_id) = self.payload_manifest_block_id {
            if manifest_id.0[0] == shard {
                live.push(manifest_id);
            }
        }
        if self.active_subtrees.is_empty() {
            live.sort_unstable();
            live.dedup();
            return Ok(live);
        }
        let (Some(path), Some(vfs)) = (&self.subtree_spill_path, &self.subtree_vfs) else {
            live.sort_unstable();
            live.dedup();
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
            let mut bytes = Vec::new();
            let mut idx = 0_usize;
            while idx < self.active_subtrees.len() {
                let entry = &self.active_subtrees[idx];
                let span_start = entry.offset;
                let mut span_end = entry.offset + entry.encoded_bytes();
                let mut end_idx = idx + 1;
                while end_idx < self.active_subtrees.len() {
                    let next = &self.active_subtrees[end_idx];
                    if next.offset != span_end {
                        break;
                    }
                    let next_len = next.encoded_bytes();
                    if (span_end - span_start).saturating_add(next_len)
                        > SUBTREE_COALESCE_READ_BYTES as u64
                    {
                        break;
                    }
                    span_end += next_len;
                    end_idx += 1;
                }
                bytes.resize((span_end - span_start) as usize, 0);
                read_exact_at(file.as_mut(), span_start, &mut bytes)?;
                let mut cursor = 0_usize;
                for sub in &self.active_subtrees[idx..end_idx] {
                    let rec_len = sub.encoded_bytes() as usize;
                    let payload =
                        verify_subtree_payload_slice(&bytes[cursor..cursor + rec_len], sub)?;
                    for chunk in payload.as_chunks::<32>().0 {
                        if chunk[0] == shard {
                            live.push(BlockId(*chunk));
                        }
                    }
                    cursor += rec_len;
                }
                idx = end_idx;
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

    pub(crate) fn live_bits_per_segment(
        &self,
        segments: &[Vec<BlockId>],
    ) -> io::Result<Vec<Vec<u8>>> {
        if segments.iter().all(Vec::is_empty) {
            return Ok(segments
                .iter()
                .map(|ids| vec![0_u8; ids.len().div_ceil(8)])
                .collect());
        }
        let mut index = CandidateMarkIndex::new(segments);
        if let Some(manifest_id) = self.payload_manifest_block_id {
            index.mark_if_present(manifest_id);
        }
        self.delta.mark_present_in_index(&mut index)?;

        if !self.active_subtrees.is_empty() && !index.all_matched() {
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
                let mut buf = Vec::new();
                let mut idx = 0_usize;
                while idx < self.active_subtrees.len() && !index.all_matched() {
                    let first = &self.active_subtrees[idx];
                    let span_start = first.offset;
                    let mut span_end = first.offset + first.encoded_bytes();
                    let mut end_idx = idx + 1;
                    while end_idx < self.active_subtrees.len() {
                        let next = &self.active_subtrees[end_idx];
                        if next.offset != span_end {
                            break;
                        }
                        let next_len = next.encoded_bytes();
                        if (span_end - span_start).saturating_add(next_len)
                            > SUBTREE_COALESCE_READ_BYTES as u64
                        {
                            break;
                        }
                        span_end += next_len;
                        end_idx += 1;
                    }
                    buf.resize((span_end - span_start) as usize, 0);
                    read_exact_at(file.as_mut(), span_start, &mut buf)?;
                    let mut cursor = 0_usize;
                    for entry in &self.active_subtrees[idx..end_idx] {
                        let rec_len = entry.encoded_bytes() as usize;
                        let payload =
                            verify_subtree_payload_slice(&buf[cursor..cursor + rec_len], entry)?;
                        for chunk in payload.as_chunks::<32>().0 {
                            index.mark_if_present(BlockId(*chunk));
                        }
                        cursor += rec_len;
                        if index.all_matched() {
                            break;
                        }
                    }
                    idx = end_idx;
                }
                Ok(())
            })();
            if let Err(error) = result {
                self.invalidate_shared_cache();
                return Err(error);
            }
        }

        Ok(index.into_live_bits())
    }

    #[cfg(test)]
    pub(crate) fn retain_live_ids_per_segment(
        &self,
        segments: &mut [Vec<BlockId>],
    ) -> io::Result<()> {
        let live_bits = self.live_bits_per_segment(segments)?;
        CandidateMarkIndex::retain_from_live_bits(segments, &live_bits);
        Ok(())
    }

    /// Consumes this epoch's mark view and returns its delta spill so the
    /// collector can retain it for the next epoch's exact symmetric diff.
    pub(crate) fn into_delta(self) -> SpillMarkSet {
        self.delta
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
