//! Long range walks, cursor progress, OCC and owned-reservation rollback.
use super::*;
use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Vfs};
use std::path::Path;

fn key(index: u16) -> EntityKey {
    EntityKey::new(7, 11, "range-demand", &index.to_be_bytes()).unwrap()
}

fn database_with_vfs() -> (Arc<DeterministicVfs>, EntityDatabase) {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let database = EntityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    (vfs, database)
}

fn database() -> EntityDatabase {
    database_with_vfs().1
}

#[test]
fn both_directions_walk_beyond_retired_leaf_quota_and_find_tail() {
    let database = database();
    let tree = Tree {
        backend: database.writer_engine().unwrap(),
        page_cache: None,
    };
    let mut written = Vec::new();
    let mut leaves = Vec::new();
    for index in 0..1100_u16 {
        let value = match index {
            0 => Some(b"reverse-tail".to_vec()),
            1099 => Some(b"forward-tail".to_vec()),
            _ => None,
        };
        leaves.push(
            tree.store(
                &Page::Leaf(LeafPage::from_entries(vec![(
                    key(index).0,
                    EntityValue { version: 1, value },
                )])),
                &mut written,
            )
            .unwrap(),
        );
    }
    let children: Vec<_> = leaves
        .chunks(64)
        .map(|part| {
            tree.store(
                &Page::Internal(InternalPage::from_children(1, part.to_vec())),
                &mut written,
            )
            .unwrap()
        })
        .collect();
    let root = tree
        .store(
            &Page::Internal(InternalPage::from_children(2, children)),
            &mut written,
        )
        .unwrap()
        .block_id;
    let started = std::time::Instant::now();
    let (forward, forward_leaves) = tree
        .scan(Some(root), key(1).encoded(), key(1100).encoded(), 1, &mut 0)
        .unwrap();
    assert_eq!(forward[0].1.value.as_deref(), Some(&b"forward-tail"[..]));
    assert!(forward_leaves.len() > 1024);
    let (reverse, reverse_leaves) = tree
        .scan_reverse(Some(root), key(0).encoded(), key(1099).encoded(), 1, &mut 0)
        .unwrap();
    assert_eq!(reverse[0].1.value.as_deref(), Some(&b"reverse-tail"[..]));
    assert!(reverse_leaves.len() > 1024);
    eprintln!(
        "range demand: {} forward / {} reverse leaf references, {:?}",
        forward_leaves.len(),
        reverse_leaves.len(),
        started.elapsed()
    );
}

fn seeded_masked_database_with_vfs() -> (Arc<DeterministicVfs>, EntityDatabase) {
    let (vfs, mut database) = database_with_vfs();
    database.set_write_overlay_enabled(false);
    for batch in 0..16_u16 {
        let mut seed = database.begin(7, 11).unwrap();
        for index in batch * 1000..(batch + 1) * 1000 {
            database.put(&mut seed, key(index), vec![19; 8]).unwrap();
        }
        database.commit(seed).unwrap();
    }
    (vfs, database)
}

fn seeded_masked_database() -> EntityDatabase {
    seeded_masked_database_with_vfs().1
}

#[test]
fn masked_prefix_pages_progress_without_row_ceiling_and_keep_late_occ() {
    let mut database = seeded_masked_database();
    for reverse in [false, true] {
        let mut transaction = database.begin(7, 11).unwrap();
        let masked = if reverse {
            2000..16000_u16
        } else {
            0..14000_u16
        };
        for index in masked {
            database.delete(&mut transaction, key(index)).unwrap();
        }
        let started = std::time::Instant::now();
        let rows = if reverse {
            database
                .scan_reverse(&mut transaction, &key(0), &key(16000), 1000)
                .unwrap()
        } else {
            database
                .scan(&mut transaction, &key(0), &key(16000), 1000)
                .unwrap()
        };
        assert_eq!(rows.len(), 1000);
        for (position, (actual, _)) in rows.iter().enumerate() {
            let expected = if reverse {
                1999 - position as u16
            } else {
                14000 + position as u16
            };
            assert_eq!(*actual, key(expected));
        }
        assert!(transaction.range_witnesses.len() >= 15);
        assert!(transaction
            .range_witnesses
            .iter()
            .all(|witness| witness.scan_limit <= MAX_ENTITY_RANGE_ROWS));
        eprintln!(
            "masked range demand: reverse={reverse}, 14000 hidden rows, {} windows, {:?}",
            transaction.range_witnesses.len(),
            started.elapsed()
        );
        let changed = if reverse { 1000 } else { 14999 };
        let mut competing = database.begin(7, 11).unwrap();
        database
            .put(&mut competing, key(changed), b"late change".to_vec())
            .unwrap();
        database.commit(competing).unwrap();
        assert_eq!(
            database.commit(transaction).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            database
                .snapshot_pin_metrics()
                .unwrap()
                .retained_transaction_bytes,
            0
        );
    }
}

#[test]
fn exact_masked_interval_ends_without_invalid_empty_cursor_and_accounts_actual_leaves() {
    let mut database = database();
    database.set_write_overlay_enabled(false);
    let mut seed = database.begin(7, 11).unwrap();
    database.put(&mut seed, key(1), b"value".to_vec()).unwrap();
    database.commit(seed).unwrap();
    for reverse in [false, true] {
        let mut transaction = database.begin(7, 11).unwrap();
        database.delete(&mut transaction, key(1)).unwrap();
        let (start, end) = key(1).exact_range().unwrap();
        let before = transaction.snapshot_pin.retained_transaction_bytes;
        let rows = if reverse {
            database
                .scan_reverse(&mut transaction, &start, &end, 1)
                .unwrap()
        } else {
            database.scan(&mut transaction, &start, &end, 1).unwrap()
        };
        assert!(rows.is_empty());
        assert_eq!(transaction.range_witnesses.len(), 1);
        let witness = &transaction.range_witnesses[0];
        let expected = range_witness_reservation_bytes(
            &witness.start,
            &witness.end,
            witness.leaf_ids.capacity(),
        )
        .unwrap();
        assert_eq!(
            transaction.snapshot_pin.retained_transaction_bytes - before,
            expected
        );
        assert!(
            expected < 4096,
            "small reads must not pre-charge 1024 hypothetical leaves"
        );
    }
    assert_eq!(
        database
            .snapshot_pin_metrics()
            .unwrap()
            .retained_transaction_bytes,
        0
    );
}

#[test]
fn failed_later_window_repays_new_ownership_and_keeps_prior_witnesses() {
    let database = seeded_masked_database();
    let mut transaction = database.begin(7, 11).unwrap();
    database
        .scan(&mut transaction, &key(30000), &key(30001), 1)
        .unwrap();
    let previous_count = transaction.range_witnesses.len();
    for index in 0..14000_u16 {
        database.delete(&mut transaction, key(index)).unwrap();
    }
    let tree = Tree {
        backend: database.backend(),
        page_cache: Some(database.page_cache.as_ref()),
    };
    let (_, leaves) = tree
        .scan(
            transaction.snapshot.root,
            key(0).encoded(),
            key(16000).encoded(),
            1,
            &mut 0,
        )
        .unwrap();
    let first_bytes =
        range_witness_reservation_bytes(key(0).encoded(), key(16000).encoded(), leaves.capacity())
            .unwrap();
    let original = transaction.snapshot_pin.retained_transaction_bytes;
    transaction
        .snapshot_pin
        .reserve_transaction_bytes(usize::MAX - original - first_bytes)
        .unwrap();
    let before = transaction.snapshot_pin.retained_transaction_bytes;
    assert_eq!(
        database
            .scan(&mut transaction, &key(0), &key(16000), 1)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(transaction.range_witnesses.len(), previous_count);
    assert_eq!(transaction.snapshot_pin.retained_transaction_bytes, before);
    assert_eq!(
        database
            .snapshot_pin_metrics()
            .unwrap()
            .retained_transaction_bytes,
        before
    );
    drop(transaction);
    assert_eq!(
        database
            .snapshot_pin_metrics()
            .unwrap()
            .retained_transaction_bytes,
        0
    );
    assert!(range_witness_reservation_bytes(&[], &[], usize::MAX).is_err());
}

#[test]
fn source_io_failure_repays_window_ownership_without_changing_prior_reads() {
    let (vfs, database) = seeded_masked_database_with_vfs();
    database
        .writer_engine()
        .unwrap()
        .block_store()
        .flush_pending()
        .unwrap();
    database.set_page_cache_capacity_bytes(0).unwrap();
    database
        .writer_engine()
        .unwrap()
        .block_store()
        .set_cache_capacity_bytes(0)
        .unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    database
        .scan(&mut transaction, &key(30000), &key(30001), 1)
        .unwrap();
    for index in 0..14000_u16 {
        database.delete(&mut transaction, key(index)).unwrap();
    }
    let before = transaction.snapshot_pin.retained_transaction_bytes;
    let previous_count = transaction.range_witnesses.len();
    vfs.arm_fault(None).unwrap();
    let tree = Tree {
        backend: database.backend(),
        page_cache: None,
    };
    tree.scan(
        transaction.snapshot.root,
        key(0).encoded(),
        key(16000).encoded(),
        1,
        &mut 0,
    )
    .unwrap();
    let first_window_io = vfs.trace().unwrap().len();
    assert!(first_window_io > 0);
    vfs.arm_fault(Some(FaultRule {
        operation_number: (first_window_io + 1) as u64,
        action: FaultAction::ErrorBefore(io::ErrorKind::Other),
    }))
    .unwrap();
    assert_eq!(
        database
            .scan(&mut transaction, &key(0), &key(16000), 1)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Other
    );
    assert_eq!(transaction.range_witnesses.len(), previous_count);
    assert_eq!(transaction.snapshot_pin.retained_transaction_bytes, before);
    vfs.arm_fault(None).unwrap();
    drop(transaction);
    assert_eq!(
        database
            .snapshot_pin_metrics()
            .unwrap()
            .retained_transaction_bytes,
        0
    );
}

#[test]
fn cold_streamed_leaves_keep_order_across_windows_and_stop_on_visitor_error() {
    use std::ops::ControlFlow;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cold");
    let mut db = EntityDatabase::initialize(&path).unwrap();
    let count = (2 * MAX_ENTITY_RANGE_ROWS + 1) as u16;
    let mut tx = db.begin(7, 11).unwrap();
    for i in 0..count {
        db.put(&mut tx, key(i), i.to_be_bytes().repeat(128))
            .unwrap();
    }
    db.commit(tx).unwrap();
    db.checkpoint().unwrap();
    drop(db);
    for direction in [ScanDirection::Forward, ScanDirection::Reverse] {
        let db = EntityDatabase::open(&path).unwrap();
        let snapshot = db.begin_read(7, 11).unwrap();
        let mut seen = 0;
        snapshot
            .scan_prefix(&db, "range-demand", b"", direction, |k, value| {
                let i = if direction == ScanDirection::Forward {
                    seen
                } else {
                    count - seen - 1
                };
                assert_eq!(k, i.to_be_bytes());
                assert_eq!(value, i.to_be_bytes().repeat(128));
                seen += 1;
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(seen, count);
        drop(snapshot);
        drop(db);
        let db = EntityDatabase::open(&path).unwrap();
        let snapshot = db.begin_read(7, 11).unwrap();
        let mut seen = 0;
        let error = snapshot
            .scan_prefix(&db, "range-demand", b"", direction, |_, _| {
                seen += 1;
                if seen == MAX_ENTITY_RANGE_ROWS + 1 {
                    return Err(io::Error::other("stop after first window"));
                }
                Ok(ControlFlow::Continue(()))
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "stop after first window");
        assert_eq!(seen, MAX_ENTITY_RANGE_ROWS + 1);
    }
}

#[test]
fn streaming_prefix_preserves_binary_boundaries_order_and_early_exit() {
    use std::ops::ControlFlow;
    let mut db = database();
    db.set_write_overlay_enabled(false);
    let binary = |raw: &[u8]| EntityKey::new(7, 11, "binary", raw).unwrap();
    let mut expected = BTreeMap::new();
    let mut tx = db.begin(7, 11).unwrap();
    db.put(&mut tx, binary(&[254]), vec![42]).unwrap();
    for n in 0..(2 * MAX_ENTITY_RANGE_ROWS + 7) as u16 {
        let k = [vec![255], n.to_be_bytes().to_vec()].concat();
        db.put(&mut tx, binary(&k), k.clone()).unwrap();
        expected.insert(k.clone(), k);
    }
    db.commit(tx).unwrap();
    db.set_write_overlay_enabled(true);
    let mut tx = db.begin(7, 11).unwrap();
    for (n, k) in expected.clone().keys().enumerate() {
        if n % 3 == 0 {
            db.delete(&mut tx, binary(k)).unwrap();
            expected.remove(k);
        } else if n % 5 == 0 {
            db.put(&mut tx, binary(k), Vec::new()).unwrap();
            expected.insert(k.clone(), vec![]);
        }
    }
    for k in [vec![255], vec![255, 0], vec![255, 0, 0, 0], vec![255, 255]] {
        expected.insert(k.clone(), vec![9]);
        db.put(&mut tx, binary(&k), vec![9]).unwrap();
    }
    db.commit(tx).unwrap();
    let read = db.begin_read(7, 11).unwrap();
    let mut expected: Vec<_> = expected.into_iter().collect();
    for direction in [ScanDirection::Forward, ScanDirection::Reverse] {
        let mut rows = Vec::new();
        read.scan_prefix(&db, "binary", &[255], direction, |k, v| {
            rows.push((k.to_vec(), v.to_vec()));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
        assert_eq!(rows, expected);
        let mut count = 0;
        read.scan_prefix(&db, "binary", &[255], direction, |k, v| {
            count += 1;
            assert_eq!((k, v), (expected[0].0.as_slice(), expected[0].1.as_slice()));
            Ok(ControlFlow::Break(()))
        })
        .unwrap();
        assert_eq!(count, 1);
        expected.reverse();
    }
    let err = read
        .scan_prefix(&db, "binary", &[], ScanDirection::Forward, |_, _| {
            Err(io::Error::other("consumer stopped"))
        })
        .unwrap_err();
    assert_eq!(err.to_string(), "consumer stopped");
    assert_eq!(
        db.snapshot_pin_metrics()
            .unwrap()
            .retained_transaction_bytes,
        0
    );
}

#[test]
fn physical_range_validation_precedes_both_walks_even_without_a_root() {
    let db = database();
    let tree = db.cow_tree();
    for (start, end, limit) in [(1, 1, 1), (2, 1, 1), (1, 2, 0)] {
        let (start, end) = (key(start), key(end));
        let mut dead = 0;
        let forward = tree
            .scan(None, start.encoded(), end.encoded(), limit, &mut dead)
            .err()
            .unwrap();
        let reverse = tree
            .scan_reverse(None, start.encoded(), end.encoded(), limit, &mut dead)
            .err()
            .unwrap();
        assert_eq!(forward.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(reverse.kind(), forward.kind());
        assert_eq!(reverse.to_string(), forward.to_string());
        assert_eq!(dead, 0);
    }
}

#[test]
fn base_tombstones_do_not_end_a_mounted_scan_before_its_first_visible_row() {
    let db = database();
    let tree = db.cow_tree();
    let store_leaf = |entries| {
        tree.store(
            &Page::Leaf(LeafPage::from_entries(entries)),
            &mut Vec::new(),
        )
        .unwrap()
        .block_id
    };
    let mounted = store_leaf(
        (0..5)
            .map(|i| {
                (
                    key(i).0,
                    EntityValue {
                        version: 1,
                        value: Some(vec![i as u8]),
                    },
                )
            })
            .collect(),
    );
    let base = store_leaf(
        [0, 1, 3, 4]
            .into_iter()
            .map(|i| {
                (
                    key(i).0,
                    EntityValue {
                        version: 2,
                        value: None,
                    },
                )
            })
            .collect(),
    );
    let root = tree
        .store_directory(
            &RootDirectory {
                base_root: Some(base),
                materialized: None,
                mounts: vec![RangeMount {
                    start: key(0).0,
                    end: key(5).0,
                    root: mounted,
                }],
            },
            &mut Vec::new(),
        )
        .unwrap();
    for reverse in [false, true] {
        let (rows, leaves) = if reverse {
            tree.scan_reverse(Some(root), key(0).encoded(), key(5).encoded(), 1, &mut 0)
        } else {
            tree.scan(Some(root), key(0).encoded(), key(5).encoded(), 1, &mut 0)
        }
        .unwrap();
        assert_eq!(rows.len(), 1, "reverse={reverse}");
        assert_eq!(rows[0].0, key(2).0);
        assert_eq!(rows[0].1.value.as_deref(), Some(&[2][..]));
        assert!(leaves.contains(&base) && leaves.contains(&mounted));
    }
}

#[test]
fn three_way_merge_matches_ordered_map_across_partial_and_full_windows() {
    let mut db = database();
    let mut expected = BTreeMap::new();
    db.set_write_overlay_enabled(false);
    let mut tx = db.begin(7, 11).unwrap();
    for layer in 0..3u8 {
        for i in 0..3300u16 {
            let applies = match layer {
                0 => i % 2 == 0,
                1 => i % 3 == 0,
                _ => i % 5 == 0,
            };
            if !applies {
                continue;
            }
            if (i + u16::from(layer)) % 7 == 0 {
                db.delete(&mut tx, key(i)).unwrap();
                expected.remove(&key(i));
            } else {
                let v = vec![layer, i as u8];
                db.put(&mut tx, key(i), v.clone()).unwrap();
                expected.insert(key(i), v);
            }
        }
        if layer != 2 {
            db.commit(tx).unwrap();
            db.set_write_overlay_enabled(true);
            tx = db.begin(7, 11).unwrap();
        }
    }
    for (low, high) in [
        (0, 3300),
        (1, 2100),
        (997, 3001),
        (3150, 4000),
        (4000, 4001),
    ] {
        for reverse in [false, true] {
            let mut all: Vec<_> = expected
                .range(key(low)..key(high))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if reverse {
                all.reverse();
            }
            for limit in [1, 2, MAX_ENTITY_RANGE_ROWS] {
                let rows = if reverse {
                    db.scan_reverse(&mut tx, &key(low), &key(high), limit)
                } else {
                    db.scan(&mut tx, &key(low), &key(high), limit)
                }
                .unwrap();
                assert_eq!(rows, all[..limit.min(all.len())]);
            }
        }
    }
}
