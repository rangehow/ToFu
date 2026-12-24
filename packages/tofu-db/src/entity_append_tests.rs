use super::*;
use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Operation};
use std::path::Path;

const HOME: &str = "/store";
const ROWS: u32 = 128;

fn key(i: u32) -> EntityKey {
    let bytes = i.to_be_bytes();
    EntityKey::new(7, 11, "items", if i == 0 { &[] } else { &bytes }).unwrap()
}

fn value(i: u32) -> Vec<u8> {
    let mut bytes = vec![0; 128];
    blake3::Hasher::new()
        .update(&i.to_be_bytes())
        .finalize_xof()
        .fill(&mut bytes);
    bytes
}

fn fixture() -> (Arc<DeterministicVfs>, EntityDatabase) {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new(HOME)).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut db = EntityDatabase::initialize_with_vfs(Path::new(HOME), vfs.clone()).unwrap();
    db.set_write_overlay_enabled(true);
    (vfs, db)
}

fn batch(db: &EntityDatabase, start: u32) -> EntityTransaction {
    let mut tx = db.begin(7, 11).unwrap();
    for i in (start..start + ROWS).rev() {
        db.put(&mut tx, key(i), value(i)).unwrap();
    }
    tx
}

fn verify(db: &EntityDatabase, count: u32) {
    let read = db.begin_read(7, 11).unwrap();
    for i in 0..count {
        assert_eq!(read.get(db, &key(i)).unwrap(), Some(value(i)));
    }
    assert_eq!(read.get(db, &key(count)).unwrap(), None);
}

#[test]
fn append_rejects_inconsistent_rightmost_child_witness() {
    let (_, mut db) = fixture();
    db.commit(batch(&db, 0)).unwrap();
    let tree = db.cow_tree();
    let root = tree.load_node(db.root.unwrap()).unwrap();
    let RootNode::Page(Page::Internal(parent)) = &*root else {
        panic!("multi-page batch must have an internal root");
    };
    let tx = batch(&db, ROWS);
    for wrong_key in [true, false] {
        let mut level = parent.level;
        let mut children: Vec<_> = (0..parent.len()).map(|i| parent.child_at(i)).collect();
        if wrong_key {
            children.last_mut().unwrap().lower_bound.push(0);
        } else {
            level += 1;
        }
        // Valid page encoding and content ID, invalid edge to a real child.
        let malformed = tree
            .store(
                &Page::Internal(InternalPage::from_children(level, children)),
                &mut Vec::new(),
            )
            .unwrap();
        let err = tree
            .append_new_leaves(Some(malformed.block_id), &tx.writes, 2)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}

#[test]
fn appends_carry_each_new_value_only_once_across_internal_splits() {
    let (vfs, mut db) = fixture();
    db.commit(batch(&db, 0)).unwrap();
    let pinned = db.begin_read(7, 11).unwrap();
    let mut stale = batch(&db, ROWS);
    assert_eq!(
        db.get(&mut stale, &key(ROWS - 1)).unwrap(),
        Some(value(ROWS - 1))
    );
    for n in 1..32 {
        assert_eq!(db.commit(batch(&db, n * ROWS)).unwrap(), u64::from(n + 1));
    }
    assert!(!db.overlay_has_entries().unwrap());
    assert_eq!(
        db.commit(stale).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(pinned.get(&db, &key(0)).unwrap(), Some(value(0)));
    assert_eq!(pinned.get(&db, &key(ROWS)).unwrap(), None);
    let mut seen = BTreeMap::new();
    for tx in db.writer_engine().unwrap().committed_transactions() {
        assert!(is_complete_root_record(&tx.envelope.inline_payload));
        crate::transaction::TransactionEnvelope::visit_carried(
            &tx.encoded_envelope,
            &mut |_, _, bytes| {
                if let Page::Leaf(leaf) = Page::decode(bytes)? {
                    for (key, version, value) in leaf.iter() {
                        assert_eq!(version, tx.sequence);
                        assert!(seen.insert(key.to_vec(), value.unwrap().to_vec()).is_none());
                    }
                }
                Ok(())
            },
        )
        .unwrap();
    }
    assert_eq!(seen.len(), (32 * ROWS) as usize);
    for i in 0..32 * ROWS {
        assert_eq!(seen.get(key(i).encoded()), Some(&value(i)));
    }
    assert_eq!(db.checkpoint().unwrap(), 32);
    verify(
        &EntityDatabase::open_with_vfs(Path::new(HOME), Arc::new(vfs.fork_durable().unwrap()))
            .unwrap(),
        32 * ROWS,
    );
    assert_eq!(pinned.get(&db, &key(ROWS)).unwrap(), None);
}

#[test]
fn overlap_deletes_and_unmerged_suffix_keep_overlay_semantics() {
    let (vfs, mut db) = fixture();
    db.commit(batch(&db, 0)).unwrap();
    let old = db.begin_read(7, 11).unwrap();
    let mut tx = batch(&db, ROWS - 1);
    db.put(&mut tx, key(ROWS - 1), value(0)).unwrap();
    db.commit(tx).unwrap();
    assert!(db.overlay_has_entries().unwrap());
    db.merge_overlay_fully().unwrap();
    let mut tx = batch(&db, 2 * ROWS);
    db.delete(&mut tx, key(2 * ROWS + 1)).unwrap();
    db.delete(&mut tx, key(0)).unwrap();
    db.commit(tx).unwrap();
    db.commit(batch(&db, 3 * ROWS)).unwrap();
    assert!(db.overlay_has_entries().unwrap());
    assert_eq!(old.get(&db, &key(0)).unwrap(), Some(value(0)));
    assert_eq!(old.get(&db, &key(ROWS - 1)).unwrap(), Some(value(ROWS - 1)));
    let reopened =
        EntityDatabase::open_with_vfs(Path::new(HOME), Arc::new(vfs.fork_durable().unwrap()))
            .unwrap();
    let read = reopened.begin_read(7, 11).unwrap();
    for i in 0..4 * ROWS {
        let expected = if [0, 2 * ROWS - 1, 2 * ROWS + 1].contains(&i) {
            None
        } else if i == ROWS - 1 {
            Some(value(0))
        } else {
            Some(value(i))
        };
        assert_eq!(read.get(&reopened, &key(i)).unwrap(), expected);
    }
}

#[test]
fn append_faults_recover_only_complete_roots() {
    fn seed() -> (Arc<DeterministicVfs>, EntityDatabase) {
        let (vfs, mut db) = fixture();
        db.commit(batch(&db, 0)).unwrap();
        (vfs, db)
    }
    let (vfs, mut db) = seed();
    vfs.arm_fault(None).unwrap();
    db.commit(batch(&db, ROWS)).unwrap();
    let trace = vfs.trace().unwrap();
    assert!(trace.contains(&Operation::Write));
    for (offset, op) in trace.into_iter().enumerate() {
        let mut actions = vec![FaultAction::ErrorBefore(io::ErrorKind::Other)];
        match op {
            Operation::Write => actions.push(FaultAction::ShortWrite(7)),
            Operation::SyncData | Operation::SyncAll | Operation::SyncDirectory => {
                actions.push(FaultAction::DropSync)
            }
            _ => {}
        }
        for action in actions {
            let (vfs, mut db) = seed();
            vfs.arm_fault(Some(FaultRule {
                operation_number: offset as u64 + 1,
                action,
            }))
            .unwrap();
            let attempt = db.commit(batch(&db, ROWS));
            let reopened = EntityDatabase::open_with_vfs(
                Path::new(HOME),
                Arc::new(vfs.fork_durable().unwrap()),
            )
            .unwrap();
            match reopened.current_snapshot().sequence {
                1 => {
                    assert!(attempt.is_err() || matches!(action, FaultAction::DropSync));
                    verify(&reopened, ROWS);
                }
                2 => verify(&reopened, ROWS * 2),
                n => panic!("unexpected sequence {n}"),
            }
        }
    }
}

#[test]
fn single_leaf_and_small_compressed_batches_remain_deferred() {
    for single in [true, false] {
        let (_, mut db) = fixture();
        let mut tx = db.begin(7, 11).unwrap();
        if single {
            let mut wide = vec![0; MAX_ENTITY_INLINE_VALUE_BYTES];
            blake3::Hasher::new().finalize_xof().fill(&mut wide);
            db.put(&mut tx, key(0), wide).unwrap();
        } else {
            for i in 0..ROWS {
                db.put(&mut tx, key(i), vec![0; 128]).unwrap();
            }
        }
        let delta = crate::entity_overlay::encode_overlay_delta(&tx.writes);
        assert_eq!(delta.len() > PAGE_PACK_TARGET_BYTES, single);
        db.commit(tx).unwrap();
        assert!(db.overlay_has_entries().unwrap());
        db.merge_overlay_fully().unwrap();
    }
}

#[test]
fn new_right_siblings_conflict_with_a_stale_empty_range() {
    let (_, mut db) = fixture();
    db.commit(batch(&db, 0)).unwrap();
    let mut stale = db.begin(7, 11).unwrap();
    assert!(db
        .scan(&mut stale, &key(ROWS), &key(ROWS * 2), 1)
        .unwrap()
        .is_empty());
    db.put(&mut stale, key(1), vec![0]).unwrap();
    db.commit(batch(&db, ROWS)).unwrap();
    assert_eq!(
        db.commit(stale).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    verify(&db, 2 * ROWS);
}

#[test]
fn appended_root_waits_for_acknowledgement() {
    let (vfs, mut db) = fixture();
    let barrier = crate::wal::WalBarrierShared::buffered_for_test(1 << 20);
    db.writer_engine_mut()
        .unwrap()
        .attach_wal_barrier(&barrier)
        .unwrap();
    let view = db.enable_published_queries().unwrap();
    db.commit(batch(&db, 0)).unwrap();
    barrier.sync_for_test(vfs.as_ref()).unwrap();
    let old = view.try_build().unwrap().unwrap();
    db.commit(batch(&db, ROWS)).unwrap();
    verify(&view.try_build().unwrap().unwrap(), ROWS);
    verify(
        &EntityDatabase::open_with_vfs(Path::new(HOME), Arc::new(vfs.fork_durable().unwrap()))
            .unwrap(),
        ROWS,
    );
    barrier.sync_for_test(vfs.as_ref()).unwrap();
    verify(&view.try_build().unwrap().unwrap(), 2 * ROWS);
    verify(&old, ROWS);
}

#[test]
fn disjoint_literal_heavy_appends_skip_overlay_compression_but_overlaps_keep_it() {
    use crate::entity_overlay::take_compressor_for_test;
    let (_, mut db) = fixture();
    take_compressor_for_test();
    let mut tx = batch(&db, 0);
    db.delete(&mut tx, key(1)).unwrap();
    db.put(&mut tx, key(1), value(1)).unwrap();
    db.commit(tx).unwrap();
    assert!(!take_compressor_for_test());
    assert!(!db.overlay_has_entries().unwrap());
    db.commit(batch(&db, ROWS - 1)).unwrap();
    assert!(take_compressor_for_test());
    assert!(db.overlay_has_entries().unwrap());
    verify(&db, 2 * ROWS - 1);
}

#[test]
fn repeated_overwrites_preserve_admission_shape_and_pin_bytes() {
    let (_, db) = fixture();
    let mut tx = db.begin(7, 11).unwrap();
    let base = db
        .snapshot_pin_metrics()
        .unwrap()
        .retained_transaction_bytes;
    for i in 0..(ROWS * 3) {
        let k = key((i * 73) % ROWS);
        match i % 5 {
            0 | 1 => db.delete(&mut tx, k).unwrap(),
            2 => db.put(&mut tx, k, Vec::new()).unwrap(),
            3 => db
                .put(&mut tx, k, vec![0; MAX_ENTITY_INLINE_VALUE_BYTES])
                .unwrap(),
            _ => db.put(&mut tx, k, value(i)).unwrap(),
        }
        let delta = 4 + tx
            .writes
            .iter()
            .map(|(k, v)| overlay_write_bytes(k.len(), v.as_ref().map(Vec::len)))
            .sum::<usize>();
        let reserved = tx
            .writes
            .iter()
            .map(|(k, v)| write_reservation_bytes(k, v.as_deref()))
            .sum::<usize>();
        let shape = tx.commit_shape();
        assert_eq!(shape.delta_bytes, delta);
        assert_eq!(
            shape.fits_overlay_envelope,
            delta_fits_overlay_envelope(delta)
        );
        assert_eq!(
            db.snapshot_pin_metrics()
                .unwrap()
                .retained_transaction_bytes,
            base + reserved
        );
    }
    drop(tx);
    assert_eq!(
        db.snapshot_pin_metrics()
            .unwrap()
            .retained_transaction_bytes,
        0
    );
}
