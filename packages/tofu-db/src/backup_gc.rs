//! On-volume mark spill for garbage collection. A set appends its sorted runs
//! to one file and grows with the marks it is given: no run count or byte
//! budget caps it. A shard read opens that file once and reads each run's
//! header and only that shard's slice; segment intersection reads each run
//! whole once per window of segments.

use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::block::BlockId;
use crate::vfs::{sync_all_barrier, sync_directory_barrier, FileKind, OpenRequest, Vfs, VfsFile};
use crate::FORMAT_VERSION;

const RUN_MAGIC: &[u8; 8] = b"TDBMRK01";
const RUN_HEADER_BYTES: usize = 8 + 4 + 4;
const RUN_FOOTER_BYTES: usize = 4 + 32;
pub(crate) const IDS_PER_RUN: usize = 65_536;
const RUN_MAX_BYTES: usize = RUN_HEADER_BYTES + IDS_PER_RUN * 32 + RUN_FOOTER_BYTES;
/// A block ID's first byte names its loose shard.
const SHARDS: usize = u8::MAX as usize + 1;
/// Every run of one set, appended back to back.
const SPILL_FILE_NAME: &str = "spill.mark";

/// Whether `name` is a mark-spill entry: the spill file, or a per-run file or
/// temporary of the earlier one-file-per-run layout, which the first set
/// initialized after an upgrade wipes like any other stale spill.
pub(crate) fn is_spill_entry_name(name: &str) -> bool {
    name == SPILL_FILE_NAME
        || (name.starts_with("run-") && name.ends_with(".mark"))
        || name.starts_with(".run-new-")
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MarkMetrics {
    pub references: u64,
    pub run_count: u32,
    pub spill_bytes: u64,
}

/// A completed run: where its encoding starts in the spill file, its footer
/// BLAKE3 digest as written and, per shard, where that shard's IDs sit in the
/// run and the BLAKE3 digest of those bytes as written. Only the set that
/// wrote a run reads it back (initialization wipes stale spills), so the
/// index stays in memory, out of reach of the on-volume bytes it verifies.
struct SpillRun {
    offset: u64,
    digest: [u8; 32],
    /// Shard `s` owns the run's IDs `shard_starts[s]..shard_starts[s + 1]`.
    shard_starts: [u32; SHARDS + 1],
    shard_digests: [[u8; 32]; SHARDS],
}

impl SpillRun {
    fn encoded_bytes(&self) -> usize {
        RUN_HEADER_BYTES + self.shard_starts[SHARDS] as usize * 32 + RUN_FOOTER_BYTES
    }
}

/// Byte range of one shard's IDs within an encoded run.
fn shard_byte_range(shard_starts: &[u32; SHARDS + 1], shard: usize) -> Range<usize> {
    RUN_HEADER_BYTES + shard_starts[shard] as usize * 32
        ..RUN_HEADER_BYTES + shard_starts[shard + 1] as usize * 32
}

pub(crate) struct SpillMarkSet {
    directory: PathBuf,
    path: PathBuf,
    vfs: Arc<dyn Vfs>,
    buffer: Vec<BlockId>,
    runs: Vec<SpillRun>,
    /// A flush may have created the spill file; cleanup then removes it.
    spill_opened: bool,
    metrics: MarkMetrics,
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl SpillMarkSet {
    /// The spill is sized by the marks themselves (at most 32 bytes per
    /// insert, plus 52 bytes per run): it holds whatever the reachable set
    /// needs, and only the volume's actual free space limits it.
    pub(crate) fn initialize(backup_dir: &Path, vfs: Arc<dyn Vfs>) -> io::Result<Self> {
        let directory = backup_dir.join("gc-runs");
        if vfs.metadata(&directory)? != FileKind::Directory {
            return Err(invalid_data("backup GC run path is not a directory"));
        }
        let entries = vfs.read_directory(&directory)?;
        for path in &entries {
            let name = path
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| invalid_data("backup GC run filename is not UTF-8"))?;
            if !is_spill_entry_name(name) {
                return Err(invalid_data(
                    "backup GC run directory contains an unknown entry",
                ));
            }
            if vfs.metadata(path)? != FileKind::File {
                return Err(invalid_data("backup GC run entry is not a regular file"));
            }
            vfs.remove_file(path)?;
        }
        if !entries.is_empty() {
            sync_directory_barrier(vfs.as_ref(), &directory)?;
        }
        Ok(Self {
            path: directory.join(SPILL_FILE_NAME),
            directory,
            vfs,
            buffer: Vec::with_capacity(IDS_PER_RUN),
            runs: Vec::new(),
            spill_opened: false,
            metrics: MarkMetrics::default(),
        })
    }

    pub(crate) fn insert(&mut self, block_id: BlockId) -> io::Result<()> {
        // A failed flush retains pending marks. Retry it before admitting
        // another reference so repeated I/O errors cannot grow memory.
        if self.buffer.len() >= IDS_PER_RUN {
            self.flush()?;
        }
        self.metrics.references = self
            .metrics
            .references
            .checked_add(1)
            .ok_or_else(|| invalid_data("backup GC reference count overflow"))?;
        self.buffer.push(block_id);
        if self.buffer.len() == IDS_PER_RUN {
            self.flush()?;
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> io::Result<MarkMetrics> {
        if !self.buffer.is_empty() {
            self.flush()?;
        }
        Ok(self.metrics)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.buffer.sort_unstable();
        self.buffer.dedup();
        let encoded = encode_run(&self.buffer)?;
        // Each run starts where the last recorded one ends. A failed append
        // is rewritten in place by its retry, and no read reaches bytes past
        // the last recorded run.
        let offset = self.metrics.spill_bytes;
        let spill_bytes = offset
            .checked_add(encoded.len() as u64)
            .ok_or_else(|| invalid_data("backup GC spill byte count overflow"))?;
        self.spill_opened = true;
        let mut file = self.vfs.open(
            &self.path,
            OpenRequest {
                write: true,
                create: true,
                ..OpenRequest::default()
            },
        )?;
        file.write_all_at(offset, &encoded)?;
        sync_all_barrier(file.as_mut())?;
        drop(file);
        if self.runs.is_empty() {
            // The first run names the file; later runs only extend it.
            sync_directory_barrier(self.vfs.as_ref(), &self.directory)?;
        }
        let mut shard_starts = [0_u32; SHARDS + 1];
        for block_id in &self.buffer {
            shard_starts[usize::from(block_id.0[0]) + 1] += 1;
        }
        for shard in 0..SHARDS {
            shard_starts[shard + 1] += shard_starts[shard];
        }
        let shard_digests = std::array::from_fn(|shard| {
            *blake3::hash(&encoded[shard_byte_range(&shard_starts, shard)]).as_bytes()
        });
        let digest: [u8; 32] = encoded[encoded.len() - 32..]
            .try_into()
            .map_err(|_| invalid_data("backup GC run footer length mismatch"))?;
        self.runs.push(SpillRun {
            offset,
            digest,
            shard_starts,
            shard_digests,
        });
        self.metrics.spill_bytes = spill_bytes;
        self.metrics.run_count = u32::try_from(self.runs.len())
            .map_err(|_| invalid_data("backup GC run count overflow"))?;
        self.buffer.clear();
        Ok(())
    }

    /// One shard's sorted unique IDs across all completed runs, from one open
    /// of the spill file. Every run's header is checked, and each run
    /// contributes only its slice for `shard`, read at the recorded offset and
    /// verified against the digest recorded when the run was written.
    pub(crate) fn live_for_shard(&self, shard: u8) -> io::Result<Vec<BlockId>> {
        let shard = usize::from(shard);
        if self.runs.is_empty() {
            return Ok(Vec::new());
        }
        let ids = self
            .runs
            .iter()
            .map(|run| (run.shard_starts[shard + 1] - run.shard_starts[shard]) as usize)
            .sum::<usize>();
        let mut live = Vec::with_capacity(ids);
        let mut file = self.open_spill()?;
        let mut header = [0_u8; RUN_HEADER_BYTES];
        let mut bytes = Vec::new();
        for run in &self.runs {
            read_run_bytes(file.as_mut(), run.offset, &mut header)?;
            if header != encode_run_header(run.shard_starts[SHARDS]) {
                return Err(invalid_data("backup GC run header is invalid"));
            }
            let range = shard_byte_range(&run.shard_starts, shard);
            if range.is_empty() {
                continue;
            }
            bytes.resize(range.len(), 0);
            read_run_bytes(file.as_mut(), run.offset + range.start as u64, &mut bytes)?;
            if blake3::hash(&bytes).as_bytes() != &run.shard_digests[shard] {
                return Err(invalid_data("backup GC run shard BLAKE3 mismatch"));
            }
            live.extend(
                bytes
                    .as_chunks::<32>()
                    .0
                    .iter()
                    .map(|chunk| BlockId(*chunk)),
            );
        }
        live.sort_unstable();
        live.dedup();
        Ok(live)
    }

    pub(crate) fn run_digests(&self) -> Vec<[u8; 32]> {
        self.runs.iter().map(|run| run.digest).collect()
    }

    /// Intersect one sorted segment index with every completed mark run.
    pub(crate) fn retain_live_ids(&self, block_ids: &mut Vec<BlockId>) -> io::Result<()> {
        self.retain_live_ids_per_segment(std::slice::from_mut(block_ids))
    }

    /// Probes every completed mark run against an existing [`CandidateMarkIndex`],
    /// validating each run's header, CRC32C, BLAKE3 footer, and strict ordering.
    pub(crate) fn mark_present_in_index(&self, index: &mut CandidateMarkIndex) -> io::Result<()> {
        if !self.buffer.is_empty() {
            return Err(invalid_input(
                "GC intersection requires completed marks and bounded sorted unique ID sets",
            ));
        }
        if self.runs.is_empty() || index.all_matched() {
            return Ok(());
        }
        let mut file = self.open_spill()?;
        let mut encoded = Vec::new();
        for run in &self.runs {
            if index.all_matched() {
                break;
            }
            encoded.resize(run.encoded_bytes(), 0);
            read_run_bytes(file.as_mut(), run.offset, &mut encoded)?;
            let payload_slice = verify_run_and_payload_slice(&encoded, &run.digest)?;
            for chunk in payload_slice.as_chunks::<32>().0 {
                index.mark_if_present(BlockId(*chunk));
            }
        }
        Ok(())
    }

    /// Intersect each sorted segment index of one scan window with every
    /// completed mark run, reading and verifying each run once for the whole
    /// window. At most one run is decoded at once; membership uses an O(1)
    /// chained hash index over the window's candidates so probing is O(1) per
    /// live ID regardless of how many segments share the window.
    pub(crate) fn retain_live_ids_per_segment(
        &self,
        segments: &mut [Vec<BlockId>],
    ) -> io::Result<()> {
        if !self.buffer.is_empty()
            || segments.iter().any(|block_ids| {
                block_ids.len() > IDS_PER_RUN || block_ids.windows(2).any(|pair| pair[0] >= pair[1])
            })
        {
            return Err(invalid_input(
                "GC intersection requires completed marks and bounded sorted unique ID sets",
            ));
        }
        if segments.iter().all(Vec::is_empty) {
            return Ok(());
        }
        let mut index = CandidateMarkIndex::new(segments);
        self.mark_present_in_index(&mut index)?;
        // Keep every caller's candidate set intact if any mark read fails.
        index.retain_matched(segments);
        Ok(())
    }

    pub(crate) fn cleanup(&self) -> io::Result<()> {
        if !self.spill_opened {
            return Ok(());
        }
        match self.vfs.remove_file(&self.path) {
            Ok(()) => sync_directory_barrier(self.vfs.as_ref(), &self.directory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn open_spill(&self) -> io::Result<Box<dyn VfsFile>> {
        self.vfs.open(
            &self.path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )
    }
}

fn encode_run_header(count: u32) -> [u8; RUN_HEADER_BYTES] {
    let mut header = [0_u8; RUN_HEADER_BYTES];
    header[..8].copy_from_slice(RUN_MAGIC);
    header[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[12..].copy_from_slice(&count.to_le_bytes());
    header
}

fn read_run_bytes(file: &mut dyn VfsFile, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    file.read_exact_at(offset, bytes)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => invalid_data("backup GC run is truncated"),
            _ => error,
        })
}

fn encode_run(block_ids: &[BlockId]) -> io::Result<Vec<u8>> {
    if block_ids.is_empty()
        || block_ids.len() > IDS_PER_RUN
        || block_ids.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(invalid_input(
            "backup GC run is empty, oversized, or unsorted",
        ));
    }
    let mut encoded =
        Vec::with_capacity(RUN_HEADER_BYTES + block_ids.len() * 32 + RUN_FOOTER_BYTES);
    encoded.extend_from_slice(&encode_run_header(block_ids.len() as u32));
    for block_id in block_ids {
        encoded.extend_from_slice(&block_id.0);
    }
    let crc = crc32c::crc32c(&encoded);
    encoded.extend_from_slice(&crc.to_le_bytes());
    let digest = blake3::hash(&encoded);
    encoded.extend_from_slice(digest.as_bytes());
    Ok(encoded)
}

/// Flat O(1)-probe chained hash index over one window of candidate segment
/// `BlockId` slices. Handles duplicate `BlockId`s shared across multiple
/// segments in the same window and performs exact 256-bit `BlockId` equality
/// checks so probing is O(1) per live ID instead of O(segments_in_window).
pub(crate) struct CandidateMarkIndex {
    buckets: Vec<u32>,
    mask: usize,
    entries: Vec<CandidateMarkEntry>,
    retained: Vec<Vec<bool>>,
    remaining: usize,
}

struct CandidateMarkEntry {
    block_id: BlockId,
    seg_idx: u32,
    pos: u32,
    next: u32,
}

#[inline]
fn mix_block_id(id: BlockId) -> usize {
    // Mix all 32 bytes so even synthetic test IDs varying only in trailing
    // bytes distribute uniformly across hash buckets.
    let w0 = u64::from_le_bytes([
        id.0[0], id.0[1], id.0[2], id.0[3], id.0[4], id.0[5], id.0[6], id.0[7],
    ]);
    let w1 = u64::from_le_bytes([
        id.0[8], id.0[9], id.0[10], id.0[11], id.0[12], id.0[13], id.0[14], id.0[15],
    ]);
    let w2 = u64::from_le_bytes([
        id.0[16], id.0[17], id.0[18], id.0[19], id.0[20], id.0[21], id.0[22], id.0[23],
    ]);
    let w3 = u64::from_le_bytes([
        id.0[24], id.0[25], id.0[26], id.0[27], id.0[28], id.0[29], id.0[30], id.0[31],
    ]);
    let mut h = w0 ^ w1.rotate_left(17) ^ w2.rotate_left(31) ^ w3.rotate_left(47);
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h as usize
}

impl CandidateMarkIndex {
    pub(crate) fn new(segments: &[Vec<BlockId>]) -> Self {
        let total: usize = segments.iter().map(Vec::len).sum();
        let bucket_count = total.saturating_mul(2).next_power_of_two().max(16);
        let mask = bucket_count - 1;
        let mut buckets = vec![0_u32; bucket_count];
        let mut entries = Vec::with_capacity(total);
        let mut retained = Vec::with_capacity(segments.len());
        for (seg_idx, block_ids) in segments.iter().enumerate() {
            retained.push(vec![false; block_ids.len()]);
            for (pos, &block_id) in block_ids.iter().enumerate() {
                let bucket = mix_block_id(block_id) & mask;
                let next = buckets[bucket];
                let slot = (entries.len() + 1) as u32;
                entries.push(CandidateMarkEntry {
                    block_id,
                    seg_idx: seg_idx as u32,
                    pos: pos as u32,
                    next,
                });
                buckets[bucket] = slot;
            }
        }
        Self {
            buckets,
            mask,
            entries,
            retained,
            remaining: total,
        }
    }

    #[inline]
    pub(crate) fn all_matched(&self) -> bool {
        self.remaining == 0
    }

    #[inline]
    pub(crate) fn mark_if_present(&mut self, live_id: BlockId) {
        if self.remaining == 0 {
            return;
        }
        let mut slot = self.buckets[mix_block_id(live_id) & self.mask];
        while slot != 0 {
            let entry = &self.entries[(slot - 1) as usize];
            if entry.block_id == live_id {
                let flag = &mut self.retained[entry.seg_idx as usize][entry.pos as usize];
                if !*flag {
                    *flag = true;
                    self.remaining -= 1;
                }
            }
            slot = entry.next;
        }
    }

    pub(crate) fn retain_matched(self, segments: &mut [Vec<BlockId>]) {
        for (block_ids, flags) in segments.iter_mut().zip(self.retained) {
            let mut index = 0_usize;
            block_ids.retain(|_| {
                let keep = flags[index];
                index += 1;
                keep
            });
        }
    }
}

fn verify_run_and_payload_slice<'a>(
    encoded: &'a [u8],
    expected_digest: &[u8; 32],
) -> io::Result<&'a [u8]> {
    if encoded.len() < RUN_HEADER_BYTES + 32 + RUN_FOOTER_BYTES
        || encoded.len() > RUN_MAX_BYTES
        || &encoded[..8] != RUN_MAGIC
    {
        return Err(invalid_data("backup GC run header is invalid"));
    }
    let version = u32::from_le_bytes(
        encoded[8..12]
            .try_into()
            .map_err(|_| invalid_data("backup GC run version length mismatch"))?,
    );
    if version != FORMAT_VERSION {
        return Err(invalid_data("backup GC run header is invalid"));
    }
    let count = u32::from_le_bytes(
        encoded[12..16]
            .try_into()
            .map_err(|_| invalid_data("backup GC run count length mismatch"))?,
    ) as usize;
    let expected = count
        .checked_mul(32)
        .and_then(|bytes| RUN_HEADER_BYTES.checked_add(bytes))
        .and_then(|bytes| bytes.checked_add(RUN_FOOTER_BYTES))
        .ok_or_else(|| invalid_data("backup GC run length overflow"))?;
    if count == 0 || count > IDS_PER_RUN || expected != encoded.len() {
        return Err(invalid_data("backup GC run length mismatch"));
    }
    let digest_offset = encoded.len() - 32;
    if blake3::hash(&encoded[..digest_offset]).as_bytes() != &encoded[digest_offset..] {
        return Err(invalid_data("backup GC run BLAKE3 mismatch"));
    }
    // A valid run other than the one this set wrote (a swapped or replaced
    // region) would silently change liveness.
    if &encoded[digest_offset..] != expected_digest {
        return Err(invalid_data("backup GC run is not the run this set wrote"));
    }
    let crc_offset = digest_offset - 4;
    let stored_crc = u32::from_le_bytes(
        encoded[crc_offset..digest_offset]
            .try_into()
            .map_err(|_| invalid_data("backup GC run CRC length mismatch"))?,
    );
    if crc32c::crc32c(&encoded[..crc_offset]) != stored_crc {
        return Err(invalid_data("backup GC run CRC32C mismatch"));
    }
    let payload = &encoded[RUN_HEADER_BYTES..crc_offset];
    let chunks = payload.as_chunks::<32>().0;
    for pair in chunks.windows(2) {
        if pair[0] >= pair[1] {
            return Err(invalid_data("backup GC run is not strictly sorted"));
        }
    }
    Ok(payload)
}

#[cfg(test)]
fn decode_run(encoded: &[u8]) -> io::Result<Vec<BlockId>> {
    if encoded.len() < 32 {
        return Err(invalid_data("backup GC run header is invalid"));
    }
    let expected_digest: [u8; 32] = encoded[encoded.len() - 32..]
        .try_into()
        .map_err(|_| invalid_data("backup GC run footer length mismatch"))?;
    let payload = verify_run_and_payload_slice(encoded, &expected_digest)?;
    Ok(payload
        .as_chunks::<32>()
        .0
        .iter()
        .map(|chunk| BlockId(*chunk))
        .collect())
}

#[cfg(test)]
#[path = "backup_gc_tests.rs"]
mod tests;
