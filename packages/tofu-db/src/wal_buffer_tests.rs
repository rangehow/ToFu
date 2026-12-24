//! Real deterministic writes verify enqueue isolation, gaps, errors and close.
use super::*;
use crate::vfs::{DeterministicVfs, FaultAction, Operation};

fn log(capacity: usize) -> (Arc<DeterministicVfs>, ActiveLog, WalBarrier) {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut log = ActiveLog::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let barrier = WalBarrier::default();
    barrier.state.lock().unwrap().writes.capacity = capacity;
    log.attach_barrier(&barrier);
    (vfs, log, barrier)
}

#[test]
fn enqueue_does_no_write_and_sync_cannot_credit_unwritten_or_failed_frames() {
    let (vfs, mut log, barrier) = log(65536);
    vfs.arm_operation_fault(
        Operation::Write,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::PermissionDenied),
    )
    .unwrap();
    log.append(1, [0; 32], b"queued bytes").unwrap();
    assert!(!vfs.operation_fault_fired().unwrap());
    assert_eq!(barrier.synced_len(), 0);
    assert_eq!(barrier.write_buffer_metrics()["queuedFrames"], 1);
    assert_eq!(
        barrier.sync_for_test(vfs.as_ref()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(vfs.operation_fault_fired().unwrap());
    assert_eq!(barrier.synced_len(), 0);
    assert_eq!(barrier.write_buffer_metrics()["retainedFrameBytes"], 0);
    assert!(log.append(2, [0; 32], b"must refuse").is_err());
    assert!(barrier
        .wait_synced(
            log.len(),
            std::time::Instant::now() + Duration::from_secs(1)
        )
        .is_err());
}

/// The buffer refuses only when it cannot copy the frame; the next append then
/// takes the original synchronous write, leaving a gap between queued frames.
fn refuse_next_frame(barrier: &WalBarrier) {
    barrier.state.lock().unwrap().writes.refuse_next_for_test = true;
}

#[test]
fn wal_group_fallback_cannot_misclassify_a_torn_second_record_as_untouched() {
    use crate::engine::{BatchTransaction, Engine};

    let dir = Path::new("/data");
    let fresh = || {
        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(dir).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let engine = Engine::initialize_with_vfs(dir, vfs.clone()).unwrap();
        (vfs, engine)
    };
    let group = [b"one", b"two"].map(|payload| BatchTransaction {
        inline_payload: payload.to_vec(),
        block_payloads: Vec::new(),
    });
    let (_, mut oracle) = fresh();
    oracle.commit_batch(&group[..1]).unwrap();
    let first_end = oracle.wal_len() as usize;

    for capacity in [0, 1] {
        let (vfs, mut engine) = fresh();
        let barrier = WalBarrierShared::buffered_for_test(capacity);
        engine.attach_wal_barrier(&barrier).unwrap();
        if capacity != 0 {
            refuse_next_frame(&barrier);
        }
        vfs.arm_operation_fault(Operation::Write, 1, FaultAction::ShortWrite(first_end + 1))
            .unwrap();
        let result = engine.commit_batch(&group);
        assert!(vfs.operation_fault_fired().unwrap());
        if result.is_ok() {
            barrier.sync_for_test(vfs.as_ref()).unwrap();
        }
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WriteZero);
        assert!(engine.is_restart_required());
        assert!(engine.commit(b"cannot reuse the sequence").is_err());
        assert_eq!(engine.wal_len(), 0);
        assert_eq!(barrier.write_buffer_metrics()["queuedFrames"], 0);
        assert_eq!(barrier.synced_len(), 0);

        // A write error does not exclude a later kernel flush of the torn suffix.
        vfs.arm_fault(None).unwrap();
        let mut file = vfs
            .open(
                &engine.wal_path().unwrap(),
                OpenRequest {
                    write: true,
                    ..Default::default()
                },
            )
            .unwrap();
        sync_data_barrier(file.as_mut()).unwrap();
        drop(file);
        drop(engine);
        vfs.crash().unwrap();
        let recovered = Engine::open_with_vfs(dir, vfs).unwrap();
        assert_eq!(recovered.state().durable_sequence, 1);
        assert_eq!(recovered.wal_len(), first_end as u64);
    }
}

#[test]
fn wal_group_keeps_one_write_boundary_and_independent_frame_witnesses() {
    let mut owned = vec![vec![3; 257]; MAX_GROUP_TRANSACTIONS];
    owned[1].clear();
    let payloads: Vec<_> = owned.iter().map(Vec::as_slice).collect();
    let mut expected = Vec::new();
    let mut hashes = Vec::new();
    let mut parent = [0; 32];
    for (i, payload) in payloads.iter().enumerate() {
        let (bytes, hash) = encode(i as u64 + 1, parent, payload).unwrap();
        hashes.push(hash);
        parent = hash;
        expected.extend_from_slice(&bytes);
    }
    for (capacity, refuse) in [(0, false), (1, false), (1, true)] {
        let (vfs, mut log, barrier) = log(capacity);
        if refuse {
            refuse_next_frame(&barrier);
        }
        // A second per-frame call used to make an untouched space refusal
        // possible after part of the group had already reached the file.
        vfs.arm_operation_fault(
            Operation::Write,
            2,
            FaultAction::ErrorBefore(io::ErrorKind::StorageFull),
        )
        .unwrap();
        assert_eq!(log.append_batch(1, [0; 32], &payloads).unwrap(), hashes);
        let queued = capacity != 0 && !refuse;
        let before_sync = barrier.write_buffer_metrics();
        assert_eq!(
            before_sync["queuedFrames"],
            if queued { payloads.len() } else { 0 }
        );
        assert_eq!(
            before_sync["synchronousFallbacks"],
            if queued { 0 } else { payloads.len() }
        );
        assert_eq!(
            before_sync["retainedFrameBytes"],
            if queued { expected.len() } else { 0 }
        );
        assert_eq!(
            vfs.trace()
                .unwrap()
                .iter()
                .filter(|op| **op == Operation::Write)
                .count(),
            usize::from(!queued)
        );
        let witness = barrier.witness(log.len()).unwrap();
        assert!(!barrier.acknowledges(&witness));
        if queued {
            barrier.write_for_test(vfs.as_ref()).unwrap();
            assert!(!barrier.acknowledges(&witness));
        }
        barrier.sync_for_test(vfs.as_ref()).unwrap();
        assert!(barrier.acknowledges(&witness));
        assert!(!vfs.operation_fault_fired().unwrap());
        vfs.arm_fault(None).unwrap();
        let after_sync = barrier.write_buffer_metrics();
        assert_eq!(after_sync["writtenFrames"], before_sync["queuedFrames"]);
        assert_eq!(after_sync["retainedFrameBytes"], 0);
        log.detach_barrier();
        drop(log);
        vfs.crash().unwrap();
        let mut recovered = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
        assert_eq!(recovered.file.read_all(expected.len()).unwrap(), expected);
        assert_eq!(
            recovered
                .recover(payloads.len() as u64)
                .unwrap()
                .records
                .len(),
            payloads.len()
        );
    }
}

#[test]
fn wal_group_normal_acknowledges_written_bytes_before_sync() {
    let (vfs, mut log, barrier) = log(1);
    log.set_durability(WalDurability::Normal);
    log.append_batch(1, [0; 32], &[b"one", b"two"]).unwrap();
    let witness = barrier.witness(log.len()).unwrap();
    assert!(!barrier.acknowledges(&witness));
    barrier.write_for_test(vfs.as_ref()).unwrap();
    assert!(barrier.acknowledges(&witness));
    assert_eq!(barrier.synced_len(), 0);
    assert_eq!(barrier.write_buffer_metrics()["writtenFrames"], 2);
    barrier.sync_for_test(vfs.as_ref()).unwrap();
    assert_eq!(barrier.synced_len(), log.len());
    log.detach_barrier();
}

/// 2026-11-13 06:04:53: a commit's `wal` stage held the authority for 7.8 s.
/// A frame past the byte budget was written physically by the appender, the
/// authority holder, behind the worker's stalled fdatasync (on Linux 4.18
/// fuse_fsync holds the inode lock every FUSE write takes). The budget sizes
/// copying, never admission: the frame still queues and the appender writes
/// nothing.
#[test]
fn a_frame_past_the_byte_budget_still_queues_and_the_appender_writes_nothing() {
    let (vfs, mut log, barrier) = log(1024);
    vfs.arm_fault(None).unwrap();
    let first = log.append(1, [0; 32], b"queued").unwrap();
    let large = vec![9; 8192];
    log.append(2, first, &large).unwrap();
    let trace = vfs.trace().unwrap();
    assert!(
        !trace.contains(&Operation::Write),
        "the appender wrote a frame itself: {trace:?}"
    );
    let metrics = barrier.write_buffer_metrics();
    assert_eq!(metrics["queuedFrames"], 2);
    assert_eq!(metrics["synchronousFallbacks"], 0);
    assert!(metrics["retainedFrameBytes"].as_u64().unwrap() > 1024);
    barrier.sync_for_test(vfs.as_ref()).unwrap();
    assert_eq!(barrier.synced_len(), log.len());
    assert_eq!(barrier.write_buffer_metrics()["retainedFrameBytes"], 0);
    log.detach_barrier();
    drop(log);
    vfs.crash().unwrap();
    let mut recovered = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    let rows = recovered.recover_from(0, [0; 32], 2).unwrap().records;
    assert_eq!(
        rows.iter().map(|r| r.payload.clone()).collect::<Vec<_>>(),
        vec![b"queued".to_vec(), large]
    );
}

#[test]
fn buffered_runs_and_large_synchronous_gaps_preserve_exact_framing_after_power_loss() {
    let (vfs, mut log, barrier) = log(1024);
    let first = b"first small".to_vec();
    let large = vec![17; 8192];
    let third = b"third small".to_vec();
    let hash = log.append(1, [0; 32], &first).unwrap();
    refuse_next_frame(&barrier);
    let hash = log.append(2, hash, &large).unwrap();
    log.append(3, hash, &third).unwrap();
    assert_eq!(barrier.write_buffer_metrics()["queuedFrames"], 2);
    assert_eq!(barrier.write_buffer_metrics()["synchronousFallbacks"], 1);
    barrier.sync_for_test(vfs.as_ref()).unwrap();
    assert_eq!(barrier.write_buffer_metrics()["writtenBatches"], 2);
    assert_eq!(barrier.write_buffer_metrics()["retainedFrameBytes"], 0);
    log.detach_barrier();
    drop(log);
    vfs.crash().unwrap();
    let mut recovered = ActiveLog::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let rows = recovered.recover_from(0, [0; 32], 3).unwrap().records;
    assert_eq!(
        rows.iter().map(|r| r.payload.clone()).collect::<Vec<_>>(),
        vec![first, large, third]
    );
}

#[test]
fn real_driver_close_drains_owned_frames_and_fsyncs_their_actual_prefix() {
    let (vfs, mut log, _) = log(0);
    let (barrier, driver) = WalBarrierDriver::start_with_write_buffer(
        vfs.clone(),
        log.path().to_path_buf(),
        Duration::from_millis(1),
        65536,
    )
    .unwrap();
    log.attach_barrier(&barrier);
    let mut parent = [0; 32];
    let mut expected = Vec::new();
    for n in 1..=100 {
        let bytes = format!("frame-{n}").into_bytes();
        parent = log.append(n, parent, &bytes).unwrap();
        expected.push(bytes);
    }
    driver.stop_and_join().unwrap();
    assert_eq!(barrier.synced_len(), log.len());
    assert_eq!(barrier.write_buffer_metrics()["writtenFrames"], 100);
    assert_eq!(barrier.write_buffer_metrics()["retainedFrameBytes"], 0);
    log.detach_barrier();
    drop(log);
    vfs.crash().unwrap();
    let mut recovered = ActiveLog::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    assert_eq!(
        recovered
            .recover_from(0, [0; 32], 100)
            .unwrap()
            .records
            .iter()
            .map(|r| r.payload.clone())
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn a_generation_cannot_retire_unwritten_owned_frames() {
    let (_, mut log, barrier) = log(65536);
    log.append(1, [0; 32], b"pending").unwrap();
    barrier.note_rotated(PathBuf::from("/data/foreign-generation"));
    assert!(barrier.barrier_error().is_some());
    assert!(barrier
        .wait_synced(
            log.len(),
            std::time::Instant::now() + Duration::from_secs(1)
        )
        .is_err());
}

#[test]
fn attached_recovery_drains_real_worker_before_reading_its_logical_prefix() {
    let (vfs, mut log, _) = log(0);
    let (barrier, driver) = WalBarrierDriver::start_with_write_buffer(
        vfs.clone(),
        log.path().to_path_buf(),
        Duration::from_millis(1),
        65536,
    )
    .unwrap();
    log.attach_barrier(&barrier);
    log.append(1, [0; 32], b"recover actual queued source")
        .unwrap();
    assert_eq!(
        log.recover_from(0, [0; 32], 1).unwrap().records[0].payload,
        b"recover actual queued source"
    );
    assert_eq!(barrier.synced_len(), log.len());
    driver.stop_and_join().unwrap();
}

#[test]
fn failed_sync_never_credits_successfully_written_buffered_frames() {
    let (vfs, mut log, barrier) = log(65536);
    log.append(1, [0; 32], b"not acknowledged").unwrap();
    vfs.arm_operation_fault(
        Operation::SyncData,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::PermissionDenied),
    )
    .unwrap();
    assert!(barrier.sync_for_test(vfs.as_ref()).is_err());
    assert_eq!(barrier.synced_len(), 0);
    assert_eq!(barrier.write_buffer_metrics()["writtenFrames"], 1);
    assert_eq!(barrier.write_buffer_metrics()["retainedFrameBytes"], 0);
    // Retaining the failed barrier prevents an inline retry on another handle.
    log.detach_barrier();
    assert!(log.sync_pending().is_err());
    assert!(log.append(2, [0; 32], b"must refuse").is_err());
}

#[test]
fn encrypted_authority_keeps_original_writes_and_never_queues_plaintext() {
    let directory = tempfile::tempdir().unwrap();
    let authority = crate::authority::AuthorityDatabase::initialize_with_key(
        directory.path(),
        Some(crate::at_rest::AtRestKey::from_key([93; 32])),
    )
    .unwrap();
    assert!(!authority.wal_vfs().unwrap().supports_buffered_wal_writes());
    let (barrier, driver) = WalBarrierDriver::start_with_write_buffer(
        authority.wal_vfs().unwrap(),
        authority.wal_path().unwrap(),
        Duration::from_millis(1),
        65536,
    )
    .unwrap();
    assert_eq!(barrier.write_buffer_metrics()["enabled"], false);
    driver.stop_and_join().unwrap();
}

#[test]
fn normal_durability_queues_the_frame_and_acknowledges_after_its_physical_write() {
    let (vfs, mut log, barrier) = log(65536);
    log.set_durability(WalDurability::Normal);
    vfs.arm_operation_fault(
        Operation::Write,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::PermissionDenied),
    )
    .unwrap();
    log.append(1, [0; 32], b"queued normal frame").unwrap();
    assert!(
        !vfs.operation_fault_fired().unwrap(),
        "the appender performs no file write"
    );
    assert_eq!(barrier.write_buffer_metrics()["queuedFrames"], 1);
    let witness = barrier.witness(log.len()).unwrap();
    assert_eq!(
        barrier
            .wait_acknowledged(&witness, std::time::Instant::now())
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut,
        "an unwritten frame is never acknowledged"
    );
    vfs.arm_fault(None).unwrap();
    barrier.write_for_test(vfs.as_ref()).unwrap();
    barrier
        .wait_acknowledged(&witness, std::time::Instant::now())
        .unwrap();
    assert_eq!(
        barrier
            .wait_witness(&witness, std::time::Instant::now())
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut,
        "a write is not a sync for durable dependents"
    );
    // Process loss keeps every acknowledged (written) frame.
    std::mem::forget(log);
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    assert_eq!(
        reopened.recover_from(0, [0; 32], 1).unwrap().records[0].payload,
        b"queued normal frame"
    );
}

#[test]
fn normal_unsynced_written_frame_is_the_documented_power_loss_window() {
    let (vfs, mut log, barrier) = log(65536);
    log.set_durability(WalDurability::Normal);
    let first = log.append(1, [0; 32], b"synced").unwrap();
    barrier.sync_for_test(vfs.as_ref()).unwrap();
    log.append(2, first, b"written, not synced").unwrap();
    barrier.write_for_test(vfs.as_ref()).unwrap();
    barrier
        .wait_acknowledged(
            &barrier.witness(log.len()).unwrap(),
            std::time::Instant::now(),
        )
        .unwrap();
    std::mem::forget(log);
    vfs.crash().unwrap();
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    let rows = reopened.recover_from(0, [0; 32], 1).unwrap().records;
    assert_eq!(
        rows.iter().map(|r| r.payload.clone()).collect::<Vec<_>>(),
        vec![b"synced".to_vec()]
    );
}

#[test]
fn normal_torn_worker_write_is_never_acknowledged_and_recovery_keeps_the_written_prefix() {
    let (vfs, mut log, barrier) = log(65536);
    log.set_durability(WalDurability::Normal);
    let first = log.append(1, [0; 32], b"acknowledged prefix").unwrap();
    barrier.write_for_test(vfs.as_ref()).unwrap();
    let acknowledged = barrier.witness(log.len()).unwrap();
    barrier
        .wait_acknowledged(&acknowledged, std::time::Instant::now())
        .unwrap();
    let second = log.append(2, first, &[7; 4096]).unwrap();
    log.append(3, second, b"after the tear").unwrap();
    let pending = barrier.witness(log.len()).unwrap();
    vfs.arm_operation_fault(Operation::Write, 1, FaultAction::ShortWrite(100))
        .unwrap();
    assert!(barrier.write_for_test(vfs.as_ref()).is_err());
    assert!(vfs.operation_fault_fired().unwrap());
    assert!(
        barrier
            .wait_acknowledged(&pending, std::time::Instant::now())
            .is_err(),
        "a torn batch is never acknowledged"
    );
    assert!(
        log.append(4, [0; 32], b"must refuse").is_err(),
        "the failed barrier fences appends"
    );
    std::mem::forget(log);
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    let recovered = reopened.recover_from(0, [0; 32], 1).unwrap();
    assert_eq!(
        recovered
            .records
            .iter()
            .map(|r| r.payload.clone())
            .collect::<Vec<_>>(),
        vec![b"acknowledged prefix".to_vec()]
    );
    assert!(
        recovered.truncated_bytes > 0,
        "recovery truncates the torn tail"
    );
}

#[test]
fn normal_inline_overflow_behind_queued_frames_waits_for_their_write() {
    let (vfs, mut log, barrier) = log(1024);
    log.set_durability(WalDurability::Normal);
    let first = log.append(1, [0; 32], b"queued").unwrap();
    refuse_next_frame(&barrier);
    log.append(2, first, &[9; 4096]).unwrap();
    assert_eq!(barrier.write_buffer_metrics()["synchronousFallbacks"], 1);
    let witness = barrier.witness(log.len()).unwrap();
    assert_eq!(
        barrier.written_len_for_test(),
        0,
        "an inline write cannot cover a queued frame below it"
    );
    assert_eq!(
        barrier
            .wait_acknowledged(&witness, std::time::Instant::now())
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    barrier.write_for_test(vfs.as_ref()).unwrap();
    barrier
        .wait_acknowledged(&witness, std::time::Instant::now())
        .unwrap();
    std::mem::forget(log);
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    assert_eq!(
        reopened.recover_from(0, [0; 32], 2).unwrap().records.len(),
        2
    );
}

#[test]
fn strict_acknowledgement_still_requires_the_sync() {
    let (vfs, mut log, barrier) = log(65536);
    log.append(1, [0; 32], b"strict frame").unwrap();
    let witness = barrier.witness(log.len()).unwrap();
    barrier.write_for_test(vfs.as_ref()).unwrap();
    assert_eq!(
        barrier
            .wait_acknowledged(&witness, std::time::Instant::now())
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    barrier.sync_for_test(vfs.as_ref()).unwrap();
    barrier
        .wait_acknowledged(&witness, std::time::Instant::now())
        .unwrap();
}

#[test]
fn poisoned_buffer_state_refuses_detach_read_truncate_and_inline_fallback() {
    let (vfs, mut log, barrier) = log(65536);
    log.append(1, [0; 32], b"owned but physically unwritten")
        .unwrap();
    let poisoned = barrier.clone();
    assert!(std::thread::spawn(move || {
        let _guard = poisoned.state.lock().unwrap();
        panic!("test: poison state with a retained unwritten frame");
    })
    .join()
    .is_err());
    vfs.arm_operation_fault(
        Operation::Write,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::PermissionDenied),
    )
    .unwrap();
    log.detach_barrier();
    assert!(
        log.barrier.is_some(),
        "unknown buffer must keep its failed barrier"
    );
    assert!(log.sync_pending().is_err());
    assert!(log.recover_from(0, [0; 32], 1).is_err());
    assert!(log.truncate(0).is_err());
    assert!(log.append(2, [0; 32], b"must refuse").is_err());
    assert!(
        !vfs.operation_fault_fired().unwrap(),
        "no inline physical retry"
    );
}

#[test]
fn poisoned_driver_close_joins_worker_and_reports_unknown_drain_as_failure() {
    let (vfs, mut log, _) = log(0);
    let (barrier, driver) = WalBarrierDriver::start_with_write_buffer(
        vfs,
        log.path().to_path_buf(),
        Duration::from_millis(1),
        65536,
    )
    .unwrap();
    log.attach_barrier(&barrier);
    log.append(1, [0; 32], b"close cannot certify unknown state")
        .unwrap();
    let poisoned = barrier.clone();
    assert!(std::thread::spawn(move || {
        let _guard = poisoned.state.lock().unwrap();
        panic!("test: poison a real driver's buffer state");
    })
    .join()
    .is_err());
    assert!(driver.stop_and_join().is_err());
    assert!(
        driver.worker.lock().unwrap().is_none(),
        "worker joined on failure"
    );
    assert!(log.sync_pending().is_err());
}

#[test]
fn publication_cover_keeps_its_captured_prefix_when_later_frames_are_queued() {
    let (vfs, mut log, barrier) = log(65536);
    let hash = log.append(1, [0; 32], b"captured prefix").unwrap();
    let cover = log
        .publication_cover(vfs.clone(), "test publication")
        .unwrap()
        .unwrap();
    barrier.sync_for_test(vfs.as_ref()).unwrap();
    log.append(2, hash, b"later unconfirmed suffix").unwrap();
    cover.sync().unwrap();
    assert!(
        barrier.write_buffer_metrics()["retainedFrameBytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    std::mem::forget(log);
    vfs.crash().unwrap();
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    let rows = reopened.recover_from(0, [0; 32], 1).unwrap().records;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].payload, b"captured prefix");
}

#[test]
fn publication_cover_refuses_failed_worker_sync_without_a_physical_retry() {
    let (vfs, mut log, barrier) = log(65536);
    log.append(1, [0; 32], b"physically written but sync failed")
        .unwrap();
    let cover = log
        .publication_cover(vfs.clone(), "test publication")
        .unwrap()
        .unwrap();
    vfs.arm_operation_fault(
        Operation::SyncData,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::PermissionDenied),
    )
    .unwrap();
    assert!(barrier.sync_for_test(vfs.as_ref()).is_err());
    vfs.arm_operation_fault(
        Operation::SyncData,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::Other),
    )
    .unwrap();
    assert!(cover.sync().is_err());
    assert!(
        !vfs.operation_fault_fired().unwrap(),
        "known failure cannot be retried on a second fd"
    );
}

#[test]
fn publication_cover_preserves_normal_mode_bytes_after_one_silently_lost_sync() {
    let (vfs, mut log, _) = log(0);
    log.detach_barrier();
    log.set_durability(WalDurability::Normal);
    log.append(1, [0; 32], b"normal captured physical bytes")
        .unwrap();
    let cover = log
        .publication_cover(vfs.clone(), "test publication")
        .unwrap()
        .unwrap();
    vfs.arm_operation_fault(Operation::SyncData, 1, FaultAction::DropSync)
        .unwrap();
    cover.sync().unwrap();
    assert!(vfs.operation_fault_fired().unwrap());
    drop(log);
    vfs.crash().unwrap();
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    assert_eq!(
        reopened.recover_from(0, [0; 32], 1).unwrap().records[0].payload,
        b"normal captured physical bytes"
    );
}

/// A Normal log on its own buffered driver: the writer thread and the syncer.
fn normal_driver_log(vfs: Arc<dyn Vfs>) -> (ActiveLog, WalBarrier, WalBarrierDriver) {
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut log = ActiveLog::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    log.set_durability(WalDurability::Normal);
    let (barrier, driver) = WalBarrierDriver::start_buffered(
        vfs,
        log.path().to_path_buf(),
        WalDurability::Normal,
        Duration::from_millis(1),
        65536,
    )
    .unwrap();
    log.attach_barrier(&barrier);
    (log, barrier, driver)
}

#[test]
fn normal_real_driver_acknowledges_after_the_write_while_its_sync_stalls() {
    let inner = Arc::new(DeterministicVfs::new(None));
    let vfs = Arc::new(crate::test_wal_gate_vfs::WalGateVfs::new(inner.clone()));
    let (mut log, barrier, driver) = normal_driver_log(vfs.clone());
    barrier
        .wait_synced(
            log.len(),
            std::time::Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
    let (stalled, release) = vfs.block_next_wal_sync();
    log.append(1, [0; 32], b"written while the sync stalls")
        .unwrap();
    stalled
        .recv_timeout(Duration::from_secs(10))
        .expect("the syncer reaches the volume");
    let witness = barrier.witness(log.len()).unwrap();
    barrier
        .wait_acknowledged(
            &witness,
            std::time::Instant::now() + Duration::from_secs(10),
        )
        .expect("a stalled fsync never delays a Normal acknowledgement");
    assert_eq!(
        barrier
            .wait_witness(
                &witness,
                std::time::Instant::now() + Duration::from_millis(50)
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut,
        "durable dependents still wait for the sync"
    );
    release.send(()).unwrap();
    barrier
        .wait_witness(
            &witness,
            std::time::Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
    driver.stop_and_join().unwrap();
    drop(log);
    inner.crash().unwrap();
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), inner).unwrap();
    assert_eq!(
        reopened.recover_from(0, [0; 32], 1).unwrap().records[0].payload,
        b"written while the sync stalls"
    );
}

#[test]
fn normal_real_driver_close_drains_written_frames_and_syncs_them() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    let (mut log, barrier, driver) = normal_driver_log(vfs.clone());
    let mut parent = [0; 32];
    let mut expected = Vec::new();
    for n in 1..=100 {
        let bytes = format!("frame-{n}").into_bytes();
        parent = log.append(n, parent, &bytes).unwrap();
        expected.push(bytes);
    }
    driver.stop_and_join().unwrap();
    assert_eq!(barrier.synced_len(), log.len());
    assert_eq!(barrier.written_len_for_test(), log.len());
    assert_eq!(barrier.write_buffer_metrics()["writtenFrames"], 100);
    assert_eq!(barrier.write_buffer_metrics()["retainedFrameBytes"], 0);
    log.detach_barrier();
    drop(log);
    vfs.crash().unwrap();
    let mut recovered = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    assert_eq!(
        recovered
            .recover_from(0, [0; 32], 100)
            .unwrap()
            .records
            .iter()
            .map(|r| r.payload.clone())
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn normal_real_writer_failure_is_never_acknowledged_and_fences_later_appends() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    let (mut log, barrier, driver) = normal_driver_log(vfs.clone());
    barrier
        .wait_synced(
            log.len(),
            std::time::Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
    vfs.arm_operation_fault(
        Operation::Write,
        1,
        FaultAction::ErrorBefore(io::ErrorKind::PermissionDenied),
    )
    .unwrap();
    log.append(1, [0; 32], b"never acknowledged").unwrap();
    let witness = barrier.witness(log.len()).unwrap();
    assert!(barrier
        .wait_acknowledged(
            &witness,
            std::time::Instant::now() + Duration::from_secs(10)
        )
        .is_err());
    assert!(vfs.operation_fault_fired().unwrap());
    assert!(
        log.append(2, [0; 32], b"must refuse").is_err(),
        "the failed writer fences appends"
    );
    assert!(
        driver.stop_and_join().is_err(),
        "close cannot certify the failed prefix"
    );
    std::mem::forget(log);
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    assert!(reopened
        .recover_from(0, [0; 32], 0)
        .unwrap()
        .records
        .is_empty());
}

/// Committers append under one lock (as commits do under the authority
/// mutex), capture their witness there, then wait outside it.
struct Committers {
    log: Mutex<CommitterLog>,
}

/// The log plus the chain state commits advance under its lock, and the
/// payloads in the order they were appended.
struct CommitterLog {
    log: ActiveLog,
    sequence: u64,
    parent: [u8; 32],
    order: Vec<Vec<u8>>,
}

impl Committers {
    fn new(log: ActiveLog) -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(CommitterLog {
                log,
                sequence: 0,
                parent: [0; 32],
                order: Vec::new(),
            }),
        })
    }

    /// Appends `payload` as the next record and returns its witness.
    fn commit(&self, barrier: &WalBarrier, payload: Vec<u8>) -> io::Result<WalWitness> {
        let mut guard = self.log.lock().unwrap();
        let state = &mut *guard;
        state.sequence += 1;
        state.parent = state.log.append(state.sequence, state.parent, &payload)?;
        state.order.push(payload);
        barrier.witness(state.log.len())
    }

    fn into_parts(self: Arc<Self>) -> (ActiveLog, Vec<Vec<u8>>) {
        let state = Arc::try_unwrap(self)
            .ok()
            .unwrap()
            .log
            .into_inner()
            .unwrap();
        (state.log, state.order)
    }
}

/// Keep the physical write held until each follower has its own witness.
fn queue_behind_held_write(
    committers: &Arc<Committers>,
    barrier: &WalBarrier,
    count: usize,
) -> Vec<std::thread::JoinHandle<(WalWitness, io::Result<()>)>> {
    let (ready, witnesses) = std::sync::mpsc::channel();
    let workers = (0..count)
        .map(|index| {
            let (committers, barrier) = (Arc::clone(committers), barrier.clone());
            let ready = ready.clone();
            std::thread::spawn(move || {
                let witness = committers
                    .commit(&barrier, format!("grouped-{index}").into_bytes())
                    .unwrap();
                ready.send(()).unwrap();
                let acknowledged = barrier.wait_acknowledged(
                    &witness,
                    std::time::Instant::now() + Duration::from_secs(30),
                );
                (witness, acknowledged)
            })
        })
        .collect::<Vec<_>>();
    drop(ready);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    for _ in 0..count {
        witnesses
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("every queued committer acquired a witness");
    }
    workers
}

fn recovered_payloads(vfs: Arc<dyn Vfs>, through: u64) -> Vec<Vec<u8>> {
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    reopened
        .recover_from(0, [0; 32], through)
        .unwrap()
        .records
        .into_iter()
        .map(|r| r.payload)
        .collect()
}

#[test]
fn strict_commits_queued_behind_a_write_share_one_write_and_one_sync_and_wait_for_it() {
    let inner = Arc::new(DeterministicVfs::new(None));
    let vfs = Arc::new(crate::test_wal_gate_vfs::WalGateVfs::new(inner.clone()));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let log = ActiveLog::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let (barrier, driver) = WalBarrierDriver::start_with_write_buffer(
        vfs.clone(),
        log.path().to_path_buf(),
        Duration::from_millis(1),
        65536,
    )
    .unwrap();
    let committers = Committers::new(log);
    committers.log.lock().unwrap().log.attach_barrier(&barrier);

    let (in_write, release_write) = vfs.block_next_wal_write();
    let leader = committers.commit(&barrier, b"leader".to_vec()).unwrap();
    in_write
        .recv_timeout(Duration::from_secs(10))
        .expect("the worker writes the leader");
    let followers = queue_behind_held_write(&committers, &barrier, 8);
    let (in_sync, release_sync) = vfs.block_next_wal_sync();
    release_write.send(()).unwrap();
    in_sync
        .recv_timeout(Duration::from_secs(10))
        .expect("the worker syncs the leader");
    assert_eq!(
        barrier
            .wait_acknowledged(
                &leader,
                std::time::Instant::now() + Duration::from_millis(50)
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut,
        "no Strict commit is acknowledged before its sync"
    );
    release_sync.send(()).unwrap();
    barrier
        .wait_acknowledged(&leader, std::time::Instant::now() + Duration::from_secs(10))
        .unwrap();
    for follower in followers {
        let (witness, acknowledged) = follower.join().unwrap();
        acknowledged.unwrap();
        assert!(
            barrier.synced_len() >= witness.len,
            "acknowledged only once synced"
        );
    }
    let metrics = barrier.write_buffer_metrics();
    assert_eq!(metrics["writtenFrames"], 9);
    assert_eq!(
        metrics["writtenBatches"], 2,
        "the eight queued commits went out as one write"
    );

    driver.stop_and_join().unwrap();
    let (mut log, order) = committers.into_parts();
    log.detach_barrier();
    drop(log);
    inner.crash().unwrap();
    assert_eq!(
        recovered_payloads(inner, 9),
        order,
        "every acknowledged commit, in commit order"
    );
}

#[test]
fn normal_commits_queued_behind_a_write_share_it_and_are_acknowledged_after_it() {
    let inner = Arc::new(DeterministicVfs::new(None));
    let vfs = Arc::new(crate::test_wal_gate_vfs::WalGateVfs::new(inner.clone()));
    let (log, barrier, driver) = normal_driver_log(vfs.clone());
    barrier
        .wait_synced(
            log.len(),
            std::time::Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
    let committers = Committers::new(log);

    let (in_write, release_write) = vfs.block_next_wal_write();
    let leader = committers.commit(&barrier, b"leader".to_vec()).unwrap();
    in_write
        .recv_timeout(Duration::from_secs(10))
        .expect("the writer writes the leader");
    let followers = queue_behind_held_write(&committers, &barrier, 8);
    assert_eq!(
        barrier
            .wait_acknowledged(
                &leader,
                std::time::Instant::now() + Duration::from_millis(50)
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut,
        "no Normal commit is acknowledged before its write"
    );
    release_write.send(()).unwrap();
    for follower in followers {
        let (witness, acknowledged) = follower.join().unwrap();
        acknowledged.unwrap();
        assert!(barrier.written_len_for_test() >= witness.len);
    }
    let metrics = barrier.write_buffer_metrics();
    assert_eq!(metrics["writtenFrames"], 9);
    assert_eq!(
        metrics["writtenBatches"], 2,
        "the eight queued commits went out as one write"
    );

    driver.stop_and_join().unwrap();
    let (mut log, order) = committers.into_parts();
    log.detach_barrier();
    drop(log);
    inner.crash().unwrap();
    assert_eq!(recovered_payloads(inner, 9), order);
}

#[test]
fn a_torn_group_write_acknowledges_none_of_its_commits_and_recovers_the_acknowledged_prefix() {
    let inner = Arc::new(DeterministicVfs::new(None));
    let vfs = Arc::new(crate::test_wal_gate_vfs::WalGateVfs::new(inner.clone()));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let log = ActiveLog::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let (barrier, driver) = WalBarrierDriver::start_with_write_buffer(
        vfs.clone(),
        log.path().to_path_buf(),
        Duration::from_millis(1),
        65536,
    )
    .unwrap();
    let committers = Committers::new(log);
    committers.log.lock().unwrap().log.attach_barrier(&barrier);

    // Establish the acknowledged prefix before any fault: a latched write
    // failure refuses every later wait, so a prefix observed after the tear
    // would prove nothing about durability.
    let leader = committers.commit(&barrier, b"leader".to_vec()).unwrap();
    barrier
        .wait_acknowledged(&leader, std::time::Instant::now() + Duration::from_secs(10))
        .unwrap();

    let (in_write, release_write) = vfs.block_next_wal_write();
    let _holder = committers
        .commit(&barrier, b"held-before-the-group".to_vec())
        .unwrap();
    in_write
        .recv_timeout(Duration::from_secs(10))
        .expect("the worker writes the held frame");
    let followers = queue_behind_held_write(&committers, &barrier, 8);
    // The held frame is the next physical write; the group write follows it.
    inner
        .arm_operation_fault(Operation::Write, 2, FaultAction::ShortWrite(100))
        .unwrap();
    release_write.send(()).unwrap();
    for follower in followers {
        let (_, acknowledged) = follower.join().unwrap();
        assert!(
            acknowledged.is_err(),
            "no commit of a torn group write is acknowledged"
        );
    }
    assert!(inner.operation_fault_fired().unwrap());
    assert!(
        driver.stop_and_join().is_err(),
        "close cannot certify the torn prefix"
    );

    let (log, _) = committers.into_parts();
    std::mem::forget(log);
    inner.crash().unwrap();
    // Everything written before the torn group survives, acknowledged or not;
    // the acknowledged prefix is the part the tear may never retract.
    assert_eq!(
        recovered_payloads(inner, 1),
        vec![b"leader".to_vec(), b"held-before-the-group".to_vec()]
    );
}
