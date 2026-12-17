//! First ordered scan and warm reopens of a fully checkpointed store.
use super::{Fixture, Samples, NS};
use rusqlite::Connection;
use std::path::Path;
use std::time::Instant;
use tofu_db::entity::{EntityDatabase, ScanDirection};

impl Fixture {
    pub(super) fn scan_native_checkpoint(&self, db: &EntityDatabase, rows: usize) {
        let read = db.begin_read(1, 1).unwrap();
        let mut n = 0;
        read.scan_prefix(db, NS, &[], ScanDirection::Forward, |k, v| {
            self.check_row(n, false, k, v);
            n += 1;
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap();
        assert_eq!(n, rows);
    }

    pub(super) fn scan_sqlite_checkpoint(&self, db: &Connection, expected: usize) {
        let mut scan = db.prepare("SELECT k,v FROM objects ORDER BY k").unwrap();
        let mut rows = scan.query([]).unwrap();
        let mut n = 0;
        while let Some(row) = rows.next().unwrap() {
            assert_eq!(
                row.get_ref(0).unwrap().as_blob().unwrap(),
                self.keys[n].encoded()
            );
            assert_eq!(row.get_ref(1).unwrap().as_blob().unwrap(), self.values[n]);
            n += 1;
        }
        assert_eq!(n, expected);
    }
}

impl Samples {
    pub(super) fn warm_reopens<D>(
        &mut self,
        (opened, read, closed): (&'static str, &'static str, &'static str),
        open: impl Fn() -> D,
        first: impl Fn(&D),
        close: impl Fn(D),
    ) {
        for _ in 0..10 {
            let start = Instant::now();
            let db = self.timed(opened, &open);
            first(&db);
            self.elapsed(read, start);
            close(db);
            self.elapsed(closed, start);
        }
    }
}

// Measure retained file lengths only after the last close. Walking the
// directories between checkpoint and reopen would prime metadata caches.
pub(super) fn directory_bytes(path: &Path) -> u64 {
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                directory_bytes(&entry.path())
            } else {
                assert!(metadata.is_file());
                metadata.len()
            }
        })
        .sum()
}

#[test]
fn footprint_includes_nested_files_and_sidecars_only_in_the_selected_store() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    std::fs::create_dir_all(store.join("blocks")).unwrap();
    std::fs::write(store.join("data"), [0; 11]).unwrap();
    std::fs::write(store.join("data-wal"), [0; 7]).unwrap();
    std::fs::write(store.join("blocks/page"), [0; 13]).unwrap();
    std::fs::write(tmp.path().join("other"), [0; 17]).unwrap();
    assert_eq!(directory_bytes(&store), 31);
}
