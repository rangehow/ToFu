use super::*;
use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Operation};
use std::path::Path;

const HOME: &str = "/data";

fn key(i: u32) -> EntityKey {
    EntityKey::new(4, 7, "items", &i.to_be_bytes()).unwrap()
}

fn populate(db: &mut EntityDatabase) {
    db.set_write_overlay_enabled(true);
    for batch in 0..4 {
        let mut tx = db.begin(4, 7).unwrap();
        for i in batch * 64..(batch + 1) * 64 {
            db.put(&mut tx, key(i), vec![i as u8; 128]).unwrap();
        }
        db.commit(tx).unwrap();
    }
}

fn fixture() -> (Arc<DeterministicVfs>, EntityDatabase) {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new(HOME)).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut db = EntityDatabase::initialize_with_vfs(Path::new(HOME), vfs.clone()).unwrap();
    populate(&mut db);
    (vfs, db)
}

fn check(db: &EntityDatabase, changed: bool) {
    verify_rows(db, changed).unwrap();
}

fn verify_rows(db: &EntityDatabase, changed: bool) -> io::Result<()> {
    let snapshot = db.begin_read(4, 7)?;
    for i in 0..256 {
        let expected = match (changed, i) {
            (true, 0) => None,
            (true, 1) => Some(b"new".to_vec()),
            _ => Some(vec![i as u8; 128]),
        };
        assert_eq!(snapshot.get(db, &key(i))?, expected);
    }
    Ok(())
}

fn change(db: &mut EntityDatabase) {
    let mut tx = db.begin(4, 7).unwrap();
    db.delete(&mut tx, key(0)).unwrap();
    db.put(&mut tx, key(1), b"new".to_vec()).unwrap();
    db.commit(tx).unwrap();
}

fn open_durable(vfs: &DeterministicVfs) -> EntityDatabase {
    EntityDatabase::open_with_vfs(Path::new(HOME), Arc::new(vfs.fork_durable().unwrap())).unwrap()
}

#[test]
fn checkpoint_publishes_the_synced_tip_and_manifest_in_one_generation() {
    let (vfs, mut db) = fixture();
    for changed in [false, true] {
        if changed {
            change(&mut db);
        }
        db.merge_overlay_fully().unwrap();
        let before = db.writer_engine().unwrap().state().clone();
        let sequence = db.checkpoint().unwrap();
        let after = db.writer_engine().unwrap().state();
        assert_eq!(after.generation, before.generation + 1);
        assert_eq!(
            after.active_log_generation,
            before.active_log_generation + 1
        );
        assert_eq!(sequence, before.durable_sequence);
        assert_eq!(after.checkpoint_hash, before.root_hash);
        assert_eq!(after.authority_state_root, before.authority_state_root);
        let durable = open_durable(&vfs);
        assert_eq!(durable.writer_engine().unwrap().state(), after);
        check(&durable, changed);
    }
}

#[test]
fn fresh_checkpoint_indexes_the_logged_envelopes_without_redecoding_the_segment() {
    let (vfs, mut db) = fixture();
    db.merge_overlay_fully().unwrap();
    let before = crate::history::decode_work();
    db.checkpoint().unwrap();
    assert_eq!(crate::history::decode_work().since(before).attempts, 0);
    let manifest = db.writer_engine().unwrap().history_manifest().unwrap();
    let blocks = db.writer_engine().unwrap().block_store_shared();
    for reference in &manifest.segments {
        let source = blocks.get(reference.block_id).unwrap();
        let rebuilt = crate::history_payload::SegmentIndex::build(&source, reference).unwrap();
        let stored = blocks
            .get(reference.payload_index_block_id.unwrap())
            .unwrap();
        assert_eq!(stored, rebuilt.encode().unwrap());
    }
    check(&open_durable(&vfs), false);
}

#[test]
fn checkpoint_indexes_the_only_page_copy_and_replays_only_the_suffix() {
    let (vfs, mut db) = fixture();
    let old = db.begin_read(4, 7).unwrap();
    let first = db.checkpoint().unwrap();
    let engine = db.writer_engine().unwrap();
    assert_eq!(engine.wal_len(), 0);
    assert_eq!(engine.state().checkpoint_sequence, first);
    assert_eq!(engine.state().durable_sequence, first);
    assert!(engine
        .history_manifest()
        .unwrap()
        .payload_index_root_id
        .is_some());
    assert_eq!(engine.payload_segment_count(), 0);
    assert!(!engine.block_store_shared().has_pending_payloads().unwrap());
    assert!(!db.overlay_has_entries().unwrap());
    check(&open_durable(&vfs), false);
    vfs.arm_fault(None).unwrap();
    assert_eq!(db.checkpoint().unwrap(), first);
    assert!(vfs.trace().unwrap().is_empty());
    change(&mut db);
    let tail = open_durable(&vfs);
    assert_eq!(
        tail.writer_engine().unwrap().committed_transactions().len(),
        1
    );
    check(&tail, true);
    let second = db.checkpoint().unwrap();
    assert!(second > first);
    assert_eq!(old.get(&db, &key(0)).unwrap(), Some(vec![0; 128]));
    assert_eq!(old.get(&db, &key(1)).unwrap(), Some(vec![1; 128]));
    check(&open_durable(&vfs), true);
    db.writer_engine_mut().unwrap().compact_history(1).unwrap();
    check(&open_durable(&vfs), true);
}

#[test]
fn normal_checkpoint_syncs_deferred_bytes_and_repeatedly_merges_runs() {
    let (vfs, mut db) = fixture();
    let engine = db.writer_engine_mut().unwrap();
    engine
        .set_wal_durability(crate::wal::WalDurability::Normal)
        .unwrap();
    engine.set_checkpoint_materialize_batch_bytes(1).unwrap();
    change(&mut db);
    assert!(db.writer_engine().unwrap().wal_unsynced_bytes() > 0);
    for iteration in 0..4u8 {
        let mut tx = db.begin(4, 7).unwrap();
        db.put(&mut tx, key(256), vec![iteration; 128]).unwrap();
        db.commit(tx).unwrap();
        db.checkpoint().unwrap();
        let engine = db.writer_engine().unwrap();
        assert_eq!(engine.wal_unsynced_bytes(), 0);
        assert_eq!(engine.wal_durability(), crate::wal::WalDurability::Normal);
        let recovered = open_durable(&vfs);
        assert_eq!(
            recovered
                .begin_read(4, 7)
                .unwrap()
                .get(&recovered, &key(256))
                .unwrap(),
            Some(vec![iteration; 128])
        );
        check(&recovered, true);
    }
}

#[test]
fn checkpoint_does_not_steal_online_work_or_drain_first() {
    let (vfs, mut db) = fixture();
    db.writer_engine_mut().unwrap().attach_rotation_driver();
    vfs.arm_fault(None).unwrap();
    assert_eq!(
        db.checkpoint().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(vfs.trace().unwrap().is_empty());
    assert!(db.overlay_has_entries().unwrap());
    check(&db, false);
}

#[test]
fn backup_restores_indexed_pages_across_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let backup = dir.path().join("backup");
    let target = dir.path().join("target");
    let mut db = EntityDatabase::initialize(&dir.path().join("source")).unwrap();
    assert_eq!(db.checkpoint().unwrap(), 0);
    populate(&mut db);
    for changed in [false, true] {
        if changed {
            change(&mut db);
        }
        db.checkpoint().unwrap();
        crate::backup::create_incremental_backup(db.writer_engine_mut().unwrap(), &backup).unwrap();
    }
    crate::backup::restore_latest_backup(&backup, &target).unwrap();
    check(&EntityDatabase::open(&target).unwrap(), true);
}

#[test]
fn checkpoint_preserves_staged_blocks_outside_the_committed_envelopes() {
    let (vfs, mut db) = fixture();
    let id = db
        .writer_engine()
        .unwrap()
        .write_block(b"independent")
        .unwrap();
    db.checkpoint().unwrap();
    let recovered = open_durable(&vfs);
    assert_eq!(
        recovered.writer_engine().unwrap().read_block(id).unwrap(),
        b"independent"
    );
    check(&recovered, false);
}

#[test]
fn reopening_after_an_uncertain_rotation_requires_a_successful_control_barrier() {
    for indexed in [false, true] {
        let run = |db: &mut EntityDatabase| {
            if indexed {
                db.checkpoint()
            } else {
                db.merge_overlay_fully()?;
                db.writer_engine_mut()?.checkpoint()
            }
        };
        let (vfs, mut db) = fixture();
        vfs.arm_fault(None).unwrap();
        let checkpoint = run(&mut db).unwrap();
        let last_sync = vfs
            .trace()
            .unwrap()
            .iter()
            .rposition(|op| *op == Operation::SyncAll)
            .unwrap();
        let (vfs, mut db) = fixture();
        vfs.arm_fault(Some(FaultRule {
            operation_number: last_sync as u64 + 1,
            action: FaultAction::ErrorBefore(io::ErrorKind::Other),
        }))
        .unwrap();
        run(&mut db).unwrap_err();
        drop(db);
        vfs.arm_fault(None).unwrap();
        let mut recovered = EntityDatabase::open_with_vfs(Path::new(HOME), vfs.clone()).unwrap();
        assert!(vfs.trace().unwrap().contains(&Operation::SyncAll));
        assert_eq!(
            recovered
                .writer_engine()
                .unwrap()
                .state()
                .checkpoint_sequence,
            checkpoint
        );
        change(&mut recovered);
        check(&open_durable(&vfs), true);
    }
}

#[cfg(unix)]
#[test]
fn process_death_after_checkpoint_and_acknowledged_tail() {
    use std::io::{BufRead, Read, Write};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    const CHILD_HOME: &str = "TOFU_TEST_EMBEDDED_CHECKPOINT_CHILD_HOME";
    if let Some(path) = std::env::var_os(CHILD_HOME) {
        let mut db = EntityDatabase::initialize(Path::new(&path)).unwrap();
        populate(&mut db);
        db.checkpoint().unwrap();
        change(&mut db);
        println!("\ncommitted");
        std::io::stdout().flush().unwrap();
        // EOF releases the child if the parent fails before the kill.
        let _ = std::io::stdin().read(&mut [0]);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            std::thread::current().name().unwrap(),
            "--nocapture",
        ])
        .env(CHILD_HOME, &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = std::io::BufReader::new(child.stdout.take().unwrap());
    let acknowledged = output
        .lines()
        .any(|line| line.is_ok_and(|line| line == "committed"));
    if acknowledged {
        child.kill().unwrap();
    }
    let status = child.wait().unwrap();
    assert!(acknowledged, "child stopped before the commit: {status}");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    let db = EntityDatabase::open(&path).unwrap();
    assert_eq!(
        db.writer_engine().unwrap().committed_transactions().len(),
        1
    );
    check(&db, true);
}

#[test]
fn concurrent_checkpoint_waits_for_both_publications_before_returning_an_error() {
    for operation in [
        Operation::Write,
        Operation::SyncAll,
        Operation::SyncDirectory,
    ] {
        let (vfs, mut db) = fixture();
        db.merge_overlay_fully().unwrap();
        vfs.allow_concurrent_file_publication().unwrap();
        vfs.arm_operation_fault(operation, 1, FaultAction::ErrorBefore(io::ErrorKind::Other))
            .unwrap();
        db.checkpoint().unwrap_err();
        assert!(vfs.operation_fault_fired().unwrap());
        let durable = open_durable(&vfs);
        assert_eq!(
            durable.writer_engine().unwrap().state().checkpoint_sequence,
            0
        );
        check(&durable, false);
        drop(db);
        vfs.arm_fault(None).unwrap();
        let mut retry = EntityDatabase::open_with_vfs(Path::new(HOME), vfs.clone()).unwrap();
        let covered = retry.checkpoint().unwrap();
        let durable = open_durable(&vfs);
        assert_eq!(
            durable.writer_engine().unwrap().state().checkpoint_sequence,
            covered
        );
        check(&durable, false);
    }
}

#[test]
fn retry_after_a_directory_or_control_sync_error_survives_power_loss() {
    let (vfs, mut db) = fixture();
    vfs.arm_fault(None).unwrap();
    let covered = db.checkpoint().unwrap();
    let operations = vfs.trace().unwrap();
    let mut failures = Vec::new();
    for (index, operation) in operations.iter().enumerate() {
        if !matches!(operation, Operation::SyncAll | Operation::SyncDirectory) {
            continue;
        }
        let (vfs, mut db) = fixture();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ErrorBefore(io::ErrorKind::Other),
        }))
        .unwrap();
        if db.checkpoint().is_ok() {
            continue;
        }
        drop(db);
        // The OS is still alive. A finished rename or CONTROL slot write may
        // now be visible without surviving the next power failure.
        vfs.arm_fault(None).unwrap();
        let mut retry = EntityDatabase::open_with_vfs(Path::new(HOME), vfs.clone()).unwrap();
        assert_eq!(retry.checkpoint().unwrap(), covered);
        change(&mut retry);
        let durable =
            EntityDatabase::open_with_vfs(Path::new(HOME), Arc::new(vfs.fork_durable().unwrap()));
        if let Err(error) = durable.and_then(|db| {
            assert_eq!(db.writer_engine()?.state().checkpoint_sequence, covered);
            verify_rows(&db, true)
        }) {
            failures.push((index, *operation, error));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn checkpoint_faults_leave_the_original_commits_or_a_complete_indexed_checkpoint() {
    let (vfs, mut db) = fixture();
    vfs.arm_fault(None).unwrap();
    let completed = db.checkpoint().unwrap();
    let operations = vfs.trace().unwrap();
    assert!(operations.contains(&Operation::Write));
    for (index, operation) in operations.iter().enumerate() {
        let mut actions = vec![FaultAction::ErrorBefore(io::ErrorKind::Other)];
        if *operation == Operation::Write {
            actions.push(FaultAction::ShortWrite(7));
        }
        for action in actions {
            let (vfs, mut db) = fixture();
            vfs.arm_fault(Some(FaultRule {
                operation_number: index as u64 + 1,
                action,
            }))
            .unwrap();
            let result = db.checkpoint();
            let recovered = open_durable(&vfs);
            let engine = recovered.writer_engine().unwrap();
            let checkpoint = engine.state().checkpoint_sequence;
            assert!(
                checkpoint == 0 || checkpoint == completed,
                "op {index} {action:?}"
            );
            if result.is_ok() {
                assert_eq!(checkpoint, completed, "op {index} {action:?}");
            }
            check(&recovered, false);
        }
    }
}
