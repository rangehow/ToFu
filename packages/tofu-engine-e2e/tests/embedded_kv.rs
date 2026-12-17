//! Same-process engine comparison. Run ignored tests with --release --nocapture.
//! Each leg uses fresh paths on the same volume, strict commits and identical
//! binary keys. Timings are diagnostic only. Assert every returned byte.
use rusqlite::{params, Connection, OptionalExtension};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::Instant;
use tofu_db::entity::{EntityDatabase, EntityKey, ScanDirection};

#[path = "embedded_kv/checkpoint.rs"]
mod checkpoint;
#[path = "embedded_kv/measurements.rs"]
mod measurements;
#[path = "embedded_kv/mixed.rs"]
mod mixed;
use measurements::Samples;

#[derive(Debug, Clone, Copy)]
enum Workload {
    Read,
    Mixed,
    Checkpoint,
    Recurring,
}

#[derive(Debug, Clone, Copy)]
enum Values {
    Repeated,
    Pseudorandom,
}

impl Values {
    fn row(self, n: usize) -> Vec<u8> {
        // Both fixtures use 16 big-endian words per value. SplitMix64 on
        // distinct counters gives reproducible, hard-to-compress bytes
        // without measuring a generator in either engine's timed regions.
        const WORDS: u64 = 16;
        let mut value = Vec::with_capacity(WORDS as usize * size_of::<u64>());
        for i in 0..WORDS {
            let word = match self {
                Self::Repeated => n as u64,
                Self::Pseudorandom => {
                    let counter = n as u64 * WORDS + i + 1;
                    let mut x = counter.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                    x ^ (x >> 31)
                }
            };
            value.extend_from_slice(&word.to_be_bytes());
        }
        value
    }
}

const BATCH: usize = 128;
// Eight publications exercise a binary carry through three occupied levels.
const CHECKPOINT_CYCLES: usize = 8;
const NS: &str = "objects";
const SELECT: &str = "SELECT v FROM objects WHERE k=?1";

fn key(i: usize) -> EntityKey {
    EntityKey::new(1, 1, NS, &(i as u64).to_be_bytes()).unwrap()
}

struct Fixture {
    keys: Vec<EntityKey>,
    values: Vec<Vec<u8>>,
    lookups: Vec<usize>,
}

impl Fixture {
    fn new(rows: usize) -> Self {
        Self::with_values(rows, Values::Repeated)
    }

    fn with_values(rows: usize, values: Values) -> Self {
        assert!(rows.is_power_of_two());
        Self {
            keys: (0..rows * 2).map(key).collect(),
            values: (0..rows).map(|n| values.row(n)).collect(),
            // Odd stride permutes this power-of-two key space. Include misses.
            lookups: (0..rows * 2).map(|i| i * 4051 % (rows * 2)).collect(),
        }
    }

    fn check_row(&self, index: usize, reverse: bool, k: &[u8], v: &[u8]) {
        let i = if reverse {
            self.values.len() - 1 - index
        } else {
            index
        };
        assert_eq!(k, self.keys[i].key_bytes());
        assert_eq!(v, self.values[i]);
    }

    fn rounds(&self, workload: Workload) -> impl Iterator<Item = std::ops::Range<usize>> {
        let count = if matches!(workload, Workload::Recurring) {
            CHECKPOINT_CYCLES
        } else {
            1
        };
        let rows = self.values.len() / count;
        assert_eq!(rows * count, self.values.len());
        if matches!(workload, Workload::Recurring) {
            assert!(rows.is_multiple_of(BATCH));
        }
        (0..count).map(move |cycle| cycle * rows..(cycle + 1) * rows)
    }

    fn native(&self, path: &Path, workload: Workload, samples: &mut Samples) {
        let lifecycle = Instant::now();
        let mut db = EntityDatabase::initialize(path).unwrap();
        assert_eq!(
            db.writer_engine_mut().unwrap().wal_durability(),
            tofu_db::wal::WalDurability::Strict
        );
        let open = || EntityDatabase::open(path).unwrap();
        let mut checkpoint = None;
        for rows in self.rounds(workload) {
            let start = rows.start;
            let end = rows.end;
            samples.batches(
                "native.insert",
                "native.insert_batch",
                self.values[rows].chunks(BATCH).enumerate(),
                |(batch, values)| {
                    let mut tx = db.begin(1, 1).unwrap();
                    for (i, v) in values.iter().enumerate() {
                        db.put(
                            &mut tx,
                            self.keys[start + batch * BATCH + i].clone(),
                            v.clone(),
                        )
                        .unwrap();
                    }
                    db.commit(tx).unwrap();
                },
            );
            if matches!(workload, Workload::Checkpoint | Workload::Recurring) {
                let sequence = samples.timed("native.checkpoint", || db.checkpoint().unwrap());
                assert!(sequence > checkpoint.unwrap_or(0));
                assert_eq!(db.writer_engine_mut().unwrap().wal_len(), 0);
                checkpoint = Some(sequence);
                if matches!(workload, Workload::Recurring) {
                    samples.timed("native.close", || drop(db));
                    db = samples.timed("native.open", open);
                    let state = db.writer_engine_mut().unwrap().state();
                    assert_eq!(state.checkpoint_sequence, sequence);
                    assert_eq!(state.durable_sequence, sequence);
                    samples.timed("native.first_scan", || {
                        self.scan_native_checkpoint(&db, end)
                    });
                }
            } else {
                samples.timed("native.merge_overlay", || db.merge_overlay_fully().unwrap());
            }
        }
        if matches!(workload, Workload::Recurring) {
            drop(db);
            samples.elapsed("native.total", lifecycle);
            samples.bytes("native.footprint", checkpoint::directory_bytes(path));
            return;
        }
        samples.timed("native.close", || drop(db));
        let first = |db: &EntityDatabase| {
            let read = db.begin_read(1, 1).unwrap();
            assert_eq!(
                read.get(db, &self.keys[0]).unwrap().unwrap(),
                self.values[0]
            );
        };
        let reopen = Instant::now();
        let mut db = samples.timed("native.open", open);
        samples.timed("native.first", || first(&db));
        samples.elapsed("native.open_to_first", reopen);
        samples.elapsed("native.end_to_end", lifecycle);
        if let Some(sequence) = checkpoint {
            let state = db.writer_engine_mut().unwrap().state();
            assert_eq!(state.checkpoint_sequence, sequence);
            assert_eq!(state.durable_sequence, sequence);
            samples.timed("native.first_scan", || {
                self.scan_native_checkpoint(&db, self.values.len())
            });
            drop(db);
            samples.elapsed("native.total", lifecycle);
            samples.warm_reopens(
                (
                    "native.warm_open",
                    "native.warm_open_to_first",
                    "native.warm_reopen",
                ),
                open,
                first,
                drop,
            );
            samples.elapsed("native.repeated_total", lifecycle);
            samples.bytes("native.footprint", checkpoint::directory_bytes(path));
            return;
        }
        if matches!(workload, Workload::Mixed) {
            return self.native_mixed(db, path, samples);
        }
        let read = db.begin_read(1, 1).unwrap();
        let (_, end) = EntityKey::prefix_range(1, 1, NS, b"").unwrap();
        samples.read_windows(|samples| {
            samples.timed("native.point", || {
                for &i in &self.lookups {
                    let value = read.get(&db, &self.keys[i]).unwrap();
                    assert_eq!(value.as_ref(), self.values.get(i));
                }
            });
            for (direction, label) in [
                (ScanDirection::Forward, "native.forward"),
                (ScanDirection::Reverse, "native.reverse"),
            ] {
                samples.timed(label, || {
                    let mut n = 0;
                    read.scan_prefix(&db, NS, &[], direction, |k, v| {
                        self.check_row(n, direction == ScanDirection::Reverse, k, v);
                        n += 1;
                        Ok(ControlFlow::Continue(()))
                    })
                    .unwrap();
                    assert_eq!(n, self.values.len());
                });
            }
            // Existing owned, conflict-checked API, measured separately.
            samples.timed("native.transaction", || {
                let mut tx = db.begin(1, 1).unwrap();
                let mut n = 0;
                for chunk in self.values.chunks(BATCH) {
                    for (k, v) in db.scan(&mut tx, &self.keys[n], &end, chunk.len()).unwrap() {
                        self.check_row(n, false, k.key_bytes(), &v);
                        n += 1;
                    }
                }
                assert_eq!(n, self.values.len());
            });
        });
        assert_eq!(
            db.snapshot_pin_metrics()
                .unwrap()
                .retained_transaction_bytes,
            0
        );
    }

    fn sqlite(&self, path: &Path, workload: Workload, samples: &mut Samples) {
        let lifecycle = Instant::now();
        let mut db = Connection::open(path).unwrap();
        let mode: String = db
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        db.execute_batch(
            "PRAGMA synchronous=FULL;
            CREATE TABLE objects(k BLOB PRIMARY KEY, v BLOB NOT NULL) WITHOUT ROWID;",
        )
        .unwrap();
        let sync: i64 = db
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2, "SQLite synchronous must be FULL");
        let open = || {
            let db = Connection::open(path).unwrap();
            db.execute_batch("PRAGMA synchronous=FULL").unwrap();
            db
        };
        for rows in self.rounds(workload) {
            let start = rows.start;
            let end = rows.end;
            samples.batches(
                "sqlite.insert",
                "sqlite.insert_batch",
                self.values[rows].chunks(BATCH).enumerate(),
                |(batch, values)| {
                    let tx = db.transaction().unwrap();
                    {
                        let mut insert = tx
                            .prepare_cached("INSERT INTO objects VALUES(?1,?2)")
                            .unwrap();
                        for (i, v) in values.iter().enumerate() {
                            insert
                                .execute(params![self.keys[start + batch * BATCH + i].encoded(), v])
                                .unwrap();
                        }
                    }
                    tx.commit().unwrap();
                },
            );
            samples.timed("sqlite.checkpoint", || {
                let result: (i64, i64, i64) = db
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .unwrap();
                assert_eq!(result, (0, 0, 0), "SQLite WAL was not truncated");
            });
            if matches!(workload, Workload::Recurring) {
                samples.timed("sqlite.close", || db.close().unwrap());
                db = samples.timed("sqlite.open", open);
                samples.timed("sqlite.first_scan", || {
                    self.scan_sqlite_checkpoint(&db, end)
                });
            }
        }
        if matches!(workload, Workload::Recurring) {
            db.close().unwrap();
            samples.elapsed("sqlite.total", lifecycle);
            samples.bytes(
                "sqlite.footprint",
                checkpoint::directory_bytes(path.parent().unwrap()),
            );
            return;
        }
        samples.timed("sqlite.close", || db.close().unwrap());
        let first = |db: &Connection| {
            let value: Vec<u8> = db
                .query_row(SELECT, [self.keys[0].encoded()], |r| r.get(0))
                .unwrap();
            assert_eq!(value, self.values[0]);
        };
        let reopen = Instant::now();
        let mut db = samples.timed("sqlite.open", open);
        samples.timed("sqlite.first", || first(&db));
        samples.elapsed("sqlite.open_to_first", reopen);
        samples.elapsed("sqlite.end_to_end", lifecycle);
        if matches!(workload, Workload::Checkpoint) {
            samples.timed("sqlite.first_scan", || {
                self.scan_sqlite_checkpoint(&db, self.values.len())
            });
            db.close().unwrap();
            samples.elapsed("sqlite.total", lifecycle);
            samples.warm_reopens(
                (
                    "sqlite.warm_open",
                    "sqlite.warm_open_to_first",
                    "sqlite.warm_reopen",
                ),
                open,
                first,
                |db| db.close().unwrap(),
            );
            samples.elapsed("sqlite.repeated_total", lifecycle);
            samples.bytes(
                "sqlite.footprint",
                checkpoint::directory_bytes(path.parent().unwrap()),
            );
            return;
        }
        if matches!(workload, Workload::Mixed) {
            return self.sqlite_mixed(db, path, samples);
        }
        let tx = db.transaction().unwrap();
        let mut point = tx.prepare(SELECT).unwrap();
        let (start, end) = EntityKey::prefix_range(1, 1, NS, b"").unwrap();
        let mut forward = tx
            .prepare("SELECT k,v FROM objects WHERE k>=?1 AND k<?2 ORDER BY k")
            .unwrap();
        let mut reverse = tx
            .prepare("SELECT k,v FROM objects WHERE k>=?1 AND k<?2 ORDER BY k DESC")
            .unwrap();
        samples.read_windows(|samples| {
            samples.timed("sqlite.point", || {
                for &i in &self.lookups {
                    let value: Option<Vec<u8>> = point
                        .query_row([self.keys[i].encoded()], |r| r.get(0))
                        .optional()
                        .unwrap();
                    assert_eq!(value.as_ref(), self.values.get(i));
                }
            });
            for (query, desc, label) in [
                (&mut forward, false, "sqlite.forward"),
                (&mut reverse, true, "sqlite.reverse"),
            ] {
                samples.timed(label, || {
                    let mut rows = query
                        .query(params![start.encoded(), end.encoded()])
                        .unwrap();
                    let mut n = 0;
                    while let Some(row) = rows.next().unwrap() {
                        let k = row.get_ref(0).unwrap().as_blob().unwrap();
                        let v = row.get_ref(1).unwrap().as_blob().unwrap();
                        self.check_row(n, desc, &k[start.encoded().len()..], v);
                        n += 1;
                    }
                    assert_eq!(n, self.values.len());
                });
            }
        });
    }

    fn compare(&self, native_first: bool, workload: Workload) -> Samples {
        let tmp = tempfile::tempdir().unwrap();
        let mut samples = Samples::default();
        let native = |s: &mut Samples| self.native(&tmp.path().join("native"), workload, s);
        let sql_path = if matches!(workload, Workload::Checkpoint | Workload::Recurring) {
            // Include SQLite sidecars in its own footprint, regardless of leg order.
            let directory = tmp.path().join("sqlite");
            std::fs::create_dir(&directory).unwrap();
            directory.join("sqlite.db")
        } else {
            tmp.path().join("sqlite.db")
        };
        let sql = |s: &mut Samples| self.sqlite(&sql_path, workload, s);
        if native_first {
            native(&mut samples);
            sql(&mut samples);
        } else {
            sql(&mut samples);
            native(&mut samples);
        }
        samples
    }
}

#[test]
fn pseudorandom_values_preserve_keys_and_survive_each_workload() {
    let repeated = Fixture::new(2 * BATCH);
    let binary = Fixture::with_values(2 * BATCH, Values::Pseudorandom);
    assert_eq!(binary.lookups, repeated.lookups);
    for (a, b) in binary.keys.iter().zip(&repeated.keys) {
        assert_eq!(a.encoded(), b.encoded());
    }
    let mut words = std::collections::BTreeSet::new();
    for (a, b) in binary.values.iter().zip(&repeated.values) {
        assert_eq!(a.len(), b.len());
        let (chunks, tail) = a.as_chunks::<8>();
        assert!(tail.is_empty());
        assert!(chunks.iter().all(|word| words.insert(word)));
    }
    assert_eq!(
        &binary.values[0][..8],
        &0xe220_a839_7b1d_cdafu64.to_be_bytes()
    );
    for workload in [Workload::Read, Workload::Mixed, Workload::Checkpoint] {
        let stats = binary.compare(false, workload).summary();
        for engine in ["native", "sqlite"] {
            assert_eq!(stats[format!("{engine}.insert_batch").as_str()].count, 2);
        }
    }
}

#[test]
fn embedded_binary_key_parity() {
    let samples = Fixture::new(BATCH).compare(true, Workload::Read);
    let stats = samples.summary();
    for engine in ["native", "sqlite"] {
        for phase in ["insert", "open", "first", "open_to_first", "end_to_end"] {
            assert_eq!(stats[format!("{engine}.{phase}").as_str()].count, 1);
        }
        for phase in ["point", "forward", "reverse"] {
            assert_eq!(stats[format!("{engine}.{phase}").as_str()].count, 10);
        }
    }
    assert_eq!(stats["native.transaction"].count, 10);
}

#[test]
fn consecutive_checkpoints_preserve_every_prior_batch() {
    for values in [Values::Repeated, Values::Pseudorandom] {
        let fixture = Fixture::with_values(BATCH * CHECKPOINT_CYCLES, values);
        let stats = fixture.compare(true, Workload::Recurring).summary();
        for engine in ["native", "sqlite"] {
            for phase in [
                "insert",
                "insert_batch",
                "checkpoint",
                "close",
                "open",
                "first_scan",
            ] {
                assert_eq!(
                    stats[format!("{engine}.{phase}").as_str()].count,
                    CHECKPOINT_CYCLES
                );
            }
            assert_eq!(stats[format!("{engine}.total").as_str()].count, 1);
            assert!(stats[format!("{engine}.footprint").as_str()].median > 0.0);
        }
    }
}

#[test]
fn full_checkpoints_survive_repeated_reopens() {
    let samples = Fixture::new(2 * BATCH).compare(true, Workload::Checkpoint);
    let stats = samples.summary();
    for engine in ["native", "sqlite"] {
        let reading = |phase: &str| stats[format!("{engine}.{phase}").as_str()];
        for phase in [
            "checkpoint",
            "open_to_first",
            "end_to_end",
            "first_scan",
            "total",
            "repeated_total",
        ] {
            assert_eq!(reading(phase).count, 1);
        }
        for phase in ["warm_open", "warm_open_to_first", "warm_reopen"] {
            assert_eq!(reading(phase).count, 10);
        }
        assert!(
            reading("total").median >= reading("end_to_end").median + reading("first_scan").median
        );
        assert!(reading("repeated_total").median >= reading("total").median);
        assert_eq!(reading("footprint").unit, "bytes");
        assert_eq!(reading("footprint").count, 1);
        assert!(reading("footprint").median > 0.0);
    }
    assert!(!stats.contains_key("native.merge_overlay"));
}

#[test]
fn mixed_changes_survive_reopen() {
    let samples = Fixture::new(2 * BATCH).compare(false, Workload::Mixed);
    let stats = samples.summary();
    for engine in ["native", "sqlite"] {
        let mixed = stats[format!("{engine}.mixed").as_str()];
        let total = stats[format!("{engine}.mixed_to_verified").as_str()];
        assert_eq!(mixed.count, 1);
        for phase in ["insert_batch", "mixed_batch"] {
            assert_eq!(stats[format!("{engine}.{phase}").as_str()].count, 2);
        }
        assert!(total.median >= mixed.median);
    }
}

fn measure(rows: usize, workload: Workload, values: Values) {
    println!(
        "native strict {} sqlite WAL FULL {} volume {:?} values={values:?} rows={rows} workload={workload:?}",
        tofu_db::build_info()["source_sha256"],
        rusqlite::version(),
        std::env::temp_dir()
    );
    let fixture = Fixture::with_values(rows, values);
    let mut samples = Samples::default();
    const LEGS: usize = 6;
    for leg in 0..LEGS {
        println!("leg {leg}");
        samples.record_leg(fixture.compare(leg % 2 == 0, workload));
    }
    for (label, stats) in samples.summary() {
        println!(
            "summary rows={rows} workload={workload:?} metric={label} count={} median_{unit}={} p95_{unit}={} values={values:?}",
            stats.count, stats.median, stats.p95, unit = stats.unit
        );
    }
    println!("verified rows={rows} workload={workload:?} legs={LEGS} values={values:?}");
}

#[test]
#[ignore = "manual consecutive checkpoint and reopen timing"]
fn measure_recurring_embedded_binary_keys() {
    measure(8_192, Workload::Recurring, Values::Repeated);
}

#[test]
#[ignore = "manual consecutive checkpoint and reopen timing"]
fn measure_recurring_pseudorandom_embedded_binary_keys() {
    measure(8_192, Workload::Recurring, Values::Pseudorandom);
}

#[test]
#[ignore = "manual same-volume timing, first window is warmup"]
fn measure_embedded_binary_keys() {
    measure(8_192, Workload::Read, Values::Repeated);
}

#[test]
#[ignore = "manual sustained writes and reopens, first window is warmup"]
fn measure_large_embedded_binary_keys() {
    measure(65_536, Workload::Read, Values::Repeated);
}

#[test]
#[ignore = "manual read-modify-write and reopen timing"]
fn measure_mixed_embedded_binary_keys() {
    measure(8_192, Workload::Mixed, Values::Repeated);
}

#[test]
#[ignore = "manual full checkpoint, first scan and repeated reopens"]
fn measure_checkpointed_embedded_binary_keys() {
    measure(8_192, Workload::Checkpoint, Values::Repeated);
}

#[test]
#[ignore = "manual full checkpoint after 512 strict insert batches"]
fn measure_large_checkpointed_embedded_binary_keys() {
    measure(65_536, Workload::Checkpoint, Values::Repeated);
}

#[test]
#[ignore = "manual point and scan timing with pseudorandom values"]
fn measure_pseudorandom_embedded_binary_keys() {
    measure(8_192, Workload::Read, Values::Pseudorandom);
}

#[test]
#[ignore = "manual sustained writes and reads with pseudorandom values"]
fn measure_large_pseudorandom_embedded_binary_keys() {
    measure(65_536, Workload::Read, Values::Pseudorandom);
}

#[test]
#[ignore = "manual update, delete and reopen with pseudorandom values"]
fn measure_mixed_pseudorandom_embedded_binary_keys() {
    measure(8_192, Workload::Mixed, Values::Pseudorandom);
}

#[test]
#[ignore = "manual full checkpoint with pseudorandom values"]
fn measure_checkpointed_pseudorandom_embedded_binary_keys() {
    measure(8_192, Workload::Checkpoint, Values::Pseudorandom);
}

#[test]
#[ignore = "manual large full checkpoint with pseudorandom values"]
fn measure_large_checkpointed_pseudorandom_embedded_binary_keys() {
    measure(65_536, Workload::Checkpoint, Values::Pseudorandom);
}
