//! Segment rewrite and consolidation read paths reuse one shared read handle
//! per victim segment. `PayloadSegment::get` opens the file on every call; on
//! a network/FUSE mount each `open` is a remote metadata round trip, so
//! rewriting or consolidating a segment with N retained blocks did N opens.
use super::tests::test_budget;
use super::*;
use crate::authority::AuthorityDatabase;
use crate::vfs::{
    BoundedDirectoryEntries, BoundedDirectoryMatches, DeterministicVfs, DirectoryEntry, FileKind,
    FilesystemCapacity, OpenRequest, Vfs, VfsFile, VfsPositionedReader,
};
use std::collections::HashMap;

struct PathOpenCountingVfs {
    inner: Arc<dyn Vfs>,
    opens: Mutex<HashMap<PathBuf, usize>>,
}

impl PathOpenCountingVfs {
    fn new(inner: Arc<dyn Vfs>) -> Self {
        Self {
            inner,
            opens: Mutex::new(HashMap::new()),
        }
    }

    fn reset(&self) {
        self.opens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn opens(&self, path: &Path) -> usize {
        self.opens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(path)
            .copied()
            .unwrap_or(0)
    }
}

impl Vfs for PathOpenCountingVfs {
    fn supports_buffered_wal_writes(&self) -> bool {
        self.inner.supports_buffered_wal_writes()
    }
    fn supports_concurrent_file_publication(&self) -> bool {
        self.inner.supports_concurrent_file_publication()
    }
    fn requires_double_sync_barrier(&self) -> bool {
        self.inner.requires_double_sync_barrier()
    }
    fn filesystem_capacity(&self, path: &Path) -> io::Result<FilesystemCapacity> {
        self.inner.filesystem_capacity(path)
    }
    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        *self
            .opens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(path.to_path_buf())
            .or_default() += 1;
        self.inner.open(path, request)
    }
    fn open_positioned_reader(
        &self,
        path: &Path,
    ) -> io::Result<Option<Arc<dyn VfsPositionedReader>>> {
        self.inner.open_positioned_reader(path)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir(path)
    }
    fn rename(&self, source: &Path, destination: &Path) -> io::Result<()> {
        self.inner.rename(source, destination)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn metadata(&self, path: &Path) -> io::Result<FileKind> {
        self.inner.metadata(path)
    }
    fn read_directory(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_directory(path)
    }
    fn read_directory_entries(&self, path: &Path) -> io::Result<Vec<DirectoryEntry>> {
        self.inner.read_directory_entries(path)
    }
    fn read_directory_bounded(
        &self,
        path: &Path,
        maximum_entries: usize,
    ) -> io::Result<BoundedDirectoryEntries> {
        self.inner.read_directory_bounded(path, maximum_entries)
    }
    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        name_prefix: &str,
        maximum_entries_scanned: usize,
        maximum_matches: usize,
    ) -> io::Result<BoundedDirectoryMatches> {
        self.inner.match_directory_prefix_bounded(
            path,
            name_prefix,
            maximum_entries_scanned,
            maximum_matches,
        )
    }
    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_directory(path)
    }
}

fn authority() -> (Arc<PathOpenCountingVfs>, Arc<Mutex<AuthorityDatabase>>) {
    let inner = Arc::new(DeterministicVfs::new(None));
    inner.create_dir(Path::new("/data")).unwrap();
    inner.sync_directory(Path::new("/")).unwrap();
    let vfs = Arc::new(PathOpenCountingVfs::new(inner));
    let database = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    (vfs, Arc::new(Mutex::new(database)))
}

fn segment_path(segment_id: Uuid) -> PathBuf {
    Path::new("/data/payload-segments").join(format!("{}.pseg", segment_id.simple()))
}

fn segment_holding(blocks: &Arc<BlockStore>, member: BlockId) -> PayloadSegmentReference {
    let manifest = blocks
        .installed_payload_manifest()
        .unwrap()
        .expect("fixture installed a payload catalog");
    manifest
        .segments
        .into_iter()
        .find(|reference| {
            blocks
                .payload_segment_store()
                .unwrap()
                .open_segment(reference.segment_id)
                .unwrap()
                .contains(member)
        })
        .expect("catalog holds a segment with the fixture block")
}

#[test]
fn rewriting_a_segment_reuses_one_read_handle_for_every_retained_block() {
    let (vfs, database) = authority();
    let live_payloads: Vec<Vec<u8>> = (0..8_u32)
        .map(|index| format!("rewrite-live-payload-{index}").into_bytes())
        .collect();
    let dead_payloads: Vec<Vec<u8>> = (0..8_u32)
        .map(|index| format!("rewrite-dead-payload-{index}").into_bytes())
        .collect();
    let (live_ids, victim) = {
        let mut guard = database.lock().unwrap();
        let live_ids = guard
            .commit_block_payloads_for_test(&live_payloads)
            .unwrap();
        let dead_ids: Vec<BlockId> = dead_payloads
            .iter()
            .map(|payload| guard.write_orphan_block_for_test(payload).unwrap())
            .collect();
        let mut packed = live_ids.clone();
        packed.extend(dead_ids);
        guard.compact_payload_blocks_for_test(&packed).unwrap();
        let blocks = guard.block_store_shared();
        let victim = segment_holding(&blocks, live_ids[0]);
        assert_eq!(victim.block_count as usize, packed.len());
        (live_ids, victim)
    };
    let blocks = database.lock().unwrap().block_store_shared();
    vfs.reset();
    let collector = OnlineGarbageCollector::new(test_budget());
    let built = collector
        .build_replacement_segment(&blocks, &victim, &live_ids)
        .unwrap()
        .expect("a partially live victim builds a replacement");
    let opens = vfs.opens(&segment_path(victim.segment_id));
    assert!(
        opens <= 2,
        "rewriting {} retained blocks opened the victim segment {opens} times",
        live_ids.len()
    );
    let (segment, reference) = built;
    let mut expected = live_ids.clone();
    expected.sort_unstable();
    assert_eq!(segment.block_ids().collect::<Vec<_>>(), expected);
    assert_eq!(reference.block_count as usize, live_ids.len());
    let store = blocks.payload_segment_store().unwrap();
    for (block_id, payload) in live_ids.iter().zip(&live_payloads) {
        assert_eq!(
            store.get_with_handle(&segment, *block_id).unwrap().unwrap(),
            *payload
        );
    }
}

#[test]
fn consolidating_segments_reuses_one_read_handle_per_victim() {
    let (vfs, database) = authority();
    let mut payloads: Vec<(BlockId, Vec<u8>)> = Vec::new();
    let victims = {
        let mut guard = database.lock().unwrap();
        for batch in 0..3_u32 {
            let batch_payloads: Vec<Vec<u8>> = (0..4_u32)
                .map(|member| format!("consolidate-victim-{batch}-{member}").into_bytes())
                .collect();
            let ids = guard
                .commit_block_payloads_for_test(&batch_payloads)
                .unwrap();
            guard.compact_payload_blocks_for_test(&ids).unwrap();
            for (block_id, payload) in ids.into_iter().zip(batch_payloads) {
                payloads.push((block_id, payload));
            }
        }
        let blocks = guard.block_store_shared();
        let mut victims: Vec<PayloadSegmentReference> = Vec::new();
        for batch in 0..3_usize {
            let reference = segment_holding(&blocks, payloads[batch * 4].0);
            assert!(!victims
                .iter()
                .any(|existing| existing.segment_id == reference.segment_id));
            victims.push(reference);
        }
        victims
    };
    let blocks = database.lock().unwrap().block_store_shared();
    let store = blocks.payload_segment_store().unwrap();
    let retained_per_victim: Vec<Vec<BlockId>> = victims
        .iter()
        .map(|victim| {
            store
                .open_segment(victim.segment_id)
                .unwrap()
                .block_ids()
                .collect()
        })
        .collect();
    let plan = ConsolidationPlanBuild {
        victims: victims.clone(),
        retained_per_victim,
    };
    vfs.reset();
    let collector = OnlineGarbageCollector::new(test_budget());
    let built = collector
        .build_consolidation_segment(&blocks, &plan)
        .unwrap()
        .expect("three live segments build one consolidation replacement");
    for victim in &victims {
        let opens = vfs.opens(&segment_path(victim.segment_id));
        assert!(
            opens <= 2,
            "consolidating a {}-block victim opened its segment {opens} times",
            victim.block_count
        );
    }
    let (segment, reference) = built;
    let mut expected: Vec<BlockId> = payloads.iter().map(|(block_id, _)| *block_id).collect();
    expected.sort_unstable();
    assert_eq!(segment.block_ids().collect::<Vec<_>>(), expected);
    assert_eq!(reference.block_count as usize, expected.len());
    for (block_id, payload) in &payloads {
        assert_eq!(
            store.get_with_handle(&segment, *block_id).unwrap().unwrap(),
            *payload
        );
    }
}
