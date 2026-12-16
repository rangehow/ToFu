//! Content-addressed history manifest pages. Leaves retain versions 1–4;
//! version 5 joins ordered children without a lifetime segment-count ceiling.
//! Publication writes children before parents and CONTROL remains the commit.

use super::*;
use crate::block::BlockStore;
use std::collections::BTreeSet;

const PAGED_MANIFEST_VERSION: u32 = 5;
// magic, version, checkpoint sequence/hash, segment count, root presence/id,
// child count. The fixed-size absent root keeps framing unambiguous.
const PAGED_HEADER_BYTES: usize = 8 + 4 + 8 + 32 + 8 + 1 + 32 + 4;
const CHILDREN_PER_PAGE: usize = (HISTORY_SEGMENT_MAX_BYTES - PAGED_HEADER_BYTES) / 32;
// A writer-built tree fans out by at least two; 64 levels already exceed the
// u64 sequence space. This is a malformed-format recursion guard, not admission.
const MAX_MANIFEST_DEPTH: usize = u64::BITS as usize;

/// See [`HistoryManifest::page_references`].
pub(crate) struct ManifestPageReferences {
    pub child_pages: Vec<BlockId>,
    pub segments: Vec<HistorySegmentReference>,
    pub payload_index_root_id: Option<BlockId>,
}

#[derive(Clone, Copy)]
struct PageReference {
    id: BlockId,
    segment_count: u64,
    checkpoint_sequence: u64,
    checkpoint_hash: [u8; 32],
}

impl HistoryManifest {
    /// Encode all immutable pages in child-before-parent order. No I/O runs
    /// during preparation; a failed publication cannot expose an incomplete root.
    pub(crate) fn encode_pages(&mut self) -> io::Result<Vec<Vec<u8>>> {
        self.encode_pages_with_bounds(
            if self.payload_index_root_id.is_some() {
                MAX_INDEXED_HISTORY_SEGMENTS
            } else {
                MAX_HISTORY_SEGMENTS
            },
            CHILDREN_PER_PAGE,
        )
    }

    #[cfg(test)]
    pub(crate) fn encode_test_pages(&mut self) -> io::Result<Vec<Vec<u8>>> {
        self.encode_pages_with_bounds(2, 2)
    }

    fn encode_pages_with_bounds(
        &mut self,
        segments_per_page: usize,
        children_per_page: usize,
    ) -> io::Result<Vec<Vec<u8>>> {
        self.validate_chain(false)?;
        if segments_per_page == 0 || children_per_page < 2 {
            return Err(invalid_input("invalid history page fanout"));
        }
        let mut pages = Vec::new();
        let mut level = Vec::new();
        // Leaves are aligned to absolute sequence ranges
        // ([anchor*cap+1, (anchor+1)*cap] sequences), not to positions in
        // the retained window. Front-trimming any number of segments
        // changes only the leaf holding the trim point, and appending
        // grows only the last leaf, so every other leaf keeps its content
        // address across slices (DB-4: a front-cut slice must not rewrite
        // the whole manifest). Each segment spans at least one sequence,
        // so an aligned leaf never holds more than `segments_per_page`
        // segments and stays within the same encoded bound as before.
        let cap = segments_per_page as u64;
        let mut start = 0;
        while start < self.segments.len() {
            let anchor = self.segments[start].first_sequence.saturating_sub(1) / cap;
            let mut end = start + 1;
            while end < self.segments.len()
                && self.segments[end].first_sequence.saturating_sub(1) / cap == anchor
            {
                end += 1;
            }
            let segments = &self.segments[start..end];
            start = end;
            let last = segments
                .last()
                .ok_or_else(|| invalid_input("empty history manifest leaf"))?;
            let leaf = HistoryManifest {
                checkpoint_sequence: last.last_sequence,
                checkpoint_hash: last.terminal_hash,
                payload_index_root_id: self.payload_index_root_id,
                manifest_page_ids: Vec::new(),
                segments: segments.to_vec(),
            };
            let encoded = leaf.encode()?;
            level.push(PageReference {
                id: BlockId::for_payload(&encoded),
                segment_count: segments
                    .len()
                    .try_into()
                    .map_err(|_| invalid_input("history segment count overflow"))?,
                checkpoint_sequence: leaf.checkpoint_sequence,
                checkpoint_hash: leaf.checkpoint_hash,
            });
            pages.push(encoded);
        }
        while level.len() > 1 {
            let mut next = Vec::new();
            for children in level.chunks(children_per_page) {
                if children.len() == 1 {
                    next.push(children[0]);
                    continue;
                }
                let last = children
                    .last()
                    .ok_or_else(|| invalid_input("empty history manifest page"))?;
                let count = children.iter().try_fold(0_u64, |count, child| {
                    count
                        .checked_add(child.segment_count)
                        .ok_or_else(|| invalid_input("history segment count overflow"))
                })?;
                let mut encoded = Vec::with_capacity(PAGED_HEADER_BYTES + children.len() * 32);
                encoded.extend_from_slice(MANIFEST_MAGIC);
                encoded.extend_from_slice(&PAGED_MANIFEST_VERSION.to_le_bytes());
                encoded.extend_from_slice(&last.checkpoint_sequence.to_le_bytes());
                encoded.extend_from_slice(&last.checkpoint_hash);
                encoded.extend_from_slice(&count.to_le_bytes());
                encoded.push(u8::from(self.payload_index_root_id.is_some()));
                encoded
                    .extend_from_slice(&self.payload_index_root_id.unwrap_or(BlockId([0; 32])).0);
                encoded.extend_from_slice(&(children.len() as u32).to_le_bytes());
                for child in children {
                    encoded.extend_from_slice(&child.id.0);
                }
                if encoded.len() > HISTORY_SEGMENT_MAX_BYTES {
                    return Err(invalid_input("history manifest page exceeds block bound"));
                }
                next.push(PageReference {
                    id: BlockId::for_payload(&encoded),
                    segment_count: count,
                    checkpoint_sequence: last.checkpoint_sequence,
                    checkpoint_hash: last.checkpoint_hash,
                });
                pages.push(encoded);
            }
            level = next;
        }
        // Every page except the final root is a retained metadata dependency.
        self.manifest_page_ids = pages[..pages.len() - 1]
            .iter()
            .map(|bytes| BlockId::for_payload(bytes))
            .collect();
        Ok(pages)
    }

    /// Stores this manifest, skipping pages whose content address is
    /// already in `present` (the previous manifest's durable page set:
    /// membership proves the block was synced-loose before that
    /// publication's CONTROL commit, and content addressing proves it is
    /// this exact page). A front-trim slice therefore writes only the
    /// changed leaf and its ancestor path instead of the whole manifest,
    /// at any backlog size. Pages are still published child-before-parent
    /// and CONTROL remains the commit point, exactly as in `store`.
    pub(crate) fn store_skipping_present(
        &mut self,
        blocks: &BlockStore,
        present: &BTreeSet<BlockId>,
    ) -> io::Result<BlockId> {
        let pages = self.encode_pages()?;
        Self::publish_pages_skipping_present(&pages, blocks, present)
    }

    /// `publish_pages` minus the pages already durable under `present`.
    /// Returns the root (last page) ID either way.
    pub(crate) fn publish_pages_skipping_present(
        pages: &[Vec<u8>],
        blocks: &BlockStore,
        present: &BTreeSet<BlockId>,
    ) -> io::Result<BlockId> {
        let mut root = None;
        for page in pages {
            let id = BlockId::for_payload(page);
            root = Some(if present.contains(&id) {
                id
            } else {
                blocks.put_loose(page)?
            });
        }
        root.ok_or_else(|| invalid_input("history manifest has no pages"))
    }

    #[cfg(test)]
    pub(crate) fn publish_pages(pages: &[Vec<u8>], blocks: &BlockStore) -> io::Result<BlockId> {
        let mut root = None;
        for page in pages {
            root = Some(blocks.put_loose(page)?);
        }
        root.ok_or_else(|| invalid_input("history manifest has no pages"))
    }

    /// The blocks one stored manifest page names, for graph copies
    /// (`backup_copy`): the child pages of a paged page, or the segments of a
    /// leaf page, and the payload routing root both carry. Whole-manifest
    /// witnesses (segment counts, the chain) stay with `load`, which a copy
    /// runs on the destination once every page is there.
    pub(crate) fn page_references(encoded: &[u8]) -> io::Result<ManifestPageReferences> {
        if encoded.len() < 12
            || encoded.len() > HISTORY_SEGMENT_MAX_BYTES
            || &encoded[..8] != MANIFEST_MAGIC
        {
            return Err(invalid_data(
                "history manifest page identity or size mismatch",
            ));
        }
        let version = read_u32_le(
            encoded,
            8,
            "history manifest page identity or size mismatch",
        )?;
        if version != PAGED_MANIFEST_VERSION {
            let leaf = Self::decode(encoded)?;
            return Ok(ManifestPageReferences {
                child_pages: Vec::new(),
                segments: leaf.segments,
                payload_index_root_id: leaf.payload_index_root_id,
            });
        }
        if encoded.len() < PAGED_HEADER_BYTES {
            return Err(invalid_data("truncated paged history manifest"));
        }
        let root = BlockId(read_array(encoded, 61, "truncated paged history manifest")?);
        let payload_index_root_id = match encoded[60] {
            0 if root == BlockId([0; 32]) => None,
            1 => Some(root),
            _ => return Err(invalid_data("invalid paged history payload root presence")),
        };
        let children = read_u32_le(encoded, 93, "truncated paged history manifest")? as usize;
        if !(2..=CHILDREN_PER_PAGE).contains(&children)
            || encoded.len() != PAGED_HEADER_BYTES + children * 32
        {
            return Err(invalid_data("invalid paged history manifest bounds"));
        }
        Ok(ManifestPageReferences {
            child_pages: encoded[PAGED_HEADER_BYTES..]
                .as_chunks::<32>()
                .0
                .iter()
                .map(|raw| BlockId(*raw))
                .collect(),
            segments: Vec::new(),
            payload_index_root_id,
        })
    }

    /// Read exactly the selected root and all authenticated children. A missing,
    /// reordered, corrupt or duplicate child fails the entire recovery/GC walk.
    pub(crate) fn load(
        root: BlockId,
        mut read: impl FnMut(BlockId) -> io::Result<Vec<u8>>,
    ) -> io::Result<Self> {
        let mut seen = BTreeSet::new();
        Self::load_page(root, &mut read, &mut seen, 0)
    }

    fn load_page(
        id: BlockId,
        read: &mut impl FnMut(BlockId) -> io::Result<Vec<u8>>,
        seen: &mut BTreeSet<BlockId>,
        depth: usize,
    ) -> io::Result<Self> {
        if depth >= MAX_MANIFEST_DEPTH || !seen.insert(id) {
            return Err(invalid_data(
                "history manifest page cycle, duplicate or depth overflow",
            ));
        }
        let encoded = read(id)?;
        if encoded.len() < 12
            || encoded.len() > HISTORY_SEGMENT_MAX_BYTES
            || BlockId::for_payload(&encoded) != id
            || &encoded[..8] != MANIFEST_MAGIC
        {
            return Err(invalid_data(
                "history manifest page identity or size mismatch",
            ));
        }
        let version = read_u32_le(
            &encoded,
            8,
            "history manifest page identity or size mismatch",
        )?;
        if version != PAGED_MANIFEST_VERSION {
            return Self::decode(&encoded);
        }
        if encoded.len() < PAGED_HEADER_BYTES {
            return Err(invalid_data("truncated paged history manifest"));
        }
        let checkpoint_sequence = read_u64_le(&encoded, 12, "truncated paged history manifest")?;
        let checkpoint_hash: [u8; 32] =
            read_array(&encoded, 20, "truncated paged history manifest")?;
        let count = read_u64_le(&encoded, 52, "truncated paged history manifest")?;
        let root = BlockId(read_array(
            &encoded,
            61,
            "truncated paged history manifest",
        )?);
        let payload_index_root_id = match encoded[60] {
            0 if root == BlockId([0; 32]) => None,
            1 => Some(root),
            _ => return Err(invalid_data("invalid paged history payload root presence")),
        };
        let children = read_u32_le(&encoded, 93, "truncated paged history manifest")? as usize;
        if checkpoint_sequence == 0
            || count == 0
            || count > checkpoint_sequence
            || !(2..=CHILDREN_PER_PAGE).contains(&children)
            || children as u64 > count
            || encoded.len() != PAGED_HEADER_BYTES + children * 32
        {
            return Err(invalid_data("invalid paged history manifest bounds"));
        }
        let mut manifest = HistoryManifest {
            checkpoint_sequence,
            checkpoint_hash,
            payload_index_root_id,
            manifest_page_ids: Vec::new(),
            segments: Vec::new(),
        };
        for raw in encoded[PAGED_HEADER_BYTES..].as_chunks::<32>().0 {
            let child_id = BlockId(*raw);
            let mut child = Self::load_page(child_id, read, seen, depth + 1)?;
            if child.payload_index_root_id != payload_index_root_id
                || (child.segments.len() as u64) >= count
                || manifest.segments.len() as u64 + child.segments.len() as u64 > count
            {
                return Err(invalid_data("paged history child witness mismatch"));
            }
            manifest.manifest_page_ids.push(child_id);
            manifest
                .manifest_page_ids
                .append(&mut child.manifest_page_ids);
            manifest.segments.append(&mut child.segments);
        }
        if manifest.segments.len() as u64 != count {
            return Err(invalid_data("paged history segment count mismatch"));
        }
        manifest
            .validate_chain(false)
            .map_err(|_| invalid_data("invalid paged history manifest chain"))?;
        Ok(manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn manifest(count: usize) -> HistoryManifest {
        let mut segments = Vec::new();
        let mut parent_hash = [0; 32];
        for sequence in 1..=count as u64 {
            let terminal_hash = *blake3::hash(&sequence.to_le_bytes()).as_bytes();
            segments.push(HistorySegmentReference {
                block_id: BlockId(terminal_hash),
                payload_index_block_id: Some(BlockId(parent_hash)),
                first_sequence: sequence,
                last_sequence: sequence,
                parent_hash,
                terminal_hash,
            });
            parent_hash = terminal_hash;
        }
        HistoryManifest {
            checkpoint_sequence: count as u64,
            checkpoint_hash: parent_hash,
            payload_index_root_id: Some(BlockId([7; 32])),
            manifest_page_ids: Vec::new(),
            segments,
        }
    }

    fn encoded(
        manifest: &mut HistoryManifest,
        leaf: usize,
        fanout: usize,
    ) -> (BlockId, BTreeMap<BlockId, Vec<u8>>) {
        let pages = manifest.encode_pages_with_bounds(leaf, fanout).unwrap();
        let root = BlockId::for_payload(pages.last().unwrap());
        (
            root,
            pages
                .into_iter()
                .map(|page| (BlockId::for_payload(&page), page))
                .collect(),
        )
    }

    fn load(root: BlockId, pages: &BTreeMap<BlockId, Vec<u8>>) -> io::Result<HistoryManifest> {
        HistoryManifest::load(root, |id| {
            pages
                .get(&id)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        })
    }

    #[test]
    fn history_larger_than_a_full_compact_page_roundtrips() {
        let mut source = manifest(MAX_INDEXED_HISTORY_SEGMENTS + 1);
        let (root, pages) = encoded(&mut source, MAX_INDEXED_HISTORY_SEGMENTS, CHILDREN_PER_PAGE);
        assert_eq!(pages.len(), 3);
        assert!(pages
            .values()
            .all(|bytes| bytes.len() <= HISTORY_SEGMENT_MAX_BYTES));
        let loaded = load(root, &pages).unwrap();
        assert_eq!(loaded.segments, source.segments);
        assert_eq!(loaded.checkpoint_sequence, source.checkpoint_sequence);
        assert_eq!(loaded.checkpoint_hash, source.checkpoint_hash);
        assert_eq!(loaded.manifest_page_ids.len(), 2);
    }

    #[test]
    fn unindexed_history_keeps_the_larger_leaf_capacity_then_pages() {
        let mut source = manifest(MAX_HISTORY_SEGMENTS + 1);
        source.payload_index_root_id = None;
        for segment in &mut source.segments {
            segment.payload_index_block_id = None;
        }
        let pages = source.encode_pages().unwrap();
        assert_eq!(pages.len(), 3);
        let root = BlockId::for_payload(pages.last().unwrap());
        let pages: BTreeMap<_, _> = pages
            .into_iter()
            .map(|page| (BlockId::for_payload(&page), page))
            .collect();
        assert_eq!(load(root, &pages).unwrap().segments, source.segments);
    }

    /// A graph copy walks manifest pages one at a time (`backup_copy`): every
    /// page's references, recursively, name exactly the pages and segments
    /// `load` validates, for compact leaves and paged interiors alike.
    #[test]
    fn page_references_walk_every_page_and_segment_of_a_paged_manifest() {
        for (count, leaf, fanout) in [
            (13, 2, 2),
            (40, 3, 4),
            (
                MAX_INDEXED_HISTORY_SEGMENTS + 1,
                MAX_INDEXED_HISTORY_SEGMENTS,
                CHILDREN_PER_PAGE,
            ),
        ] {
            let mut source = manifest(count);
            let (root, pages) = encoded(&mut source, leaf, fanout);
            let mut pending = vec![root];
            let mut visited_pages = BTreeSet::new();
            let mut segments = Vec::new();
            let mut routing_roots = BTreeSet::new();
            while let Some(id) = pending.pop() {
                assert!(visited_pages.insert(id), "page {id:?} reached twice");
                let references = HistoryManifest::page_references(&pages[&id]).unwrap();
                routing_roots.extend(references.payload_index_root_id);
                segments.extend(references.segments);
                pending.extend(references.child_pages.into_iter().rev());
            }
            assert_eq!(
                visited_pages,
                pages.keys().copied().collect(),
                "count={count}"
            );
            assert_eq!(segments, source.segments, "count={count}");
            assert_eq!(routing_roots, BTreeSet::from([BlockId([7; 32])]));
        }
    }

    #[test]
    fn recursive_manifest_pages_retain_every_descendant() {
        let mut source = manifest(13);
        let (root, pages) = encoded(&mut source, 2, 2);
        let loaded = load(root, &pages).unwrap();
        assert_eq!(loaded.segments, source.segments);
        let dependencies: BTreeSet<_> = loaded.manifest_page_ids.iter().copied().collect();
        assert_eq!(
            dependencies,
            pages.keys().copied().filter(|id| *id != root).collect()
        );
    }

    #[test]
    fn aligned_leaves_survive_front_trim_and_append() {
        fn leaves(pages: &BTreeMap<BlockId, Vec<u8>>) -> Vec<(u64, BlockId)> {
            let mut leaves: Vec<(u64, BlockId)> = Vec::new();
            for (id, bytes) in pages {
                let Ok(references) = HistoryManifest::page_references(bytes) else {
                    continue;
                };
                if references.child_pages.is_empty() {
                    if let Some(first) = references.segments.first() {
                        leaves.push((first.first_sequence, *id));
                    }
                }
            }
            leaves.sort();
            leaves
        }
        let mut source = manifest(13);
        let (_, pages) = encoded(&mut source, 2, 2);
        let original = leaves(&pages);
        assert_eq!(original.len(), 7);

        // Trimming a non-multiple of the leaf capacity changes only the
        // first leaf; every later leaf keeps its content address.
        let mut trimmed = manifest(13);
        trimmed.segments.drain(..3);
        trimmed.checkpoint_sequence = 13;
        trimmed.checkpoint_hash = trimmed.segments.last().unwrap().terminal_hash;
        let (_, trimmed_pages) = encoded(&mut trimmed, 2, 2);
        let kept = leaves(&trimmed_pages);
        assert!(kept.len() >= 4);
        for (first_sequence, id) in &kept[1..] {
            assert!(
                original.contains(&(*first_sequence, *id)),
                "leaf at {first_sequence} kept its address after trim"
            );
        }

        // Appending grows only the last leaf; every prior leaf is stable.
        let mut appended = manifest(14);
        let (_, appended_pages) = encoded(&mut appended, 2, 2);
        let grown = leaves(&appended_pages);
        for (first_sequence, id) in &original[..original.len() - 1] {
            assert!(
                grown.contains(&(*first_sequence, *id)),
                "leaf at {first_sequence} kept its address after append"
            );
        }
    }

    #[test]
    fn skipping_present_pages_writes_only_the_changed_path() {
        use crate::vfs::{DeterministicVfs, Operation, Vfs};
        use std::path::Path;
        use std::sync::Arc;
        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let blocks = BlockStore::initialize_with_vfs(
            Path::new("/data"),
            Arc::clone(&vfs) as Arc<dyn crate::vfs::Vfs>,
        )
        .unwrap();
        let mut source = manifest(13);
        let pages = source.encode_pages_with_bounds(2, 2).unwrap();
        let present: BTreeSet<BlockId> = pages
            .iter()
            .map(|page| BlockId::for_payload(page))
            .collect();
        HistoryManifest::publish_pages(&pages, &blocks).unwrap();
        let full_writes = vfs
            .trace()
            .unwrap()
            .iter()
            .filter(|op| **op == Operation::Write)
            .count();

        // Trim and publish through the skipping path: only the changed
        // leaf and its ancestor path are written, and the root loads.
        let mut trimmed = manifest(13);
        trimmed.segments.drain(..3);
        trimmed.checkpoint_sequence = 13;
        trimmed.checkpoint_hash = trimmed.segments.last().unwrap().terminal_hash;
        let trimmed_pages = trimmed.encode_pages_with_bounds(2, 2).unwrap();
        vfs.arm_fault(None).unwrap();
        let root =
            HistoryManifest::publish_pages_skipping_present(&trimmed_pages, &blocks, &present)
                .unwrap();
        let writes = vfs
            .trace()
            .unwrap()
            .iter()
            .filter(|op| **op == Operation::Write)
            .count();
        assert!(
            writes * 2 < full_writes,
            "skipping publish wrote {writes} pages, full publish wrote {full_writes}"
        );
        let loaded = HistoryManifest::load(root, |id| blocks.get(id)).unwrap();
        assert_eq!(loaded.segments, trimmed.segments);
    }

    #[test]
    fn incomplete_or_corrupted_child_never_becomes_partial_history() {
        let mut source = manifest(7);
        let (root, pages) = encoded(&mut source, 2, 2);
        for id in pages.keys().copied().filter(|id| *id != root) {
            let mut missing = pages.clone();
            missing.remove(&id);
            let missing_err = load(root, &missing).unwrap_err();
            assert_eq!(missing_err.kind(), io::ErrorKind::NotFound, "{missing_err}");
            let mut corrupt = pages.clone();
            corrupt.get_mut(&id).unwrap()[0] ^= 1;
            let corrupt_err = load(root, &corrupt).unwrap_err();
            assert_eq!(
                corrupt_err.kind(),
                io::ErrorKind::InvalidData,
                "{corrupt_err}"
            );
            assert_eq!(
                corrupt_err.to_string(),
                "history manifest page identity or size mismatch"
            );
        }
    }

    #[test]
    fn reordered_duplicated_or_false_witness_children_fail_closed() {
        let mut source = manifest(5);
        let (root, pages) = encoded(&mut source, 2, 3);
        let original = &pages[&root];
        let mut variants: Vec<(&str, Vec<u8>, &str)> = Vec::new();
        let mut reordered = original.clone();
        reordered[PAGED_HEADER_BYTES..PAGED_HEADER_BYTES + 32]
            .copy_from_slice(&original[PAGED_HEADER_BYTES + 32..PAGED_HEADER_BYTES + 64]);
        reordered[PAGED_HEADER_BYTES + 32..PAGED_HEADER_BYTES + 64]
            .copy_from_slice(&original[PAGED_HEADER_BYTES..PAGED_HEADER_BYTES + 32]);
        variants.push((
            "reordered",
            reordered,
            "invalid paged history manifest chain",
        ));
        let mut duplicate = original.clone();
        duplicate[PAGED_HEADER_BYTES + 32..PAGED_HEADER_BYTES + 64]
            .copy_from_slice(&original[PAGED_HEADER_BYTES..PAGED_HEADER_BYTES + 32]);
        variants.push((
            "duplicate",
            duplicate,
            "history manifest page cycle, duplicate or depth overflow",
        ));
        for (label, offset, expected_message) in [
            ("version", 8, "invalid history manifest header"),
            (
                "checkpoint_sequence",
                12,
                "invalid paged history manifest bounds",
            ),
            (
                "checkpoint_hash",
                20,
                "invalid paged history manifest chain",
            ),
            ("segment_count", 52, "paged history child witness mismatch"),
            (
                "payload_root_presence",
                60,
                "invalid paged history payload root presence",
            ),
            ("child_count", 93, "invalid paged history manifest bounds"),
        ] {
            let mut corrupted = original.clone();
            corrupted[offset] ^= 1;
            variants.push((label, corrupted, expected_message));
        }
        for (label, bytes, expected_message) in variants {
            let changed = BlockId::for_payload(&bytes);
            let mut candidate = pages.clone();
            candidate.insert(changed, bytes);
            let error = load(changed, &candidate).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{label}: {error}");
            assert_eq!(error.to_string(), expected_message, "{label}");
        }
    }

    #[test]
    fn history_page_publication_survives_each_io_error_torn_write_and_lost_sync() {
        use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Operation, Vfs};
        use std::path::Path;
        use std::sync::Arc;

        let seed = Arc::new(DeterministicVfs::new(None));
        seed.create_dir(Path::new("/data")).unwrap();
        seed.sync_directory(Path::new("/")).unwrap();
        let store = BlockStore::initialize_with_vfs(Path::new("/data"), seed.clone()).unwrap();
        drop(store);
        let mut source = manifest(7);
        let pages = source.encode_test_pages().unwrap();
        let root = BlockId::for_payload(pages.last().unwrap());
        let probe = Arc::new(seed.fork_durable().unwrap());
        let store = BlockStore::open_with_vfs(Path::new("/data"), probe.clone()).unwrap();
        probe.arm_fault(None).unwrap();
        HistoryManifest::publish_pages(&pages, &store).unwrap();
        let trace = probe.trace().unwrap();
        for (index, operation) in trace.iter().enumerate() {
            let mut actions = vec![FaultAction::ErrorBefore(io::ErrorKind::Other)];
            if *operation == Operation::Write {
                actions.push(FaultAction::ShortWrite(3));
            }
            if matches!(
                operation,
                Operation::SyncData | Operation::SyncAll | Operation::SyncDirectory
            ) {
                actions.push(FaultAction::DropSync);
            }
            for action in actions {
                let vfs = Arc::new(seed.fork_durable().unwrap());
                let store = BlockStore::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
                vfs.arm_fault(Some(FaultRule {
                    operation_number: index as u64 + 1,
                    action,
                }))
                .unwrap();
                let publication = HistoryManifest::publish_pages(&pages, &store);
                drop(store);
                vfs.crash().unwrap();
                vfs.arm_fault(None).unwrap();
                let reopened = BlockStore::open_with_vfs(Path::new("/data"), vfs).unwrap();
                let recovered = HistoryManifest::load(root, |id| reopened.get(id));
                if publication.is_ok() {
                    assert_eq!(
                        recovered.unwrap().segments,
                        source.segments,
                        "successful publication lost pages at {index} {operation:?}"
                    );
                } else if reopened.get(root).is_ok() {
                    assert_eq!(
                        recovered.unwrap().segments,
                        source.segments,
                        "root became durable before children at {index} {operation:?}"
                    );
                }
            }
        }
    }
}
