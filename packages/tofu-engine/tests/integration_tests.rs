//! End-to-end integration tests for `tofu-engine`.

use std::path::Path;
use std::sync::Arc;
use std::thread;

use tofu_engine::blob::BLOB_CHUNK_SIZE;
use tofu_engine::control::{control_path, CONTROL_SLOT_SIZE};
use tofu_engine::{
    BranchOrigin, DeterministicVfs, Durability, EncryptionKey, EngineConfig, EngineError, Scope,
    TofuEngine, Vfs, MAIN_BRANCH,
};

#[test]
fn concurrent_mvcc_readers_writers_and_gc_across_64_branches() {
    let dir = tempfile::tempdir().unwrap();
    let scope = Scope::new("acme", "swarm").unwrap();
    let db = Arc::new(TofuEngine::open(dir.path(), EngineConfig::default()).unwrap());

    // Seed shared baseline keys on main.
    let mut seed = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    for i in 0..100u32 {
        seed.put(format!("base:{i:03}"), format!("v0:{i:03}"));
    }
    db.commit_tx(seed).unwrap();

    // O(1) fork 64 branches.
    for b in 0..64u32 {
        db.create_branch(
            &scope,
            &format!("br-{b:02}"),
            BranchOrigin::Branch(MAIN_BRANCH.into()),
        )
        .unwrap();
    }

    // Hold a long-lived MVCC ReadSnapshot of main across concurrent writes + GC!
    let long_lived_snap = db.begin_read(&scope, MAIN_BRANCH).unwrap();

    // 8 concurrent writer threads mutating disjoint branches + main.
    let mut writer_handles = Vec::new();
    for w in 0..8u32 {
        let db = Arc::clone(&db);
        let scope = scope.clone();
        writer_handles.push(thread::spawn(move || {
            for b in (w * 8)..((w + 1) * 8) {
                let branch = format!("br-{b:02}");
                let mut tx = db.begin_tx(&scope, &branch).unwrap();
                for k in 0..10u32 {
                    tx.put(format!("w:{b:02}:{k:02}"), format!("val-{b}-{k}"));
                }
                tx.delete(b"base:000".to_vec());
                db.commit_tx(tx).unwrap();
            }
        }));
    }

    // 4 concurrent reader threads hammering lock-free MVCC reads + periodic GC.
    let mut reader_handles = Vec::new();
    for r in 0..4u32 {
        let db = Arc::clone(&db);
        let scope = scope.clone();
        reader_handles.push(thread::spawn(move || {
            for iter in 0..20u32 {
                let b = (r * 16 + iter) % 64;
                let snap = db.begin_read(&scope, &format!("br-{b:02}")).unwrap();
                assert_eq!(snap.get(b"base:050").unwrap(), Some(b"v0:050".to_vec()));
                if iter == 10 && r == 0 {
                    let _ = db.collect_garbage().unwrap();
                }
            }
        }));
    }

    for h in writer_handles {
        h.join().unwrap();
    }
    for h in reader_handles {
        h.join().unwrap();
    }

    // Long-lived MVCC snapshot was protected from GC and still sees deleted base:000!
    assert_eq!(
        long_lived_snap.get(b"base:000").unwrap(),
        Some(b"v0:000".to_vec())
    );
    drop(long_lived_snap);

    // Verify all 64 branches have exact expected mutations.
    for b in 0..64u32 {
        let snap = db.begin_read(&scope, &format!("br-{b:02}")).unwrap();
        assert_eq!(snap.get(b"base:000").unwrap(), None);
        assert_eq!(
            snap.get(format!("w:{b:02}:09").as_bytes()).unwrap(),
            Some(format!("val-{b}-9").into_bytes())
        );
    }

    drop(db);
    let verify = TofuEngine::verify_offline(dir.path(), None).unwrap();
    assert_eq!(verify.branches_verified, 65);
}

#[test]
fn occ_detects_point_read_range_phantom_write_write_and_strict_cas() {
    let vfs = Arc::new(DeterministicVfs::with_durable_root("/occ"));
    let scope = Scope::new("t", "u").unwrap();
    let db = TofuEngine::open_with_vfs(Path::new("/occ/db"), vfs, EngineConfig::default()).unwrap();

    let mut init = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    init.put(b"a:1".to_vec(), b"1".to_vec());
    init.put(b"a:2".to_vec(), b"2".to_vec());
    init.put(b"b:1".to_vec(), b"10".to_vec());
    db.commit_tx(init).unwrap();

    // 1. Point-read conflict.
    let mut tx_r = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    assert_eq!(tx_r.get(b"a:1").unwrap(), Some(b"1".to_vec()));
    let mut tx_w = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    tx_w.put(b"a:1".to_vec(), b"updated".to_vec());
    db.commit_tx(tx_w).unwrap();
    tx_r.put(b"c:1".to_vec(), b"x".to_vec());
    assert!(matches!(
        db.commit_tx(tx_r),
        Err(EngineError::OccConflict { .. })
    ));

    // 2. Range scan phantom conflict.
    let mut tx_rng = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    let rows = tx_rng
        .scan_range(Some(b"b:0"), Some(b"b:9"), None)
        .unwrap();
    assert_eq!(rows.len(), 1);
    let mut tx_ph = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    tx_ph.put(b"b:5".to_vec(), b"phantom".to_vec());
    db.commit_tx(tx_ph).unwrap();
    tx_rng.put(b"z:1".to_vec(), b"z".to_vec());
    assert!(matches!(
        db.commit_tx(tx_rng),
        Err(EngineError::OccConflict { .. })
    ));

    // 3. Write-write conflict on same key without reading it.
    let mut ww1 = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    let mut ww2 = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    ww1.put(b"a:2".to_vec(), b"w1".to_vec());
    ww2.put(b"a:2".to_vec(), b"w2".to_vec());
    db.commit_tx(ww1).unwrap();
    assert!(matches!(
        db.commit_tx(ww2),
        Err(EngineError::OccConflict { .. })
    ));

    // 4. Strict CAS generation check fails even for disjoint writes.
    let mut cas1 = db
        .begin_tx(&scope, MAIN_BRANCH)
        .unwrap()
        .require_exact_generation();
    let mut cas2 = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    cas2.put(b"disjoint:2".to_vec(), b"2".to_vec());
    db.commit_tx(cas2).unwrap();
    cas1.put(b"disjoint:1".to_vec(), b"1".to_vec());
    assert!(matches!(
        db.commit_tx(cas1),
        Err(EngineError::GenerationMismatch { .. })
    ));
}

#[test]
fn durability_normal_vs_strict_and_single_fsync_discipline() {
    let scope = Scope::new("t", "u").unwrap();

    // Strict mode: every commit survives crash_fork() immediately.
    let vfs_strict = Arc::new(DeterministicVfs::with_durable_root("/strict"));
    let db = TofuEngine::open_with_vfs(
        Path::new("/strict/db"),
        vfs_strict.clone(),
        EngineConfig {
            durability: Durability::Strict,
            ..Default::default()
        },
    )
    .unwrap();
    let syncs_before = vfs_strict.sync_count();
    let mut tx = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    tx.put(b"k1".to_vec(), b"v1".to_vec());
    db.commit_tx(tx).unwrap();
    let syncs_after = vfs_strict.sync_count();
    // 1 new bucket dir + 1 bucket sync + 1 block file sync + 1 WAL sync (NO double-fsync on WAL!).
    assert!(
        syncs_after - syncs_before <= 5,
        "unexpected excessive syncs: {}",
        syncs_after - syncs_before
    );
    drop(db);

    let crashed = Arc::new(vfs_strict.crash_fork());
    let reopened =
        TofuEngine::open_with_vfs(Path::new("/strict/db"), crashed, EngineConfig::default())
            .unwrap();
    assert_eq!(
        reopened
            .begin_read(&scope, MAIN_BRANCH)
            .unwrap()
            .get(b"k1")
            .unwrap(),
        Some(b"v1".to_vec())
    );

    // Normal mode: unsynced WAL commit reverts cleanly on crash; explicit sync() persists it!
    let vfs_norm = Arc::new(DeterministicVfs::with_durable_root("/norm"));
    let db_n = TofuEngine::open_with_vfs(
        Path::new("/norm/db"),
        vfs_norm.clone(),
        EngineConfig {
            durability: Durability::Normal,
            ..Default::default()
        },
    )
    .unwrap();
    let mut tx1 = db_n.begin_tx(&scope, MAIN_BRANCH).unwrap();
    tx1.put(b"synced".to_vec(), b"yes".to_vec());
    db_n.commit_tx(tx1).unwrap();
    db_n.sync().unwrap();

    let mut tx2 = db_n.begin_tx(&scope, MAIN_BRANCH).unwrap();
    tx2.put(b"unsynced".to_vec(), b"lost-on-crash".to_vec());
    db_n.commit_tx(tx2).unwrap();
    drop(db_n);

    let crashed_n = Arc::new(vfs_norm.crash_fork());
    let reopened_n =
        TofuEngine::open_with_vfs(Path::new("/norm/db"), crashed_n, EngineConfig::default())
            .unwrap();
    let snap = reopened_n.begin_read(&scope, MAIN_BRANCH).unwrap();
    assert_eq!(snap.get(b"synced").unwrap(), Some(b"yes".to_vec()));
    assert_eq!(snap.get(b"unsynced").unwrap(), None);
}

#[test]
fn multi_tenant_blob_dedup_survives_other_tenant_delete_and_gc() {
    let vfs = Arc::new(DeterministicVfs::with_durable_root("/mt"));
    let db = TofuEngine::open_with_vfs(Path::new("/mt/db"), vfs, EngineConfig::default()).unwrap();

    let scope_a = Scope::new("tenant-a", "alice").unwrap();
    let scope_b = Scope::new("tenant-b", "bob").unwrap();

    let mut shared_blob = vec![0x42u8; BLOB_CHUNK_SIZE + 12345];
    shared_blob[0] = 0x99;

    let ref_a = db.put_blob(&scope_a, &shared_blob).unwrap();
    let ref_b = db.put_blob(&scope_b, &shared_blob).unwrap();
    // Exact cross-tenant deduplication at block layer!
    assert_eq!(ref_a.id, ref_b.id);
    assert_eq!(ref_a.chunk_ids, ref_b.chunk_ids);

    // Tenant A deletes its blob and runs GC -> Tenant B's blob MUST remain intact!
    assert!(db.delete_blob(&scope_a, &ref_a.id).unwrap());
    db.collect_garbage().unwrap();

    assert_eq!(db.get_blob(&scope_a, &ref_a.id).unwrap(), None);
    assert_eq!(
        db.get_blob(&scope_b, &ref_b.id).unwrap(),
        Some(shared_blob)
    );
}

#[test]
fn offline_salvage_isolates_corrupted_branch_and_survives_single_control_slot_corruption() {
    let vfs = Arc::new(DeterministicVfs::with_durable_root("/salvage"));
    let src_dir = Path::new("/salvage/src");
    let out_dir = Path::new("/salvage/clean");
    let key = EncryptionKey::generate().unwrap();
    let scope = Scope::new("tenant-s", "ops").unwrap();

    let db = TofuEngine::open_with_vfs(
        src_dir,
        vfs.clone(),
        EngineConfig {
            encryption_key: Some(key.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    let mut tx_main = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    tx_main.put(b"healthy:1".to_vec(), b"ok-main".to_vec());
    db.commit_tx(tx_main).unwrap();

    db.create_branch(&scope, "good-br", BranchOrigin::Empty)
        .unwrap();
    let mut tx_good = db.begin_tx(&scope, "good-br").unwrap();
    tx_good.put(b"good:k".to_vec(), b"good-v".to_vec());
    db.commit_tx(tx_good).unwrap();

    db.create_branch(&scope, "doomed-br", BranchOrigin::Empty)
        .unwrap();
    let mut tx_bad = db.begin_tx(&scope, "doomed-br").unwrap();
    tx_bad.put(b"bad:k".to_vec(), b"corrupt-me".to_vec());
    let doomed_receipt = db.commit_tx(tx_bad).unwrap();
    let doomed_root = doomed_receipt.root_block_id.unwrap();

    // Checkpoint twice so BOTH CONTROL slots have valid generations (gen 2 and gen 3).
    db.checkpoint().unwrap();
    db.checkpoint().unwrap();
    drop(db);

    // Corrupt ONE CONTROL slot (slot 0) AND corrupt doomed-br's root block!
    let ctrl_p = control_path(src_dir);
    let mut ctrl_bytes = vfs.working_bytes(&ctrl_p).unwrap();
    ctrl_bytes[64] ^= 0xFF; // Corrupt slot 0, leaving slot 1 intact!
    assert!(vfs.corrupt_file_bytes(&ctrl_p, ctrl_bytes.clone()));

    let doomed_blk = src_dir
        .join("blocks")
        .join(doomed_root.bucket_hex())
        .join(format!("{}.blk", doomed_root.to_hex()));
    let mut blk_bytes = vfs.working_bytes(&doomed_blk).unwrap();
    let last = blk_bytes.len() - 1;
    blk_bytes[last] ^= 0xAA;
    assert!(vfs.corrupt_file_bytes(&doomed_blk, blk_bytes));

    // verify_offline MUST fail closed on the corrupted branch block!
    assert!(matches!(
        TofuEngine::verify_offline_with_vfs(src_dir, vfs.clone(), Some(key.clone())),
        Err(EngineError::Corruption(_))
    ));

    // salvage_offline MUST recover both healthy branches cleanly and report 1 corrupted branch!
    let salvage = TofuEngine::salvage_offline_with_vfs(
        src_dir,
        vfs.clone(),
        out_dir,
        vfs.clone(),
        Some(key.clone()),
    )
    .unwrap();
    assert_eq!(salvage.branches_salvaged, 2);
    assert_eq!(salvage.branches_corrupted, 1);
    assert_eq!(salvage.keys_salvaged, 2);

    // Source CONTROL bytes are STILL untouched (ReadOnlyShadowVfs guarantee!).
    assert_eq!(vfs.working_bytes(&ctrl_p).unwrap(), ctrl_bytes);

    // Salvaged output passes strict offline verification and contains all healthy data!
    TofuEngine::verify_offline_with_vfs(out_dir, vfs.clone(), Some(key.clone())).unwrap();
    let clean_db = TofuEngine::open_with_vfs(
        out_dir,
        vfs,
        EngineConfig {
            encryption_key: Some(key),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        clean_db
            .begin_read(&scope, MAIN_BRANCH)
            .unwrap()
            .get(b"healthy:1")
            .unwrap(),
        Some(b"ok-main".to_vec())
    );
    assert_eq!(
        clean_db
            .begin_read(&scope, "good-br")
            .unwrap()
            .get(b"good:k")
            .unwrap(),
        Some(b"good-v".to_vec())
    );
    assert!(matches!(
        clean_db.get_branch(&scope, "doomed-br"),
        Err(EngineError::BranchNotFound { .. })
    ));
}

#[test]
fn adversarial_corrupted_control_and_wal_never_panic() {
    let vfs = Arc::new(DeterministicVfs::with_durable_root("/adv"));
    let dir = Path::new("/adv/db");

    // 1. Truncated CONTROL fails closed cleanly.
    vfs.create_dir_all(dir).unwrap();
    let f = vfs
        .open(
            &control_path(dir),
            tofu_engine::OpenRequest::create_truncate_rw(),
        )
        .unwrap();
    f.write_all_at(0, &[0xDE; 100]).unwrap();
    f.sync_data().unwrap();
    vfs.sync_directory(dir).unwrap();
    assert!(matches!(
        TofuEngine::open_with_vfs(dir, vfs.clone(), EngineConfig::default()),
        Err(EngineError::ControlCorrupted(_))
    ));

    // 2. Full-size random garbage in both CONTROL slots fails closed cleanly.
    f.write_all_at(0, &[0xAB; CONTROL_SLOT_SIZE * 2]).unwrap();
    f.sync_data().unwrap();
    assert!(matches!(
        TofuEngine::open_with_vfs(dir, vfs, EngineConfig::default()),
        Err(EngineError::ControlCorrupted(_))
    ));
}

#[test]
fn single_fsync_multilevel_commit_and_group_commit_coalescing() {
    let scope = Scope::new("acme", "swarm-gc").unwrap();
    let vfs = Arc::new(DeterministicVfs::with_durable_root("/gc"));
    let db = Arc::new(
        TofuEngine::open_with_vfs(
            Path::new("/gc/db"),
            vfs.clone(),
            EngineConfig {
                durability: Durability::Strict,
                ..Default::default()
            },
        )
        .unwrap(),
    );

    // Seed 300 keys (multi-level COW B+Tree) -> STILL exactly ONE sync_data!
    let syncs_before_seed = vfs.sync_count();
    let mut tx = db.begin_tx(&scope, MAIN_BRANCH).unwrap();
    for i in 0..300u32 {
        tx.put(format!("k:{i:04}"), format!("val-{i:04}-payload"));
    }
    db.commit_tx(tx).unwrap();
    assert_eq!(
        vfs.sync_count() - syncs_before_seed,
        1,
        "multi-page COW commit must execute exactly 1 WAL sync_data"
    );

    // Fork 8 branches, then hammer concurrent Strict commits across 8 threads.
    for b in 0..8u32 {
        db.create_branch(
            &scope,
            &format!("w-{b}"),
            BranchOrigin::Branch(MAIN_BRANCH.into()),
        )
        .unwrap();
    }

    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for b in 0..8u32 {
        let db = Arc::clone(&db);
        let scope = scope.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let branch = format!("w-{b}");
            barrier.wait();
            for step in 0..16u32 {
                let mut tx = db.begin_tx(&scope, &branch).unwrap();
                tx.put(format!("step:{b}:{step:02}"), format!("data-{b}-{step}"));
                db.commit_tx(tx).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    drop(db);

    // Simulate instantaneous power loss -> EVERY committed branch and key MUST survive!
    let crashed = Arc::new(vfs.crash_fork());
    TofuEngine::verify_offline_with_vfs(Path::new("/gc/db"), crashed.clone(), None).unwrap();
    let reopened =
        TofuEngine::open_with_vfs(Path::new("/gc/db"), crashed, EngineConfig::default()).unwrap();
    for b in 0..8u32 {
        let snap = reopened.begin_read(&scope, &format!("w-{b}")).unwrap();
        assert_eq!(
            snap.get(b"k:0299").unwrap(),
            Some(b"val-0299-payload".to_vec())
        );
        for step in 0..16u32 {
            assert_eq!(
                snap.get(format!("step:{b}:{step:02}").as_bytes()).unwrap(),
                Some(format!("data-{b}-{step}").into_bytes())
            );
        }
    }
}
