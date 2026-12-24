//! Immutable, content-addressed blocks written before their referencing commit.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

use uuid::Uuid;

use crate::generated_tofudb_ir::BLOCK_PAYLOAD_CACHE_ENTRY_OVERHEAD_BYTES;
use crate::payload_manifest::{PayloadManifest, PayloadSegmentReference};
use crate::payload_segment::{
    CatalogLocationTable, PayloadSegment, PayloadSegmentStore, MAX_SEGMENT_BLOCKS,
    MAX_SEGMENT_PAYLOAD_BYTES,
};
#[cfg(test)]
use crate::vfs::VfsPositionedReader;
use crate::vfs::{
    hyphenated_temporary_name, is_hyphenated_temporary_name, sync_all_barrier,
    sync_directory_barrier, DirectoryEntry, FileKind, OpenRequest, RealVfs, Vfs, VfsFile,
};
use crate::FORMAT_VERSION;

const MAGIC: &[u8; 8] = b"TDBBLK01";
pub(crate) const HEADER_BYTES: usize = 8 + 4 + 4;
/// Seekable chunked Zstd loose block format (`version = 2`). Each 64 KiB
/// logical chunk is compressed independently with Zstd level 1 and indexed by
/// a trailing `chunk_count * 4` byte seek table before the CRC32C/BlockId
/// footer, preserving O(1) single-pread random access for `HistorySourceHandle`.
const COMPRESSED_BLOCK_VERSION: u32 = 2;
/// The newest loose-block format this engine reads. Opening an authority that
/// holds a newer block fails at open, before any payload is read, instead of
/// failing part-way through recovery with an integrity error.
pub const MAX_SUPPORTED_BLOCK_VERSION: u32 = COMPRESSED_BLOCK_VERSION;
const V2_HEADER_BYTES: usize = 8 + 4 + 4 + 4;
const V2_CHUNK_BYTES: usize = 64 * 1024;
const FOOTER_BYTES: usize = 4 + 32;
/// Smallest loose block file the read path accepts (an empty payload).
pub(crate) const MIN_BLOCK_FILE_BYTES: u64 = (HEADER_BYTES + FOOTER_BYTES) as u64;
pub const MAX_BLOCK_BYTES: usize = 4 * 1024 * 1024;
const MAX_BLOCK_FILE_BYTES: u64 = (HEADER_BYTES + MAX_BLOCK_BYTES + FOOTER_BYTES) as u64;

/// Union bloom filter over every block ID packed into a live payload
/// segment. Content hashes are uniformly random, so a segment's
/// first/last ID range overlaps virtually every probe: without this
/// filter, every durable-read probe of a fresh block scans every
/// published segment — O(segments) per probe, and segments accumulate
/// one per checkpoint batch, i.e. O(commits) over the store's lifetime.
/// The filter has no false negatives for currently packed blocks, so a
/// miss proves the block is not segment-resident and the scan is
/// skipped; false positives only cost the scan the pre-filter code
/// always paid. In-memory only, built from the manifest's segment
/// indexes off the authority mutex (`BlockStore::build_packed_filter`, run
/// by the online GC driver; only a recovery open or the first install of a
/// store with nothing catalogued builds it in place) and re-built there
/// (geometric growth, amortized O(1) per insert) once insertions saturate
/// its capacity — a bloom filter cannot be resized in place, and an
/// over-full filter degenerates to the pre-filter O(segments) scan. Sized at 16 bits per packed block
/// (1M blocks ≈ 2 MiB) with ~11 hash rounds for a sub-0.1%
/// false-positive rate at capacity. Segment removals (merge, GC) leave
/// stale bits — harmless false positives only, absorbed by the same
/// capacity headroom.
///
/// Negative answers are trusted only for a catalog publication whose every
/// segment the filter covers, tracked per segment. Every publication keeps
/// that true: `verify_payload_segment` inserts each segment a publisher
/// builds, and the install reads any catalogued segment still uncovered
/// (docs/TOFUDB_BLOCK_READ_PATH.md, "Packed filter across publications").
const PACKED_FILTER_MIN_BITS: usize = 1 << 20;
const PACKED_FILTER_BITS_PER_BLOCK: usize = 16;
const PACKED_FILTER_ROUNDS: u64 = 11;

/// Fault injection for the engine-certification rollback drill
/// (docs/NATIVE_STORAGE_LIFECYCLE.md, "Engine certification gate"): a
/// daemon launched with `TOFU_DB_FAILPOINT=packed_filter_build_pause` holds
/// its online GC driver's packed-filter build open after the first index
/// (`BlockStore::build_packed_filter_pausing`). Unset in every other launch.
pub(crate) const FAILPOINT_ENVIRONMENT: &str = "TOFU_DB_FAILPOINT";
pub(crate) const PACKED_FILTER_BUILD_PAUSE_FAILPOINT: &str = "packed_filter_build_pause";
/// How soon a paused build notices that its `check` fails (a driver stop).
const PACKED_FILTER_PAUSE_STOP_POLL: Duration = Duration::from_millis(10);

pub(crate) fn packed_filter_build_pause_armed() -> bool {
    std::env::var_os(FAILPOINT_ENVIRONMENT)
        .is_some_and(|value| value == PACKED_FILTER_BUILD_PAUSE_FAILPOINT)
}

struct PackedBlockFilter {
    words: Vec<u64>,
    mask: usize,
    built: bool,
    /// Insertions that set a bit since the last build, compared against
    /// `capacity_blocks` to make the off-mutex geometric rebuild due
    /// (`BlockStore::build_packed_filter`). Re-inserting a block the filter
    /// already holds (a merged or rewritten segment) sets no bit and adds no
    /// load.
    insertions: usize,
    capacity_blocks: usize,
    /// Negative answers cover exactly this process-local catalog publication.
    covered_catalog_publication: u64,
    /// Segments whose every block ID the bits hold, with the exact reference
    /// their verified index matched.
    covered_segments: HashMap<Uuid, PayloadSegmentReference>,
    /// Covered segments outside the installed catalog, oldest first: verified
    /// for a publication that has not installed yet, or never will.
    uncatalogued_segments: VecDeque<Uuid>,
}

impl PackedBlockFilter {
    fn empty() -> Self {
        Self {
            words: Vec::new(),
            mask: 0,
            built: false,
            insertions: 0,
            capacity_blocks: 0,
            covered_catalog_publication: 0,
            covered_segments: HashMap::new(),
            uncatalogued_segments: VecDeque::new(),
        }
    }

    /// Builds a filter with room for `blocks` currently packed IDs plus
    /// an equal share of future insertions, so rebuilds stay geometric.
    fn with_capacity(blocks: usize) -> Self {
        let bits = blocks
            .saturating_mul(2)
            .saturating_mul(PACKED_FILTER_BITS_PER_BLOCK)
            .max(PACKED_FILTER_MIN_BITS)
            .next_power_of_two();
        Self {
            words: vec![0; bits / 64],
            mask: bits - 1,
            built: true,
            insertions: 0,
            capacity_blocks: bits / PACKED_FILTER_BITS_PER_BLOCK,
            covered_catalog_publication: 0,
            covered_segments: HashMap::new(),
            uncatalogued_segments: VecDeque::new(),
        }
    }

    fn saturated(&self) -> bool {
        self.insertions >= self.capacity_blocks
    }

    /// Double hashing off the content hash itself: the ID is already a
    /// uniform digest, so slicing two u64 words yields independent
    /// bases. The odd step guarantees a full period mod 2^k.
    fn hashes(id: BlockId) -> (u64, u64) {
        let base = u64::from_le_bytes([
            id.0[0], id.0[1], id.0[2], id.0[3], id.0[4], id.0[5], id.0[6], id.0[7],
        ]);
        let step = u64::from_le_bytes([
            id.0[8], id.0[9], id.0[10], id.0[11], id.0[12], id.0[13], id.0[14], id.0[15],
        ]) | 1;
        (base, step)
    }

    fn insert(&mut self, id: BlockId) {
        if self.words.is_empty() {
            return;
        }
        #[cfg(test)]
        packed_filter_counters::note_insert();
        let (mut position, step) = Self::hashes(id);
        let mut added = false;
        for _ in 0..PACKED_FILTER_ROUNDS {
            let bit = (position as usize) & self.mask;
            let word = &mut self.words[bit / 64];
            added |= *word & (1 << (bit % 64)) == 0;
            *word |= 1 << (bit % 64);
            position = position.wrapping_add(step);
        }
        if added {
            self.insertions += 1;
        }
    }

    fn covers_segment(&self, reference: &PayloadSegmentReference) -> bool {
        self.covered_segments.get(&reference.segment_id) == Some(reference)
    }

    fn covers_catalog(&self, catalog: &PayloadManifest) -> bool {
        self.built
            && catalog
                .segments
                .iter()
                .all(|reference| self.covers_segment(reference))
    }

    /// Inserts every block ID of one verified segment index. Records of
    /// segments outside the installed catalog are bounded by one catalog
    /// (`MAX_PAYLOAD_SEGMENTS`, the most one publication can add); forgetting
    /// the oldest record keeps its bits and only costs an index read if that
    /// segment is ever installed.
    fn cover_segment(
        &mut self,
        reference: &PayloadSegmentReference,
        ids: impl Iterator<Item = BlockId>,
    ) {
        if !self.built || self.covers_segment(reference) {
            return;
        }
        for id in ids {
            self.insert(id);
        }
        self.covered_segments
            .insert(reference.segment_id, *reference);
        self.uncatalogued_segments.push_back(reference.segment_id);
        if self.uncatalogued_segments.len() > crate::payload_manifest::MAX_PAYLOAD_SEGMENTS {
            if let Some(oldest) = self.uncatalogued_segments.pop_front() {
                self.covered_segments.remove(&oldest);
            }
        }
    }

    /// Keeps the coverage records of the installed catalog and of segments
    /// still awaiting publication. Dropped segments keep their bits: harmless
    /// positives until the next rebuild.
    fn retain_catalog(&mut self, catalog: &HashSet<Uuid>) {
        self.uncatalogued_segments
            .retain(|segment_id| !catalog.contains(segment_id));
        let pending: HashSet<Uuid> = self.uncatalogued_segments.iter().copied().collect();
        self.covered_segments
            .retain(|segment_id, _| catalog.contains(segment_id) || pending.contains(segment_id));
    }

    fn may_contain(&self, id: BlockId) -> bool {
        if self.words.is_empty() {
            return false;
        }
        let (mut position, step) = Self::hashes(id);
        for _ in 0..PACKED_FILTER_ROUNDS {
            let bit = (position as usize) & self.mask;
            if self.words[bit / 64] & (1 << (bit % 64)) == 0 {
                return false;
            }
            position = position.wrapping_add(step);
        }
        true
    }
}

#[cfg(test)]
pub(crate) mod packed_filter_counters {
    use std::cell::Cell;

    thread_local! {
        static INSERTS: Cell<u64> = const { Cell::new(0) };
    }

    pub(crate) fn note_insert() {
        INSERTS.with(|count| count.set(count.get() + 1));
    }

    /// Block IDs inserted into a packed filter on this thread since the last call.
    pub(crate) fn take_inserts() -> u64 {
        INSERTS.with(|count| count.replace(0))
    }
}

/// Per-open exact locations (segment, verified index position) for the
/// active-WAL block IDs. Dropped after replay; never a durable index or a
/// cross-open authority. `complete` means every catalogued index was read
/// and verified, so an unlocated ID is in no catalogued segment.
#[derive(Default)]
pub(crate) struct CarriedRecoveryLookup {
    /// Only for an exclusive open with neither payload nor history catalog.
    loose: Option<Box<LooseReplay>>,
    /// Reused only during this open. The envelope bounds one carried
    /// payload independently of the number of records in the WAL.
    hash_input: Vec<u8>,
    locations: BTreeMap<BlockId, (Option<(PayloadSegmentReference, u32)>, bool)>,
    complete: bool,
    /// The persisted recovery witness matched CONTROL's payload manifest:
    /// every selected ID's presence was proven when its transaction
    /// committed against a catalog no newer than the witnessed one, so
    /// replay existence checks trust the witness instead of reading the
    /// catalog. Byte reads still verify through the ordinary paths.
    witnessed: bool,
    history: Option<(
        Arc<crate::history_payload::Catalog>,
        crate::history_payload::RecoveryLookup,
    )>,
}

impl CarriedRecoveryLookup {
    pub(crate) fn without_catalog() -> Self {
        Self {
            loose: Some(Box::default()),
            ..Self::default()
        }
    }

    fn carried_id(&mut self, payload: &[u8]) -> BlockId {
        // A single contiguous hash lets BLAKE3 process independent chunks
        // together, even though the domain is shorter than one chunk.
        self.hash_input.clear();
        self.hash_input.extend_from_slice(BlockId::DOMAIN);
        self.hash_input.extend_from_slice(payload);
        BlockId(*blake3::hash(&self.hash_input).as_bytes())
    }

    pub(crate) fn is_witnessed(&self) -> bool {
        self.witnessed
    }

    pub(crate) fn witnessed_present(&self, id: BlockId) -> bool {
        self.witnessed && self.locations.contains_key(&id)
    }
}

#[cfg(test)]
impl CarriedRecoveryLookup {
    pub(crate) fn is_complete_for_test(&self) -> bool {
        self.complete
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BlockTemporaryFileCandidate {
    pub path: PathBuf,
    pub file_bytes: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BlockTemporaryFilePlan {
    pub scanned_entries: u64,
    pub candidate: Option<BlockTemporaryFileCandidate>,
    pub more_candidates: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BlockWriteMetrics {
    /// Loose block files physically written and fsynced.
    pub blocks_written: u64,
    pub bytes_written: u64,
    /// Payloads staged into the pending set (memory-only until the next
    /// checkpoint materializes them). `bytes_staged` uses the deterministic
    /// encoded length (header + payload + footer), matching `bytes_written`.
    pub blocks_staged: u64,
    pub bytes_staged: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct BlockRemovalMetrics {
    pub blocks_removed: u64,
    pub bytes_removed: u64,
}

/// What one online-GC deletion hold did with one loose block file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LooseRemoval {
    /// The hold's validation kept the file.
    Kept,
    /// The file was already gone.
    Missing,
    /// The hold unlinked the file; its shard directory still needs a barrier.
    Unlinked { bytes: u64 },
}

#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BlockId(pub [u8; 32]);

impl fmt::Debug for BlockId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

impl BlockId {
    const DOMAIN: &'static [u8] = b"tofu-db:block:v1\0";

    pub fn for_payload(payload: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(Self::DOMAIN);
        hasher.update(payload);
        Self(*hasher.finalize().as_bytes())
    }

    pub fn to_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut result = String::with_capacity(64);
        for byte in self.0 {
            result.push(HEX[(byte >> 4) as usize] as char);
            result.push(HEX[(byte & 0x0f) as usize] as char);
        }
        result
    }

    fn from_hex(value: &str) -> io::Result<Self> {
        if value.len() != 64 {
            return Err(invalid_data("block filename hash length mismatch"));
        }
        let mut bytes = [0_u8; 32];
        for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let high = hex_nibble(pair[0])?;
            let low = hex_nibble(pair[1])?;
            bytes[index] = (high << 4) | low;
        }
        Ok(Self(bytes))
    }
}

fn hex_nibble(value: u8) -> io::Result<u8> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'a'..=b'f' => Ok(value - b'a' + 10),
        _ => Err(invalid_data("block filename contains non-canonical hex")),
    }
}

/// Default byte budget for the verified block payload cache. Content is
/// immutable and addressed by its hash, so a hit always returns the exact
/// bytes the identifier names; the bound keeps the cache inside the personal
/// resource budget on long-lived authorities.
const DEFAULT_BLOCK_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// A decompression result is never a verified block, even if its source
/// and a requested payload happen to have the same content ID.
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
enum BlockCacheKey {
    Payload(BlockId),
    HistoryChunk {
        source: BlockId,
        source_bytes: u32,
        index: u32,
    },
}

/// One byte-bounded CLOCK for verified block payloads and history chunks.
/// Ordinary payloads enter only after on-disk verification. A history chunk
/// can only save decompression after comparing the actual compressed bytes
/// read from the source. Its requested slice still needs a full content hash.
///
/// Each entry is charged its payload's allocated capacity plus a fixed
/// metadata overhead (slot, index entry, shared-vector header), so the one
/// launch-derived byte budget bounds small and zero-byte payloads too.
/// Concurrent readers acquire only `RwLock::read()` and flip an entry's atomic
/// `referenced` bit (read-before-write to avoid shared cache-line bouncing);
/// eviction on miss runs under `RwLock::write()` in O(1) amortized time with
/// exact byte-budget accounting. Each entry carries a monotonic generation so
/// lazy removal tombstones in the CLOCK ring never alias a later reinsertion.
struct BlockPayloadCache {
    entries: HashMap<BlockCacheKey, CacheEntry>,
    clock: VecDeque<(BlockCacheKey, u64)>,
    next_generation: u64,
    resident_bytes: usize,
    capacity_bytes: usize,
    /// Recently decoded entity B+Tree pages evicted from `entries` upon
    /// admission into `DecodedPageCache`, bounded by
    /// `MAX_PERSISTED_PAYLOAD_HINTS`. Resolved against `CatalogLocationTable`
    /// during `save_read_hints` (never a durability or dedupe witness).
    decoded_entity_pages: VecDeque<BlockId>,
    decoded_entity_pages_set: HashSet<BlockId>,
    /// Boot-critical block IDs (roots and `trash_migration_check` descent
    /// pages) pinned to the newest end of `payload-read-hints.cache` on save,
    /// bounded by `MAX_PERSISTED_PAYLOAD_HINTS`.
    boot_priority_pages: VecDeque<BlockId>,
    boot_priority_pages_set: HashSet<BlockId>,
}

struct CacheEntry {
    payload: Arc<Vec<u8>>,
    charge: usize,
    generation: u64,
    referenced: AtomicBool,
}

fn cache_charge(payload: &Vec<u8>) -> usize {
    payload
        .capacity()
        .saturating_add(BLOCK_PAYLOAD_CACHE_ENTRY_OVERHEAD_BYTES)
}

impl BlockPayloadCache {
    fn new(capacity_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            clock: VecDeque::new(),
            next_generation: 0,
            resident_bytes: 0,
            capacity_bytes,
            decoded_entity_pages: VecDeque::new(),
            decoded_entity_pages_set: HashSet::new(),
            boot_priority_pages: VecDeque::new(),
            boot_priority_pages_set: HashSet::new(),
        }
    }

    fn note_decoded_entity_page(&mut self, id: BlockId) {
        if self.decoded_entity_pages_set.insert(id) {
            self.decoded_entity_pages.push_back(id);
            while self.decoded_entity_pages.len()
                > crate::generated_tofudb_ir::MAX_PERSISTED_PAYLOAD_HINTS
            {
                if let Some(oldest) = self.decoded_entity_pages.pop_front() {
                    self.decoded_entity_pages_set.remove(&oldest);
                }
            }
        }
    }

    fn note_boot_priority_pages(&mut self, ids: &[BlockId]) {
        for &id in ids {
            if !self.boot_priority_pages_set.insert(id) {
                if let Some(position) = self
                    .boot_priority_pages
                    .iter()
                    .position(|entry| *entry == id)
                {
                    self.boot_priority_pages.remove(position);
                }
            }
            self.boot_priority_pages.push_back(id);
            while self.boot_priority_pages.len()
                > crate::generated_tofudb_ir::MAX_PERSISTED_PAYLOAD_HINTS
            {
                if let Some(oldest) = self.boot_priority_pages.pop_front() {
                    self.boot_priority_pages_set.remove(&oldest);
                }
            }
        }
    }

    /// Snapshots deterministic, bounded hint-seeding candidates in
    /// highest-priority-first (newest-first) order:
    /// `(boot_priority, decoded_entity_pages, cached_payloads)`.
    fn snapshot_hint_candidates(&self, limit: usize) -> (Vec<BlockId>, Vec<BlockId>, Vec<BlockId>) {
        let cap = limit.min(crate::generated_tofudb_ir::MAX_PERSISTED_PAYLOAD_HINTS);
        if cap == 0 {
            return (Vec::new(), Vec::new(), Vec::new());
        }
        let boot = self
            .boot_priority_pages
            .iter()
            .rev()
            .take(cap)
            .copied()
            .collect();
        let decoded = self
            .decoded_entity_pages
            .iter()
            .rev()
            .take(cap)
            .copied()
            .collect();
        let mut referenced = Vec::new();
        let mut unreferenced = Vec::new();
        for (key, generation) in self.clock.iter().rev() {
            if referenced.len().saturating_add(unreferenced.len()) >= cap {
                break;
            }
            let BlockCacheKey::Payload(id) = *key else {
                continue;
            };
            let Some(entry) = self
                .entries
                .get(key)
                .filter(|entry| entry.generation == *generation)
            else {
                continue;
            };
            if entry.referenced.load(Ordering::Relaxed) {
                referenced.push(id);
            } else {
                unreferenced.push(id);
            }
        }
        let remaining = cap.saturating_sub(referenced.len());
        referenced.extend(unreferenced.into_iter().take(remaining));
        (boot, decoded, referenced)
    }

    fn get(&self, id: BlockId) -> Option<Arc<Vec<u8>>> {
        self.get_key(BlockCacheKey::Payload(id))
    }

    fn get_key(&self, id: BlockCacheKey) -> Option<Arc<Vec<u8>>> {
        let entry = self.entries.get(&id)?;
        if !entry.referenced.load(Ordering::Relaxed) {
            entry.referenced.store(true, Ordering::Relaxed);
        }
        Some(Arc::clone(&entry.payload))
    }

    /// Read-only lookup for probe paths: a hit skips the recency update a
    /// full `get` would perform, and a miss never needed it.
    fn peek_shared(&self, id: BlockId) -> Option<Arc<Vec<u8>>> {
        self.entries
            .get(&BlockCacheKey::Payload(id))
            .map(|entry| Arc::clone(&entry.payload))
    }

    fn insert_shared(&mut self, id: BlockId, payload: Arc<Vec<u8>>) {
        self.insert_key(BlockCacheKey::Payload(id), payload);
    }

    fn insert_key(&mut self, id: BlockCacheKey, payload: Arc<Vec<u8>>) {
        let charge = cache_charge(&payload);
        if self.capacity_bytes == 0 || charge > self.capacity_bytes {
            return;
        }
        if let Some(existing) = self.entries.get_mut(&id) {
            self.resident_bytes -= existing.charge;
            existing.payload = payload;
            existing.charge = charge;
            existing.referenced.store(true, Ordering::Relaxed);
            self.resident_bytes += charge;
        } else {
            // Evict before admitting so the budget never overflows even transiently.
            while !self.entries.is_empty()
                && self.resident_bytes.saturating_add(charge) > self.capacity_bytes
            {
                if !self.evict_one() {
                    break;
                }
            }
            let generation = self.next_generation;
            self.next_generation = self.next_generation.wrapping_add(1);
            self.entries.insert(
                id,
                CacheEntry {
                    payload,
                    charge,
                    generation,
                    referenced: AtomicBool::new(false),
                },
            );
            self.clock.push_back((id, generation));
            self.resident_bytes += charge;
        }
        self.evict_to_budget();
    }

    fn insert(&mut self, id: BlockId, payload: &[u8]) {
        if self.capacity_bytes == 0
            || payload
                .len()
                .saturating_add(BLOCK_PAYLOAD_CACHE_ENTRY_OVERHEAD_BYTES)
                > self.capacity_bytes
        {
            return;
        }
        self.insert_shared(id, Arc::new(payload.to_vec()));
    }

    fn remove(&mut self, id: BlockId) {
        self.remove_key(BlockCacheKey::Payload(id));
    }

    fn remove_key(&mut self, id: BlockCacheKey) {
        if let Some(removed) = self.entries.remove(&id) {
            self.resident_bytes -= removed.charge;
            if self.entries.is_empty() {
                self.entries = HashMap::new();
                self.clock = VecDeque::new();
            } else {
                if self.clock.len() > self.entries.len().saturating_mul(2) {
                    let entries = &self.entries;
                    self.clock.retain(|(candidate, generation)| {
                        entries
                            .get(candidate)
                            .is_some_and(|entry| entry.generation == *generation)
                    });
                    if self.clock.capacity() > self.clock.len().saturating_mul(2) {
                        self.clock.shrink_to_fit();
                    }
                }
                if self.entries.capacity() > self.entries.len().saturating_mul(4) {
                    self.entries.shrink_to_fit();
                }
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn clear(&mut self) {
        self.entries = HashMap::new();
        self.clock = VecDeque::new();
        self.resident_bytes = 0;
    }

    fn set_capacity_bytes(&mut self, capacity_bytes: usize) {
        self.capacity_bytes = capacity_bytes;
        if capacity_bytes == 0 {
            self.entries = HashMap::new();
            self.clock = VecDeque::new();
            self.resident_bytes = 0;
            return;
        }
        self.evict_to_budget();
    }

    fn evict_to_budget(&mut self) {
        while self.resident_bytes > self.capacity_bytes && self.evict_one() {}
    }

    fn evict_one(&mut self) -> bool {
        while let Some((candidate, generation)) = self.clock.pop_front() {
            let Some(entry) = self
                .entries
                .get(&candidate)
                .filter(|entry| entry.generation == generation)
            else {
                continue;
            };
            if entry.referenced.load(Ordering::Relaxed) {
                entry.referenced.store(false, Ordering::Relaxed);
                self.clock.push_back((candidate, generation));
            } else if let Some(removed) = self.entries.remove(&candidate) {
                self.resident_bytes -= removed.charge;
                return true;
            }
        }
        false
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Immutable source whose identity was computed before private capture.
/// The borrow forbids mutation until capture; fields have no public setters.
pub(crate) struct PreparedBlockSource<'a> {
    id: BlockId,
    encoded: &'a [u8],
}
impl<'a> PreparedBlockSource<'a> {
    pub(crate) fn new(encoded: &'a [u8]) -> io::Result<Self> {
        if encoded.len() > MAX_BLOCK_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepared block exceeds maximum size",
            ));
        }
        Ok(Self {
            id: BlockId::for_payload(encoded),
            encoded,
        })
    }
    pub(crate) fn id(&self) -> BlockId {
        self.id
    }
    pub(crate) fn capture(self) -> PreparedBlockPayload {
        PreparedBlockPayload {
            id: self.id,
            bytes: Arc::new(self.encoded.to_vec()),
        }
    }

    /// Hash the exact owned immutable allocation before entering publication.
    /// A later mutable Arc clone receives a different allocation through COW.
    pub(crate) fn capture_shared(bytes: Arc<Vec<u8>>) -> io::Result<PreparedBlockPayload> {
        let id = PreparedBlockSource::new(bytes.as_slice())?.id();
        Ok(PreparedBlockPayload { id, bytes })
    }
}

/// Content identity is bound to this immutable allocation. Shared readers
/// can clone the Arc; mutation of a clone creates a different allocation.
/// Only PreparedBlockSource capture methods mint a payload for publication.
#[derive(Clone)]
pub(crate) struct PreparedBlockPayload {
    id: BlockId,
    bytes: Arc<Vec<u8>>,
}
impl PreparedBlockPayload {
    pub(crate) fn id(&self) -> BlockId {
        self.id
    }
    pub(crate) fn shared(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.bytes)
    }
    pub(crate) fn byte_len(&self) -> usize {
        self.bytes.len()
    }
}

enum DeferredBlockInput<'a> {
    Bytes(Cow<'a, [u8]>),
    /// Identity computed by the caller from these exact immutable bytes
    /// (batch preparation hashes each payload once; restaging must not
    /// hash the same bytes a second time).
    Identified(BlockId, Cow<'a, [u8]>),
    Prepared(&'a PreparedBlockPayload),
}
impl AsRef<[u8]> for DeferredBlockInput<'_> {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Bytes(bytes) => bytes.as_ref(),
            Self::Identified(_, bytes) => bytes.as_ref(),
            Self::Prepared(payload) => payload.bytes.as_slice(),
        }
    }
}
impl DeferredBlockInput<'_> {
    fn len(&self) -> usize {
        self.as_ref().len()
    }
    fn id(&self) -> BlockId {
        match self {
            Self::Bytes(bytes) => BlockId::for_payload(bytes),
            Self::Identified(id, _) => *id,
            Self::Prepared(payload) => payload.id,
        }
    }
    fn into_shared(self) -> Arc<Vec<u8>> {
        match self {
            Self::Bytes(bytes) => Arc::new(bytes.into_owned()),
            Self::Identified(_, bytes) => Arc::new(bytes.into_owned()),
            Self::Prepared(payload) => payload.shared(),
        }
    }
}

/// One hash shard's share of a loose batch: staged payloads to materialize
/// and fsync-only marks, published together by one directory barrier.
#[derive(Default)]
struct LooseShardBatch {
    payloads: Vec<(BlockId, Arc<Vec<u8>>)>,
    sync_only: Vec<BlockId>,
    notify_gc: bool,
}

/// WAL-backed blocks not yet owned by an ordinary file or indexed history.
/// Synchronous checkpoints materialize them; online rotation publishes verified
/// locations inside immutable history before releasing these RAM copies.
/// `sync_only` names identifier-only files requiring a barrier before CONTROL.
/// Staged memory remains accounted across covered-prefix and live-window maps.
#[derive(Default)]
struct PendingBlocks {
    payloads: BTreeMap<BlockId, Arc<Vec<u8>>>,
    /// Covered-prefix staging transferred at rotation prepare. Indexed history
    /// publication releases its carried blocks; unpublished residuals return to
    /// the live map. In-flight pack plans retain their own Arc buffers.
    rotation_draining: BTreeMap<BlockId, Arc<Vec<u8>>>,
    sync_only: BTreeSet<BlockId>,
    /// Monotonic staging sequence per block so background packing groups blocks
    /// by temporal locality (oldest-first) instead of random cryptographic hash
    /// order, separating cold immutable history from bursty ephemeral rewrites.
    staged_order: std::collections::HashMap<BlockId, u64>,
    next_stage_seq: u64,
    /// Running staged-byte total for the packer's load gate. Maintained
    /// incrementally at every mutation: rescanning the whole set per call
    /// made the gate O(pending) per pack tick on large-write workloads.
    staged_bytes: u64,
}

/// During an exclusive open no other reader can observe the pending set.
/// Keep the final indexes here and move them into the fresh store once.
/// Only the current record needs an undo list for an ambiguous suffix.
#[derive(Default)]
struct LooseReplay {
    pending: PendingBlocks,
    new_payloads: Vec<BlockId>,
    loose_files: Vec<BlockId>,
}

impl LooseReplay {
    fn stage(&mut self, id: BlockId, payload: &[u8]) {
        let input = DeferredBlockInput::Bytes(Cow::Borrowed(payload));
        if self.pending.insert_staged(id, input) {
            self.new_payloads.push(id);
        }
    }

    fn admit(&mut self) {
        // A carried payload can also have a pre-crash loose file. Preserve
        // that file's barrier even if the bytes were recovered from the WAL.
        self.pending.sync_only.extend(self.new_payloads.drain(..));
        self.pending.sync_only.extend(self.loose_files.drain(..));
    }

    fn into_admitted(mut self) -> PendingBlocks {
        // A later missing reference can reject a whole unconfirmed record.
        // Keep any earlier identifier-only sync mark for the same block.
        for id in self.new_payloads {
            self.pending.undo_replay_insert(id);
        }
        self.pending
    }
}

impl PendingBlocks {
    /// Only undo a tentative insertion. An earlier identifier-only reference
    /// to this ID may already have an admitted sync obligation.
    fn undo_replay_insert(&mut self, id: BlockId) -> u64 {
        let payload = self.payloads.remove(&id).expect("newly staged payload");
        self.staged_bytes -= payload.len() as u64;
        self.staged_order.remove(&id);
        self.next_stage_seq -= 1;
        (HEADER_BYTES + payload.len() + FOOTER_BYTES) as u64
    }

    /// Current staged (not-yet-durable) payload bytes, including the
    /// rotation-draining prefix. Feeds the packer's defer-under-load gate.
    fn total_staged_bytes(&self) -> u64 {
        self.staged_bytes
    }

    fn payload_count(&self) -> usize {
        self.payloads.len() + self.rotation_draining.len()
    }

    fn remove(&mut self, id: BlockId) {
        for removed in [
            self.payloads.remove(&id),
            self.rotation_draining.remove(&id),
        ]
        .into_iter()
        .flatten()
        {
            self.staged_bytes = self.staged_bytes.saturating_sub(removed.len() as u64);
        }
        self.sync_only.remove(&id);
        self.staged_order.remove(&id);
    }

    fn insert_staged(&mut self, id: BlockId, payload: DeferredBlockInput<'_>) -> bool {
        // The same carried content may occur in many records. Let the
        // pending map itself deduplicate before taking ownership of bytes.
        let std::collections::btree_map::Entry::Vacant(slot) = self.payloads.entry(id) else {
            return false;
        };
        self.staged_bytes = self.staged_bytes.saturating_add(payload.len() as u64);
        slot.insert(payload.into_shared());
        self.next_stage_seq = self.next_stage_seq.wrapping_add(1);
        self.staged_order.entry(id).or_insert(self.next_stage_seq);
        true
    }

    /// Subtracts the byte total of every staged payload in `ids` and drops
    /// them; used by batch retire/flush paths.
    fn retire_staged(&mut self, ids: &BTreeSet<BlockId>) {
        for id in ids {
            self.remove(*id);
        }
    }
}

/// One off-authority payload-segment pack. A background worker builds the
/// segment file while commits keep staging; only an authority-locked caller
/// may publish the manifest reference and retire the staged copies. While a
/// pack is recorded here its block IDs are excluded from foreground
/// materialization snapshots, so a staged payload is never routed into two
/// segments. The state is in-memory only: after a crash the unpublished
/// segment file is an orphan and the WAL-carried payloads are re-staged.
enum BackgroundPack {
    Creating {
        segment_id: Uuid,
        ids: BTreeSet<BlockId>,
    },
    Completed {
        segment_id: Uuid,
        reference: Option<PayloadSegmentReference>,
        packed: BTreeSet<BlockId>,
        /// Staged blocks skipped because they were already observed in the
        /// named installed payload segment; confirmed under `&mut Engine`
        /// (with `note_relink`) before their staged copies are retired.
        deduplicated: BTreeMap<BlockId, Uuid>,
    },
    Publishing {
        segment_id: Uuid,
        merge_id: Option<Uuid>,
    },
}

/// Completed background pack handed off to the authority for publication.
pub(crate) struct CompletedBackgroundPack {
    pub segment_id: Uuid,
    pub reference: Option<PayloadSegmentReference>,
    pub packed: BTreeSet<BlockId>,
    pub deduplicated: BTreeMap<BlockId, Uuid>,
}

impl BackgroundPack {
    fn contains_id(&self, id: &BlockId) -> bool {
        match self {
            Self::Creating { ids, .. } => ids.contains(id),
            Self::Completed {
                packed,
                deduplicated,
                ..
            } => packed.contains(id) || deduplicated.contains_key(id),
            Self::Publishing { .. } => false,
        }
    }

    fn segment_id(&self) -> Uuid {
        match self {
            Self::Creating { segment_id, .. }
            | Self::Completed { segment_id, .. }
            | Self::Publishing { segment_id, .. } => *segment_id,
        }
    }
}

/// In-memory pack slots for one store: the sole in-flight reservation plus
/// the one the checkpoint drain most recently stole. Both transitions are
/// guarded by the same mutex so a completion can never race the abandonment
/// record it is checked against.
#[derive(Default)]
struct BackgroundPackSlots {
    active: Option<BackgroundPack>,
    /// Set by `fail_active_background_pack` when the drain's wait budget ran
    /// out with a create still in flight. The worker finishing that create
    /// must hear "stale" (its payloads were already packed by the
    /// foreground), never a hard mismatch error: a spurious failure round
    /// backs the worker off exactly while WAL retirement is behind, and the
    /// built segment would leak as an orphan.
    abandoned: Option<Uuid>,
}

/// Verdict of `BlockStore::complete_background_pack`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BackgroundPackCompletion {
    /// The reservation was still active; the segment awaits publication.
    Published,
    /// The checkpoint drain already packed these payloads in the foreground
    /// after its wait budget ran out. The segment is redundant: the caller
    /// reclaims its file and counts a discard, never a failure round.
    Stale,
}

/// Holds the sole pack reservation while the authority publishes or aborts.
/// The IDs move to the caller; this guard adds no payload/ID-set copy.
pub(crate) struct BackgroundPackPublication<'a> {
    store: &'a BlockStore,
    segment_id: Uuid,
}

#[cfg(test)]
type BackgroundPackHandoff<'a> = (
    PayloadSegmentReference,
    BTreeSet<BlockId>,
    BackgroundPackPublication<'a>,
);

impl Drop for BackgroundPackPublication<'_> {
    fn drop(&mut self) {
        let _ = self.store.fail_background_pack(self.segment_id);
    }
}

/// One live worker per store. The worker owns this registration, so spawn
/// failure, normal exit, and unwinding all restore synchronous preparation.
pub(crate) struct BackgroundPackerRegistration(Arc<BlockStore>);

impl Drop for BackgroundPackerRegistration {
    fn drop(&mut self) {
        self.0
            .background_packer_running
            .store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
enum HistoryRead<'a> {
    /// Foreground reads may populate the shared chunk cache.
    Point,
    Scan(&'a HistoryBatch),
    /// Bulk maintenance and dedup probes preserve foreground cache residency.
    Uncached,
    Recovery(&'a CarriedRecoveryLookup),
}

type SiblingRanges = Vec<(BlockId, std::ops::Range<usize>)>;

/// Physical hints for one leaf parent. The batch owns no payloads, handles
/// or cache budget. A frame is consumed on its first demanded read.
#[derive(Default)]
pub(crate) struct HistoryBatch {
    frames: std::cell::RefCell<HashMap<BlockCacheKey, SiblingRanges>>,
}

impl HistoryBatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.frames.borrow().is_empty()
    }

    fn admit_siblings(
        &self,
        requested: BlockId,
        frame: HistoryFrame,
        cache: &RwLock<BlockPayloadCache>,
    ) {
        let Some(siblings) = self.frames.borrow_mut().remove(&frame.key) else {
            return;
        };
        let chunk = &frame.bytes[..frame.decoded_len];
        for (id, range) in siblings {
            if id == requested {
                continue;
            }
            let Some(bytes) = chunk.get(range) else {
                continue;
            };
            let mut input = Vec::with_capacity(BlockId::DOMAIN.len() + bytes.len());
            input.extend_from_slice(BlockId::DOMAIN);
            input.extend_from_slice(bytes);
            // A failed sibling is never admitted. If demanded later it
            // follows the normal verified lookup and alternative copies.
            if let Some(payload) = verified_history_payload(id, input) {
                if let Ok(mut cache) = cache.write() {
                    cache.insert_shared(id, Arc::new(payload));
                }
            }
        }
    }
}

fn verified_history_payload(id: BlockId, mut input: Vec<u8>) -> Option<Vec<u8>> {
    let _verify =
        crate::fsync_stats::StageTimer::diagnostic(crate::fsync_stats::STAGE_BLOCK_CONTENT_VERIFY);
    if blake3::hash(&input).as_bytes() != &id.0 {
        return None;
    }
    input.copy_within(BlockId::DOMAIN.len().., 0);
    input.truncate(input.len() - BlockId::DOMAIN.len());
    Some(input)
}

enum HistorySourceEncoding {
    Raw,
    ChunkedZstd { chunk_ends: Box<[u32]> },
}

/// Immutable source framing is checked when opening. Each point read still
/// verifies its exact content ID. Handles share the existing cache budget at
/// one slot per maximum-sized history block, and never retain full sources.
struct HistorySourceHandle {
    file: crate::vfs::SharedReadFile,
    source_bytes: u32,
    encoding: HistorySourceEncoding,
}
struct HistoryFrame {
    key: BlockCacheKey,
    decoded_len: usize,
    bytes: Arc<Vec<u8>>,
}
impl HistorySourceHandle {
    fn read_payload_slice(
        &self,
        source: BlockId,
        offset: u32,
        bytes: &mut [u8],
        cache: Option<&RwLock<BlockPayloadCache>>,
        capture_frame: bool,
    ) -> io::Result<Option<HistoryFrame>> {
        if bytes.is_empty() {
            return Ok(None);
        }
        match &self.encoding {
            HistorySourceEncoding::Raw => {
                read_history_source_at(&self.file, HEADER_BYTES as u64 + u64::from(offset), bytes)?;
                Ok(None)
            }
            HistorySourceEncoding::ChunkedZstd { chunk_ends } => {
                let start = offset as usize;
                let end = start + bytes.len();
                let first_chunk = start / V2_CHUNK_BYTES;
                let last_chunk = (end - 1) / V2_CHUNK_BYTES;
                let comp_start = if first_chunk == 0 {
                    0usize
                } else {
                    chunk_ends[first_chunk - 1] as usize
                };
                let comp_end = chunk_ends[last_chunk] as usize;
                let mut comp_buf = vec![0_u8; comp_end - comp_start];
                read_history_source_at(
                    &self.file,
                    V2_HEADER_BYTES as u64 + comp_start as u64,
                    &mut comp_buf,
                )?;
                let mut dest_pos = 0usize;
                let mut frame = None;
                let capture = capture_frame && first_chunk == last_chunk;
                for chunk_idx in first_chunk..=last_chunk {
                    let c_start = if chunk_idx == 0 {
                        0usize
                    } else {
                        chunk_ends[chunk_idx - 1] as usize
                    };
                    let c_end = chunk_ends[chunk_idx] as usize;
                    let expected_chunk_len = (self.source_bytes as usize
                        - chunk_idx * V2_CHUNK_BYTES)
                        .min(V2_CHUNK_BYTES);
                    let compressed = &comp_buf[c_start - comp_start..c_end - comp_start];
                    let chunk_logical_start = chunk_idx * V2_CHUNK_BYTES;
                    let slice_start = start.saturating_sub(chunk_logical_start);
                    let slice_end = (end - chunk_logical_start).min(expected_chunk_len);
                    let copy_len = slice_end - slice_start;
                    let target = &mut bytes[dest_pos..dest_pos + copy_len];
                    let key = BlockCacheKey::HistoryChunk {
                        source,
                        source_bytes: self.source_bytes,
                        index: chunk_idx as u32,
                    };
                    // An immutable ID alone cannot detect a damaged file.
                    // Re-read every requested frame, including on hits. The
                    // cached suffix is the exact input to the Zstd decoder.
                    let (cached, admit) =
                        cache
                            .and_then(|cache| cache.read().ok())
                            .map_or((None, false), |cache| {
                                let charge = expected_chunk_len
                                    + compressed.len()
                                    + BLOCK_PAYLOAD_CACHE_ENTRY_OVERHEAD_BYTES;
                                (cache.get_key(key), charge <= cache.capacity_bytes)
                            });
                    if let Some(chunk) =
                        cached.filter(|chunk| chunk.get(expected_chunk_len..) == Some(compressed))
                    {
                        target.copy_from_slice(&chunk[slice_start..slice_end]);
                        if capture {
                            frame = Some(HistoryFrame {
                                key,
                                decoded_len: expected_chunk_len,
                                bytes: chunk,
                            });
                        }
                    } else {
                        let mut chunk = decompress_block_chunk(compressed, expected_chunk_len)?;
                        target.copy_from_slice(&chunk[slice_start..slice_end]);
                        // Charge both buffers as a single allocation under
                        // the existing shared CLOCK budget. No cache lock
                        // spans I/O, decompression or validation.
                        if let Some(cache) = cache.filter(|_| admit) {
                            chunk.reserve_exact(compressed.len());
                            chunk.extend_from_slice(compressed);
                            let chunk = Arc::new(chunk);
                            if capture {
                                frame = Some(HistoryFrame {
                                    key,
                                    decoded_len: expected_chunk_len,
                                    bytes: Arc::clone(&chunk),
                                });
                            }
                            if let Ok(mut cache) = cache.write() {
                                cache.insert_key(key, chunk);
                            }
                        }
                    }
                    dest_pos += copy_len;
                }
                Ok(frame)
            }
        }
    }
}
fn read_history_source_at(
    file: &crate::vfs::SharedReadFile,
    offset: u64,
    bytes: &mut [u8],
) -> io::Result<()> {
    file.read_exact_at_staged(
        offset,
        bytes,
        crate::fsync_stats::STAGE_BLOCK_HISTORY_SOURCE_WAIT,
        crate::fsync_stats::STAGE_BLOCK_HISTORY_SOURCE_READ,
    )
}
#[derive(Default)]
struct HistorySourceHandles {
    entries: BTreeMap<BlockId, (Arc<HistorySourceHandle>, u64)>,
    clock: u64,
}
impl HistorySourceHandles {
    fn trim(&mut self, maximum: usize) {
        while self.entries.len() > maximum {
            let Some(id) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, age))| age)
                .map(|(id, _)| *id)
            else {
                break;
            };
            self.entries.remove(&id);
        }
    }
    fn get(&mut self, id: BlockId) -> Option<Arc<HistorySourceHandle>> {
        self.clock = self.clock.saturating_add(1);
        self.entries.get_mut(&id).map(|(handle, age)| {
            *age = self.clock;
            Arc::clone(handle)
        })
    }
}

#[cfg(test)]
type InstallSwapHook = Box<dyn FnOnce(&BlockStore) + Send>;

pub struct BlockStore {
    root: PathBuf,
    vfs: Arc<dyn Vfs>,
    cache: RwLock<BlockPayloadCache>,
    payload_segments: Option<PayloadSegmentStore>,
    payload_manifest: RwLock<Option<PayloadManifest>>,
    history_payloads: RwLock<Option<Arc<crate::history_payload::Catalog>>>,
    history_source_handles: Mutex<HistorySourceHandles>,
    history_source_handle_limit: AtomicUsize,
    payload_routing: RwLock<crate::payload_routing::PayloadRouting>,
    read_hints: RwLock<crate::payload_hints::PayloadHints>,
    recovery_witness: RwLock<Option<crate::recovery_witness::RecoveryWitness>>,
    packed_filter: RwLock<PackedBlockFilter>,
    /// Runs once inside the next install, right before its catalog swap.
    #[cfg(test)]
    install_swap_hook: Mutex<Option<InstallSwapHook>>,
    next_payload_catalog_publication: AtomicU64,
    installed_payload_catalog_publication: AtomicU64,
    /// Exact block locations of one catalog publication, shared by foreground
    /// reads, dedupe and membership probes and whole-store passes
    /// (docs/TOFUDB_BLOCK_READ_PATH.md, "Published catalog location table").
    /// Reconstructible memory: the first traversal pass publishes the table it
    /// builds, and the maintenance worker derives each later publication's
    /// table off the authority mutex.
    catalog_locations: RwLock<Option<PublishedCatalogLocations>>,
    /// Event-driven wakeup callback registered by the maintenance drain driver
    /// so catalog updates trigger location derivation without idle polling.
    catalog_location_wake: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    pending: Mutex<PendingBlocks>,
    /// Exact count of `pending.payloads.len() + pending.rotation_draining.len()`
    /// updated under `pending` lock (`Ordering::Release`) so concurrent readers
    /// skip `self.pending.lock()` with one `Ordering::Acquire` load whenever empty.
    pending_count: AtomicUsize,
    background_pack: Mutex<BackgroundPackSlots>,
    background_pack_signal: Condvar,
    background_pack_revision: AtomicU64,
    foreground_drain_requested: AtomicBool,
    background_packer_running: AtomicBool,
    background_drain_requested: AtomicBool,
    blocks_written: AtomicU64,
    bytes_written: AtomicU64,
    blocks_staged: AtomicU64,
    bytes_staged: AtomicU64,
    /// Monotonic counter bumped on every physical loose/temp/manifest mutation
    /// so online GC's O(1) persistent state-change gate detects any mutation
    /// without scanning loose shards.
    loose_mutation_generation: AtomicU64,
    /// Event-driven wakeup signal registered by the online GC driver so real
    /// mutations immediately wake a quiescent collector without periodic polls.
    online_gc_change_signal: Mutex<Option<crate::authority_gc_online::OnlineGcStateChangeSignal>>,
    relink_fence: Mutex<RelinkFence>,
    publication_windows: Mutex<PublicationWindows>,
    /// Pre-built payload segments created outside the authority mutex (DB-5
    /// deferred spills and off-lock overlay merges) before catalog adoption.
    /// Included in `protected_segment_ids()` so online GC never sweeps them.
    external_protected_segments: Mutex<BTreeSet<Uuid>>,
    /// A previous opener may have created a visible shard without completing
    /// its root barrier. One successful root sync covers all inherited names.
    inherited_shards_published: Mutex<bool>,
    /// Serialize creation and marking within each hash shard so a competing
    /// writer cannot observe AlreadyExists before the creator records its debt.
    unpublished_shards: [Mutex<bool>; 256],
    /// `<store>/blocks-overflow` ([`OVERFLOW_DIRECTORY`]).
    overflow_root: PathBuf,
    /// Hash shards whose directory refused a block's name. Their new blocks go
    /// to `overflow_root/<xx>/<yy>/`, and reads, listings and deletions look
    /// there after the shard directory. The durable mark is the shard's
    /// directory under `overflow_root`, which open lists.
    overflowed_shards: [AtomicBool; 256],
    published_overflow: Mutex<PublishedOverflow>,
    /// Per hash shard, the overflow leaves holding renames or unlinks that no
    /// directory barrier covers yet (`sync_block_shard`, `sync_copy_shard`).
    unbarriered_overflow_leaves: [Mutex<UnbarrieredLeaves>; 256],
    /// Monotonic O(1) store-format watermark (`<data_dir>/store-format.v1`)
    /// shared with `PayloadSegmentStore`.
    store_format: Arc<crate::store_format::StoreFormatTracker>,
}

#[derive(Default)]
struct PublishedOverflow {
    /// A barrier on blocks-overflow has covered every shard found at open.
    inherited_shards: bool,
    /// Overflow leaves (`shard << 8 | leaf`) whose names this store made durable.
    leaves: HashSet<u16>,
}

/// Overflow leaves of one hash shard awaiting a directory barrier. Each note
/// stamps its leaf with a fresh sequence, so a barrier releases only the
/// leaves no rename or unlink touched again while it synced them, and two
/// concurrent barriers each finish their own syncs.
struct UnbarrieredLeaves {
    next: u64,
    leaves: BTreeMap<u8, u64>,
}

impl UnbarrieredLeaves {
    const fn new() -> Self {
        Self {
            next: 0,
            leaves: BTreeMap::new(),
        }
    }
}

/// Why one loose write failed: the directory refused the block's name (its
/// temporary create or its publishing rename), or anything else.
enum LooseWriteFailure {
    NameRefused(io::Error),
    Failed(io::Error),
}

impl LooseWriteFailure {
    fn naming(error: io::Error) -> Self {
        if crate::vfs::is_name_refusal(&error) {
            Self::NameRefused(error)
        } else {
            Self::Failed(error)
        }
    }

    fn into_error(self) -> io::Error {
        match self {
            Self::NameRefused(error) | Self::Failed(error) => error,
        }
    }
}

/// Sibling of `blocks/` for the loose blocks of hash shards whose directory
/// refused a name: `blocks-overflow/<xx>/<yy>/<id>.blk`
/// (docs/STORAGE_OPERATIONS.md, "Loose shards past a per-directory entry
/// cap"). Nothing is ever created inside a refusing shard directory for it.
/// Its existence marks the store feature `loose-overflow-v1`, which
/// `tofu-db --build-info` lists (`contracts/storage_v2.json`
/// `nativeStoreFeatures`).
pub(crate) const OVERFLOW_DIRECTORY: &str = crate::generated_storage_v2::LOOSE_OVERFLOW_DIRECTORY;

/// The hash shards with a directory under `overflow_root`; none without one.
fn overflowed_shards(vfs: &dyn Vfs, overflow_root: &Path) -> io::Result<[AtomicBool; 256]> {
    let shards = [const { AtomicBool::new(false) }; 256];
    match vfs.metadata(overflow_root) {
        Ok(FileKind::Directory) => {}
        Ok(FileKind::File) => return Err(invalid_data("block overflow root is a file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(shards),
        Err(error) => return Err(error),
    }
    let bounded = vfs.read_directory_bounded(overflow_root, 257)?;
    if bounded.has_more || bounded.entries.len() > 256 {
        return Err(invalid_data("block overflow shard count exceeds 256"));
    }
    for path in bounded.entries {
        let shard = shard_name_byte(&path)?;
        if vfs.metadata(&path)? != FileKind::Directory {
            return Err(invalid_data(
                "block overflow root contains a non-directory entry",
            ));
        }
        shards[usize::from(shard)].store(true, Ordering::Relaxed);
    }
    Ok(shards)
}

#[cfg(test)]
thread_local! {
    static TEST_SUPPORTED_BLOCK_VERSION: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

fn supported_block_version() -> u32 {
    #[cfg(test)]
    if let Some(version) = TEST_SUPPORTED_BLOCK_VERSION.with(std::cell::Cell::get) {
        return version;
    }
    MAX_SUPPORTED_BLOCK_VERSION
}

/// Runs `run` as an engine whose newest readable loose-block format is
/// `version`, so a specification can prove the open guard an engine that
/// predates a newer format would apply. Restores the previous value even when
/// the specification panics.
#[cfg(test)]
pub(crate) fn with_supported_block_version_for_test<T>(version: u32, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<u32>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_SUPPORTED_BLOCK_VERSION.with(|cell| cell.set(self.0));
        }
    }
    let previous = TEST_SUPPORTED_BLOCK_VERSION.with(|cell| cell.replace(Some(version)));
    let _restore = Restore(previous);
    run()
}

/// Refuses an authority whose loose blocks use a format newer than `supported`.
/// Each block contributes one read of its 16-byte header (magic, version,
/// payload length) and no payload byte; the scan stops at the first newer
/// block. Regular `blocks/<xx>/<id>.blk` and `blocks-overflow/<xx>/<yy>/<id>.blk`
/// files are both covered. Returns how many block headers it read.
pub(crate) fn scan_legacy_loose_headers(
    data_dir: &Path,
    vfs: &dyn Vfs,
    manifest: &mut crate::store_format::StoreFormatManifest,
) -> io::Result<u64> {
    let supported = supported_block_version();
    let mut scanned = 0_u64;
    for entry in vfs.read_directory_entries(&data_dir.join("blocks"))? {
        let kind = directory_entry_kind(vfs, &entry)?;
        if kind == FileKind::Directory {
            scanned += scan_block_directory(vfs, &entry.path, data_dir, supported, manifest)?;
        } else if kind == FileKind::File && is_block_file_name(&entry.path) {
            scanned += scan_block_header(vfs, &entry.path, data_dir, supported, manifest)?;
        }
    }
    let overflow_root = data_dir.join(OVERFLOW_DIRECTORY);
    match vfs.metadata(&overflow_root) {
        Ok(FileKind::Directory) => {
            for shard in vfs.read_directory_entries(&overflow_root)? {
                if directory_entry_kind(vfs, &shard)? != FileKind::Directory {
                    continue;
                }
                for leaf in vfs.read_directory_entries(&shard.path)? {
                    if directory_entry_kind(vfs, &leaf)? == FileKind::Directory {
                        scanned +=
                            scan_block_directory(vfs, &leaf.path, data_dir, supported, manifest)?;
                    }
                }
            }
        }
        Ok(FileKind::File) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(scanned)
}

fn directory_entry_kind(vfs: &dyn Vfs, entry: &DirectoryEntry) -> io::Result<FileKind> {
    match entry.kind {
        Some(kind) => Ok(kind),
        None => vfs.metadata(&entry.path),
    }
}

fn is_block_file_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".blk") && !name.starts_with(".new-"))
}

fn scan_block_directory(
    vfs: &dyn Vfs,
    directory: &Path,
    authority: &Path,
    supported: u32,
    manifest: &mut crate::store_format::StoreFormatManifest,
) -> io::Result<u64> {
    let mut scanned = 0_u64;
    for entry in vfs.read_directory_entries(directory)? {
        if !is_block_file_name(&entry.path) {
            continue;
        }
        if directory_entry_kind(vfs, &entry)? != FileKind::File {
            continue;
        }
        scanned += scan_block_header(vfs, &entry.path, authority, supported, manifest)?;
    }
    Ok(scanned)
}

fn scan_block_header(
    vfs: &dyn Vfs,
    path: &Path,
    authority: &Path,
    supported: u32,
    manifest: &mut crate::store_format::StoreFormatManifest,
) -> io::Result<u64> {
    let mut file = match vfs.open(
        path,
        OpenRequest {
            read: true,
            ..OpenRequest::default()
        },
    ) {
        Ok(file) => file,
        // A shard listing and the open are separate VFS calls; a block that
        // vanished between them is simply not part of this store.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut header = [0_u8; HEADER_BYTES];
    match file.read_exact_at(0, &mut header) {
        Ok(()) => {}
        // A file shorter than one header is not a complete block; the normal
        // read path reports that corruption if a committed reference names it.
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(0),
        Err(error) => return Err(error),
    }
    if &header[..8] != MAGIC {
        return Ok(0);
    }
    let version_bytes: [u8; 4] = header[8..12]
        .try_into()
        .map_err(|_| invalid_data("block header version truncated"))?;
    let version = u32::from_le_bytes(version_bytes);
    if version > supported {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            UnsupportedBlockFormat::loose_block(
                authority.to_path_buf(),
                path.to_path_buf(),
                version,
                supported,
            ),
        ));
    }
    manifest.observe_loose(authority, path, version);
    Ok(1)
}

#[cfg(test)]
fn scan_loose_block_headers(data_dir: &Path, vfs: &dyn Vfs, supported: u32) -> io::Result<u64> {
    with_supported_block_version_for_test(supported, || {
        scan_legacy_loose_headers(
            data_dir,
            vfs,
            &mut crate::store_format::StoreFormatManifest::initial(),
        )
    })
}

/// The kind of file that carries a newer format, so one refusal type can
/// describe loose blocks and payload segments without a second taxonomy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UnsupportedFormatFile {
    LooseBlock,
    PayloadSegment,
}

impl UnsupportedFormatFile {
    fn noun(self) -> &'static str {
        match self {
            Self::LooseBlock => "block",
            Self::PayloadSegment => "payload segment",
        }
    }
}

/// A loose block or payload segment written by an engine that knows a newer
/// format than this one. Opening the authority is refused before any payload
/// is read, so an old engine never half-reads a newer store and then reports a
/// generic integrity failure.
#[derive(Debug)]
pub struct UnsupportedBlockFormat {
    authority: PathBuf,
    block: PathBuf,
    file: UnsupportedFormatFile,
    found_version: u32,
    supported_version: u32,
}

impl UnsupportedBlockFormat {
    /// The engine-level error code. The storage-v2 wire keeps its shared
    /// taxonomy (`database_integrity`, non-retryable) and carries this text in
    /// the diagnostic, so adding a code here never widens the wire contract.
    pub const CODE: &'static str = "unsupported_block_format";

    pub fn code(&self) -> &'static str {
        Self::CODE
    }

    pub(crate) fn loose_block(
        authority: PathBuf,
        block: PathBuf,
        found_version: u32,
        supported_version: u32,
    ) -> Self {
        Self {
            authority,
            block,
            file: UnsupportedFormatFile::LooseBlock,
            found_version,
            supported_version,
        }
    }

    pub(crate) fn payload_segment(
        authority: PathBuf,
        segment: PathBuf,
        found_version: u32,
        supported_version: u32,
    ) -> Self {
        Self {
            authority,
            block: segment,
            file: UnsupportedFormatFile::PayloadSegment,
            found_version,
            supported_version,
        }
    }

    pub fn authority(&self) -> &Path {
        &self.authority
    }

    /// The loose block or payload segment file holding the newer format.
    pub fn block_path(&self) -> &Path {
        &self.block
    }

    pub fn found_version(&self) -> u32 {
        self.found_version
    }

    pub fn supported_version(&self) -> u32 {
        self.supported_version
    }
}

impl fmt::Display for UnsupportedBlockFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let noun = self.file.noun();
        write!(
            formatter,
            "authority {} contains {noun} {} written with format version {}, but this engine \
             supports {noun} formats up to version {}; upgrade the engine to one that supports \
             this {noun} format, or restore the authority from a backup written by this engine \
             version",
            self.authority.display(),
            self.block.display(),
            self.found_version,
            self.supported_version,
        )
    }
}

impl std::error::Error for UnsupportedBlockFormat {}

/// The typed refusal inside an open error, for callers that classify on it.
pub fn unsupported_block_format(error: &io::Error) -> Option<&UnsupportedBlockFormat> {
    error.get_ref()?.downcast_ref()
}

/// The byte a two-hex-digit shard or leaf directory name spells.
fn shard_name_byte(path: &Path) -> io::Result<u8> {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| invalid_data("block shard name is not UTF-8"))?;
    if name.len() != 2 {
        return Err(invalid_data("block shard name is not canonical"));
    }
    Ok((hex_nibble(name.as_bytes()[0])? << 4) | hex_nibble(name.as_bytes()[1])?)
}

/// Loose blocks written inside open off-mutex publication windows: a WAL
/// rotation from preparation to installation, and a history-compaction or
/// pack-adoption publication (docs/TOFUDB_ONLINE_GC.md rule S9). A window
/// makes its blocks reachable from engine state only when it installs, so
/// every online-GC mark captured while it is open includes the IDs
/// `put_loose` handled since it opened, plus its seed. Closing a window
/// drops its set; each set holds the loose blocks of one window.
#[derive(Default)]
struct PublicationWindows {
    next: u64,
    open: BTreeMap<u64, HashSet<BlockId>>,
}

/// Verified reads for one whole-store pass that resolves blocks by ID: online
/// GC marks and backup-prune marks (docs/TOFUDB_BLOCK_READ_PATH.md, "Catalog
/// location table for whole-store passes"). Construction streams every segment
/// index of the installed catalog once into a [`CatalogLocationTable`]. A
/// catalogued block then costs one binary search, at most one positioned
/// index-entry read and its payload read, where `get_traversal` walks every
/// segment witness and verifies a whole index per verified-index cache miss.
/// Staged and cached payloads are reused as by `get_traversal`, and nothing
/// is admitted to or reordered in the payload, verified-index or witness
/// caches. A block the table does not serve (not catalogued when the reader
/// was built, moved since, or a located read that failed) is read from its
/// loose file, then through the exact `get_uncached` path, which alone may
/// report it missing.
pub(crate) struct TraversalReader<'a> {
    blocks: &'a BlockStore,
    locations: Option<(&'a PayloadSegmentStore, Arc<CatalogLocationTable>)>,
    /// History routing pages this pass has validated (`get_batch`).
    checked_routing_pages: crate::history_payload::CheckedRoutingPages,
}

impl<'a> TraversalReader<'a> {
    fn new(
        blocks: &'a BlockStore,
        locations: Option<(&'a PayloadSegmentStore, Arc<CatalogLocationTable>)>,
    ) -> Self {
        Self {
            blocks,
            locations,
            checked_routing_pages: Default::default(),
        }
    }
}

impl TraversalReader<'_> {
    pub(crate) fn get(&self, id: BlockId) -> io::Result<Vec<u8>> {
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_BLOCK_GET);
        if let Some(payload) = self.get_staged_cached_or_located(id)? {
            return Ok(payload);
        }
        self.get_after_location_table(id)
    }

    /// A staged or cached payload, or a verified copy the location table
    /// locates.
    fn get_staged_cached_or_located(&self, id: BlockId) -> io::Result<Option<Vec<u8>>> {
        let blocks = self.blocks;
        if let Some(payload) = blocks.pending_payload(id)? {
            return Ok(Some((*payload).clone()));
        }
        let cached = blocks
            .cache
            .read()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .peek_shared(id);
        if let Some(payload) = cached {
            return Ok(Some((*payload).clone()));
        }
        let Some((store, locations)) = self.locations.as_ref() else {
            return Ok(None);
        };
        for (_, reference, position) in locations.candidates(id) {
            // Any verified copy is the block; a failed located read only
            // loses this fast path.
            if let Ok(Some(payload)) = store.read_located(reference, position, id) {
                return Ok(Some(payload));
            }
        }
        Ok(None)
    }

    /// `get` for a block the location table did not serve: its loose file,
    /// then the exact path, which alone may report it missing.
    fn get_after_location_table(&self, id: BlockId) -> io::Result<Vec<u8>> {
        let blocks = self.blocks;
        if self.locations.is_none() {
            return blocks.get_uncached_recorded(id, HistoryRead::Uncached);
        }
        // Blocks written since the catalog was captured are mostly loose;
        // reading them directly skips the catalog-wide candidate walk.
        if let Ok(Some((path, FileKind::File))) = blocks.loose_metadata(id) {
            if let Ok(payload) = blocks.read_loose_block(id, &path) {
                return Ok(payload);
            }
        }
        blocks.get_uncached_recorded(id, HistoryRead::Uncached)
    }

    /// [`TraversalReader::get`] for a batch of one pass, each listed block
    /// once, in whatever order is cheapest (docs/TOFUDB_ONLINE_GC.md, "Leaves
    /// read in one batch"). Blocks the location table does not serve resolve
    /// through one merge-join over the history routing: each routing page that
    /// holds one of them is read once ([`RoutingRoot::prepare_traversal_lookup`]),
    /// not once per block and level. Those answers are hints, read by source
    /// and offset: a hinted copy must verify and lie in a source the current
    /// history catalog retains, and anything else (a block that moved, a
    /// retired source, a failed read) takes `get`'s own path. `check` runs
    /// before every routing page and every block read; its error aborts.
    ///
    /// [`RoutingRoot::prepare_traversal_lookup`]: crate::history_payload::RoutingRoot::prepare_traversal_lookup
    pub(crate) fn get_batch(
        &self,
        ids: &[BlockId],
        check: &dyn Fn() -> io::Result<()>,
        visit: &mut dyn FnMut(BlockId, Vec<u8>) -> io::Result<()>,
    ) -> io::Result<()> {
        let blocks = self.blocks;
        let mut rest = Vec::new();
        for &id in ids {
            check()?;
            let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_BLOCK_GET);
            match self.get_staged_cached_or_located(id)? {
                Some(payload) => visit(id, payload)?,
                None => rest.push(id),
            }
        }
        if rest.is_empty() {
            return Ok(());
        }
        let catalog = blocks
            .history_payloads
            .read()
            .map_err(|_| io::Error::other("history payload catalog lock poisoned"))?
            .clone();
        let hints = match catalog {
            Some(catalog) => {
                let stopped = || check().is_err();
                match catalog.prepare_traversal_lookup(
                    blocks,
                    rest.iter().copied(),
                    &stopped,
                    &self.checked_routing_pages,
                ) {
                    Ok(hints) => Some(hints),
                    Err(error) => {
                        check()?;
                        return Err(error);
                    }
                }
            }
            None => None,
        };
        if let Some(hints) = &hints {
            rest.sort_by_key(|id| match hints.first_location(*id) {
                Some(location) => (false, location.source, location.offset, *id),
                None => (true, *id, 0, *id),
            });
        }
        for id in rest {
            check()?;
            let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_BLOCK_GET);
            if let Some(hints) = &hints {
                if let Some(payload) = blocks.read_hinted_history_copy(id, hints)? {
                    visit(id, payload)?;
                    continue;
                }
            }
            visit(id, self.get_after_location_table(id)?)?;
        }
        Ok(())
    }

    /// (blocks the location table holds, catalogued segments it left out,
    /// resident table bytes); all zero without a catalog.
    pub(crate) fn location_table_shape(&self) -> (usize, usize, usize) {
        self.locations.as_ref().map_or((0, 0, 0), |(_, locations)| {
            (
                locations.located_blocks(),
                locations.unindexed_segments(),
                locations.resident_bytes(),
            )
        })
    }

    pub(crate) fn location_table(&self) -> Option<&CatalogLocationTable> {
        self.locations
            .as_ref()
            .map(|(_, locations)| locations.as_ref())
    }

    #[cfg(test)]
    pub(crate) fn location_table_mut_for_test(&mut self) -> Option<&mut CatalogLocationTable> {
        // A private copy: the published table stays intact.
        self.locations
            .as_mut()
            .map(|(_, locations)| Arc::make_mut(locations))
    }
}

/// The published catalog location table and which of its segments the
/// installed catalog still names.
#[derive(Clone)]
struct PublishedCatalogLocations {
    /// Catalog publication the table was built or derived for. Only while it
    /// is the installed publication may the table prove a block absent.
    publication: u64,
    table: Arc<CatalogLocationTable>,
    /// Per table ordinal, whether the catalog of `live_publication` names the
    /// segment. Every install recomputes it with its swap, so a table a later
    /// catalog made stale still locates the blocks of the segments it kept.
    live_publication: u64,
    live_segments: Arc<[bool]>,
}

/// What the published catalog location table says about one block.
enum PublishedCatalogAnswer<T> {
    /// A segment the installed catalog names holds the block.
    Held(T),
    /// No segment of the installed catalog, this publication, holds it.
    Absent(u64),
    /// No usable table, or it cannot decide: the exact catalog path does.
    Unknown,
}

#[cfg(test)]
thread_local! {
    static CATALOG_LOCATIONS_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static HISTORY_LOOKUP_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_history_lookup_calls_for_test() -> u64 {
    HISTORY_LOOKUP_CALLS.with(|count| count.replace(0))
}

/// Makes this thread skip catalog location tables, a traversal reader's own
/// and the published one, so a specification can compare a pass against the
/// exact catalog path alone.
#[cfg(test)]
pub(crate) fn set_catalog_locations_disabled_for_test(disabled: bool) {
    CATALOG_LOCATIONS_DISABLED.with(|flag| flag.set(disabled));
}

#[cfg(test)]
fn catalog_locations_disabled() -> bool {
    CATALOG_LOCATIONS_DISABLED.with(std::cell::Cell::get)
}

#[cfg(not(test))]
fn catalog_locations_disabled() -> bool {
    false
}

/// Online-GC relink fence (docs/TOFUDB_ONLINE_GC.md rule S7). Every
/// reference-without-write decision (dedupe probe hit, payload-cache hit,
/// idempotent loose republish) records its block ID here between an epoch's
/// mark snapshot and its last deletion hold, so the online collector never
/// deletes a block that a commit silently re-referenced after the mark.
/// All such decisions serialise under the authority mutex; the fence is
/// in-memory only and never survives a process restart (a restarted daemon
/// starts a fresh epoch that confirms nothing until its second mark).
/// The set is exact and uncapped: it holds each block re-referenced inside
/// one open epoch window once, and is dropped when the window closes.
#[derive(Default)]
struct RelinkFence {
    /// `Some` from an epoch's capture hold until its last deletion hold.
    observed: Option<HashSet<BlockId>>,
}

impl RelinkFence {
    fn note(&mut self, id: BlockId) {
        if let Some(observed) = self.observed.as_mut() {
            observed.insert(id);
        }
    }

    fn observed(&self) -> io::Result<&HashSet<BlockId>> {
        self.observed.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "no online-GC relink observation is open; defer to the next epoch",
            )
        })
    }
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

thread_local! {
    static BLOCK_COMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { std::cell::RefCell::new(None) };
    static BLOCK_DECOMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { std::cell::RefCell::new(None) };
}

fn parse_v2_seek_table(raw_table: &[u8], compressed_bytes: usize) -> io::Result<Box<[u32]>> {
    if raw_table.is_empty() || !raw_table.len().is_multiple_of(4) {
        return Err(invalid_data("compressed loose block seek table malformed"));
    }
    let chunk_count = raw_table.len() / 4;
    let mut chunk_ends = Vec::with_capacity(chunk_count);
    let mut prev_end = 0usize;
    for slot in raw_table.as_chunks::<4>().0 {
        let end = u32::from_le_bytes(*slot) as usize;
        if end <= prev_end || end > compressed_bytes {
            return Err(invalid_data(
                "compressed loose block seek table offsets are not strictly increasing",
            ));
        }
        chunk_ends.push(end as u32);
        prev_end = end;
    }
    if prev_end != compressed_bytes {
        return Err(invalid_data(
            "compressed loose block seek table does not match compressed byte length",
        ));
    }
    Ok(chunk_ends.into_boxed_slice())
}

fn decompress_block_chunk(compressed: &[u8], expected_len: usize) -> io::Result<Vec<u8>> {
    let decompressed = BLOCK_DECOMPRESSOR
        .with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = zstd::bulk::Decompressor::new().ok();
            }
            match slot.as_mut() {
                Some(decomp) => decomp.decompress(compressed, expected_len),
                None => zstd::bulk::decompress(compressed, expected_len),
            }
        })
        .map_err(|_| invalid_data("compressed loose block chunk failed to decompress"))?;
    if decompressed.len() != expected_len {
        return Err(invalid_data("compressed loose block chunk length mismatch"));
    }
    Ok(decompressed)
}

fn try_encode_v2_seekable_block(payload: &[u8], bytes: &mut Vec<u8>) -> Option<()> {
    let should_compress = (payload.starts_with(b"TDBHIS01") && payload.len() >= 256)
        || (payload.len() >= V2_CHUNK_BYTES
            && !payload.starts_with(b"TDBHLP01")
            && !payload.starts_with(b"TDBSEG01"));
    if !should_compress {
        return None;
    }
    let chunk_count = payload.len().div_ceil(V2_CHUNK_BYTES);
    let frame_bytes: usize = payload
        .chunks(V2_CHUNK_BYTES)
        .map(|chunk| zstd::zstd_safe::compress_bound(chunk.len()))
        .sum();
    let table_bytes = chunk_count * size_of::<u32>();
    bytes.reserve_exact(V2_HEADER_BYTES + frame_bytes + table_bytes + FOOTER_BYTES);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&COMPRESSED_BLOCK_VERSION.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(chunk_count as u32).to_le_bytes());
    let mut chunk_ends = Vec::with_capacity(chunk_count);
    BLOCK_COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = zstd::bulk::Compressor::new(1).ok();
        }
        let comp = slot.as_mut()?;
        for chunk in payload.chunks(V2_CHUNK_BYTES) {
            // Cursor exposes only the unfilled tail of the final file
            // allocation, including room for a frame that expands.
            let start = bytes.len();
            let mut output = io::Cursor::new(&mut *bytes);
            output.set_position(start as u64);
            comp.compress_to_buffer(chunk, &mut output).ok()?;
            if bytes.len() + table_bytes >= HEADER_BYTES + payload.len() {
                return None;
            }
            chunk_ends.push(u32::try_from(bytes.len() - V2_HEADER_BYTES).ok()?);
        }
        Some(())
    })?;
    for end in chunk_ends {
        bytes.extend_from_slice(&end.to_le_bytes());
    }
    Some(())
}

fn encoded_block(id: BlockId, payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.len() > MAX_BLOCK_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "block exceeds 4 MiB",
        ));
    }
    let mut bytes = Vec::new();
    if try_encode_v2_seekable_block(payload, &mut bytes).is_none() {
        // Reuse the attempted v2 allocation on expansion or encoder error.
        bytes.clear();
        bytes.reserve_exact(HEADER_BYTES + payload.len() + FOOTER_BYTES);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(payload);
    }
    let crc = crc32c::crc32c(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    bytes.extend_from_slice(&id.0);
    Ok(bytes)
}
/// Staged-payload snapshot for checkpoint materialization: every staged
/// payload paired with its block ID, plus the fsync-only recovery marks.
type PendingCheckpointSnapshot = (Vec<(BlockId, Arc<Vec<u8>>)>, Vec<BlockId>);

/// Where a block's payload bytes can be read again at an offset
/// (`BlockStore::locate_for_range_reads`).
#[derive(Clone, Debug)]
pub(crate) enum PayloadByteSource {
    /// A loose block file; the payload follows its header.
    Loose(PathBuf),
    /// A payload segment entry at `payload_offset` of its segment file.
    Segment {
        segment_id: Uuid,
        payload_offset: u64,
    },
}
#[cfg(test)]
pub(crate) fn count_read_io_for_test<T>(
    vfs: &crate::vfs::DeterministicVfs,
    read: impl FnOnce() -> T,
) -> (T, (usize, usize)) {
    use crate::vfs::Operation;

    let start = vfs.trace().unwrap().len();
    let result = read();
    let mut opens_and_reads = (0, 0);
    for operation in &vfs.trace().unwrap()[start..] {
        match operation {
            Operation::Open => opens_and_reads.0 += 1,
            Operation::Read => opens_and_reads.1 += 1,
            _ => {}
        }
    }
    (result, opens_and_reads)
}

/// Outcome of one bounded dedupe probe.
enum DedupeProbe {
    /// Payload bytes resolved through the candidate segments or the loose
    /// path; callers still byte-compare against the incoming payload.
    Present(Vec<u8>),
    /// Neither a validated segment index nor the loose path holds the id.
    /// A union-filter hit that no candidate scan can confirm is a bloom
    /// false positive, never proof of existence: the caller stages the
    /// payload (idempotent by content ID), so a write can never reference
    /// a block that durable storage does not actually hold.
    Missing,
}

impl BlockStore {
    pub(crate) fn register_background_packer(
        self: &Arc<Self>,
    ) -> io::Result<BackgroundPackerRegistration> {
        self.background_packer_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "background packer already running",
                )
            })?;
        Ok(BackgroundPackerRegistration(Arc::clone(self)))
    }

    pub(crate) fn background_packer_running(&self) -> bool {
        self.background_packer_running.load(Ordering::Acquire)
    }

    pub(crate) fn request_background_drain(&self) {
        self.background_drain_requested
            .store(true, Ordering::Release);
        let _ = self.wake_background_packer();
    }

    pub(crate) fn background_drain_requested(&self) -> bool {
        self.background_drain_requested.load(Ordering::Acquire)
    }

    /// The rotation install has fenced writers until payload publication.
    /// Unlike early background draining, this work is on the foreground path.
    #[cfg(test)]
    pub(crate) fn request_foreground_drain(&self) {
        self.foreground_drain_requested
            .store(true, Ordering::Release);
        self.request_background_drain();
    }

    pub(crate) fn foreground_drain_requested(&self) -> bool {
        self.foreground_drain_requested.load(Ordering::Acquire)
    }

    pub(crate) fn finish_background_drain(&self) {
        self.foreground_drain_requested
            .store(false, Ordering::Release);
        self.background_drain_requested
            .store(false, Ordering::Release);
    }

    pub fn initialize(data_dir: &Path) -> io::Result<Self> {
        Self::initialize_with_vfs(data_dir, Arc::new(RealVfs))
    }

    pub fn initialize_with_vfs(data_dir: &Path, vfs: Arc<dyn Vfs>) -> io::Result<Self> {
        let root = data_dir.join("blocks");
        vfs.create_dir(&root)?;
        sync_directory_barrier(vfs.as_ref(), data_dir)?;
        let store_format =
            crate::store_format::StoreFormatTracker::initialize(data_dir, Arc::clone(&vfs))?;
        let payload_segments = PayloadSegmentStore::initialize_with_vfs_and_format(
            data_dir,
            Arc::clone(&vfs),
            Arc::clone(&store_format),
        )?;
        let read_hints =
            crate::payload_hints::PayloadHints::new(payload_segments.routing_budget_bytes());
        let overflowed_shards = [const { AtomicBool::new(false) }; 256];
        Ok(Self {
            root,
            vfs,
            cache: RwLock::new(BlockPayloadCache::new(DEFAULT_BLOCK_CACHE_BYTES)),
            payload_segments: Some(payload_segments),
            read_hints: RwLock::new(read_hints),
            recovery_witness: RwLock::new(None),
            payload_manifest: RwLock::new(None),
            history_payloads: RwLock::new(None),
            history_source_handles: Mutex::new(HistorySourceHandles::default()),
            history_source_handle_limit: AtomicUsize::new(
                DEFAULT_BLOCK_CACHE_BYTES / MAX_BLOCK_BYTES,
            ),
            payload_routing: RwLock::new(Default::default()),
            packed_filter: RwLock::new(PackedBlockFilter::empty()),
            #[cfg(test)]
            install_swap_hook: Mutex::new(None),
            next_payload_catalog_publication: AtomicU64::new(0),
            installed_payload_catalog_publication: AtomicU64::new(0),
            catalog_locations: RwLock::new(None),
            catalog_location_wake: Mutex::new(None),
            pending: Mutex::new(PendingBlocks::default()),
            pending_count: AtomicUsize::new(0),
            background_pack: Mutex::new(BackgroundPackSlots::default()),
            background_pack_signal: Condvar::new(),
            background_pack_revision: AtomicU64::new(0),
            foreground_drain_requested: AtomicBool::new(false),
            background_packer_running: AtomicBool::new(false),
            background_drain_requested: AtomicBool::new(false),
            blocks_written: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            blocks_staged: AtomicU64::new(0),
            bytes_staged: AtomicU64::new(0),
            loose_mutation_generation: AtomicU64::new(0),
            online_gc_change_signal: Mutex::new(None),
            relink_fence: Mutex::new(RelinkFence::default()),
            publication_windows: Mutex::new(PublicationWindows::default()),
            external_protected_segments: Mutex::new(BTreeSet::new()),
            inherited_shards_published: Mutex::new(true),
            unpublished_shards: [const { Mutex::new(false) }; 256],
            overflow_root: data_dir.join(OVERFLOW_DIRECTORY),
            overflowed_shards,
            published_overflow: Mutex::new(PublishedOverflow::default()),
            unbarriered_overflow_leaves: [const { Mutex::new(UnbarrieredLeaves::new()) }; 256],
            store_format,
        })
    }

    pub fn open(data_dir: &Path) -> io::Result<Self> {
        Self::open_with_vfs(data_dir, Arc::new(RealVfs))
    }

    pub fn open_with_vfs(data_dir: &Path, vfs: Arc<dyn Vfs>) -> io::Result<Self> {
        let root = data_dir.join("blocks");
        if vfs.metadata(&root)? != FileKind::Directory {
            return Err(invalid_data("blocks root is not a real directory"));
        }
        // Declarative format refusal before any catalog, segment or payload
        // read: check the O(1) `store-format.v1` watermark when present (one
        // open + one 1024-byte read, never walking cold shards or segments),
        // and fall back to scanning loose block headers only for legacy
        // unmarked stores created before `store-format.v1`.
        let loaded_format = crate::store_format::StoreFormatManifest::load(data_dir, vfs.as_ref())?;
        if let Some(manifest) = &loaded_format {
            manifest.validate_loose_block_version(data_dir, supported_block_version())?;
        }
        let store_format = crate::store_format::StoreFormatTracker::from_loaded(
            data_dir,
            Arc::clone(&vfs),
            loaded_format.clone(),
        )?;
        let payload_segments = match vfs.metadata(&data_dir.join("payload-segments")) {
            Ok(FileKind::Directory) => Some(PayloadSegmentStore::open_with_vfs_and_format(
                data_dir,
                Arc::clone(&vfs),
                loaded_format.as_ref(),
                Arc::clone(&store_format),
            )?),
            Ok(FileKind::File) => return Err(invalid_data("payload segment root is a file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if loaded_format.is_none() && payload_segments.is_none() {
            // An embedded segment store publishes the shared scan itself.
            store_format.persist_initial_if_absent();
        }
        let read_hints = crate::payload_hints::PayloadHints::load(
            data_dir,
            vfs.as_ref(),
            payload_segments
                .as_ref()
                .map_or(0, |store| store.routing_budget_bytes()),
        );
        let recovery_witness = crate::recovery_witness::load(data_dir, vfs.as_ref());
        let overflowed_shards =
            overflowed_shards(vfs.as_ref(), &data_dir.join(OVERFLOW_DIRECTORY))?;
        Ok(Self {
            root,
            vfs,
            cache: RwLock::new(BlockPayloadCache::new(DEFAULT_BLOCK_CACHE_BYTES)),
            payload_segments,
            read_hints: RwLock::new(read_hints),
            recovery_witness: RwLock::new(recovery_witness),
            payload_manifest: RwLock::new(None),
            history_payloads: RwLock::new(None),
            history_source_handles: Mutex::new(HistorySourceHandles::default()),
            history_source_handle_limit: AtomicUsize::new(
                DEFAULT_BLOCK_CACHE_BYTES / MAX_BLOCK_BYTES,
            ),
            payload_routing: RwLock::new(Default::default()),
            packed_filter: RwLock::new(PackedBlockFilter::empty()),
            #[cfg(test)]
            install_swap_hook: Mutex::new(None),
            next_payload_catalog_publication: AtomicU64::new(0),
            installed_payload_catalog_publication: AtomicU64::new(0),
            catalog_locations: RwLock::new(None),
            catalog_location_wake: Mutex::new(None),
            pending: Mutex::new(PendingBlocks::default()),
            pending_count: AtomicUsize::new(0),
            background_pack: Mutex::new(BackgroundPackSlots::default()),
            background_pack_signal: Condvar::new(),
            background_pack_revision: AtomicU64::new(0),
            foreground_drain_requested: AtomicBool::new(false),
            background_packer_running: AtomicBool::new(false),
            background_drain_requested: AtomicBool::new(false),
            blocks_written: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            blocks_staged: AtomicU64::new(0),
            bytes_staged: AtomicU64::new(0),
            loose_mutation_generation: AtomicU64::new(0),
            online_gc_change_signal: Mutex::new(None),
            relink_fence: Mutex::new(RelinkFence::default()),
            publication_windows: Mutex::new(PublicationWindows::default()),
            external_protected_segments: Mutex::new(BTreeSet::new()),
            inherited_shards_published: Mutex::new(false),
            unpublished_shards: [const { Mutex::new(false) }; 256],
            overflow_root: data_dir.join(OVERFLOW_DIRECTORY),
            overflowed_shards,
            published_overflow: Mutex::new(PublishedOverflow::default()),
            unbarriered_overflow_leaves: [const { Mutex::new(UnbarrieredLeaves::new()) }; 256],
            store_format,
        })
    }

    fn path(&self, id: BlockId) -> PathBuf {
        let hexadecimal = id.to_hex();
        self.root
            .join(&hexadecimal[..2])
            .join(format!("{hexadecimal}.blk"))
    }

    fn shard_directory(&self, id: BlockId) -> PathBuf {
        self.root.join(&id.to_hex()[..2])
    }

    fn overflow_leaf(&self, id: BlockId) -> PathBuf {
        let hexadecimal = id.to_hex();
        self.overflow_root
            .join(&hexadecimal[..2])
            .join(&hexadecimal[2..4])
    }

    fn overflow_path(&self, id: BlockId) -> PathBuf {
        self.overflow_leaf(id).join(format!("{}.blk", id.to_hex()))
    }

    fn shard_overflowed(&self, shard: u8) -> bool {
        self.overflowed_shards[usize::from(shard)].load(Ordering::Acquire)
    }

    /// The first loose location of `id` that exists, with its kind: the shard
    /// directory, then the overflow leaf when the shard overflowed.
    fn loose_metadata(&self, id: BlockId) -> io::Result<Option<(PathBuf, FileKind)>> {
        let primary = self.path(id);
        match self.vfs.metadata(&primary) {
            Ok(kind) => return Ok(Some((primary, kind))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if !self.shard_overflowed(id.0[0]) {
            return Ok(None);
        }
        let overflow = self.overflow_path(id);
        match self.vfs.metadata(&overflow) {
            Ok(kind) => Ok(Some((overflow, kind))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Opens `id`'s loose file for reading: the shard directory's copy, else
    /// the overflow leaf's when the shard overflowed.
    fn open_loose_file(&self, id: BlockId) -> io::Result<Box<dyn VfsFile>> {
        let read = OpenRequest {
            read: true,
            ..OpenRequest::default()
        };
        match self.vfs.open(&self.path(id), read) {
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && self.shard_overflowed(id.0[0]) =>
            {
                self.vfs.open(&self.overflow_path(id), read)
            }
            opened => opened,
        }
    }

    /// Writes `id`'s loose file where its shard's new blocks go and returns its
    /// encoded length and the directory its rename named, which the caller
    /// barriers: the shard directory (the caller ensured it), or, once that
    /// refused a name, the shard's overflow leaf.
    fn write_loose_placed(
        &self,
        id: BlockId,
        payload: &[u8],
        root_published: Option<&Mutex<bool>>,
    ) -> io::Result<(u64, PathBuf)> {
        if !self.shard_overflowed(id.0[0]) {
            let directory = self.shard_directory(id);
            match self.write_loose_synced(id, payload, &directory, &self.path(id), root_published) {
                Ok(encoded_len) => return Ok((encoded_len, directory)),
                Err(LooseWriteFailure::Failed(error)) => return Err(error),
                Err(LooseWriteFailure::NameRefused(error)) => {
                    self.overflow_shard(id.0[0], &error)?
                }
            }
        }
        let leaf = self.ensure_overflow_leaf(id)?;
        let encoded_len = self
            .write_loose_synced(id, payload, &leaf, &self.overflow_path(id), root_published)
            .map_err(LooseWriteFailure::into_error)?;
        Ok((encoded_len, leaf))
    }

    /// Marks `shard` overflowed after its directory refused a name: its
    /// directory under `overflow_root` is durable before any block goes there,
    /// so a reopen that lists it keeps this shard's reads, listings and writes
    /// on both locations.
    fn overflow_shard(&self, shard: u8, cause: &io::Error) -> io::Result<()> {
        let data_dir = self
            .overflow_root
            .parent()
            .expect("the overflow root has a parent");
        self.publish_overflow_directory(&self.overflow_root, data_dir)?;
        let shard_overflow = self.overflow_root.join(format!("{shard:02x}"));
        self.publish_overflow_directory(&shard_overflow, &self.overflow_root)?;
        self.overflow_publication()?.inherited_shards = true;
        if !self.overflowed_shards[usize::from(shard)].swap(true, Ordering::AcqRel) {
            crate::engine_log::warn(
                "block_store",
                &format!(
                    "shard={shard:02x} overflowed: its directory refused a block name, so its new \
                     blocks go to {} error={cause}",
                    shard_overflow.display()
                ),
            );
        }
        Ok(())
    }

    /// Creates `directory` in `parent` when missing and makes its name durable
    /// there, repeating the barrier for an existing one a crash may have left
    /// unsynced.
    fn publish_overflow_directory(&self, directory: &Path, parent: &Path) -> io::Result<()> {
        match self.vfs.create_dir(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if self.vfs.metadata(directory)? != FileKind::Directory {
                    return Err(invalid_data("block overflow path is not a real directory"));
                }
            }
            Err(error) => return Err(error),
        }
        sync_directory_barrier(self.vfs.as_ref(), parent)
    }

    fn overflow_publication(&self) -> io::Result<std::sync::MutexGuard<'_, PublishedOverflow>> {
        self.published_overflow
            .lock()
            .map_err(|_| io::Error::other("block overflow publication lock poisoned"))
    }

    fn ensure_overflow_leaf(&self, id: BlockId) -> io::Result<PathBuf> {
        let leaf = self.overflow_leaf(id);
        let key = u16::from_be_bytes([id.0[0], id.0[1]]);
        let mut published = self.overflow_publication()?;
        if !published.inherited_shards {
            // A failed first overflow can leave <xx> visible on reopen.
            // Publish its name before a leaf can depend on that directory.
            sync_directory_barrier(self.vfs.as_ref(), &self.overflow_root)?;
            published.inherited_shards = true;
        }
        if !published.leaves.contains(&key) {
            drop(published);
            self.publish_overflow_directory(&leaf, leaf.parent().expect("a leaf has its shard"))?;
            self.overflow_publication()?.leaves.insert(key);
        }
        Ok(leaf)
    }

    fn note_unbarriered_overflow_leaf(&self, id: BlockId) {
        let mut pending = self.unbarriered_overflow_leaves[usize::from(id.0[0])]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.next += 1;
        let sequence = pending.next;
        pending.leaves.insert(id.0[1], sequence);
    }

    /// Barriers every overflow leaf of `shard` that holds a rename or unlink no
    /// barrier covers yet. A failed barrier releases nothing.
    fn sync_overflow_leaves(&self, shard: u8) -> io::Result<()> {
        let pending = &self.unbarriered_overflow_leaves[usize::from(shard)];
        let snapshot = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .leaves
            .clone();
        for leaf in snapshot.keys() {
            let directory = self
                .overflow_root
                .join(format!("{shard:02x}"))
                .join(format!("{leaf:02x}"));
            sync_directory_barrier(self.vfs.as_ref(), &directory)?;
        }
        let mut pending = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (leaf, sequence) in snapshot {
            if pending.leaves.get(&leaf) == Some(&sequence) {
                pending.leaves.remove(&leaf);
            }
        }
        Ok(())
    }

    fn ensure_shard(&self, id: BlockId) -> io::Result<PathBuf> {
        let shard = self.shard_directory(id);
        let mut created = self.prepare_shard(id.0[0], &shard)?;
        self.publish_shard_names(*created)?;
        *created = false;
        Ok(shard)
    }

    /// Return the creation mark under its lock. Keep it set on every error
    /// until a root barrier has covered this name.
    fn prepare_shard(&self, byte: u8, shard: &Path) -> io::Result<std::sync::MutexGuard<'_, bool>> {
        let mut needs_barrier = self.unpublished_shards[usize::from(byte)]
            .lock()
            .map_err(|_| io::Error::other("block shard creation lock poisoned"))?;
        match self.vfs.create_dir(shard) {
            Ok(()) => *needs_barrier = true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if self.vfs.metadata(shard)? != FileKind::Directory {
                    return Err(invalid_data("block shard is not a real directory"));
                }
            }
            Err(error) => return Err(error),
        }
        Ok(needs_barrier)
    }

    fn inherited_shards(&self) -> io::Result<std::sync::MutexGuard<'_, bool>> {
        self.inherited_shards_published
            .lock()
            .map_err(|_| io::Error::other("block root publication lock poisoned"))
    }

    fn publish_shard_names(&self, created: bool) -> io::Result<()> {
        if created {
            // One sync publishes every new shard in the batch as well as
            // all names inherited at open.
            sync_directory_barrier(self.vfs.as_ref(), &self.root)?;
            *self.inherited_shards()? = true;
        } else {
            // Only the first writer into a preexisting shard after reopen
            // may need this sync. Other writers share its successful result.
            let mut published = self.inherited_shards()?;
            if !*published {
                sync_directory_barrier(self.vfs.as_ref(), &self.root)?;
                *published = true;
            }
        }
        Ok(())
    }

    pub(crate) fn note_relink(&self, id: BlockId) {
        let mut fence = self
            .relink_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        fence.note(id);
    }

    /// Online-GC epoch boundary (docs/TOFUDB_ONLINE_GC.md rule S7): opens an
    /// empty fence under the epoch's mark-snapshot hold so it accumulates
    /// exactly the re-references decided after that snapshot.
    pub(crate) fn begin_relink_observation(&self) {
        self.relink_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observed = Some(HashSet::new());
    }

    /// Closes the epoch window after its last deletion hold and releases
    /// the fence. Nothing is recorded until the next capture opens an empty
    /// one, which is all any later hold could consult.
    pub(crate) fn end_relink_observation(&self) {
        self.relink_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observed = None;
    }

    /// Opens one online-GC publication window (rule S9) seeded with the
    /// blocks it already owns; the returned token closes it.
    pub(crate) fn open_publication_window(&self, seed: impl IntoIterator<Item = BlockId>) -> u64 {
        let mut windows = self
            .publication_windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let window = windows.next;
        windows.next += 1;
        windows.open.insert(window, seed.into_iter().collect());
        drop(windows);
        self.note_loose_mutation();
        window
    }

    pub(crate) fn close_publication_window(&self, window: u64) {
        self.publication_windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .open
            .remove(&window);
        self.note_loose_mutation();
    }

    pub(crate) fn set_online_gc_change_signal(
        &self,
        signal: crate::authority_gc_online::OnlineGcStateChangeSignal,
    ) {
        *self
            .online_gc_change_signal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(signal);
    }

    pub(crate) fn notify_online_gc_state_changed(&self) {
        let signal = self
            .online_gc_change_signal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(signal) = signal {
            signal.notify();
        }
    }

    pub(crate) fn note_loose_mutation(&self) {
        self.loose_mutation_generation
            .fetch_add(1, Ordering::Release);
        self.notify_online_gc_state_changed();
    }

    /// Updates `loose_mutation_generation` for GC's own maintenance writes and
    /// unlinks without bumping the external user-mutation signal
    /// (`state_change_generation`) or waking a quiescent collector.
    pub(crate) fn note_loose_mutation_quiet(&self) {
        self.loose_mutation_generation
            .fetch_add(1, Ordering::Release);
    }

    /// O(1) in-memory fingerprint of loose-block and staging state for online
    /// GC's persistent state-change gate.
    pub(crate) fn loose_block_fingerprint(&self) -> u64 {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"tofu-db:online-gc:loose-fp:v1\0");
        hasher.update(
            &self
                .loose_mutation_generation
                .load(Ordering::Acquire)
                .to_le_bytes(),
        );
        hasher.update(&self.blocks_written.load(Ordering::Acquire).to_le_bytes());
        hasher.update(&self.blocks_staged.load(Ordering::Acquire).to_le_bytes());
        hasher.update(&(self.pending_count.load(Ordering::Acquire) as u64).to_le_bytes());
        let open_windows = self
            .publication_windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .open
            .len() as u64;
        hasher.update(&open_windows.to_le_bytes());
        let hash = hasher.finalize();
        let digest = hash.as_bytes();
        u64::from_le_bytes([
            digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
        ])
    }

    /// O(1) in-memory fingerprint of the installed payload catalog, protected
    /// segments, and parked segment retirements.
    pub(crate) fn payload_manifest_fingerprint(&self) -> io::Result<([u8; 32], usize)> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"tofu-db:online-gc:payload-fp:v1\0");
        hasher.update(
            &self
                .installed_payload_catalog_publication
                .load(Ordering::Acquire)
                .to_le_bytes(),
        );
        let segments_len = {
            let manifest = self
                .payload_manifest
                .read()
                .map_err(|_| io::Error::other("payload manifest lock was poisoned"))?;
            match manifest.as_ref() {
                Some(manifest) => {
                    hasher.update(&(manifest.segments.len() as u64).to_le_bytes());
                    for seg in &manifest.segments {
                        hasher.update(seg.segment_id.as_bytes());
                        hasher.update(&seg.file_bytes.to_le_bytes());
                    }
                    manifest.segments.len()
                }
                None => {
                    hasher.update(&0_u64.to_le_bytes());
                    0
                }
            }
        };
        let mut protected = self.protected_segment_ids()?;
        protected.sort_unstable();
        protected.dedup();
        hasher.update(&(protected.len() as u64).to_le_bytes());
        for seg_id in protected {
            hasher.update(seg_id.as_bytes());
        }
        Ok((*hasher.finalize().as_bytes(), segments_len))
    }

    pub(crate) fn has_parked_segment_retirements(&self) -> bool {
        self.payload_segments
            .as_ref()
            .and_then(|store| store.deferred_retirement_ids().ok())
            .is_some_and(|ids| !ids.is_empty())
    }

    /// Every block an open publication window holds, for one online-GC
    /// capture under the authority hold.
    pub(crate) fn publication_window_block_ids(&self) -> Vec<BlockId> {
        let windows = self
            .publication_windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut ids = windows.open.values().flatten().copied().collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn note_publication_window_writes(&self, blocks: impl Iterator<Item = BlockId> + Clone) {
        let mut windows = self
            .publication_windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for ids in windows.open.values_mut() {
            ids.extend(blocks.clone());
        }
    }

    /// Online-GC deletion-hold filter: drops every ID re-referenced since the
    /// open window's capture. `WouldBlock` when no window is open.
    pub(crate) fn retain_unrelinked(&self, block_ids: &mut Vec<BlockId>) -> io::Result<()> {
        let fence = self
            .relink_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let observed = fence.observed()?;
        block_ids.retain(|id| !observed.contains(id));
        Ok(())
    }

    /// Whether any of `block_ids` was re-referenced since the open window's
    /// capture. `WouldBlock` when no window is open.
    pub(crate) fn any_relinked(
        &self,
        block_ids: impl IntoIterator<Item = BlockId>,
    ) -> io::Result<bool> {
        let fence = self
            .relink_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let observed = fence.observed()?;
        Ok(block_ids.into_iter().any(|id| observed.contains(&id)))
    }

    /// Entries of the open relink window; `None` while no window is open.
    #[cfg(test)]
    pub(crate) fn relink_fence_len_for_test(&self) -> Option<usize> {
        self.relink_fence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observed
            .as_ref()
            .map(HashSet::len)
    }

    pub fn put(&self, payload: &[u8]) -> io::Result<BlockId> {
        self.put_with_id(BlockId::for_payload(payload), payload)
    }

    /// `put` with identity the caller already computed from these exact
    /// immutable bytes (batch preparation); the durable probe and loose
    /// publication verify content exactly as `put` does.
    pub(crate) fn put_with_id(&self, id: BlockId, payload: &[u8]) -> io::Result<BlockId> {
        match self.get(id) {
            Ok(existing) => {
                if existing != payload {
                    return Err(invalid_data("content-addressed block collision"));
                }
                self.note_relink(id);
                // A legacy loose file may never have been fsynced; this
                // dedupe path references it without writing, so stage the
                // pending-sync mark (a no-op for catalogued blocks) before
                // any checkpoint can retire the referencing WAL records.
                self.stage_pending_sync(id)?;
                return Ok(id);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.put_loose(payload)
    }

    /// Whether this store already holds `id` as a published loose file or a
    /// catalogued segment entry, decided without reading the payload. Loose
    /// publication renames a synced temporary file, so a present file is
    /// complete. Like an idempotent `put`, a positive answer is a
    /// reference-without-write decision and records into the relink fence.
    pub(crate) fn retain_held_block(&self, id: BlockId) -> io::Result<bool> {
        let held = match self.loose_metadata(id)? {
            Some((_, FileKind::File)) => true,
            Some((_, FileKind::Directory)) => {
                return Err(invalid_data("block path is a directory"))
            }
            None => self.has_catalogued_payload_block(id)?,
        };
        if held {
            self.note_relink(id);
        }
        Ok(held)
    }

    /// Graph copies (`backup_copy`) publish a batch of blocks per hash shard:
    /// the shard directory once per batch, each file written and synced
    /// before its rename, and one directory barrier (`sync_copy_shard`)
    /// before any of them counts as published.
    pub(crate) fn ensure_copy_shard(&self, id: BlockId) -> io::Result<()> {
        self.ensure_shard(id).map(|_| ())
    }

    /// Whether this call wrote the block: another copy of the same block may
    /// have published it first (a VFS whose rename never replaces a name);
    /// the bytes are the same.
    pub(crate) fn publish_copied_block_unbarriered(
        &self,
        id: BlockId,
        payload: &[u8],
    ) -> io::Result<bool> {
        let written = self.write_loose_placed(id, payload, None);
        if self.shard_overflowed(id.0[0]) {
            // This rename, or the racing copy's that won it, waits for the
            // shard's next barrier, which must cover the overflow leaf.
            self.note_unbarriered_overflow_leaf(id);
        }
        let encoded_len = match written {
            Ok((encoded_len, _)) => encoded_len,
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && self.retain_held_block(id)? =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        self.blocks_written.fetch_add(1, Ordering::Relaxed);
        self.bytes_written.fetch_add(encoded_len, Ordering::Relaxed);
        self.note_loose_mutation();
        Ok(true)
    }

    pub(crate) fn sync_copy_shard(&self, id: BlockId) -> io::Result<()> {
        sync_directory_barrier(self.vfs.as_ref(), &self.shard_directory(id))?;
        self.sync_overflow_leaves(id.0[0])
    }

    pub(crate) fn supports_concurrent_file_publication(&self) -> bool {
        self.vfs.supports_concurrent_file_publication()
    }

    pub(crate) fn vfs_shared(&self) -> Arc<dyn Vfs> {
        Arc::clone(&self.vfs)
    }

    /// Publishes a loose copy even when the same content is present in a
    /// segment. CONTROL catalog roots use this to avoid a lookup bootstrap
    /// cycle during reopen.
    pub(crate) fn put_loose(&self, payload: &[u8]) -> io::Result<BlockId> {
        self.put_loose_with_gc_notify(payload, true)
    }

    /// Publish physical loose copies, including blocks that already exist in
    /// a segment. Register the entire set before any worker can rename a file.
    /// On failure all pending copies stay available. A retry verifies any
    /// surviving names and repeats their directory barriers.
    pub(crate) fn put_loose_batch(&self, inputs: &[PreparedBlockPayload]) -> io::Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        // Capture binds length and hash to the same immutable allocation
        // used by all shard workers. Existing files still need verification.
        let mut unique = BTreeMap::new();
        for input in inputs {
            if unique
                .insert(input.id, &input.bytes)
                .is_some_and(|prior| prior != &input.bytes)
            {
                return Err(invalid_data("content-addressed block collision"));
            }
        }
        self.note_publication_window_writes(unique.keys().copied());
        let sync_only = {
            let pending = self
                .pending
                .lock()
                .map_err(|_| io::Error::other("pending block set poisoned"))?;
            unique
                .keys()
                .copied()
                .filter(|id| pending.sync_only.contains(id))
                .collect()
        };
        self.publish_loose_selection(
            unique
                .into_iter()
                .map(|(id, payload)| (id, Arc::clone(payload))),
            sync_only,
            None,
            true,
        )
    }

    pub(crate) fn put_loose_with_gc_notify(
        &self,
        payload: &[u8],
        notify_gc: bool,
    ) -> io::Result<BlockId> {
        self.publish_loose(BlockId::for_payload(payload), payload, notify_gc)
    }

    pub(crate) fn put_prepared_loose(&self, payload: &PreparedBlockPayload) -> io::Result<BlockId> {
        self.publish_loose(payload.id, &payload.bytes, true)
    }

    fn publish_loose(&self, id: BlockId, payload: &[u8], notify_gc: bool) -> io::Result<BlockId> {
        // Before the file can appear, so no scan lists an unregistered one.
        self.note_publication_window_writes(std::iter::once(id));
        match self.loose_metadata(id)? {
            // An online-GC hold may unlink a redundant copy between the stat
            // and the open of a writer off the mutex: publish it again.
            Some((destination, FileKind::File)) => match self.read_loose_block(id, &destination) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                existing => {
                    if existing? != payload {
                        return Err(invalid_data("content-addressed block collision"));
                    }
                    // The rename can outlive a failed directory barrier, even
                    // across reopen. The temp file was synced before rename,
                    // except for legacy copies carrying a recovery sync mark.
                    let sync_file = self
                        .pending
                        .lock()
                        .map_err(|_| io::Error::other("pending block set poisoned"))?
                        .sync_only
                        .contains(&id);
                    if !sync_file || self.sync_loose_file(&destination)? {
                        sync_directory_barrier(
                            self.vfs.as_ref(),
                            destination
                                .parent()
                                .expect("a loose file has its directory"),
                        )?;
                        let mut pending = self
                            .pending
                            .lock()
                            .map_err(|_| io::Error::other("pending block set poisoned"))?;
                        pending.remove(id);
                        self.sync_pending_count(&pending);
                        drop(pending);
                        self.note_relink(id);
                        return Ok(id);
                    }
                }
            },
            Some((_, FileKind::Directory)) => {
                return Err(invalid_data("block path is a directory"))
            }
            None => {}
        }
        if !self.shard_overflowed(id.0[0]) {
            self.ensure_shard(id)?;
        }
        let (encoded_len, directory) = self.write_loose_placed(id, payload, None)?;
        sync_directory_barrier(self.vfs.as_ref(), &directory)?;
        self.blocks_written.fetch_add(1, Ordering::Relaxed);
        self.bytes_written.fetch_add(encoded_len, Ordering::Relaxed);
        if notify_gc {
            self.note_loose_mutation();
        } else {
            self.note_loose_mutation_quiet();
        }
        {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| io::Error::other("pending block set poisoned"))?;
            pending.remove(id);
            self.sync_pending_count(&pending);
        }
        Ok(id)
    }

    /// Stages the payload in memory without touching the disk. The engine
    /// carries staged payloads in the WAL envelope, so the commit's WAL fsync
    /// is the durability point; the next checkpoint materializes every staged
    /// block (packed into payload segments where the catalog admits them,
    /// loose files otherwise — see `flush_pending_subset`).
    /// Reads resolve staged payloads through `get`, so GC planning,
    /// compaction, and backup observe committed content through the same
    /// read path as the durable store.
    /// Returns `(id, true)` when the payload is not yet durable on disk
    /// (newly staged or staged by an earlier write in the same checkpoint
    /// window), `(id, false)` when durable content already exists. The
    /// engine must carry the payload in its WAL record whenever this returns
    /// `true`.
    pub(crate) fn put_deferred(&self, payload: &[u8]) -> io::Result<(BlockId, bool)> {
        self.put_deferred_content(Cow::Borrowed(payload), true)
    }

    /// Blob writes already supply complete content for their WAL witness.
    /// Reuse verified cached/packed copies, but do not issue a network stat
    /// merely to discover an optional loose duplicate. A loose duplicate is
    /// safely carried again and ordinary materialization verifies/reuses it.
    pub(crate) fn put_deferred_blob(&self, payload: &[u8]) -> io::Result<(BlockId, bool)> {
        self.put_deferred_content(Cow::Borrowed(payload), false)
    }

    /// `put_deferred` with identity the caller already computed from these
    /// exact immutable bytes; staging and dedupe probes are unchanged.
    pub(crate) fn put_deferred_with_id(
        &self,
        id: BlockId,
        payload: &[u8],
    ) -> io::Result<(BlockId, bool)> {
        self.put_deferred_input(
            DeferredBlockInput::Identified(id, Cow::Borrowed(payload)),
            true,
        )
    }

    pub(crate) fn put_deferred_prepared(
        &self,
        payload: &PreparedBlockPayload,
    ) -> io::Result<(BlockId, bool)> {
        self.put_deferred_input(DeferredBlockInput::Prepared(payload), false)
    }

    fn put_deferred_content(
        &self,
        payload: Cow<'_, [u8]>,
        probe_loose: bool,
    ) -> io::Result<(BlockId, bool)> {
        self.put_deferred_input(DeferredBlockInput::Bytes(payload), probe_loose)
    }

    fn put_deferred_input(
        &self,
        payload: DeferredBlockInput<'_>,
        probe_loose: bool,
    ) -> io::Result<(BlockId, bool)> {
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PUT_DEFERRED);
        let id = payload.id();
        if self.pending_count.load(Ordering::Acquire) != 0 {
            let pending = self
                .pending
                .lock()
                .map_err(|_| io::Error::other("pending block set poisoned"))?;
            if pending.payloads.contains_key(&id) || pending.rotation_draining.contains_key(&id) {
                return Ok((id, true));
            }
        }
        // Durable probe that mirrors `get` without re-locking the pending set
        // or taking the cache write lock on the miss path. The early pending
        // check above already proved the block is not staged, and `get`'s
        // pending re-probe can only observe the same answer.
        let cache_hit = {
            let cache = self
                .cache
                .read()
                .map_err(|_| io::Error::other("block cache lock was poisoned"))?;
            cache.peek_shared(id)
        };
        if let Some(existing) = cache_hit {
            if existing.as_slice() != payload.as_ref() {
                return Err(invalid_data("content-addressed block collision"));
            }
            self.note_relink(id);
            return Ok((id, false));
        }
        let existing = if probe_loose {
            self.probe_dedupe(id)?
        } else {
            crate::request_profile::work(crate::request_profile::Work::ColdHistoryDedupeBypass, 1);
            self.probe_packed_dedupe(id)?
        };
        match existing {
            DedupeProbe::Present(existing) => {
                if existing.as_slice() != payload.as_ref() {
                    return Err(invalid_data("content-addressed block collision"));
                }
                self.cache
                    .write()
                    .map_err(|_| io::Error::other("block cache lock was poisoned"))?
                    .insert(id, &existing);
                self.note_relink(id);
                return Ok((id, false));
            }
            // The probe stages on any unconfirmed filter hit: restaging an
            // already-packed block costs WAL bandwidth, while trusting the
            // bloom filter would reference a block that may not exist.
            DedupeProbe::Missing => {}
        }
        if crate::request_profile::enabled() {
            let stage_probe = std::time::Instant::now();
            self.stage_pending_input(id, payload)?;
            crate::fsync_stats::note_stage_elapsed(
                crate::fsync_stats::STAGE_PUT_STAGE,
                stage_probe.elapsed().as_nanos() as u64,
            );
        } else {
            self.stage_pending_input(id, payload)?;
        }
        Ok((id, true))
    }

    /// Stages a payload the caller encoded for the first time (copy-on-write
    /// tree pages, freshly built documents, root directories). The durable
    /// dedup probe is skipped: such content can only coincidentally match an
    /// existing block, staging stays idempotent through the pending-set entry
    /// API, and a duplicate carry costs WAL bandwidth, never correctness.
    /// Fresh-page semantics with identity/allocation captured off authority.
    /// Preserve pending/rotation staging; never add a durable dedup probe.
    pub(crate) fn put_deferred_fresh_prepared(
        &self,
        payload: &PreparedBlockPayload,
    ) -> io::Result<(BlockId, bool)> {
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PUT_DEFERRED);
        self.stage_pending_input(payload.id, DeferredBlockInput::Prepared(payload))?;
        Ok((payload.id, true))
    }

    pub(crate) fn put_deferred_fresh(&self, payload: &[u8]) -> io::Result<(BlockId, bool)> {
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PUT_DEFERRED);
        let id = BlockId::for_payload(payload);
        self.stage_pending_payload(id, Cow::Borrowed(payload))?;
        Ok((id, true))
    }

    /// Owned-input variant of `put_deferred_fresh`; see that method for the
    /// freshness contract.
    pub(crate) fn put_deferred_fresh_owned(&self, payload: Vec<u8>) -> io::Result<(BlockId, bool)> {
        if payload.len() > MAX_BLOCK_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "owned staged block exceeds maximum size",
            ));
        }
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PUT_DEFERRED);
        let mut payload = payload;
        if payload.capacity() > payload.len() {
            payload.shrink_to_fit();
        }
        let id = BlockId::for_payload(&payload);
        self.stage_pending_payload(id, Cow::Owned(payload))?;
        Ok((id, true))
    }
    /// Stages one checkpoint-history block reconstructed from the durable
    /// active WAL. Unlike a new user block, its encoded bytes need not be
    /// carried in another WAL record. Engine bounds this to one pending
    /// history segment and must materialize it before retiring its source WAL.
    /// Takes the encoder's allocation directly; staging never duplicates the
    /// complete history segment while holding the pending-block mutex.
    pub(crate) fn stage_checkpoint_history(&self, payload: Vec<u8>) -> io::Result<BlockId> {
        if payload.len() > MAX_BLOCK_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "checkpoint history exceeds segment bound",
            ));
        }
        let mut payload = payload;
        if payload.capacity() > payload.len() {
            payload.shrink_to_fit();
        }
        let (id, pending) = self.put_deferred_content(Cow::Owned(payload), true)?;
        if pending {
            self.wake_background_packer()?;
        }
        Ok(id)
    }

    /// Re-stages a WAL-carried payload during recovery. The caller reaches
    /// this only after the durable read path failed (missing or torn file),
    /// so no trustworthy on-disk copy exists; the checkpoint's materialize
    /// step publishes a complete replacement. The WAL record that supplied
    /// the payload is already durable, so nothing is lost if the process
    /// crashes before that checkpoint.
    #[cfg(test)]
    pub(crate) fn restore_loose(&self, payload: &[u8]) -> io::Result<BlockId> {
        let id = BlockId::for_payload(payload);
        self.restore_loose_with_id(id, payload)
    }

    fn restore_loose_with_id(&self, id: BlockId, payload: &[u8]) -> io::Result<BlockId> {
        self.stage_pending_payload(id, Cow::Borrowed(payload))?;
        Ok(id)
    }

    /// Recover a carried WAL block without re-packing a verified published
    /// copy on every reopen. Only catalogued segments are probed; loose-file
    /// misses still stage directly from WAL, avoiding per-block loose I/O.
    /// Membership filters alone never authorize dropping the recovery copy.
    #[cfg(test)]
    pub(crate) fn restore_carried(&self, payload: &[u8]) -> io::Result<BlockId> {
        let id = BlockId::for_payload(payload);
        match self.get_from_history(id) {
            Ok(Some(existing)) if existing == payload => return Ok(id),
            Ok(Some(_)) => return Err(invalid_data("carried and history block differ")),
            Ok(None) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) => {}
            Err(error) => return Err(error),
        }
        self.restore_carried_packed_or_loose(id, payload)
    }

    fn restore_carried_packed_or_loose(&self, id: BlockId, payload: &[u8]) -> io::Result<BlockId> {
        if self.packed_filter_may_contain(id)? {
            match self.get_from_payload_segments(id) {
                Ok(Some(existing)) => {
                    if existing != payload {
                        return Err(invalid_data("carried and catalogued block differ"));
                    }
                    return Ok(id);
                }
                Ok(None) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        self.restore_loose_with_id(id, payload)
    }

    fn payload_catalog_snapshot(&self) -> io::Result<(Option<PayloadManifest>, u64)> {
        let manifest = self
            .payload_manifest
            .read()
            .map_err(|_| io::Error::other("payload manifest lock was poisoned"))?;
        Ok((
            manifest.clone(),
            self.installed_payload_catalog_publication
                .load(Ordering::Acquire),
        ))
    }

    #[cfg(test)]
    pub(crate) fn prepare_carried_recovery(
        &self,
        ids: BTreeSet<BlockId>,
    ) -> io::Result<CarriedRecoveryLookup> {
        self.prepare_carried_recovery_until(ids, &|| false)
    }

    pub(crate) fn prepare_carried_recovery_until(
        &self,
        ids: BTreeSet<BlockId>,
        should_stop: &dyn Fn() -> bool,
    ) -> io::Result<CarriedRecoveryLookup> {
        let mut lookup = CarriedRecoveryLookup {
            loose: None,
            hash_input: Vec::new(),
            locations: ids.into_iter().map(|id| (id, (None, false))).collect(),
            complete: true,
            witnessed: false,
            history: None,
        };
        // One pass over every catalogued index builds the catalog location
        // table and locates the WAL's references. The table is published, so
        // every recovery read (history manifest, routing pages, references)
        // resolves by position and a fully indexed table proves absence. The
        // packed filter, routes and membership witnesses are not built here:
        // the online GC driver builds them after readiness, as after a clean
        // open (docs/TOFUDB_RECOVERY_ATTRIBUTION.md, "Recovery builds the
        // catalog location table").
        let (manifest, publication) = self.payload_catalog_snapshot()?;
        let catalog = manifest
            .as_ref()
            .map_or(&[][..], |manifest| manifest.segments.as_slice());
        if let (Some(store), false) = (self.payload_segments.as_ref(), catalog.is_empty()) {
            let started = std::time::Instant::now();
            let selected: Vec<BlockId> = lookup.locations.keys().copied().collect();
            let (table, located, unverified) =
                store.build_location_table_selecting(catalog, &selected, || {
                    if should_stop() {
                        Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "recovery catalog scan cancelled",
                        ))
                    } else {
                        Ok(())
                    }
                })?;
            lookup.complete = table.unindexed_segments() == 0;
            // The segment stays catalogued: its blocks answer missing or
            // invalid, never absent, and `verify` reports it too.
            for (segment_id, error) in &unverified {
                crate::engine_log::warn(
                    "recovery",
                    &format!(
                        "step=catalog_index_unverified segment={} error={error}",
                        segment_id.simple()
                    ),
                );
            }
            crate::fsync_stats::note_recovery_unindexed_segments(unverified.len() as u64);
            for location in located {
                if let Some((held, _)) = lookup.locations.get_mut(&location.block_id) {
                    *held = Some((location.reference, location.position));
                }
            }
            self.publish_catalog_locations(publication, &Arc::new(table), "recovery", started);
        }
        self.prepare_history_recovery_until(&mut lookup, should_stop)?;
        Ok(lookup)
    }

    /// Whether the persisted recovery witness names `manifest_block_id`:
    /// CONTROL's current payload manifest is exactly the catalog the last
    /// publication witnessed (recovery_witness.rs).
    pub(crate) fn recovery_witness_matches(
        &self,
        manifest_block_id: BlockId,
        durable_sequence: u64,
    ) -> bool {
        self.recovery_witness
            .read()
            .map(|witness| {
                witness.as_ref().is_some_and(|witness| {
                    witness.manifest_block_id == manifest_block_id
                        // A witness claiming to cover sequences beyond the
                        // durable WAL head is torn or stale relative to the
                        // recovered log: fail closed to the full scan.
                        && witness.covered_sequence <= durable_sequence
                })
            })
            .unwrap_or(false)
    }

    /// Records the recovery witness for a catalog publication that is
    /// already durable in both CONTROL slots. Best-effort by contract: a
    /// failed save leaves the previous witness (or none), and the next
    /// open falls back to the full catalog scan.
    pub(crate) fn record_recovery_witness(
        &self,
        manifest_block_id: BlockId,
        covered_sequence: u64,
    ) -> io::Result<()> {
        let witness = crate::recovery_witness::RecoveryWitness {
            manifest_block_id,
            covered_sequence,
        };
        let authority = self.root.parent().unwrap_or(&self.root).to_path_buf();
        crate::recovery_witness::save(&authority, self.vfs.as_ref(), witness)?;
        *self
            .recovery_witness
            .write()
            .map_err(|_| io::Error::other("recovery witness lock poisoned"))? = Some(witness);
        Ok(())
    }

    /// Witness-hit recovery preparation: no catalog pass at all. Carried
    /// payloads still restage from their WAL copies during replay, and
    /// identifier-only references trust the witness for existence; every
    /// actual byte read keeps its ordinary verified path.
    pub(crate) fn prepare_witnessed_carried_recovery(
        &self,
        ids: BTreeSet<BlockId>,
    ) -> CarriedRecoveryLookup {
        CarriedRecoveryLookup {
            loose: None,
            hash_input: Vec::new(),
            locations: ids.into_iter().map(|id| (id, (None, false))).collect(),
            complete: false,
            witnessed: true,
            history: None,
        }
    }

    /// The history root is installed after packed-reference preparation.
    /// Bind this volatile lookup to that exact catalog for this exclusive open.
    pub(crate) fn prepare_history_recovery_until(
        &self,
        lookup: &mut CarriedRecoveryLookup,
        should_stop: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        let ids: Vec<BlockId> = lookup.locations.keys().copied().collect();
        self.prepare_history_recovery_for_ids_until(lookup, ids.into_iter(), should_stop)
    }

    pub(crate) fn prepare_history_recovery_for_ids_until(
        &self,
        lookup: &mut CarriedRecoveryLookup,
        ids: impl Iterator<Item = BlockId>,
        should_stop: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        let catalog = self
            .history_payloads
            .read()
            .map_err(|_| io::Error::other("history payload catalog lock poisoned"))?
            .clone();
        lookup.history = match catalog {
            Some(catalog) => {
                let prepared = catalog.prepare_recovery_lookup(self, ids, should_stop)?;
                Some((catalog, prepared))
            }
            None => None,
        };
        Ok(())
    }

    pub(crate) fn restore_carried_with_lookup(
        &self,
        payload: &[u8],
        lookup: &mut CarriedRecoveryLookup,
    ) -> io::Result<BlockId> {
        let id = lookup.carried_id(payload);
        if let Some(loose) = &mut lookup.loose {
            // Compute the content ID even for repeats. The caller compares
            // it to this slot's authenticated reference before admission.
            loose.stage(id, payload);
            return Ok(id);
        }
        // This proof is scoped to the exclusive open and to content bytes,
        // including verified historical copies. Check it before consulting
        // history: that lookup can read cold routing pages and source files.
        if lookup
            .locations
            .get(&id)
            .is_some_and(|(_, verified)| *verified)
        {
            return Ok(id);
        }
        match self.get_from_history_with_lookup(id, HistoryRead::Recovery(lookup)) {
            Ok(Some(existing)) if existing == payload => {
                if let Some((_, verified)) = lookup.locations.get_mut(&id) {
                    *verified = true;
                }
                return Ok(id);
            }
            Ok(Some(_)) => return Err(invalid_data("carried and history block differ")),
            Ok(None) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) => {}
            Err(error) => return Err(error),
        }
        let Some((location, verified)) = lookup.locations.get_mut(&id) else {
            return self.restore_carried_packed_or_loose(id, payload);
        };
        if let Some((reference, position)) = *location {
            match self.read_recovery_location(id, &reference, position) {
                Ok(Some(existing)) => {
                    if existing != payload {
                        return Err(invalid_data("carried and catalogued block differ"));
                    }
                    *verified = true;
                    return Ok(id);
                }
                Ok(None) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                    ) => {}
                Err(error) => return Err(error),
            }
        } else if !lookup.complete && !lookup.witnessed {
            let restored = self.restore_carried_packed_or_loose(id, payload)?;
            *verified = true;
            return Ok(restored);
        }
        let restored = self.restore_loose_with_id(id, payload)?;
        *verified = true;
        Ok(restored)
    }

    /// The located copy of a WAL reference: one positioned read of the entry
    /// and payload the recovery pass found in a verified index, checked by
    /// CRC32C and content hash. Errors keep the kinds the whole-index read of
    /// that segment reported (a missing segment file is invalid data), so
    /// replay repairs from a carried copy, propagates other I/O errors,
    /// truncates or fails closed exactly as before, never retrying a failed
    /// read. Only a position naming another block, which a verified index
    /// never gives, falls back to that whole-index read.
    fn read_recovery_location(
        &self,
        id: BlockId,
        reference: &PayloadSegmentReference,
        position: u32,
    ) -> io::Result<Option<Vec<u8>>> {
        let store = self.payload_segments.as_ref().ok_or_else(|| {
            invalid_data("CONTROL payload manifest has no payload segment directory")
        })?;
        match store.read_located(reference, position, id) {
            Ok(Some(payload)) => Ok(Some(payload)),
            Ok(None) => {
                self.get_from_payload_segment_references(id, std::slice::from_ref(reference))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(invalid_data(
                "CONTROL payload manifest references a missing segment",
            )),
            Err(error) => Err(error),
        }
    }

    /// The exclusive startup pass already located these WAL references in
    /// verified segment indexes. Reuse that exact location even when the
    /// bounded process-wide routing cache cannot retain the entire catalog.
    pub(crate) fn get_for_recovery(
        &self,
        id: BlockId,
        lookup: &CarriedRecoveryLookup,
    ) -> io::Result<Vec<u8>> {
        if let Some(payload) = self.pending_payload(id)? {
            return Ok((*payload).clone());
        }
        if let Some((Some((reference, position)), _)) = lookup.locations.get(&id) {
            if let Some(payload) = self.read_recovery_location(id, reference, *position)? {
                self.cache
                    .write()
                    .map_err(|_| io::Error::other("block cache lock was poisoned"))?
                    .insert(id, &payload);
                return Ok(payload);
            }
        }
        // An unselected reference or incomplete index scan retains the verified
        // fallback. A lookup never fabricates existence or skips byte checks.
        if let Some(payload) = self
            .cache
            .read()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .peek_shared(id)
        {
            return Ok((*payload).clone());
        }
        let payload = self.get_uncached(id, HistoryRead::Recovery(lookup))?;
        self.cache
            .write()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .insert(id, &payload);
        Ok(payload)
    }

    pub(crate) fn verify_wal_reference(
        &self,
        id: BlockId,
        lookup: &mut CarriedRecoveryLookup,
    ) -> io::Result<()> {
        // Includes a root carried in an earlier slot of the same record.
        // Its content was already verified; there is no need to clone it.
        if lookup
            .loose
            .as_ref()
            .is_some_and(|loose| loose.pending.staged_order.contains_key(&id))
        {
            return Ok(());
        }
        self.get_for_recovery(id, lookup)?;
        if let Some(loose) = &mut lookup.loose {
            loose.loose_files.push(id);
        }
        Ok(())
    }

    pub(crate) fn admit_recovery_references(
        &self,
        ids: &[BlockId],
        root: Option<BlockId>,
        lookup: &mut CarriedRecoveryLookup,
    ) -> io::Result<()> {
        if let Some(loose) = &mut lookup.loose {
            loose.admit();
            return Ok(());
        }
        for id in root.into_iter().chain(ids.iter().copied()) {
            self.stage_pending_sync_for_recovery(id, lookup)?;
        }
        Ok(())
    }

    pub(crate) fn recovery_stage_sequence(&self) -> io::Result<u64> {
        Ok(self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?
            .next_stage_seq)
    }

    /// Catalogued replay can also stage carried bytes when an indexed copy
    /// is absent. The opener is exclusive and staging is append-only. A
    /// rejected record has no sync marks yet and its missing root (if any)
    /// cannot itself have carried bytes, so only its ordinary slots can undo
    /// insertions. A repeated slot or an earlier staged ID is left intact.
    pub(crate) fn discard_recovery_record(&self, before: u64, ids: &[BlockId]) -> io::Result<()> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        let mut bytes = 0;
        let count = pending.next_stage_seq - before;
        for id in ids {
            if pending
                .staged_order
                .get(id)
                .is_some_and(|seq| *seq > before)
            {
                bytes += pending.undo_replay_insert(*id);
            }
        }
        debug_assert_eq!(pending.next_stage_seq, before);
        self.sync_pending_count(&pending);
        self.blocks_staged.fetch_sub(count, Ordering::Relaxed);
        self.bytes_staged.fetch_sub(bytes, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn finish_carried_recovery(&self, lookup: CarriedRecoveryLookup) -> io::Result<()> {
        let Some(loose) = lookup.loose else {
            return Ok(());
        };
        let admitted = loose.into_admitted();
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        debug_assert_eq!(pending.payload_count(), 0);
        debug_assert!(pending.sync_only.is_empty());
        let count = admitted.payloads.len() as u64;
        let bytes = admitted.staged_bytes + count * (HEADER_BYTES + FOOTER_BYTES) as u64;
        *pending = admitted;
        self.sync_pending_count(&pending);
        self.blocks_staged.fetch_add(count, Ordering::Relaxed);
        self.bytes_staged.fetch_add(bytes, Ordering::Relaxed);
        Ok(())
    }

    fn stage_pending_payload(&self, id: BlockId, payload: Cow<'_, [u8]>) -> io::Result<()> {
        self.stage_pending_input(id, DeferredBlockInput::Bytes(payload))
    }

    #[inline]
    fn sync_pending_count(&self, pending: &PendingBlocks) {
        self.pending_count
            .store(pending.payload_count(), Ordering::Release);
    }

    fn stage_pending_input(&self, id: BlockId, payload: DeferredBlockInput<'_>) -> io::Result<()> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        // Content addressing makes the covered generation's copy THE block:
        // window-era restaging of the same bytes (fresh CoW pages skip the
        // durable probe) must not duplicate it across the two generations,
        // or the pack batch fails its duplicate-ID validation forever.
        if pending.rotation_draining.contains_key(&id) {
            return Ok(());
        }
        let payload_len = payload.len();
        if pending.insert_staged(id, payload) {
            self.sync_pending_count(&pending);
            self.blocks_staged.fetch_add(1, Ordering::Relaxed);
            self.bytes_staged.fetch_add(
                (HEADER_BYTES + payload_len + FOOTER_BYTES) as u64,
                Ordering::Relaxed,
            );
        }
        Ok(())
    }

    /// Marks a loose file that read back complete as needing an fsync before
    /// the next checkpoint retires the WAL records that reference it.
    /// Recovery marks every replayed block this way because the file may
    /// predate the last power event.
    pub(crate) fn stage_pending_sync(&self, id: BlockId) -> io::Result<()> {
        let catalog = self
            .history_payloads
            .read()
            .map_err(|_| io::Error::other("history payload catalog lock poisoned"))?
            .clone();
        if let Some(catalog) = catalog {
            if catalog.lookup(self, id)?.is_some() {
                return Ok(());
            }
        }
        self.stage_pending_loose_sync(id)
    }

    pub(crate) fn stage_pending_sync_for_recovery(
        &self,
        id: BlockId,
        lookup: &CarriedRecoveryLookup,
    ) -> io::Result<()> {
        let current = self
            .history_payloads
            .read()
            .map_err(|_| io::Error::other("history payload catalog lock poisoned"))?
            .clone();
        if let (Some(current), Some((catalog, prepared))) = (current, &lookup.history) {
            if Arc::ptr_eq(&current, catalog) {
                let mut held = false;
                if let Some(result) = prepared.visit_locations(id, &mut |_| {
                    held = true;
                    Ok(true)
                }) {
                    result?;
                    return if held {
                        Ok(())
                    } else {
                        self.stage_pending_loose_sync(id)
                    };
                }
            }
        }
        if lookup.witnessed_present(id) {
            // On a witnessed reopen, identifier-only refs are intentionally
            // omitted from history recovery preparation to avoid opening cold
            // routing pages; mark loose sync directly (missing loose files are
            // skipped during checkpoint flush).
            return self.stage_pending_loose_sync(id);
        }
        self.stage_pending_sync(id)
    }

    fn stage_pending_loose_sync(&self, id: BlockId) -> io::Result<()> {
        self.pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?
            .sync_only
            .insert(id);
        Ok(())
    }

    /// Returns the staged copy of a not-yet-durable block, if any. Commit
    /// paths use this to carry pending payloads in their WAL envelopes.
    #[inline]
    pub(crate) fn pending_payload(&self, id: BlockId) -> io::Result<Option<Arc<Vec<u8>>>> {
        if crate::request_profile::enabled() {
            self.pending_payload_profiled(id)
        } else {
            self.pending_payload_measured::<false>(id)
        }
    }

    // Keep measured timer frames out of callers on the ordinary read path.
    #[cold]
    #[inline(never)]
    fn pending_payload_profiled(&self, id: BlockId) -> io::Result<Option<Arc<Vec<u8>>>> {
        self.pending_payload_measured::<true>(id)
    }

    #[inline(always)]
    fn pending_payload_measured<const MEASURE: bool>(
        &self,
        id: BlockId,
    ) -> io::Result<Option<Arc<Vec<u8>>>> {
        if self.pending_count.load(Ordering::Acquire) == 0 {
            return Ok(None);
        }
        let waiting = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
            crate::fsync_stats::STAGE_BLOCK_PENDING_WAIT,
        );
        let pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        drop(waiting);
        Ok(pending
            .payloads
            .get(&id)
            .or_else(|| pending.rotation_draining.get(&id))
            .cloned())
    }

    /// Drops every ID with a staged (WAL-carried, not yet materialized) copy.
    /// Staging writes complete bytes without deciding that a durable copy
    /// exists, so the relink fence never sees it; online-GC deletion holds
    /// call this before consulting the fence, because materialization records
    /// the fence before it retires a staged copy (docs/TOFUDB_ONLINE_GC.md
    /// rule S10).
    pub(crate) fn retain_unstaged(&self, block_ids: &mut Vec<BlockId>) -> io::Result<()> {
        let pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        block_ids.retain(|id| {
            !pending.payloads.contains_key(id) && !pending.rotation_draining.contains_key(id)
        });
        Ok(())
    }

    /// Materializes every staged payload as a loose file and fsyncs all
    /// pending blocks plus their shard directories in one batch. Called by
    /// oversized commits that spill back to identifier-only references; the
    /// checkpoint path materializes staged blocks into payload segments
    /// instead and only routes the catalog-overflow minority through the
    /// loose batch. On error nothing is cleared, so the next attempt
    /// retries the full set idempotently.
    #[cfg(test)]
    pub(crate) fn flush_pending(&self) -> io::Result<()> {
        let materialize: BTreeSet<BlockId> = {
            let pending = self
                .pending
                .lock()
                .map_err(|_| io::Error::other("pending block set poisoned"))?;
            pending
                .payloads
                .keys()
                .chain(pending.rotation_draining.keys())
                .copied()
                .collect()
        };
        self.flush_pending_subset(&materialize)
    }

    /// Includes every staged payload, even when a background reservation owns
    /// its materialization. A completed segment is pending until publication.
    /// Staged-not-durable byte total for the packer's load gate.
    pub(crate) fn pending_staged_bytes(&self) -> io::Result<u64> {
        Ok(self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?
            .total_staged_bytes())
    }

    pub(crate) fn has_pending_payloads(&self) -> io::Result<bool> {
        let pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        Ok(!pending.payloads.is_empty() || !pending.rotation_draining.is_empty())
    }

    /// True while the covered prefix still owns staged blocks: the rotation
    /// write fence and the install defer both key off this set and nothing
    /// else, so window-commit staging never extends either.
    #[cfg(test)]
    pub(crate) fn has_rotation_drain_pending(&self) -> io::Result<bool> {
        Ok(!self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?
            .rotation_draining
            .is_empty())
    }

    /// Rotation prepare rotates the current staged set into the covered
    /// generation (see `rotation_draining`). Idempotent for an empty set;
    /// a still-draining predecessor (deferred install re-prepare) is an
    /// error, never silently merged across covered snapshots.
    pub(crate) fn rotate_pending_for_rotation(&self) -> io::Result<()> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        if !pending.rotation_draining.is_empty() {
            return Err(invalid_data(
                "rotation drain generation still owns staged blocks",
            ));
        }
        pending.rotation_draining = std::mem::take(&mut pending.payloads);
        self.sync_pending_count(&pending);
        Ok(())
    }

    /// Defer/failure handback: the covered generation rejoins the live set
    /// whole, exactly like `restore_rotation_snapshot` for transactions.
    pub(crate) fn restore_rotation_pending(&self) -> io::Result<()> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        for (id, payload) in std::mem::take(&mut pending.rotation_draining) {
            pending.payloads.entry(id).or_insert(payload);
        }
        self.sync_pending_count(&pending);
        Ok(())
    }

    /// Snapshot of staged (not yet durable) payloads and fsync-only marks
    /// for checkpoint materialization. Payloads come back sorted by block
    /// ID, so per-shard groups are already in segment index order. Blocks
    /// owned by an in-flight or completed-but-unpublished background pack
    /// are excluded: the background segment is their materialization, and
    /// routing them into a second segment would publish duplicate content.
    /// Lock order is background_pack before pending everywhere.
    pub(crate) fn pending_checkpoint_snapshot(&self) -> io::Result<PendingCheckpointSnapshot> {
        let background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        if matches!(background.active, Some(BackgroundPack::Publishing { .. })) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "background pack publication owns materialization",
            ));
        }
        let pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        Ok((
            pending
                .payloads
                .iter()
                .chain(pending.rotation_draining.iter())
                .filter(|(id, _)| {
                    !background
                        .active
                        .as_ref()
                        .is_some_and(|pack| pack.contains_id(id))
                })
                .map(|(id, payload)| (*id, Arc::clone(payload)))
                .collect(),
            pending.sync_only.iter().copied().collect(),
        ))
    }

    /// Reserves a staged batch for an off-authority segment build. Returns
    /// the fresh segment ID and the sorted batch (sorted IDs are already in
    /// segment index order). At most one pack is in flight at a time; the
    /// batch stays staged until `complete_background_pack` hands it to an
    /// authority-locked publication. Batches stopped by the `maximum_bytes`
    /// budget always qualify; `minimum_bytes` only filters undersized tail
    /// batches, which stay with the foreground checkpoint path. A lone
    /// payload larger than the budget is skipped (the foreground loose
    /// path owns it).
    pub(crate) fn begin_background_pack(
        &self,
        minimum_bytes: u64,
        maximum_bytes: u64,
    ) -> io::Result<Option<(Uuid, Vec<BlockId>)>> {
        self.begin_background_pack_with_id_source(minimum_bytes, maximum_bytes, Uuid::new_v4)
    }

    /// Fault probes and replay need the same catalog block hash/shard layout.
    /// Production still allocates a fresh UUID only after the batch qualifies.
    #[cfg(test)]
    pub(crate) fn begin_background_pack_with_test_id(
        &self,
        minimum_bytes: u64,
        maximum_bytes: u64,
        segment_id: Uuid,
    ) -> io::Result<Option<(Uuid, Vec<BlockId>)>> {
        self.begin_background_pack_with_id_source(minimum_bytes, maximum_bytes, || segment_id)
    }

    fn begin_background_pack_with_id_source(
        &self,
        minimum_bytes: u64,
        maximum_bytes: u64,
        next_id: impl FnOnce() -> Uuid,
    ) -> io::Result<Option<(Uuid, Vec<BlockId>)>> {
        if minimum_bytes == 0 || minimum_bytes > maximum_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "background pack byte bounds are invalid",
            ));
        }
        let mut background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        if background.active.is_some() {
            return Ok(None);
        }
        let pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        let mut ids = Vec::new();
        let mut bytes = 0_u64;
        let mut stopped_on_cap = false;
        // The covered rotation generation drains first; within each tier,
        // sort by staging sequence ascending (temporal locality) rather than
        // random cryptographic BlockId order so cold settled turns pack
        // together and ephemeral bursts reclaim cleanly as whole segments.
        let mut draining: Vec<(u64, BlockId, u64)> = pending
            .rotation_draining
            .iter()
            .map(|(id, payload)| {
                (
                    pending.staged_order.get(id).copied().unwrap_or(0),
                    *id,
                    payload.len() as u64,
                )
            })
            .collect();
        draining.sort_unstable_by_key(|(seq, id, _)| (*seq, *id));
        let mut live: Vec<(u64, BlockId, u64)> = pending
            .payloads
            .iter()
            .map(|(id, payload)| {
                (
                    pending.staged_order.get(id).copied().unwrap_or(u64::MAX),
                    *id,
                    payload.len() as u64,
                )
            })
            .collect();
        live.sort_unstable_by_key(|(seq, id, _)| (*seq, *id));
        for (_, id, len) in draining.into_iter().chain(live) {
            if bytes + len > maximum_bytes {
                if ids.is_empty() {
                    // A lone payload larger than the segment budget cannot
                    // join a capped batch; the foreground loose path owns it.
                    continue;
                }
                // The batch is as full as the byte budget allows: that alone
                // qualifies it, even below `minimum_bytes` — the minimum only
                // filters out undersized *tail* batches.
                stopped_on_cap = true;
                break;
            }
            ids.push(id);
            bytes += len;
            if ids.len() >= crate::payload_segment::MAX_SEGMENT_BLOCKS {
                // Reaching the per-segment block-count ceiling also produces a
                // full segment even when tiny blocks sum below `minimum_bytes`.
                stopped_on_cap = true;
                break;
            }
        }
        if bytes < minimum_bytes && !stopped_on_cap {
            return Ok(None);
        }
        let segment_id = next_id();
        background.active = Some(BackgroundPack::Creating {
            segment_id,
            ids: ids.iter().copied().collect(),
        });
        Ok(Some((segment_id, ids)))
    }

    /// Records the durably created segment for foreground publication. The
    /// caller has already fsynced the segment file and verified it against
    /// its reference, so the publication path never rebuilds it. A create
    /// whose reservation the checkpoint drain already stole returns
    /// `Stale`: its payloads reached durable storage through the foreground,
    /// so its segment is redundant and must be discarded quietly.
    #[cfg(test)]
    pub(crate) fn complete_background_pack(
        &self,
        segment_id: Uuid,
        reference: PayloadSegmentReference,
    ) -> io::Result<BackgroundPackCompletion> {
        self.complete_background_pack_with_dedup(segment_id, Some(reference), BTreeMap::new())
    }

    /// Records the durably created segment for foreground publication along
    /// with staged blocks skipped because they were already verified in an
    /// installed payload segment (`deduplicated`). When every reserved block
    /// was already catalogued, `reference` is `None` and no segment file was
    /// written.
    pub(crate) fn complete_background_pack_with_dedup(
        &self,
        segment_id: Uuid,
        reference: Option<PayloadSegmentReference>,
        deduplicated: BTreeMap<BlockId, Uuid>,
    ) -> io::Result<BackgroundPackCompletion> {
        let mut background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        let completion = match background.active.as_ref() {
            Some(BackgroundPack::Creating {
                segment_id: active,
                ids,
            }) if *active == segment_id => {
                if deduplicated.keys().any(|id| !ids.contains(id)) {
                    return Err(invalid_data(
                        "background pack deduplicated block was not reserved",
                    ));
                }
                let packed: BTreeSet<BlockId> = ids
                    .iter()
                    .copied()
                    .filter(|id| !deduplicated.contains_key(id))
                    .collect();
                if reference.is_some() == packed.is_empty() {
                    return Err(invalid_data(
                        "background pack segment reference disagrees with packed blocks",
                    ));
                }
                if let Some(reference) = reference {
                    if reference.segment_id != segment_id {
                        return Err(invalid_data(
                            "background pack segment reference ID mismatch",
                        ));
                    }
                }
                background.active = Some(BackgroundPack::Completed {
                    segment_id,
                    reference,
                    packed,
                    deduplicated,
                });
                BackgroundPackCompletion::Published
            }
            _ if background.abandoned == Some(segment_id) => {
                background.abandoned = None;
                BackgroundPackCompletion::Stale
            }
            _ => {
                return Err(invalid_data(
                    "background pack completion does not match the active pack",
                ))
            }
        };
        self.background_pack_revision
            .fetch_add(1, Ordering::Release);
        drop(background);
        self.background_pack_signal.notify_all();
        Ok(completion)
    }

    /// Releases a failed or stale pack reservation; its payloads stay staged
    /// for the next (possibly foreground) materialization attempt.
    pub(crate) fn fail_background_pack(&self, segment_id: Uuid) -> io::Result<()> {
        let mut background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        if background
            .active
            .as_ref()
            .is_some_and(|pack| pack.segment_id() == segment_id)
        {
            background.active = None;
        }
        self.background_pack_revision
            .fetch_add(1, Ordering::Release);
        drop(background);
        self.background_pack_signal.notify_all();
        Ok(())
    }

    /// Abandons whatever pack reservation is active. The checkpoint drain
    /// uses this after its wait budget runs out; the same staged payloads
    /// are then routed by the foreground materialization step. A stolen
    /// create is remembered so its late completion is a quiet `Stale`
    /// verdict instead of a spurious hard mismatch.
    pub(crate) fn fail_active_background_pack(&self) -> io::Result<()> {
        let mut background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        if let Some(BackgroundPack::Creating { segment_id, .. }) = background.active.take() {
            background.abandoned = Some(segment_id);
        }
        self.background_pack_revision
            .fetch_add(1, Ordering::Release);
        drop(background);
        self.background_pack_signal.notify_all();
        Ok(())
    }

    /// Hands the finished pack (including any skipped catalogued duplicates)
    /// to the authority-locked publication path.
    pub(crate) fn take_completed_background_pack_with_dedup(
        &self,
    ) -> io::Result<Option<(CompletedBackgroundPack, BackgroundPackPublication<'_>)>> {
        let mut background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        match background.active.take() {
            Some(BackgroundPack::Completed {
                segment_id,
                reference,
                packed,
                deduplicated,
            }) => {
                background.active = Some(BackgroundPack::Publishing {
                    segment_id,
                    merge_id: None,
                });
                Ok(Some((
                    CompletedBackgroundPack {
                        segment_id,
                        reference,
                        packed,
                        deduplicated,
                    },
                    BackgroundPackPublication {
                        store: self,
                        segment_id,
                    },
                )))
            }
            other => {
                background.active = other;
                Ok(None)
            }
        }
    }

    /// Hands the finished pack to the authority-locked publication path.
    #[cfg(test)]
    pub(crate) fn take_completed_background_pack(
        &self,
    ) -> io::Result<Option<BackgroundPackHandoff<'_>>> {
        let Some((completed, publication)) = self.take_completed_background_pack_with_dedup()?
        else {
            return Ok(None);
        };
        match completed.reference {
            Some(reference) => Ok(Some((reference, completed.packed, publication))),
            None => Ok(None),
        }
    }

    /// Reclaims only a completed pack that no publisher has taken. The worker
    /// calls this before releasing its registration on exit. The same handoff
    /// guard excludes concurrent publication; staged/WAL source bytes remain.
    pub(crate) fn discard_completed_background_pack(&self) -> io::Result<Option<u64>> {
        let Some((completed, _publication)) = self.take_completed_background_pack_with_dedup()?
        else {
            return Ok(None);
        };
        match completed.reference {
            Some(reference) => self
                .payload_segment_store()?
                .remove_segment(reference.segment_id)
                .map(Some),
            None => Ok(None),
        }
    }

    /// An embedded checkpoint needs exclusive ownership through publication.
    pub(crate) fn background_pack_active(&self) -> io::Result<bool> {
        Ok(self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?
            .active
            .is_some())
    }

    /// Test observation of a reservation still owned by an active create.
    #[cfg(test)]
    pub(crate) fn background_pack_creating(&self) -> io::Result<bool> {
        Ok(matches!(
            self.background_pack
                .lock()
                .map_err(|_| io::Error::other("background pack state poisoned"))?
                .active,
            Some(BackgroundPack::Creating { .. })
        ))
    }

    pub(crate) fn background_pack_revision(&self) -> u64 {
        self.background_pack_revision.load(Ordering::Acquire)
    }

    /// Whether a completed background pack is currently waiting for adoption.
    pub(crate) fn has_completed_background_pack(&self) -> bool {
        self.background_pack.lock().is_ok_and(|background| {
            matches!(background.active, Some(BackgroundPack::Completed { .. }))
        })
    }

    /// Registers an event-driven wakeup callback notified whenever a catalog
    /// publication updates so catalog location derivation runs without idle polling.
    pub(crate) fn set_catalog_location_wake(&self, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut slot) = self.catalog_location_wake.lock() {
            *slot = wake;
        }
    }

    /// Whether this store's online collector is inside an epoch. While true
    /// maintenance coalesces catalog location derivation into one wake at
    /// epoch end instead of deriving the whole table on every GC publication.
    pub(crate) fn online_gc_epoch_active(&self) -> bool {
        self.online_gc_change_signal
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|signal| signal.epoch_active()))
            .unwrap_or(false)
    }

    pub(crate) fn notify_catalog_location_wake(&self) {
        if self.online_gc_epoch_active() {
            return;
        }
        let hook = self
            .catalog_location_wake
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        if let Some(wake) = hook {
            wake();
        }
    }

    /// Signals new history work or shutdown. The revision changes under the
    /// wait mutex, so a notification between reservation and sleep is retained.
    pub(crate) fn wake_background_packer(&self) -> io::Result<()> {
        let background = {
            let _wake =
                crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_BACKGROUND_PACK_WAKE);
            self.background_pack
                .lock()
                .map_err(|_| io::Error::other("background pack state poisoned"))?
        };
        self.background_pack_revision
            .fetch_add(1, Ordering::Release);
        drop(background);
        self.background_pack_signal.notify_all();
        Ok(())
    }

    /// Waits only while no publication, work arrival, or shutdown notification
    /// followed the worker's attempt. Returns whether the revision changed.
    /// The existing idle timeout bounds retries for ordinary sub-MiB payloads.
    pub(crate) fn wait_for_background_pack_change(
        &self,
        observed: u64,
        timeout: Duration,
    ) -> io::Result<bool> {
        let background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        let _ = self
            .background_pack_signal
            .wait_timeout_while(background, timeout, |_| {
                self.background_pack_revision() == observed
            })
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        Ok(self.background_pack_revision() != observed)
    }

    /// Blocks event-driven until a background pack completes/changes or
    /// `stopping` is set. Performs zero wakeups while idle.
    pub(crate) fn wait_for_background_pack_change_until_stop(
        &self,
        observed: u64,
        stopping: &AtomicBool,
    ) -> io::Result<bool> {
        let background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        let _background = self
            .background_pack_signal
            .wait_while(background, |_| {
                !stopping.load(Ordering::Acquire) && self.background_pack_revision() == observed
            })
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        Ok(self.background_pack_revision() != observed)
    }

    /// Waits for a background create to finish or fail. Callers bound their
    /// total wait with their own retry budget.
    pub(crate) fn wait_for_background_pack(&self, timeout: Duration) -> io::Result<()> {
        let background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        // Completion can precede this lock after the caller checks progress.
        // Checking under the condition mutex retains that notification.
        if matches!(background.active, Some(BackgroundPack::Creating { .. })) {
            let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_CK_WAIT);
            let _ = self
                .background_pack_signal
                .wait_timeout(background, timeout)
                .map_err(|_| io::Error::other("background pack state poisoned"))?;
        }
        Ok(())
    }

    /// Segment IDs whose files must survive orphan planning although no
    /// manifest references them yet.
    pub(crate) fn unpublished_background_segment_ids(&self) -> io::Result<Vec<Uuid>> {
        let background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        let mut ids = Vec::with_capacity(2);
        if let Some(pack) = &background.active {
            ids.push(pack.segment_id());
            if let BackgroundPack::Publishing {
                merge_id: Some(id), ..
            } = pack
            {
                ids.push(*id);
            }
        }
        Ok(ids)
    }

    pub(crate) fn reserve_background_merge(&self, segment_id: Uuid) -> io::Result<Uuid> {
        let mut background = self
            .background_pack
            .lock()
            .map_err(|_| io::Error::other("background pack state poisoned"))?;
        match &mut background.active {
            Some(BackgroundPack::Publishing {
                segment_id: active,
                merge_id,
            }) if *active == segment_id && merge_id.is_none() => {
                let id = Uuid::new_v4();
                *merge_id = Some(id);
                Ok(id)
            }
            _ => Err(io::Error::other(
                "merge publication reservation is unavailable",
            )),
        }
    }

    /// Drops staged payloads whose blocks are now durable inside a published
    /// payload segment. No loose file was ever written for them; a matching
    /// fsync-only mark (recovery stages both when the loose read failed) is
    /// covered by the segment as well.
    pub(crate) fn retire_staged_payloads(&self, ids: &BTreeSet<BlockId>) -> io::Result<()> {
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PACK_RETIRE);
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        pending.retire_staged(ids);
        pending.sync_only.retain(|id| !ids.contains(id));
        self.sync_pending_count(&pending);
        Ok(())
    }

    /// Materializes the named staged payloads as loose files and fsyncs them
    /// together with every fsync-only mark in one batch, then clears the
    /// covered pending entries. Checkpoint routes only payloads that could
    /// not join a payload segment through here; the packed majority is
    /// retired by `retire_staged_payloads` without touching loose storage.
    /// On error nothing is cleared, so the next attempt retries the full
    /// set idempotently.
    pub(crate) fn flush_pending_subset(&self, materialize: &BTreeSet<BlockId>) -> io::Result<()> {
        self.flush_pending_selection(materialize, true, None)
    }

    /// `flush_pending_subset` that a raised `stop` ends before its next
    /// block with `WouldBlock`; nothing is cleared, so the payloads stay
    /// staged and WAL-carried.
    pub(crate) fn flush_pending_subset_until(
        &self,
        materialize: &BTreeSet<BlockId>,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        self.flush_pending_selection(materialize, true, Some(stop))
    }

    /// A reference-only commit needs durability for its own references, not
    /// the unrelated WAL-carried backlog or its recovery sync marks.
    pub(crate) fn flush_pending_references(
        &self,
        references: &BTreeSet<BlockId>,
    ) -> io::Result<()> {
        self.flush_pending_selection(references, false, None)
    }

    /// Makes the staged payloads among `references` durable as loose files,
    /// as `flush_pending_references` does, then admits them to the block
    /// cache: blob writes skip the loose probe, so the request replay that
    /// writes them again finds them there, records the relink and neither
    /// stages, carries nor reads them (docs/TOFUDB_PUBLICATION_LATENCY.md,
    /// "Spills leave the authority"). Runs without the authority.
    pub(crate) fn publish_deferred_spill(&self, references: &BTreeSet<BlockId>) -> io::Result<()> {
        let payloads = {
            let pending = self
                .pending
                .lock()
                .map_err(|_| io::Error::other("pending block set poisoned"))?;
            references
                .iter()
                .filter_map(|id| {
                    pending
                        .payloads
                        .get(id)
                        .or_else(|| pending.rotation_draining.get(id))
                        .map(|payload| (*id, Arc::clone(payload)))
                })
                .collect::<Vec<_>>()
        };
        self.flush_pending_selection(references, false, None)?;
        self.cache_shared_payloads(&payloads)?;
        Ok(())
    }

    /// Collects staged payloads and sync-only marks matching `references` so
    /// an off-lock deferred spill can pack multi-block payloads into a single
    /// `TDBSEG01` payload segment (DB-5 Route 2) without holding the authority
    /// mutex.
    pub(crate) fn collect_deferred_spill_payloads(
        &self,
        references: &BTreeSet<BlockId>,
    ) -> io::Result<(Vec<(BlockId, Arc<Vec<u8>>)>, BTreeSet<BlockId>)> {
        let pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        let payloads = references
            .iter()
            .filter_map(|id| {
                pending
                    .payloads
                    .get(id)
                    .or_else(|| pending.rotation_draining.get(id))
                    .map(|payload| (*id, Arc::clone(payload)))
            })
            .collect();
        let sync_only = pending
            .sync_only
            .iter()
            .copied()
            .filter(|id| references.contains(id))
            .collect();
        Ok((payloads, sync_only))
    }

    /// Admits already-durable payloads into the shared block cache so replayed
    /// commits hit cache, record relinks, and skip staging/carrying them.
    pub(crate) fn cache_shared_payloads(
        &self,
        payloads: &[(BlockId, Arc<Vec<u8>>)],
    ) -> io::Result<()> {
        let mut cache = self
            .cache
            .write()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?;
        for (id, payload) in payloads {
            cache.insert_shared(*id, Arc::clone(payload));
        }
        Ok(())
    }

    /// Packs `payloads` (>1 unique block) into bounded `TDBSEG01` payload
    /// segment(s) completely off the authority mutex. Every created segment is
    /// registered in `external_protected_segments` before creation so online GC
    /// never sweeps it; dropping an unadopted batch defers segment retirement.
    pub(crate) fn pack_payloads_into_segments(
        self: &Arc<Self>,
        mut payloads: Vec<(BlockId, Arc<Vec<u8>>)>,
    ) -> io::Result<Option<PackedSegmentBatch>> {
        if payloads.len() <= 1 {
            return Ok(None);
        }
        let Ok(segment_store) = self.payload_segment_store() else {
            return Ok(None);
        };
        payloads.sort_unstable_by_key(|(id, _)| *id);
        payloads.dedup_by_key(|(id, _)| *id);
        if payloads.len() <= 1 {
            return Ok(None);
        }
        let mut lookup = HashMap::with_capacity(payloads.len());
        for (id, bytes) in &payloads {
            lookup.insert(*id, Arc::clone(bytes));
        }
        let mut batch = PackedSegmentBatch {
            blocks: Arc::clone(self),
            references: Vec::new(),
            packed_ids: BTreeSet::new(),
            payloads: Vec::new(),
            segment_ids: Vec::new(),
            adopted: false,
        };
        let mut chunk_ids: Vec<BlockId> = Vec::new();
        let mut chunk_bytes = 0_u64;
        let flush_chunk =
            |batch: &mut PackedSegmentBatch, chunk_ids: &mut Vec<BlockId>| -> io::Result<()> {
                if chunk_ids.is_empty() {
                    return Ok(());
                }
                let ids = std::mem::take(chunk_ids);
                let segment_id = Uuid::new_v4();
                {
                    let mut protected = self.external_protected_segments.lock().map_err(|_| {
                        io::Error::other("external protected segments lock poisoned")
                    })?;
                    protected.insert(segment_id);
                }
                batch.segment_ids.push(segment_id);
                let (reference, segment) =
                    segment_store.create_verified(segment_id, ids.clone(), |block_id| {
                        lookup.get(&block_id).cloned().ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "missing spill block")
                        })
                    })?;
                self.install_verified_payload_segment(&reference, segment)?;
                batch.packed_ids.extend(ids);
                batch.references.push(reference);
                Ok(())
            };
        for (id, bytes) in &payloads {
            let len = bytes.len() as u64;
            if !chunk_ids.is_empty()
                && (chunk_ids.len() >= MAX_SEGMENT_BLOCKS
                    || chunk_bytes.saturating_add(len) > MAX_SEGMENT_PAYLOAD_BYTES)
            {
                flush_chunk(&mut batch, &mut chunk_ids)?;
                chunk_bytes = 0;
            }
            chunk_ids.push(*id);
            chunk_bytes = chunk_bytes.saturating_add(len);
        }
        flush_chunk(&mut batch, &mut chunk_ids)?;
        batch.payloads = payloads;
        Ok(Some(batch))
    }

    fn flush_pending_selection(
        &self,
        materialize: &BTreeSet<BlockId>,
        include_all_sync_marks: bool,
        stop: Option<&AtomicBool>,
    ) -> io::Result<()> {
        self.flush_pending_matching(|id| materialize.contains(id), include_all_sync_marks, stop)
    }

    /// Only the exclusive checkpoint caller can prove there is no concurrent
    /// pack reservation. Avoid cloning the common case of fully covered pages.
    pub(crate) fn flush_pending_outside_history(
        &self,
        indexed: &BTreeSet<BlockId>,
    ) -> io::Result<()> {
        self.flush_pending_matching(|id| !indexed.contains(id), true, None)
    }

    fn flush_pending_matching(
        &self,
        selected: impl Fn(&BlockId) -> bool,
        include_all_sync_marks: bool,
        stop: Option<&AtomicBool>,
    ) -> io::Result<()> {
        let (payloads, sync_only) = {
            let pending = self
                .pending
                .lock()
                .map_err(|_| io::Error::other("pending block set poisoned"))?;
            (
                pending
                    .payloads
                    .iter()
                    .chain(pending.rotation_draining.iter())
                    .filter(|(id, _)| selected(id))
                    .map(|(id, payload)| (*id, Arc::clone(payload)))
                    .collect::<Vec<_>>(),
                pending
                    .sync_only
                    .iter()
                    .copied()
                    .filter(|id| include_all_sync_marks || selected(id))
                    .collect::<Vec<_>>(),
            )
        };
        if payloads.is_empty() && sync_only.is_empty() {
            return Ok(());
        }
        self.publish_loose_selection(payloads, sync_only, stop, false)
    }

    fn publish_loose_selection(
        &self,
        payloads: impl IntoIterator<Item = (BlockId, Arc<Vec<u8>>)>,
        sync_only: Vec<BlockId>,
        stop: Option<&AtomicBool>,
        notify_gc: bool,
    ) -> io::Result<()> {
        let mut shards: BTreeMap<PathBuf, LooseShardBatch> = BTreeMap::new();
        let mut materialized = BTreeSet::new();
        for (id, payload) in payloads {
            if materialized.insert(id) {
                let shard = shards.entry(self.shard_directory(id)).or_default();
                shard.notify_gc = notify_gc;
                shard.payloads.push((id, payload));
            }
        }
        for &id in &sync_only {
            // A marked block that is also a payload still needs its mark
            // synced: the payload path no longer fsyncs verified existing
            // copies, so deduping the mark away would drop the only sync
            // a legacy unsynced file receives.
            shards
                .entry(self.shard_directory(id))
                .or_default()
                .sync_only
                .push(id);
        }
        self.publish_loose_shards(&shards, stop)?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        // Only payloads this call actually materialized as loose files may
        // be dropped. A staged payload can also carry an fsync-only mark
        // (recovery stages both when the loose read failed); clearing it
        // just because its mark was synced would lose the only copy when an
        // incremental checkpoint step defers it to a later batch.
        pending.retire_staged(&materialized);
        // PendingBlocks::remove also clears marks on the materialized IDs.
        // A metadata batch should not walk unrelated recovery marks.
        for id in sync_only {
            pending.sync_only.remove(&id);
        }
        self.sync_pending_count(&pending);
        Ok(())
    }

    /// Create new primary directories in shard order, holding their creation
    /// marks until one root barrier covers the set. Other batches take the
    /// same lock order. Overflow placement has its own parent barriers.
    fn publish_loose_shards(
        &self,
        shards: &BTreeMap<PathBuf, LooseShardBatch>,
        stop: Option<&AtomicBool>,
    ) -> io::Result<()> {
        let mut created = Vec::new();
        let mut primary = false;
        for (directory, batch) in shards {
            let Some((id, _)) = batch.payloads.first() else {
                continue;
            };
            if self.shard_overflowed(id.0[0]) {
                continue;
            }
            if stop.is_some_and(|stop| stop.load(Ordering::Acquire)) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "loose batch stopped before shard creation",
                ));
            }
            primary = true;
            let mark = self.prepare_shard(id.0[0], directory)?;
            if *mark {
                created.push(mark);
            }
        }
        if !primary || (created.is_empty() && *self.inherited_shards()?) {
            return self.publish_loose_files(shards, stop, None);
        }
        let publish = move || -> io::Result<()> {
            self.publish_shard_names(!created.is_empty())?;
            for mut mark in created {
                *mark = false;
            }
            Ok(())
        };
        if !self.vfs.supports_concurrent_file_publication() {
            publish()?;
            return self.publish_loose_files(shards, stop, None);
        }

        // Only a temporary file can precede its parent barrier. Hold this
        // guard before starting the workers and release it before joining
        // them, including on error, so none can expose a premature rename.
        let published = Mutex::new(false);
        let component = crate::fsync_stats::current_component();
        std::thread::scope(|scope| {
            let mut ready = published
                .lock()
                .map_err(|_| io::Error::other("loose root barrier lock poisoned"))?;
            let worker = std::thread::Builder::new()
                .name("tofu-db-loose".to_owned())
                .spawn_scoped(scope, || {
                    crate::fsync_stats::set_current_component(component);
                    self.publish_loose_files(shards, stop, Some(&published))
                });
            let root = publish();
            *ready = root.is_ok();
            drop(ready);
            match worker {
                Ok(worker) => {
                    let files = worker
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                    root.and(files)
                }
                Err(_) => {
                    root?;
                    self.publish_loose_files(shards, stop, None)
                }
            }
        })
    }

    /// Hash shards are independent directories, so a VFS that admits
    /// concurrent file publication runs every shard but the first on its own
    /// scoped thread while the caller takes the first; a refused spawn runs
    /// its shard on the caller instead. Every shard finishes before the first
    /// error in shard order is returned, and a worker panic resumes here.
    fn publish_loose_files(
        &self,
        shards: &BTreeMap<PathBuf, LooseShardBatch>,
        stop: Option<&AtomicBool>,
        root_published: Option<&Mutex<bool>>,
    ) -> io::Result<()> {
        if shards.len() < 2 || !self.vfs.supports_concurrent_file_publication() {
            return shards.iter().try_for_each(|(directory, batch)| {
                self.publish_loose_shard(directory, batch, stop, root_published)
            });
        }
        let component = crate::fsync_stats::current_component();
        let mut shards = shards.iter();
        let (first_directory, first_batch) = shards.next().expect("two or more shards");
        std::thread::scope(|scope| {
            let workers = shards
                .map(|(directory, batch)| {
                    std::thread::Builder::new()
                        .name("tofu-db-loose".to_owned())
                        .spawn_scoped(scope, move || {
                            crate::fsync_stats::set_current_component(component);
                            self.publish_loose_shard(directory, batch, stop, root_published)
                        })
                        .map_err(|_| (directory, batch))
                })
                .collect::<Vec<_>>();
            let mut outcome =
                self.publish_loose_shard(first_directory, first_batch, stop, root_published);
            for worker in workers {
                let result = match worker {
                    Ok(handle) => {
                        let _join = crate::fsync_stats::StageTimer::new(
                            crate::fsync_stats::STAGE_LOOSE_SHARD_JOIN,
                        );
                        handle
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    }
                    Err((directory, batch)) => {
                        self.publish_loose_shard(directory, batch, stop, root_published)
                    }
                };
                if outcome.is_ok() {
                    outcome = result;
                }
            }
            outcome
        })
    }

    /// Materializes one shard's absent payloads, syncs its verified existing
    /// copies and fsync-only marks, then publishes the shard directory once.
    /// A copy an online-GC hold unlinks after its stat (this runs off the
    /// mutex for rotations and adoptions) takes the absent-file path; a mark
    /// it unlinks is skipped, since GC collects only blocks whose content
    /// lives on elsewhere and re-checkpointing must stay idempotent.
    fn publish_loose_shard(
        &self,
        directory: &Path,
        batch: &LooseShardBatch,
        stop: Option<&AtomicBool>,
        mut root_published: Option<&Mutex<bool>>,
    ) -> io::Result<()> {
        let mut synced = HashSet::new();
        let mut publish_directory = false;
        // Overflow leaves this batch renamed into or synced a file in.
        let mut publish_leaves = BTreeSet::new();
        let mut published_in = |written: &Path| {
            if written == directory {
                publish_directory = true;
            } else {
                publish_leaves.insert(written.to_path_buf());
            }
        };
        for (id, payload) in &batch.payloads {
            if stop.is_some_and(|stop| stop.load(Ordering::Acquire)) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "loose batch stopped before its next block",
                ));
            }
            // A filename is not a complete-copy witness. Optional
            // dedupe/recovery may have staged valid WAL bytes over a
            // damaged loose duplicate; never retire those bytes based
            // only on existence or a successful sync of that duplicate.
            let existing = match self.loose_metadata(*id)? {
                Some((path, FileKind::File)) => match self.read_loose_block(*id, &path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    existing => Some((existing?, path)),
                },
                Some((_, FileKind::Directory)) => {
                    return Err(invalid_data("block path is a directory"));
                }
                None => None,
            };
            match existing {
                // A complete loose file is content-pinned by the atomic
                // rename, so rewriting it would be wasted IO — and its
                // bytes are already durable: a published name exists only
                // after `write_loose_synced` fsynced the temp file before
                // the rename. Files a legacy engine published before
                // syncing carry sync_only recovery marks, which the marks
                // loop below syncs in this same batch. The directory
                // barrier below still runs for this shard: an interrupted
                // earlier batch may have renamed without finishing its
                // barrier, and this batch now relies on that name.
                Some((existing, path)) => {
                    if existing.as_slice() != payload.as_slice() {
                        return Err(invalid_data("content-addressed block collision"));
                    }
                    self.note_relink(*id);
                    published_in(path.parent().expect("a loose file has its directory"));
                }
                None => {
                    let (encoded_len, written) =
                        self.write_loose_placed(*id, payload, root_published.take())?;
                    // Both callers group their marks from ordered block IDs.
                    if batch.sync_only.binary_search(id).is_ok() {
                        synced.insert(*id);
                    }
                    self.blocks_written.fetch_add(1, Ordering::Relaxed);
                    self.bytes_written.fetch_add(encoded_len, Ordering::Relaxed);
                    if batch.notify_gc {
                        self.note_loose_mutation();
                    }
                    published_in(&written);
                }
            }
        }
        for id in &batch.sync_only {
            // A fresh write synced its creating handle before rename. Marks
            // on verified pre-existing files still require their own sync.
            if synced.contains(id) {
                continue;
            }
            let path = match self.loose_metadata(*id)? {
                Some((path, FileKind::File)) => path,
                Some((_, FileKind::Directory)) => {
                    return Err(invalid_data("block path is a directory"));
                }
                None => continue,
            };
            if self.sync_loose_file(&path)? {
                published_in(path.parent().expect("a loose file has its directory"));
            }
        }
        if publish_directory {
            // A worker reusing only existing files never waited at a rename.
            Self::wait_for_shard_root(root_published)?;
            sync_directory_barrier(self.vfs.as_ref(), directory)?;
        }
        for leaf in &publish_leaves {
            sync_directory_barrier(self.vfs.as_ref(), leaf)?;
        }
        Ok(())
    }

    fn wait_for_shard_root(root_published: Option<&Mutex<bool>>) -> io::Result<()> {
        if let Some(published) = root_published {
            let ready = published
                .lock()
                .map_err(|_| io::Error::other("loose root barrier lock poisoned"))?;
            if !*ready {
                return Err(io::Error::other("loose root publication failed"));
            }
        }
        Ok(())
    }

    /// Writes one complete block file in `directory` and syncs it on the
    /// creating handle before the rename publishes it as `destination`, so a
    /// published name never has unsynced content. The caller owns the
    /// directory barrier.
    fn write_loose_synced(
        &self,
        id: BlockId,
        payload: &[u8],
        directory: &Path,
        destination: &Path,
        root_published: Option<&Mutex<bool>>,
    ) -> Result<u64, LooseWriteFailure> {
        let temporary = new_temporary_block_path(directory);
        let encoded = encoded_block(id, payload).map_err(LooseWriteFailure::Failed)?;
        let block_version_bytes: [u8; 4] = encoded[8..12].try_into().map_err(|_| {
            LooseWriteFailure::Failed(invalid_data("encoded block version truncated"))
        })?;
        let block_version = u32::from_le_bytes(block_version_bytes);
        let write_result = (|| {
            let mut file = self
                .vfs
                .open(
                    &temporary,
                    OpenRequest {
                        write: true,
                        create_new: true,
                        ..OpenRequest::default()
                    },
                )
                .map_err(LooseWriteFailure::naming)?;
            file.write_all_at(0, &encoded)
                .map_err(LooseWriteFailure::Failed)?;
            self.store_format
                .sync_loose_block(file.as_mut(), block_version, destination)
                .map_err(LooseWriteFailure::Failed)?;
            Self::wait_for_shard_root(root_published).map_err(LooseWriteFailure::Failed)?;
            self.vfs
                .rename(&temporary, destination)
                .map_err(LooseWriteFailure::naming)
        })();
        if write_result.is_err() {
            let _ = self.vfs.remove_file(&temporary);
        }
        write_result?;
        Ok(encoded.len() as u64)
    }

    /// Syncs one complete loose file; `false` when an online-GC hold unlinked
    /// it before the open.
    fn sync_loose_file(&self, path: &Path) -> io::Result<bool> {
        let mut file = match self.vfs.open(
            path,
            OpenRequest {
                write: true,
                ..OpenRequest::default()
            },
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        sync_all_barrier(file.as_mut())?;
        Ok(true)
    }

    /// Shared-handle variant of [`BlockStore::get`]: pending and cached
    /// payloads are returned by `Arc` without a deep copy, and verified disk
    /// reads are cached once and shared. Verification semantics are
    /// identical to `get` — the only difference is who owns the buffer.
    #[inline]
    pub(crate) fn get_shared(&self, id: BlockId) -> io::Result<Arc<Vec<u8>>> {
        if crate::request_profile::enabled() {
            self.get_shared_profiled(id, HistoryRead::Point)
        } else {
            self.get_shared_measured::<false>(id, HistoryRead::Point)
        }
    }

    pub(crate) fn history_batch(&self, ids: impl IntoIterator<Item = BlockId>) -> HistoryBatch {
        let mut batch = HistoryBatch::default();
        let Some(catalog) = self
            .history_payloads
            .read()
            .ok()
            .and_then(|guard| guard.clone())
        else {
            return batch;
        };
        for id in ids {
            let Some(location) = catalog.verified_location(id) else {
                continue;
            };
            let offset = location.offset as usize;
            let start = offset % V2_CHUNK_BYTES;
            let end = start + location.length as usize;
            if end > V2_CHUNK_BYTES {
                continue;
            }
            let key = BlockCacheKey::HistoryChunk {
                source: location.source,
                source_bytes: location.source_bytes,
                index: (offset / V2_CHUNK_BYTES) as u32,
            };
            batch
                .frames
                .get_mut()
                .entry(key)
                .or_default()
                .push((id, start..end));
        }
        batch
    }

    pub(crate) fn get_shared_scan(
        &self,
        id: BlockId,
        batch: &HistoryBatch,
    ) -> io::Result<Arc<Vec<u8>>> {
        if batch.is_empty() {
            return self.get_shared(id);
        }
        if crate::request_profile::enabled() {
            self.get_shared_profiled(id, HistoryRead::Scan(batch))
        } else {
            self.get_shared_measured::<false>(id, HistoryRead::Scan(batch))
        }
    }

    // Keep measured timer frames out of callers on the ordinary read path.
    #[cold]
    #[inline(never)]
    fn get_shared_profiled(&self, id: BlockId, read: HistoryRead<'_>) -> io::Result<Arc<Vec<u8>>> {
        self.get_shared_measured::<true>(id, read)
    }

    #[inline(always)]
    fn get_shared_measured<const MEASURE: bool>(
        &self,
        id: BlockId,
        read: HistoryRead<'_>,
    ) -> io::Result<Arc<Vec<u8>>> {
        let _read = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
            crate::fsync_stats::STAGE_BLOCK_SHARED_READ,
        );
        let pending = {
            let _pending = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
                crate::fsync_stats::STAGE_GET_PENDING,
            );
            self.pending_payload_measured::<MEASURE>(id)?
        };
        if let Some(payload) = pending {
            return Ok(payload);
        }
        {
            let waiting = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
                crate::fsync_stats::STAGE_BLOCK_CACHE_WAIT,
            );
            let cache = self
                .cache
                .read()
                .map_err(|_| io::Error::other("block cache lock was poisoned"))?;
            drop(waiting);
            let _access = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
                crate::fsync_stats::STAGE_BLOCK_CACHE_ACCESS,
            );
            if let Some(payload) = cache.get(id) {
                return Ok(payload);
            }
        }
        let payload = self.get_uncached(id, read)?;
        let shared = Arc::new(payload);
        let waiting = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
            crate::fsync_stats::STAGE_BLOCK_CACHE_WAIT,
        );
        let mut cache = self
            .cache
            .write()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?;
        drop(waiting);
        let _access = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
            crate::fsync_stats::STAGE_BLOCK_CACHE_ACCESS,
        );
        cache.insert_shared(id, Arc::clone(&shared));
        Ok(shared)
    }

    /// Index metadata must resolve through ordinary storage, never through
    /// the history index it defines. Share the existing byte-bounded cache.
    #[inline]
    pub(crate) fn get_materialized_shared(&self, id: BlockId) -> io::Result<Arc<Vec<u8>>> {
        if crate::request_profile::enabled() {
            self.get_materialized_shared_profiled(id)
        } else {
            self.get_materialized_shared_measured::<false>(id)
        }
    }

    // Keep measured timer frames out of callers on the ordinary read path.
    #[cold]
    #[inline(never)]
    fn get_materialized_shared_profiled(&self, id: BlockId) -> io::Result<Arc<Vec<u8>>> {
        self.get_materialized_shared_measured::<true>(id)
    }

    #[inline(always)]
    fn get_materialized_shared_measured<const MEASURE: bool>(
        &self,
        id: BlockId,
    ) -> io::Result<Arc<Vec<u8>>> {
        let _read = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
            crate::fsync_stats::STAGE_BLOCK_SHARED_READ,
        );
        let pending = {
            let _pending = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
                crate::fsync_stats::STAGE_GET_PENDING,
            );
            self.pending_payload_measured::<MEASURE>(id)?
        };
        if let Some(payload) = pending {
            return Ok(payload);
        }
        {
            let waiting = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
                crate::fsync_stats::STAGE_BLOCK_CACHE_WAIT,
            );
            let cache = self
                .cache
                .read()
                .map_err(|_| io::Error::other("block cache lock was poisoned"))?;
            drop(waiting);
            let _access = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
                crate::fsync_stats::STAGE_BLOCK_CACHE_ACCESS,
            );
            if let Some(payload) = cache.get(id) {
                return Ok(payload);
            }
        }
        let payload = Arc::new(self.get_uncached_materialized(id)?);
        let waiting = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
            crate::fsync_stats::STAGE_BLOCK_CACHE_WAIT,
        );
        let mut cache = self
            .cache
            .write()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?;
        drop(waiting);
        let _access = crate::fsync_stats::StageTimer::conditional::<MEASURE>(
            crate::fsync_stats::STAGE_BLOCK_CACHE_ACCESS,
        );
        cache.insert_shared(id, Arc::clone(&payload));
        Ok(payload)
    }

    /// Maintenance streaming must not evict foreground nodes with complete
    /// history sources. Each caller owns this bounded temporary allocation.
    pub(crate) fn get_materialized_uncached(&self, id: BlockId) -> io::Result<Arc<Vec<u8>>> {
        if let Some(payload) = self.pending_payload(id)? {
            return Ok(payload);
        }
        self.get_uncached_materialized(id).map(Arc::new)
    }

    /// [`BlockStore::get_materialized_shared`] for one pass over more blocks
    /// than the cache holds: a staged or cached payload is reused (a cache
    /// hit does not refresh recency) and a disk read is never admitted.
    pub(crate) fn get_materialized_traversal(&self, id: BlockId) -> io::Result<Arc<Vec<u8>>> {
        if let Some(payload) = self.pending_payload(id)? {
            return Ok(payload);
        }
        let cached = self
            .cache
            .read()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .peek_shared(id);
        if let Some(payload) = cached {
            return Ok(payload);
        }
        self.get_uncached_materialized(id).map(Arc::new)
    }

    /// A copy of `id` at a location a traversal batch prepared
    /// (`TraversalReader::get_batch`), read only from a source the current
    /// history catalog retains, so it answers exactly when the exact path's
    /// history lookup would. `None` when no such copy verifies.
    fn read_hinted_history_copy(
        &self,
        id: BlockId,
        hints: &crate::history_payload::RecoveryLookup,
    ) -> io::Result<Option<Vec<u8>>> {
        let catalog = self
            .history_payloads
            .read()
            .map_err(|_| io::Error::other("history payload catalog lock poisoned"))?
            .clone();
        let Some(catalog) = catalog else {
            return Ok(None);
        };
        let mut found = None;
        // A routing page error or a failed copy only loses the hint.
        let _ = hints.visit_locations(id, &mut |location| {
            if !catalog.sources.contains(&location.source) {
                return Ok(false);
            }
            match self.read_history_location_for(id, location, HistoryRead::Uncached) {
                Ok(payload) => {
                    found = Some(payload);
                    Ok(true)
                }
                Err(_) => Ok(false),
            }
        });
        Ok(found)
    }

    pub(crate) fn install_history_payload_catalog(
        &self,
        manifest: &crate::history::HistoryManifest,
        root: Option<crate::history_payload::RoutingRoot>,
    ) -> io::Result<()> {
        if manifest.payload_index_root_id.is_some() != root.is_some() {
            return Err(invalid_data("history routing root presence mismatch"));
        }
        // Publishers decode the root they extend, so the installed root's
        // slice directories reach the new one only here.
        let installed = self
            .history_payloads
            .read()
            .map_err(|_| io::Error::other("history payload catalog lock poisoned"))?
            .clone();
        if let (Some(root), Some(installed)) = (root.as_ref(), installed.as_ref()) {
            root.adopt_directories(&installed.root);
        }
        *self
            .history_payloads
            .write()
            .map_err(|_| io::Error::other("history payload catalog lock poisoned"))? =
            root.map(|root| Arc::new(crate::history_payload::Catalog::new(manifest, root)));
        let sources: BTreeSet<_> = manifest
            .segments
            .iter()
            .map(|reference| reference.block_id)
            .collect();
        self.history_source_handles
            .lock()
            .map_err(|_| io::Error::other("history source cache lock poisoned"))?
            .entries
            .retain(|id, _| sources.contains(id));
        Ok(())
    }

    pub(crate) fn history_payload_metadata_ids(
        &self,
        manifest: &crate::history::HistoryManifest,
    ) -> io::Result<Vec<BlockId>> {
        let selection = HistoryPayloadMetadataSelection::capture(manifest, u64::MAX)?;
        let mut ids = Vec::new();
        self.visit_history_payload_metadata_selection(selection, |id| {
            ids.push(id);
            Ok(())
        })?;
        Ok(ids)
    }

    /// Eager readers and off-authority GC share one current-source decode and
    /// page enumeration. GC streams IDs into its existing bounded mark set.
    pub(crate) fn visit_history_payload_metadata_selection(
        &self,
        selection: HistoryPayloadMetadataSelection,
        mut visitor: impl FnMut(BlockId) -> io::Result<()>,
    ) -> io::Result<()> {
        for id in selection.index_ids {
            visitor(id)?;
        }
        if let Some(root_id) = selection.payload_root_id {
            visitor(root_id)?;
            let root = crate::history_payload::RoutingRoot::decode(
                &self.get_materialized_shared(root_id)?,
            )?;
            for id in root.page_ids() {
                visitor(id)?;
            }
        }
        Ok(())
    }

    /// Called only after CONTROL owns the indexed history copies. In-flight
    /// pack plans keep their Arc buffers; their optional publication may still
    /// complete, but no data is lost when these RAM copies disappear.
    pub(crate) fn release_history_carried_payloads(
        &self,
        ids: &BTreeSet<BlockId>,
    ) -> io::Result<()> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| io::Error::other("pending block set poisoned"))?;
        for id in ids {
            pending.remove(*id);
        }
        self.sync_pending_count(&pending);
        Ok(())
    }

    fn get_from_history(&self, id: BlockId) -> io::Result<Option<Vec<u8>>> {
        self.get_from_history_with_lookup(id, HistoryRead::Uncached)
    }

    fn get_from_history_with_lookup(
        &self,
        id: BlockId,
        read: HistoryRead<'_>,
    ) -> io::Result<Option<Vec<u8>>> {
        #[cfg(test)]
        HISTORY_LOOKUP_CALLS.with(|count| count.set(count.get() + 1));
        let _resolve = crate::fsync_stats::StageTimer::diagnostic(
            crate::fsync_stats::STAGE_BLOCK_HISTORY_RESOLVE,
        );
        let catalog = self
            .history_payloads
            .read()
            .map_err(|_| io::Error::other("history payload catalog lock poisoned"))?
            .clone();
        let Some(catalog) = catalog else {
            return Ok(None);
        };
        let mut found = None;
        let mut copy_error = None;
        let mut visit = |location: crate::history_payload::PayloadLocation| match self
            .read_history_location_for(id, location, read)
        {
            Ok(payload) => {
                found = Some(payload);
                Ok(true)
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                copy_error = Some(error);
                Ok(false)
            }
            Err(error) => Err(error),
        };
        let prepared = match read {
            HistoryRead::Recovery(lookup) => lookup.history.as_ref(),
            _ => None,
        }
        .filter(|(captured, _)| Arc::ptr_eq(captured, &catalog));
        match prepared.and_then(|(_, prepared)| prepared.visit_locations(id, &mut visit)) {
            Some(result) => result?,
            None => catalog.visit_locations(self, id, &mut visit)?,
        }
        if found.is_some() {
            return Ok(found);
        }
        if let Some(error) = copy_error {
            return Err(error);
        }
        Ok(None)
    }

    fn open_history_source(
        &self,
        source: BlockId,
        source_bytes: u32,
    ) -> io::Result<Arc<HistorySourceHandle>> {
        {
            let mut cache = self
                .history_source_handles
                .lock()
                .map_err(|_| io::Error::other("history source cache lock poisoned"))?;
            cache.trim(self.history_source_handle_limit.load(Ordering::Relaxed));
            if let Some(handle) = cache.get(source) {
                if handle.source_bytes != source_bytes {
                    return Err(invalid_data("history payload source size witness mismatch"));
                }
                return Ok(handle);
            }
        }
        // Opening and framing I/O never hold the cache mutex. Racing opens may
        // share the winner's verified handle; unused descriptors drop here.
        let primary_path = self.path(source);
        let (file, source_path) =
            match crate::vfs::SharedReadFile::open(self.vfs.as_ref(), &primary_path) {
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        && self.shard_overflowed(source.0[0]) =>
                {
                    let overflow_path = self.overflow_path(source);
                    (
                        crate::vfs::SharedReadFile::open(self.vfs.as_ref(), &overflow_path)?,
                        overflow_path,
                    )
                }
                opened => (opened?, primary_path),
            };
        let file_len = file.len()?;
        if !(MIN_BLOCK_FILE_BYTES..=MAX_BLOCK_FILE_BYTES).contains(&file_len) {
            return Err(invalid_data("history payload source size mismatch"));
        }
        let mut header = [0_u8; HEADER_BYTES];
        read_history_source_at(&file, 0, &mut header)?;
        if &header[..8] != MAGIC {
            return Err(invalid_data("history payload source witness mismatch"));
        }
        let version_bytes: [u8; 4] = header[8..12]
            .try_into()
            .map_err(|_| invalid_data("history payload source version truncated"))?;
        let version = u32::from_le_bytes(version_bytes);
        let supported = supported_block_version();
        if version > supported {
            let authority = self.root.parent().unwrap_or(&self.root).to_path_buf();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                UnsupportedBlockFormat::loose_block(authority, source_path, version, supported),
            ));
        }
        let header_len_bytes: [u8; 4] = header[12..16]
            .try_into()
            .map_err(|_| invalid_data("history payload source length truncated"))?;
        if u32::from_le_bytes(header_len_bytes) != source_bytes {
            return Err(invalid_data("history payload source witness mismatch"));
        }
        let mut source_id = [0_u8; 32];
        read_history_source_at(&file, file_len - 32, &mut source_id)?;
        if source_id != source.0 {
            return Err(invalid_data("history payload source witness mismatch"));
        }
        let encoding = match version {
            FORMAT_VERSION => {
                let expected = HEADER_BYTES as u64 + u64::from(source_bytes) + FOOTER_BYTES as u64;
                if file_len != expected {
                    return Err(invalid_data("history payload source size mismatch"));
                }
                HistorySourceEncoding::Raw
            }
            COMPRESSED_BLOCK_VERSION => {
                let expected_chunks = (source_bytes as usize).div_ceil(V2_CHUNK_BYTES);
                if expected_chunks == 0 {
                    return Err(invalid_data("history payload source witness mismatch"));
                }
                let table_bytes = expected_chunks * 4;
                let min_v2 = (V2_HEADER_BYTES + table_bytes + FOOTER_BYTES) as u64;
                if file_len <= min_v2 {
                    return Err(invalid_data("history payload source size mismatch"));
                }
                let mut count_bytes = [0_u8; 4];
                read_history_source_at(&file, HEADER_BYTES as u64, &mut count_bytes)?;
                let chunk_count = u32::from_le_bytes(count_bytes) as usize;
                if chunk_count != expected_chunks {
                    return Err(invalid_data("history payload source witness mismatch"));
                }
                let compressed_bytes = (file_len - min_v2) as usize;
                let table_offset = V2_HEADER_BYTES as u64 + compressed_bytes as u64;
                let mut raw_table = vec![0_u8; table_bytes];
                read_history_source_at(&file, table_offset, &mut raw_table)?;
                let chunk_ends = parse_v2_seek_table(&raw_table, compressed_bytes)?;
                HistorySourceEncoding::ChunkedZstd { chunk_ends }
            }
            _ => return Err(invalid_data("history payload source witness mismatch")),
        };
        let handle = Arc::new(HistorySourceHandle {
            file,
            source_bytes,
            encoding,
        });
        let mut cache = self
            .history_source_handles
            .lock()
            .map_err(|_| io::Error::other("history source cache lock poisoned"))?;
        let maximum = self.history_source_handle_limit.load(Ordering::Relaxed);
        if maximum != 0 {
            if let Some(existing) = cache.get(source) {
                if existing.source_bytes != source_bytes {
                    return Err(invalid_data("history payload source size witness mismatch"));
                }
                return Ok(existing);
            }
            cache.clock = cache.clock.saturating_add(1);
            let age = cache.clock;
            cache.entries.insert(source, (Arc::clone(&handle), age));
            cache.trim(maximum);
        }
        Ok(handle)
    }

    fn invalidate_history_source(&self, source: BlockId, source_bytes: u32) -> io::Result<()> {
        self.history_source_handles
            .lock()
            .map_err(|_| io::Error::other("history source cache lock poisoned"))?
            .entries
            .remove(&source);
        if let Ok(mut cache) = self.cache.write() {
            for index in 0..(source_bytes as usize).div_ceil(V2_CHUNK_BYTES) {
                cache.remove_key(BlockCacheKey::HistoryChunk {
                    source,
                    source_bytes,
                    index: index as u32,
                });
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn read_history_location(
        &self,
        id: BlockId,
        location: crate::history_payload::PayloadLocation,
    ) -> io::Result<Vec<u8>> {
        self.read_history_location_for(id, location, HistoryRead::Point)
    }

    fn read_history_location_for(
        &self,
        id: BlockId,
        location: crate::history_payload::PayloadLocation,
        read: HistoryRead<'_>,
    ) -> io::Result<Vec<u8>> {
        if location
            .offset
            .checked_add(location.length)
            .is_none_or(|end| end > location.source_bytes)
        {
            return Err(invalid_data("history payload location exceeds its source"));
        }
        // Give BLAKE3 the whole domain-separated input in one call. Sending
        // the short domain first forces a scalar first chunk for every page.
        let prefix = BlockId::DOMAIN.len();
        let mut input = vec![0; prefix + location.length as usize];
        let (domain, payload) = input.split_at_mut(prefix);
        domain.copy_from_slice(BlockId::DOMAIN);
        let opened = {
            let _open = crate::fsync_stats::StageTimer::diagnostic(
                crate::fsync_stats::STAGE_BLOCK_HISTORY_SOURCE_OPEN,
            );
            self.open_history_source(location.source, location.source_bytes)
        };
        let frame = match opened {
            Ok(handle) => {
                let result = handle.read_payload_slice(
                    location.source,
                    location.offset,
                    payload,
                    matches!(read, HistoryRead::Point | HistoryRead::Scan(_))
                        .then_some(&self.cache),
                    matches!(read, HistoryRead::Scan(_)),
                );
                if let Err(error) = result {
                    self.invalidate_history_source(location.source, location.source_bytes)?;
                    return Err(if error.kind() == io::ErrorKind::UnexpectedEof {
                        invalid_data("history payload source was truncated")
                    } else {
                        error
                    });
                }
                result?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let source = self.get_materialized_shared(location.source)?;
                if source.len() != location.source_bytes as usize {
                    return Err(invalid_data("packed history source size mismatch"));
                }
                payload.copy_from_slice(
                    &source[location.offset as usize..(location.offset + location.length) as usize],
                );
                None
            }
            Err(error) => return Err(error),
        };
        if let Some(payload) = verified_history_payload(id, input) {
            if let (HistoryRead::Scan(batch), Some(frame)) = (read, frame) {
                batch.admit_siblings(id, frame, &self.cache);
            }
            Ok(payload)
        } else {
            self.invalidate_history_source(location.source, location.source_bytes)?;
            Err(invalid_data("history payload content hash mismatch"))
        }
    }

    pub fn get(&self, id: BlockId) -> io::Result<Vec<u8>> {
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_BLOCK_GET);
        // Staged payloads are the freshest copy of a not-yet-materialized
        // block; content addressing pins them to the same identifier the
        // durable paths below would resolve.
        let pending_hit = {
            let _pending =
                crate::fsync_stats::StageTimer::diagnostic(crate::fsync_stats::STAGE_GET_PENDING);
            self.pending_payload(id)?
        };
        if let Some(payload) = pending_hit {
            return Ok((*payload).clone());
        }
        let cache_hit = {
            let _cache =
                crate::fsync_stats::StageTimer::diagnostic(crate::fsync_stats::STAGE_GET_CACHE);
            let cache = self
                .cache
                .read()
                .map_err(|_| io::Error::other("block cache lock was poisoned"))?;
            cache.get(id)
        };
        if let Some(payload) = cache_hit {
            return Ok((*payload).clone());
        }
        let payload = self.get_uncached_recorded(id, HistoryRead::Point)?;
        self.cache
            .write()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .insert(id, &payload);
        Ok(payload)
    }

    /// Verified read for one pass over the store (online GC marks, backup
    /// copies and segment rewrites). Staged and already-cached payloads are
    /// reused, but a cache hit does not refresh recency and a disk read is
    /// never admitted: one pass over more blocks than the cache holds would
    /// otherwise evict the whole foreground working set. Verification is
    /// identical to `get`.
    pub(crate) fn get_traversal(&self, id: BlockId) -> io::Result<Vec<u8>> {
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_BLOCK_GET);
        if let Some(payload) = self.pending_payload(id)? {
            return Ok((*payload).clone());
        }
        let cached = self
            .cache
            .read()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .peek_shared(id);
        if let Some(payload) = cached {
            return Ok((*payload).clone());
        }
        self.get_uncached_recorded(id, HistoryRead::Uncached)
    }

    #[cfg(test)]
    pub(crate) fn cache_contains_for_test(&self, id: BlockId) -> bool {
        self.cache.read().unwrap().peek_shared(id).is_some()
    }

    /// The pages of the installed history routing.
    #[cfg(test)]
    pub(crate) fn history_routing_page_ids_for_test(&self) -> Vec<BlockId> {
        self.history_payloads
            .read()
            .unwrap()
            .as_ref()
            .map_or_else(Vec::new, |catalog| catalog.root.page_ids().collect())
    }

    /// See [`TraversalReader`]. `check` runs before each catalogued segment
    /// index is streamed and between table sort steps; its error aborts.
    /// A stale published table is first derived to the installed catalog (one
    /// pass over the table instead of every index), and a current one is
    /// reused; otherwise the reader builds one and publishes it for
    /// foreground reads.
    pub(crate) fn traversal_reader(
        &self,
        check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<TraversalReader<'_>> {
        let store = match self.payload_segments.as_ref() {
            Some(store) if !catalog_locations_disabled() => store,
            _ => return Ok(TraversalReader::new(self, None)),
        };
        // A failed derivation leaves the build below to answer.
        let _ = self.advance_catalog_locations();
        if let Some(table) = self.current_catalog_locations() {
            if table.unindexed_segments() == 0 {
                return Ok(TraversalReader::new(self, Some((store, table))));
            }
        }
        let table = self.build_and_publish_catalog_locations(store, check, "traversal")?;
        Ok(TraversalReader::new(
            self,
            table.map(|table| (store, table)),
        ))
    }

    /// Builds and publishes the store's first catalog location table, unless
    /// one was already published; returns whether it built one. The online GC
    /// driver calls this off the authority mutex whenever an epoch is due, so
    /// the first table never waits for an epoch's capture, which defers while
    /// foreground holds contend for the mutex (docs/TOFUDB_BLOCK_READ_PATH.md,
    /// "Published catalog location table"). Later tables are derived.
    pub(crate) fn publish_first_catalog_locations(
        &self,
        check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<bool> {
        let Some(store) = self.payload_segments.as_ref() else {
            return Ok(false);
        };
        if catalog_locations_disabled()
            || self
                .catalog_locations
                .read()
                .map_err(|_| io::Error::other("catalog location lock was poisoned"))?
                .is_some()
        {
            return Ok(false);
        }
        Ok(self
            .build_and_publish_catalog_locations(store, check, "first")?
            .is_some())
    }

    /// Builds the location table of the installed catalog from every segment
    /// index and publishes it; `None` without a nonempty catalog.
    fn build_and_publish_catalog_locations(
        &self,
        store: &PayloadSegmentStore,
        check: impl FnMut() -> io::Result<()>,
        source: &str,
    ) -> io::Result<Option<Arc<CatalogLocationTable>>> {
        let (catalog, publication) = self.payload_catalog_snapshot()?;
        let Some(catalog) = catalog.filter(|catalog| !catalog.segments.is_empty()) else {
            return Ok(None);
        };
        let started = std::time::Instant::now();
        let table = Arc::new(store.build_location_table(&catalog.segments, check)?);
        self.publish_catalog_locations(publication, &table, source, started);
        Ok(Some(table))
    }

    #[cfg(test)]
    pub(crate) fn history_payload_catalog_for_test(
        &self,
    ) -> Option<Arc<crate::history_payload::Catalog>> {
        self.history_payloads.read().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) fn published_catalog_locations_for_test(
        &self,
    ) -> Option<(u64, Arc<CatalogLocationTable>)> {
        self.catalog_locations
            .read()
            .unwrap()
            .as_ref()
            .map(|published| (published.publication, Arc::clone(&published.table)))
    }

    #[cfg(test)]
    pub(crate) fn installed_catalog_publication_for_test(&self) -> u64 {
        self.installed_payload_catalog_publication
            .load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn payload_routing_resident_bytes_for_test(&self) -> usize {
        self.payload_routing
            .read()
            .map(|routing| routing.resident_bytes())
            .unwrap_or(0)
    }

    /// (built, negative answers cover the installed catalog).
    #[cfg(test)]
    pub(crate) fn packed_filter_state_for_test(&self) -> (bool, bool) {
        let filter = self.packed_filter.read().unwrap();
        (
            filter.built,
            filter.built && self.filter_covers_installed_catalog(&filter),
        )
    }

    #[cfg(test)]
    pub(crate) fn packed_filter_covers_segment_for_test(
        &self,
        reference: &PayloadSegmentReference,
    ) -> bool {
        self.packed_filter.read().unwrap().covers_segment(reference)
    }

    #[cfg(test)]
    pub(crate) fn before_next_install_swap_for_test(
        &self,
        hook: impl FnOnce(&BlockStore) + Send + 'static,
    ) {
        *self.install_swap_hook.lock().unwrap() = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn published_catalog_answer_for_test(&self, id: BlockId) -> &'static str {
        match self.locate_in_published_catalog(id) {
            PublishedCatalogAnswer::Held(_) => "held",
            PublishedCatalogAnswer::Absent(_) => "absent",
            PublishedCatalogAnswer::Unknown => "unknown",
        }
    }

    /// The published location table if it describes the installed catalog.
    /// The table is an optimization: a poisoned lock only means no table.
    fn current_catalog_locations(&self) -> Option<Arc<CatalogLocationTable>> {
        let published = self.catalog_locations.read().ok()?.clone()?;
        let installed = self
            .installed_payload_catalog_publication
            .load(Ordering::Acquire);
        (published.publication == installed).then_some(published.table)
    }

    /// Publishes `table`, built or derived for catalog `publication`, unless
    /// the published table already describes the installed catalog and this
    /// one does not. Publication numbers order installs only per publisher,
    /// so currency, not recency, decides. A poisoned lock publishes nothing.
    fn publish_catalog_locations(
        &self,
        publication: u64,
        table: &Arc<CatalogLocationTable>,
        source: &str,
        started: std::time::Instant,
    ) {
        if publication == 0 {
            return;
        }
        let Ok(mut published) = self.catalog_locations.write() else {
            return;
        };
        let installed = self
            .installed_payload_catalog_publication
            .load(Ordering::Acquire);
        if publication != installed
            && published
                .as_ref()
                .is_some_and(|current| current.publication == installed)
        {
            return;
        }
        let replaced = published.replace(PublishedCatalogLocations {
            publication,
            table: Arc::clone(table),
            live_publication: publication,
            live_segments: vec![true; table.segments().len()].into(),
        });
        drop(published);
        // Drop the replaced location table immediately outside the catalog
        // lock and return freed arena pages to the OS instead of leaving a
        // superseded table parked in RAM.
        let had_replaced = replaced.is_some();
        drop(replaced);
        if had_replaced {
            crate::reclaim_allocator_memory();
        }
        if publication != installed {
            self.notify_catalog_location_wake();
        }
        crate::engine_log::info(
            "catalog_locations",
            &format!(
                "step=published source={source} publication={publication} installed={installed} \
             located_blocks={} unindexed_segments={} resident_bytes={} elapsed_ms={}",
                table.located_blocks(),
                table.unindexed_segments(),
                table.resident_bytes(),
                started.elapsed().as_millis(),
            ),
        );
    }

    /// Whether the published table is a catalog behind, so that
    /// `advance_catalog_locations` has a derivation to do.
    pub(crate) fn catalog_location_derivation_due(&self) -> bool {
        let installed = self
            .installed_payload_catalog_publication
            .load(Ordering::Acquire);
        self.payload_segments.is_some()
            && installed != 0
            && self.catalog_locations.read().ok().is_some_and(|published| {
                published
                    .as_ref()
                    .is_some_and(|published| published.publication != installed)
            })
    }

    /// Derives the published location table of the installed catalog from
    /// the table of an earlier publication: one sequential pass over the old
    /// table plus the indexes of segments it does not hold. The maintenance
    /// worker calls this off the authority mutex; returns whether it derived.
    /// Without a published table there is nothing to derive from; the first
    /// whole-store pass publishes the table it builds (`traversal_reader`).
    pub(crate) fn advance_catalog_locations(&self) -> io::Result<bool> {
        let Some(store) = self.payload_segments.as_ref() else {
            return Ok(false);
        };
        let published = self
            .catalog_locations
            .read()
            .map_err(|_| io::Error::other("catalog location lock was poisoned"))?
            .clone();
        let Some(PublishedCatalogLocations {
            publication,
            table: previous,
            ..
        }) = published
        else {
            return Ok(false);
        };
        let installed = self
            .installed_payload_catalog_publication
            .load(Ordering::Acquire);
        if installed == 0 || installed == publication {
            return Ok(false);
        }
        let (manifest, captured) = self.payload_catalog_snapshot()?;
        if captured == 0 {
            return Ok(false);
        }
        let started = std::time::Instant::now();
        let _timer =
            crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_CATALOG_LOCATION_DERIVE);
        let catalog = manifest
            .as_ref()
            .map_or(&[][..], |manifest| manifest.segments.as_slice());
        let derived = Arc::new(store.derive_location_table(&previous, catalog, None)?);
        drop(previous);
        self.publish_catalog_locations(captured, &derived, "derive", started);
        Ok(true)
    }

    /// Resolves `id` through the published table. A located payload passes
    /// CRC32C and its content hash.
    fn locate_in_published_catalog(&self, id: BlockId) -> PublishedCatalogAnswer<Vec<u8>> {
        self.resolve_in_published_catalog(id, |store, reference, position| {
            store.read_located(reference, position, id)
        })
    }

    /// One block lookup through the published table. `probe` answers one
    /// candidate: `Ok(Some)` when it holds the block, `Ok(None)` when its
    /// position names another block, and an error is no verdict. Any
    /// published table may locate a block, through the segments the installed
    /// catalog still names (`live_segments`); `Absent` needs the table of the
    /// installed publication, every catalogued segment indexed, every
    /// candidate answered and no install during the lookup. Anything else
    /// leaves the verdict to the exact catalog path.
    fn resolve_in_published_catalog<T>(
        &self,
        id: BlockId,
        mut probe: impl FnMut(
            &PayloadSegmentStore,
            &PayloadSegmentReference,
            u32,
        ) -> io::Result<Option<T>>,
    ) -> PublishedCatalogAnswer<T> {
        use crate::fsync_stats::{
            note_stage_elapsed, STAGE_CATALOG_LOCATION_ABSENT, STAGE_CATALOG_LOCATION_HIT,
            STAGE_CATALOG_LOCATION_UNKNOWN,
        };
        let Some(store) = self.payload_segments.as_ref() else {
            return PublishedCatalogAnswer::Unknown;
        };
        if catalog_locations_disabled() {
            return PublishedCatalogAnswer::Unknown;
        }
        let started = std::time::Instant::now();
        let unknown = || {
            note_stage_elapsed(
                STAGE_CATALOG_LOCATION_UNKNOWN,
                started.elapsed().as_nanos() as u64,
            );
            PublishedCatalogAnswer::Unknown
        };
        let installed = || {
            self.installed_payload_catalog_publication
                .load(Ordering::Acquire)
        };
        let Some(published) = self
            .catalog_locations
            .read()
            .ok()
            .and_then(|published| published.clone())
        else {
            return unknown();
        };
        let current = published.publication == installed();
        if !current && published.live_publication != installed() {
            return unknown();
        }
        let mut undecided = !current || published.table.unindexed_segments() > 0;
        for (ordinal, reference, position) in published.table.candidates(id) {
            if !current && !published.live_segments[ordinal] {
                continue;
            }
            match probe(store, reference, position) {
                Ok(Some(held)) => {
                    note_stage_elapsed(
                        STAGE_CATALOG_LOCATION_HIT,
                        started.elapsed().as_nanos() as u64,
                    );
                    return PublishedCatalogAnswer::Held(held);
                }
                Ok(None) => {}
                Err(_) => undecided = true,
            }
        }
        if undecided || published.publication != installed() {
            return unknown();
        }
        note_stage_elapsed(
            STAGE_CATALOG_LOCATION_ABSENT,
            started.elapsed().as_nanos() as u64,
        );
        PublishedCatalogAnswer::Absent(published.publication)
    }

    fn get_uncached_recorded(&self, id: BlockId, read: HistoryRead<'_>) -> io::Result<Vec<u8>> {
        let uncached_probe = std::time::Instant::now();
        let uncached = self.get_uncached(id, read);
        let uncached_nanos = uncached_probe.elapsed().as_nanos() as u64;
        match &uncached {
            Ok(_) => crate::fsync_stats::note_stage_elapsed(
                crate::fsync_stats::STAGE_GET_UNCACHED_OK,
                uncached_nanos,
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                crate::fsync_stats::note_stage_elapsed(
                    crate::fsync_stats::STAGE_GET_UNCACHED_MISS,
                    uncached_nanos,
                )
            }
            Err(_) => {}
        }
        uncached
    }

    /// Resolves a block that is neither staged nor cached. The packed
    /// union filter is consulted first: a filter miss proves (no false
    /// negatives) the block is not segment-resident, so the O(segments)
    /// manifest scan is skipped and only the loose path is probed. A
    /// filter hit falls through to the manifest scan; a scan that
    /// yields no payload (bloom false positive) falls back to the loose
    /// probe as well. Content addressing makes the segment and loose
    /// copies interchangeable — both paths verify the payload hash on
    /// read.
    fn has_published_catalog_locations(&self) -> bool {
        !catalog_locations_disabled()
            && self
                .catalog_locations
                .read()
                .ok()
                .is_some_and(|published| published.is_some())
    }

    fn try_read_loose_block(&self, id: BlockId) -> io::Result<Option<Vec<u8>>> {
        match self.loose_metadata(id)? {
            Some((path, FileKind::File)) => match self.read_loose_block(id, &path) {
                Ok(payload) => Ok(Some(payload)),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::NotFound
                    ) =>
                {
                    Ok(None)
                }
                Err(error) => Err(error),
            },
            Some((_, FileKind::Directory)) => Ok(None), // The packed copy may still be valid.
            None => Ok(None),
        }
    }

    /// Reads `id` strictly via bounded O(1)/indexed copies (pending, cache,
    /// published `CatalogLocationTable`, read hint, loose file, or history
    /// only when `CatalogLocationTable` is already resident), returning
    /// `NotFound` rather than scanning unindexed payload segments. Used on
    /// shutdown to trace boot-critical B+Tree paths for hint seeding.
    pub(crate) fn get_without_catalog_scan(&self, id: BlockId) -> io::Result<Arc<Vec<u8>>> {
        if let Some(payload) = self.pending_payload(id)? {
            return Ok(payload);
        }
        if let Some(payload) = self
            .cache
            .read()
            .ok()
            .and_then(|cache| cache.peek_shared(id))
        {
            return Ok(payload);
        }
        if let PublishedCatalogAnswer::Held(payload) = self.locate_in_published_catalog(id) {
            return Ok(Arc::new(payload));
        }
        if let Some(payload) = self.get_from_read_hint(id) {
            return Ok(Arc::new(payload));
        }
        if let Some(payload) = self.try_read_loose_block(id)? {
            return Ok(Arc::new(payload));
        }
        if self.has_published_catalog_locations() {
            if let Some(payload) = self.get_from_history_with_lookup(id, HistoryRead::Uncached)? {
                return Ok(Arc::new(payload));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "content block {} is not located without catalog scan",
                id.to_hex()
            ),
        ))
    }

    fn get_uncached(&self, id: BlockId, read: HistoryRead<'_>) -> io::Result<Vec<u8>> {
        let mut hint_checked = false;
        let mut cold_loose_checked = false;
        if matches!(read, HistoryRead::Point | HistoryRead::Scan(_))
            && !self.has_published_catalog_locations()
        {
            let has_history = self
                .history_payloads
                .read()
                .ok()
                .is_some_and(|catalog| catalog.is_some());
            if has_history {
                // Before the published catalog location table is built, probing
                // a verified read hint (and, while the packed filter is unbuilt,
                // a verified loose copy) avoids loading multi-MiB cold history
                // routing pages for blocks already located locally. Every copy
                // is immutable and verified against `id`.
                hint_checked = true;
                if let Some(payload) = self.get_from_read_hint(id) {
                    return Ok(payload);
                }
                let filter_built = self
                    .packed_filter
                    .read()
                    .map_err(|_| io::Error::other("packed block filter lock was poisoned"))?
                    .built;
                if !filter_built {
                    match self.try_read_loose_block(id) {
                        Ok(Some(payload)) => return Ok(payload),
                        Ok(None) => cold_loose_checked = true,
                        // Defer non-missing/non-corrupt loose errors so a
                        // readable history copy still answers and
                        // `get_uncached_materialized_inner` reports them only
                        // if no copy succeeds.
                        Err(_) => {}
                    }
                }
            }
        }
        match self.get_from_history_with_lookup(id, read) {
            Ok(Some(payload)) => return Ok(payload),
            Ok(None) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                return self
                    .get_uncached_materialized_inner(id, hint_checked, cold_loose_checked)
                    .or(Err(error));
            }
            Err(error) => return Err(error),
        }
        self.get_uncached_materialized_inner(id, hint_checked, cold_loose_checked)
    }

    fn get_uncached_materialized(&self, id: BlockId) -> io::Result<Vec<u8>> {
        self.get_uncached_materialized_inner(id, false, false)
    }

    fn get_uncached_materialized_inner(
        &self,
        id: BlockId,
        hint_checked: bool,
        cold_loose_checked: bool,
    ) -> io::Result<Vec<u8>> {
        let _resolve = crate::fsync_stats::StageTimer::diagnostic(
            crate::fsync_stats::STAGE_BLOCK_MATERIALIZED_RESOLVE,
        );
        match self.locate_in_published_catalog(id) {
            PublishedCatalogAnswer::Held(payload) => return Ok(payload),
            PublishedCatalogAnswer::Absent(publication) => {
                return self.get_loose_after_catalog(id, Some(publication));
            }
            PublishedCatalogAnswer::Unknown => {}
        }
        if !hint_checked {
            if let Some(payload) = self.get_from_read_hint(id) {
                return Ok(payload);
            }
        }
        // A clean open has not traversed the packed catalog. Recent roots and
        // checkpoint manifests are usually loose; resolve them directly before
        // considering a segment scan. A corrupt loose duplicate still falls
        // through to the existing verified packed-copy path.
        if !cold_loose_checked {
            let filter_built = self
                .packed_filter
                .read()
                .map_err(|_| io::Error::other("packed block filter lock was poisoned"))?
                .built;
            if !filter_built {
                if let Some(payload) = self.try_read_loose_block(id)? {
                    return Ok(payload);
                }
            }
        }
        let excluded_at = self.packed_filter_excludes(id)?;
        let candidates = if excluded_at.is_none() {
            self.payload_segment_candidates(id)?
        } else {
            Vec::new()
        };
        if !candidates.is_empty() {
            // The snapshot may name a segment a concurrent publication just
            // retired; probing it must converge like every other catalog
            // read, not surface the transient race as durable corruption.
            if let Some(payload) = self.get_from_snapshot_candidates(id, &candidates)? {
                return Ok(payload);
            }
        }
        self.get_loose_after_catalog(id, excluded_at)
    }

    /// The loose copy of a block the packed path did not resolve, given the
    /// publication whose catalog the packed filter proved the block absent
    /// from (`excluded_at`), if it did. Online-GC holds unlink loose copies
    /// of catalogued blocks (a published compaction's copies, and any copy
    /// whose segment the installed catalog names), and this reader holds no
    /// lock, so a copy can vanish before the stat or between the stat and
    /// the open. Either loose miss consults the installed catalog once more,
    /// unless the filter excluded the block under the publication that is
    /// still installed: then no catalogued segment holds it, so the miss is
    /// final. That proof keeps cold misses off the catalog.
    fn get_loose_after_catalog(
        &self,
        id: BlockId,
        excluded_at: Option<u64>,
    ) -> io::Result<Vec<u8>> {
        let missing = || {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("content block {} is missing", id.to_hex()),
            )
        };
        match self.loose_metadata(id)? {
            Some((path, FileKind::File)) => match self.read_loose_block(id, &path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                read => return read,
            },
            Some((_, FileKind::Directory)) => {
                return Err(invalid_data("block is not a regular file"))
            }
            None => {}
        }
        let catalogued = match excluded_at {
            Some(publication) => {
                publication
                    != self
                        .installed_payload_catalog_publication
                        .load(Ordering::Acquire)
                    && self.packed_filter_may_contain(id)?
            }
            None => true,
        };
        if catalogued {
            self.get_from_payload_segments(id)?.ok_or_else(missing)
        } else {
            Err(missing())
        }
    }

    /// Strict packed-membership probe for dedupe: an *unbuilt* filter means
    /// "no catalog installed yet", which proves nothing about this id — the
    /// conservative full-scan fallback in `packed_filter_may_contain` would
    /// otherwise misreport it as packed and block all staging forever. A
    /// built-filter hit stays advisory: `probe_dedupe` must still resolve
    /// the payload bytes before claiming membership, because bloom hits
    /// carry false positives.
    fn packed_filter_definitely_contains(&self, id: BlockId) -> io::Result<bool> {
        let filter = self
            .packed_filter
            .read()
            .map_err(|_| io::Error::other("packed block filter lock was poisoned"))?;
        Ok(filter.built
            && (filter.may_contain(id) || !self.filter_covers_installed_catalog(&filter)))
    }

    /// Dedupe membership probe behind the write path. The union filter is
    /// only a negative oracle: a hit selects candidate segments whose
    /// validated indexes must actually yield the payload. Every candidate
    /// is scanned (no truncation window) so a true hit beyond any hot
    /// prefix still resolves as `Present`; a hit no candidate confirms is
    /// a bloom false positive and degrades to `Missing`, which restages —
    /// existence is claimed only on bytes, never on the filter alone.
    fn probe_packed_dedupe(&self, id: BlockId) -> io::Result<DedupeProbe> {
        // Complete new Blob bytes already supply their exact WAL recovery
        // witness. Cold history dedup is optional: keep verified warm/packed
        // reuse and carry a complete copy when history is not resident.
        let filter_hit = self.packed_filter_definitely_contains(id)?;
        // Writers probe under the authority mutex: a filter hit is resolved
        // through the published table before any hint or catalog walk.
        if filter_hit {
            match self.locate_in_published_catalog(id) {
                PublishedCatalogAnswer::Held(payload) => return Ok(DedupeProbe::Present(payload)),
                PublishedCatalogAnswer::Absent(_) => return Ok(DedupeProbe::Missing),
                PublishedCatalogAnswer::Unknown => {}
            }
        }
        if let Some(payload) = self.get_from_read_hint(id) {
            return Ok(DedupeProbe::Present(payload));
        }
        let candidates = if filter_hit {
            self.payload_segment_candidates(id)?
        } else {
            Vec::new()
        };
        if !candidates.is_empty() {
            // Same publication race as `get_uncached`: a retired candidate
            // must never turn one dedupe probe into durable corruption.
            if let Some(payload) = self.get_from_snapshot_candidates(id, &candidates)? {
                return Ok(DedupeProbe::Present(payload));
            }
        }
        Ok(DedupeProbe::Missing)
    }

    fn probe_dedupe(&self, id: BlockId) -> io::Result<DedupeProbe> {
        // Generic block publication retains its original source-validation
        // reads and errors; only complete-payload optional Blob dedup omits it.
        if let Some(payload) = self.get_from_history(id)? {
            return Ok(DedupeProbe::Present(payload));
        }
        if let present @ DedupeProbe::Present(_) = self.probe_packed_dedupe(id)? {
            return Ok(present);
        }
        match self.loose_metadata(id)? {
            Some((path, FileKind::File)) => {
                self.read_loose_block(id, &path).map(DedupeProbe::Present)
            }
            Some((_, FileKind::Directory)) => Err(invalid_data("block is not a regular file")),
            None => Ok(DedupeProbe::Missing),
        }
    }

    /// Overrides the payload cache byte budget. Capacity zero disables
    /// caching entirely; embedders with tighter memory budgets lower this
    /// before serving traffic.
    /// Evict a single block from the raw payload cache (used after a decoded
    /// entity B+Tree page is admitted to `DecodedPageCache` so hot pages are
    /// not double-cached in both raw and decoded form).
    pub(crate) fn evict_cached_block(&self, id: BlockId) {
        if let Ok(mut cache) = self.cache.write() {
            cache.remove(id);
            cache.note_decoded_entity_page(id);
        }
    }

    /// Records boot-critical block IDs (such as authority roots and
    /// `trash_migration_check` descent pages) so `save_read_hints` resolves
    /// and writes them at the newest end of `payload-read-hints.cache`.
    pub(crate) fn note_boot_priority_blocks(&self, ids: &[BlockId]) {
        if ids.is_empty() {
            return;
        }
        if let Ok(mut cache) = self.cache.write() {
            cache.note_boot_priority_pages(ids);
        }
    }

    pub fn set_cache_capacity_bytes(&self, capacity_bytes: usize) -> io::Result<()> {
        self.cache
            .write()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .set_capacity_bytes(capacity_bytes);
        let maximum = capacity_bytes / MAX_BLOCK_BYTES;
        self.history_source_handle_limit
            .store(maximum, Ordering::Relaxed);
        self.history_source_handles
            .lock()
            .map_err(|_| io::Error::other("history source cache lock poisoned"))?
            .trim(maximum);
        Ok(())
    }

    /// Overrides the verified open-segment index cache byte budget from the
    /// probed launch budget. A store without a payload-segment directory yet
    /// accepts the value as a no-op; the budget is applied again on any later
    /// open that has one.
    pub fn set_segment_index_cache_bytes(&self, budget_bytes: usize) -> io::Result<()> {
        if let Some(store) = self.payload_segments.as_ref() {
            store.set_open_segment_cache_budget_bytes(budget_bytes)?;
            if let Ok(mut hints) = self.read_hints.write() {
                hints.resize_with_saved(
                    self.root.parent().expect("blocks have an authority parent"),
                    self.vfs.as_ref(),
                    store.routing_budget_bytes(),
                );
            }
            let manifest = self
                .payload_manifest
                .read()
                .map_err(|_| io::Error::other("payload manifest lock was poisoned"))?;
            if let Some(manifest) = manifest.as_ref() {
                let routing_budget = store.routing_budget_bytes();
                let mut routing = self
                    .payload_routing
                    .write()
                    .map_err(|_| io::Error::other("payload routing lock was poisoned"))?;
                // With `read_indexes = false`, no fallback segment can be
                // promoted; if every catalog segment is already accounted for
                // and the current routes fit inside the new budget, rebuilding
                // would allocate an identical duplicate table for nothing.
                if !routing.covers_manifest(manifest) || routing.routed_bytes() > routing_budget {
                    *routing = crate::payload_routing::PayloadRouting::build(
                        manifest,
                        Some(store),
                        &routing,
                        &Default::default(),
                        routing_budget,
                        false,
                    );
                }
            }
        }
        Ok(())
    }

    /// The staged or cached payload of `id`, without I/O; a cache hit counts
    /// as a use, as it does for an ordinary read.
    pub(crate) fn cached_payload(&self, id: BlockId) -> io::Result<Option<Arc<Vec<u8>>>> {
        if let Some(payload) = self.pending_payload(id)? {
            return Ok(Some(payload));
        }
        Ok(self
            .cache
            .read()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .get(id))
    }

    /// Where `id`'s payload bytes can be read again at an offset, in the order
    /// a materialized read resolves them: the segment entry the published
    /// catalog location table names, else the block's loose file. Nothing is
    /// read or verified here; whoever reads a range compares it with bytes it
    /// verified. `None` for a staged block and when neither answers.
    pub(crate) fn locate_for_range_reads(
        &self,
        id: BlockId,
    ) -> io::Result<Option<PayloadByteSource>> {
        if self.pending_payload(id)?.is_some() {
            return Ok(None);
        }
        let located = self.resolve_in_published_catalog(id, |store, reference, position| {
            Ok(store
                .located_payload_offset(reference, position, id)?
                .map(|payload_offset| PayloadByteSource::Segment {
                    segment_id: reference.segment_id,
                    payload_offset,
                }))
        });
        if let PublishedCatalogAnswer::Held(source) = located {
            return Ok(Some(source));
        }
        Ok(match self.loose_metadata(id)? {
            Some((path, FileKind::File)) => Some(PayloadByteSource::Loose(path)),
            _ => None,
        })
    }

    /// Fills `bytes` from offset `offset` of the payload `source` names. The
    /// bytes are not verified: the caller compares them with bytes it did.
    pub(crate) fn read_payload_range(
        &self,
        source: &PayloadByteSource,
        offset: u64,
        bytes: &mut [u8],
    ) -> io::Result<()> {
        match source {
            PayloadByteSource::Loose(path) => {
                crate::vfs::SharedReadFile::open(self.vfs.as_ref(), path)?
                    .read_exact_at(HEADER_BYTES as u64 + offset, bytes)
            }
            PayloadByteSource::Segment {
                segment_id,
                payload_offset,
            } => self.payload_segment_store()?.read_range(
                *segment_id,
                payload_offset + offset,
                bytes,
            ),
        }
    }

    fn read_loose_block(&self, id: BlockId, path: &Path) -> io::Result<Vec<u8>> {
        let _read =
            crate::fsync_stats::StageTimer::diagnostic(crate::fsync_stats::STAGE_BLOCK_LOOSE_READ);
        let maximum = HEADER_BYTES + MAX_BLOCK_BYTES + FOOTER_BYTES;
        let mut file = self.vfs.open(
            path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )?;
        let length = file.len()?;
        if length > maximum as u64 || length < MIN_BLOCK_FILE_BYTES {
            return Err(invalid_data("block has an invalid bounded size"));
        }
        let bytes = file.read_all_with_observed_length(maximum, length)?;
        // A short read after the observed length must be an integrity error,
        // never an out-of-bounds header access.
        if bytes.len() < HEADER_BYTES + FOOTER_BYTES {
            return Err(invalid_data("block has an invalid bounded size"));
        }
        if &bytes[..8] != MAGIC {
            return Err(invalid_data("block magic mismatch"));
        }
        let arr4 = |slice: &[u8]| -> io::Result<[u8; 4]> {
            slice
                .try_into()
                .map_err(|_| invalid_data("block header field truncated"))
        };
        let arr32 = |slice: &[u8]| -> io::Result<[u8; 32]> {
            slice
                .try_into()
                .map_err(|_| invalid_data("block footer hash truncated"))
        };
        let version = u32::from_le_bytes(arr4(&bytes[8..12])?);
        let supported = supported_block_version();
        if version > supported {
            let authority = self.root.parent().unwrap_or(&self.root).to_path_buf();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                UnsupportedBlockFormat::loose_block(
                    authority,
                    path.to_path_buf(),
                    version,
                    supported,
                ),
            ));
        }
        let payload_len = u32::from_le_bytes(arr4(&bytes[12..16])?) as usize;
        match version {
            FORMAT_VERSION => {
                if HEADER_BYTES + payload_len + FOOTER_BYTES != bytes.len() {
                    return Err(invalid_data("block version or length mismatch"));
                }
                let crc_offset = HEADER_BYTES + payload_len;
                let stored_crc = u32::from_le_bytes(arr4(&bytes[crc_offset..crc_offset + 4])?);
                let _verify = crate::fsync_stats::StageTimer::diagnostic(
                    crate::fsync_stats::STAGE_BLOCK_CONTENT_VERIFY,
                );
                if crc32c::crc32c(&bytes[..crc_offset]) != stored_crc {
                    return Err(invalid_data("block CRC32C mismatch"));
                }
                let stored_id = BlockId(arr32(&bytes[crc_offset + 4..])?);
                let payload = &bytes[HEADER_BYTES..crc_offset];
                if stored_id != id || BlockId::for_payload(payload) != id {
                    return Err(invalid_data("block content hash mismatch"));
                }
                Ok(payload.to_vec())
            }
            COMPRESSED_BLOCK_VERSION => {
                if payload_len == 0 || payload_len > MAX_BLOCK_BYTES {
                    return Err(invalid_data("block version or length mismatch"));
                }
                let expected_chunks = payload_len.div_ceil(V2_CHUNK_BYTES);
                let table_bytes = expected_chunks * 4;
                let min_v2 = V2_HEADER_BYTES + table_bytes + FOOTER_BYTES;
                if bytes.len() <= min_v2 {
                    return Err(invalid_data("block version or length mismatch"));
                }
                let chunk_count = u32::from_le_bytes(arr4(&bytes[16..20])?) as usize;
                if chunk_count != expected_chunks {
                    return Err(invalid_data("block version or length mismatch"));
                }
                let crc_offset = bytes.len() - FOOTER_BYTES;
                let stored_crc = u32::from_le_bytes(arr4(&bytes[crc_offset..crc_offset + 4])?);
                let _verify = crate::fsync_stats::StageTimer::diagnostic(
                    crate::fsync_stats::STAGE_BLOCK_CONTENT_VERIFY,
                );
                if crc32c::crc32c(&bytes[..crc_offset]) != stored_crc {
                    return Err(invalid_data("block CRC32C mismatch"));
                }
                let stored_id = BlockId(arr32(&bytes[crc_offset + 4..])?);
                if stored_id != id {
                    return Err(invalid_data("block content hash mismatch"));
                }
                let table_offset = crc_offset - table_bytes;
                let compressed_bytes = table_offset - V2_HEADER_BYTES;
                let chunk_ends =
                    parse_v2_seek_table(&bytes[table_offset..crc_offset], compressed_bytes)?;
                let comp_slice = &bytes[V2_HEADER_BYTES..table_offset];
                let mut payload = Vec::with_capacity(payload_len);
                let mut prev_end = 0usize;
                for (chunk_idx, &end) in chunk_ends.iter().enumerate() {
                    let end = end as usize;
                    let expected_chunk_len =
                        (payload_len - chunk_idx * V2_CHUNK_BYTES).min(V2_CHUNK_BYTES);
                    let chunk =
                        decompress_block_chunk(&comp_slice[prev_end..end], expected_chunk_len)?;
                    payload.extend_from_slice(&chunk);
                    prev_end = end;
                }
                if payload.len() != payload_len || BlockId::for_payload(&payload) != id {
                    return Err(invalid_data("block content hash mismatch"));
                }
                Ok(payload)
            }
            _ => Err(invalid_data("block version or length mismatch")),
        }
    }

    fn packed_filter_may_contain(&self, id: BlockId) -> io::Result<bool> {
        Ok(self.packed_filter_excludes(id)?.is_none())
    }

    /// The installed catalog publication whose segments the packed filter
    /// proves `id` absent from. `None` on a filter hit, for a filter that does
    /// not cover the installed catalog, and for an unbuilt one: the manifest
    /// was never installed (or its segments could not be indexed), so callers
    /// fall back to the conservative full scan.
    fn packed_filter_excludes(&self, id: BlockId) -> io::Result<Option<u64>> {
        let filter = self
            .packed_filter
            .read()
            .map_err(|_| io::Error::other("packed block filter lock was poisoned"))?;
        if !filter.built || filter.may_contain(id) || !self.filter_covers_installed_catalog(&filter)
        {
            return Ok(None);
        }
        Ok(Some(filter.covered_catalog_publication))
    }

    fn filter_covers_installed_catalog(&self, filter: &PackedBlockFilter) -> bool {
        let publication = self
            .installed_payload_catalog_publication
            .load(Ordering::Acquire);
        let complete = publication != 0 && filter.covered_catalog_publication == publication;
        if !complete {
            crate::fsync_stats::note_stage_elapsed(
                crate::fsync_stats::STAGE_PACK_FILTER_INCOMPLETE,
                0,
            );
        }
        complete
    }

    /// Records block IDs that just became segment-resident. An unbuilt filter
    /// skips them: whoever builds it reads every catalogued index. A saturated
    /// filter keeps answering exactly (a Bloom filter has no false negatives)
    /// with a growing false-positive rate until `build_packed_filter` replaces
    /// it off the authority mutex; rebuilding here would scan the whole
    /// catalog inside the caller's hold. A segment whose publish later fails
    /// is an orphan the manifest never references, so its IDs never needed
    /// filter bits.
    pub(crate) fn note_packed(&self, ids: &[BlockId]) -> io::Result<()> {
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PACK_FILTER);
        let mut guard = self
            .packed_filter
            .write()
            .map_err(|_| io::Error::other("packed block filter lock was poisoned"))?;
        if !guard.built {
            return Ok(());
        }
        for id in ids {
            guard.insert(*id);
        }
        Ok(())
    }

    /// Builds the packed filter off the authority mutex when it is due: never
    /// built in this process (a clean open installs its catalog without one,
    /// and no install scans a catalog it did not add, `cover_packed_filter`)
    /// or saturated. The online GC driver calls this beside the first catalog
    /// location table. Each catalogued segment's verified index is read once,
    /// as the first install of a process used to read it inside its hold;
    /// `check` runs before every read and before every comparison with the
    /// installed catalog, and its error abandons the build with nothing
    /// installed. Returns whether a filter was installed.
    ///
    /// Installation converges on the catalog installed by then. With the
    /// filter's write lock held, the build compares its coverage with that
    /// catalog; segments that publications added meanwhile are read outside
    /// every lock and the comparison repeats, so negative answers start only
    /// for an installed publication whose every segment the new bits cover.
    /// Until then lookups keep the exact routing and index probes. A segment
    /// whose index cannot be read stays uncovered (its publication keeps the
    /// exact probes; the next install retries it), and a rebuild drops the
    /// coverage of unpublished segments, which their install reads again.
    /// Nothing persists, so a crash or stop anywhere leaves a reopened store
    /// as a clean open leaves it.
    #[cfg(test)]
    pub(crate) fn build_packed_filter(
        &self,
        check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<bool> {
        self.build_packed_filter_pausing(check, false)
    }

    /// `build_packed_filter`, with the `packed_filter_build_pause` failpoint
    /// (`PACKED_FILTER_BUILD_PAUSE_FAILPOINT`) armed when `pause_inside`: once
    /// the first segment index is read the build logs `step=paused` and waits,
    /// installing nothing, until `check` fails. The engine-certification crash
    /// probe SIGKILLs the engine there, so its kill lands inside the build
    /// however fast the store's build would otherwise finish.
    pub(crate) fn build_packed_filter_pausing(
        &self,
        mut check: impl FnMut() -> io::Result<()>,
        pause_inside: bool,
    ) -> io::Result<bool> {
        let mut pause_pending = pause_inside;
        let poisoned = || io::Error::other("packed block filter lock was poisoned");
        let Some(store) = self.payload_segments.as_ref() else {
            return Ok(false);
        };
        let due = |filter: &PackedBlockFilter| !filter.built || filter.saturated();
        if !due(&*self.packed_filter.read().map_err(|_| poisoned())?) {
            return Ok(false);
        }
        let Some(catalog) = self.payload_catalog_snapshot()?.0 else {
            return Ok(false);
        };
        let started = std::time::Instant::now();
        let mut built = PackedBlockFilter::with_capacity(
            catalog
                .segments
                .iter()
                .map(|reference| reference.block_count as usize)
                .sum(),
        );
        let mut routes = crate::payload_routing::PayloadRouting::default();
        let mut remaining_route_bytes = store.routing_budget_bytes();
        let mut unreadable: HashSet<Uuid> = HashSet::new();
        let catalog_segment_count = catalog.segments.len();
        let mut unread = catalog.segments;
        loop {
            for reference in &unread {
                check()?;
                if !self.cover_from_verified_index(
                    store,
                    reference,
                    &mut built,
                    &mut routes,
                    &mut remaining_route_bytes,
                ) {
                    unreadable.insert(reference.segment_id);
                }
                if std::mem::take(&mut pause_pending) {
                    crate::engine_log::info(
                        "packed_filter",
                        &format!(
                            "step=paused failpoint={PACKED_FILTER_BUILD_PAUSE_FAILPOINT} \
                             root={} segments={} indexes_read=1",
                            self.root.display(),
                            catalog_segment_count,
                        ),
                    );
                    loop {
                        check()?;
                        std::thread::sleep(PACKED_FILTER_PAUSE_STOP_POLL);
                    }
                }
            }
            check()?;
            let (current, publication) = self.payload_catalog_snapshot()?;
            let Some(current) = current else {
                return Ok(false);
            };
            unread = current
                .segments
                .iter()
                .filter(|reference| {
                    !built.covers_segment(reference) && !unreadable.contains(&reference.segment_id)
                })
                .copied()
                .collect();
            if !unread.is_empty() {
                continue;
            }
            // Built outside every lock, from the indexes this build verified.
            let routing = {
                let previous = self
                    .payload_routing
                    .read()
                    .map_err(|_| io::Error::other("payload routing lock was poisoned"))?;
                crate::payload_routing::PayloadRouting::build(
                    &current,
                    Some(store),
                    &previous,
                    &routes,
                    store.routing_budget_bytes(),
                    false,
                )
            };
            let mut filter = self.packed_filter.write().map_err(|_| poisoned())?;
            if !due(&filter) {
                // A recovery pass or the first install of an empty store built it.
                return Ok(false);
            }
            // The manifest read lock fences installs: a catalog swap cannot
            // land between this comparison and the replacement below.
            let installed = self
                .payload_manifest
                .read()
                .map_err(|_| io::Error::other("payload manifest lock was poisoned"))?;
            if installed.as_ref() != Some(&current)
                || self
                    .installed_payload_catalog_publication
                    .load(Ordering::Acquire)
                    != publication
            {
                continue;
            }
            built.retain_catalog(
                &current
                    .segments
                    .iter()
                    .map(|reference| reference.segment_id)
                    .collect(),
            );
            if publication != 0 && built.covers_catalog(&current) {
                built.covered_catalog_publication = publication;
            }
            let replaced_routing = {
                let mut routing_guard = self
                    .payload_routing
                    .write()
                    .map_err(|_| io::Error::other("payload routing lock was poisoned"))?;
                std::mem::replace(&mut *routing_guard, routing)
            };
            let replaced = std::mem::replace(&mut *filter, built);
            let (blocks, covered) = (
                filter.insertions,
                filter.covered_catalog_publication == publication,
            );
            drop(installed);
            drop(filter);
            // A replaced filter can be a gigabyte (and the replaced routing
            // table may also be large); free both outside every lock and return
            // freed arena pages to the OS when a non-empty filter was replaced.
            let had_non_empty_filter = !replaced.words.is_empty();
            drop(replaced_routing);
            drop(replaced);
            if had_non_empty_filter {
                crate::reclaim_allocator_memory();
            }
            crate::engine_log::info("packed_filter", &format!(
                "step=built publication={publication} segments={} blocks={blocks} covered={covered} \
                 unreadable_segments={} elapsed_ms={}",
                current.segments.len(), unreadable.len(), started.elapsed().as_millis(),
            ));
            return Ok(true);
        }
    }

    /// Reads and verifies `reference`'s index into `filter` (its IDs and its
    /// coverage record), the optional membership witness and `routes`; false
    /// when the index cannot be read, verified or matched to the reference.
    fn cover_from_verified_index(
        &self,
        store: &PayloadSegmentStore,
        reference: &PayloadSegmentReference,
        filter: &mut PackedBlockFilter,
        routes: &mut crate::payload_routing::PayloadRouting,
        remaining_route_bytes: &mut usize,
    ) -> bool {
        let Ok(segment) = store.open_segment(reference.segment_id) else {
            return false;
        };
        if validate_open_segment(&segment, reference).is_err() {
            return false;
        }
        // Optional witness, as after every verified index read.
        let _ = store.remember_segment_membership(&segment);
        routes.remember_verified(*reference, &segment, remaining_route_bytes);
        for id in segment.block_ids() {
            filter.insert(id);
        }
        filter
            .covered_segments
            .insert(reference.segment_id, *reference);
        true
    }

    /// Scans the manifest's segment indexes into a fresh union filter.
    /// An unreadable segment yields an unbuilt filter: probes keep the
    /// pre-filter scan path, which surfaces that corruption exactly
    /// where it always did.
    fn scan_packed_filter(
        &self,
        manifest: &PayloadManifest,
        mut routes: Option<&mut crate::payload_routing::PayloadRouting>,
    ) -> PackedBlockFilter {
        let total_blocks = manifest
            .segments
            .iter()
            .map(|reference| reference.block_count as usize)
            .sum();
        let mut filter = PackedBlockFilter::with_capacity(total_blocks);
        if let Some(store) = self.payload_segments.as_ref() {
            let mut remaining_route_bytes = store.routing_budget_bytes();
            for reference in &manifest.segments {
                match store.open_segment(reference.segment_id) {
                    Ok(segment) => {
                        if validate_open_segment(&segment, reference).is_err()
                            || store.remember_segment_membership(&segment).is_err()
                        {
                            return PackedBlockFilter::empty();
                        }
                        if let Some(routes) = routes.as_deref_mut() {
                            routes.remember_verified(
                                *reference,
                                &segment,
                                &mut remaining_route_bytes,
                            );
                        }
                        for id in segment.block_ids() {
                            filter.insert(id);
                        }
                        filter
                            .covered_segments
                            .insert(reference.segment_id, *reference);
                    }
                    Err(_) => return PackedBlockFilter::empty(),
                }
            }
        }
        filter
    }

    /// Makes negative filter answers cover `manifest`, which `publication` is
    /// about to install, reading only segments the filter does not cover yet:
    /// normally none, because `verify_payload_segment` covers each segment a
    /// publisher builds. No index is read under the filter lock, and every
    /// index read seeds `routes`, so the install does not read it again. An
    /// unreadable or mismatched segment leaves this publication uncovered:
    /// its lookups keep the exact routing and index probes, and the next
    /// publication retries the segment. An unbuilt filter is built here only
    /// when nothing was catalogued before, so that the scan reads just the
    /// segments this publication adds; otherwise building it means reading
    /// every catalogued index, which `build_packed_filter` does off the
    /// authority mutex, and the publication stays uncovered meanwhile.
    /// Returns whether the filter is built.
    fn cover_packed_filter(
        &self,
        manifest: &PayloadManifest,
        publication: u64,
        routes: &mut crate::payload_routing::PayloadRouting,
    ) -> io::Result<bool> {
        let poisoned = || io::Error::other("packed block filter lock was poisoned");
        if !self.packed_filter.read().map_err(|_| poisoned())?.built {
            let nothing_catalogued = self
                .payload_manifest
                .read()
                .map_err(|_| io::Error::other("payload manifest lock was poisoned"))?
                .as_ref()
                .is_none_or(|installed| installed.segments.is_empty());
            if !nothing_catalogued {
                return Ok(false);
            }
            let mut scanned = self.scan_packed_filter(manifest, Some(&mut *routes));
            let mut filter = self.packed_filter.write().map_err(|_| poisoned())?;
            if !filter.built {
                scanned.covered_catalog_publication = publication;
                *filter = scanned;
                return Ok(filter.built);
            }
            // A concurrent build finished first; extend it.
        }
        let uncovered: Vec<PayloadSegmentReference> = {
            let filter = self.packed_filter.read().map_err(|_| poisoned())?;
            manifest
                .segments
                .iter()
                .filter(|reference| !filter.covers_segment(reference))
                .copied()
                .collect()
        };
        if let Some(store) = self.payload_segments.as_ref() {
            let mut remaining_route_bytes = store.routing_budget_bytes();
            for reference in &uncovered {
                let Ok(segment) = store.open_segment(reference.segment_id) else {
                    return Ok(true);
                };
                if validate_open_segment(&segment, reference).is_err() {
                    return Ok(true);
                }
                // Optional witness, as after every verified index read.
                let _ = store.remember_segment_membership(&segment);
                routes.remember_verified(*reference, &segment, &mut remaining_route_bytes);
                self.packed_filter
                    .write()
                    .map_err(|_| poisoned())?
                    .cover_segment(reference, segment.block_ids());
            }
        }
        let mut filter = self.packed_filter.write().map_err(|_| poisoned())?;
        if filter.covers_catalog(manifest) {
            filter.covered_catalog_publication = publication;
        }
        Ok(true)
    }
    fn payload_segment_candidates(&self, id: BlockId) -> io::Result<Vec<PayloadSegmentReference>> {
        let manifest = self
            .payload_manifest
            .read()
            .map_err(|_| io::Error::other("payload manifest lock was poisoned"))?;
        if manifest.is_none() {
            return Ok(Vec::new());
        }
        Ok(self
            .payload_routing
            .read()
            .map_err(|_| io::Error::other("payload routing lock was poisoned"))?
            .candidates(id))
    }

    fn get_from_payload_segments(&self, id: BlockId) -> io::Result<Option<Vec<u8>>> {
        let references = self.payload_segment_candidates(id)?;
        self.get_from_snapshot_candidates(id, &references)
    }

    /// Probes an already-copied candidate snapshot. A catalog publication
    /// can retire one of its sources after the copy, or install the segment
    /// holding this block between the copy and the open; both races are
    /// transient, so a changed fresh view retries once. An unchanged view
    /// keeps the original verdict: a broken catalog stays corruption.
    /// One retry bounds work under continuous publication.
    fn get_from_snapshot_candidates(
        &self,
        id: BlockId,
        candidates: &[PayloadSegmentReference],
    ) -> io::Result<Option<Vec<u8>>> {
        let result = self.get_from_payload_segment_references(id, candidates);
        if matches!(result, Ok(Some(_))) {
            return result;
        }
        let latest = self.payload_segment_candidates(id)?;
        if latest != candidates {
            self.get_from_payload_segment_references(id, &latest)
        } else {
            result
        }
    }

    fn open_catalogued_payload_segment(
        &self,
        reference: &PayloadSegmentReference,
    ) -> io::Result<Arc<PayloadSegment>> {
        let store = self.payload_segments.as_ref().ok_or_else(|| {
            invalid_data("CONTROL payload manifest has no payload segment directory")
        })?;
        let segment = store
            .open_segment_cached(reference.segment_id)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    invalid_data("CONTROL payload manifest references a missing segment")
                } else {
                    error
                }
            })?;
        validate_open_segment(&segment, reference)?;
        Ok(segment)
    }

    /// Exact catalog membership probe for pack deduplication. Returns
    /// `Ok(None)` without scanning unindexed segment files when neither
    /// `CatalogLocationTable` nor `packed_filter` is built yet (preventing a
    /// full-catalog index scan before the read path warms up). Any `Some`
    /// result is verified against the exact 32-byte `BlockId` in a segment of
    /// the installed manifest (never a Bloom-only hit); a concurrent catalog
    /// publication during the probe fails safe to `Ok(None)`.
    pub(crate) fn catalogued_payload_segment_if_indexed(
        &self,
        id: BlockId,
    ) -> io::Result<Option<Uuid>> {
        let publication = self
            .installed_payload_catalog_publication
            .load(Ordering::Acquire);
        if publication == 0 {
            return Ok(None);
        }
        if !self.packed_filter_may_contain(id)? {
            return Ok(None);
        }
        match self.resolve_in_published_catalog(id, |store, reference, position| {
            Ok(store
                .located_entry_names(reference, position, id)?
                .then_some(reference.segment_id))
        }) {
            PublishedCatalogAnswer::Held(segment_id) => return Ok(Some(segment_id)),
            PublishedCatalogAnswer::Absent(_) => return Ok(None),
            PublishedCatalogAnswer::Unknown => {}
        }
        let filter_hit = {
            let filter = self
                .packed_filter
                .read()
                .map_err(|_| io::Error::other("packed block filter lock was poisoned"))?;
            filter.built && filter.may_contain(id)
        };
        if !filter_hit {
            return Ok(None);
        }
        let candidates = self.payload_segment_candidates(id)?;
        if candidates.is_empty() {
            return Ok(None);
        }
        let store = self.payload_segments.as_ref().ok_or_else(|| {
            invalid_data("CONTROL payload manifest has no payload segment directory")
        })?;
        let may_contain = match store.segments_that_may_contain(&candidates, id) {
            Ok(list) => list,
            Err(_)
                if self
                    .installed_payload_catalog_publication
                    .load(Ordering::Acquire)
                    != publication =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        for reference in may_contain.iter().rev() {
            match self.open_catalogued_payload_segment(reference) {
                Ok(segment) if segment.contains(id) => return Ok(Some(reference.segment_id)),
                Ok(_) => {}
                Err(_)
                    if self
                        .installed_payload_catalog_publication
                        .load(Ordering::Acquire)
                        != publication =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// Exact membership for maintenance planning. A negative filter result
    /// avoids segment I/O; positive results still require a validated index.
    /// Reuses the bounded index cache without materializing block payloads or
    /// retaining a catalog-wide set of packed IDs.
    pub(crate) fn has_catalogued_payload_block(&self, id: BlockId) -> io::Result<bool> {
        Ok(self.catalogued_payload_segment(id)?.is_some())
    }

    /// The installed catalog's segment whose validated index holds `id`, by
    /// the same exact probe. Segments are immutable under fresh IDs, so the
    /// answer stays true for as long as a catalog names that segment.
    pub(crate) fn catalogued_payload_segment(&self, id: BlockId) -> io::Result<Option<Uuid>> {
        if !self.packed_filter_may_contain(id)? {
            return Ok(None);
        }
        match self.resolve_in_published_catalog(id, |store, reference, position| {
            Ok(store
                .located_entry_names(reference, position, id)?
                .then_some(reference.segment_id))
        }) {
            PublishedCatalogAnswer::Held(segment_id) => return Ok(Some(segment_id)),
            PublishedCatalogAnswer::Absent(_) => return Ok(None),
            PublishedCatalogAnswer::Unknown => {}
        }
        let candidates = self.payload_segment_candidates(id)?;
        if candidates.is_empty() {
            return Ok(None);
        }
        let store = self.payload_segments.as_ref().ok_or_else(|| {
            invalid_data("CONTROL payload manifest has no payload segment directory")
        })?;
        for reference in store
            .segments_that_may_contain(&candidates, id)?
            .iter()
            .rev()
        {
            if self
                .open_catalogued_payload_segment(reference)?
                .contains(id)
            {
                return Ok(Some(reference.segment_id));
            }
        }
        Ok(None)
    }

    fn get_from_payload_segment_references(
        &self,
        id: BlockId,
        references: &[PayloadSegmentReference],
    ) -> io::Result<Option<Vec<u8>>> {
        let Some((segment_id, payload)) = self.read_payload_segment_references(id, references)?
        else {
            return Ok(None);
        };
        if let Ok(mut hints) = self.read_hints.write() {
            hints.remember(id, segment_id);
        }
        Ok(Some(payload))
    }

    fn read_payload_segment_references(
        &self,
        id: BlockId,
        references: &[PayloadSegmentReference],
    ) -> io::Result<Option<(Uuid, Vec<u8>)>> {
        if references.is_empty() {
            return Ok(None);
        }
        let store = self.payload_segments.as_ref().ok_or_else(|| {
            invalid_data("CONTROL payload manifest has no payload segment directory")
        })?;
        for reference in store
            .segments_that_may_contain(references, id)?
            .iter()
            .rev()
        {
            let segment = self.open_catalogued_payload_segment(reference)?;
            if let Some(payload) = store.get_with_handle(&segment, id)? {
                return Ok(Some((reference.segment_id, payload)));
            }
        }
        Ok(None)
    }

    fn get_from_read_hint(&self, id: BlockId) -> Option<Vec<u8>> {
        let reference = {
            let manifest = self.payload_manifest.read().ok()?;
            self.read_hints
                .read()
                .ok()?
                .candidate(id, manifest.as_ref()?)?
        };
        // A stale/corrupt hint only loses its fast path. The ordinary read
        // below remains responsible for the final integrity/error verdict.
        // This location was already learned. Re-admitting it would take a
        // write lock and could overwrite a newer hint published during I/O.
        self.read_payload_segment_references(id, &[reference])
            .ok()
            .flatten()
            .map(|(_, payload)| payload)
    }

    fn resolve_hint_segment_in_catalog(
        store: Option<&PayloadSegmentStore>,
        published: Option<&PublishedCatalogLocations>,
        live_segments: &HashSet<Uuid>,
        id: BlockId,
        verify_single_candidate: bool,
    ) -> Option<Uuid> {
        let (store, published) = (store?, published?);
        let mut first: Option<(&PayloadSegmentReference, u32)> = None;
        let mut multiple = false;
        let mut verified = None;
        for (_ordinal, reference, position) in published.table.candidates(id) {
            if !live_segments.contains(&reference.segment_id) || !reference.may_contain(id) {
                continue;
            }
            if verify_single_candidate {
                if matches!(store.located_entry_names(reference, position, id), Ok(true)) {
                    return Some(reference.segment_id);
                }
                continue;
            }
            match first {
                None => first = Some((reference, position)),
                Some((prev_ref, prev_pos)) => {
                    if !multiple {
                        multiple = true;
                        if matches!(store.located_entry_names(prev_ref, prev_pos, id), Ok(true)) {
                            verified = Some(prev_ref.segment_id);
                            break;
                        }
                    }
                    if matches!(store.located_entry_names(reference, position, id), Ok(true)) {
                        verified = Some(reference.segment_id);
                        break;
                    }
                }
            }
        }
        if multiple {
            verified
        } else {
            first.map(|(reference, _)| reference.segment_id)
        }
    }

    /// Resolves boot-priority, recently decoded entity-page, cached payload,
    /// and stale existing hint IDs against the live manifest and resident
    /// `CatalogLocationTable` without holding two store locks simultaneously.
    /// Places highest-priority entries at the newest (trailing) end of
    /// `read_hints` so they survive narrow initial-open loads and FIFO eviction.
    fn seed_read_hints_before_save(&self) {
        let Some((capacity, existing_ordered)) = self
            .read_hints
            .read()
            .ok()
            .map(|hints| (hints.capacity(), hints.snapshot_ordered()))
        else {
            return;
        };
        if capacity == 0 {
            return;
        }
        let Ok((Some(manifest), captured_publication)) = self.payload_catalog_snapshot() else {
            return;
        };
        if captured_publication == 0 {
            return;
        }
        let live_segments: HashSet<Uuid> = manifest
            .segments
            .iter()
            .map(|reference| reference.segment_id)
            .collect();
        let published = self
            .catalog_locations
            .read()
            .ok()
            .and_then(|published| published.clone());
        let (boot_priority, decoded_pages, cached_payloads) = self
            .cache
            .read()
            .map(|cache| cache.snapshot_hint_candidates(capacity))
            .unwrap_or_default();
        let existing_live: HashMap<BlockId, Uuid> = existing_ordered
            .iter()
            .copied()
            .filter(|(_, segment_id)| live_segments.contains(segment_id))
            .collect();
        let reserve = boot_priority
            .len()
            .saturating_add(decoded_pages.len())
            .saturating_add(cached_payloads.len())
            .saturating_add(existing_ordered.len())
            .min(capacity);
        let mut selected = Vec::with_capacity(reserve);
        let mut seen = HashSet::with_capacity(reserve);
        let store = self.payload_segments.as_ref();
        let mut admit = |id: BlockId, verify_single: bool| -> bool {
            if selected.len() >= capacity {
                return false;
            }
            if !seen.insert(id) {
                return true;
            }
            let resolved = if verify_single && published.is_some() {
                Self::resolve_hint_segment_in_catalog(
                    store,
                    published.as_ref(),
                    &live_segments,
                    id,
                    true,
                )
                .or_else(|| existing_live.get(&id).copied())
            } else {
                existing_live.get(&id).copied().or_else(|| {
                    Self::resolve_hint_segment_in_catalog(
                        store,
                        published.as_ref(),
                        &live_segments,
                        id,
                        verify_single,
                    )
                })
            };
            if let Some(segment_id) = resolved {
                selected.push((id, segment_id));
            }
            selected.len() < capacity
        };
        for id in boot_priority {
            if !admit(id, true) {
                break;
            }
        }
        for id in decoded_pages {
            if !admit(id, false) {
                break;
            }
        }
        for id in cached_payloads {
            if !admit(id, false) {
                break;
            }
        }
        for (id, _) in existing_ordered.into_iter().rev() {
            if !admit(id, false) {
                break;
            }
        }
        selected.reverse();
        if self
            .installed_payload_catalog_publication
            .load(Ordering::Acquire)
            != captured_publication
        {
            return;
        }
        if let Ok(mut hints) = self.read_hints.write() {
            hints.replace_ordered(selected);
        }
    }

    pub(crate) fn save_read_hints(&self) -> io::Result<()> {
        let authority_root = self.root.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "blocks root has no authority parent",
            )
        })?;
        self.seed_read_hints_before_save();
        if let Ok(mut hints) = self.read_hints.write() {
            hints.save(authority_root, self.vfs.as_ref())?;
        }
        Ok(())
    }

    pub(crate) fn install_payload_manifest(&self, manifest: PayloadManifest) -> io::Result<()> {
        self.install_payload_manifest_inner(manifest, false, true)
    }

    pub(crate) fn install_payload_manifest_from_online_gc(
        &self,
        manifest: PayloadManifest,
    ) -> io::Result<()> {
        self.install_payload_manifest_inner(manifest, false, false)
    }

    /// Currently installed payload catalog, cloned under the read lock. The
    /// online GC scans segment windows against this snapshot without taking
    /// the authority mutex (docs/TOFUDB_ONLINE_GC.md).
    pub(crate) fn installed_payload_manifest(&self) -> io::Result<Option<PayloadManifest>> {
        Ok(self
            .payload_manifest
            .read()
            .map_err(|_| io::Error::other("payload manifest lock was poisoned"))?
            .clone())
    }

    pub(crate) fn install_recovery_payload_manifest(
        &self,
        manifest: PayloadManifest,
    ) -> io::Result<()> {
        self.install_payload_manifest_inner(manifest, true, false)
    }

    fn install_payload_manifest_inner(
        &self,
        manifest: PayloadManifest,
        defer_filter: bool,
        notify_gc: bool,
    ) -> io::Result<()> {
        if !manifest.segments.is_empty() && self.payload_segments.is_none() {
            return Err(invalid_data(
                "payload manifest requires a payload segment directory",
            ));
        }
        let publication = self
            .next_payload_catalog_publication
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| invalid_data("payload catalog cache publication counter exhausted"))?
            + 1;
        let mut verified_routes = crate::payload_routing::PayloadRouting::default();
        // Before the filter's builder has read the catalog, unknown routes
        // stay fallback: reading them here would read the indexes it reads.
        let read_indexes = !defer_filter
            && self.cover_packed_filter(&manifest, publication, &mut verified_routes)?;
        // Whether this coverage step bound the publication to the filter, which
        // only a replacement by `build_packed_filter` can undo before the swap.
        let bound = read_indexes
            && self
                .packed_filter
                .read()
                .is_ok_and(|filter| filter.covered_catalog_publication == publication);
        let budget = self
            .payload_segments
            .as_ref()
            .map_or(0, |store| store.routing_budget_bytes());
        if let Some(store) = self.payload_segments.as_ref().filter(|_| read_indexes) {
            // Segments this publication adds whose route nothing verified yet;
            // their indexes are read here, outside every lock.
            let unrouted = self
                .payload_routing
                .read()
                .map_err(|_| io::Error::other("payload routing lock was poisoned"))?
                .unrouted(&manifest, &verified_routes, budget);
            let mut remaining = budget;
            for reference in &unrouted {
                let Ok(segment) = store.open_segment(reference.segment_id) else {
                    continue;
                };
                if validate_open_segment(&segment, reference).is_ok() {
                    verified_routes.remember_verified(*reference, &segment, &mut remaining);
                }
            }
        }
        let referenced_segments: HashSet<Uuid> = manifest
            .segments
            .iter()
            .map(|reference| reference.segment_id)
            .collect();
        let dropped_segments: Vec<PayloadSegmentReference>;
        let added_segments: Vec<PayloadSegmentReference>;
        #[cfg(test)]
        {
            let hook = self.install_swap_hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(self);
            }
        }
        // The manifest read lock also fences its routes. Readers cannot see
        // routes from another publication generation, even during retirement.
        {
            let mut current = self
                .payload_manifest
                .write()
                .map_err(|_| io::Error::other("payload manifest lock was poisoned"))?;
            let mut routes = self
                .payload_routing
                .write()
                .map_err(|_| io::Error::other("payload routing lock was poisoned"))?;
            let previous_segments = current
                .as_ref()
                .map_or(&[][..], |previous| previous.segments.as_slice());
            dropped_segments = previous_segments
                .iter()
                .filter(|reference| !referenced_segments.contains(&reference.segment_id))
                .copied()
                .collect();
            let previously_referenced: HashSet<Uuid> = previous_segments
                .iter()
                .map(|reference| reference.segment_id)
                .collect();
            added_segments = manifest
                .segments
                .iter()
                .filter(|reference| !previously_referenced.contains(&reference.segment_id))
                .copied()
                .collect();
            // Zero is an invalidation fence: a concurrent negative probe is
            // conservative throughout the catalog/routes replacement. The
            // reserved ID is unique even if independent publishers overlap.
            self.installed_payload_catalog_publication
                .store(0, Ordering::Release);
            routes.advance(&manifest, &verified_routes, budget);
            *current = Some(manifest);
            self.installed_payload_catalog_publication
                .store(publication, Ordering::Release);
            // Ordered with the swap, so liveness always describes the
            // catalog it names. A poisoned lock leaves the previous liveness,
            // which no longer matches this publication and so answers nothing.
            if let Ok(mut published) = self.catalog_locations.write() {
                if let Some(published) = published.as_mut() {
                    published.live_segments = published
                        .table
                        .segments()
                        .iter()
                        .map(|reference| referenced_segments.contains(&reference.segment_id))
                        .collect();
                    published.live_publication = publication;
                }
            }
            self.notify_catalog_location_wake();
            if notify_gc {
                self.notify_online_gc_state_changed();
            }
        }
        // Coverage bookkeeping only; a poisoned lock fails every later probe.
        let replaced_meanwhile = match self.packed_filter.write() {
            Ok(mut filter) => {
                filter.retain_catalog(&referenced_segments);
                !defer_filter
                    && filter.built
                    && filter.covered_catalog_publication != publication
                    && (bound || !read_indexes)
            }
            Err(_) => false,
        };
        // `build_packed_filter` installed a filter between this install's
        // coverage step and its swap (the step found it unbuilt, or bound this
        // publication to the filter it replaced), covering the catalog this one
        // replaced: cover what this publication added, under its own number.
        // A segment this install itself failed to read stays for the next one.
        if replaced_meanwhile {
            if let (Some(installed), current) = self.payload_catalog_snapshot()? {
                if current == publication {
                    self.cover_packed_filter(&installed, publication, &mut Default::default())?;
                }
            }
        }
        // Cached payloads are content-addressed and verified, so they never go
        // stale; what a dropped segment can invalidate is the cache's use as a
        // durable-existence proof by `put` and `put_deferred` dedup. Only a
        // catalog that drops a previously referenced segment (compaction,
        // segment GC) can remove the last durable copy of a cached block, and
        // loose-block GC evicts its own IDs. Pure additions (background pack
        // publication, adoption) therefore keep the cache warm, and a drop
        // evicts only IDs that no segment added by the same catalog holds: a
        // full-catalog adoption merge re-homes every block of the segment it
        // replaces. Any uncertainty keeps the original whole-cache clear.
        if !dropped_segments.is_empty() {
            let dropped_ids: HashSet<Uuid> = dropped_segments
                .iter()
                .map(|reference| reference.segment_id)
                .collect();
            let mut hinted_dropped = if added_segments.is_empty() {
                HashSet::new()
            } else {
                self.read_hints
                    .read()
                    .map(|hints| hints.ids_in_segments(&dropped_ids))
                    .unwrap_or_default()
            };
            let mut remapped_hints = Vec::new();
            if self
                .evict_payloads_of_dropped_segments(
                    &dropped_segments,
                    &added_segments,
                    &mut hinted_dropped,
                    &mut remapped_hints,
                )
                .is_err()
            {
                self.cache
                    .write()
                    .map_err(|_| io::Error::other("block cache lock was poisoned"))?
                    .clear();
            }
            if !remapped_hints.is_empty() {
                if let Ok(mut hints) = self.read_hints.write() {
                    for (id, segment_id) in remapped_hints {
                        hints.remap_existing_from(id, &dropped_ids, segment_id);
                    }
                }
            }
        }
        if let Some(store) = self.payload_segments.as_ref() {
            store.retain_read_handles(&referenced_segments);
            // Optional witnesses: a poisoned lock only costs later index reads.
            let _ = store.retain_segment_memberships(&referenced_segments);
        }
        Ok(())
    }

    /// Evicts every cached payload of the dropped segments that is absent from
    /// all added segments, and remaps any `read_hints` entries still naming a
    /// dropped segment onto the added segment that now holds them. Both sides
    /// use verified indexes without admitting segments into `OpenSegmentCache`
    /// or building throwaway Bloom filters; dropped files are still present
    /// because retirement parks them only after installation.
    fn evict_payloads_of_dropped_segments(
        &self,
        dropped: &[PayloadSegmentReference],
        added: &[PayloadSegmentReference],
        hinted_dropped: &mut HashSet<BlockId>,
        remapped_hints: &mut Vec<(BlockId, Uuid)>,
    ) -> io::Result<()> {
        let cache_empty = self
            .cache
            .read()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .is_empty();
        if cache_empty {
            if hinted_dropped.is_empty() || added.is_empty() {
                return Ok(());
            }
            let Some(store) = self.payload_segments.as_ref() else {
                return Ok(());
            };
            let Some(min_hint) = hinted_dropped.iter().copied().min() else {
                return Ok(());
            };
            let Some(max_hint) = hinted_dropped.iter().copied().max() else {
                return Ok(());
            };
            for reference in added {
                if hinted_dropped.is_empty() {
                    break;
                }
                if reference.last_block_id < min_hint || reference.first_block_id > max_hint {
                    continue;
                }
                // Optional hint remapping never fails an install on a read fault.
                let _ = store.visit_verified_index_block_ids(reference, |block_id| {
                    if hinted_dropped.remove(&block_id) {
                        remapped_hints.push((block_id, reference.segment_id));
                    }
                });
            }
            return Ok(());
        }
        let store = self.payload_segment_store()?;
        let survivor_capacity: usize = added
            .iter()
            .map(|reference| reference.block_count as usize)
            .sum();
        let mut survivors = HashSet::with_capacity(survivor_capacity);
        for reference in added {
            store.visit_verified_index_block_ids(reference, |block_id| {
                survivors.insert(block_id);
                if !hinted_dropped.is_empty() && hinted_dropped.remove(&block_id) {
                    remapped_hints.push((block_id, reference.segment_id));
                }
            })?;
        }
        let mut evicted = Vec::new();
        for reference in dropped {
            store.visit_verified_index_block_ids(reference, |block_id| {
                if !survivors.contains(&block_id) {
                    evicted.push(block_id);
                }
            })?;
        }
        if evicted.is_empty() {
            return Ok(());
        }
        let mut cache = self
            .cache
            .write()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?;
        for id in evicted {
            cache.remove(id);
        }
        Ok(())
    }

    /// Segment files no manifest references that must still survive orphan
    /// reclamation: unpublished background builds, external pre-packed batches,
    /// plus deferred retirements.
    pub(crate) fn protected_segment_ids(&self) -> io::Result<Vec<Uuid>> {
        let mut ids = self.unpublished_background_segment_ids()?;
        {
            let external = self
                .external_protected_segments
                .lock()
                .map_err(|_| io::Error::other("external protected segments lock poisoned"))?;
            ids.extend(external.iter().copied());
        }
        if let Some(store) = self.payload_segments.as_ref() {
            ids.extend(store.deferred_retirement_ids()?);
        }
        Ok(ids)
    }

    /// Reclaims deferred segment retirements whose floor has expired.
    /// Returns the reclaimed byte total; a missing segment directory or an
    /// out-of-band-deleted file is a no-op, never a failure.
    pub(crate) fn sweep_deferred_segment_retirements(
        &self,
        delay: std::time::Duration,
    ) -> io::Result<u64> {
        let Some(store) = self.payload_segments.as_ref() else {
            return Ok(0);
        };
        store.sweep_deferred_retirement_with(delay)
    }

    pub(crate) fn verify_payload_segment(
        &self,
        reference: &PayloadSegmentReference,
    ) -> io::Result<()> {
        self.verify_covering_payload_segment(reference, None)
    }

    /// Installs an already post-fsync read-back verified segment (returned by
    /// `PayloadSegmentStore::create_verified`) without repeating `open_segment`
    /// (full index read + CRC32C + BLAKE3 + bloom build).
    pub(crate) fn install_verified_payload_segment(
        &self,
        reference: &PayloadSegmentReference,
        segment: Arc<PayloadSegment>,
    ) -> io::Result<()> {
        self.install_covering_payload_segment(reference, &segment, None)
    }

    /// `install_verified_payload_segment` for a full-catalog merge's output.
    pub(crate) fn install_verified_merged_payload_segment(
        &self,
        reference: &PayloadSegmentReference,
        segment: Arc<PayloadSegment>,
        base_reference: &PayloadSegmentReference,
        base: &PayloadSegment,
        added: &[BlockId],
    ) -> io::Result<()> {
        self.install_covering_payload_segment(
            reference,
            &segment,
            Some((base_reference, base, added)),
        )
    }

    /// `verify_payload_segment` for a full-catalog merge's output, which holds
    /// exactly the blocks of `base` (the segment it replaces) plus `added`.
    /// While the filter covers `base`, its IDs are already in the bits, so only
    /// `added` is inserted: the filter work follows the chunk the merge adds,
    /// not the segment it rewrites (live, about 57k IDs per spill at eleven
    /// random bit-sets each). One sequential pass over the three sorted ID
    /// lists confirms the merged index is exactly that union; any other
    /// content, or an uncovered `base`, is covered whole.
    #[allow(dead_code)]
    pub(crate) fn verify_merged_payload_segment(
        &self,
        reference: &PayloadSegmentReference,
        base_reference: &PayloadSegmentReference,
        base: &PayloadSegment,
        added: &[BlockId],
    ) -> io::Result<()> {
        self.verify_covering_payload_segment(reference, Some((base_reference, base, added)))
    }

    fn verify_covering_payload_segment(
        &self,
        reference: &PayloadSegmentReference,
        merged_from: Option<(&PayloadSegmentReference, &PayloadSegment, &[BlockId])>,
    ) -> io::Result<()> {
        let store = self.payload_segments.as_ref().ok_or_else(|| {
            invalid_data("payload segment directory is unavailable for compaction")
        })?;
        let segment = store.open_segment(reference.segment_id)?;
        self.install_covering_payload_segment(reference, &segment, merged_from)
    }

    fn install_covering_payload_segment(
        &self,
        reference: &PayloadSegmentReference,
        segment: &PayloadSegment,
        merged_from: Option<(&PayloadSegmentReference, &PayloadSegment, &[BlockId])>,
    ) -> io::Result<()> {
        let store = self.payload_segments.as_ref().ok_or_else(|| {
            invalid_data("payload segment directory is unavailable for compaction")
        })?;
        validate_open_segment(segment, reference)?;
        // The verified index also yields the negative witness that keeps cold
        // reads of other blocks from re-reading this index.
        let _ = store.remember_segment_membership(segment);
        // Every publisher verifies each segment it adds, so the install that
        // publishes it finds it covered and keeps negative answers current.
        // A poisoned lock only leaves the segment for that install to read.
        let _timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_PACK_FILTER);
        let extension = merged_from.filter(|(_, base, added)| {
            is_exact_union(segment.block_ids(), base.block_ids(), added)
        });
        if let Ok(mut filter) = self.packed_filter.write() {
            match extension {
                Some((base_reference, _, added)) if filter.covers_segment(base_reference) => {
                    filter.cover_segment(reference, added.iter().copied());
                }
                _ => filter.cover_segment(reference, segment.block_ids()),
            }
        }
        drop(_timer);
        // Publication already verifies this newly packed index. For an exact
        // union merge, remap existing hints of the merged-away base segment in
        // place so unrelated hints are not evicted, and seed only the newly
        // added chunk; otherwise retain the segment's newly packed IDs so the
        // first post-checkpoint open avoids rediscovering them.
        if let Ok(mut hints) = self.read_hints.write() {
            match extension {
                Some((base_reference, _, added)) => {
                    hints.remap_segment(base_reference.segment_id, reference.segment_id);
                    for &id in added {
                        hints.remember(id, reference.segment_id);
                    }
                }
                None => {
                    for id in segment.block_ids() {
                        hints.remember(id, reference.segment_id);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn payload_segment_store(&self) -> io::Result<&PayloadSegmentStore> {
        self.payload_segments
            .as_ref()
            .ok_or_else(|| invalid_data("payload segment directory is unavailable for compaction"))
    }

    pub fn write_metrics(&self) -> BlockWriteMetrics {
        BlockWriteMetrics {
            blocks_written: self.blocks_written.load(Ordering::Relaxed),
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
            blocks_staged: self.blocks_staged.load(Ordering::Relaxed),
            bytes_staged: self.bytes_staged.load(Ordering::Relaxed),
        }
    }

    /// Every loose block ID, sorted. `maximum_blocks` is the fixture's own
    /// ceiling: a store holding more fails, so a test states its size.
    #[cfg(test)]
    pub(crate) fn list_block_ids(&self, maximum_blocks: usize) -> io::Result<Vec<BlockId>> {
        let mut block_ids = Vec::new();
        self.visit_block_shards(|_, shard_ids| {
            block_ids.extend(shard_ids);
            Ok(())
        })?;
        if block_ids.len() > maximum_blocks {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "loose blocks exceed the fixture ceiling",
            ));
        }
        block_ids.sort_unstable();
        if block_ids.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid_data("duplicate content block path"));
        }
        Ok(block_ids)
    }

    /// Hands `visitor` each loose shard's sorted block IDs, shard by shard.
    /// Only one shard's entries are held at a time, so no store size bounds
    /// or fails the listing, and entry kinds come from the directory listing
    /// rather than a stat per file (docs/TOFUDB_ONLINE_GC.md, "Loose listing
    /// without a store-wide total").
    pub(crate) fn visit_block_shards<F>(&self, mut visitor: F) -> io::Result<()>
    where
        F: FnMut(u8, Vec<BlockId>) -> io::Result<()>,
    {
        for (shard_byte, shard) in self.block_shard_paths()? {
            visitor(shard_byte, self.block_shard_ids(shard_byte, &shard)?)?;
        }
        Ok(())
    }

    /// `visit_block_shards` with one thread per shard directory where the
    /// VFS publishes files concurrently (backup prune's sweep: a day's
    /// garbage is millions of unlinks). Other VFSes visit shard by shard.
    pub(crate) fn visit_block_shards_concurrently<F>(&self, visitor: F) -> io::Result<()>
    where
        F: Fn(u8, Vec<BlockId>) -> io::Result<()> + Sync,
    {
        if !self.vfs.supports_concurrent_file_publication() {
            return self.visit_block_shards(visitor);
        }
        let shards = self.block_shard_paths()?;
        let component = crate::fsync_stats::current_component();
        std::thread::scope(|scope| {
            let handles = shards
                .iter()
                .map(|(shard_byte, shard)| {
                    let visitor = &visitor;
                    let work = move || {
                        crate::fsync_stats::set_current_component(component);
                        visitor(*shard_byte, self.block_shard_ids(*shard_byte, shard)?)
                    };
                    std::thread::Builder::new()
                        .name("tofu-db-shard-sweep".to_owned())
                        .spawn_scoped(scope, work)
                        .map_err(|error| (*shard_byte, shard.clone(), error))
                })
                .collect::<Vec<_>>();
            let mut first_error = None;
            for handle in handles {
                let result = match handle {
                    Ok(handle) => handle
                        .join()
                        .unwrap_or_else(|_| Err(io::Error::other("shard sweep panicked"))),
                    // A refused spawn sweeps its shard on this thread.
                    Err((shard_byte, shard, _)) => self
                        .block_shard_ids(shard_byte, &shard)
                        .and_then(|ids| visitor(shard_byte, ids)),
                };
                if let Err(error) = result {
                    first_error.get_or_insert(error);
                }
            }
            first_error.map_or(Ok(()), Err)
        })
    }

    fn block_shard_ids(&self, shard_byte: u8, shard: &Path) -> io::Result<Vec<BlockId>> {
        let mut shard_ids = self.directory_block_ids(shard, shard_byte, None)?;
        if self.shard_overflowed(shard_byte) {
            for leaf in self.overflow_leaves(shard_byte)? {
                let leaf_byte = shard_name_byte(&leaf)?;
                shard_ids.extend(self.directory_block_ids(&leaf, shard_byte, Some(leaf_byte))?);
            }
            // A racing write can leave one block in both locations: one block.
            shard_ids.sort_unstable();
            shard_ids.dedup();
        }
        Ok(shard_ids)
    }

    /// The leaf directories of an overflowed shard.
    fn overflow_leaves(&self, shard_byte: u8) -> io::Result<Vec<PathBuf>> {
        let mut leaves = Vec::new();
        for entry in self
            .vfs
            .read_directory_entries(&self.overflow_root.join(format!("{shard_byte:02x}")))?
        {
            let kind = match entry.kind {
                Some(kind) => kind,
                None => self.vfs.metadata(&entry.path)?,
            };
            if kind != FileKind::Directory {
                return Err(invalid_data(
                    "block overflow shard contains a non-directory entry",
                ));
            }
            leaves.push(entry.path);
        }
        Ok(leaves)
    }

    /// The blocks one loose directory names, temporary names skipped: a shard
    /// directory, or the overflow leaf `leaf_byte` of that shard.
    fn directory_block_ids(
        &self,
        directory: &Path,
        shard_byte: u8,
        leaf_byte: Option<u8>,
    ) -> io::Result<Vec<BlockId>> {
        let mut shard_ids = Vec::new();
        for entry in self.vfs.read_directory_entries(directory)? {
            let name = entry
                .path
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| invalid_data("block filename is not UTF-8"))?;
            if name.starts_with(".new-") {
                continue;
            }
            let hexadecimal = name
                .strip_suffix(".blk")
                .ok_or_else(|| invalid_data("block filename suffix is invalid"))?;
            let block_id = BlockId::from_hex(hexadecimal)?;
            if block_id.0[0] != shard_byte || leaf_byte.is_some_and(|leaf| block_id.0[1] != leaf) {
                return Err(invalid_data("block path does not match its identifier"));
            }
            let kind = match entry.kind {
                Some(kind) => kind,
                None => self.vfs.metadata(&entry.path)?,
            };
            if kind != FileKind::File {
                return Err(invalid_data("block path does not match its identifier"));
            }
            shard_ids.push(block_id);
        }
        shard_ids.sort_unstable();
        if shard_ids.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid_data("duplicate content block path"));
        }
        Ok(shard_ids)
    }

    pub(crate) fn plan_temporary_file(&self) -> io::Result<BlockTemporaryFilePlan> {
        let mut shards: Vec<PathBuf> = self
            .block_shard_paths()?
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        for shard in 0..=u8::MAX {
            if self.shard_overflowed(shard) {
                shards.extend(self.overflow_leaves(shard)?);
            }
        }
        let mut scanned_entries = 0_usize;
        let mut candidate = None;
        let mut more_candidates = false;
        for (index, shard_path) in shards.iter().enumerate() {
            // Streams every entry: the scan retains at most one match, so the
            // number of entries it passes needs no bound.
            let matches =
                self.vfs
                    .match_directory_prefix_bounded(shard_path, ".new-", usize::MAX, 1)?;
            scanned_entries += matches.scanned_entries;
            for path in matches.matches {
                validate_temporary_block_path(&self.root, &self.overflow_root, &path)?;
                if self.vfs.metadata(&path)? != FileKind::File {
                    return Err(invalid_data("temporary block path is not a regular file"));
                }
                let file_bytes = self
                    .vfs
                    .open(
                        &path,
                        OpenRequest {
                            read: true,
                            ..OpenRequest::default()
                        },
                    )?
                    .len()?;
                if file_bytes > MAX_BLOCK_FILE_BYTES {
                    return Err(invalid_data("temporary block file exceeds block bound"));
                }
                if candidate.is_none() {
                    candidate = Some(BlockTemporaryFileCandidate { path, file_bytes });
                } else {
                    more_candidates = true;
                }
            }
            more_candidates |= matches.has_more_matches;
            // Without a scan bound, more entries remain only after a match.
            if matches.has_more_entries {
                more_candidates = true;
                break;
            }
            if candidate.is_some() {
                more_candidates |= index + 1 < shards.len();
                break;
            }
        }
        Ok(BlockTemporaryFilePlan {
            scanned_entries: scanned_entries as u64,
            candidate,
            more_candidates,
        })
    }

    pub(crate) fn remove_temporary_file(
        &self,
        candidate: &BlockTemporaryFileCandidate,
    ) -> io::Result<u64> {
        validate_temporary_block_path(&self.root, &self.overflow_root, &candidate.path)?;
        if self.vfs.metadata(&candidate.path)? != FileKind::File {
            return Err(invalid_data("temporary block path is not a regular file"));
        }
        let file_bytes = self
            .vfs
            .open(
                &candidate.path,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )?
            .len()?;
        if file_bytes != candidate.file_bytes || file_bytes > MAX_BLOCK_FILE_BYTES {
            return Err(invalid_data("temporary block file size changed"));
        }
        self.vfs.remove_file(&candidate.path)?;
        sync_directory_barrier(
            self.vfs.as_ref(),
            candidate.path.parent().expect("validated shard parent"),
        )?;
        self.note_loose_mutation();
        Ok(file_bytes)
    }

    fn block_shard_paths(&self) -> io::Result<Vec<(u8, PathBuf)>> {
        let bounded = self.vfs.read_directory_bounded(&self.root, 257)?;
        if bounded.has_more || bounded.entries.len() > 256 {
            return Err(invalid_data("block shard count exceeds 256"));
        }
        let mut shards = Vec::with_capacity(bounded.entries.len());
        for path in bounded.entries {
            if self.vfs.metadata(&path)? != FileKind::Directory {
                return Err(invalid_data("block root contains a non-directory entry"));
            }
            let shard_name = path
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| invalid_data("block shard name is not UTF-8"))?;
            if shard_name.len() != 2 {
                return Err(invalid_data("block shard name is not canonical"));
            }
            let shard = (hex_nibble(shard_name.as_bytes()[0])? << 4)
                | hex_nibble(shard_name.as_bytes()[1])?;
            shards.push((shard, path));
        }
        shards.sort_by_key(|(shard, _)| *shard);
        if shards.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(invalid_data("duplicate block shard path"));
        }
        Ok(shards)
    }

    pub(crate) fn remove_blocks(&self, block_ids: &[BlockId]) -> io::Result<BlockRemovalMetrics> {
        {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| io::Error::other("pending block set poisoned"))?;
            for block_id in block_ids {
                pending.remove(*block_id);
            }
            self.sync_pending_count(&pending);
        }
        let mut by_shard: BTreeMap<u8, Vec<BlockId>> = BTreeMap::new();
        for block_id in block_ids {
            by_shard.entry(block_id.0[0]).or_default().push(*block_id);
        }
        let mut metrics = BlockRemovalMetrics::default();
        for (_, ids) in by_shard {
            // Pending-only blocks never created the shard directory; syncing
            // it would fail closed on a directory that does not exist.
            let mut removed_file = false;
            for &id in &ids {
                if let LooseRemoval::Unlinked { bytes } =
                    self.unlink_loose_noting_absent(id, &mut Vec::new())?
                {
                    metrics.bytes_removed = metrics
                        .bytes_removed
                        .checked_add(bytes)
                        .ok_or_else(|| invalid_data("removed block byte count overflow"))?;
                    removed_file = true;
                }
                metrics.blocks_removed = metrics
                    .blocks_removed
                    .checked_add(1)
                    .ok_or_else(|| invalid_data("removed block count overflow"))?;
            }
            if removed_file {
                self.sync_block_shard(ids[0])?;
                self.note_loose_mutation();
            }
        }
        Ok(metrics)
    }

    /// One online-GC deletion hold's unit (docs/TOFUDB_ONLINE_GC.md, "One
    /// file per deletion hold"): `remove_blocks` for a single block, without
    /// the shard barrier, which the caller runs off the authority mutex once
    /// per shard (`sync_block_shard`). A crash before that barrier can only
    /// bring back the file: garbage that later epochs confirm again, or a
    /// loose copy of a block a published segment holds. Before any error
    /// returns, `absent` holds the block when this call unlinked its file,
    /// found it missing, or failed an unlink after which the file is gone: a
    /// later fresh write can recreate exactly that name (rule S10).
    pub(crate) fn remove_block_noting_absent(
        &self,
        id: BlockId,
        absent: &mut Vec<BlockId>,
    ) -> io::Result<LooseRemoval> {
        {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| io::Error::other("pending block set poisoned"))?;
            pending.remove(id);
            self.sync_pending_count(&pending);
        }
        let removed = self.unlink_loose_noting_absent(id, absent)?;
        if !matches!(removed, LooseRemoval::Kept) {
            self.note_loose_mutation_quiet();
        }
        Ok(removed)
    }

    /// Makes the unlinks in `id`'s shard directory, and in the overflow leaves
    /// of its shard, durable.
    pub(crate) fn sync_block_shard(&self, id: BlockId) -> io::Result<()> {
        sync_directory_barrier(self.vfs.as_ref(), &self.root.join(&id.to_hex()[..2]))?;
        self.sync_overflow_leaves(id.0[0])
    }

    fn unlink_loose_noting_absent(
        &self,
        id: BlockId,
        absent: &mut Vec<BlockId>,
    ) -> io::Result<LooseRemoval> {
        // A block that was only ever staged (pending) has no loose file; the
        // caller's removal of its in-memory copy already retired it, so a
        // missing file is not an error. An overflowed shard can hold a copy in
        // both locations, and every copy goes: once this call unlinked one, a
        // fresh write may recreate that name, so `absent` holds the block.
        let mut unlinked_bytes = None;
        let locations = [
            Some(self.path(id)),
            self.shard_overflowed(id.0[0])
                .then(|| self.overflow_path(id)),
        ];
        for path in locations.iter().flatten() {
            let file = match self.vfs.open(
                path,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            ) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    if unlinked_bytes.is_some() {
                        absent.push(id);
                    }
                    return Err(error);
                }
            };
            let bytes = match file.len() {
                Ok(bytes) => bytes,
                Err(error) => {
                    if unlinked_bytes.is_some() {
                        absent.push(id);
                    }
                    return Err(error);
                }
            };
            if let Err(error) = self.vfs.remove_file(path) {
                let remains = locations
                    .iter()
                    .flatten()
                    .any(|location| matches!(self.vfs.metadata(location), Ok(FileKind::File)));
                if unlinked_bytes.is_some() || !remains {
                    absent.push(id);
                }
                return Err(error);
            }
            if *path != self.path(id) {
                self.note_unbarriered_overflow_leaf(id);
            }
            unlinked_bytes = Some(unlinked_bytes.unwrap_or(0_u64).saturating_add(bytes));
        }
        absent.push(id);
        let removal = match unlinked_bytes {
            Some(bytes) => LooseRemoval::Unlinked { bytes },
            None => LooseRemoval::Missing,
        };
        self.cache
            .write()
            .map_err(|_| io::Error::other("block cache lock was poisoned"))?
            .remove(id);
        Ok(removal)
    }

    pub(crate) fn block_file_bytes(&self, block_id: BlockId) -> io::Result<u64> {
        // A staged payload has no loose file yet; its encoded length is
        // deterministic, so size-derived planning (payload compaction victim
        // budgets) works on pending blocks exactly as on materialized ones.
        if let Some(payload) = self.pending_payload(block_id)? {
            return Ok((HEADER_BYTES + payload.len() + FOOTER_BYTES) as u64);
        }
        self.open_loose_file(block_id)?.len()
    }
}

/// Off-lock pre-built `TDBSEG01` payload segment batch awaiting 3-phase
/// catalog adoption (DB-5 deferred spill and off-lock overlay merge). Protected
/// against online GC for its full lifetime; dropping an unadopted batch defers
/// segment retirement so zero orphan segment files accumulate.
pub(crate) struct PackedSegmentBatch {
    blocks: Arc<BlockStore>,
    pub(crate) references: Vec<PayloadSegmentReference>,
    pub(crate) packed_ids: BTreeSet<BlockId>,
    pub(crate) payloads: Vec<(BlockId, Arc<Vec<u8>>)>,
    segment_ids: Vec<Uuid>,
    adopted: bool,
}

impl PackedSegmentBatch {
    pub(crate) fn mark_adopted(&mut self) {
        self.adopted = true;
    }
}

impl Drop for PackedSegmentBatch {
    fn drop(&mut self) {
        if !self.adopted {
            if let Ok(store) = self.blocks.payload_segment_store() {
                for segment_id in &self.segment_ids {
                    let _ = store.defer_segment_retirement(*segment_id);
                }
            }
        }
        if let Ok(mut protected) = self.blocks.external_protected_segments.lock() {
            for segment_id in &self.segment_ids {
                protected.remove(segment_id);
            }
        }
    }
}

/// A temporary name directly inside a shard directory of `root`, or inside an
/// overflow leaf of `overflow_root`.
fn validate_temporary_block_path(root: &Path, overflow_root: &Path, path: &Path) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| invalid_data("temporary block path escaped its shard"))?;
    let shard = if directory.parent() == Some(root) {
        directory
    } else if directory.parent().and_then(Path::parent) == Some(overflow_root) {
        shard_name_byte(directory)
            .map_err(|_| invalid_data("temporary block shard is malformed"))?;
        directory.parent().expect("a leaf has its shard")
    } else {
        return Err(invalid_data("temporary block path escaped its shard"));
    };
    shard_name_byte(shard).map_err(|_| invalid_data("temporary block shard is malformed"))?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| invalid_data("temporary block filename is malformed"))?;
    // Exactly the names engine writers leave in a shard: a loose-block
    // writer's staging file, or an at-rest re-encryption rename's.
    if !is_hyphenated_temporary_name(name, TEMPORARY_BLOCK_PREFIX)
        && !crate::at_rest::is_reencrypt_temporary_name(name)
    {
        return Err(invalid_data("temporary block filename is malformed"));
    }
    Ok(())
}

/// Loose-block writers stage each file under this prefix in its shard, sync
/// it and rename it into place.
const TEMPORARY_BLOCK_PREFIX: &str = ".new-";

fn new_temporary_block_path(shard: &Path) -> PathBuf {
    shard.join(temporary_block_file_name(Uuid::new_v4()))
}

/// The staging name of a loose-block write; collectors accept exactly this
/// spelling (`validate_temporary_block_path`).
pub(crate) fn temporary_block_file_name(identifier: Uuid) -> String {
    hyphenated_temporary_name(TEMPORARY_BLOCK_PREFIX, identifier)
}

/// Whether the sorted `merged` IDs are exactly the union of the sorted `base`
/// IDs and the strictly ascending `added` IDs (which may overlap `base`).
fn is_exact_union(
    merged: impl Iterator<Item = BlockId>,
    base: impl Iterator<Item = BlockId>,
    added: &[BlockId],
) -> bool {
    if added.windows(2).any(|pair| pair[0] >= pair[1]) {
        return false;
    }
    let mut base = base.peekable();
    let mut added = added.iter().copied().peekable();
    for id in merged {
        let in_base = base.next_if_eq(&id).is_some();
        let in_added = added.next_if_eq(&id).is_some();
        if !in_base && !in_added {
            return false;
        }
    }
    base.peek().is_none() && added.peek().is_none()
}

fn validate_open_segment(
    segment: &PayloadSegment,
    reference: &PayloadSegmentReference,
) -> io::Result<()> {
    let metadata = segment.metadata();
    if metadata.segment_id != reference.segment_id
        || metadata.block_count != reference.block_count
        || metadata.payload_bytes != reference.payload_bytes
        || metadata.file_bytes != reference.file_bytes
        || segment.first_block_id() != reference.first_block_id
        || segment.last_block_id() != reference.last_block_id
    {
        return Err(invalid_data(
            "payload segment differs from its manifest witness",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "block_loose_batch_tests.rs"]
mod loose_batch_tests;

#[cfg(test)]
#[path = "block_packed_filter_tests.rs"]
mod packed_filter_tests;

#[cfg(test)]
#[path = "block_overflow_tests.rs"]
mod overflow_tests;

#[cfg(test)]
mod tests;

/// Immutable metadata-source selection copied only from the selected manifest.
/// It never enumerates another currently installed root or proves existence.
pub(crate) struct HistoryPayloadMetadataSelection {
    payload_root_id: Option<BlockId>,
    index_ids: Vec<BlockId>,
}
impl HistoryPayloadMetadataSelection {
    pub(crate) fn capture(
        manifest: &crate::history::HistoryManifest,
        maximum_snapshot_bytes: u64,
    ) -> io::Result<Self> {
        let count = manifest
            .segments
            .iter()
            .filter(|entry| entry.payload_index_block_id.is_some())
            .count()
            .checked_add(manifest.manifest_page_ids.len())
            .ok_or_else(|| invalid_data("history metadata count overflow"))?;
        let resident_bytes = |capacity: usize| -> Option<u64> {
            capacity
                .checked_mul(std::mem::size_of::<BlockId>())?
                .checked_add(std::mem::size_of::<Self>())?
                .try_into()
                .ok()
        };
        if resident_bytes(count).is_none_or(|bytes| bytes > maximum_snapshot_bytes) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "GC metadata selection exceeds workspace budget",
            ));
        }
        let mut index_ids = Vec::new();
        index_ids.try_reserve_exact(count).map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "GC metadata selection allocation unavailable",
            )
        })?;
        if resident_bytes(index_ids.capacity()).is_none_or(|bytes| bytes > maximum_snapshot_bytes) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "GC metadata selection exceeds workspace budget",
            ));
        }
        index_ids.extend(manifest.manifest_page_ids.iter().copied());
        index_ids.extend(
            manifest
                .segments
                .iter()
                .filter_map(|entry| entry.payload_index_block_id),
        );
        Ok(Self {
            payload_root_id: manifest.payload_index_root_id,
            index_ids,
        })
    }
    #[cfg(test)]
    pub(crate) fn resident_bytes(&self) -> u64 {
        (std::mem::size_of::<Self>() + self.index_ids.capacity() * std::mem::size_of::<BlockId>())
            as u64
    }
}
