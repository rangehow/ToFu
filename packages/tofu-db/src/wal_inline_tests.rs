use super::*;
use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Operation};

fn durable_simulated_log() -> (Arc<DeterministicVfs>, ActiveLog) {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let log = ActiveLog::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    vfs.arm_fault(None).unwrap();
    (vfs, log)
}

#[test]
fn recovery_checks_the_entire_frame_before_admitting_a_record() {
    let (_, mut log) = durable_simulated_log();
    let first = log.append(1, [0; 32], b"prefix").unwrap();
    let boundary = log.len();
    let (valid, _) = encode(2, first, b"suffix").unwrap();
    let trailer = valid.len() - FRAME_TRAILER_BYTES;
    // With recomputed checksums, wrong magic, version, sequence,
    // parent and embedded length must still fail admission.
    for offset in [
        4,
        12,
        16,
        24,
        56,
        FRAME_PREFIX_BYTES,
        trailer,
        trailer + 4,
        trailer + 36,
    ] {
        let mut frame = valid.clone();
        frame[offset] ^= 1;
        if offset < FRAME_PREFIX_BYTES {
            let crc = crc32c::crc32c(&frame[4..trailer]);
            frame[trailer..trailer + 4].copy_from_slice(&crc.to_le_bytes());
            let hash = blake3::hash(&frame[4..trailer + 4]);
            frame[trailer + 4..trailer + 36].copy_from_slice(hash.as_bytes());
        }
        log.file.write_all_at(boundary, &frame).unwrap();
        assert_eq!(
            log.recover(2).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(log.file.len().unwrap(), boundary + frame.len() as u64);
        let recovered = log.recover(1).unwrap();
        assert_eq!(recovered.records.len(), 1, "offset={offset}");
        assert_eq!(recovered.truncated_bytes, frame.len() as u64);
        assert_eq!(log.file.len().unwrap(), boundary);
    }
}

#[test]
fn recovery_bounds_reads_before_rejecting_an_oversized_frame_in_a_large_sparse_tail() {
    struct ReadProbe {
        file: Box<dyn VfsFile>,
        lengths: Arc<Mutex<Vec<usize>>>,
    }
    impl VfsFile for ReadProbe {
        fn len(&self) -> io::Result<u64> {
            self.file.len()
        }
        fn read_all(&mut self, _: usize) -> io::Result<Vec<u8>> {
            panic!("recovery must not allocate the entire durable backlog")
        }
        fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
            self.lengths.lock().unwrap().push(bytes.len());
            self.file.read_exact_at(offset, bytes)
        }
        fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
            self.file.write_all_at(offset, bytes)
        }
        fn set_len(&mut self, length: u64) -> io::Result<()> {
            self.file.set_len(length)
        }
        fn sync_data(&mut self) -> io::Result<()> {
            self.file.sync_data()
        }
        fn sync_all(&mut self) -> io::Result<()> {
            self.file.sync_all()
        }
        fn try_lock_exclusive(&mut self) -> io::Result<()> {
            self.file.try_lock_exclusive()
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let mut log = ActiveLog::initialize(directory.path()).unwrap();
    log.append(1, [0; 32], b"acknowledged prefix").unwrap();
    let valid_bytes = log.len();
    log.file
        .write_all_at(valid_bytes, &u32::MAX.to_le_bytes())
        .unwrap();
    let sparse_length = 8 * 1024 * 1024 * 1024_u64;
    log.file.set_len(sparse_length).unwrap();
    log.file.sync_all().unwrap();
    drop(log);
    let mut log = ActiveLog::open(directory.path()).unwrap();
    let lengths = Arc::new(Mutex::new(Vec::new()));
    log.file = Box::new(ReadProbe {
        file: log.file,
        lengths: Arc::clone(&lengths),
    });
    // A durable witness beyond the valid prefix must preserve evidence.
    assert_eq!(
        log.recover(2).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(log.file.len().unwrap(), sparse_length);
    let scanned = log.scan(0, [0; 32], 1).unwrap();
    assert_eq!(scanned.records.len(), 1);
    assert_eq!(log.file.len().unwrap(), sparse_length);
    let recovered = log.recover(1).unwrap();
    assert_eq!(recovered.records[0].payload, b"acknowledged prefix");
    assert_eq!(recovered.truncated_bytes, sparse_length - valid_bytes);
    assert_eq!(log.file.len().unwrap(), valid_bytes);
    let lengths = lengths.lock().unwrap();
    assert_eq!(lengths.len(), 3);
    assert!(lengths
        .iter()
        .all(|length| *length <= crate::generated_tofudb_ir::WAL_RECOVERY_READ_BUFFER_BYTES));
}

#[test]
fn barrier_rechecks_writes_arriving_between_sync_and_sleep() {
    let (vfs, mut log) = durable_simulated_log();
    let barrier = WalBarrier::default();
    log.attach_barrier(&barrier);
    let first = log.append(1, [0; 32], b"first covered prefix").unwrap();
    let (reached, wait_reached) = std::sync::mpsc::sync_channel(0);
    let (resume, wait_resume) = std::sync::mpsc::sync_channel(0);
    let worker_barrier = barrier.clone();
    let worker_vfs = vfs.clone();
    let worker = thread::spawn(move || {
        let mut pause = Some(wait_resume);
        run_wal_barrier_with_sync_hook(
            worker_vfs,
            worker_barrier,
            Duration::from_secs(1),
            move || {
                if let Some(resume) = pause.take() {
                    reached.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            },
        );
    });
    let driver = WalBarrierDriver {
        barrier: barrier.clone(),
        worker: Mutex::new(Some(worker)),
        writer: Mutex::new(None),
    };
    wait_reached.recv_timeout(Duration::from_secs(5)).unwrap();
    log.append(2, first, b"arrival while worker cannot receive wakeup")
        .unwrap();
    let witness = barrier.witness(log.len()).unwrap();
    resume.send(()).unwrap();
    let result = barrier.wait_witness(
        &witness,
        std::time::Instant::now() + Duration::from_millis(250),
    );
    driver.stop_and_join().unwrap();
    assert!(
        result.is_ok(),
        "queued write must not wait for the idle interval: {result:?}"
    );
    vfs.crash().unwrap();
    let mut recovered = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    assert_eq!(recovered.recover(0).unwrap().records.len(), 2);
}

#[test]
fn retired_wal_flush_cannot_acknowledge_unsynced_successor_after_crash() {
    let (vfs, mut old) = durable_simulated_log();
    let barrier = WalBarrier::default();
    old.attach_barrier(&barrier);
    old.append(1, [0; 32], &[1; 4096]).unwrap();
    // Deterministically pause the worker after it captured the old file
    // and length, then install the successor before completing that flush.
    let old_len = old.len();
    let mut next =
        ActiveLog::initialize_generation_with_vfs(Path::new("/data"), 2, vfs.clone()).unwrap();
    next.attach_barrier(&barrier);
    next.append(1, [0; 32], b"must have its own barrier")
        .unwrap();
    old.file.sync_data().unwrap();
    barrier.note_synced(old.path(), old_len);
    assert_eq!(
        barrier
            .wait_synced(next.len(), std::time::Instant::now())
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    next.file.sync_data().unwrap();
    barrier.note_synced(next.path(), next.len());
    barrier
        .wait_synced(next.len(), std::time::Instant::now())
        .unwrap();
    drop(old);
    drop(next);
    vfs.crash().unwrap();
    let recovered = ActiveLog::open_generation_with_vfs(Path::new("/data"), 2, vfs)
        .unwrap()
        .recover(1)
        .unwrap();
    assert_eq!(recovered.records[0].payload, b"must have its own barrier");
}

#[test]
fn checkpoint_covers_old_waiter_without_waiting_for_successor_length() {
    let barrier = WalBarrier::default();
    barrier.note_rotated(PathBuf::from("active.wal"));
    barrier.note_appended(4096);
    let witness = barrier.witness(4096).unwrap();
    barrier.note_synced(Path::new("active.wal"), 4096);
    // Checkpoint publication covers the prefix before installing the new
    // path. A delayed response still belongs to the captured generation.
    barrier.note_rotated(PathBuf::from("active-2.wal"));
    barrier
        .wait_witness(&witness, std::time::Instant::now())
        .unwrap();
    barrier.note_flush_error(Path::new("active.wal"), io::ErrorKind::NotFound.into());
    assert!(barrier.barrier_error().is_none());
    barrier.note_flush_error(Path::new("active-2.wal"), io::ErrorKind::Other.into());
    assert!(barrier
        .wait_witness(&witness, std::time::Instant::now())
        .is_err());
}

#[test]
fn recovery_preserves_frames_across_every_section_of_the_read_ahead_boundary() {
    let window = crate::generated_tofudb_ir::WAL_RECOVERY_READ_BUFFER_BYTES;
    let tail = b"second";
    let crc = FRAME_PREFIX_BYTES + tail.len();
    let frame_len = crc + FRAME_TRAILER_BYTES;
    for split in [
        0,
        1,
        4,
        5,
        FRAME_PREFIX_BYTES,
        crc - 1,
        crc + 1,
        crc + 5,
        frame_len - 1,
        frame_len,
    ] {
        let (_, mut log) = durable_simulated_log();
        let prefix = vec![0x5a; window - split - FRAME_PREFIX_BYTES - FRAME_TRAILER_BYTES];
        let first = log.append(1, [0; 32], &prefix).unwrap();
        let second = log.append(2, first, tail).unwrap();
        let last = log.append(3, second, b"").unwrap();
        let recovery = log.scan(0, [0; 32], 3).unwrap();
        assert_eq!(recovery.records.len(), 3, "split={split}");
        assert_eq!(recovery.records[0].payload, prefix);
        assert_eq!(recovery.records[1].payload, tail);
        assert_eq!(recovery.records[1].record_hash, second);
        assert!(recovery.records[2].payload.is_empty());
        assert_eq!(recovery.records[2].record_hash, last);
        assert_eq!(recovery.records[2].end_offset, log.len());
    }
}

#[test]
fn incremental_hash_matches_persisted_frames_across_payload_boundaries_and_crash() {
    let (vfs, mut log) = durable_simulated_log();
    let lengths = [
        0,
        1,
        7,
        55,
        56,
        63,
        64,
        65,
        967,
        968,
        969,
        1023,
        1024,
        1025,
        4095,
        4096,
        4097,
        4 * 1024 * 1024,
        MAX_TRANSACTION_BYTES,
    ];
    let mut parent = [0; 32];
    let mut expected = Vec::new();
    for (index, length) in lengths.into_iter().enumerate() {
        let sequence = index as u64 + 1;
        let payload: Vec<u8> = (0..length).map(|offset| (offset % 251) as u8).collect();
        let hash = calculate_record_hash(sequence, parent, &payload).unwrap();
        let (original_frame, original_hash) = encode(sequence, parent, &payload).unwrap();
        assert_eq!(hash, original_hash, "payload={length}");
        let (leading, trailing, vectored_hash) =
            encode_frame_parts(sequence, parent, &payload).unwrap();
        let reconstructed: Vec<u8> = leading
            .into_iter()
            .chain(payload.iter().copied())
            .chain(trailing)
            .collect();
        assert_eq!(reconstructed, original_frame, "frame payload={length}");
        assert_eq!(
            vectored_hash, original_hash,
            "vectored hash payload={length}"
        );
        assert_eq!(hash, log.append(sequence, parent, &payload).unwrap());
        expected.push((sequence, hash, length));
        parent = hash;
    }
    drop(log);
    vfs.crash().unwrap();
    let recovered = ActiveLog::open_with_vfs(Path::new("/data"), vfs)
        .unwrap()
        .recover(expected.len() as u64)
        .unwrap();
    assert_eq!(recovered.truncated_bytes, 0);
    assert_eq!(recovered.records.len(), expected.len());
    for (record, (sequence, hash, length)) in recovered.records.iter().zip(expected) {
        assert_eq!(
            (record.sequence, record.record_hash, record.payload.len()),
            (sequence, hash, length)
        );
        assert!(record
            .payload
            .iter()
            .enumerate()
            .all(|(offset, byte)| *byte == (offset % 251) as u8));
    }
    assert_eq!(
        calculate_record_hash(1, [0; 32], &vec![0; MAX_TRANSACTION_BYTES + 1])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn recovery_truncates_only_unconfirmed_torn_tail() {
    let directory = tempfile::tempdir().unwrap();
    let mut log = ActiveLog::initialize(directory.path()).unwrap();
    let first = log.append(1, [0; 32], b"one").unwrap();
    let end = log.file.len().unwrap();
    log.file.write_all_at(end, &[12, 0, 0]).unwrap();
    log.file.sync_all().unwrap();
    let recovery = log.recover(1).unwrap();
    assert_eq!(recovery.records.len(), 1);
    assert_eq!(recovery.records[0].record_hash, first);
    assert_eq!(recovery.truncated_bytes, 3);
}

#[test]
fn recovery_refuses_loss_below_control_witness() {
    let directory = tempfile::tempdir().unwrap();
    let mut log = ActiveLog::initialize(directory.path()).unwrap();
    log.append(1, [0; 32], b"one").unwrap();
    log.append(2, *blake3::hash(b"wrong parent").as_bytes(), b"two")
        .unwrap();
    let error = log.recover(2).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn recovery_refuses_clean_eof_below_control_without_mutating_evidence() {
    for retained_records in [0, 1] {
        let (vfs, mut log) = durable_simulated_log();
        let hash = log
            .append(1, [0; 32], b"first acknowledged record")
            .unwrap();
        let prefix = if retained_records == 0 {
            0
        } else {
            log.file.len().unwrap()
        };
        log.append(2, hash, b"missing acknowledged record").unwrap();
        log.file.set_len(prefix).unwrap();
        log.file.sync_all().unwrap();
        vfs.crash().unwrap();
        drop(log);
        let mut log = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
        for truncate in [false, true] {
            let error = log.recover_with_mode(0, [0; 32], 2, truncate).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("durable=2"));
            assert_eq!(log.file.len().unwrap(), prefix);
        }
    }
}

#[test]
fn vectored_append_torn_frame_boundaries_preserve_acknowledged_prefix_after_crash() {
    let payload = b"unacknowledged payload";
    let payload_end = FRAME_PREFIX_BYTES + payload.len();
    let frame_len = payload_end + FRAME_TRAILER_BYTES;
    for cut in [
        1,
        4,
        FRAME_PREFIX_BYTES - 1,
        FRAME_PREFIX_BYTES,
        FRAME_PREFIX_BYTES + 1,
        payload_end - 1,
        payload_end,
        payload_end + 1,
        frame_len - 1,
    ] {
        let (vfs, mut log) = durable_simulated_log();
        let first_hash = log.append(1, [0; 32], b"acknowledged prefix").unwrap();
        let acknowledged_len = log.len();
        vfs.arm_operation_fault(Operation::Write, 1, FaultAction::ShortWrite(cut))
            .unwrap();
        assert_eq!(
            log.append(2, first_hash, payload).unwrap_err().kind(),
            io::ErrorKind::WriteZero
        );
        assert!(
            vfs.operation_fault_fired().unwrap(),
            "short write must fire: cut={cut}"
        );
        assert_eq!(
            log.len(),
            acknowledged_len,
            "failed append cannot advance logical length"
        );
        vfs.arm_fault(None).unwrap();
        // An ambient kernel flush may persist bytes even after write fails.
        // Force that outcome; recovery must reject every partial frame.
        sync_data_barrier(log.file.as_mut()).unwrap();
        drop(log);
        vfs.crash().unwrap();
        let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        let recovery = reopened.recover(0).unwrap();
        assert_eq!(recovery.truncated_bytes, cut as u64, "cut={cut}");
        assert_eq!(recovery.records.len(), 1, "cut={cut}");
        assert_eq!(recovery.records[0].payload, b"acknowledged prefix");
        assert_eq!(recovery.records[0].record_hash, first_hash);
        assert_eq!(reopened.len(), acknowledged_len);
        reopened
            .append(2, first_hash, b"retry after recovery")
            .unwrap();
        drop(reopened);
        vfs.crash().unwrap();
        let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
        let records = reopened.recover(0).unwrap().records;
        assert_eq!(records.len(), 2, "cut={cut}");
        assert_eq!(records[1].payload, b"retry after recovery");
    }
}

#[test]
fn append_faults_recover_only_absent_or_complete_record() {
    let (baseline_vfs, mut baseline) = durable_simulated_log();
    baseline.append(1, [0; 32], b"one").unwrap();
    // Append sizes the write from the cached in-memory length, so no
    // Metadata syscall appears on the record hot path.
    let trace = baseline_vfs.trace().unwrap();
    assert_eq!(
        trace,
        vec![Operation::Write, Operation::SyncData, Operation::SyncData]
    );

    for operation_number in 1..=trace.len() as u64 {
        let (vfs, mut log) = durable_simulated_log();
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Other),
        }))
        .unwrap();
        assert!(log.append(1, [0; 32], b"one").is_err());
        vfs.crash().unwrap();
        vfs.arm_fault(None).unwrap();
        let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
        let recovery = reopened.recover(0).unwrap();
        assert!(recovery.records.is_empty() || recovery.records[0].payload == b"one");
        assert!(recovery.records.len() <= 1);
    }

    for (index, operation) in trace.iter().enumerate() {
        let action = match operation {
            Operation::Write => Some(FaultAction::ShortWrite(7)),
            Operation::SyncData => Some(FaultAction::DropSync),
            _ => None,
        };
        let Some(action) = action else {
            continue;
        };
        let (vfs, mut log) = durable_simulated_log();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action,
        }))
        .unwrap();
        let append_result = log.append(1, [0; 32], b"one");
        if matches!(action, FaultAction::ShortWrite(_)) {
            assert!(append_result.is_err());
        } else {
            assert!(append_result.is_ok());
        }
        vfs.crash().unwrap();
        vfs.arm_fault(None).unwrap();
        let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
        let records = reopened.recover(0).unwrap().records;
        if matches!(action, FaultAction::DropSync) {
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].payload, b"one");
        } else {
            assert!(records.is_empty());
        }
    }
}

#[test]
fn synced_append_survives_a_crash() {
    let (vfs, mut log) = durable_simulated_log();
    let hash = log.append(1, [0; 32], b"one").unwrap();
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    let recovery = reopened.recover(0).unwrap();
    assert_eq!(recovery.records.len(), 1);
    assert_eq!(recovery.records[0].record_hash, hash);
    assert_eq!(recovery.records[0].payload, b"one");
}

#[test]
fn generated_log_recovers_from_a_checkpoint_chain() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut log =
        ActiveLog::initialize_generation_with_vfs(Path::new("/data"), 2, vfs.clone()).unwrap();
    let checkpoint_hash = [7; 32];
    let record_hash = log
        .append(42, checkpoint_hash, b"after checkpoint")
        .unwrap();
    vfs.crash().unwrap();
    let mut reopened = ActiveLog::open_generation_with_vfs(Path::new("/data"), 2, vfs).unwrap();
    let recovery = reopened.recover_from(41, checkpoint_hash, 42).unwrap();
    assert_eq!(recovery.records.len(), 1);
    assert_eq!(recovery.records[0].sequence, 42);
    assert_eq!(recovery.records[0].record_hash, record_hash);
}

#[test]
fn preallocated_real_wal_recovers_after_crash_and_trims_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let vfs: Arc<dyn crate::vfs::Vfs> = Arc::new(crate::vfs::RealVfs);
    let mut log = ActiveLog::initialize(dir.path()).unwrap();
    let (barrier, driver) = WalBarrierDriver::start_with_write_buffer(
        Arc::clone(&vfs),
        log.path().to_path_buf(),
        Duration::from_secs(1),
        64 * 1024,
    )
    .unwrap();
    log.attach_barrier(&barrier);
    let h1 = log.append(1, [0; 32], b"first preallocated").unwrap();
    let h2 = log.append(2, h1, b"second preallocated").unwrap();
    let witness = barrier.witness(log.len()).unwrap();
    barrier
        .wait_witness(&witness, std::time::Instant::now() + Duration::from_secs(5))
        .unwrap();
    let logical_len = log.len();
    let physical_len = std::fs::metadata(log.path()).unwrap().len();
    assert!(
        physical_len >= 1024 * 1024 && physical_len > logical_len,
        "barrier should preallocate zeroed extents (physical={physical_len}, logical={logical_len})"
    );
    // Simulate an ungraceful crash with the preallocated zero tail intact.
    driver.stop_and_join().unwrap();
    drop(log);
    let mut crashed = ActiveLog::open(dir.path()).unwrap();
    let recovery = crashed.recover(2).unwrap();
    assert_eq!(recovery.records.len(), 2);
    assert_eq!(recovery.records[0].payload, b"first preallocated");
    assert_eq!(recovery.records[1].record_hash, h2);
    assert_eq!(recovery.truncated_bytes, physical_len - logical_len);
    assert_eq!(
        std::fs::metadata(crashed.path()).unwrap().len(),
        logical_len
    );
    // Clean trim removes any unused preallocated tail before close or seal.
    let (barrier2, driver2) = WalBarrierDriver::start_with_write_buffer(
        Arc::clone(&vfs),
        crashed.path().to_path_buf(),
        Duration::from_secs(1),
        64 * 1024,
    )
    .unwrap();
    crashed.attach_barrier(&barrier2);
    let h3 = crashed.append(3, h2, b"third after reopen").unwrap();
    let w3 = barrier2.witness(crashed.len()).unwrap();
    barrier2
        .wait_witness(&w3, std::time::Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert!(std::fs::metadata(crashed.path()).unwrap().len() > crashed.len());
    crashed.trim_preallocated_tail().unwrap();
    let trimmed_len = crashed.len();
    driver2.stop_and_join().unwrap();
    drop(crashed);
    assert_eq!(
        std::fs::metadata(dir.path().join("active.wal"))
            .unwrap()
            .len(),
        trimmed_len
    );
    let mut clean = ActiveLog::open(dir.path()).unwrap();
    let scanned = clean.scan(0, [0; 32], 3).unwrap();
    assert_eq!(scanned.truncated_bytes, 0);
    assert_eq!(scanned.records.len(), 3);
    assert_eq!(scanned.records[2].record_hash, h3);
}

#[test]
fn reclaim_thread_wal_barrier_and_writer_advance_generation_on_park() {
    use crate::allocator_reclaim_test_support as reclaim;

    let strict_dir = tempfile::tempdir().unwrap();
    let mut strict_log = ActiveLog::initialize(strict_dir.path()).unwrap();
    let (strict_barrier, strict_driver) = WalBarrierDriver::start_buffered(
        Arc::new(RealVfs),
        strict_log.path().to_path_buf(),
        WalDurability::Strict,
        Duration::from_millis(10),
        64 * 1024,
    )
    .unwrap();
    strict_log.attach_barrier(&strict_barrier);
    let before_strict = reclaim::stats("tofu-db-wal-barrier");
    let target_strict = crate::allocator_reclaim_generation_for_test() + 1;
    crate::reclaim_allocator_memory();
    strict_log.append(1, [0; 32], b"strict reclaim").unwrap();
    strict_barrier
        .wait_synced(
            strict_log.len(),
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    let after_strict = reclaim::wait_for_forced_reclaim(
        "tofu-db-wal-barrier",
        before_strict,
        target_strict,
        Duration::from_secs(3),
    );
    strict_driver.stop_and_join().unwrap();
    assert!(
        after_strict.forced > before_strict.forced
            && after_strict.last_generation >= target_strict,
        "expected strict tofu-db-wal-barrier to reclaim on park (before={before_strict:?}, after={after_strict:?}, target={target_strict})"
    );

    let normal_dir = tempfile::tempdir().unwrap();
    let mut normal_log = ActiveLog::initialize(normal_dir.path()).unwrap();
    let (normal_barrier, normal_driver) = WalBarrierDriver::start_buffered(
        Arc::new(RealVfs),
        normal_log.path().to_path_buf(),
        WalDurability::Normal,
        Duration::from_millis(10),
        64 * 1024,
    )
    .unwrap();
    normal_log.attach_barrier(&normal_barrier);
    let before_writer = reclaim::stats("tofu-db-wal-writer");
    let before_syncer = reclaim::stats("tofu-db-wal-barrier");
    let target_normal = crate::allocator_reclaim_generation_for_test() + 1;
    crate::reclaim_allocator_memory();
    normal_log.append(1, [0; 32], b"normal reclaim").unwrap();
    normal_barrier
        .wait_synced(
            normal_log.len(),
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    let after_writer = reclaim::wait_for_forced_reclaim(
        "tofu-db-wal-writer",
        before_writer,
        target_normal,
        Duration::from_secs(3),
    );
    let after_syncer = reclaim::wait_for_forced_reclaim(
        "tofu-db-wal-barrier",
        before_syncer,
        target_normal,
        Duration::from_secs(3),
    );
    normal_driver.stop_and_join().unwrap();
    assert!(
        after_writer.forced > before_writer.forced
            && after_writer.last_generation >= target_normal,
        "expected tofu-db-wal-writer to reclaim on park (before={before_writer:?}, after={after_writer:?}, target={target_normal})"
    );
    assert!(
        after_syncer.forced > before_syncer.forced
            && after_syncer.last_generation >= target_normal,
        "expected normal tofu-db-wal-barrier syncer to reclaim on park (before={before_syncer:?}, after={after_syncer:?}, target={target_normal})"
    );
}

#[test]
fn stop_and_join_drains_unbuffered_normal_mode_pending_sync_immediately() {
    let (vfs, mut log) = durable_simulated_log();
    let (barrier, driver) = WalBarrierDriver::start_buffered(
        vfs.clone(),
        log.path().to_path_buf(),
        WalDurability::Normal,
        Duration::from_secs(1),
        0,
    )
    .unwrap();
    log.attach_barrier(&barrier);
    let first_hash = log
        .append(1, [0; 32], b"must-survive-graceful-stop")
        .unwrap();
    let expected_len = log.len();
    assert!(expected_len > 0);
    let started = std::time::Instant::now();
    driver.stop_and_join().unwrap();
    let elapsed = started.elapsed();
    assert_eq!(
        barrier.synced_len(),
        expected_len,
        "stop_and_join must drain pending requested_len > synced_len even when writes.capacity == 0"
    );
    assert!(
        elapsed < Duration::from_millis(800),
        "stop_and_join must wake the syncer immediately instead of waiting for flush interval (took {elapsed:?})"
    );
    drop(log);
    vfs.crash().unwrap();
    let mut reopened = ActiveLog::open_with_vfs(Path::new("/data"), vfs).unwrap();
    let recovered = reopened.recover_from(0, [0; 32], 0).unwrap();
    assert_eq!(recovered.records.len(), 1);
    assert_eq!(recovered.records[0].record_hash, first_hash);
}
