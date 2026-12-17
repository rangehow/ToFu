//! Read each existing key, update even keys and delete odd ones. Check
//! staged changes and the complete state after closing and reopening.
use super::{Fixture, Samples, BATCH, SELECT};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::time::Instant;
use tofu_db::entity::{EntityDatabase, EntityKey};

impl Fixture {
    fn change_batches(&self) -> impl Iterator<Item = &[usize]> {
        // The odd stride also permutes the lower half modulo the row count.
        self.lookups[..self.values.len()].chunks(BATCH)
    }

    fn change(&self, lookup: usize) -> (&EntityKey, &Vec<u8>, Option<&Vec<u8>>) {
        let i = lookup % self.values.len();
        let replacement = i.is_multiple_of(2).then(|| &self.values[i + 1]);
        (&self.keys[i], &self.values[i], replacement)
    }

    fn verify_pairs(&self, mut get: impl FnMut(&EntityKey) -> Option<Vec<u8>>) {
        for i in (0..self.values.len()).step_by(2) {
            assert_eq!(get(&self.keys[i]).as_ref(), Some(&self.values[i + 1]));
            assert_eq!(get(&self.keys[i + 1]), None);
        }
    }

    pub(super) fn native_mixed(&self, mut db: EntityDatabase, path: &Path, samples: &mut Samples) {
        assert_eq!(
            db.writer_engine_mut().unwrap().wal_durability(),
            tofu_db::wal::WalDurability::Strict
        );
        let start = Instant::now();
        samples.batches(
            "native.mixed",
            "native.mixed_batch",
            self.change_batches(),
            |batch| {
                let mut tx = db.begin(1, 1).unwrap();
                for &lookup in batch {
                    let (key, before, after) = self.change(lookup);
                    assert_eq!(db.get(&mut tx, key).unwrap().as_ref(), Some(before));
                    match after {
                        Some(replacement) => {
                            db.put(&mut tx, key.clone(), replacement.clone()).unwrap()
                        }
                        None => db.delete(&mut tx, key.clone()).unwrap(),
                    }
                    assert_eq!(db.get(&mut tx, key).unwrap().as_ref(), after);
                }
                db.commit(tx).unwrap();
            },
        );
        drop(db);
        let db = EntityDatabase::open(path).unwrap();
        let read = db.begin_read(1, 1).unwrap();
        self.verify_pairs(|key| read.get(&db, key).unwrap());
        samples.elapsed("native.mixed_to_verified", start);
    }

    pub(super) fn sqlite_mixed(&self, mut db: Connection, path: &Path, samples: &mut Samples) {
        let mode: String = db
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        let sync: i64 = db
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        assert_eq!(sync, 2);
        let start = Instant::now();
        samples.batches(
            "sqlite.mixed",
            "sqlite.mixed_batch",
            self.change_batches(),
            |batch| {
                let tx = db.transaction().unwrap();
                {
                    let mut read = tx.prepare_cached(SELECT).unwrap();
                    let mut update = tx
                        .prepare_cached("UPDATE objects SET v=?2 WHERE k=?1")
                        .unwrap();
                    let mut delete = tx.prepare_cached("DELETE FROM objects WHERE k=?1").unwrap();
                    for &lookup in batch {
                        let (key, before, after) = self.change(lookup);
                        let mut get = || {
                            read.query_row([key.encoded()], |r| r.get::<_, Vec<u8>>(0))
                                .optional()
                                .unwrap()
                        };
                        assert_eq!(get().as_ref(), Some(before));
                        let rows = match after {
                            Some(replacement) => {
                                update.execute(params![key.encoded(), replacement])
                            }
                            None => delete.execute([key.encoded()]),
                        }
                        .unwrap();
                        assert_eq!(rows, 1);
                        assert_eq!(get().as_ref(), after);
                    }
                }
                tx.commit().unwrap();
            },
        );
        db.close().unwrap();
        let mut db = Connection::open(path).unwrap();
        db.execute_batch("PRAGMA synchronous=FULL").unwrap();
        let tx = db.transaction().unwrap();
        let mut read = tx.prepare(SELECT).unwrap();
        self.verify_pairs(|key| {
            read.query_row([key.encoded()], |r| r.get(0))
                .optional()
                .unwrap()
        });
        samples.elapsed("sqlite.mixed_to_verified", start);
    }
}
