//! Same-process engine comparison. Run ignored tests with --release --nocapture.
//! Each leg uses fresh paths on the same volume, strict commits and identical
//! binary keys. Timings are diagnostic only. Assert every returned byte.
use rusqlite::{params, Connection, OptionalExtension};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::Instant;
use tofu_db::entity::{EntityDatabase, EntityKey, ScanDirection};

#[path = "embedded_kv/measurements.rs"]
mod measurements;
#[path = "embedded_kv/mixed.rs"]
mod mixed;
use measurements::Samples;

#[derive(Debug, Clone, Copy)]
enum Workload {
    Read,
    Mixed,
}

const BATCH: usize = 128;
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
        assert!(rows.is_power_of_two());
        Self {
            keys: (0..rows * 2).map(key).collect(),
            values: (0..rows)
                .map(|n| (n as u64).to_be_bytes().repeat(16))
                .collect(),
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

    fn native(&self, path: &Path, workload: Workload, samples: &mut Samples) {
        let lifecycle = Instant::now();
        let mut db = EntityDatabase::initialize(path).unwrap();
        assert_eq!(
            db.writer_engine_mut().unwrap().wal_durability(),
            tofu_db::wal::WalDurability::Strict
        );
        samples.batches(
            "native.insert",
            "native.insert_batch",
            self.values.chunks(BATCH).enumerate(),
            |(batch, values)| {
                let mut tx = db.begin(1, 1).unwrap();
                for (i, v) in values.iter().enumerate() {
                    db.put(&mut tx, self.keys[batch * BATCH + i].clone(), v.clone())
                        .unwrap();
                }
                db.commit(tx).unwrap();
            },
        );
        samples.timed("native.merge_overlay", || db.merge_overlay_fully().unwrap());
        samples.timed("native.close", || drop(db));
        let reopen = Instant::now();
        let db = samples.timed("native.open", || EntityDatabase::open(path).unwrap());
        samples.timed("native.first", || {
            let read = db.begin_read(1, 1).unwrap();
            assert_eq!(
                read.get(&db, &self.keys[0]).unwrap().unwrap(),
                self.values[0]
            );
        });
        samples.elapsed("native.open_to_first", reopen);
        samples.elapsed("native.end_to_end", lifecycle);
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
        samples.batches(
            "sqlite.insert",
            "sqlite.insert_batch",
            self.values.chunks(BATCH).enumerate(),
            |(batch, values)| {
                let tx = db.transaction().unwrap();
                {
                    let mut insert = tx
                        .prepare_cached("INSERT INTO objects VALUES(?1,?2)")
                        .unwrap();
                    for (i, v) in values.iter().enumerate() {
                        insert
                            .execute(params![self.keys[batch * BATCH + i].encoded(), v])
                            .unwrap();
                    }
                }
                tx.commit().unwrap();
            },
        );
        samples.timed("sqlite.checkpoint", || {
            let busy: i64 = db
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
                .unwrap();
            assert_eq!(busy, 0);
        });
        samples.timed("sqlite.close", || db.close().unwrap());
        let reopen = Instant::now();
        let mut db = samples.timed("sqlite.open", || {
            let db = Connection::open(path).unwrap();
            db.execute_batch("PRAGMA synchronous=FULL").unwrap();
            db
        });
        samples.timed("sqlite.first", || {
            let value: Vec<u8> = db
                .query_row(SELECT, [self.keys[0].encoded()], |r| r.get(0))
                .unwrap();
            assert_eq!(value, self.values[0]);
        });
        samples.elapsed("sqlite.open_to_first", reopen);
        samples.elapsed("sqlite.end_to_end", lifecycle);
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
        let sql = |s: &mut Samples| self.sqlite(&tmp.path().join("sqlite.db"), workload, s);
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
        assert!(total.median_ns >= mixed.median_ns);
    }
}

fn measure(rows: usize, workload: Workload) {
    println!(
        "native strict {} sqlite WAL FULL {} volume {:?} rows={rows} workload={workload:?}",
        tofu_db::build_info()["source_sha256"],
        rusqlite::version(),
        std::env::temp_dir()
    );
    let fixture = Fixture::new(rows);
    let mut samples = Samples::default();
    const LEGS: usize = 6;
    for leg in 0..LEGS {
        println!("leg {leg}");
        samples.record_leg(fixture.compare(leg % 2 == 0, workload));
    }
    for (label, stats) in samples.summary() {
        println!(
            "summary rows={rows} workload={workload:?} metric={label} count={} median_ns={} p95_ns={}",
            stats.count, stats.median_ns, stats.p95_ns
        );
    }
    println!("verified rows={rows} workload={workload:?} legs={LEGS}");
}

#[test]
#[ignore = "manual same-volume timing, first window is warmup"]
fn measure_embedded_binary_keys() {
    measure(8_192, Workload::Read);
}

#[test]
#[ignore = "manual sustained writes and reopens, first window is warmup"]
fn measure_large_embedded_binary_keys() {
    measure(65_536, Workload::Read);
}

#[test]
#[ignore = "manual read-modify-write and reopen timing"]
fn measure_mixed_embedded_binary_keys() {
    measure(8_192, Workload::Mixed);
}
