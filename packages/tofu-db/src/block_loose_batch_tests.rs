//! Loose batch publication (`BlockStore::flush_pending_selection`): per-shard
//! durability, concurrent shard workers, fault retention and retry, stage
//! attribution, and the shard directory barrier across a failed creator.
use super::*;
use crate::vfs::{DeterministicVfs, FaultAction, Operation, RealVfs};
use std::collections::HashSet;
use std::sync::Condvar;
use std::thread::ThreadId;
use std::time::Duration;

const DATA: &str = "/data";

fn simulated_store(vfs: &DeterministicVfs) -> BlockStore {
    vfs.create_dir(Path::new(DATA)).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let store = BlockStore::initialize_with_vfs(Path::new(DATA), Arc::new(vfs.clone())).unwrap();
    store.set_cache_capacity_bytes(0).unwrap();
    store
}

fn concurrent_store() -> (DeterministicVfs, BlockStore) {
    let vfs = DeterministicVfs::new(None);
    vfs.allow_concurrent_file_publication().unwrap();
    let store = simulated_store(&vfs);
    (vfs, store)
}

/// Distinct staged payloads whose IDs land in more than one hash shard.
fn staged_batch(store: &BlockStore, count: usize) -> Vec<(BlockId, Vec<u8>)> {
    let staged: Vec<_> = (0..count)
        .map(|index| {
            let payload = format!("loose batch payload {index}").into_bytes();
            let (id, pending) = store.put_deferred_fresh(&payload).unwrap();
            assert!(pending);
            (id, payload)
        })
        .collect();
    let shards: HashSet<_> = staged
        .iter()
        .map(|(id, _)| store.shard_directory(*id))
        .collect();
    assert!(shards.len() > 1, "the batch must span several shards");
    staged
}

fn ids(staged: &[(BlockId, Vec<u8>)]) -> BTreeSet<BlockId> {
    staged.iter().map(|(id, _)| *id).collect()
}

fn assert_staged(store: &BlockStore, staged: &[(BlockId, Vec<u8>)]) {
    for (id, payload) in staged {
        assert_eq!(
            store.pending_payload(*id).unwrap().unwrap().as_slice(),
            payload.as_slice()
        );
    }
}

fn assert_retired(store: &BlockStore, staged: &[(BlockId, Vec<u8>)]) {
    for (id, _) in staged {
        assert!(store.pending_payload(*id).unwrap().is_none());
    }
}

/// Every block reads back after power loss and no temporary name survived.
fn assert_durable_after_power_loss(vfs: &DeterministicVfs, staged: &[(BlockId, Vec<u8>)]) {
    vfs.crash().unwrap();
    let reopened = BlockStore::open_with_vfs(Path::new(DATA), Arc::new(vfs.clone())).unwrap();
    reopened.set_cache_capacity_bytes(0).unwrap();
    for (id, payload) in staged {
        assert_eq!(&reopened.get(*id).unwrap(), payload);
    }
    for shard in vfs.read_directory(&reopened.root).unwrap() {
        for entry in vfs.read_directory(&shard).unwrap() {
            let name = entry.file_name().unwrap().to_string_lossy().into_owned();
            assert!(!name.starts_with(".new-"), "durable temporary {name}");
        }
    }
}

/// Operations of each kind that one fault-free batch of `count` performs.
fn operation_counts(count: usize) -> Vec<(Operation, usize)> {
    let (vfs, store) = concurrent_store();
    let staged = staged_batch(&store, count);
    vfs.arm_fault(None).unwrap();
    store.flush_pending_subset(&ids(&staged)).unwrap();
    let mut counts: Vec<(Operation, usize)> = Vec::new();
    for operation in vfs.trace().unwrap() {
        match counts.iter_mut().find(|(kind, _)| *kind == operation) {
            Some((_, count)) => *count += 1,
            None => counts.push((operation, 1)),
        }
    }
    counts
}

fn occurrences(counts: &[(Operation, usize)], operation: Operation) -> usize {
    counts
        .iter()
        .find(|(kind, _)| *kind == operation)
        .map_or(0, |(_, count)| *count)
}

fn shared_inputs(staged: &[(BlockId, Vec<u8>)]) -> Vec<PreparedBlockPayload> {
    staged
        .iter()
        .map(|(id, bytes)| {
            let input = PreparedBlockSource::new(bytes).unwrap().capture();
            assert_eq!(input.id(), *id);
            input
        })
        .collect()
}

#[test]
fn put_loose_retries_a_renamed_file_after_reopen_without_power_loss() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"history manifest waiting for its directory barrier".to_vec();
    let id = BlockId::for_payload(&payload);
    store.ensure_shard(id).unwrap();
    vfs.arm_operation_fault(
        Operation::SyncDirectory,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::Other),
    )
    .unwrap();
    assert_eq!(
        store.put_loose(&payload).unwrap_err().kind(),
        io::ErrorKind::Other
    );
    assert!(vfs.operation_fault_fired().unwrap());
    assert!(store.loose_metadata(id).unwrap().is_some());
    drop(store);

    vfs.arm_fault(None).unwrap();
    let reopened = BlockStore::open_with_vfs(Path::new(DATA), Arc::new(vfs.clone())).unwrap();
    vfs.arm_fault(None).unwrap();
    assert_eq!(reopened.put_loose(&payload).unwrap(), id);
    assert!(!vfs.trace().unwrap().contains(&Operation::Write));
    drop(reopened);
    assert_durable_after_power_loss(&vfs, &[(id, payload)]);
}

#[test]
fn put_loose_retries_a_shard_whose_root_barrier_failed_before_reopen() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"publication in a newly created hash shard".to_vec();
    let id = BlockId::for_payload(&payload);
    vfs.arm_operation_fault(
        Operation::SyncDirectory,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::Other),
    )
    .unwrap();
    assert_eq!(
        store.put_loose(&payload).unwrap_err().kind(),
        io::ErrorKind::Other
    );
    assert!(vfs.operation_fault_fired().unwrap());
    assert!(store.loose_metadata(id).unwrap().is_none());
    drop(store);

    vfs.arm_fault(None).unwrap();
    let reopened = BlockStore::open_with_vfs(Path::new(DATA), Arc::new(vfs.clone())).unwrap();
    assert_eq!(reopened.put_loose(&payload).unwrap(), id);
    drop(reopened);
    assert_durable_after_power_loss(&vfs, &[(id, payload)]);
}

#[test]
fn a_batch_publishes_all_new_shard_names_with_one_root_barrier() {
    for concurrent in [false, true] {
        let vfs = DeterministicVfs::new(None);
        if concurrent {
            vfs.allow_concurrent_file_publication().unwrap();
        }
        let store = simulated_store(&vfs);
        let staged = staged_batch(&store, 12);
        let shards = staged.iter().map(|(id, _)| id.0[0]).collect::<HashSet<_>>();
        vfs.arm_fault(None).unwrap();
        store.put_loose_batch(&shared_inputs(&staged)).unwrap();
        let trace = vfs.trace().unwrap();
        let first_rename = trace
            .iter()
            .position(|op| *op == Operation::Rename)
            .unwrap();
        let syncs = |ops: &[Operation]| {
            ops.iter()
                .filter(|op| **op == Operation::SyncDirectory)
                .count()
        };
        assert_eq!(syncs(&trace[..first_rename]), 2);
        assert_eq!(syncs(&trace), 2 * (shards.len() + 1));
        assert_retired(&store, &staged);
        drop(store);
        assert_durable_after_power_loss(&vfs, &staged);
    }
}

#[test]
fn failed_group_root_sync_keeps_all_pending_and_no_final_names_until_a_retry_after_reopen() {
    let (vfs, store) = concurrent_store();
    let staged = staged_batch(&store, 12);
    vfs.arm_operation_fault(
        Operation::SyncDirectory,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
    )
    .unwrap();
    assert_eq!(
        store
            .put_loose_batch(&shared_inputs(&staged))
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );
    assert!(vfs.operation_fault_fired().unwrap());
    assert!(!vfs.trace().unwrap().contains(&Operation::Rename));
    assert_staged(&store, &staged);
    drop(store);

    vfs.arm_fault(None).unwrap();
    let reopened = BlockStore::open_with_vfs(Path::new(DATA), Arc::new(vfs.clone())).unwrap();
    reopened.put_loose_batch(&shared_inputs(&staged)).unwrap();
    drop(reopened);
    assert_durable_after_power_loss(&vfs, &staged);
}

#[test]
fn newly_synced_files_already_satisfy_their_recovery_marks() {
    let (vfs, store) = concurrent_store();
    let staged = staged_batch(&store, 8);
    for (id, _) in &staged {
        store.stage_pending_sync(*id).unwrap();
    }
    vfs.arm_fault(None).unwrap();
    store.flush_pending_subset(&ids(&staged)).unwrap();
    let syncs = vfs
        .trace()
        .unwrap()
        .into_iter()
        .filter(|op| *op == Operation::SyncAll)
        .count();
    assert_eq!(syncs, 2 * staged.len());
    assert!(store.pending.lock().unwrap().sync_only.is_empty());
    assert_retired(&store, &staged);
    drop(store);
    assert_durable_after_power_loss(&vfs, &staged);
}

#[test]
fn reopening_defers_the_inherited_root_barrier_until_writers_share_it() {
    let (vfs, store) = concurrent_store();
    let staged = staged_batch(&store, 8);
    let shards = staged.iter().map(|(id, _)| id.0[0]).collect::<HashSet<_>>();
    for (id, _) in &staged {
        store.ensure_shard(*id).unwrap();
    }
    drop(store);
    vfs.arm_fault(None).unwrap();
    let reopened = BlockStore::open_with_vfs(Path::new(DATA), Arc::new(vfs.clone())).unwrap();
    let directory_syncs = || {
        vfs.trace()
            .unwrap()
            .into_iter()
            .filter(|op| *op == Operation::SyncDirectory)
            .count()
    };
    assert_eq!(directory_syncs(), 0);
    reopened.put_loose_batch(&shared_inputs(&staged)).unwrap();
    assert_eq!(directory_syncs(), 2 * (shards.len() + 1));
    vfs.arm_fault(None).unwrap();
    for (id, _) in &staged {
        reopened.ensure_shard(*id).unwrap();
    }
    assert_eq!(directory_syncs(), 0);
    drop(reopened);
    assert_durable_after_power_loss(&vfs, &staged);
}

#[test]
fn put_loose_retries_existing_file_sync_marks_before_retiring_pending_bytes() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"legacy loose file requiring a file sync".to_vec();
    let id = store.put_loose(&payload).unwrap();
    store.put_deferred_fresh(&payload).unwrap();
    store.stage_pending_sync(id).unwrap();
    let staged = [(id, payload)];
    for operation in [Operation::SyncAll, Operation::SyncDirectory] {
        vfs.arm_operation_fault(operation, 1, FaultAction::ErrorBefore(io::ErrorKind::Other))
            .unwrap();
        assert_eq!(
            store.put_loose(&staged[0].1).unwrap_err().kind(),
            io::ErrorKind::Other
        );
        assert!(vfs.operation_fault_fired().unwrap());
        assert_staged(&store, &staged);
        assert!(store.pending.lock().unwrap().sync_only.contains(&id));
    }
    vfs.arm_fault(None).unwrap();
    assert_eq!(store.put_loose(&staged[0].1).unwrap(), id);
    assert_retired(&store, &staged);
    assert!(!store.pending.lock().unwrap().sync_only.contains(&id));
    drop(store);
    assert_durable_after_power_loss(&vfs, &staged);
}

#[test]
fn put_loose_batch_keeps_every_pending_copy_on_partial_failure_and_resyncs_on_retry() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let staged = staged_batch(&store, 4);
    let inputs = shared_inputs(&staged);
    let window = store.open_publication_window([]);
    vfs.arm_operation_fault(Operation::Write, 2, FaultAction::ShortWrite(1))
        .unwrap();
    assert_eq!(
        store.put_loose_batch(&inputs).unwrap_err().kind(),
        io::ErrorKind::WriteZero
    );
    assert!(vfs.operation_fault_fired().unwrap());
    assert_staged(&store, &staged);
    assert_eq!(
        store.publication_window_block_ids(),
        ids(&staged).into_iter().collect::<Vec<_>>()
    );
    vfs.arm_fault(None).unwrap();
    store.put_loose_batch(&inputs).unwrap();
    assert_retired(&store, &staged);
    store.close_publication_window(window);
    drop(store);
    assert_durable_after_power_loss(&vfs, &staged);
}

#[test]
fn put_loose_batch_checks_input_identity_and_existing_loose_bytes_even_when_packed() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = Arc::new(b"physical history source".to_vec());
    let id = BlockId::for_payload(&payload);
    let inputs = [PreparedBlockSource::capture_shared(Arc::clone(&payload)).unwrap()];
    let mut copy = inputs[0].shared();
    Arc::make_mut(&mut copy).clear();
    assert_eq!(inputs[0].shared(), payload);
    let segment = store
        .payload_segment_store()
        .unwrap()
        .create(Uuid::new_v4(), vec![id], |_| Ok((*payload).clone()))
        .unwrap();
    let reference = PayloadSegmentReference::new(
        segment.metadata(),
        segment.first_block_id(),
        segment.last_block_id(),
    )
    .unwrap();
    store
        .install_recovery_payload_manifest(PayloadManifest::new(vec![reference]).unwrap())
        .unwrap();
    assert_eq!(store.get(id).unwrap(), *payload);
    // Only the private test module can forge a collision.
    let invalid = [
        inputs[0].clone(),
        PreparedBlockPayload {
            id,
            bytes: Arc::new(b"other".to_vec()),
        },
    ];
    assert_eq!(
        store.put_loose_batch(&invalid).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(store.loose_metadata(id).unwrap().is_none());
    store.put_loose_batch(&inputs).unwrap();
    let (path, _) = store.loose_metadata(id).unwrap().unwrap();
    let mut file = vfs
        .open(
            &path,
            OpenRequest {
                write: true,
                ..Default::default()
            },
        )
        .unwrap();
    file.write_all_at(0, b"X").unwrap();
    assert_eq!(
        store.put_loose_batch(&inputs).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn put_loose_batch_shares_the_directory_barrier_and_retries_a_failed_rename_publication() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let staged = (0u64..)
        .map(|i| i.to_le_bytes().to_vec())
        .map(|payload| (BlockId::for_payload(&payload), payload))
        .filter(|(id, _)| id.0[0] == 0)
        .take(3)
        .collect::<Vec<_>>();
    for (_, bytes) in &staged {
        store.put_deferred_fresh(bytes).unwrap();
    }
    store.rotate_pending_for_rotation().unwrap();
    let (unrelated, _) = store.put_deferred_fresh(b"next generation").unwrap();
    let mut inputs = shared_inputs(&staged);
    inputs.push(inputs[0].clone());
    store.ensure_shard(inputs[0].id()).unwrap();
    vfs.arm_operation_fault(
        Operation::SyncDirectory,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::Other),
    )
    .unwrap();
    assert!(store.put_loose_batch(&inputs).is_err());
    assert!(vfs.operation_fault_fired().unwrap());
    assert_staged(&store, &staged);
    let count = |operation| {
        vfs.trace()
            .unwrap()
            .into_iter()
            .filter(|op| *op == operation)
            .count()
    };
    assert_eq!(count(Operation::Write), staged.len());
    vfs.arm_fault(None).unwrap();
    store.begin_relink_observation();
    store.stage_pending_sync(inputs[0].id()).unwrap();
    store.stage_pending_sync(unrelated).unwrap();
    store.put_loose_batch(&inputs).unwrap();
    assert_eq!(count(Operation::Write), 0);
    assert_eq!(count(Operation::SyncDirectory), 2);
    assert_eq!(count(Operation::SyncAll), 2);
    assert!(store.any_relinked([inputs[0].id()]).unwrap());
    store.end_relink_observation();
    assert_retired(&store, &staged);
    assert!(store.pending_payload(unrelated).unwrap().is_some());
    assert_eq!(
        store.pending.lock().unwrap().sync_only,
        BTreeSet::from([unrelated])
    );
    assert_eq!(
        store.pending_staged_bytes().unwrap(),
        b"next generation".len() as u64
    );
    drop(store);
    assert_durable_after_power_loss(&vfs, &staged);
}

#[test]
fn a_concurrent_multi_shard_batch_is_durable_and_retires_its_staged_copies() {
    let (vfs, store) = concurrent_store();
    let staged = staged_batch(&store, 96);
    store.flush_pending_subset(&ids(&staged)).unwrap();
    assert_retired(&store, &staged);
    assert_eq!(store.pending_staged_bytes().unwrap(), 0);
    assert_eq!(store.write_metrics().blocks_written, staged.len() as u64);
    drop(store);
    assert_durable_after_power_loss(&vfs, &staged);
}

/// Whatever single operation fails, on whichever shard worker it lands, the
/// batch reports the failure, keeps every staged copy, and the next attempt
/// publishes the whole batch durably.
#[test]
fn every_failed_operation_keeps_the_batch_staged_until_a_retry_publishes_it() {
    let count = 24;
    for (operation, occurrences) in operation_counts(count) {
        for occurrence in 1..=occurrences {
            let (vfs, store) = concurrent_store();
            let staged = staged_batch(&store, count);
            vfs.arm_operation_fault(
                operation,
                occurrence,
                FaultAction::ErrorBefore(io::ErrorKind::Other),
            )
            .unwrap();
            let error = store.flush_pending_subset(&ids(&staged)).unwrap_err();
            assert!(
                vfs.operation_fault_fired().unwrap(),
                "{operation:?} #{occurrence}"
            );
            assert_eq!(
                error.kind(),
                io::ErrorKind::Other,
                "{operation:?} #{occurrence}"
            );
            assert_staged(&store, &staged);
            vfs.arm_fault(None).unwrap();
            store.flush_pending_subset(&ids(&staged)).unwrap();
            assert_retired(&store, &staged);
            drop(store);
            assert_durable_after_power_loss(&vfs, &staged);
        }
    }
}

/// A torn temporary write fails the batch and leaves no name behind; one
/// lost sync, file or directory, never loses a block the batch published.
#[test]
fn torn_writes_and_lost_syncs_never_publish_or_lose_a_block() {
    let count = 24;
    let counts = operation_counts(count);
    assert!(occurrences(&counts, Operation::Write) > 0);
    for occurrence in 1..=occurrences(&counts, Operation::Write) {
        let (vfs, store) = concurrent_store();
        let staged = staged_batch(&store, count);
        vfs.arm_operation_fault(Operation::Write, occurrence, FaultAction::ShortWrite(3))
            .unwrap();
        assert_eq!(
            store
                .flush_pending_subset(&ids(&staged))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WriteZero
        );
        assert!(vfs.operation_fault_fired().unwrap());
        assert_staged(&store, &staged);
        vfs.arm_fault(None).unwrap();
        store.flush_pending_subset(&ids(&staged)).unwrap();
        drop(store);
        assert_durable_after_power_loss(&vfs, &staged);
    }
    for operation in [Operation::SyncAll, Operation::SyncDirectory] {
        assert!(occurrences(&counts, operation) > 0);
        for occurrence in 1..=occurrences(&counts, operation) {
            let (vfs, store) = concurrent_store();
            let staged = staged_batch(&store, count);
            vfs.arm_operation_fault(operation, occurrence, FaultAction::DropSync)
                .unwrap();
            store.flush_pending_subset(&ids(&staged)).unwrap();
            assert!(
                vfs.operation_fault_fired().unwrap(),
                "{operation:?} #{occurrence}"
            );
            drop(store);
            assert_durable_after_power_loss(&vfs, &staged);
        }
    }
}

/// The barrier publishing a new shard directory can fail after the
/// directory exists. The retry finds it existing and must still publish its
/// name before writing into it, or every block in it vanishes on power loss.
#[test]
fn a_shard_whose_root_barrier_failed_is_published_by_the_next_writer() {
    let vfs = DeterministicVfs::new(None);
    let store = simulated_store(&vfs);
    let payload = b"written into a shard whose creator lost its barrier".to_vec();
    let (id, _) = store.put_deferred_fresh(&payload).unwrap();
    vfs.arm_operation_fault(
        Operation::SyncDirectory,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::Other),
    )
    .unwrap();
    assert_eq!(
        store
            .flush_pending_subset(&BTreeSet::from([id]))
            .unwrap_err()
            .kind(),
        io::ErrorKind::Other
    );
    assert!(vfs.operation_fault_fired().unwrap());
    vfs.arm_fault(None).unwrap();
    store.flush_pending_subset(&BTreeSet::from([id])).unwrap();
    drop(store);
    assert_durable_after_power_loss(&vfs, &[(id, payload)]);
}

/// Records the thread and stage component of every loose temporary create,
/// and holds the first creator until a second one runs beside it.
struct RendezvousVfs {
    inner: DeterministicVfs,
    creates: Mutex<Vec<(ThreadId, usize)>>,
    arrived: Mutex<usize>,
    second_creator: Condvar,
    root_synced: AtomicBool,
    fail_after_rename: AtomicBool,
}

impl Vfs for RendezvousVfs {
    fn supports_concurrent_file_publication(&self) -> bool {
        true
    }
    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        let temporary = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".new-"));
        if temporary {
            self.creates.lock().unwrap().push((
                std::thread::current().id(),
                crate::fsync_stats::current_component(),
            ));
            let mut arrived = self.arrived.lock().unwrap();
            *arrived += 1;
            if *arrived == 1 {
                let (arrived, waited) = self
                    .second_creator
                    .wait_timeout_while(arrived, Duration::from_secs(30), |arrived| *arrived < 2)
                    .unwrap();
                drop(arrived);
                assert!(!waited.timed_out(), "no second shard ran concurrently");
            } else {
                self.second_creator.notify_all();
            }
        }
        self.inner.open(path, request)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir(path)
    }
    fn rename(&self, source: &Path, destination: &Path) -> io::Result<()> {
        if destination.starts_with("/data/blocks") {
            assert!(self.root_synced.load(Ordering::Acquire));
        }
        self.inner.rename(source, destination)?;
        if destination.starts_with("/data/blocks")
            && self.fail_after_rename.swap(false, Ordering::AcqRel)
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "rename outcome unknown",
            ));
        }
        Ok(())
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
    ) -> io::Result<crate::vfs::BoundedDirectoryEntries> {
        self.inner.read_directory_bounded(path, maximum)
    }
    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        prefix: &str,
        maximum: usize,
        matches: usize,
    ) -> io::Result<crate::vfs::BoundedDirectoryMatches> {
        self.inner
            .match_directory_prefix_bounded(path, prefix, maximum, matches)
    }
    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        if path == Path::new("/data/blocks") {
            // The root barrier must overlap independent temporary creates.
            // Final names still have to wait for its successful return.
            let (arrived, waited) = self
                .second_creator
                .wait_timeout_while(
                    self.arrived.lock().unwrap(),
                    Duration::from_secs(30),
                    |arrived| *arrived == 0,
                )
                .unwrap();
            drop(arrived);
            assert!(!waited.timed_out(), "root sync serialized before all files");
            self.inner.sync_directory(path)?;
            assert!(!self.root_synced.swap(true, Ordering::AcqRel));
            return Ok(());
        }
        self.inner.sync_directory(path)
    }
}

#[test]
fn shard_workers_run_concurrently_under_the_callers_stage_component() {
    assert_parallel_shard_publication(|store, staged| store.flush_pending_subset(&ids(staged)));
}

#[test]
fn put_loose_batch_runs_shards_concurrently_under_the_callers_stage_component() {
    assert_parallel_shard_publication(|store, staged| {
        store.put_loose_batch(&shared_inputs(staged))
    });
}

fn rendezvous_store() -> (Arc<RendezvousVfs>, BlockStore) {
    let inner = DeterministicVfs::new(None);
    inner.create_dir(Path::new(DATA)).unwrap();
    inner.sync_directory(Path::new("/")).unwrap();
    let vfs = Arc::new(RendezvousVfs {
        inner,
        creates: Mutex::new(Vec::new()),
        arrived: Mutex::new(0),
        second_creator: Condvar::new(),
        root_synced: AtomicBool::new(false),
        fail_after_rename: AtomicBool::new(false),
    });
    let store = BlockStore::initialize_with_vfs(Path::new(DATA), vfs.clone()).unwrap();
    (vfs, store)
}

#[test]
fn ambiguous_batch_rename_is_verified_and_published_on_retry_without_rewriting() {
    let (vfs, store) = rendezvous_store();
    let staged = staged_batch(&store, 2);
    let inputs = shared_inputs(&staged);
    vfs.fail_after_rename.store(true, Ordering::Release);
    assert_eq!(
        store.put_loose_batch(&inputs).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    assert_staged(&store, &staged);
    drop(store);
    let reopened = BlockStore::open_with_vfs(Path::new(DATA), Arc::new(vfs.inner.clone())).unwrap();
    vfs.inner.arm_fault(None).unwrap();
    reopened.put_loose_batch(&inputs).unwrap();
    assert!(!vfs.inner.trace().unwrap().contains(&Operation::Write));
    drop(reopened);
    assert_durable_after_power_loss(&vfs.inner, &staged);
}

fn assert_parallel_shard_publication(
    publish: impl FnOnce(&BlockStore, &[(BlockId, Vec<u8>)]) -> io::Result<()>,
) {
    let (vfs, store) = rendezvous_store();
    let staged = staged_batch(&store, 32);
    crate::fsync_stats::set_current_component(crate::fsync_stats::COMPONENT_MAINTENANCE);
    let flushed = publish(&store, &staged);
    crate::fsync_stats::set_current_component(crate::fsync_stats::COMPONENT_FOREGROUND);
    flushed.unwrap();
    let creates = vfs.creates.lock().unwrap();
    assert_eq!(creates.len(), staged.len());
    assert!(
        creates
            .iter()
            .map(|(thread, _)| thread)
            .collect::<HashSet<_>>()
            .len()
            > 1
    );
    assert!(creates
        .iter()
        .all(|(_, component)| *component == crate::fsync_stats::COMPONENT_MAINTENANCE));
}

#[test]
fn a_real_filesystem_batch_publishes_every_shard_without_leftover_temporaries() {
    let directory = tempfile::tempdir().unwrap();
    let store = BlockStore::initialize_with_vfs(directory.path(), Arc::new(RealVfs)).unwrap();
    let staged = staged_batch(&store, 300);
    store.flush_pending_subset(&ids(&staged)).unwrap();
    assert_retired(&store, &staged);
    drop(store);
    let reopened = BlockStore::open_with_vfs(directory.path(), Arc::new(RealVfs)).unwrap();
    reopened.set_cache_capacity_bytes(0).unwrap();
    for (id, payload) in &staged {
        assert_eq!(&reopened.get(*id).unwrap(), payload);
    }
    for shard in std::fs::read_dir(directory.path().join("blocks")).unwrap() {
        for entry in std::fs::read_dir(shard.unwrap().path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".new-"), "leftover temporary {name}");
        }
    }
}
