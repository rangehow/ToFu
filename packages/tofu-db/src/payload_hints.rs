//! Reconstructible positive hints for payload-segment point reads across opens.
//!
//! A hint only orders a verified read. It never proves presence or absence,
//! cannot name a segment outside CONTROL's current catalog, and every payload
//! still passes the segment's CRC/content-hash checks. Missing, stale, torn or
//! unwritable cache files leave the ordinary catalog lookup authoritative.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::Path;

use uuid::Uuid;

use crate::block::BlockId;
use crate::payload_manifest::{PayloadManifest, PayloadSegmentReference};
use crate::vfs::{OpenRequest, Vfs};

const MAGIC: &[u8; 8] = b"TDBHNT01";
const CACHE_FILE: &str = "payload-read-hints.cache";
const TEMP_FILE: &str = "payload-read-hints.cache.tmp";
const ENTRY_BYTES: usize = 32 + 16;
const HEADER_BYTES: usize = 12;
const CHECKSUM_BYTES: usize = 32;
const MAX_ENTRIES: usize = crate::generated_tofudb_ir::MAX_PERSISTED_PAYLOAD_HINTS;
const MAX_FILE_BYTES: usize = HEADER_BYTES + MAX_ENTRIES * ENTRY_BYTES + CHECKSUM_BYTES;

pub(crate) struct PayloadHints {
    // A freshly packed index is already in strictly increasing ID order.
    // Keep it directly searchable in FIFO order. Subsequent admissions
    // go into the unordered suffix, without rebuilding the saved prefix.
    sorted: VecDeque<(BlockId, Uuid)>,
    entries: HashMap<BlockId, Uuid>,
    insertion_order: VecDeque<BlockId>,
    capacity: usize,
    dirty: bool,
}

impl PayloadHints {
    pub(crate) fn new(routing_budget_bytes: usize) -> Self {
        Self {
            sorted: VecDeque::new(),
            entries: HashMap::new(),
            insertion_order: VecDeque::new(),
            // Reserve a small share of the existing probe-sized routing budget.
            // Account conservatively for the index and the eviction queue.
            capacity: (routing_budget_bytes / 16 / 192).min(MAX_ENTRIES),
            dirty: false,
        }
    }

    pub(crate) fn resize(&mut self, routing_budget_bytes: usize) {
        let previous = self.capacity;
        self.capacity = (routing_budget_bytes / 16 / 192).min(MAX_ENTRIES);
        self.evict();
        if self.capacity < previous {
            self.sorted.shrink_to_fit();
            self.entries.shrink_to_fit();
            self.insertion_order.shrink_to_fit();
        }
    }

    pub(crate) fn resize_with_saved(&mut self, root: &Path, vfs: &dyn Vfs, budget: usize) {
        let capacity = (budget / 16 / 192).min(MAX_ENTRIES);
        if capacity <= self.capacity {
            self.resize(budget);
            return;
        }
        // The launch probe runs after the minimal open. Re-admit saved hints
        // under its larger budget, keeping this open's recent reads newest.
        let mut expanded = Self::load(root, vfs, budget);
        for (id, segment) in self.ordered() {
            expanded.remember(id, segment);
        }
        *self = expanded;
    }

    fn len(&self) -> usize {
        self.sorted.len() + self.entries.len()
    }

    fn ordered(&self) -> impl Iterator<Item = (BlockId, Uuid)> + '_ {
        self.sorted.iter().copied().chain(
            self.insertion_order
                .iter()
                .map(|id| (*id, self.entries[id])),
        )
    }

    fn segment_id(&self, id: BlockId) -> Option<Uuid> {
        self.entries.get(&id).copied().or_else(|| {
            let slot = self
                .sorted
                .binary_search_by(|entry| entry.0.cmp(&id))
                .ok()?;
            Some(self.sorted[slot].1)
        })
    }

    fn evict(&mut self) {
        while self.len() > self.capacity {
            if self.sorted.pop_front().is_some() {
                if self.sorted.is_empty() {
                    self.sorted = VecDeque::new();
                }
            } else if let Some(id) = self.insertion_order.pop_front() {
                self.entries.remove(&id);
            }
            self.dirty = true;
        }
    }

    pub(crate) fn remember(&mut self, id: BlockId, segment_id: Uuid) {
        if self.capacity == 0 {
            return;
        }
        if let Ok(slot) = self.sorted.binary_search_by(|entry| entry.0.cmp(&id)) {
            let previous = &mut self.sorted[slot].1;
            self.dirty |= *previous != segment_id;
            *previous = segment_id;
            return;
        }
        match self.entries.insert(id, segment_id) {
            None => self.insertion_order.push_back(id),
            Some(previous) if previous == segment_id => return,
            Some(_) => {}
        }
        self.dirty = true;
        self.evict();
    }

    pub(crate) fn candidate(
        &self,
        id: BlockId,
        manifest: &PayloadManifest,
    ) -> Option<PayloadSegmentReference> {
        let segment_id = self.segment_id(id)?;
        manifest
            .segments
            .iter()
            .find(|reference| reference.segment_id == segment_id && reference.may_contain(id))
            .copied()
    }

    pub(crate) fn load(root: &Path, vfs: &dyn Vfs, budget: usize) -> Self {
        let mut hints = Self::new(budget);
        let read = || -> io::Result<Vec<u8>> {
            let mut file = vfs.open(
                &root.join(CACHE_FILE),
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )?;
            file.read_all(MAX_FILE_BYTES)
        };
        // Cache I/O or format failures cannot fail an authority open.
        if let Ok(bytes) = read() {
            hints.decode(&bytes);
        }
        hints
    }

    fn decode(&mut self, bytes: &[u8]) {
        if bytes.len() < HEADER_BYTES + CHECKSUM_BYTES || &bytes[..8] != MAGIC {
            return;
        }
        let Ok(count_bytes): Result<[u8; 4], _> = bytes[8..12].try_into() else {
            return;
        };
        let count = u32::from_le_bytes(count_bytes) as usize;
        if count > MAX_ENTRIES || bytes.len() != HEADER_BYTES + count * ENTRY_BYTES + CHECKSUM_BYTES
        {
            return;
        }
        let end = bytes.len() - CHECKSUM_BYTES;
        if blake3::hash(&bytes[..end]).as_bytes() != &bytes[end..] {
            return;
        }
        let entries = bytes[HEADER_BYTES..end].as_chunks::<ENTRY_BYTES>().0;
        // The cache is FIFO, so sorting would change eviction. A strict
        // order proof also excludes duplicates before we trim to capacity.
        let sorted = entries.windows(2).all(|pair| pair[0][..32] < pair[1][..32]);
        let admitted = count.min(self.capacity);
        let selected = if sorted {
            self.sorted.reserve(admitted);
            &entries[count - admitted..]
        } else {
            self.entries.reserve(admitted);
            self.insertion_order.reserve(admitted);
            entries
        };
        for entry in selected {
            let (Ok(block_bytes), Ok(uuid_bytes)): (Result<[u8; 32], _>, Result<[u8; 16], _>) =
                (entry[..32].try_into(), entry[32..].try_into())
            else {
                return;
            };
            let id = BlockId(block_bytes);
            let segment = Uuid::from_bytes(uuid_bytes);
            if sorted {
                self.sorted.push_back((id, segment));
            } else {
                self.remember(id, segment);
            }
        }
        self.dirty = false;
    }

    pub(crate) fn save(&mut self, root: &Path, vfs: &dyn Vfs) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let mut bytes =
            Vec::with_capacity(HEADER_BYTES + self.len() * ENTRY_BYTES + CHECKSUM_BYTES);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(self.len() as u32).to_le_bytes());
        // Preserve admission order so reopens do not evict by hash ordering.
        for (id, segment) in self.ordered() {
            bytes.extend_from_slice(&id.0);
            bytes.extend_from_slice(segment.as_bytes());
        }
        bytes.extend_from_slice(blake3::hash(&bytes).as_bytes());
        let temporary = root.join(TEMP_FILE);
        // The engine's exclusive lease owns this one bounded scratch slot.
        match vfs.remove_file(&temporary) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let result = (|| {
            let mut file = vfs.open(
                &temporary,
                OpenRequest {
                    write: true,
                    create_new: true,
                    ..OpenRequest::default()
                },
            )?;
            file.write_all_at(0, &bytes)?;
            drop(file);
            // Reconstructible hints require no durability barrier. A power
            // loss may discard them; bounded reads/checksums reject torn data.
            vfs.rename(&temporary, &root.join(CACHE_FILE))
        })();
        if result.is_err() {
            let _ = vfs.remove_file(&temporary); // Optional cache scratch only.
        } else {
            self.dirty = false;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::RealVfs;

    #[test]
    fn checkpoint_order_uses_direct_lookup_and_keeps_fifo_after_mixed_reads() {
        let root = tempfile::tempdir().unwrap();
        let id = |n| BlockId([n; 32]);
        let original = Uuid::new_v4();
        let replacement = Uuid::new_v4();
        let mut saved = PayloadHints::new(usize::MAX);
        for n in [1, 3, 5, 7] {
            saved.remember(id(n), original);
        }
        saved.save(root.path(), &RealVfs).unwrap();
        let mut hints = PayloadHints::load(root.path(), &RealVfs, 16 * 192 * 3);
        assert_eq!(hints.sorted.len(), 3);
        assert!(hints.entries.is_empty());
        assert_eq!(hints.segment_id(id(1)), None);
        assert_eq!(hints.segment_id(id(3)), Some(original));
        assert!(hints
            .candidate(id(3), &PayloadManifest::default())
            .is_none());
        hints.remember(id(3), original);
        assert!(!hints.dirty);
        hints.remember(id(5), replacement);
        hints.remember(id(2), original);
        hints.remember(id(2), replacement);
        assert_eq!(hints.segment_id(id(3)), None);
        assert_eq!(hints.segment_id(id(5)), Some(replacement));
        hints.save(root.path(), &RealVfs).unwrap();
        let mut reloaded = PayloadHints::load(root.path(), &RealVfs, 16 * 192 * 3);
        assert_eq!(
            reloaded.ordered().collect::<Vec<_>>(),
            [
                (id(5), replacement),
                (id(7), original),
                (id(2), replacement)
            ]
        );
        reloaded.remember(id(9), original);
        assert_eq!(reloaded.segment_id(id(5)), None);
        assert_eq!(reloaded.segment_id(id(2)), Some(replacement));
        hints.resize(0);
        assert_eq!(hints.len(), 0);
        assert_eq!(hints.sorted.capacity(), 0);
        assert_eq!(hints.entries.capacity(), 0);
        assert_eq!(hints.insertion_order.capacity(), 0);
    }

    #[test]
    fn duplicate_ids_in_a_checksummed_cache_follow_fifo_admission() {
        let id = |n| BlockId([n; 32]);
        let original = Uuid::new_v4();
        let replacement = Uuid::new_v4();
        let mut encoded = MAGIC.to_vec();
        encoded.extend_from_slice(&4u32.to_le_bytes());
        for (n, segment) in [
            (1, original),
            (2, original),
            (2, replacement),
            (3, original),
        ] {
            encoded.extend_from_slice(&id(n).0);
            encoded.extend_from_slice(segment.as_bytes());
        }
        encoded.extend_from_slice(blake3::hash(&encoded).as_bytes());
        let mut hints = PayloadHints::new(16 * 192 * 3);
        hints.decode(&encoded);
        assert_eq!(
            hints.ordered().collect::<Vec<_>>(),
            [(id(1), original), (id(2), replacement), (id(3), original)]
        );
        assert!(!hints.dirty);
    }

    #[test]
    fn hints_are_bounded_and_torn_cache_is_discarded() {
        let root = tempfile::tempdir().unwrap();
        let mut hints = PayloadHints::new(16 * 192 * 2);
        let segment = Uuid::new_v4();
        for n in 0..3 {
            hints.remember(BlockId([n; 32]), segment);
        }
        assert_eq!(hints.len(), 2);
        assert_eq!(hints.segment_id(BlockId([0; 32])), None);
        hints.save(root.path(), &RealVfs).unwrap();
        let loaded = PayloadHints::load(root.path(), &RealVfs, 16 * 192 * 2);
        assert!(loaded.ordered().eq(hints.ordered()));
        let path = root.path().join(CACHE_FILE);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[HEADER_BYTES] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(
            PayloadHints::load(root.path(), &RealVfs, usize::MAX).len(),
            0
        );
    }

    #[test]
    fn launch_budget_growth_recovers_saved_hints_and_keeps_recent_reads() {
        let root = tempfile::tempdir().unwrap();
        let segment = Uuid::new_v4();
        let mut hints = PayloadHints::new(16 * 192 * 4);
        for n in 0..4 {
            hints.remember(BlockId([n; 32]), segment);
        }
        hints.save(root.path(), &RealVfs).unwrap();
        let mut lean = PayloadHints::load(root.path(), &RealVfs, 16 * 192);
        lean.remember(BlockId([4; 32]), segment);
        lean.resize_with_saved(root.path(), &RealVfs, 16 * 192 * 4);
        assert_eq!(lean.len(), 4);
        assert_eq!(lean.segment_id(BlockId([4; 32])), Some(segment));
        assert_eq!(lean.segment_id(BlockId([1; 32])), Some(segment));
        assert_eq!(lean.segment_id(BlockId([0; 32])), None);
        lean.resize_with_saved(root.path(), &RealVfs, 0);
        assert_eq!(lean.len(), 0);
    }

    #[test]
    fn failed_optional_save_preserves_previous_cache() {
        let root = tempfile::tempdir().unwrap();
        let mut hints = PayloadHints::new(16 * 192);
        let segment = Uuid::new_v4();
        hints.remember(BlockId([0; 32]), segment);
        hints.save(root.path(), &RealVfs).unwrap();
        hints.remember(BlockId([1; 32]), segment);
        // A non-file scratch path forces an I/O error even under root.
        std::fs::create_dir(root.path().join(TEMP_FILE)).unwrap();
        assert!(hints.save(root.path(), &RealVfs).is_err());
        let saved = PayloadHints::load(root.path(), &RealVfs, 16 * 192);
        assert_eq!(saved.segment_id(BlockId([0; 32])), Some(segment));
        assert_eq!(hints.segment_id(BlockId([1; 32])), Some(segment));
    }

    #[test]
    fn another_catalog_never_accepts_a_stale_hint() {
        let mut hints = PayloadHints::new(usize::MAX);
        let id = BlockId([7; 32]);
        hints.remember(id, Uuid::new_v4());
        assert!(hints.candidate(id, &PayloadManifest::default()).is_none());
        hints.resize(0);
        assert_eq!(hints.len(), 0);
    }
}
