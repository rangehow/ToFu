//! Same-process engine comparison. Run the ignored test with --release --nocapture.
//! Each leg uses fresh paths on the same volume, strict commits and identical
//! binary keys. Timings are diagnostic only. Assert every returned byte.
use rusqlite::{params, Connection, OptionalExtension};
use std::ops::ControlFlow;
use std::time::Instant;
use tofu_db::entity::{EntityDatabase, EntityKey, ScanDirection};

const BATCH: usize = 128;
const NS: &str = "objects";

fn key(i: usize) -> EntityKey {
    EntityKey::new(1, 1, NS, &(i as u64).to_be_bytes()).unwrap()
}

fn timed<T>(label: &str, run: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = run();
    println!("{label} {} ns", start.elapsed().as_nanos());
    result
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

    fn native(&self, path: &std::path::Path) {
        let mut db = EntityDatabase::initialize(path).unwrap();
        assert_eq!(
            db.writer_engine_mut().unwrap().wal_durability(),
            tofu_db::wal::WalDurability::Strict
        );
        timed("native.insert", || {
            for (batch, values) in self.values.chunks(BATCH).enumerate() {
                let mut tx = db.begin(1, 1).unwrap();
                for (i, v) in values.iter().enumerate() {
                    db.put(&mut tx, self.keys[batch * BATCH + i].clone(), v.clone())
                        .unwrap();
                }
                db.commit(tx).unwrap();
            }
        });
        timed("native.merge_overlay", || db.merge_overlay_fully().unwrap());
        timed("native.close", || drop(db));
        let db = timed("native.open", || EntityDatabase::open(path).unwrap());
        timed("native.first", || {
            let read = db.begin_read(1, 1).unwrap();
            assert_eq!(
                read.get(&db, &self.keys[0]).unwrap().unwrap(),
                self.values[0]
            );
        });
        let read = db.begin_read(1, 1).unwrap();
        let (_, end) = EntityKey::prefix_range(1, 1, NS, b"").unwrap();
        for _ in 0..=10 {
            timed("native.point", || {
                for &i in &self.lookups {
                    let value = read.get(&db, &self.keys[i]).unwrap();
                    assert_eq!(value.as_ref(), self.values.get(i));
                }
            });
            for (direction, label) in [
                (ScanDirection::Forward, "native.forward"),
                (ScanDirection::Reverse, "native.reverse"),
            ] {
                timed(label, || {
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
            timed("native.transaction", || {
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
        }
        assert_eq!(
            db.snapshot_pin_metrics()
                .unwrap()
                .retained_transaction_bytes,
            0
        );
    }

    fn sqlite(&self, path: &std::path::Path) {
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
        timed("sqlite.insert", || {
            for (batch, values) in self.values.chunks(BATCH).enumerate() {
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
            }
        });
        timed("sqlite.checkpoint", || {
            let busy: i64 = db
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
                .unwrap();
            assert_eq!(busy, 0);
        });
        timed("sqlite.close", || db.close().unwrap());
        let mut db = timed("sqlite.open", || {
            let db = Connection::open(path).unwrap();
            db.execute_batch("PRAGMA synchronous=FULL").unwrap();
            db
        });
        let point_sql = "SELECT v FROM objects WHERE k=?1";
        timed("sqlite.first", || {
            let value: Vec<u8> = db
                .query_row(point_sql, [self.keys[0].encoded()], |r| r.get(0))
                .unwrap();
            assert_eq!(value, self.values[0]);
        });
        let tx = db.transaction().unwrap();
        let mut point = tx.prepare(point_sql).unwrap();
        let (start, end) = EntityKey::prefix_range(1, 1, NS, b"").unwrap();
        let mut forward = tx
            .prepare("SELECT k,v FROM objects WHERE k>=?1 AND k<?2 ORDER BY k")
            .unwrap();
        let mut reverse = tx
            .prepare("SELECT k,v FROM objects WHERE k>=?1 AND k<?2 ORDER BY k DESC")
            .unwrap();
        for _ in 0..=10 {
            timed("sqlite.point", || {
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
                timed(label, || {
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
        }
    }

    fn compare(&self, native_first: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let native = || self.native(&tmp.path().join("native"));
        let sql = || self.sqlite(&tmp.path().join("sqlite.db"));
        if native_first {
            native();
            sql();
        } else {
            sql();
            native();
        }
    }
}

#[test]
fn embedded_binary_key_parity() {
    Fixture::new(BATCH).compare(true);
}

#[test]
#[ignore = "manual same-volume timing, first window is warmup"]
fn measure_embedded_binary_keys() {
    println!(
        "native strict {} sqlite WAL FULL {} volume {:?}",
        tofu_db::build_info()["source_sha256"],
        rusqlite::version(),
        std::env::temp_dir()
    );
    let fixture = Fixture::new(8192);
    for leg in 0..6 {
        println!("leg {leg}");
        fixture.compare(leg % 2 == 0);
    }
}
