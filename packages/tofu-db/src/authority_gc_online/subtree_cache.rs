//! Cross-epoch content-addressed Merkle subtree mark cache for online GC.
//!
//! Each entity page in TofuDB is content-addressed by its BLAKE3 [`BlockId`],
//! so the set of all blocks transitively reachable from an entity subtree root
//! (pages, semantic value references, blob manifests, blob chunks, stream
//! segments, plus persistent-root discovery tallies and deferred pin roots) is
//! a pure, immutable function of `(subtree_root, discover_persistent_roots)`.
//!
//! Storing each self-contained partition subtree's sorted unique `BlockId`s in
//! a persisted, BLAKE3-verified spill file pair under
//! `authority-gc/online/subtree-cache/gc-runs/{subtree.mark,subtree.idx}` lets
//! subsequent GC epochs (including epoch 1 after a clean restart) skip every
//! unchanged Merkle subtree in O(1) without re-reading its pages or
//! re-spilling its marks, while guaranteeing exact reachability under
//! content-addressed deduplication (shared blocks remain present in every
//! live subtree that references them). Any missing, mismatched, or corrupted
//! index/spill file is discarded fail-closed and rebuilt from a cold walk.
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
use crate::entity::{CachedSubtreeSummary, PinCatalogTally};
use crate::vfs::{sync_all_barrier, sync_directory_barrier, FileKind, OpenRequest, Vfs, VfsFile};
use crate::FORMAT_VERSION;

pub(crate) const SUBTREE_CACHE_DIRECTORY: &str = "subtree-cache";
pub(crate) const SUBTREE_SPILL_FILE_NAME: &str = "subtree.mark";
pub(crate) const SUBTREE_INDEX_FILE_NAME: &str = "subtree.idx";
const SUBTREE_MAGIC: &[u8; 8] = b"TDBSUB01";
const SUBTREE_INDEX_MAGIC: &[u8; 8] = b"TDBSUBIX";
const SUBTREE_INDEX_SCHEMA_VERSION: u32 = 1;
const SUBTREE_INDEX_HEADER_BYTES: usize = 8 + 4 + 4;
const SUBTREE_INDEX_FOOTER_BYTES: usize = 32 + 8;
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

/// Verified read descriptor for one active subtree inside `subtree.mark`.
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

fn remove_if_exists(vfs: &dyn Vfs, path: &Path) -> io::Result<bool> {
    match vfs.remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Publishes `source` to `destination` atomically on POSIX (`RealVfs`) and
/// falls back to remove-then-rename when `Vfs::rename` refuses to overwrite an
/// existing destination (`DeterministicVfs`).
fn rename_replacing(
    vfs: &dyn Vfs,
    source: &Path,
    destination: &Path,
    dir: &Path,
) -> io::Result<()> {
    match vfs.rename(source, destination) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            remove_if_exists(vfs, destination)?;
            vfs.rename(source, destination)?;
        }
        Err(error) => return Err(error),
    }
    sync_directory_barrier(vfs, dir)
}

fn read_bytes<'a>(buf: &'a [u8], cursor: &mut usize, len: usize) -> io::Result<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .filter(|end| *end <= buf.len())
        .ok_or_else(|| invalid_data("subtree cache index is truncated"))?;
    let slice = &buf[*cursor..end];
    *cursor = end;
    Ok(slice)
}

fn read_u8(buf: &[u8], cursor: &mut usize) -> io::Result<u8> {
    Ok(read_bytes(buf, cursor, 1)?[0])
}

fn read_bool(buf: &[u8], cursor: &mut usize) -> io::Result<bool> {
    match read_u8(buf, cursor)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(invalid_data("subtree cache index boolean byte is invalid")),
    }
}

fn read_u32(buf: &[u8], cursor: &mut usize) -> io::Result<u32> {
    let bytes: [u8; 4] = read_bytes(buf, cursor, 4)?
        .try_into()
        .map_err(|_| invalid_data("subtree cache index u32 is truncated"))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(buf: &[u8], cursor: &mut usize) -> io::Result<u64> {
    let bytes: [u8; 8] = read_bytes(buf, cursor, 8)?
        .try_into()
        .map_err(|_| invalid_data("subtree cache index u64 is truncated"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_block_id(buf: &[u8], cursor: &mut usize) -> io::Result<BlockId> {
    let bytes: [u8; 32] = read_bytes(buf, cursor, 32)?
        .try_into()
        .map_err(|_| invalid_data("subtree cache index block ID is truncated"))?;
    Ok(BlockId(bytes))
}

fn encode_summary(out: &mut Vec<u8>, summary: &CachedSubtreeSummary) -> io::Result<()> {
    let first_len = u32::try_from(summary.first_key.len())
        .map_err(|_| invalid_data("subtree cache first_key length overflow"))?;
    let last_len = u32::try_from(summary.last_key.len())
        .map_err(|_| invalid_data("subtree cache last_key length overflow"))?;
    let roots_len = u32::try_from(summary.discovered_roots.len())
        .map_err(|_| invalid_data("subtree cache discovered_roots count overflow"))?;
    out.extend_from_slice(&summary.block_id.0);
    out.push(u8::from(summary.discover_persistent_roots));
    out.push(summary.level);
    out.extend_from_slice(&first_len.to_le_bytes());
    out.extend_from_slice(&summary.first_key);
    out.extend_from_slice(&last_len.to_le_bytes());
    out.extend_from_slice(&summary.last_key);
    out.extend_from_slice(&summary.page_count.to_le_bytes());
    let (declared, pins) = summary.pin_tally.into_parts();
    match declared {
        Some(count) => {
            out.push(1);
            out.extend_from_slice(&(count as u64).to_le_bytes());
        }
        None => out.push(0),
    }
    out.extend_from_slice(&(pins as u64).to_le_bytes());
    out.extend_from_slice(&roots_len.to_le_bytes());
    for root in &summary.discovered_roots {
        out.extend_from_slice(&root.0);
    }
    Ok(())
}

fn decode_summary(buf: &[u8], cursor: &mut usize) -> io::Result<CachedSubtreeSummary> {
    let block_id = read_block_id(buf, cursor)?;
    let discover_persistent_roots = read_bool(buf, cursor)?;
    let level = read_u8(buf, cursor)?;
    let first_len = read_u32(buf, cursor)? as usize;
    let first_key = read_bytes(buf, cursor, first_len)?.to_vec();
    let last_len = read_u32(buf, cursor)? as usize;
    let last_key = read_bytes(buf, cursor, last_len)?.to_vec();
    let page_count = read_u64(buf, cursor)?;
    let declared_count = if read_bool(buf, cursor)? {
        let count = usize::try_from(read_u64(buf, cursor)?)
            .map_err(|_| invalid_data("subtree cache declared pin count overflow"))?;
        Some(count)
    } else {
        None
    };
    let pins = usize::try_from(read_u64(buf, cursor)?)
        .map_err(|_| invalid_data("subtree cache pin count overflow"))?;
    let pin_tally = PinCatalogTally::from_parts(declared_count, pins)?;
    let roots_len = read_u32(buf, cursor)? as usize;
    let max_roots = (buf.len().saturating_sub(*cursor)) / 32;
    if roots_len > max_roots {
        return Err(invalid_data(
            "subtree cache index discovered_roots is truncated",
        ));
    }
    let mut discovered_roots = Vec::with_capacity(roots_len);
    for _ in 0..roots_len {
        discovered_roots.push(read_block_id(buf, cursor)?);
    }
    Ok(CachedSubtreeSummary {
        block_id,
        discover_persistent_roots,
        level,
        first_key,
        last_key,
        page_count,
        pin_tally,
        discovered_roots,
    })
}

fn visit_verified_records(
    file: &mut dyn VfsFile,
    reads: &[ActiveSubtreeRead],
    mut on_payload: impl FnMut(&[u8]) -> io::Result<bool>,
) -> io::Result<()> {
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
            if (span_end - span_start).saturating_add(next_len) > SUBTREE_COALESCE_READ_BYTES as u64
            {
                break;
            }
            span_end += next_len;
            end_idx += 1;
        }
        buf.resize((span_end - span_start) as usize, 0);
        read_exact_at(file, span_start, &mut buf)?;
        let mut cursor = 0_usize;
        for entry in &reads[idx..end_idx] {
            let rec_len = entry.encoded_bytes() as usize;
            let payload = verify_subtree_payload_slice(&buf[cursor..cursor + rec_len], entry)?;
            if !on_payload(payload)? {
                return Ok(());
            }
            cursor += rec_len;
        }
        idx = end_idx;
    }
    Ok(())
}

/// Persistent, BLAKE3-verified spill store for content-addressed entity
/// subtrees, paired with a hierarchical index of higher internal pages
/// (`level >= 2`) persisted to deterministic `subtree.mark` + `subtree.idx`
/// files so unchanged roots/branches skip in O(1) across restarts as well as
/// across epochs. Strictly cache-only (never durable user state): any magic,
/// version, schema, checksum, or truncation mismatch on open discards the
/// files fail-closed and starts fresh.
pub(crate) struct SubtreeMarkStore {
    instance_id: Uuid,
    /// Monotonically bumped before every mutation (`append_batch`/`retain_only`)
    /// so `OnlineGarbageCollector` can prove whether `SubtreeMarkStore` still
    /// matches the exact state of `PreviousEpoch::segment_scan_cache`.
    epoch_seq: u64,
    directory: PathBuf,
    path: PathBuf,
    index_path: PathBuf,
    vfs: Arc<dyn Vfs>,
    entries: HashMap<SubtreeCacheKey, CachedSubtreeEntry>,
    internal_nodes: HashMap<SubtreeCacheKey, CachedInternalNode>,
    file_len: u64,
    live_file_bytes: u64,
    dead_file_bytes: u64,
    spill_opened: bool,
    dirty: bool,
}

impl SubtreeMarkStore {
    fn empty(directory: PathBuf, vfs: Arc<dyn Vfs>) -> Self {
        let path = directory.join(SUBTREE_SPILL_FILE_NAME);
        let index_path = directory.join(SUBTREE_INDEX_FILE_NAME);
        Self {
            instance_id: Uuid::new_v4(),
            epoch_seq: 0,
            directory,
            path,
            index_path,
            vfs,
            entries: HashMap::new(),
            internal_nodes: HashMap::new(),
            file_len: 0,
            live_file_bytes: 0,
            dead_file_bytes: 0,
            spill_opened: false,
            dirty: false,
        }
    }

    pub(crate) fn initialize(cache_root: &Path, vfs: Arc<dyn Vfs>) -> io::Result<Self> {
        let directory = cache_root.join("gc-runs");
        if vfs.metadata(&directory)? != FileKind::Directory {
            return Err(invalid_data("subtree cache run path is not a directory"));
        }
        // Best-effort cleanup of legacy `run-subtree-*.mark` files and
        // interrupted `.run-new-*` temporaries from earlier runs.
        let mut saw_spill = false;
        let mut saw_index = false;
        if let Ok(entries) = vfs.read_directory(&directory) {
            let mut removed_any = false;
            for entry in entries {
                let name = entry.file_name().and_then(|name| name.to_str());
                if name == Some(SUBTREE_SPILL_FILE_NAME) {
                    saw_spill = true;
                    continue;
                }
                if name == Some(SUBTREE_INDEX_FILE_NAME) {
                    saw_index = true;
                    continue;
                }
                let stale = name
                    .is_some_and(|name| name.starts_with("run-") || name.starts_with(".run-new-"));
                if stale && remove_if_exists(vfs.as_ref(), &entry).unwrap_or(false) {
                    removed_any = true;
                }
            }
            if removed_any {
                let _ = sync_directory_barrier(vfs.as_ref(), &directory);
            }
        }
        let path = directory.join(SUBTREE_SPILL_FILE_NAME);
        let index_path = directory.join(SUBTREE_INDEX_FILE_NAME);
        let loaded = if saw_index {
            Self::load_persisted(&directory, &path, &index_path, Arc::clone(&vfs))
        } else {
            Ok(None)
        };
        match loaded {
            Ok(Some(store)) => Ok(store),
            Ok(None) => {
                // No persisted index: drop any orphaned spill file so subsequent
                // appends start cleanly at offset 0.
                if saw_spill && remove_if_exists(vfs.as_ref(), &path).unwrap_or(false) {
                    let _ = sync_directory_barrier(vfs.as_ref(), &directory);
                }
                Ok(Self::empty(directory, vfs))
            }
            Err(error) => {
                crate::engine_log::warn(
                    "online_gc",
                    &format!(
                        "discarding invalid persisted subtree mark cache; rebuilding cold: {error}"
                    ),
                );
                let removed_idx = remove_if_exists(vfs.as_ref(), &index_path).unwrap_or(false);
                let removed_spill = remove_if_exists(vfs.as_ref(), &path).unwrap_or(false);
                if removed_idx || removed_spill {
                    let _ = sync_directory_barrier(vfs.as_ref(), &directory);
                }
                Ok(Self::empty(directory, vfs))
            }
        }
    }

    fn load_persisted(
        directory: &Path,
        path: &Path,
        index_path: &Path,
        vfs: Arc<dyn Vfs>,
    ) -> io::Result<Option<Self>> {
        match vfs.metadata(index_path) {
            Ok(FileKind::File) => {}
            Ok(FileKind::Directory) => {
                return Err(invalid_data("subtree cache index path is a directory"));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let mut idx_file = vfs.open(
            index_path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )?;
        let idx_len_u64 = idx_file.len()?;
        let idx_len = usize::try_from(idx_len_u64)
            .map_err(|_| invalid_data("subtree cache index size overflow"))?;
        if idx_len < SUBTREE_INDEX_HEADER_BYTES + SUBTREE_INDEX_FOOTER_BYTES {
            return Err(invalid_data("subtree cache index is truncated"));
        }
        let mut raw = vec![0_u8; idx_len];
        read_exact_at(idx_file.as_mut(), 0, &mut raw)?;
        drop(idx_file);

        let footer_start = raw.len() - SUBTREE_INDEX_FOOTER_BYTES;
        if &raw[..8] != SUBTREE_INDEX_MAGIC || &raw[footer_start + 32..] != SUBTREE_MAGIC {
            return Err(invalid_data("subtree cache index magic mismatch"));
        }
        if blake3::hash(&raw[..footer_start]).as_bytes() != &raw[footer_start..footer_start + 32] {
            return Err(invalid_data("subtree cache index BLAKE3 checksum mismatch"));
        }
        let mut cursor = 8_usize;
        let format_version = read_u32(&raw[..footer_start], &mut cursor)?;
        let schema_version = read_u32(&raw[..footer_start], &mut cursor)?;
        if format_version != FORMAT_VERSION || schema_version != SUBTREE_INDEX_SCHEMA_VERSION {
            return Err(invalid_data("subtree cache index version mismatch"));
        }
        let body = &raw[..footer_start];
        let file_len = read_u64(body, &mut cursor)?;
        let live_file_bytes = read_u64(body, &mut cursor)?;
        let dead_file_bytes = read_u64(body, &mut cursor)?;
        if live_file_bytes.checked_add(dead_file_bytes) != Some(file_len) {
            return Err(invalid_data("subtree cache index byte accounting mismatch"));
        }
        let entry_count = read_u32(body, &mut cursor)? as usize;
        let internal_count = read_u32(body, &mut cursor)? as usize;
        let mut entries = HashMap::with_capacity(entry_count.min(body.len() / 64));
        let mut reads = Vec::with_capacity(entry_count.min(body.len() / 64));
        for _ in 0..entry_count {
            let offset = read_u64(body, &mut cursor)?;
            let id_count = read_u32(body, &mut cursor)?;
            let digest: [u8; 32] = read_bytes(body, &mut cursor, 32)?
                .try_into()
                .map_err(|_| invalid_data("subtree cache index digest is truncated"))?;
            let raw_references = read_u64(body, &mut cursor)?;
            let summary = decode_summary(body, &mut cursor)?;
            if summary.level > 1 {
                return Err(invalid_data("subtree cache leaf entry has internal level"));
            }
            let key = SubtreeCacheKey {
                root: summary.block_id,
                discover_persistent_roots: summary.discover_persistent_roots,
            };
            let read = ActiveSubtreeRead {
                offset,
                id_count,
                digest,
            };
            let end = offset
                .checked_add(read.encoded_bytes())
                .filter(|end| *end <= file_len)
                .ok_or_else(|| invalid_data("subtree cache entry exceeds spill file bounds"))?;
            let _ = end;
            if entries
                .insert(
                    key,
                    CachedSubtreeEntry {
                        read: read.clone(),
                        summary,
                        raw_references,
                    },
                )
                .is_some()
            {
                return Err(invalid_data("subtree cache index has duplicate leaf key"));
            }
            reads.push(read);
        }
        let mut internal_nodes = HashMap::with_capacity(internal_count.min(body.len() / 64));
        for _ in 0..internal_count {
            let summary = decode_summary(body, &mut cursor)?;
            if summary.level < 1 {
                return Err(invalid_data("subtree cache internal entry has leaf level"));
            }
            let child_count = read_u32(body, &mut cursor)? as usize;
            if child_count == 0 || child_count > (body.len().saturating_sub(cursor)) / 33 {
                return Err(invalid_data("subtree cache internal child count invalid"));
            }
            let mut children = Vec::with_capacity(child_count);
            for _ in 0..child_count {
                let root = read_block_id(body, &mut cursor)?;
                let discover_persistent_roots = read_bool(body, &mut cursor)?;
                children.push(SubtreeCacheKey {
                    root,
                    discover_persistent_roots,
                });
            }
            let key = SubtreeCacheKey {
                root: summary.block_id,
                discover_persistent_roots: summary.discover_persistent_roots,
            };
            if internal_nodes
                .insert(key, CachedInternalNode { summary, children })
                .is_some()
            {
                return Err(invalid_data(
                    "subtree cache index has duplicate internal key",
                ));
            }
        }
        if cursor != body.len() {
            return Err(invalid_data("subtree cache index has trailing bytes"));
        }
        drop(raw);

        for node in internal_nodes.values() {
            for child in &node.children {
                let child_level = entries
                    .get(child)
                    .map(|entry| entry.summary.level)
                    .or_else(|| internal_nodes.get(child).map(|inner| inner.summary.level))
                    .ok_or_else(|| invalid_data("subtree cache internal child is missing"))?;
                if child_level >= node.summary.level {
                    return Err(invalid_data(
                        "subtree cache internal level is not decreasing",
                    ));
                }
            }
        }

        reads.sort_unstable_by_key(|read| read.offset);
        let mut prev_end = 0_u64;
        let mut summed_live = 0_u64;
        for read in &reads {
            if read.offset < prev_end {
                return Err(invalid_data("subtree cache index has overlapping records"));
            }
            let len = read.encoded_bytes();
            prev_end = read
                .offset
                .checked_add(len)
                .ok_or_else(|| invalid_data("subtree cache offset overflow"))?;
            summed_live = summed_live
                .checked_add(len)
                .ok_or_else(|| invalid_data("subtree cache live byte overflow"))?;
        }
        if summed_live != live_file_bytes {
            return Err(invalid_data("subtree cache live byte total mismatch"));
        }

        if vfs.metadata(path)? != FileKind::File {
            return Err(invalid_data("subtree cache spill file is missing"));
        }
        let mut spill = vfs.open(
            path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )?;
        if spill.len()? != file_len {
            return Err(invalid_data("subtree cache spill file length mismatch"));
        }
        visit_verified_records(spill.as_mut(), &reads, |_| Ok(true))?;
        drop(spill);

        Ok(Some(Self {
            instance_id: Uuid::new_v4(),
            epoch_seq: 0,
            directory: directory.to_path_buf(),
            path: path.to_path_buf(),
            index_path: index_path.to_path_buf(),
            vfs,
            entries,
            internal_nodes,
            file_len,
            live_file_bytes,
            dead_file_bytes,
            spill_opened: !reads.is_empty() || file_len > 0,
            dirty: false,
        }))
    }

    /// Atomically persists the BLAKE3-verified `subtree.idx` companion index
    /// when the in-memory index changed since open or the last persist.
    pub(crate) fn persist_index(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if self.entries.is_empty() {
            if self.spill_opened {
                self.discard_persisted();
            } else {
                self.internal_nodes.clear();
                self.dirty = false;
            }
            return Ok(());
        }
        let entry_count = u32::try_from(self.entries.len())
            .map_err(|_| invalid_data("subtree cache entry count overflow"))?;
        let internal_count = u32::try_from(self.internal_nodes.len())
            .map_err(|_| invalid_data("subtree cache internal count overflow"))?;
        let mut leaf_keys: Vec<SubtreeCacheKey> = self.entries.keys().copied().collect();
        leaf_keys.sort_unstable_by_key(|k| (k.root, k.discover_persistent_roots));
        let mut internal_keys: Vec<SubtreeCacheKey> = self.internal_nodes.keys().copied().collect();
        internal_keys.sort_unstable_by_key(|k| (k.root, k.discover_persistent_roots));

        let mut encoded = Vec::with_capacity(
            SUBTREE_INDEX_HEADER_BYTES
                + (leaf_keys.len() + internal_keys.len()) * 128
                + SUBTREE_INDEX_FOOTER_BYTES,
        );
        encoded.extend_from_slice(SUBTREE_INDEX_MAGIC);
        encoded.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        encoded.extend_from_slice(&SUBTREE_INDEX_SCHEMA_VERSION.to_le_bytes());
        encoded.extend_from_slice(&self.file_len.to_le_bytes());
        encoded.extend_from_slice(&self.live_file_bytes.to_le_bytes());
        encoded.extend_from_slice(&self.dead_file_bytes.to_le_bytes());
        encoded.extend_from_slice(&entry_count.to_le_bytes());
        encoded.extend_from_slice(&internal_count.to_le_bytes());
        for key in leaf_keys {
            let entry = &self.entries[&key];
            encoded.extend_from_slice(&entry.read.offset.to_le_bytes());
            encoded.extend_from_slice(&entry.read.id_count.to_le_bytes());
            encoded.extend_from_slice(&entry.read.digest);
            encoded.extend_from_slice(&entry.raw_references.to_le_bytes());
            encode_summary(&mut encoded, &entry.summary)?;
        }
        for key in internal_keys {
            let node = &self.internal_nodes[&key];
            encode_summary(&mut encoded, &node.summary)?;
            let child_count = u32::try_from(node.children.len())
                .map_err(|_| invalid_data("subtree cache child count overflow"))?;
            encoded.extend_from_slice(&child_count.to_le_bytes());
            for child in &node.children {
                encoded.extend_from_slice(&child.root.0);
                encoded.push(u8::from(child.discover_persistent_roots));
            }
        }
        let digest = *blake3::hash(&encoded).as_bytes();
        encoded.extend_from_slice(&digest);
        encoded.extend_from_slice(SUBTREE_MAGIC);

        let temp_path = self.directory.join(".run-new-subtree-idx.tmp");
        let write_result = (|| -> io::Result<()> {
            let mut file = self.vfs.open(
                &temp_path,
                OpenRequest {
                    write: true,
                    create: true,
                    truncate: true,
                    ..OpenRequest::default()
                },
            )?;
            file.write_all_at(0, &encoded)?;
            sync_all_barrier(file.as_mut())?;
            drop(file);
            rename_replacing(
                self.vfs.as_ref(),
                &temp_path,
                &self.index_path,
                &self.directory,
            )
        })();
        if write_result.is_err() {
            let _ = remove_if_exists(self.vfs.as_ref(), &temp_path);
            return write_result;
        }
        self.dirty = false;
        Ok(())
    }

    /// Best-effort removal of both persisted cache files and in-memory state
    /// (used when the cache becomes empty or fails verification on read).
    pub(crate) fn discard_persisted(&mut self) {
        let removed_idx = remove_if_exists(self.vfs.as_ref(), &self.index_path).unwrap_or(false);
        let removed_spill = remove_if_exists(self.vfs.as_ref(), &self.path).unwrap_or(false);
        if removed_idx || removed_spill {
            let _ = sync_directory_barrier(self.vfs.as_ref(), &self.directory);
        }
        self.entries = HashMap::new();
        self.internal_nodes = HashMap::new();
        self.file_len = 0;
        self.live_file_bytes = 0;
        self.dead_file_bytes = 0;
        self.spill_opened = false;
        self.dirty = false;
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
        visit_verified_records(file.as_mut(), reads, |payload| {
            for chunk in payload.as_chunks::<32>().0 {
                if !visit(BlockId(*chunk))? {
                    return Ok(false);
                }
            }
            Ok(true)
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
            if let std::collections::hash_map::Entry::Vacant(slot) = self.internal_nodes.entry(key)
            {
                slot.insert(CachedInternalNode {
                    summary: node.summary,
                    children: node.children,
                });
                self.dirty = true;
            }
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
                if let Err(error) = opened.write_all_at(chunk_offset, &chunk_buf) {
                    let _ = remove_if_exists(self.vfs.as_ref(), &self.index_path);
                    return Err(error);
                }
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
            if let Err(error) = opened.write_all_at(chunk_offset, &chunk_buf) {
                drop(opened);
                let _ = remove_if_exists(self.vfs.as_ref(), &self.index_path);
                return Err(error);
            }
        }
        drop(chunk_buf);
        if let Err(error) = sync_all_barrier(opened.as_mut()) {
            drop(opened);
            let _ = remove_if_exists(self.vfs.as_ref(), &self.index_path);
            return Err(error);
        }
        drop(opened);
        if first_open {
            sync_directory_barrier(self.vfs.as_ref(), &self.directory)?;
        }

        self.file_len = next_offset;
        self.live_file_bytes = self
            .live_file_bytes
            .checked_add(written_bytes)
            .ok_or_else(|| invalid_data("subtree cache live byte overflow"))?;
        self.dirty = true;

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
        let before_internals = self.internal_nodes.len();
        self.internal_nodes
            .retain(|key, _| active_internal_keys.contains(key));
        let before_entries = self.entries.len();
        let mut evicted_bytes = 0_u64;
        self.entries.retain(|key, entry| {
            if active_leaf_keys.contains(key) {
                true
            } else {
                evicted_bytes = evicted_bytes.saturating_add(entry.read.encoded_bytes());
                false
            }
        });
        if self.internal_nodes.len() != before_internals || self.entries.len() != before_entries {
            self.dirty = true;
        }
        self.live_file_bytes = self.live_file_bytes.saturating_sub(evicted_bytes);
        self.dead_file_bytes = self.dead_file_bytes.saturating_add(evicted_bytes);

        if self.entries.is_empty() {
            if self.spill_opened || before_entries > 0 {
                self.discard_persisted();
            } else {
                self.internal_nodes.clear();
                self.dirty = false;
            }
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
        let temp_path = self.directory.join(".run-new-subtree.tmp");
        let _ = remove_if_exists(self.vfs.as_ref(), &temp_path);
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
        // Drop the old companion index first so a crash mid-swap never leaves
        // it pointing at shifted offsets; `persist_index` rewrites it right
        // after `retain_only` returns.
        let _ = remove_if_exists(self.vfs.as_ref(), &self.index_path);
        self.dirty = true;
        rename_replacing(self.vfs.as_ref(), &temp_path, &self.path, &self.directory)?;
        self.instance_id = next_id;

        for (key, offset) in new_offsets {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.read.offset = offset;
            }
        }
        self.file_len = write_offset;
        self.live_file_bytes = write_offset;
        self.dead_file_bytes = 0;
        self.spill_opened = true;
        self.dirty = true;
        Ok(())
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
                if let Some(store) = guard.as_mut() {
                    store.discard_persisted();
                }
                *guard = None;
            }
        }
    }
}
