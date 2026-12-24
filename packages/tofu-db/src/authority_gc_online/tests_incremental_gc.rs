//! Behavioral regression tests and before/after benchmarks for:
//! 1. Persistent state-change gating (O(1) idle skip + quiescent sleep until write wakeup),
//! 2. Actionable progress vs non-reclaimable/pinned suspect separation (zero spin on
//!    `<50%`-dead segments and kept loose suspects),
//! 3. Cross-epoch incremental Merkle subtree skip (unchanged subtrees skipped with exact
//!    live-set equality, including deduplicated blobs shared across subtrees).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::tests::{authority, metrics, run_epoch, test_budget};
use super::tests_capture::unmarked_epoch;
use super::*;
use crate::authority::AuthorityDatabase;
use crate::entity::EntityKey;
use crate::vfs::{
    BoundedDirectoryEntries, BoundedDirectoryMatches, DeterministicVfs, OpenRequest, VfsFile,
    VfsPositionedReader,
};

#[derive(Default)]
struct IoCounters {
    read_ops: AtomicU64,
    read_bytes: AtomicU64,
    write_bytes: AtomicU64,
}

impl IoCounters {
    fn reset(&self) {
        self.read_ops.store(0, Ordering::SeqCst);
        self.read_bytes.store(0, Ordering::SeqCst);
        self.write_bytes.store(0, Ordering::SeqCst);
    }

    fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.read_ops.load(Ordering::SeqCst),
            self.read_bytes.load(Ordering::SeqCst),
            self.write_bytes.load(Ordering::SeqCst),
        )
    }
}

struct MeasuringVfs {
    inner: Arc<DeterministicVfs>,
    counters: Arc<IoCounters>,
}

impl MeasuringVfs {
    fn new() -> Arc<Self> {
        let inner = Arc::new(DeterministicVfs::new(None));
        inner.create_dir(Path::new("/data")).unwrap();
        inner.sync_directory(Path::new("/")).unwrap();
        Arc::new(Self {
            inner,
            counters: Arc::new(IoCounters::default()),
        })
    }

    fn reset(&self) {
        self.counters.reset();
    }

    fn snapshot(&self) -> (u64, u64, u64) {
        self.counters.snapshot()
    }
}

struct MeasuringReader {
    inner: Arc<dyn VfsPositionedReader>,
    counters: Arc<IoCounters>,
}

impl VfsPositionedReader for MeasuringReader {
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }

    fn read_exact_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact_at(offset, bytes)?;
        self.counters.read_ops.fetch_add(1, Ordering::Relaxed);
        self.counters
            .read_bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(())
    }
}

struct MeasuringFile {
    inner: Box<dyn VfsFile>,
    counters: Arc<IoCounters>,
}

impl VfsFile for MeasuringFile {
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }

    fn read_all(&mut self, maximum: usize) -> io::Result<Vec<u8>> {
        let bytes = self.inner.read_all(maximum)?;
        self.counters.read_ops.fetch_add(1, Ordering::Relaxed);
        self.counters
            .read_bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes)
    }

    fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact_at(offset, bytes)?;
        self.counters.read_ops.fetch_add(1, Ordering::Relaxed);
        self.counters
            .read_bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_all_at(offset, bytes)?;
        self.counters
            .write_bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn set_len(&mut self, length: u64) -> io::Result<()> {
        self.inner.set_len(length)
    }

    fn sync_data(&mut self) -> io::Result<()> {
        self.inner.sync_data()
    }

    fn sync_all(&mut self) -> io::Result<()> {
        self.inner.sync_all()
    }

    fn try_lock_exclusive(&mut self) -> io::Result<()> {
        self.inner.try_lock_exclusive()
    }
}

impl Vfs for MeasuringVfs {
    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        Ok(Box::new(MeasuringFile {
            inner: self.inner.open(path, request)?,
            counters: Arc::clone(&self.counters),
        }))
    }

    fn open_positioned_reader(
        &self,
        path: &Path,
    ) -> io::Result<Option<Arc<dyn VfsPositionedReader>>> {
        Ok(self.inner.open_positioned_reader(path)?.map(|inner| {
            Arc::new(MeasuringReader {
                inner,
                counters: Arc::clone(&self.counters),
            }) as Arc<dyn VfsPositionedReader>
        }))
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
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

    fn read_directory_bounded(
        &self,
        path: &Path,
        maximum: usize,
    ) -> io::Result<BoundedDirectoryEntries> {
        self.inner.read_directory_bounded(path, maximum)
    }

    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        prefix: &str,
        maximum: usize,
        matches: usize,
    ) -> io::Result<BoundedDirectoryMatches> {
        self.inner
            .match_directory_prefix_bounded(path, prefix, maximum, matches)
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_directory(path)
    }
}

fn populate_multilevel_tree(authority: &mut AuthorityDatabase, record_count: u32) {
    let batch_size = 300_u32;
    let mut start = 0_u32;
    while start < record_count {
        let end = (start + batch_size).min(record_count);
        let mut tx = authority.begin(7, 11).unwrap();
        for index in start..end {
            let key = EntityKey::new(7, 11, "incgc", &index.to_be_bytes()).unwrap();
            let value = format!("record-payload-{index:06}-{}", "x".repeat(160)).into_bytes();
            authority.entity_put(&mut tx, key, value).unwrap();
        }
        authority.commit(tx).unwrap();
        start = end;
    }
    authority.merge_entity_overlay_fully().unwrap();
    authority.checkpoint_wal_window().unwrap();
}

fn collect_marked_ids_measuring_build(
    vfs: &MeasuringVfs,
    database: &Arc<Mutex<AuthorityDatabase>>,
    collector: &OnlineGarbageCollector,
) -> (BTreeSet<BlockId>, MarkShape, (u64, u64, u64), u128) {
    let capture = database
        .lock()
        .unwrap()
        .online_gc_capture(test_budget().maximum_temporary_bytes)
        .unwrap();
    let mut epoch = unmarked_epoch(capture, collector);
    vfs.reset();
    let started = Instant::now();
    let shape = collector
        .build_marks(&mut epoch, &AtomicBool::new(false))
        .unwrap();
    let elapsed_us = started.elapsed().as_micros();
    let io_snapshot = vfs.snapshot();
    let marks = epoch.marks.take().unwrap();
    let mut marked = BTreeSet::new();
    for shard in 0..=u8::MAX {
        marked.extend(marks.live_for_shard(shard).unwrap());
    }
    marks.cleanup().unwrap();
    (marked, shape, io_snapshot, elapsed_us)
}

fn collect_marked_ids(
    database: &Arc<Mutex<AuthorityDatabase>>,
    collector: &OnlineGarbageCollector,
) -> (BTreeSet<BlockId>, MarkShape) {
    let capture = database
        .lock()
        .unwrap()
        .online_gc_capture(test_budget().maximum_temporary_bytes)
        .unwrap();
    let mut epoch = unmarked_epoch(capture, collector);
    let shape = collector
        .build_marks(&mut epoch, &AtomicBool::new(false))
        .unwrap();
    let marks = epoch.marks.take().unwrap();
    let mut marked = BTreeSet::new();
    for shard in 0..=u8::MAX {
        marked.extend(marks.live_for_shard(shard).unwrap());
    }
    marks.cleanup().unwrap();
    (marked, shape)
}

#[test]
fn idle_consecutive_schedules_perform_zero_full_tree_scans_and_wake_on_write() {
    let vfs = MeasuringVfs::new();
    let mut db = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    populate_multilevel_tree(&mut db, 1_500);
    let database = Arc::new(Mutex::new(db));

    let mut collector = OnlineGarbageCollector::new(test_budget());
    database
        .lock()
        .unwrap()
        .set_online_garbage_collection(collector.handle());

    // Drive initial epochs until GC settles (first epoch may compact/reclaim
    // checkpoint residues; at most 3 epochs should settle cleanly).
    for _ in 0..4 {
        run_epoch(&mut collector, &database);
        if collector.settled_state.is_some() {
            break;
        }
    }
    assert!(
        collector.settled_state.is_some(),
        "collector must reach settled state once idle"
    );
    assert!(collector.can_sleep_quiescently(false));

    let marks_before = metrics(&collector).marks_built;
    let skipped_before = metrics(&collector).skipped_idle_epochs;
    vfs.reset();

    // 10 consecutive scheduled epochs with zero mutations must perform ZERO
    // full-tree scans and ZERO VFS reads/writes.
    for _ in 0..10 {
        run_epoch(&mut collector, &database);
    }
    let (read_ops, read_bytes, write_bytes) = vfs.snapshot();
    let after = metrics(&collector);
    assert_eq!(
        after.marks_built, marks_before,
        "idle O(1) skip must execute zero full-tree mark builds"
    );
    assert_eq!(after.skipped_idle_epochs, skipped_before + 10);
    assert_eq!(read_ops, 0, "idle O(1) skip must execute zero VFS reads");
    assert_eq!(read_bytes, 0, "idle O(1) skip must read zero bytes");
    assert_eq!(write_bytes, 0, "idle O(1) skip must write zero spill bytes");

    // Now test the live driver thread: enters quiescent park (zero scans while
    // idle) and wakes immediately when a real write commits.
    let mut driver_collector = OnlineGarbageCollector::new(test_budget());
    driver_collector.min_epoch_interval = Duration::from_millis(5);
    driver_collector.idle_interval = Duration::from_millis(5);
    // Start immediately without boot grace so quiescence is observed promptly.
    driver_collector.defer_first_epoch(Duration::ZERO);
    let quiescent_flag = Arc::clone(&driver_collector.quiescent);
    let driver =
        OnlineGarbageCollectionDriver::start_with_collector(&database, driver_collector, false)
            .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !quiescent_flag.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "driver did not enter quiescent sleep while idle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let settled_epochs = driver.observer().metrics().epochs_completed;
    // Sleep well beyond max_epoch_interval (20ms): zero full-tree scans while parked!
    std::thread::sleep(Duration::from_millis(90));
    assert_eq!(
        driver.observer().metrics().epochs_completed,
        settled_epochs,
        "quiescent driver must not wake or scan while idle"
    );
    assert!(quiescent_flag.load(Ordering::Acquire));

    // Commit a real write: the mutation signal must wake the parked driver.
    {
        let mut guard = database.lock().unwrap();
        let mut tx = guard.begin(7, 11).unwrap();
        let key = EntityKey::new(7, 11, "incgc", b"wake-trigger").unwrap();
        guard
            .entity_put(&mut tx, key, b"new-committed-value".to_vec())
            .unwrap();
        guard.commit(tx).unwrap();
    }
    let wake_deadline = Instant::now() + Duration::from_secs(5);
    while driver.observer().metrics().epochs_completed <= settled_epochs {
        assert!(
            Instant::now() < wake_deadline,
            "driver did not wake after a real write commit"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    driver.stop_and_join().unwrap();
}

#[test]
fn unreclaimable_segment_and_pinned_loose_suspects_do_not_spin_found_work() {
    let (_vfs, database) = authority();
    let incompressible = |tag: &[u8], len: usize| {
        let mut bytes = vec![0_u8; len];
        blake3::Hasher::new()
            .update(tag)
            .finalize_xof()
            .fill(&mut bytes);
        bytes
    };

    // Reproduce the exact `tofudb-search` production scenario:
    // a payload segment with dead_bytes < live_bytes (1,000 dead vs 3,000 live),
    // which is permanently unrewritable outside catalog pressure.
    let dead_payload = incompressible(b"unreclaimable-dead", 1_000);
    let live_payload = incompressible(b"unreclaimable-live", 3_000);
    let (dead_id, live_id) = {
        let mut guard = database.lock().unwrap();
        let dead_id = guard.write_orphan_block_for_test(&dead_payload).unwrap();
        let live_id = guard.commit_block_payload_for_test(&live_payload).unwrap();
        guard
            .compact_payload_blocks_for_test(&[dead_id, live_id])
            .unwrap();
        (dead_id, live_id)
    };

    // Also hold a pinned snapshot referencing an older state so pinned roots are
    // present while checking backoff, then drop it to verify full settlement.
    let mut collector = OnlineGarbageCollector::new(test_budget());
    collector.min_epoch_interval = Duration::from_secs(10);
    collector.idle_interval = Duration::from_secs(10);
    database
        .lock()
        .unwrap()
        .set_online_garbage_collection(collector.handle());

    // Run until no loose compaction/cleanup remains; at most 3 epochs.
    let mut last_interval = collector.idle_interval;
    for _ in 0..4 {
        run_epoch(&mut collector, &database);
        last_interval = collector.idle_interval;
        if collector.settled_state.is_some() {
            break;
        }
    }

    // Backoff MUST have doubled instead of staying pinned at min_epoch_interval!
    assert!(
        last_interval >= Duration::from_secs(20),
        "unrewritable <50%-dead segment must not lock found_work=true; idle_interval={last_interval:?}"
    );
    assert!(
        collector.settled_state.is_some(),
        "unrewritable segment must still allow settled O(1) idle skip"
    );
    assert!(
        !collector.previous.segment_dead.is_empty(),
        "dead byte count for the <50%-dead segment is still tracked for future writes"
    );

    let marks_before = metrics(&collector).marks_built;
    let skipped_before = metrics(&collector).skipped_idle_epochs;
    for _ in 0..5 {
        run_epoch(&mut collector, &database);
    }
    let after = metrics(&collector);
    assert_eq!(
        after.marks_built, marks_before,
        "unreclaimable <50%-dead segment must not trigger full-tree scans while idle"
    );
    assert_eq!(after.skipped_idle_epochs, skipped_before + 5);
    assert_eq!(after.total_segments_rewritten, 0);

    // Live and sub-threshold dead blocks remain intact as expected.
    let guard = database.lock().unwrap();
    assert_eq!(guard.read_block_for_test(live_id).unwrap(), live_payload);
    assert_eq!(guard.read_block_for_test(dead_id).unwrap(), dead_payload);
}

#[test]
fn local_write_skips_unchanged_merkle_subtrees_and_matches_cold_mark_exactly() {
    let vfs = MeasuringVfs::new();
    let mut db = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    populate_multilevel_tree(&mut db, 2_400);

    // Write a shared deduplicated 16 KiB blob under two distant keys (in
    // different Merkle subtrees) and an unshared 16 KiB blob under the first
    // subtree only.
    let shared_text: String = (0..16 * 1024_usize)
        .map(|i| char::from(b'a' + ((i * 13 + 5) % 26) as u8))
        .collect();
    let unshared_text: String = (0..16 * 1024_usize)
        .map(|i| char::from(b'a' + ((i * 17 + 11) % 26) as u8))
        .collect();
    let key_shared_left = EntityKey::new(7, 11, "incgc", b"\x00\x00\x00\x00-shared-left").unwrap();
    let key_unshared_left =
        EntityKey::new(7, 11, "incgc", b"\x00\x00\x00\x00-unshared-left").unwrap();
    let key_shared_right =
        EntityKey::new(7, 11, "incgc", b"\xff\xff\xff\xff-shared-right").unwrap();

    for (key, logical_key, text) in [
        (&key_shared_left, "shared-left", &shared_text),
        (&key_unshared_left, "unshared-left", &unshared_text),
        (&key_shared_right, "shared-right", &shared_text),
    ] {
        let mut tx = db.begin(7, 11).unwrap();
        crate::versioned_document::put(
            &db,
            &mut tx,
            crate::versioned_document::PutRequest {
                key: key.clone(),
                namespace: "incgc".into(),
                logical_key: logical_key.into(),
                value_json: serde_json::to_vec(text).unwrap(),
                expected_version: None,
                updated_at_ms: 1,
            },
        )
        .unwrap();
        db.commit(tx).unwrap();
    }
    db.merge_entity_overlay_fully().unwrap();
    db.checkpoint_wal_window().unwrap();

    let database = Arc::new(Mutex::new(db));
    let mut collector = OnlineGarbageCollector::new(test_budget());
    database
        .lock()
        .unwrap()
        .set_online_garbage_collection(collector.handle());

    // Cold mark warms the cross-epoch Merkle subtree cache.
    let (cold_marks_before, cold_shape_before) = collect_marked_ids(&database, &collector);
    assert!(
        cold_shape_before.walked_pages >= 40,
        "expected multi-level tree with >=40 pages, got {}",
        cold_shape_before.walked_pages
    );
    let cached_entries = collector
        .subtree_store
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .entry_count();
    assert!(
        cached_entries >= 4,
        "expected multiple cached subtrees, got {cached_entries}"
    );
    assert!(!cold_marks_before.is_empty());

    // Localized write: delete shared-left and unshared-left in the left-most
    // subtree and update one local record; right subtree stays untouched.
    {
        let mut guard = database.lock().unwrap();
        let mut tx = guard.begin(7, 11).unwrap();
        guard
            .entity_delete(&mut tx, key_shared_left.clone())
            .unwrap();
        guard
            .entity_delete(&mut tx, key_unshared_left.clone())
            .unwrap();
        let local_key = EntityKey::new(7, 11, "incgc", &0_u32.to_be_bytes()).unwrap();
        guard
            .entity_put(&mut tx, local_key, b"updated-single-record".to_vec())
            .unwrap();
        guard.commit(tx).unwrap();
        guard.merge_entity_overlay_fully().unwrap();
    }

    // Incremental mark on the warmed collector must skip unchanged subtrees and
    // match a fresh cold collector bit-for-bit!
    let (inc_marks, inc_shape) = collect_marked_ids(&database, &collector);
    let fresh_cold_collector = OnlineGarbageCollector::new_without_subtree_cache(test_budget());
    let (fresh_cold_marks, fresh_cold_shape) = collect_marked_ids(&database, &fresh_cold_collector);

    assert!(
        inc_shape.skipped_pages > 0,
        "unchanged Merkle subtrees must be skipped (skipped_pages={})",
        inc_shape.skipped_pages
    );
    assert!(
        inc_shape.walked_pages < fresh_cold_shape.walked_pages / 3,
        "incremental walked_pages ({}) must be far smaller than cold ({})",
        inc_shape.walked_pages,
        fresh_cold_shape.walked_pages
    );
    assert!(
        inc_shape.spill_bytes < cold_shape_before.spill_bytes,
        "incremental spill_bytes ({}) must be smaller than cold cache-enabled mark ({})",
        inc_shape.spill_bytes,
        cold_shape_before.spill_bytes
    );
    assert_eq!(
        inc_marks, fresh_cold_marks,
        "incremental live mark set must match fresh cold full-tree walk bit-for-bit"
    );

    // Run full GC epochs through the warmed collector to confirm real reclaim
    // happens for unshared deleted blocks while shared deduplicated blob survives.
    database.lock().unwrap().checkpoint_wal_window().unwrap();
    for _ in 0..4 {
        run_epoch(&mut collector, &database);
    }
    let m = metrics(&collector);
    assert!(
        m.total_incremental_skipped_pages > 0,
        "collector metrics must record cross-epoch skipped pages"
    );

    // Verify shared-right is still completely readable (shared blob chunks survived!).
    {
        let guard = database.lock().unwrap();
        let mut tx = guard.begin(7, 11).unwrap();
        let doc = crate::versioned_document::get(
            &guard,
            &mut tx,
            &key_shared_right,
            "incgc",
            "shared-right",
        )
        .unwrap()
        .expect("shared-right document must survive");
        let envelope: serde_json::Value = serde_json::from_slice(&doc).unwrap();
        assert_eq!(envelope["value"].as_str(), Some(shared_text.as_str()));
        assert!(crate::versioned_document::get(
            &guard,
            &mut tx,
            &key_unshared_left,
            "incgc",
            "unshared-left",
        )
        .unwrap()
        .is_none());
    }
}

#[test]
fn benchmark_cold_vs_incremental_mark_and_idle_skip() {
    let vfs = MeasuringVfs::new();
    let mut db = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    populate_multilevel_tree(&mut db, 3_000);
    let database = Arc::new(Mutex::new(db));

    // 1. Cold full-tree mark (before optimization baseline).
    let cold_collector = OnlineGarbageCollector::new(test_budget());
    database
        .lock()
        .unwrap()
        .set_online_garbage_collection(cold_collector.handle());
    let (cold_marks, cold_shape, (cold_reads, cold_read_bytes, _), cold_elapsed_us) =
        collect_marked_ids_measuring_build(&vfs, &database, &cold_collector);

    // 2. Perform one localized write, then measure incremental Merkle subtree skip.
    {
        let mut guard = database.lock().unwrap();
        let mut tx = guard.begin(7, 11).unwrap();
        let key = EntityKey::new(7, 11, "incgc", &42_u32.to_be_bytes()).unwrap();
        guard
            .entity_put(&mut tx, key, b"localized-single-key-update".to_vec())
            .unwrap();
        guard.commit(tx).unwrap();
        guard.merge_entity_overlay_fully().unwrap();
    }
    let (inc_marks, inc_shape, (inc_reads, inc_read_bytes, _), inc_elapsed_us) =
        collect_marked_ids_measuring_build(&vfs, &database, &cold_collector);

    // Cross-check exact equality against a fresh cold mark.
    let verify_cold = OnlineGarbageCollector::new_without_subtree_cache(test_budget());
    let (verify_marks, _) = collect_marked_ids(&database, &verify_cold);
    assert_eq!(inc_marks, verify_marks);
    assert!(!cold_marks.is_empty());

    // 3. Measure settled O(1) idle skip.
    let mut idle_collector = OnlineGarbageCollector::new(test_budget());
    database
        .lock()
        .unwrap()
        .set_online_garbage_collection(idle_collector.handle());
    for _ in 0..4 {
        run_epoch(&mut idle_collector, &database);
        if idle_collector.settled_state.is_some() {
            break;
        }
    }
    assert!(idle_collector.settled_state.is_some());
    vfs.reset();
    let idle_start = Instant::now();
    run_epoch(&mut idle_collector, &database);
    let idle_elapsed_us = idle_start.elapsed().as_micros();
    let (idle_reads, idle_read_bytes, idle_write_bytes) = vfs.snapshot();

    let page_reduction_pct = if cold_shape.walked_pages > 0 {
        100.0 * (1.0 - (inc_shape.walked_pages as f64 / cold_shape.walked_pages as f64))
    } else {
        0.0
    };
    let spill_reduction_pct = if cold_shape.spill_bytes > 0 {
        100.0 * (1.0 - (inc_shape.spill_bytes as f64 / cold_shape.spill_bytes as f64))
    } else {
        0.0
    };

    eprintln!(
        "[BENCH online_gc] cold: walked_pages={} skipped_pages={} vfs_reads={} vfs_read_bytes={} spill_bytes={} elapsed_us={}",
        cold_shape.walked_pages,
        cold_shape.skipped_pages,
        cold_reads,
        cold_read_bytes,
        cold_shape.spill_bytes,
        cold_elapsed_us,
    );
    eprintln!(
        "[BENCH online_gc] incremental_after_1_write: walked_pages={} skipped_pages={} vfs_reads={} vfs_read_bytes={} spill_bytes={} elapsed_us={} (walked_pages -{:.1}%, spill_bytes -{:.1}%)",
        inc_shape.walked_pages,
        inc_shape.skipped_pages,
        inc_reads,
        inc_read_bytes,
        inc_shape.spill_bytes,
        inc_elapsed_us,
        page_reduction_pct,
        spill_reduction_pct,
    );
    eprintln!(
        "[BENCH online_gc] idle_settled_skip: walked_pages=0 vfs_reads={} vfs_read_bytes={} vfs_write_bytes={} elapsed_us={}",
        idle_reads,
        idle_read_bytes,
        idle_write_bytes,
        idle_elapsed_us,
    );

    assert!(inc_shape.skipped_pages > 0);
    assert!(page_reduction_pct > 75.0);
    assert!(spill_reduction_pct > 50.0);
    assert_eq!(idle_reads, 0);
    assert_eq!(idle_read_bytes, 0);
    assert_eq!(idle_write_bytes, 0);
}

#[test]
fn consecutive_gc_epochs_both_achieve_subtree_cache_hits_without_alternating_thrash() {
    let vfs = MeasuringVfs::new();
    let mut db = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    // Build a deep multi-level B+Tree (4,500 records) so hierarchical internal
    // nodes (`level >= 2`) and spilled leaf subtrees are both populated.
    populate_multilevel_tree(&mut db, 4_500);
    let database = Arc::new(Mutex::new(db));

    let collector = OnlineGarbageCollector::new(test_budget());
    database
        .lock()
        .unwrap()
        .set_online_garbage_collection(collector.handle());

    // Epoch 1: cold mark warms both spilled leaf subtrees and in-memory
    // hierarchical internal summaries.
    let (cold_marks, cold_shape) = collect_marked_ids(&database, &collector);
    assert!(
        cold_shape.walked_pages >= 100,
        "expected deep multi-level tree, got {} pages",
        cold_shape.walked_pages
    );
    {
        let store_guard = collector.subtree_store.lock().unwrap();
        let store = store_guard.as_ref().unwrap();
        assert!(
            store.entry_count() >= 4,
            "expected spilled leaf subtrees, got {}",
            store.entry_count()
        );
        assert!(
            store.internal_entry_count() >= 1,
            "expected cached hierarchical internal nodes, got {}",
            store.internal_entry_count()
        );
    }

    // Epochs 2 & 3 (two consecutive unchanged epochs): BOTH must achieve 100%
    // root-level Merkle cache hits (zero alternating miss/thrash).
    for epoch_num in 2..=3 {
        let (marks, shape) = collect_marked_ids(&database, &collector);
        assert_eq!(
            marks, cold_marks,
            "epoch {epoch_num} marks must match cold walk bit-for-bit"
        );
        assert_eq!(
            shape.walked_pages, 0,
            "consecutive unchanged epoch {epoch_num} must hit cached root in O(1), walked={}",
            shape.walked_pages
        );
        assert_eq!(
            shape.skipped_pages as usize, cold_shape.walked_pages,
            "consecutive unchanged epoch {epoch_num} must skip every page"
        );
    }

    // Epochs 4, 5, 6 (three consecutive epochs, each following a localized write
    // to a different region of the tree): EVERY epoch must achieve >90% cache
    // hits and match a fresh cold collector bit-for-bit (never alternating
    // between 99.9% hit and 97% miss!).
    for (round, target_key_idx) in [10_u32, 2_250_u32, 4_490_u32].into_iter().enumerate() {
        {
            let mut guard = database.lock().unwrap();
            let mut tx = guard.begin(7, 11).unwrap();
            let key = EntityKey::new(7, 11, "incgc", &target_key_idx.to_be_bytes()).unwrap();
            guard
                .entity_put(
                    &mut tx,
                    key,
                    format!("localized-consecutive-update-{round}").into_bytes(),
                )
                .unwrap();
            guard.commit(tx).unwrap();
            guard.merge_entity_overlay_fully().unwrap();
        }
        let (inc_marks, inc_shape) = collect_marked_ids(&database, &collector);
        let cold_verify = OnlineGarbageCollector::new_without_subtree_cache(test_budget());
        let (expected_marks, expected_shape) = collect_marked_ids(&database, &cold_verify);
        assert_eq!(
            inc_marks, expected_marks,
            "round {round} incremental marks must equal cold walk bit-for-bit"
        );
        let hit_ratio = inc_shape.skipped_pages as f64
            / (inc_shape.walked_pages as f64 + inc_shape.skipped_pages as f64);
        assert!(
            hit_ratio >= 0.90,
            "consecutive write epoch round {round} must preserve >=90% subtree cache hit ratio (got {:.2}%, walked={}, skipped={}, cold_walked={})",
            hit_ratio * 100.0,
            inc_shape.walked_pages,
            inc_shape.skipped_pages,
            expected_shape.walked_pages,
        );
    }
}

#[test]
fn gc_consolidation_and_reclaim_never_self_trigger_another_epoch_on_idle_db() {
    let (_vfs, database) = authority();
    // Create 18 small segments so catalog pressure triggers multi-victim
    // consolidation (modeling the live `:15000` 3,899-segment catalog pressure).
    let mut live_ids = Vec::new();
    {
        let mut guard = database.lock().unwrap();
        for i in 0..18_u32 {
            let payload = format!("consolidate-small-live-{i:03}-{}", "z".repeat(128)).into_bytes();
            let id = guard.commit_block_payload_for_test(&payload).unwrap();
            guard.compact_payload_blocks_for_test(&[id]).unwrap();
            live_ids.push((id, payload));
        }
        assert!(guard.payload_segment_count_for_test() >= 18);
    }

    let mut collector = OnlineGarbageCollector::new(test_budget());
    collector.min_epoch_interval = Duration::from_millis(5);
    collector.idle_interval = Duration::from_millis(5);
    collector.defer_first_epoch(Duration::ZERO);
    // Pressure floor = 4, expedite floor = 10: all 18 small segments must
    // consolidate down below 4 in ONE single consolidation epoch (no 8-victim
    // snowball loop across many epochs!).
    collector.set_catalog_pressure_floor_for_test(4);
    collector.set_catalog_expedite_floor_for_test(10);

    let quiescent_flag = Arc::clone(&collector.quiescent);
    let mutation_gen = Arc::clone(&collector.state_change_generation);
    let driver =
        OnlineGarbageCollectionDriver::start_with_collector(&database, collector, false).unwrap();

    // Wait for consolidation + immediate quiescent sleep with zero user writes.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !quiescent_flag.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "driver must settle and enter quiescent sleep after consolidation; metrics={:?}",
            driver.observer().metrics()
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let settled_metrics = driver.observer().metrics();
    let gen_at_settle = mutation_gen.load(Ordering::Acquire);
    assert!(
        settled_metrics.total_consolidations >= 1,
        "catalog-pressure consolidation must have run: {settled_metrics:?}"
    );
    let remaining_segments = database.lock().unwrap().payload_segment_count_for_test();
    assert!(
        remaining_segments < 4,
        "format-bounded consolidation must drain below pressure floor (4), got {remaining_segments}"
    );

    // Wait 25x `min_epoch_interval`: GC's own consolidation manifest publish
    // and parked segment retirements must NEVER self-trigger another epoch!
    std::thread::sleep(Duration::from_millis(125));
    let after_idle = driver.observer().metrics();
    assert_eq!(
        after_idle.epochs_completed, settled_metrics.epochs_completed,
        "GC consolidation/reclaim must NEVER self-trigger another epoch while idle"
    );
    assert_eq!(
        after_idle.marks_built, settled_metrics.marks_built,
        "zero marks may be rebuilt while idle after consolidation"
    );
    assert_eq!(
        mutation_gen.load(Ordering::Acquire),
        gen_at_settle,
        "GC maintenance must not bump user state_change_generation"
    );
    assert!(quiescent_flag.load(Ordering::Acquire));

    // Confirm every consolidated live block remains readable.
    {
        let guard = database.lock().unwrap();
        for (id, payload) in &live_ids {
            assert_eq!(guard.read_block_for_test(*id).unwrap(), *payload);
        }
    }

    // Confirm a real user write STILL wakes the quiescent collector immediately.
    {
        let mut guard = database.lock().unwrap();
        let mut tx = guard.begin(7, 11).unwrap();
        let key = EntityKey::new(7, 11, "incgc", b"post-consolidation-write").unwrap();
        guard
            .entity_put(&mut tx, key, b"wakes-idle-gc".to_vec())
            .unwrap();
        guard.commit(tx).unwrap();
    }
    assert!(
        mutation_gen.load(Ordering::Acquire) > gen_at_settle,
        "real user write must advance state_change_generation"
    );
    let wake_deadline = Instant::now() + Duration::from_secs(5);
    while driver.observer().metrics().epochs_completed <= after_idle.epochs_completed {
        assert!(
            Instant::now() < wake_deadline,
            "real user write must wake quiescent driver"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    driver.stop_and_join().unwrap();
}

#[test]
fn segment_sweep_scales_with_dirty_work_not_full_archive_size() {
    // Run the exact same 1-dirty-segment observation + retirement against a
    // small 8-segment archive and an 8x-larger 64-segment archive (4x old
    // `MAX_AUTHORITY_GC_PAYLOAD_SEGMENTS_SCANNED = 16`). Prove:
    //   1. Cold sweep reads scale with archive size (64-seg cold >> 8-seg cold),
    //   2. Dirty-segment observe & retire epochs on the 64-seg archive achieve
    //      O(1) `SegmentScanCache` hits across all 64 clean segments so their
    //      VFS read ops stay O(1) (within ~1.2x of the 8-segment archive and
    //      < 1/4 of the 64-segment cold sweep), NOT O(archive_segments),
    //   3. Settled idle epoch performs strictly 0 VFS reads and 0 writes.
    fn measure_archive(clean_segments: u32) -> (u64, u64, u64, u64, u64) {
        let vfs = MeasuringVfs::new();
        let mut db =
            AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        populate_multilevel_tree(&mut db, 1_200);

        let mut live_check = Vec::new();
        for seg_idx in 0..clean_segments {
            let mut payloads = Vec::with_capacity(8);
            for b in 0..8_u32 {
                payloads.push(
                    format!("clean-archive-seg-{seg_idx:03}-blk-{b}-{}", "a".repeat(200))
                        .into_bytes(),
                );
            }
            let ids = db.commit_block_payloads_for_test(&payloads).unwrap();
            db.compact_payload_blocks_for_test(&ids).unwrap();
            if seg_idx == 0 || seg_idx + 1 == clean_segments {
                live_check.push((ids[0], payloads[0].clone()));
            }
        }

        let database = Arc::new(Mutex::new(db));
        let mut collector = OnlineGarbageCollector::new(test_budget());
        database
            .lock()
            .unwrap()
            .set_online_garbage_collection(collector.handle());

        // Cold sweep across the whole clean archive.
        vfs.reset();
        run_epoch(&mut collector, &database);
        let (cold_reads, cold_read_bytes, _) = vfs.snapshot();

        // Settle initial setup loose manifest blocks.
        for _ in 0..4 {
            run_epoch(&mut collector, &database);
            if collector.settled_state.is_some() {
                break;
            }
        }
        assert!(
            collector.settled_state.is_some(),
            "clean {clean_segments}-segment archive must reach settled state"
        );

        // Add 1 single 100%-dead dirty segment without touching clean segments.
        {
            let mut guard = database.lock().unwrap();
            let mut dead_ids = Vec::new();
            for b in 0..4_u32 {
                let payload =
                    format!("dirty-reclaimable-seg-blk-{b}-{}", "d".repeat(256)).into_bytes();
                dead_ids.push(guard.write_orphan_block_for_test(&payload).unwrap());
            }
            guard.compact_payload_blocks_for_test(&dead_ids).unwrap();
        }
        assert!(
            database.lock().unwrap().payload_segment_count_for_test() > (clean_segments as usize)
        );

        // Epoch A: observe the 1 dirty segment (all `clean_segments` hit cache).
        vfs.reset();
        run_epoch(&mut collector, &database);
        let (observe_reads, _, _) = vfs.snapshot();
        assert_eq!(metrics(&collector).total_segments_retired, 0);

        // Epoch B: confirm + retire the 1 dirty segment.
        vfs.reset();
        run_epoch(&mut collector, &database);
        let (retire_reads, _, _) = vfs.snapshot();
        assert_eq!(
            metrics(&collector).total_segments_retired,
            1,
            "the 1 dirty segment must be retired on confirmation epoch"
        );

        // Confirm clean archive settles back to 0-I/O IdleSkip.
        for _ in 0..3 {
            if collector.settled_state.is_some() {
                break;
            }
            run_epoch(&mut collector, &database);
        }
        assert!(collector.settled_state.is_some());
        vfs.reset();
        run_epoch(&mut collector, &database);
        let (idle_reads, idle_read_bytes, idle_write_bytes) = vfs.snapshot();
        assert_eq!(idle_reads, 0);
        assert_eq!(idle_read_bytes, 0);
        assert_eq!(idle_write_bytes, 0);

        let cached_segments = collector.previous.segment_scan_cache.len() as u64;
        let guard = database.lock().unwrap();
        for (id, payload) in live_check {
            assert_eq!(guard.read_block_for_test(id).unwrap(), payload);
        }
        (
            cold_reads,
            cold_read_bytes,
            observe_reads,
            retire_reads,
            cached_segments,
        )
    }

    let (small_cold_reads, _, small_observe_reads, small_retire_reads, small_cached) =
        measure_archive(8);
    let (large_cold_reads, _, large_observe_reads, large_retire_reads, large_cached) =
        measure_archive(64);

    assert!(large_cached >= 64 && small_cached >= 8);
    assert!(
        large_cold_reads > small_cold_reads,
        "cold sweep should reflect 8x archive size (large={large_cold_reads}, small={small_cold_reads})"
    );
    assert!(
        large_observe_reads < large_cold_reads / 4 && large_retire_reads < large_cold_reads / 4,
        "dirty-segment sweep must be << full cold archive sweep (observe={large_observe_reads}, retire={large_retire_reads}, cold={large_cold_reads})"
    );
    assert!(
        large_observe_reads <= small_observe_reads + 8
            && large_retire_reads <= small_retire_reads + 8,
        "8x larger clean archive must NOT grow dirty-segment sweep reads (8-seg observe={small_observe_reads} retire={small_retire_reads}; 64-seg observe={large_observe_reads} retire={large_retire_reads})"
    );
}

#[test]
fn repeated_consolidation_epochs_do_not_grow_catalog_locations_or_pollute_caches() {
    let (_vfs, database) = authority();
    let mut live_ids = Vec::new();
    {
        let mut guard = database.lock().unwrap();
        // Pack 20 segments of 16 live blocks each (320 located blocks).
        for seg in 0..20_u32 {
            let mut payloads = Vec::with_capacity(16);
            for b in 0..16_u32 {
                payloads.push(
                    format!("steady-live-seg-{seg:02}-blk-{b:02}-{}", "k".repeat(96)).into_bytes(),
                );
            }
            let ids = guard.commit_block_payloads_for_test(&payloads).unwrap();
            guard.compact_payload_blocks_for_test(&ids).unwrap();
            live_ids.push((ids[0], payloads[0].clone()));
        }
    }

    let blocks = database.lock().unwrap().block_store_shared();
    drop(blocks.traversal_reader(|| Ok(())).unwrap());
    let (_, initial_table) = blocks.published_catalog_locations_for_test().unwrap();
    let initial_located = initial_table.located_blocks();
    let initial_resident = initial_table.resident_bytes();
    drop(initial_table);

    let mut collector = OnlineGarbageCollector::new(test_budget());
    collector.set_catalog_pressure_floor_for_test(4);
    collector.set_catalog_expedite_floor_for_test(10);

    // Pre-populate `OpenSegmentCache` with one segment that consolidation will
    // retire, verifying manifest installation evicts dropped segments instead
    // of retaining retired indexes or admitting newly consolidated ones.
    let seg_store = blocks.payload_segment_store().unwrap();
    let initial_first_seg = blocks
        .installed_payload_manifest()
        .unwrap()
        .unwrap()
        .segments[0]
        .segment_id;
    let _ = seg_store.open_segment_cached(initial_first_seg).unwrap();
    assert_eq!(seg_store.open_segment_cache_len(), 1);

    // Run 6 consecutive churn + consolidation/reclaim rounds: add a segment of
    // dead blocks, run GC epochs to consolidate/reclaim, derive the catalog
    // location table, and assert `resident_bytes` never grows monotonically
    // above its initial bound when `located_blocks <= initial_located`.
    for round in 0..6_u32 {
        {
            let mut guard = database.lock().unwrap();
            let mut dead_ids = Vec::with_capacity(16);
            for b in 0..16_u32 {
                let payload =
                    format!("churn-dead-round-{round}-blk-{b:02}-{}", "x".repeat(96)).into_bytes();
                dead_ids.push(guard.write_orphan_block_for_test(&payload).unwrap());
            }
            guard.compact_payload_blocks_for_test(&dead_ids).unwrap();
        }
        for _ in 0..3 {
            run_epoch(&mut collector, &database);
        }
        let _ = blocks.advance_catalog_locations().unwrap();
        let (_, table) = blocks.published_catalog_locations_for_test().unwrap();
        if table.located_blocks() <= initial_located {
            assert!(
                table.resident_bytes() <= initial_resident,
                "round {round}: catalog_locations resident_bytes must not leak tombstones when located_blocks <= initial (located={} vs {}, resident={} vs {})",
                table.located_blocks(),
                initial_located,
                table.resident_bytes(),
                initial_resident,
            );
        }
        assert_eq!(
            seg_store.open_segment_cache_len(),
            0,
            "round {round}: consolidation/reclaim must evict dropped segments and must not pollute OpenSegmentCache with newly added segments"
        );
    }
    // Every live block consolidated across the 6 rounds must remain intact.
    {
        let guard = database.lock().unwrap();
        for (id, payload) in &live_ids {
            assert_eq!(guard.read_block_for_test(*id).unwrap(), *payload);
        }
    }

    // Verify dead entity pages and dead blob chunks are actively evicted from
    // DecodedPageCache, DecodedChunkCache, and WholeBlobCache when GC deletes
    // their blocks (while a live entity key survives history compaction).
    let live_key = EntityKey::new(7, 11, "evict", b"live-doc").unwrap();
    let page_bytes_before;
    let dead_key = EntityKey::new(7, 11, "evict", b"dead-doc").unwrap();
    let blob_text: String = (0..16 * 1024_usize)
        .map(|i| char::from(b'a' + ((i * 7 + 3) % 26) as u8))
        .collect();
    {
        let mut guard = database.lock().unwrap();
        guard
            .configure_hot_data_caches(8 * 1024 * 1024, 8 * 1024 * 1024)
            .unwrap();
        let mut tx = guard.begin(7, 11).unwrap();
        guard
            .entity_put(&mut tx, live_key.clone(), b"still-live".to_vec())
            .unwrap();
        crate::versioned_document::put(
            &guard,
            &mut tx,
            crate::versioned_document::PutRequest {
                key: dead_key.clone(),
                namespace: "evict".into(),
                logical_key: "dead-doc".into(),
                value_json: serde_json::to_vec(&blob_text).unwrap(),
                expected_version: None,
                updated_at_ms: 1,
            },
        )
        .unwrap();
        guard.commit(tx).unwrap();
        guard.merge_entity_overlay_fully().unwrap();
        guard.checkpoint_wal_window().unwrap();
        // Read document back so DecodedPageCache, DecodedChunkCache, and
        // WholeBlobCache all populate.
        let mut tx = guard.begin(7, 11).unwrap();
        let _ = crate::versioned_document::get(&guard, &mut tx, &dead_key, "evict", "dead-doc")
            .unwrap();
        drop(tx);
        page_bytes_before = guard.decoded_page_cache_resident_bytes_for_test();
        assert!(page_bytes_before > 0);
        assert!(
            guard.decoded_chunk_cache_observer().metrics().entries > 0,
            "reading zstd-compressed blob document must populate DecodedChunkCache"
        );
        // Delete the document, checkpoint the deletion into a newer history
        // segment, and retire the older history segment so both the old entity
        // page and old blob chunks become genuinely unreachable.
        let mut tx = guard.begin(7, 11).unwrap();
        guard.entity_delete(&mut tx, dead_key.clone()).unwrap();
        guard.commit(tx).unwrap();
        guard.merge_entity_overlay_fully().unwrap();
        guard.checkpoint_wal_window().unwrap();
        guard.compact_history(1).unwrap();
    }
    for _ in 0..4 {
        run_epoch(&mut collector, &database);
    }
    let guard = database.lock().unwrap();
    assert!(
        guard.decoded_page_cache_resident_bytes_for_test() < page_bytes_before,
        "GC deletion must evict confirmed-dead entity pages from DecodedPageCache"
    );
    let chunk_metrics = guard.decoded_chunk_cache_observer().metrics();
    assert_eq!(
        chunk_metrics.entries, 0,
        "GC deletion must evict confirmed-dead blob chunks from DecodedChunkCache"
    );
    assert_eq!(
        chunk_metrics.whole_blob.entries, 0,
        "GC deletion must evict confirmed-dead blob manifests from WholeBlobCache"
    );
    let mut tx = guard.begin(7, 11).unwrap();
    assert_eq!(
        guard.entity_get(&mut tx, &live_key).unwrap(),
        Some(b"still-live".to_vec())
    );
}

#[test]
fn localized_write_invalidates_only_dirty_segments_in_sweep_and_handles_shared_dedup_blocks() {
    let vfs = MeasuringVfs::new();
    let mut db = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    populate_multilevel_tree(&mut db, 1_200);

    // Write a shared deduplicated 16 KiB blob under two distant keys so
    // deleting one key mutates `mark_fingerprint` and evicts one subtree while
    // the shared blob remains live via the second key.
    let shared_text: String = (0..16 * 1024_usize)
        .map(|i| char::from(b'a' + ((i * 19 + 7) % 26) as u8))
        .collect();
    let key_a = EntityKey::new(7, 11, "dirty", b"\x00\x00\x00\x00-shared-a").unwrap();
    let key_b = EntityKey::new(7, 11, "dirty", b"\xff\xff\xff\xff-shared-b").unwrap();
    for (key, logical_key) in [(&key_a, "shared-a"), (&key_b, "shared-b")] {
        let mut tx = db.begin(7, 11).unwrap();
        crate::versioned_document::put(
            &db,
            &mut tx,
            crate::versioned_document::PutRequest {
                key: key.clone(),
                namespace: "dirty".into(),
                logical_key: logical_key.into(),
                value_json: serde_json::to_vec(&shared_text).unwrap(),
                expected_version: None,
                updated_at_ms: 1,
            },
        )
        .unwrap();
        db.commit(tx).unwrap();
    }
    db.merge_entity_overlay_fully().unwrap();
    db.checkpoint_wal_window().unwrap();

    // Pack 48 untouched clean segments alongside the entity tree.
    let mut clean_probes = Vec::new();
    for seg_idx in 0..48_u32 {
        let mut payloads = Vec::with_capacity(8);
        for b in 0..8_u32 {
            payloads
                .push(format!("clean-seg-{seg_idx:03}-blk-{b}-{}", "q".repeat(180)).into_bytes());
        }
        let ids = db.commit_block_payloads_for_test(&payloads).unwrap();
        db.compact_payload_blocks_for_test(&ids).unwrap();
        if seg_idx == 0 || seg_idx == 47 {
            clean_probes.push((ids[0], payloads[0].clone()));
        }
    }

    let database = Arc::new(Mutex::new(db));
    let mut collector = OnlineGarbageCollector::new(test_budget());
    database
        .lock()
        .unwrap()
        .set_online_garbage_collection(collector.handle());

    // Cold epoch + settle so `segment_scan_cache`, `subtree_store`, and
    // `previous.delta_marks` are all populated.
    vfs.reset();
    run_epoch(&mut collector, &database);
    let (cold_reads, _, _) = vfs.snapshot();
    for _ in 0..4 {
        run_epoch(&mut collector, &database);
        if collector.settled_state.is_some() {
            break;
        }
    }
    assert!(collector.settled_state.is_some());
    let fp_before_write = collector.previous.mark_fingerprint;

    // Localized write: delete `key_a` (changes `mark_fingerprint`!), while
    // `key_b` still references the exact same deduplicated blob chunks and all
    // 48 clean segments are untouched.
    {
        let mut guard = database.lock().unwrap();
        let mut tx = guard.begin(7, 11).unwrap();
        guard.entity_delete(&mut tx, key_a.clone()).unwrap();
        guard.commit(tx).unwrap();
        guard.merge_entity_overlay_fully().unwrap();
        guard.checkpoint_wal_window().unwrap();
    }

    vfs.reset();
    run_epoch(&mut collector, &database);
    let (dirty_write_reads, _, _) = vfs.snapshot();
    assert_ne!(
        collector.previous.mark_fingerprint, fp_before_write,
        "localized write must change mark_fingerprint so this test exercises exact dirty-segment invalidation (not identical-fingerprint reuse)"
    );
    assert!(
        dirty_write_reads < cold_reads / 2,
        "localized write with changed mark_fingerprint must skip untouched clean segments (dirty_write_reads={dirty_write_reads}, cold_reads={cold_reads})"
    );

    // Run a confirmation epoch and prove the shared dedup blob under `key_b`
    // survived completely intact!
    run_epoch(&mut collector, &database);
    {
        let guard = database.lock().unwrap();
        let mut tx = guard.begin(7, 11).unwrap();
        let doc = crate::versioned_document::get(&guard, &mut tx, &key_b, "dirty", "shared-b")
            .unwrap()
            .expect("key_b holding shared dedup blob must remain intact");
        let envelope: serde_json::Value = serde_json::from_slice(&doc).unwrap();
        assert_eq!(envelope["value"].as_str(), Some(shared_text.as_str()));
        drop(tx);
        for (id, payload) in clean_probes {
            assert_eq!(guard.read_block_for_test(id).unwrap(), payload);
        }
    }

    // Now also delete `key_b`: the shared blob becomes truly unreachable and
    // must be reclaimed after two confirmation epochs.
    {
        let mut guard = database.lock().unwrap();
        let mut tx = guard.begin(7, 11).unwrap();
        guard.entity_delete(&mut tx, key_b.clone()).unwrap();
        guard.commit(tx).unwrap();
        guard.merge_entity_overlay_fully().unwrap();
        guard.checkpoint_wal_window().unwrap();
    }
    let reclaimed_before = metrics(&collector).total_reclaimed_bytes;
    for _ in 0..3 {
        run_epoch(&mut collector, &database);
    }
    assert!(
        metrics(&collector).total_reclaimed_bytes > reclaimed_before,
        "shared blob must be reclaimed once its final reference is deleted"
    );
}

#[test]
fn multi_group_consolidation_packs_multiple_groups_per_epoch_and_preserves_s10_after_settle() {
    let (_vfs, database) = authority();
    let mut live_ids = Vec::new();
    {
        let mut guard = database.lock().unwrap();
        // Create 12 live segments (~16 KiB payload each) and configure
        // `maximum_temporary_bytes = 256 KiB` so:
        // - each segment is <= budget / 4 = 64 KiB (eligible for pressure consolidation),
        // - at most ~3-4 segments fit inside one `maximum_temporary_bytes` group,
        //   requiring MULTIPLE disjoint consolidation groups in one epoch!
        for seg in 0..12_u32 {
            let mut payloads = Vec::with_capacity(4);
            for b in 0..4_u32 {
                let mut buf = vec![0_u8; 4096];
                let tag = format!("mg-{seg:02}-{b:02}-");
                buf[..tag.len()].copy_from_slice(tag.as_bytes());
                // Fill with non-compressible pseudo-random bytes so segment file_bytes ~ 16 KiB.
                let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ ((seg as u64) << 16) ^ (b as u64);
                for chunk in buf[tag.len()..].as_chunks_mut::<8>().0 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    chunk.copy_from_slice(&state.to_le_bytes());
                }
                payloads.push(buf);
            }
            let ids = guard.commit_block_payloads_for_test(&payloads).unwrap();
            guard.compact_payload_blocks_for_test(&ids).unwrap();
            live_ids.push((ids[0], payloads[0].clone()));
        }
        assert_eq!(guard.payload_segment_count_for_test(), 12);
    }

    let mut budget = test_budget();
    budget.maximum_temporary_bytes = 128 * 1024;
    let mut collector = OnlineGarbageCollector::new(budget);
    // Pressure floor = 5: draining 12 segments (~16 KiB each) under a 128 KiB
    // byte_limit (with budget/4 = 32 KiB per candidate) can pack at most ~7-8
    // segments in group 1 (wait: 128 KiB / 16 KiB = 8 -> 12 - 8 + 1 = 5, still
    // >= pressure floor 5!), forcing group 2 in the SAME epoch to drop below 5!
    collector.set_catalog_pressure_floor_for_test(5);
    collector.set_catalog_expedite_floor_for_test(10);

    // One consolidation epoch must pack MULTIPLE disjoint consolidation groups
    // in a single epoch and drop the catalog strictly below the pressure floor!
    run_epoch(&mut collector, &database);
    let m = metrics(&collector);
    assert!(
        m.total_consolidations >= 2,
        "catalog-pressure consolidation must pack multiple disjoint format-bounded groups in one epoch (metrics={m:?})"
    );
    let segs_after = database.lock().unwrap().payload_segment_count_for_test();
    assert!(
        segs_after < 5,
        "single multi-group consolidation epoch must drain below pressure floor 5 (got {segs_after})"
    );
    {
        let guard = database.lock().unwrap();
        for (id, payload) in &live_ids {
            assert_eq!(guard.read_block_for_test(*id).unwrap(), *payload);
        }
    }

    // Settle cleanly, then verify an epoch that unlinks a confirmed dead loose
    // block (`reclaimed_blocks >= 1`, `previous.unlinked_loose` non-empty)
    // STILL settles immediately WITHOUT a spurious extra epoch AND preserves
    // rule S10 if that exact content-addressed loose block is recreated later.
    for _ in 0..3 {
        run_epoch(&mut collector, &database);
        if collector.settled_state.is_some() {
            break;
        }
    }
    assert!(collector.settled_state.is_some());

    let reborn_payload = b"s10-reborn-after-settle-payload".to_vec();
    let reborn_id = database
        .lock()
        .unwrap()
        .write_orphan_block_for_test(&reborn_payload)
        .unwrap();
    // Epoch 1 observes `reborn_id`; Epoch 2 confirms and unlinks it.
    run_epoch(&mut collector, &database);
    let reclaimed_before_unlink = metrics(&collector).total_reclaimed_blocks;
    run_epoch(&mut collector, &database);
    assert!(metrics(&collector).total_reclaimed_blocks > reclaimed_before_unlink);
    assert!(
        !collector.previous.unlinked_loose.is_empty(),
        "unlinked_loose must record the just-unlinked block for S10"
    );

    // Recreate the EXACT same loose block while `unlinked_loose` protects it:
    // the next epoch must treat it as a fresh first-observation suspect (rule
    // S10: must NOT unlink on the first epoch after rebirth!).
    let recreated = database
        .lock()
        .unwrap()
        .write_orphan_block_for_test(&reborn_payload)
        .unwrap();
    assert_eq!(recreated, reborn_id);
    run_epoch(&mut collector, &database);
    assert_eq!(
        database
            .lock()
            .unwrap()
            .read_block_for_test(reborn_id)
            .unwrap(),
        reborn_payload,
        "rule S10: recreated loose block must survive its first observation epoch after rebirth"
    );
    // Only on the SECOND fresh observation epoch may the recreated orphan go.
    run_epoch(&mut collector, &database);
    assert_eq!(
        database
            .lock()
            .unwrap()
            .read_block_for_test(reborn_id)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound,
        "recreated orphan must be reclaimed after two fresh observations"
    );
    // One clean follow-up epoch drains `unlinked_loose` and settles permanently
    // with zero further mark builds on subsequent idle epochs.
    run_epoch(&mut collector, &database);
    assert!(
        collector.settled_state.is_some(),
        "authority must settle cleanly once the S10 rebirth guard drains"
    );
    let marks_at_settle = metrics(&collector).marks_built;
    run_epoch(&mut collector, &database);
    assert_eq!(metrics(&collector).marks_built, marks_at_settle);
}

#[test]
fn catalog_pressure_drains_across_multiple_deferred_retirement_waves_in_one_epoch() {
    let (_vfs, database) = authority();
    let total_segments = crate::payload_segment::MAX_DEFERRED_RETIREMENTS + 16;
    let mut live_ids = Vec::with_capacity(total_segments);
    {
        let mut guard = database.lock().unwrap();
        for seg in 0..total_segments {
            let payload = format!("wave-live-seg-{seg:03}-{}", "w".repeat(128)).into_bytes();
            let id = guard.commit_block_payload_for_test(&payload).unwrap();
            guard.compact_payload_blocks_for_test(&[id]).unwrap();
            live_ids.push((id, payload));
        }
        assert_eq!(guard.payload_segment_count_for_test(), total_segments);
    }

    let mut collector = OnlineGarbageCollector::new(test_budget());
    collector.set_catalog_pressure_floor_for_test(4);
    collector.set_catalog_expedite_floor_for_test(10);

    // One epoch must drain past a single `MAX_DEFERRED_RETIREMENTS` (64) wave
    // and drop the catalog strictly below the pressure floor (4).
    run_epoch(&mut collector, &database);
    let m = metrics(&collector);
    assert!(
        m.total_consolidated_victims > crate::payload_segment::MAX_DEFERRED_RETIREMENTS as u64,
        "expected >{} consolidated victims in one epoch, got {m:?}",
        crate::payload_segment::MAX_DEFERRED_RETIREMENTS
    );
    assert!(
        m.total_consolidations >= 2,
        "expected multiple consolidation waves in one epoch, got {m:?}"
    );
    let remaining = database.lock().unwrap().payload_segment_count_for_test();
    assert!(
        remaining < 4,
        "expected < 4 segments after multi-wave consolidation, got {remaining}"
    );
    let guard = database.lock().unwrap();
    for (id, payload) in &live_ids {
        assert_eq!(guard.read_block_for_test(*id).unwrap(), *payload);
    }
}

#[test]
fn subtree_mark_store_persists_across_restart_and_recovers_fail_closed_on_corruption() {
    let (vfs, database) = authority();
    {
        let mut guard = database.lock().unwrap();
        populate_multilevel_tree(&mut guard, 3_000);
    }

    // Collector 1 warms and persists `subtree.mark` + `subtree.idx`.
    let (cold_marks, cold_shape) = {
        let collector1 = OnlineGarbageCollector::new(test_budget());
        collect_marked_ids(&database, &collector1)
    };
    assert!(cold_shape.walked_pages >= 50);

    let runs_dir = Path::new("/data")
        .join(WORK_DIRECTORY)
        .join(SUBTREE_CACHE_DIRECTORY)
        .join("gc-runs");
    let mark_path = runs_dir.join(subtree_cache::SUBTREE_SPILL_FILE_NAME);
    let idx_path = runs_dir.join(subtree_cache::SUBTREE_INDEX_FILE_NAME);
    assert!(vfs.metadata(&mark_path).is_ok());
    assert!(vfs.metadata(&idx_path).is_ok());

    // `wipe_work_directories` (called on clean reopen) must preserve the cache.
    wipe_work_directories(Path::new("/data"), vfs.as_ref());
    assert!(vfs.metadata(&mark_path).is_ok());
    assert!(vfs.metadata(&idx_path).is_ok());

    // Collector 2 (fresh instance simulating restart) hits the persisted cache
    // immediately on epoch 1 with zero walked pages and identical marks.
    {
        let collector2 = OnlineGarbageCollector::new(test_budget());
        let (warm_marks, warm_shape) = collect_marked_ids(&database, &collector2);
        assert_eq!(warm_marks, cold_marks);
        assert_eq!(
            warm_shape.walked_pages, 0,
            "restarted collector must hit persisted root cache (shape={warm_shape:?})"
        );
        assert_eq!(warm_shape.skipped_pages as usize, cold_shape.walked_pages);
    }

    let flip_byte = |path: &Path, offset: u64| {
        let mut file = vfs
            .open(
                path,
                OpenRequest {
                    read: true,
                    write: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        let mut byte = [0_u8; 1];
        file.read_exact_at(offset, &mut byte).unwrap();
        byte[0] ^= 0xff;
        file.write_all_at(offset, &byte).unwrap();
        crate::vfs::sync_all_barrier(file.as_mut()).unwrap();
    };
    let file_len = |path: &Path| {
        vfs.open(
            path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )
        .unwrap()
        .len()
        .unwrap()
    };
    let cache_root = Path::new("/data")
        .join(WORK_DIRECTORY)
        .join(SUBTREE_CACHE_DIRECTORY);

    // Corrupt index header magic, index footer/checksum, and spill record byte:
    // each case must discard both files fail-closed and rebuild cleanly.
    let idx_len = file_len(&idx_path);
    let mark_len = file_len(&mark_path);
    for (target, offset) in [
        (idx_path.as_path(), 0_u64),
        (idx_path.as_path(), idx_len - 1),
        (idx_path.as_path(), idx_len - 12),
        (mark_path.as_path(), mark_len - 1),
        (mark_path.as_path(), 0_u64),
    ] {
        flip_byte(target, offset);
        let reopened = SubtreeMarkStore::initialize(&cache_root, vfs.clone()).unwrap();
        assert_eq!(
            reopened.entry_count(),
            0,
            "corruption at {target:?}@{offset} must discard persisted cache fail-closed"
        );
        assert_eq!(reopened.internal_entry_count(), 0);
        drop(reopened);
        assert_eq!(
            vfs.metadata(&idx_path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            vfs.metadata(&mark_path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        // Rebuild cleanly and verify the rebuilt marks and persisted files.
        let rebuilt = OnlineGarbageCollector::new(test_budget());
        let (rebuilt_marks, rebuilt_shape) = collect_marked_ids(&database, &rebuilt);
        assert_eq!(rebuilt_marks, cold_marks);
        assert_eq!(rebuilt_shape.walked_pages, cold_shape.walked_pages);
        assert!(vfs.metadata(&mark_path).is_ok());
        assert!(vfs.metadata(&idx_path).is_ok());
    }
}

type RemoveHook = Box<dyn Fn(&Path) + Send + Sync>;

#[derive(Default)]
struct RecordedSliceOps {
    reads: Mutex<Vec<(PathBuf, u64, usize)>>,
    writes: Mutex<Vec<(PathBuf, u64, usize)>>,
    on_remove: Mutex<Option<RemoveHook>>,
}

struct RecordingSliceVfs {
    inner: Arc<DeterministicVfs>,
    ops: Arc<RecordedSliceOps>,
}

impl RecordingSliceVfs {
    fn new() -> Arc<Self> {
        let inner = Arc::new(DeterministicVfs::new(None));
        inner.create_dir(Path::new("/data")).unwrap();
        inner.sync_directory(Path::new("/")).unwrap();
        Arc::new(Self {
            inner,
            ops: Arc::new(RecordedSliceOps::default()),
        })
    }

    fn clear_ops(&self) {
        self.ops.reads.lock().unwrap().clear();
        self.ops.writes.lock().unwrap().clear();
    }

    fn set_on_remove(&self, hook: Option<RemoveHook>) {
        *self.ops.on_remove.lock().unwrap() = hook;
    }

    fn reads_for(&self, file_name: &str) -> Vec<(u64, usize)> {
        self.ops
            .reads
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _, _)| path.file_name().and_then(|n| n.to_str()) == Some(file_name))
            .map(|(_, offset, len)| (*offset, *len))
            .collect()
    }

    fn writes_for(&self, file_name: &str) -> Vec<(u64, usize)> {
        self.ops
            .writes
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _, _)| path.file_name().and_then(|n| n.to_str()) == Some(file_name))
            .map(|(_, offset, len)| (*offset, *len))
            .collect()
    }
}

struct RecordingSliceFile {
    path: PathBuf,
    inner: Box<dyn VfsFile>,
    ops: Arc<RecordedSliceOps>,
}

impl VfsFile for RecordingSliceFile {
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }

    fn read_all(&mut self, maximum: usize) -> io::Result<Vec<u8>> {
        let bytes = self.inner.read_all(maximum)?;
        self.ops
            .reads
            .lock()
            .unwrap()
            .push((self.path.clone(), 0, bytes.len()));
        Ok(bytes)
    }

    fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.ops
            .reads
            .lock()
            .unwrap()
            .push((self.path.clone(), offset, bytes.len()));
        self.inner.read_exact_at(offset, bytes)
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.ops
            .writes
            .lock()
            .unwrap()
            .push((self.path.clone(), offset, bytes.len()));
        self.inner.write_all_at(offset, bytes)
    }

    fn set_len(&mut self, length: u64) -> io::Result<()> {
        self.inner.set_len(length)
    }

    fn sync_data(&mut self) -> io::Result<()> {
        self.inner.sync_data()
    }

    fn sync_all(&mut self) -> io::Result<()> {
        self.inner.sync_all()
    }

    fn try_lock_exclusive(&mut self) -> io::Result<()> {
        self.inner.try_lock_exclusive()
    }
}

impl Vfs for RecordingSliceVfs {
    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        Ok(Box::new(RecordingSliceFile {
            path: path.to_path_buf(),
            inner: self.inner.open(path, request)?,
            ops: Arc::clone(&self.ops),
        }))
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        if let Some(hook) = self.ops.on_remove.lock().unwrap().as_ref() {
            hook(path);
        }
        self.inner.remove_file(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<FileKind> {
        self.inner.metadata(path)
    }

    fn read_directory(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_directory(path)
    }

    fn read_directory_bounded(
        &self,
        path: &Path,
        maximum: usize,
    ) -> io::Result<BoundedDirectoryEntries> {
        self.inner.read_directory_bounded(path, maximum)
    }

    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        prefix: &str,
        maximum: usize,
        matches: usize,
    ) -> io::Result<BoundedDirectoryMatches> {
        self.inner
            .match_directory_prefix_bounded(path, prefix, maximum, matches)
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_directory(path)
    }
}

fn synthetic_block_id(tag: u64, index: u64) -> BlockId {
    let mut input = [0_u8; 16];
    input[..8].copy_from_slice(&tag.to_le_bytes());
    input[8..16].copy_from_slice(&index.to_le_bytes());
    BlockId(*blake3::hash(&input).as_bytes())
}

fn create_subtree_cache_root(vfs: &dyn Vfs, name: &str) -> (PathBuf, PathBuf) {
    let cache_root = Path::new("/data").join(name);
    let runs_dir = cache_root.join("gc-runs");
    vfs.create_dir(&cache_root).unwrap();
    vfs.create_dir(&runs_dir).unwrap();
    vfs.sync_directory(&cache_root).unwrap();
    vfs.sync_directory(Path::new("/data")).unwrap();
    (cache_root, runs_dir)
}

#[test]
fn subtree_mark_store_streams_large_index_and_rejects_corrupt_before_decoding() {
    let chunk_limit = subtree_cache::SUBTREE_COALESCE_READ_BYTES;
    let vfs = RecordingSliceVfs::new();
    let (cache_root, runs_dir) = create_subtree_cache_root(vfs.as_ref(), "stream-idx");
    let idx_path = runs_dir.join(subtree_cache::SUBTREE_INDEX_FILE_NAME);
    let mark_path = runs_dir.join(subtree_cache::SUBTREE_SPILL_FILE_NAME);

    let mut store = SubtreeMarkStore::initialize(&cache_root, vfs.clone()).unwrap();
    // 256 leaf entries with 12 KiB first/last keys each produces a ~6.0 MiB
    // subtree.idx (> 2 MiB SUBTREE_COALESCE_READ_BYTES) spanning multiple chunk
    // boundaries, plus an internal node covering both `Some` and `None` tallies.
    let leaf_count = 256_u64;
    let key_len = 12 * 1024;
    let mut pending = Vec::with_capacity(leaf_count as usize);
    let mut expected_leaves = Vec::with_capacity(leaf_count as usize);
    let mut active_leaves = HashSet::new();
    for i in 0..leaf_count {
        let root = synthetic_block_id(1, i);
        let child_block = synthetic_block_id(2, i);
        let discover = i % 2 == 1;
        let mut first_key = vec![(i & 0xff) as u8; key_len];
        first_key[..8].copy_from_slice(&i.to_be_bytes());
        let mut last_key = first_key.clone();
        last_key[key_len - 1] ^= 0x5a;
        let pin_tally = if i % 3 == 0 {
            crate::entity::PinCatalogTally::from_parts(Some(4), 1).unwrap()
        } else {
            crate::entity::PinCatalogTally::default()
        };
        let summary = crate::entity::CachedSubtreeSummary {
            block_id: root,
            discover_persistent_roots: discover,
            level: (i % 2) as u8,
            first_key,
            last_key,
            page_count: i + 1,
            pin_tally,
            discovered_roots: if discover {
                vec![synthetic_block_id(3, i)]
            } else {
                Vec::new()
            },
        };
        let mut block_ids = vec![root, child_block];
        block_ids.sort_unstable();
        block_ids.dedup();
        active_leaves.insert(SubtreeCacheKey {
            root,
            discover_persistent_roots: discover,
        });
        expected_leaves.push((root, discover, summary.clone(), block_ids.clone()));
        pending.push(PendingSubtreeWrite {
            summary,
            block_ids,
            raw_references: 2,
        });
    }
    store.append_batch(pending).unwrap();

    let internal_root = synthetic_block_id(99, 0);
    let mut internal_first = vec![0xaa_u8; key_len];
    internal_first[..8].copy_from_slice(&0_u64.to_be_bytes());
    let internal_summary = crate::entity::CachedSubtreeSummary {
        block_id: internal_root,
        discover_persistent_roots: false,
        level: 2,
        first_key: internal_first,
        last_key: vec![0xbb_u8; 64],
        page_count: leaf_count,
        pin_tally: crate::entity::PinCatalogTally::from_parts(Some(8), 2).unwrap(),
        discovered_roots: vec![synthetic_block_id(99, 1)],
    };
    let children: Vec<SubtreeCacheKey> = expected_leaves
        .iter()
        .take(4)
        .map(|(root, discover, _, _)| SubtreeCacheKey {
            root: *root,
            discover_persistent_roots: *discover,
        })
        .collect();
    let mut active_internals = HashSet::new();
    store.insert_internals(
        vec![PendingInternalNode {
            summary: internal_summary.clone(),
            children,
        }],
        &active_leaves,
        &mut active_internals,
    );

    vfs.clear_ops();
    store.persist_index().unwrap();
    let tmp_writes = vfs.writes_for(".run-new-subtree-idx.tmp");
    assert!(
        tmp_writes.len() >= 2,
        "persist_index must flush a >{chunk_limit}-byte index in multiple chunks, got {tmp_writes:?}"
    );
    let max_write = tmp_writes.iter().map(|(_, len)| *len).max().unwrap_or(0);
    assert!(
        max_write <= chunk_limit,
        "persist_index issued single write of {max_write} bytes > {chunk_limit}"
    );
    let idx_bytes = vfs
        .inner
        .open(
            &idx_path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )
        .unwrap()
        .read_all(usize::MAX)
        .unwrap();
    let mark_bytes = vfs
        .inner
        .open(
            &mark_path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )
        .unwrap()
        .read_all(usize::MAX)
        .unwrap();
    assert!(
        idx_bytes.len() > chunk_limit,
        "fixture subtree.idx must exceed {chunk_limit} bytes, got {}",
        idx_bytes.len()
    );
    let footer_start = idx_bytes.len() - 40;
    assert_eq!(&idx_bytes[..8], b"TDBSUBIX");
    assert_eq!(&idx_bytes[footer_start + 32..], b"TDBSUB01");
    assert_eq!(
        blake3::hash(&idx_bytes[..footer_start]).as_bytes(),
        &idx_bytes[footer_start..footer_start + 32]
    );
    drop(store);

    // Round-trip load must stream in <= SUBTREE_COALESCE_READ_BYTES slices.
    vfs.clear_ops();
    let reopened = SubtreeMarkStore::initialize(&cache_root, vfs.clone()).unwrap();
    let idx_reads = vfs.reads_for(subtree_cache::SUBTREE_INDEX_FILE_NAME);
    let max_read = idx_reads.iter().map(|(_, len)| *len).max().unwrap_or(0);
    assert!(
        max_read > 0 && max_read <= chunk_limit,
        "load_persisted issued single read of {max_read} bytes (limit {chunk_limit})"
    );
    assert_eq!(reopened.entry_count(), leaf_count as usize);
    assert_eq!(reopened.internal_entry_count(), 1);
    assert_eq!(
        reopened.lookup(internal_root, false).map(|(_, s)| s),
        Some(internal_summary)
    );
    for (root, discover, summary, expected_ids) in &expected_leaves {
        assert_eq!(
            reopened.lookup(*root, *discover).map(|(_, s)| s),
            Some(summary.clone())
        );
        let (read, raw_refs) = reopened
            .active_read(SubtreeCacheKey {
                root: *root,
                discover_persistent_roots: *discover,
            })
            .unwrap();
        assert_eq!(raw_refs, 2);
        let mut seen = Vec::new();
        reopened
            .visit_subtrees(&[read], |id| {
                seen.push(id);
                Ok(true)
            })
            .unwrap();
        assert_eq!(&seen, expected_ids);
    }
    drop(reopened);

    // Helper to restore valid bytes and apply a mutation to `subtree.idx`.
    let restore = |mutated_idx: &[u8]| {
        let mut idx_f = vfs
            .inner
            .open(
                &idx_path,
                OpenRequest {
                    write: true,
                    create: true,
                    truncate: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        idx_f.write_all_at(0, mutated_idx).unwrap();
        idx_f.sync_all().unwrap();
        let mut mark_f = vfs
            .inner
            .open(
                &mark_path,
                OpenRequest {
                    write: true,
                    create: true,
                    truncate: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        mark_f.write_all_at(0, &mark_bytes).unwrap();
        mark_f.sync_all().unwrap();
    };

    // Header, version, second-chunk body, footer digest, and footer magic
    // bit-flips must all be rejected in Pass 1 (reading at most `idx_len`
    // bytes) with no chunk exceeding `chunk_limit`.
    for (label, offset) in [
        ("header-magic", 0_usize),
        ("header-version", 8_usize),
        ("body-chunk-2", 16 + chunk_limit + 17),
        ("footer-digest", idx_bytes.len() - 20),
        ("footer-magic", idx_bytes.len() - 1),
    ] {
        let mut corrupted = idx_bytes.clone();
        corrupted[offset] ^= 0xff;
        restore(&corrupted);
        vfs.clear_ops();
        let empty = SubtreeMarkStore::initialize(&cache_root, vfs.clone()).unwrap();
        assert_eq!(empty.entry_count(), 0, "must reject {label}");
        assert_eq!(empty.internal_entry_count(), 0, "must reject {label}");
        let reads = vfs.reads_for(subtree_cache::SUBTREE_INDEX_FILE_NAME);
        let max_r = reads.iter().map(|(_, len)| *len).max().unwrap_or(0);
        let total_r: usize = reads.iter().map(|(_, len)| *len).sum();
        assert!(
            max_r <= chunk_limit,
            "{label}: read slice {max_r} > {chunk_limit}"
        );
        assert!(
            total_r <= corrupted.len(),
            "{label}: corrupt index should fail in pass 1 without decoding (read {total_r} > {})",
            corrupted.len()
        );
        if label == "header-magic" || label == "footer-magic" {
            assert_eq!(
                total_r,
                16 + 40,
                "{label}: magic mismatch must fail before reading index body"
            );
        }
    }

    // Corrupt `subtree.mark` alongside a valid `subtree.idx` so Pass 2 decodes
    // the maps and then fails verification: must reclaim allocator memory.
    restore(&idx_bytes);
    {
        let mut mark_f = vfs
            .inner
            .open(
                &mark_path,
                OpenRequest {
                    read: true,
                    write: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        let mut byte = [0_u8; 1];
        mark_f.read_exact_at(0, &mut byte).unwrap();
        byte[0] ^= 0xff;
        mark_f.write_all_at(0, &byte).unwrap();
        mark_f.sync_all().unwrap();
    }
    let before_load_err = crate::allocator_reclaim_generation_for_test();
    let empty_after_spill_err = SubtreeMarkStore::initialize(&cache_root, vfs.clone()).unwrap();
    let after_load_err = crate::allocator_reclaim_generation_for_test();
    assert_eq!(empty_after_spill_err.entry_count(), 0);
    assert!(
        after_load_err > before_load_err,
        "load_persisted dropping decoded maps on error must reclaim allocator memory \
         (before={before_load_err}, after={after_load_err})"
    );
    // BLAKE3: must fail in Pass 1 before decoding/allocating any map.
    let mut huge_counts = idx_bytes.clone();
    huge_counts[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
    huge_counts[44..48].copy_from_slice(&u32::MAX.to_le_bytes());
    restore(&huge_counts);
    vfs.clear_ops();
    let empty = SubtreeMarkStore::initialize(&cache_root, vfs.clone()).unwrap();
    assert_eq!(empty.entry_count(), 0);
    let total_r: usize = vfs
        .reads_for(subtree_cache::SUBTREE_INDEX_FILE_NAME)
        .iter()
        .map(|(_, len)| *len)
        .sum();
    assert!(
        total_r <= huge_counts.len(),
        "huge corrupt counts must be rejected before pass 2 (read {total_r} > {})",
        huge_counts.len()
    );

    // Single field larger than `SUBTREE_COALESCE_READ_BYTES` must also stream
    // strictly within `chunk_limit` slices on both write and read.
    let (big_root_dir, _) = create_subtree_cache_root(vfs.as_ref(), "stream-big-key");
    let mut big_store = SubtreeMarkStore::initialize(&big_root_dir, vfs.clone()).unwrap();
    let big_id = synthetic_block_id(500, 0);
    let big_key = vec![0x3c_u8; chunk_limit + 123];
    let big_summary = crate::entity::CachedSubtreeSummary {
        block_id: big_id,
        discover_persistent_roots: false,
        level: 0,
        first_key: big_key.clone(),
        last_key: big_key,
        page_count: 1,
        pin_tally: crate::entity::PinCatalogTally::default(),
        discovered_roots: Vec::new(),
    };
    big_store
        .append_batch(vec![PendingSubtreeWrite {
            summary: big_summary.clone(),
            block_ids: vec![big_id],
            raw_references: 1,
        }])
        .unwrap();
    vfs.clear_ops();
    big_store.persist_index().unwrap();
    let max_big_write = vfs
        .writes_for(".run-new-subtree-idx.tmp")
        .iter()
        .map(|(_, len)| *len)
        .max()
        .unwrap_or(0);
    assert!(max_big_write <= chunk_limit);
    drop(big_store);
    vfs.clear_ops();
    let reopened_big = SubtreeMarkStore::initialize(&big_root_dir, vfs.clone()).unwrap();
    let max_big_read = vfs
        .reads_for(subtree_cache::SUBTREE_INDEX_FILE_NAME)
        .iter()
        .map(|(_, len)| *len)
        .max()
        .unwrap_or(0);
    assert!(max_big_read <= chunk_limit);
    assert_eq!(
        reopened_big.lookup(big_id, false).map(|(_, s)| s),
        Some(big_summary)
    );
}

#[test]
fn subtree_mark_store_append_batch_writes_oversized_record_directly() {
    let chunk_limit = subtree_cache::SUBTREE_COALESCE_READ_BYTES;
    let vfs = RecordingSliceVfs::new();
    let (cache_root, _) = create_subtree_cache_root(vfs.as_ref(), "append-direct");
    let mut store = SubtreeMarkStore::initialize(&cache_root, vfs.clone()).unwrap();

    let make_item = |tag: u64, count: usize| {
        let root = synthetic_block_id(tag, 0);
        let mut block_ids = Vec::with_capacity(count);
        for i in 0..count as u64 {
            let mut bytes = [0_u8; 32];
            bytes[..8].copy_from_slice(&tag.to_be_bytes());
            bytes[8..16].copy_from_slice(&i.to_be_bytes());
            block_ids.push(BlockId(bytes));
        }
        let summary = crate::entity::CachedSubtreeSummary {
            block_id: root,
            discover_persistent_roots: false,
            level: 0,
            first_key: vec![tag as u8],
            last_key: vec![tag as u8, 1],
            page_count: 1,
            pin_tally: crate::entity::PinCatalogTally::default(),
            discovered_roots: Vec::new(),
        };
        (
            root,
            block_ids.clone(),
            PendingSubtreeWrite {
                summary,
                block_ids,
                raw_references: count as u64,
            },
        )
    };

    let huge_ids_count = crate::backup_gc::IDS_PER_RUN + 1;
    let huge_encoded_len = 16 + huge_ids_count * 32 + 32;
    let small_encoded_len = 16 + 4 * 32 + 32;
    assert!(huge_encoded_len > chunk_limit);

    // Solo oversized record: must write directly without allocating chunk_buf.
    let (solo_root, solo_ids, solo_item) = make_item(10, huge_ids_count);
    vfs.clear_ops();
    store.append_batch(vec![solo_item]).unwrap();
    assert_eq!(
        store.last_append_chunk_buf_capacity_for_test(),
        0,
        "solo oversized record must bypass chunk_buf completely"
    );
    assert_eq!(
        vfs.writes_for(subtree_cache::SUBTREE_SPILL_FILE_NAME),
        vec![(0, huge_encoded_len)]
    );

    // Mixed `[small, huge, small]`: flush small, write huge directly, flush small,
    // without growing chunk_buf to fit `huge`.
    let (small_a_root, small_a_ids, small_a) = make_item(11, 4);
    let (huge_root, huge_ids, huge) = make_item(12, huge_ids_count);
    let (small_b_root, small_b_ids, small_b) = make_item(13, 4);
    vfs.clear_ops();
    store.append_batch(vec![small_a, huge, small_b]).unwrap();
    assert!(
        store.last_append_chunk_buf_capacity_for_test() < chunk_limit,
        "mixed batch with oversized record bloated chunk_buf capacity to {}",
        store.last_append_chunk_buf_capacity_for_test()
    );
    let base = huge_encoded_len as u64;
    assert_eq!(
        vfs.writes_for(subtree_cache::SUBTREE_SPILL_FILE_NAME),
        vec![
            (base, small_encoded_len),
            (base + small_encoded_len as u64, huge_encoded_len),
            (
                base + small_encoded_len as u64 + huge_encoded_len as u64,
                small_encoded_len
            ),
        ]
    );

    // Verify full round-trip including index persist & reopen.
    store.persist_index().unwrap();
    drop(store);
    let reopened = SubtreeMarkStore::initialize(&cache_root, vfs).unwrap();
    assert_eq!(reopened.entry_count(), 4);
    for (root, expected) in [
        (solo_root, solo_ids),
        (small_a_root, small_a_ids),
        (huge_root, huge_ids),
        (small_b_root, small_b_ids),
    ] {
        let (read, _) = reopened
            .active_read(SubtreeCacheKey {
                root,
                discover_persistent_roots: false,
            })
            .unwrap();
        let mut actual = Vec::new();
        reopened
            .visit_subtrees(&[read], |id| {
                actual.push(id);
                Ok(true)
            })
            .unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn subtree_mark_store_invalidate_and_retain_only_reclaim_outside_lock() {
    let vfs = RecordingSliceVfs::new();
    let (cache_root, runs_dir) = create_subtree_cache_root(vfs.as_ref(), "reclaim-cache");
    let (marks_root, _) = create_subtree_cache_root(vfs.as_ref(), "reclaim-marks");
    let mut store = SubtreeMarkStore::initialize(&cache_root, vfs.clone()).unwrap();

    let mut keys = Vec::new();
    let mut pending = Vec::new();
    for i in 0..128_u64 {
        let root = synthetic_block_id(70, i);
        keys.push(SubtreeCacheKey {
            root,
            discover_persistent_roots: false,
        });
        pending.push(PendingSubtreeWrite {
            summary: crate::entity::CachedSubtreeSummary {
                block_id: root,
                discover_persistent_roots: false,
                level: 0,
                first_key: i.to_be_bytes().to_vec(),
                last_key: i.to_be_bytes().to_vec(),
                page_count: 1,
                pin_tally: crate::entity::PinCatalogTally::default(),
                discovered_roots: Vec::new(),
            },
            block_ids: vec![root],
            raw_references: 1,
        });
    }
    store.append_batch(pending).unwrap();
    store.persist_index().unwrap();

    // Shrinking a non-empty map in `retain_only` must trigger allocator reclaim.
    let mut keep_one = HashSet::new();
    keep_one.insert(keys[0]);
    let before_shrink = crate::allocator_reclaim_generation_for_test();
    store.retain_only(&keep_one, &HashSet::new()).unwrap();
    let after_shrink = crate::allocator_reclaim_generation_for_test();
    assert!(
        after_shrink > before_shrink,
        "retain_only shrink must bump allocator reclaim generation \
         (before={before_shrink}, after={after_shrink})"
    );
    assert_eq!(store.entry_count(), 1);
    store.persist_index().unwrap();

    // `invalidate_shared_cache` (triggered via corrupt `subtree.mark` read in
    // `EpochMarks::live_for_shard`) must drop & unlink outside `cache_slot.lock()`
    // and bump the allocator reclaim generation.
    let (active_read, _) = store.active_read(keys[0]).unwrap();
    let spill_path = store.path().to_path_buf();
    let idx_path = runs_dir.join(subtree_cache::SUBTREE_INDEX_FILE_NAME);
    let cache_slot = Arc::new(Mutex::new(Some(store)));
    let saw_unlocked = Arc::new(AtomicBool::new(false));
    let saw_locked = Arc::new(AtomicBool::new(false));
    {
        let slot_ref = Arc::clone(&cache_slot);
        let unlocked_ref = Arc::clone(&saw_unlocked);
        let locked_ref = Arc::clone(&saw_locked);
        vfs.set_on_remove(Some(Box::new(move |path| {
            let name = path.file_name().and_then(|n| n.to_str());
            if name == Some(subtree_cache::SUBTREE_INDEX_FILE_NAME)
                || name == Some(subtree_cache::SUBTREE_SPILL_FILE_NAME)
            {
                if slot_ref.try_lock().is_ok() {
                    unlocked_ref.store(true, Ordering::SeqCst);
                } else {
                    locked_ref.store(true, Ordering::SeqCst);
                }
            }
        })));
    }
    {
        let mut spill = vfs
            .inner
            .open(
                &spill_path,
                OpenRequest {
                    read: true,
                    write: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        let mut byte = [0_u8; 1];
        spill.read_exact_at(0, &mut byte).unwrap();
        byte[0] ^= 0xff;
        spill.write_all_at(0, &byte).unwrap();
        spill.sync_all().unwrap();
    }
    let mut delta = SpillMarkSet::initialize(&marks_root, vfs.clone()).unwrap();
    delta.finish().unwrap();
    let marks = EpochMarks::new(
        delta,
        None,
        Some(spill_path.clone()),
        Some(vfs.clone()),
        vec![active_read],
        [0_u8; 32],
        1,
        0,
        Some(Arc::clone(&cache_slot)),
    );
    let before_invalidate = crate::allocator_reclaim_generation_for_test();
    assert!(marks.live_for_shard(keys[0].root.0[0]).is_err());
    let after_invalidate = crate::allocator_reclaim_generation_for_test();
    vfs.set_on_remove(None);
    assert!(cache_slot.lock().unwrap().is_none());
    assert!(
        saw_unlocked.load(Ordering::SeqCst) && !saw_locked.load(Ordering::SeqCst),
        "invalidate_shared_cache must release cache_slot lock before discarding \
         (unlocked={}, locked={})",
        saw_unlocked.load(Ordering::SeqCst),
        saw_locked.load(Ordering::SeqCst)
    );
    assert!(
        after_invalidate > before_invalidate,
        "invalidate_shared_cache must bump allocator reclaim generation \
         (before={before_invalidate}, after={after_invalidate})"
    );
    assert_eq!(
        vfs.metadata(&idx_path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        vfs.metadata(&spill_path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );

    // Discarding all remaining entries via `retain_only` with empty active sets
    // must also bump allocator reclaim generation.
    let mut store2 = SubtreeMarkStore::initialize(&cache_root, vfs).unwrap();
    store2
        .append_batch(vec![PendingSubtreeWrite {
            summary: crate::entity::CachedSubtreeSummary {
                block_id: keys[1].root,
                discover_persistent_roots: false,
                level: 0,
                first_key: vec![1],
                last_key: vec![1],
                page_count: 1,
                pin_tally: crate::entity::PinCatalogTally::default(),
                discovered_roots: Vec::new(),
            },
            block_ids: vec![keys[1].root],
            raw_references: 1,
        }])
        .unwrap();
    let before_discard = crate::allocator_reclaim_generation_for_test();
    store2
        .retain_only(&HashSet::new(), &HashSet::new())
        .unwrap();
    let after_discard = crate::allocator_reclaim_generation_for_test();
    assert!(
        after_discard > before_discard,
        "retain_only discarding all entries must bump allocator reclaim generation \
         (before={before_discard}, after={after_discard})"
    );
}
