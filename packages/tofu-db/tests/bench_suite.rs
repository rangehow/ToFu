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
