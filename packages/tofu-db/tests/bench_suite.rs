//! Pure-Rust reproducible benchmark probe for `tofu-db`:
//! 1. In-process `AuthorityDatabase` point-read P50/P99 latency (µs).
//! 2. Incremental BLAKE3 WAL + content-addressed segment shipping & replica verification.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tofu_db::authority::AuthorityDatabase;
use tofu_db::entity::EntityKey;
use tofu_db::wal_shipper::{ship_incremental_wal, verify_wal_replica};

fn percentile_us(sorted_ns: &[u128], p: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * p).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

#[test]
fn bench_tofudb_point_read_and_incremental_wal_shipper() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let base = std::env::temp_dir().join(format!("tofu-db-bench-{}-{stamp}", std::process::id()));
    let src = base.join("source");
    let replica = base.join("replica");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&replica).unwrap();

    let mut db = AuthorityDatabase::initialize(&src).unwrap();
    let tenant = 1u64;
    let owner = 1u64;

    // Seed 500 entity rows across 50 commits.
    let t_write = Instant::now();
    for batch in 0..50usize {
        let mut tx = db.begin(tenant, owner).unwrap();
        for i in 0..10usize {
            let key = EntityKey::new(
                tenant,
                owner,
                "bench_ns",
                format!("bench:row:{:04}", batch * 10 + i).as_bytes(),
            )
            .unwrap();
            let val = format!(
                "{{\"batch\":{batch},\"item\":{i},\"payload\":\"tofu-db-wal-segment-bench\"}}"
            );
            db.entity_put(&mut tx, key, val.into_bytes()).unwrap();
        }
        db.commit(tx).unwrap();
    }
    let write_ms = t_write.elapsed().as_secs_f64() * 1_000.0;

    // Measure 2,000 in-process point reads.
    let n_reads = 2_000usize;
    let mut read_ns = Vec::with_capacity(n_reads);
    let mut rtx = db.begin(tenant, owner).unwrap();
    for i in 0..n_reads {
        let key = EntityKey::new(
            tenant,
            owner,
            "bench_ns",
            format!("bench:row:{:04}", i % 500).as_bytes(),
        )
        .unwrap();
        let t0 = Instant::now();
        let got = db.entity_get(&mut rtx, &key).unwrap();
        read_ns.push(t0.elapsed().as_nanos());
        assert!(got.is_some());
    }
    drop(rtx);
    read_ns.sort_unstable();

    // Measure incremental BLAKE3 WAL shipping + replica verification.
    let t_ship1 = Instant::now();
    let ship1 = ship_incremental_wal(&src, &replica).unwrap();
    let ship1_ms = t_ship1.elapsed().as_secs_f64() * 1_000.0;
    assert!(ship1.shipped_records > 0);

    // Append 10 more rows and verify O(delta) incremental ship skips already-synced frames.
    let mut tx = db.begin(tenant, owner).unwrap();
    for i in 500..510usize {
        let key = EntityKey::new(
            tenant,
            owner,
            "bench_ns",
            format!("bench:row:{i:04}").as_bytes(),
        )
        .unwrap();
        db.entity_put(&mut tx, key, b"{\"delta\":true}".to_vec())
            .unwrap();
    }
    db.commit(tx).unwrap();

    let t_ship2 = Instant::now();
    let ship2 = ship_incremental_wal(&src, &replica).unwrap();
    let ship2_ms = t_ship2.elapsed().as_secs_f64() * 1_000.0;
    assert!(ship2.shipped_records > 0 && ship2.shipped_records < ship1.shipped_records);

    let verified = verify_wal_replica(&replica).unwrap();
    assert_eq!(
        verified.verified_records,
        ship1.shipped_records + ship2.shipped_records
    );

    let report = json!({
        "suite": "tofu-db",
        "bench": "point_read_and_incremental_wal_ship",
        "rows_written": 500,
        "write_50_tx_ms": (write_ms * 100.0).round() / 100.0,
        "reads": n_reads,
        "point_read_p50_us": (percentile_us(&read_ns, 0.50) * 100.0).round() / 100.0,
        "point_read_p99_us": (percentile_us(&read_ns, 0.99) * 100.0).round() / 100.0,
        "wal_initial_ship_ms": (ship1_ms * 100.0).round() / 100.0,
        "wal_delta_ship_ms": (ship2_ms * 100.0).round() / 100.0,
        "wal_initial_records": ship1.shipped_records,
        "wal_delta_records": ship2.shipped_records,
        "replica_verified_records": verified.verified_records,
    });
    println!("TOFU_BENCH_JSON:{report}");

    drop(db);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn bench_tofudb_witnessed_reopen_concurrent_reads_and_blobs() {
    use std::io::Cursor;
    use std::path::Path;
    use std::sync::{Arc, Barrier};
    use tofu_db::blob::{stage_blob, BlobReader, MAX_BLOB_BYTES};
    use tofu_db::engine::Engine;
    use tofu_db::vfs::{DeterministicVfs, Operation, Vfs};

    // 1. Multi-block segment witnessed reopen (10 segments x 100 blocks + 100 carried WAL blocks)
    let vfs = Arc::new(DeterministicVfs::new(None));
    let vfs_dyn: Arc<dyn Vfs> = vfs.clone();
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut engine = Engine::initialize_with_vfs(Path::new("/data"), Arc::clone(&vfs_dyn)).unwrap();
    let mut sample_catalog = Vec::new();
    for seg in 0..10usize {
        let mut seg_ids = Vec::with_capacity(100);
        for blk in 0..100usize {
            let payload = format!("suite-seg-{seg:02}-blk-{blk:03}-padding").into_bytes();
            let id = engine.write_block(&payload).unwrap();
            if blk == 0 {
                sample_catalog.push((id, payload));
            }
            seg_ids.push(id);
        }
        engine.compact_payload_blocks(&seg_ids).unwrap();
    }
    for i in 0..100usize {
        let mut payload = vec![0x42u8; 512];
        payload[..8].copy_from_slice(&(i as u64).to_le_bytes());
        engine
            .commit_transaction(b"bench-suite-carried", &[payload.as_slice()])
            .unwrap();
    }
    let durable = engine.state().durable_sequence;
    drop(engine);

    vfs.arm_fault(None).unwrap();
    let t_reopen = Instant::now();
    let mut reopened = Engine::open_with_vfs(Path::new("/data"), Arc::clone(&vfs_dyn)).unwrap();
    let reopen_ms = t_reopen.elapsed().as_secs_f64() * 1_000.0;
    let vfs_opens = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|op| **op == Operation::Open)
        .count();
    assert_eq!(reopened.state().durable_sequence, durable);
    assert!(
        vfs_opens <= 12,
        "witnessed reopen must not open catalogued multi-block segments (opened {vfs_opens} files)"
    );
    for (id, expected) in &sample_catalog {
        assert_eq!(&reopened.read_block(*id).unwrap(), expected);
    }

    // 2. Concurrent BlockStore::get hit scaling (1 vs 8 threads on 128 hot 4 KiB blocks)
    // Checkpoint first so pending_count == 0 and reads exercise the lock-free pending check + RwLock CLOCK cache.
    reopened.checkpoint().unwrap();
    let blocks = reopened.block_store_shared();
    let mut hot_ids = Vec::with_capacity(128);
    for i in 0..128usize {
        let mut payload = vec![(i as u8).wrapping_mul(19); 4096];
        payload[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let id = blocks.put(&payload).unwrap();
        assert_eq!(blocks.get(id).unwrap().len(), 4096);
        hot_ids.push(id);
    }
    let hot_ids = Arc::new(hot_ids);
    let measure_reads = |threads: usize, ops_per_thread: usize| -> f64 {
        let barrier = Arc::new(Barrier::new(threads));
        let started = Instant::now();
        std::thread::scope(|s| {
            for t in 0..threads {
                let blocks = Arc::clone(&blocks);
                let hot_ids = Arc::clone(&hot_ids);
                let barrier = Arc::clone(&barrier);
                s.spawn(move || {
                    barrier.wait();
                    let mut sum = 0usize;
                    for i in 0..ops_per_thread {
                        let id = hot_ids[(i + t * 13) & 127];
                        let buf = blocks.get(id).unwrap();
                        sum = sum.wrapping_add(buf[0] as usize);
                    }
                    std::hint::black_box(sum);
                });
            }
        });
        let secs = started.elapsed().as_secs_f64();
        (threads * ops_per_thread) as f64 / secs / 1_000_000.0
    };
    let read_mops_1t = measure_reads(1, 50_000);
    let read_mops_8t = measure_reads(8, 50_000);

    // 3. Small-blob staging with MAX_BLOB_BYTES bound + verified Zstd blob decode
    let mut engine_blob = reopened;
    let small_1k = vec![b'b'; 1024];
    let t_stage = Instant::now();
    for _ in 0..500usize {
        let staged = stage_blob(
            &engine_blob,
            7,
            11,
            &mut Cursor::new(&small_1k),
            MAX_BLOB_BYTES,
        )
        .unwrap();
        assert_eq!(staged.reference.logical_bytes, 1024);
    }
    let stage_500_ms = t_stage.elapsed().as_secs_f64() * 1_000.0;

    let body_32k = vec![b'z'; 32 * 1024];
    let blob_ref = stage_blob(
        &engine_blob,
        7,
        11,
        &mut Cursor::new(&body_32k),
        MAX_BLOB_BYTES,
    )
    .unwrap()
    .commit(&mut engine_blob, b"bench-blob")
    .unwrap();
    let t_blob = Instant::now();
    for _ in 0..200usize {
        let mut reader = BlobReader::open(&engine_blob, None, 7, 11, blob_ref).unwrap();
        let chunk = reader.next_chunk().unwrap().unwrap();
        assert_eq!(chunk.len(), 32 * 1024);
        assert!(reader.next_chunk().unwrap().is_none());
    }
    let blob_decode_200_ms = t_blob.elapsed().as_secs_f64() * 1_000.0;

    let report = json!({
        "suite": "tofu-db",
        "bench": "witnessed_reopen_concurrent_reads_and_blobs",
        "witnessed_reopen_ms": (reopen_ms * 1000.0).round() / 1000.0,
        "witnessed_reopen_vfs_opens": vfs_opens,
        "block_get_1t_mops_s": (read_mops_1t * 1000.0).round() / 1000.0,
        "block_get_8t_mops_s": (read_mops_8t * 1000.0).round() / 1000.0,
        "stage_1k_500_ms": (stage_500_ms * 1000.0).round() / 1000.0,
        "blob_zstd_decode_200_ms": (blob_decode_200_ms * 1000.0).round() / 1000.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
}
