/// Opt-in observer-cost check (docs/STORAGE_PERFORMANCE_CHARTER.md, same
/// binary off/on/on/off): every foreground commit runs inside an
/// attributed hold, so it pays the commit-shape observation. This times
/// that observation directly on an OCR-sized write set (1,600 posting-
/// shaped puts, just inside the overlay envelope), then whole commits
/// outside (off) and inside (on) an attributed hold. Run with
/// `cargo test --lib -- --ignored --nocapture commit_shape_observer_cost`.
#[test]
#[ignore = "opt-in observer-cost measurement"]
fn commit_shape_observer_cost() {
    const WRITES: usize = 1_600;
    const ROUNDS: usize = 40;
    const SHAPES: usize = 2_000;
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.set_write_overlay_for_test(true);
    let build = |database: &AuthorityDatabase, round: usize| {
        let mut transaction = database.begin(7, 11).unwrap();
        for index in 0..WRITES {
            let key = crate::entity::EntityKey::new(
                7,
                11,
                "knowledge_terms",
                format!("t{index:05}d{round:032}").as_bytes(),
            )
            .unwrap();
            database
                .entity_put(&mut transaction, key, vec![7; 38])
                .unwrap();
        }
        transaction
    };
    let transaction = build(&database, 0);
    let shape = transaction.entity.commit_shape();
    assert!(
        shape.fits_overlay_envelope && shape.writes == WRITES,
        "{shape:?}"
    );
    let token = crate::request_profile::begin_hold().unwrap();
    let started = std::time::Instant::now();
    for _ in 0..SHAPES {
        let shape = std::hint::black_box(&transaction).entity.commit_shape();
        crate::request_profile::note_entity_commit(shape, true);
    }
    let shape_nanos = started.elapsed().as_nanos() as f64 / SHAPES as f64;
    crate::request_profile::finish_hold(token, 1, false);
    drop(transaction);
    let mut blocks = Vec::new();
    for (block, attributed) in [false, true, true, false].into_iter().enumerate() {
        let mut nanos = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let transaction = build(&database, 1 + block * ROUNDS + round);
            let token = attributed.then(|| crate::request_profile::begin_hold().unwrap());
            let started = std::time::Instant::now();
            database.commit(transaction).unwrap();
            nanos.push(started.elapsed().as_nanos() as u64);
            if let Some(token) = token {
                crate::request_profile::finish_hold(token, 1, true);
            }
            database.merge_entity_overlay_fully().unwrap();
        }
        nanos.sort_unstable();
        blocks.push(format!(
            "{}:median_us={:.0},mean_us={:.0}",
            if attributed { "on" } else { "off" },
            nanos[ROUNDS / 2] as f64 / 1e3,
            nanos.iter().sum::<u64>() as f64 / ROUNDS as f64 / 1e3
        ));
    }
    eprintln!("commit_shape_observer_cost writes={WRITES} delta_bytes={} shape_and_note_ns={shape_nanos:.0} commits {}",
            shape.delta_bytes, blocks.join(" "));
}

#[test]
fn authority_gc_defers_while_a_read_replica_pin_is_active() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    database
        .entity_put(
            &mut transaction,
            crate::entity::EntityKey::new(7, 11, "conversation", b"k").unwrap(),
            b"v".to_vec(),
        )
        .unwrap();
    database.commit(transaction).unwrap();

    let replica = database.build_read_replica().unwrap();
    let error = database
        .begin_garbage_collection(
            crate::authority_gc::AuthorityGarbageCollectionBudget::conservative(),
        )
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    drop(replica);
    database
        .begin_garbage_collection(
            crate::authority_gc::AuthorityGarbageCollectionBudget::conservative(),
        )
        .unwrap()
        .finish()
        .unwrap();
}

use super::*;

#[test]
fn configure_write_path_budgets_applies_probe_derived_values() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_write_path_budgets(
            64 * 1024 * 1024,
            40 * 1024 * 1024,
            32 * 1024 * 1024,
            256 * 1024 * 1024,
        )
        .unwrap();
    assert_eq!(database.entities.overlay_budget_bytes, 64 * 1024 * 1024);
    assert_eq!(
        database.entities.overlay_wal_watermark_bytes,
        40 * 1024 * 1024
    );
    assert_eq!(
        database
            .entities
            .writer_engine()
            .unwrap()
            .checkpoint_materialize_batch_bytes,
        32 * 1024 * 1024
    );
    // Out-of-range values keep the consumer-side validation behavior.
    assert_eq!(
        database
            .configure_write_path_budgets(64 * 1024 * 1024, 40 * 1024 * 1024, 0, 0)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn conversation_notice_budget_coalesces_and_rejects_excess_keys() {
    let directory = tempfile::tempdir().unwrap();
    let database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    transaction.note_conversation_commit("one", 4).unwrap();
    transaction.note_conversation_commit("one", 2).unwrap();
    transaction.note_conversation_commit("one", 9).unwrap();
    assert_eq!(transaction.conversation_notices["one"], 9);
    for index in 1..crate::generated_storage_v2::MAX_COMMIT_NOTICE_KEYS {
        transaction
            .note_conversation_commit(&format!("key-{index}"), 1)
            .unwrap();
    }
    assert_eq!(
        transaction
            .note_conversation_commit("overflow", 1)
            .unwrap_err()
            .kind(),
        io::ErrorKind::OutOfMemory
    );
    transaction.note_conversation_commit("one", 10).unwrap();
    assert_eq!(
        transaction.conversation_notices.len(),
        crate::generated_storage_v2::MAX_COMMIT_NOTICE_KEYS
    );
    assert!(transaction
        .note_conversation_commit(
            &"x".repeat(crate::generated_storage_v2::MAX_COMMIT_NOTICE_KEY_BYTES + 1),
            1
        )
        .is_err());
}

use crate::logical_outbox::decode_logical_outbox_family_record;
use crate::transaction::decode_family_records;
use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, OpenRequest, Operation, Vfs};

fn entity_key(name: &[u8]) -> EntityKey {
    EntityKey::new(7, 11, "semantic", name).unwrap()
}

fn stream_key(name: &[u8]) -> StreamKey {
    StreamKey::new(7, 11, "semantic", name).unwrap()
}

fn event(value: u8) -> StreamEvent {
    StreamEvent::new(value as i64, "updated", vec![value; 32]).unwrap()
}

fn outbox_capture(payload: Vec<u8>, command_id: Option<&str>) -> LogicalOutboxCapture {
    LogicalOutboxCapture {
        schema_version: 57,
        registry_version: 37,
        operation: "artifact.create".to_owned(),
        request_id: "request-1".to_owned(),
        request_digest: [6; 32],
        command_id: command_id.map(str::to_owned),
        committed_at_ms: 4_000,
        clear_payload: payload,
    }
}

fn prepared_simulated_vfs() -> Arc<DeterministicVfs> {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    vfs.arm_fault(None).unwrap();
    vfs
}

fn commit_simulated_outbox(database: &mut AuthorityDatabase) -> io::Result<()> {
    database.configure_logical_outbox(&[31; 32], 1024 * 1024, 128 * 1024)?;
    let mut transaction = database.begin(7, 11)?;
    database.entity_put(
        &mut transaction,
        entity_key(b"artifact"),
        b"created".to_vec(),
    )?;
    database.logical_outbox_capture(
        &mut transaction,
        outbox_capture(b"transaction IR".to_vec(), Some("command-1")),
    )?;
    database.commit(transaction)?;
    Ok(())
}

fn assert_recovered_outbox_prefix(vfs: Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[31; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let sequence = recovered
        .entities
        .writer_engine()
        .unwrap()
        .state()
        .durable_sequence;
    assert!(sequence <= 1);
    let mut inspect = recovered.begin(7, 11).unwrap();
    let entity = recovered
        .entity_get(&mut inspect, &entity_key(b"artifact"))
        .unwrap();
    let pending = recovered.logical_outbox_pending(7, 11, 1).unwrap();
    match sequence {
        0 => {
            assert_eq!(entity, None);
            assert!(pending.is_empty());
        }
        1 => {
            assert_eq!(entity, Some(b"created".to_vec()));
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].record.identity.sequence, 1);
        }
        _ => unreachable!(),
    }
}

fn simulated_database_with_pending_outbox(
    vfs: Arc<DeterministicVfs>,
) -> (AuthorityDatabase, [u8; 32]) {
    let mut database =
        AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    vfs.arm_fault(None).unwrap();
    commit_simulated_outbox(&mut database).unwrap();
    let event_id = database.logical_outbox_pending(7, 11, 1).unwrap()[0]
        .record
        .event_id;
    vfs.arm_fault(None).unwrap();
    (database, event_id)
}

fn assert_recovered_ack_prefix(vfs: Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[31; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let durable_sequence = recovered
        .entities
        .writer_engine()
        .unwrap()
        .state()
        .durable_sequence;
    assert!((1..=2).contains(&durable_sequence));
    let status = recovered.logical_outbox_status(7, 11).unwrap();
    let pending = recovered.logical_outbox_pending(7, 11, 1).unwrap();
    if durable_sequence == 1 {
        assert_eq!(status.published_sequence, 0);
        assert!(status.pending_bytes > 0);
        assert_eq!(pending.len(), 1);
    } else {
        assert_eq!(status.published_sequence, 1);
        assert_eq!(status.pending_bytes, 0);
        assert!(pending.is_empty());
    }
}

#[test]
fn stream_demand_exceeds_former_count_and_byte_quotas_and_reopens_exactly() {
    let directory = tempfile::tempdir().unwrap();
    let large_key = stream_key(b"large-demand");
    let small_key = stream_key(b"small-demand");
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        for (start, end) in [(0, 2500), (2500, 5001)] {
            let events = (start..end)
                .map(|ordinal| {
                    StreamEvent::new(ordinal, "updated", vec![(ordinal % 251) as u8; 2048]).unwrap()
                })
                .collect();
            database
                .stream_append(
                    &mut transaction,
                    large_key.clone(),
                    start as u64 + 1,
                    events,
                )
                .unwrap();
        }
        let small = (0..5001)
            .map(|ordinal| {
                StreamEvent::new(ordinal, "updated", vec![(ordinal % 251) as u8]).unwrap()
            })
            .collect();
        database
            .stream_append(&mut transaction, small_key.clone(), 1, small)
            .unwrap();
        let committed = database.commit(transaction).unwrap();
        assert_eq!(committed.stream_appends.len(), 2);
        assert!(committed
            .stream_appends
            .iter()
            .all(|append| append.transaction_sequence == 1));
    }
    let database = AuthorityDatabase::open(directory.path()).unwrap();
    for (key, bytes) in [(large_key, 2048), (small_key, 1)] {
        let mut next = 1;
        let mut count = 0;
        loop {
            let page = database.stream_read(7, 11, &key, next, 997).unwrap();
            for row in &page.events {
                assert_eq!(row.sequence, count + 1);
                assert_eq!(row.event.payload, vec![(count % 251) as u8; bytes]);
                count += 1;
            }
            if page.end_of_stream {
                break;
            }
            assert!(page.next_sequence > next);
            next = page.next_sequence;
        }
        assert_eq!(count, 5001);
    }
}

#[test]
fn staged_blob_demand_exceeds_former_reference_quota_and_reopens_all_graphs() {
    let directory = tempfile::tempdir().unwrap();
    let mut references = Vec::new();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        for ordinal in 0..2101_u64 {
            let payload = ordinal.to_be_bytes();
            let reference = database
                .stage_blob(
                    &mut transaction,
                    &mut payload.as_slice(),
                    payload.len() as u64,
                )
                .unwrap();
            // Persist every graph root in the same owning entity transaction.
            database
                .entity_put(
                    &mut transaction,
                    entity_key(&payload),
                    reference.manifest_block_id.0.to_vec(),
                )
                .unwrap();
            references.push(reference);
        }
        assert!(transaction.staged_blob_block_ids.len() > 2048);
        database.commit(transaction).unwrap();
    }
    let database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    for (ordinal, reference) in references.into_iter().enumerate() {
        let payload = (ordinal as u64).to_be_bytes();
        assert_eq!(
            database
                .entity_get(&mut transaction, &entity_key(&payload))
                .unwrap(),
            Some(reference.manifest_block_id.0.to_vec())
        );
        let mut reader = database.blob_reader(7, 11, reference).unwrap();
        assert_eq!(reader.next_chunk().unwrap().unwrap().as_slice(), payload);
        assert!(reader.next_chunk().unwrap().is_none());
    }
}

#[test]
fn entity_stream_and_blob_publish_in_one_recoverable_transaction() {
    let directory = tempfile::tempdir().unwrap();
    let blob_payload = vec![23_u8; 1024 * 1024 + 17];
    let blob_reference;
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        blob_reference = database
            .stage_blob(
                &mut transaction,
                &mut blob_payload.as_slice(),
                blob_payload.len() as u64,
            )
            .unwrap();
        database
            .entity_put(&mut transaction, entity_key(b"blob"), b"present".to_vec())
            .unwrap();
        database
            .stream_append(&mut transaction, stream_key(b"events"), 1, vec![event(1)])
            .unwrap();
        let committed = database.commit(transaction).unwrap();
        assert_eq!(committed.transaction_sequence, 1);
        assert_eq!(committed.stream_appends.len(), 1);
        assert_eq!(committed.stream_appends[0].transaction_sequence, 1);
    }

    let database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    assert_eq!(
        database
            .entity_get(&mut transaction, &entity_key(b"blob"))
            .unwrap(),
        Some(b"present".to_vec())
    );
    let page = database
        .stream_read(7, 11, &stream_key(b"events"), 1, 10)
        .unwrap();
    assert_eq!(page.events.len(), 1);
    let mut restored_blob = Vec::new();
    let mut reader = database.blob_reader(7, 11, blob_reference).unwrap();
    while let Some(chunk) = reader.next_chunk().unwrap() {
        restored_blob.extend_from_slice(&chunk);
    }
    assert_eq!(restored_blob, blob_payload);
}

#[test]
fn authority_open_uses_control_root_without_reading_latest_history() {
    let vfs = prepared_simulated_vfs();
    let key = stream_key(b"events");
    let latest_history;
    {
        let mut database =
            AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        // Manual mid-test checkpoints strand overlay deltas below the
        // checkpoint boundary; this geometry test pins the legacy
        // synchronous write path.
        database.set_write_overlay_for_test(false);
        let mut first = database.begin(7, 11).unwrap();
        database
            .stream_append(&mut first, key.clone(), 1, vec![event(1)])
            .unwrap();
        database.commit(first).unwrap();
        database
            .entities
            .writer_engine_mut()
            .unwrap()
            .checkpoint()
            .unwrap();
        let mut second = database.begin(7, 11).unwrap();
        database
            .stream_append(&mut second, key.clone(), 2, vec![event(2)])
            .unwrap();
        database.commit(second).unwrap();
        database
            .entities
            .writer_engine_mut()
            .unwrap()
            .checkpoint()
            .unwrap();
        assert_eq!(
            database
                .entities
                .writer_engine()
                .unwrap()
                .history_segment_block_ids()
                .len(),
            2
        );
        latest_history = database
            .entities
            .writer_engine()
            .unwrap()
            .history_segment_block_ids()[1];
        assert_eq!(
            database
                .entities
                .writer_engine()
                .unwrap()
                .state()
                .authority_state_root,
            Some(database.entities.snapshot().root)
        );
    }

    let hexadecimal = latest_history.to_hex();
    let path = Path::new("/data")
        .join("blocks")
        .join(&hexadecimal[..2])
        .join(format!("{hexadecimal}.blk"));
    let mut file = vfs
        .open(
            &path,
            OpenRequest {
                write: true,
                ..OpenRequest::default()
            },
        )
        .unwrap();
    file.write_all_at(16, b"X").unwrap();
    file.sync_all().unwrap();

    let mut database = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap();

    database.set_write_overlay_for_test(false);
    assert_eq!(database.stream_next_sequence(7, 11, &key).unwrap(), 3);
    let page = database.stream_read(7, 11, &key, 1, 10).unwrap();
    assert_eq!(
        page.events
            .into_iter()
            .map(|event| (event.sequence, event.event))
            .collect::<Vec<_>>(),
        vec![(1, event(1)), (2, event(2))]
    );
}

#[test]
fn persisted_stream_reader_seeks_and_selects_across_segments() {
    let directory = tempfile::tempdir().unwrap();
    let key = stream_key(b"segmented-events");
    let expected = (1_u8..=10)
        .map(|value| StreamEvent::new(value as i64, "large", vec![value; 250 * 1024]).unwrap())
        .collect::<Vec<_>>();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut append = database.begin(7, 11).unwrap();
    database
        .stream_append(&mut append, key.clone(), 1, expected.clone())
        .unwrap();
    let committed = database.commit(append).unwrap();
    assert!(committed.stream_appends[0].segment_count > 1);

    let page = database.stream_read(7, 11, &key, 7, 3).unwrap();
    assert_eq!(
        page.events
            .iter()
            .map(|event| (event.sequence, event.event.created_at_ms))
            .collect::<Vec<_>>(),
        vec![(7, 7), (8, 8), (9, 9)]
    );
    assert_eq!(page.next_sequence, 10);
    assert!(!page.end_of_stream);

    let positions = BTreeSet::from([1, 8, 10]);
    let selected = database
        .stream_read_positions(7, 11, &key, &positions)
        .unwrap();
    assert_eq!(selected.get(&1), Some(&expected[0]));
    assert_eq!(selected.get(&8), Some(&expected[7]));
    assert_eq!(selected.get(&10), Some(&expected[9]));
}

#[test]
fn backup_restore_preserves_control_authority_root() {
    let source = tempfile::tempdir().unwrap();
    let backup = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let key = stream_key(b"backup-events");
    let mut database = AuthorityDatabase::initialize(source.path()).unwrap();
    database.set_write_overlay_for_test(false);
    let mut append = database.begin(7, 11).unwrap();
    database
        .stream_append(&mut append, key.clone(), 1, vec![event(1), event(2)])
        .unwrap();
    database.commit(append).unwrap();
    crate::backup::create_incremental_backup(
        database.entities.writer_engine_mut().unwrap(),
        backup.path(),
    )
    .unwrap();
    let expected_root = database
        .entities
        .writer_engine()
        .unwrap()
        .state()
        .authority_state_root;
    drop(database);

    let restored_manifest =
        crate::backup::restore_latest_backup(backup.path(), target.path()).unwrap();
    assert_eq!(restored_manifest.authority_state_root, expected_root);
    let mut restored = AuthorityDatabase::open(target.path()).unwrap();
    restored.set_write_overlay_for_test(false);
    assert_eq!(
        restored
            .entities
            .writer_engine()
            .unwrap()
            .state()
            .authority_state_root,
        expected_root
    );
    assert_eq!(
        restored
            .stream_read(7, 11, &key, 1, 10)
            .unwrap()
            .events
            .len(),
        2
    );
}

#[test]
fn range_mount_consolidation_commits_as_physical_maintenance() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let key = EntityKey::new(7, 11, "conversation", b"one").unwrap();
    let end = EntityKey::new(7, 11, "conversation", b"one\0").unwrap();
    let mut seed = database.begin(7, 11).unwrap();
    database
        .entity_put(&mut seed, key.clone(), b"value".to_vec())
        .unwrap();
    database.commit(seed).unwrap();
    let mut retire = database.begin(7, 11).unwrap();
    database
        .stage_persistent_range_snapshot_pin(
            &mut retire,
            b"maintenance",
            &[(key.clone(), end.clone())],
        )
        .unwrap();
    database
        .entity_retire_range(&mut retire, &key, &end)
        .unwrap();
    database.commit(retire).unwrap();
    let mut restore = database.begin(7, 11).unwrap();
    database
        .stage_persistent_range_snapshot_restore(
            &mut restore,
            b"maintenance",
            &[(key.clone(), end)],
        )
        .unwrap();
    database.commit(restore).unwrap();

    let mut maintenance = database.begin(7, 11).unwrap();
    let progress = database
        .consolidate_one_entity_range_mount(&mut maintenance)
        .unwrap()
        .unwrap();
    assert!(progress.mount_completed);
    assert_eq!(progress.rows_materialized, 1);
    database.commit(maintenance).unwrap();

    let mut read = database.begin(7, 11).unwrap();
    assert_eq!(
        database.entity_get(&mut read, &key).unwrap(),
        Some(b"value".to_vec())
    );
}

#[test]
fn entity_only_commits_do_not_disturb_persisted_stream_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();

    let mut first = database.begin(7, 11).unwrap();
    database
        .stream_append(&mut first, stream_key(b"events"), 1, vec![event(1)])
        .unwrap();
    assert_eq!(database.commit(first).unwrap().transaction_sequence, 1);

    let mut entity_only = database.begin(7, 11).unwrap();
    database
        .entity_put(&mut entity_only, entity_key(b"state"), b"ready".to_vec())
        .unwrap();
    assert_eq!(
        database.commit(entity_only).unwrap().transaction_sequence,
        2
    );

    let mut second = database.begin(7, 11).unwrap();
    database
        .stream_append(&mut second, stream_key(b"events"), 2, vec![event(2)])
        .unwrap();
    assert_eq!(database.commit(second).unwrap().transaction_sequence, 3);
    let page = database
        .stream_read(7, 11, &stream_key(b"events"), 1, 10)
        .unwrap();
    assert_eq!(page.events.len(), 2);
}

#[test]
fn persisted_stream_cursor_is_atomic_and_corruption_fails_closed() {
    let directory = tempfile::tempdir().unwrap();
    let key = stream_key(b"persisted-events");
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut append = database.begin(7, 11).unwrap();
    database
        .stream_append(&mut append, key.clone(), 1, vec![event(1), event(2)])
        .unwrap();
    database.commit(append).unwrap();
    assert_eq!(database.stream_next_sequence(7, 11, &key).unwrap(), 3);
    drop(database);

    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    assert_eq!(database.stream_next_sequence(7, 11, &key).unwrap(), 3);
    let mut corrupt = database.entities.begin(7, 11).unwrap();
    database
        .entities
        .put(
            &mut corrupt,
            crate::stream::catalog_metadata_key(&key).unwrap(),
            b"not-stream-metadata".to_vec(),
        )
        .unwrap();
    database.entities.commit(corrupt).unwrap();
    assert_eq!(
        database
            .stream_next_sequence(7, 11, &key)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn transaction_merges_contiguous_stream_appends_and_rejects_gaps_and_empty_work() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    database
        .stream_append(&mut transaction, stream_key(b"events"), 1, vec![event(1)])
        .unwrap();
    database
        .stream_append(&mut transaction, stream_key(b"events"), 2, vec![event(2)])
        .unwrap();
    assert_eq!(
        database
            .stream_append(&mut transaction, stream_key(b"events"), 4, vec![event(4)])
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        database.commit(transaction).unwrap().transaction_sequence,
        1
    );
    let page = database
        .stream_read(7, 11, &stream_key(b"events"), 1, 10)
        .unwrap();
    assert_eq!(
        page.events
            .iter()
            .map(|event| (event.sequence, event.event.clone()))
            .collect::<Vec<_>>(),
        vec![(1, event(1)), (2, event(2))]
    );
    let empty = database.begin(7, 11).unwrap();
    assert_eq!(
        database.commit(empty).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn transaction_capability_cannot_cross_authority_uuid() {
    let left_directory = tempfile::tempdir().unwrap();
    let right_directory = tempfile::tempdir().unwrap();
    let left = AuthorityDatabase::initialize(left_directory.path()).unwrap();
    let mut right = AuthorityDatabase::initialize(right_directory.path()).unwrap();
    let mut transaction = left.begin(7, 11).unwrap();
    left.stream_append(&mut transaction, stream_key(b"events"), 1, vec![event(1)])
        .unwrap();
    assert_eq!(
        right.commit(transaction).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn receipt_replays_after_reopen_and_rejects_command_reuse() {
    let directory = tempfile::tempdir().unwrap();
    let response = br#"{"created":true,"id":"artifact-1"}"#;
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        assert_eq!(
            database
                .receipt_lookup(&mut transaction, "command-1", "artifact.create", [3; 32])
                .unwrap(),
            None
        );
        database
            .entity_put(
                &mut transaction,
                entity_key(b"artifact-1"),
                b"created".to_vec(),
            )
            .unwrap();
        database
            .receipt_insert(
                &mut transaction,
                "command-1",
                "artifact.create",
                [3; 32],
                response,
                1_000,
            )
            .unwrap();
        assert_eq!(
            database.commit(transaction).unwrap().transaction_sequence,
            1
        );

        let committed = database
            .entities
            .writer_engine()
            .unwrap()
            .committed_transactions()
            .last()
            .unwrap();
        let records = decode_family_records(&committed.envelope.inline_payload)
            .unwrap()
            .unwrap();
        assert!(records
            .iter()
            .any(|record| record.kind == FamilyRecordKind::CommandReceipt));
    }

    let database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut replay = database.begin(7, 11).unwrap();
    assert_eq!(
        database
            .receipt_lookup(&mut replay, "command-1", "artifact.create", [3; 32])
            .unwrap(),
        Some(response.to_vec())
    );
    let mut conflict = database.begin(7, 11).unwrap();
    let reused = database
        .receipt_lookup(&mut conflict, "command-1", "artifact.create", [4; 32])
        .unwrap_err();
    assert_eq!(reused.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        reused.to_string(),
        crate::semantic_executor::COMMAND_ID_REUSED
    );
}

#[test]
fn automatic_history_compaction_yields_between_launch_sized_slices() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.set_write_overlay_for_test(false);
    database
        .engine_mut_for_test()
        .set_checkpoint_materialize_batch_bytes(crate::history::HISTORY_SEGMENT_MAX_BYTES as u64)
        .unwrap();
    for index in 0..5_u8 {
        let mut tx = database.begin(7, 11).unwrap();
        database
            .entity_put(&mut tx, entity_key(&[index]), vec![index; 64])
            .unwrap();
        database.commit(tx).unwrap();
        database.engine_mut_for_test().checkpoint().unwrap();
    }
    assert_eq!(database.engine_mut_for_test().history_segment_count(), 5);
    for remaining in (1..5).rev() {
        let prepared = database.try_prepare_history_compaction(1).unwrap().unwrap();
        let encoded = crate::engine::encode_history_compaction(&prepared);
        let progress = database
            .finish_history_compaction(prepared, encoded)
            .unwrap();
        assert_eq!(progress.retired_segments, 1);
        assert_eq!(progress.retained_segments, remaining);
        // The physical lane is released between publications.
        assert!(database
            .engine_mut_for_test()
            .require_write_admission()
            .is_ok());
    }
    assert!(database
        .try_prepare_history_compaction(1)
        .unwrap()
        .is_none());
    drop(database);
    let reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let mut tx = reopened.begin(7, 11).unwrap();
    for index in 0..5_u8 {
        assert_eq!(
            reopened.entity_get(&mut tx, &entity_key(&[index])).unwrap(),
            Some(vec![index; 64])
        );
    }
}

#[test]
fn indexed_history_pruning_retains_pending_and_partial_overlay_transactions() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    database.set_write_overlay_for_test(true);
    for round in 0..3_u16 {
        let mut tx = database.begin(7, 11).unwrap();
        for index in 0..512_u16 {
            database
                .entity_put(
                    &mut tx,
                    entity_key(&(round * 512 + index).to_be_bytes()),
                    vec![round as u8; 32],
                )
                .unwrap();
        }
        database.commit(tx).unwrap();
        let engine = database.engine_mut_for_test();
        engine.attach_rotation_driver();
        let prepared = match engine.try_prepare_rotation_checkpoint().unwrap() {
            crate::engine::RotationCheckpointPreparation::Ready(prepared) => prepared,
            other => panic!("expected rotation, got {other:?}"),
        };
        let outcome = crate::engine::encode_rotation_segments(&prepared).unwrap();
        engine
            .finish_rotation_checkpoint(prepared, Ok(outcome))
            .unwrap();
    }
    assert_eq!(database.engine_mut_for_test().history_segment_count(), 3);
    assert!(database
        .try_prepare_history_compaction(1)
        .unwrap()
        .is_none());
    let first = database.entities.overlay_replay_first_sequence().unwrap();
    assert!(database.entities.merge_overlay().unwrap());
    assert_eq!(
        database.entities.overlay_replay_first_sequence().unwrap(),
        first,
        "partial sequence coverage must retain its boundary transaction"
    );
    assert!(database
        .try_prepare_history_compaction(1)
        .unwrap()
        .is_none());
    // Crash before a full merge must recover every acknowledged value.
    std::mem::forget(database);
    vfs.crash().unwrap();
    let mut database = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    for round in 0..3_u16 {
        for index in 0..512_u16 {
            assert_eq!(
                database
                    .entity_get(&mut read, &entity_key(&(round * 512 + index).to_be_bytes()))
                    .unwrap(),
                Some(vec![round as u8; 32])
            );
        }
    }
    drop(read);
    database.entities.merge_overlay_fully().unwrap();
    let prepared = database.try_prepare_history_compaction(1).unwrap().unwrap();
    let outcome = crate::engine::encode_history_compaction(&prepared);
    let metrics = database
        .finish_history_compaction(prepared, outcome)
        .unwrap();
    assert_eq!(metrics.retired_segments, 2);
    std::mem::forget(database);
    vfs.crash().unwrap();
    let mut database = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    for round in 0..3_u16 {
        for index in 0..512_u16 {
            assert_eq!(
                database
                    .entity_get(&mut read, &entity_key(&(round * 512 + index).to_be_bytes()))
                    .unwrap(),
                Some(vec![round as u8; 32])
            );
        }
    }
    drop(read);
    let mut tx = database.begin(7, 11).unwrap();
    database
        .entity_put(&mut tx, entity_key(b"after-prune"), b"new epoch".to_vec())
        .unwrap();
    database.commit(tx).unwrap();
    let engine = database.engine_mut_for_test();
    engine.attach_rotation_driver();
    let prepared = match engine.try_prepare_rotation_checkpoint().unwrap() {
        crate::engine::RotationCheckpointPreparation::Ready(prepared) => prepared,
        other => panic!("expected rotation, got {other:?}"),
    };
    let outcome = crate::engine::encode_rotation_segments(&prepared).unwrap();
    engine
        .finish_rotation_checkpoint(prepared, Ok(outcome))
        .unwrap();
    std::mem::forget(database);
    vfs.crash().unwrap();
    let database = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    assert_eq!(
        database
            .entity_get(&mut read, &entity_key(b"after-prune"))
            .unwrap(),
        Some(b"new epoch".to_vec())
    );
}

#[test]
fn large_receipt_uses_an_atomically_referenced_blob() {
    let directory = tempfile::tempdir().unwrap();
    let mut state = 0x1234_5678_u32;
    let response = (0..10_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect::<Vec<_>>();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        // Manual mid-test checkpoints strand overlay deltas below the
        // checkpoint boundary; this receipt-geometry test pins the
        // legacy synchronous write path.
        database.set_write_overlay_for_test(false);
        let mut transaction = database.begin(7, 11).unwrap();
        database
            .receipt_insert(
                &mut transaction,
                "command-large",
                "artifact.create",
                [8; 32],
                &response,
                2_000,
            )
            .unwrap();
        database.commit(transaction).unwrap();
        database
            .entities
            .writer_engine_mut()
            .unwrap()
            .checkpoint()
            .unwrap();
        for (name, value) in [
            (b"later-1".as_slice(), b"one".as_slice()),
            (b"later-2", b"two"),
        ] {
            let mut later = database.begin(7, 11).unwrap();
            database
                .entity_put(&mut later, entity_key(name), value.to_vec())
                .unwrap();
            database.commit(later).unwrap();
            database
                .entities
                .writer_engine_mut()
                .unwrap()
                .checkpoint()
                .unwrap();
        }
        let metrics = database.compact_history(1).unwrap();
        assert_eq!(metrics.retired_segments, 2);
        assert_eq!(metrics.retained_first_sequence, 3);
    }
    let database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut inspect = database.begin(7, 11).unwrap();
    let stored = database
        .entity_get(
            &mut inspect,
            &command_receipt_entity_key(7, 11, "command-large").unwrap(),
        )
        .unwrap()
        .unwrap();
    assert!(matches!(
        CommandReceipt::decode(&stored).unwrap().response,
        StoredReceiptResponse::Blob(_)
    ));
    let mut replay = database.begin(7, 11).unwrap();
    assert_eq!(
        database
            .receipt_lookup(&mut replay, "command-large", "artifact.create", [8; 32],)
            .unwrap(),
        Some(response)
    );
}

#[test]
fn concurrent_first_delivery_commits_business_mutation_only_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.set_write_overlay_for_test(false);
    let mut first = database.begin(7, 11).unwrap();
    let mut second = database.begin(7, 11).unwrap();
    for transaction in [&mut first, &mut second] {
        assert!(database
            .receipt_lookup(transaction, "same-command", "artifact.create", [5; 32],)
            .unwrap()
            .is_none());
        database
            .entity_put(transaction, entity_key(b"artifact"), b"created".to_vec())
            .unwrap();
        database
            .receipt_insert(
                transaction,
                "same-command",
                "artifact.create",
                [5; 32],
                br#"{"created":true}"#,
                3_000,
            )
            .unwrap();
    }
    assert_eq!(database.commit(first).unwrap().transaction_sequence, 1);
    assert_eq!(
        database.commit(second).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        database
            .entities
            .writer_engine()
            .unwrap()
            .state()
            .durable_sequence,
        1
    );
}

#[test]
fn logical_outbox_is_atomic_recoverable_and_strictly_acknowledged() {
    let directory = tempfile::tempdir().unwrap();
    let key = [17; 32];
    let clear_payload = b"canonical transaction IR".to_vec();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database
            .configure_logical_outbox(&key, 1024 * 1024, 128 * 1024)
            .unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        database
            .entity_put(
                &mut transaction,
                entity_key(b"artifact"),
                b"created".to_vec(),
            )
            .unwrap();
        assert_eq!(
            database
                .logical_outbox_capture(
                    &mut transaction,
                    outbox_capture(clear_payload.clone(), Some("command-1")),
                )
                .unwrap(),
            1
        );
        assert_eq!(
            database.commit(transaction).unwrap().transaction_sequence,
            1
        );
        let records = decode_family_records(
            &database
                .entities
                .writer_engine()
                .unwrap()
                .committed_transactions()
                .last()
                .unwrap()
                .envelope
                .inline_payload,
        )
        .unwrap()
        .unwrap();
        let family = records
            .iter()
            .find(|record| record.kind == FamilyRecordKind::LogicalOutbox)
            .unwrap();
        let family = decode_logical_outbox_family_record(family.payload).unwrap();
        assert_eq!(
            (family.tenant_id, family.owner_user_id, family.sequence),
            (7, 11, 1)
        );
        assert!(matches!(
            family.stored,
            StoredLogicalOutboxRecord::Inline(_)
        ));
    }

    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    database
        .configure_logical_outbox(&key, 1024 * 1024, 128 * 1024)
        .unwrap();
    let pending = database.logical_outbox_pending(7, 11, 64).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        database.logical_outbox_decrypt(&pending[0].record).unwrap(),
        clear_payload
    );
    let event_id = pending[0].record.event_id;
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap(),
        LogicalOutboxStatus {
            last_sequence: 1,
            published_sequence: 0,
            pending_bytes: pending[0].record_bytes,
        }
    );
    assert_eq!(
        database
            .logical_outbox_acknowledge(7, 11, 1, [9; 32])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    let acknowledged = database
        .logical_outbox_acknowledge(7, 11, 1, event_id)
        .unwrap();
    assert_eq!(acknowledged.published_sequence, 1);
    assert_eq!(acknowledged.pending_bytes, 0);
    assert!(database
        .logical_outbox_pending(7, 11, 1)
        .unwrap()
        .is_empty());
    assert_eq!(
        database
            .logical_outbox_acknowledge(7, 11, 1, event_id)
            .unwrap(),
        acknowledged
    );
    drop(database);

    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&key, 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(reopened.logical_outbox_status(7, 11).unwrap(), acknowledged);
}

#[test]
fn large_outbox_uses_blob_and_retains_backlog_beyond_configured_hints() {
    let directory = tempfile::tempdir().unwrap();
    let key = [18; 32];
    let payload = (0..10_000).map(|value| value as u8).collect::<Vec<_>>();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&key, 64 * 1024, 32 * 1024)
        .unwrap();
    let mut first = database.begin(7, 11).unwrap();
    database
        .entity_put(&mut first, entity_key(b"first"), b"created".to_vec())
        .unwrap();
    database
        .logical_outbox_capture(&mut first, outbox_capture(payload.clone(), None))
        .unwrap();
    database.commit(first).unwrap();
    let committed = database
        .entities
        .writer_engine()
        .unwrap()
        .committed_transactions()
        .last()
        .unwrap();
    let records = decode_family_records(&committed.envelope.inline_payload)
        .unwrap()
        .unwrap();
    let family = records
        .iter()
        .find(|record| record.kind == FamilyRecordKind::LogicalOutbox)
        .unwrap();
    assert!(matches!(
        decode_logical_outbox_family_record(family.payload)
            .unwrap()
            .stored,
        StoredLogicalOutboxRecord::Blob(_)
    ));
    let pending_bytes = database.logical_outbox_status(7, 11).unwrap().pending_bytes;
    database
        .configure_logical_outbox(&key, pending_bytes, pending_bytes as usize)
        .unwrap();
    let mut second = database.begin(7, 11).unwrap();
    database
        .entity_put(&mut second, entity_key(b"second"), b"created".to_vec())
        .unwrap();
    database
        .logical_outbox_capture(&mut second, outbox_capture(payload, None))
        .unwrap();
    database.commit(second).unwrap();
    assert!(database.logical_outbox_status(7, 11).unwrap().pending_bytes > pending_bytes);
    let pending = database
        .logical_outbox_pending_bounded(7, 11, 10, 1)
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].record.identity.sequence, 1);
    let mut inspect = database.begin(7, 11).unwrap();
    assert_eq!(
        database
            .entity_get(&mut inspect, &entity_key(b"second"))
            .unwrap(),
        Some(b"created".to_vec())
    );
}

#[test]
fn large_outbox_survives_reopen_publication_retry_and_exact_ack_beyond_hints() {
    use crate::outbox_publisher::{publish_batch, LogicalOutboxPublishBudget};
    use crate::outbox_sink::EngineLogicalOutboxSink;
    let directory = tempfile::tempdir().unwrap();
    let key = [18; 32];
    let payload = vec![37; 9 * 1024 * 1024];
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.configure_logical_outbox(&key, 1, 1).unwrap();
    let mut write = database.begin(7, 11).unwrap();
    database
        .entity_put(
            &mut write,
            entity_key(b"large-demand"),
            b"committed".to_vec(),
        )
        .unwrap();
    database
        .logical_outbox_capture(
            &mut write,
            outbox_capture(payload.clone(), Some("large-demand")),
        )
        .unwrap();
    database.commit(write).unwrap();
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    database.configure_logical_outbox(&key, 0, 0).unwrap();
    let pending = database
        .logical_outbox_pending_bounded(7, 11, 1, 1)
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        database.logical_outbox_decrypt(&pending[0].record).unwrap(),
        payload
    );
    let sink_path = tempfile::tempdir().unwrap();
    let mut sink = EngineLogicalOutboxSink::initialize(sink_path.path(), 7, 11, 1).unwrap();
    let started = std::time::Instant::now();
    let budget = LogicalOutboxPublishBudget::new(1, 1).unwrap();
    let published = publish_batch(&mut sink, &pending, budget).unwrap();
    let repeated = publish_batch(&mut sink, &pending, budget).unwrap();
    assert_eq!(published.receipts, repeated.receipts);
    let receipt = published.receipts[0];
    let acknowledged = database
        .logical_outbox_acknowledge(7, 11, receipt.sequence, receipt.event_id)
        .unwrap();
    assert_eq!(acknowledged.pending_bytes, 0);
    assert_eq!(
        database
            .logical_outbox_acknowledge(7, 11, receipt.sequence, receipt.event_id)
            .unwrap(),
        acknowledged
    );
    let mut read = database.begin(7, 11).unwrap();
    assert_eq!(
        database
            .entity_get(&mut read, &entity_key(b"large-demand"))
            .unwrap(),
        Some(b"committed".to_vec())
    );
    eprintln!("outbox_large payload_bytes={} record_bytes={} publish_retry_us={} acknowledged_pending_bytes=0",
        payload.len(), pending[0].record_bytes, started.elapsed().as_micros());
}

#[test]
fn configured_outbox_fails_closed_and_concurrent_sequences_do_not_fork() {
    let directory = tempfile::tempdir().unwrap();
    let key = [19; 32];
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&key, 1024 * 1024, 128 * 1024)
        .unwrap();

    let mut missing = database.begin(7, 11).unwrap();
    database
        .entity_put(&mut missing, entity_key(b"missing"), b"created".to_vec())
        .unwrap();
    assert_eq!(
        database.commit(missing).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    let mut outbox_only = database.begin(7, 11).unwrap();
    database
        .logical_outbox_capture(&mut outbox_only, outbox_capture(b"payload".to_vec(), None))
        .unwrap();
    assert_eq!(
        database.commit(outbox_only).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    let mut first = database.begin(7, 11).unwrap();
    let mut second = database.begin(7, 11).unwrap();
    for (transaction, name) in [(&mut first, b"first".as_slice()), (&mut second, b"second")] {
        database
            .entity_put(transaction, entity_key(name), b"created".to_vec())
            .unwrap();
        assert_eq!(
            database
                .logical_outbox_capture(transaction, outbox_capture(name.to_vec(), None),)
                .unwrap(),
            1
        );
    }
    database.commit(first).unwrap();
    assert_eq!(
        database.commit(second).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let pending = database.logical_outbox_pending(7, 11, 10).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].record.identity.sequence, 1);
}

#[test]
fn reopened_outbox_rejects_a_different_encryption_key() {
    let directory = tempfile::tempdir().unwrap();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database
            .configure_logical_outbox(&[20; 32], 1024 * 1024, 128 * 1024)
            .unwrap();
        let mut transaction = database.begin(7, 11).unwrap();
        database
            .entity_put(
                &mut transaction,
                entity_key(b"artifact"),
                b"created".to_vec(),
            )
            .unwrap();
        database
            .logical_outbox_capture(&mut transaction, outbox_capture(b"payload".to_vec(), None))
            .unwrap();
        database.commit(transaction).unwrap();
    }
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[21; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        reopened.logical_outbox_status(7, 11).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn outbox_sequences_and_pending_cursors_are_owner_scoped() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[22; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    for (owner_user_id, name) in [(11, b"first".as_slice()), (11, b"second"), (12, b"other")] {
        let mut transaction = database.begin(7, owner_user_id).unwrap();
        database
            .entity_put(
                &mut transaction,
                EntityKey::new(7, owner_user_id, "semantic", name).unwrap(),
                b"created".to_vec(),
            )
            .unwrap();
        let sequence = database
            .logical_outbox_capture(
                &mut transaction,
                LogicalOutboxCapture {
                    request_id: format!("request-{}", String::from_utf8_lossy(name)),
                    ..outbox_capture(name.to_vec(), None)
                },
            )
            .unwrap();
        assert_eq!(
            sequence,
            if owner_user_id == 11 && name == b"second" {
                2
            } else {
                1
            }
        );
        database.commit(transaction).unwrap();
    }
    assert_eq!(database.logical_outbox_pending(7, 11, 10).unwrap().len(), 2);
    assert_eq!(database.logical_outbox_pending(7, 12, 10).unwrap().len(), 1);
    let second = database.logical_outbox_pending(7, 11, 10).unwrap()[1]
        .record
        .clone();
    assert_eq!(
        database
            .logical_outbox_acknowledge(7, 11, 2, second.event_id)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        database
            .logical_outbox_status(7, 12)
            .unwrap()
            .published_sequence,
        0
    );
}

#[test]
fn pending_fetch_never_materializes_more_than_eight_mib() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[23; 32], 16 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    for index in 0..3_u8 {
        let mut transaction = database.begin(7, 11).unwrap();
        database
            .entity_put(&mut transaction, entity_key(&[index]), b"created".to_vec())
            .unwrap();
        database
            .logical_outbox_capture(
                &mut transaction,
                LogicalOutboxCapture {
                    request_id: format!("large-request-{index}"),
                    request_digest: [index; 32],
                    clear_payload: vec![index; 3 * 1024 * 1024],
                    ..outbox_capture(b"unused".to_vec(), None)
                },
            )
            .unwrap();
        database.commit(transaction).unwrap();
    }
    let pending = database.logical_outbox_pending(7, 11, 64).unwrap();
    assert_eq!(pending.len(), 2);
    assert!(
        pending
            .iter()
            .map(|record| record.record_bytes)
            .sum::<u64>()
            <= MAX_LOGICAL_OUTBOX_FETCH_BYTES as u64
    );
    assert_eq!(pending[0].record.identity.sequence, 1);
    assert_eq!(pending[1].record.identity.sequence, 2);
}

const SPILL_ROWS: u32 = 768;

fn spill_value(row: u32) -> Vec<u8> {
    let mut value = vec![(row % 251) as u8; 4096];
    value[..4].copy_from_slice(&row.to_be_bytes());
    value
}

fn seeded_spill_database(vfs: Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs).unwrap();
    database.set_write_overlay_for_test(false);
    let mut seed = database.begin(7, 11).unwrap();
    database
        .entity_put(&mut seed, entity_key(b"seed"), b"seed".to_vec())
        .unwrap();
    database.commit(seed).unwrap();
    database
}

/// One tree commit whose fresh copy-on-write pages exceed the WAL carry
/// ceiling, forcing the identifier-only spill.
fn commit_spill(database: &mut AuthorityDatabase) -> io::Result<()> {
    let mut transaction = database.begin(7, 11)?;
    for row in 0..SPILL_ROWS {
        database.entity_put(
            &mut transaction,
            entity_key(format!("spill-{row:05}").as_bytes()),
            spill_value(row),
        )?;
    }
    database.commit(transaction).map(|_| ())
}

fn assert_recovered_spill_prefix(vfs: Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap();
    let sequence = recovered
        .entities
        .writer_engine()
        .unwrap()
        .state()
        .durable_sequence;
    assert!((1..=2).contains(&sequence), "recovered sequence {sequence}");
    let mut inspect = recovered.begin(7, 11).unwrap();
    assert_eq!(
        recovered
            .entity_get(&mut inspect, &entity_key(b"seed"))
            .unwrap(),
        Some(b"seed".to_vec())
    );
    for row in 0..SPILL_ROWS {
        let value = recovered
            .entity_get(
                &mut inspect,
                &entity_key(format!("spill-{row:05}").as_bytes()),
            )
            .unwrap();
        match sequence {
            1 => assert_eq!(value, None),
            _ => assert_eq!(value, Some(spill_value(row)), "row {row}"),
        }
    }
    drop(inspect);
    let mut after = recovered.begin(7, 11).unwrap();
    recovered
        .entity_put(&mut after, entity_key(b"after"), b"after".to_vec())
        .unwrap();
    recovered.commit(after).unwrap();
}

#[test]
fn oversized_reference_commit_spills_into_one_catalogued_segment() {
    let vfs = prepared_simulated_vfs();
    let mut database = seeded_spill_database(vfs.clone());
    let segments_before = database
        .entities
        .writer_engine()
        .unwrap()
        .payload_segment_count();
    let loose_before = database
        .block_store_shared()
        .list_block_ids(1 << 20)
        .unwrap()
        .len();
    let spills_before = crate::fsync_stats::counters().flush_deferred;
    vfs.arm_fault(None).unwrap();
    commit_spill(&mut database).unwrap();
    let trace = vfs.trace().unwrap();
    assert!(
        crate::fsync_stats::counters().flush_deferred > spills_before,
        "commit did not spill"
    );
    assert!(
        database
            .entities
            .writer_engine()
            .unwrap()
            .payload_segment_count()
            > segments_before,
        "spilled pages must be published in a payload segment"
    );
    let loose_after = database
        .block_store_shared()
        .list_block_ids(1 << 20)
        .unwrap()
        .len();
    // Only the published catalog manifest may appear as a new loose file.
    assert!(
        loose_after <= loose_before + 1,
        "loose {loose_before} -> {loose_after}"
    );
    let syncs = trace
        .iter()
        .filter(|operation| matches!(operation, Operation::SyncAll | Operation::SyncData))
        .count();
    assert!(syncs <= 16, "spill paid {syncs} file syncs");
}

#[test]
fn every_spill_commit_io_fault_recovers_only_an_atomic_prefix() {
    let baseline_vfs = prepared_simulated_vfs();
    let mut baseline = seeded_spill_database(baseline_vfs.clone());
    baseline_vfs.arm_fault(None).unwrap();
    commit_spill(&mut baseline).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for (index, operation) in trace.iter().enumerate() {
        let operation_number = index as u64 + 1;
        let mut actions = vec![FaultAction::ErrorBefore(io::ErrorKind::Interrupted)];
        match operation {
            Operation::Write => actions.push(FaultAction::ShortWrite(7)),
            Operation::SyncAll | Operation::SyncData | Operation::SyncDirectory => {
                actions.push(FaultAction::DropSync)
            }
            _ => {}
        }
        for action in actions {
            let vfs = prepared_simulated_vfs();
            let mut database = seeded_spill_database(vfs.clone());
            vfs.arm_fault(Some(FaultRule {
                operation_number,
                action,
            }))
            .unwrap();
            let _ = commit_spill(&mut database);
            drop(database);
            assert_recovered_spill_prefix(vfs);
        }
    }
}

#[test]
fn every_outbox_commit_io_fault_recovers_only_an_atomic_prefix() {
    let baseline_vfs = prepared_simulated_vfs();
    let mut baseline =
        AuthorityDatabase::initialize_with_vfs(Path::new("/data"), baseline_vfs.clone()).unwrap();
    baseline_vfs.arm_fault(None).unwrap();
    commit_simulated_outbox(&mut baseline).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_simulated_vfs();
        let mut database =
            AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = commit_simulated_outbox(&mut database);
        drop(database);
        assert_recovered_outbox_prefix(vfs);
    }

    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_simulated_vfs();
        let mut database =
            AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = commit_simulated_outbox(&mut database);
        drop(database);
        assert_recovered_outbox_prefix(vfs);
    }
}

#[test]
fn every_outbox_ack_io_fault_recovers_only_an_atomic_prefix() {
    let baseline_vfs = prepared_simulated_vfs();
    let (mut baseline, event_id) = simulated_database_with_pending_outbox(baseline_vfs.clone());
    baseline
        .logical_outbox_acknowledge(7, 11, 1, event_id)
        .unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_simulated_vfs();
        let (mut database, event_id) = simulated_database_with_pending_outbox(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = database.logical_outbox_acknowledge(7, 11, 1, event_id);
        drop(database);
        assert_recovered_ack_prefix(vfs);
    }

    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_simulated_vfs();
        let (mut database, event_id) = simulated_database_with_pending_outbox(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = database.logical_outbox_acknowledge(7, 11, 1, event_id);
        drop(database);
        assert_recovered_ack_prefix(vfs);
    }
}

/// DB-4 byte-bounded slicing: small indexed history segments retire together in
/// one automatic slice bounded by actual source bytes (`checkpoint_materialize_batch_bytes`)
/// instead of dividing by the worst-case 4 MiB segment bound.
#[test]
fn automatic_history_compaction_byte_bounded_slices_retire_many_small_indexed_segments() {
    let vfs = prepared_simulated_vfs();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    database.set_write_overlay_for_test(false);
    database
        .engine_mut_for_test()
        .set_checkpoint_materialize_batch_bytes(8 * 1024 * 1024)
        .unwrap();
    // Create 16 small indexed history segments (~few KiB each).
    for index in 0..16_u8 {
        let mut tx = database.begin(7, 11).unwrap();
        database
            .entity_put(&mut tx, entity_key(&[b's', index]), vec![index; 256])
            .unwrap();
        database.commit(tx).unwrap();
        let engine = database.engine_mut_for_test();
        engine.attach_rotation_driver();
        let prepared = match engine.try_prepare_rotation_checkpoint().unwrap() {
            crate::engine::RotationCheckpointPreparation::Ready(prepared) => prepared,
            other => panic!("expected rotation, got {other:?}"),
        };
        let outcome = crate::engine::encode_rotation_segments(&prepared).unwrap();
        engine
            .finish_rotation_checkpoint(prepared, Ok(outcome))
            .unwrap();
    }
    assert_eq!(database.engine_mut_for_test().history_segment_count(), 16);

    // One automatic slice targeting 1 retained segment retires all 15 small
    // indexed segments in a single CONTROL publication (legacy worst-case math
    // retired at most 2 per 8 MiB slice).
    let prepared = database.try_prepare_history_compaction(1).unwrap().unwrap();
    let encoded = crate::engine::encode_history_compaction(&prepared);
    let progress = database
        .finish_history_compaction(prepared, encoded)
        .unwrap();
    assert_eq!(progress.retired_segments, 15);
    assert_eq!(progress.retained_segments, 1);

    drop(database);
    let reopened = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap();
    let mut tx = reopened.begin(7, 11).unwrap();
    for index in 0..16_u8 {
        assert_eq!(
            reopened
                .entity_get(&mut tx, &entity_key(&[b's', index]))
                .unwrap(),
            Some(vec![index; 256])
        );
    }
}

/// DB-4 convergence gate (`docs/TOFUDB_SCALE_PROGRAM.md` DB-4 item 3): under
/// sustained rotations producing history segments, alternating automatic
/// compaction slices converge backlog monotonically down to the target retention
/// without losing any committed state across crash/reopen.
#[test]
fn automatic_history_compaction_sustains_wal_rate_convergence() {
    let vfs = prepared_simulated_vfs();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    database.set_write_overlay_for_test(false);
    database
        .engine_mut_for_test()
        .set_checkpoint_materialize_batch_bytes(8 * 1024 * 1024)
        .unwrap();

    let rotate_one = |database: &mut AuthorityDatabase, round: u16| {
        let mut tx = database.begin(7, 11).unwrap();
        database
            .entity_put(
                &mut tx,
                entity_key(&round.to_be_bytes()),
                vec![(round & 0xff) as u8; 512],
            )
            .unwrap();
        database.commit(tx).unwrap();
        let engine = database.engine_mut_for_test();
        engine.attach_rotation_driver();
        let prepared = match engine.try_prepare_rotation_checkpoint().unwrap() {
            crate::engine::RotationCheckpointPreparation::Ready(prepared) => prepared,
            other => panic!("expected rotation, got {other:?}"),
        };
        let outcome = crate::engine::encode_rotation_segments(&prepared).unwrap();
        engine
            .finish_rotation_checkpoint(prepared, Ok(outcome))
            .unwrap();
    };

    // Build initial backlog of 30 segments, then interleave 3 new rotations per
    // automatic slice and verify strict convergence down to retained=4.
    for round in 0..30_u16 {
        rotate_one(&mut database, round);
    }
    assert_eq!(database.engine_mut_for_test().history_segment_count(), 30);

    let mut total_rounds = 30_u16;
    for _step in 0..4 {
        for _ in 0..3 {
            rotate_one(&mut database, total_rounds);
            total_rounds += 1;
        }
        let before = database.engine_mut_for_test().history_segment_count();
        let prepared = database.try_prepare_history_compaction(4).unwrap().unwrap();
        let encoded = crate::engine::encode_history_compaction(&prepared);
        let progress = database
            .finish_history_compaction(prepared, encoded)
            .unwrap();
        assert!(
            progress.retired_segments >= 3,
            "automatic slice must outpace sustained rotation intake (retired {})",
            progress.retired_segments
        );
        assert!(
            (progress.retained_segments as usize) < before,
            "backlog must strictly shrink (before={before}, after={})",
            progress.retained_segments
        );
        assert_eq!(progress.retained_segments, 4);
    }

    drop(database);
    let mut reopened = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap();
    assert_eq!(reopened.engine_mut_for_test().history_segment_count(), 4);
    let mut tx = reopened.begin(7, 11).unwrap();
    for round in 0..total_rounds {
        assert_eq!(
            reopened
                .entity_get(&mut tx, &entity_key(&round.to_be_bytes()))
                .unwrap(),
            Some(vec![(round & 0xff) as u8; 512])
        );
    }
}

/// LAT-1.3: writer-persona `blob_reader` checks active WAL newest-first (0
/// history segment decodes for live WAL blobs), skips non-matching indexed
/// history segments via v2 `SegmentIndex::contains_all_referenced`, rejects
/// uncommitted and split-commit blobs, and preserves replica read semantics.
#[test]
fn writer_blob_reader_skips_history_for_active_wal_and_non_matching_indexed_segments() {
    let vfs = prepared_simulated_vfs();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    database.set_write_overlay_for_test(false);

    let rotate_one = |database: &mut AuthorityDatabase| {
        let engine = database.engine_mut_for_test();
        engine.attach_rotation_driver();
        let prepared = match engine.try_prepare_rotation_checkpoint().unwrap() {
            crate::engine::RotationCheckpointPreparation::Ready(prepared) => prepared,
            other => panic!("expected rotation, got {other:?}"),
        };
        let outcome = crate::engine::encode_rotation_segments(&prepared).unwrap();
        engine
            .finish_rotation_checkpoint(prepared, Ok(outcome))
            .unwrap();
    };

    // Segment 0: noise.
    {
        let mut tx = database.begin(7, 11).unwrap();
        database
            .entity_put(&mut tx, entity_key(b"seg-0"), b"v0".to_vec())
            .unwrap();
        database.commit(tx).unwrap();
        rotate_one(&mut database);
    }

    // Segment 1: an older committed blob.
    let old_payload = vec![0x42_u8; 512 * 1024 + 19];
    let old_ref = {
        let mut tx = database.begin(7, 11).unwrap();
        let reference = database
            .stage_blob(
                &mut tx,
                &mut old_payload.as_slice(),
                old_payload.len() as u64,
            )
            .unwrap();
        database
            .entity_put(&mut tx, entity_key(b"old-blob"), b"present".to_vec())
            .unwrap();
        database.commit(tx).unwrap();
        rotate_one(&mut database);
        reference
    };

    // Segments 2..20: 18 newer indexed history segments without `old_ref`.
    for i in 2..20_u8 {
        let mut tx = database.begin(7, 11).unwrap();
        database
            .entity_put(&mut tx, entity_key(&[b'n', i]), vec![i; 64])
            .unwrap();
        database.commit(tx).unwrap();
        rotate_one(&mut database);
    }

    // Uncommitted blob: staged in a rolled-back transaction must fail closed.
    let uncommitted_payload = vec![0x99_u8; 16 * 1024];
    let uncommitted_ref = {
        let mut tx = database.begin(7, 11).unwrap();
        let reference = database
            .stage_blob(
                &mut tx,
                &mut uncommitted_payload.as_slice(),
                uncommitted_payload.len() as u64,
            )
            .unwrap();
        drop(tx);
        reference
    };

    // Active-WAL blob: committed in active WAL (not yet rotated to history).
    let wal_payload = vec![0x77_u8; 64 * 1024 + 7];
    let wal_ref = {
        let mut tx = database.begin(7, 11).unwrap();
        let reference = database
            .stage_blob(
                &mut tx,
                &mut wal_payload.as_slice(),
                wal_payload.len() as u64,
            )
            .unwrap();
        database
            .entity_put(&mut tx, entity_key(b"wal-blob"), b"present".to_vec())
            .unwrap();
        database.commit(tx).unwrap();
        reference
    };

    // 1. Active-WAL blob decodes ZERO history segments.
    let before_wal = crate::history::decode_work();
    let mut reader = database.blob_reader(7, 11, wal_ref).unwrap();
    let mut got_wal = Vec::new();
    while let Some(chunk) = reader.next_chunk().unwrap() {
        got_wal.extend_from_slice(&chunk);
    }
    let wal_work = crate::history::decode_work().since(before_wal);
    assert_eq!(got_wal, wal_payload);
    assert_eq!(
        wal_work.attempts, 0,
        "active-WAL blob open must decode 0 history segments"
    );

    // 2. Older history blob skips all 18 newer indexed segments via v2 SegmentIndex.
    let before_old = crate::history::decode_work();
    let mut reader = database.blob_reader(7, 11, old_ref).unwrap();
    let mut got_old = Vec::new();
    while let Some(chunk) = reader.next_chunk().unwrap() {
        got_old.extend_from_slice(&chunk);
    }
    let old_work = crate::history::decode_work().since(before_old);
    assert_eq!(got_old, old_payload);
    assert_eq!(
        old_work.attempts, 1,
        "older indexed history blob must decode only its matching segment, not all 20"
    );

    // 3. Uncommitted blob fails closed with NotFound AND skips all 20 indexed segments.
    let before_uncommitted = crate::history::decode_work();
    let err = database
        .blob_reader(7, 11, uncommitted_ref)
        .err()
        .expect("uncommitted blob must fail closed");
    let uncommitted_work = crate::history::decode_work().since(before_uncommitted);
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        uncommitted_work.attempts, 0,
        "indexed segments without the uncommitted block must be skipped without decoding"
    );

    // 4. Split-commit blob (manifest and chunk committed in two separate transactions
    // inside the same history segment) MUST still be rejected atomically!
    let split_payload = vec![0x55_u8; 32 * 1024];
    let split_ref = {
        let mut tx = database.begin(7, 11).unwrap();
        let reference = database
            .stage_blob(
                &mut tx,
                &mut split_payload.as_slice(),
                split_payload.len() as u64,
            )
            .unwrap();
        drop(tx);
        // Commit manifest_block_id in tx A and chunk block IDs in tx B, both in one segment.
        let manifest_bytes = database
            .engine_mut_for_test()
            .read_block(reference.manifest_block_id)
            .unwrap();
        let chunk_ids = crate::blob::chunk_ids_from_manifest_for_test(&manifest_bytes).unwrap();
        database
            .engine_mut_for_test()
            .commit_references_with_authority_state(
                b"split-a",
                &[reference.manifest_block_id],
                None,
            )
            .unwrap();
        database
            .engine_mut_for_test()
            .commit_references_with_authority_state(b"split-b", &chunk_ids, None)
            .unwrap();
        rotate_one(&mut database);
        reference
    };
    let split_err = database
        .blob_reader(7, 11, split_ref)
        .err()
        .expect("blob split across two transactions in the same segment must fail closed");
    assert_eq!(split_err.kind(), io::ErrorKind::InvalidData);

    // 5. Read replica opens committed blob without needing writer witness.
    let replica = database.build_read_replica().unwrap();
    let mut reader = replica.blob_reader(7, 11, old_ref).unwrap();
    let mut got_replica = Vec::new();
    while let Some(chunk) = reader.next_chunk().unwrap() {
        got_replica.extend_from_slice(&chunk);
    }
    assert_eq!(got_replica, old_payload);
}

#[test]
#[ignore = "LAT-1.3 release benchmark"]
fn bench_lat1_3_writer_blob_reader_over_history() {
    let vfs = prepared_simulated_vfs();
    let mut database = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs).unwrap();
    database.set_write_overlay_for_test(false);
    let rotate_one = |database: &mut AuthorityDatabase| {
        let engine = database.engine_mut_for_test();
        engine.attach_rotation_driver();
        let prepared = match engine.try_prepare_rotation_checkpoint().unwrap() {
            crate::engine::RotationCheckpointPreparation::Ready(prepared) => prepared,
            other => panic!("expected rotation, got {other:?}"),
        };
        let outcome = crate::engine::encode_rotation_segments(&prepared).unwrap();
        engine
            .finish_rotation_checkpoint(prepared, Ok(outcome))
            .unwrap();
    };
    let old_payload = vec![0x33_u8; 64 * 1024];
    let old_ref = {
        let mut tx = database.begin(7, 11).unwrap();
        let r = database
            .stage_blob(
                &mut tx,
                &mut old_payload.as_slice(),
                old_payload.len() as u64,
            )
            .unwrap();
        database
            .entity_put(&mut tx, entity_key(b"bench-old"), b"present".to_vec())
            .unwrap();
        database.commit(tx).unwrap();
        rotate_one(&mut database);
        r
    };
    for i in 1..64_u32 {
        let mut tx = database.begin(7, 11).unwrap();
        for j in 0..8_u32 {
            database
                .entity_put(
                    &mut tx,
                    entity_key(&((i << 8) | j).to_be_bytes()),
                    vec![(i & 0xff) as u8; 512],
                )
                .unwrap();
        }
        database.commit(tx).unwrap();
        rotate_one(&mut database);
    }
    let wal_payload = vec![0x77_u8; 64 * 1024];
    let wal_ref = {
        let mut tx = database.begin(7, 11).unwrap();
        let r = database
            .stage_blob(
                &mut tx,
                &mut wal_payload.as_slice(),
                wal_payload.len() as u64,
            )
            .unwrap();
        database
            .entity_put(&mut tx, entity_key(b"bench-wal"), b"present".to_vec())
            .unwrap();
        database.commit(tx).unwrap();
        r
    };

    let iters = 200_usize;
    let t_legacy = std::time::Instant::now();
    for _ in 0..iters {
        let snap = database
            .engine_mut_for_test()
            .transaction_snapshot()
            .unwrap();
        std::hint::black_box(snap.len());
    }
    let legacy_ms = t_legacy.elapsed().as_secs_f64() * 1000.0;

    let t_wal = std::time::Instant::now();
    for _ in 0..iters {
        let reader = database.blob_reader(7, 11, wal_ref).unwrap();
        std::hint::black_box(reader.logical_bytes_for_test());
    }
    let wal_ms = t_wal.elapsed().as_secs_f64() * 1000.0;

    let t_old = std::time::Instant::now();
    for _ in 0..iters {
        let reader = database.blob_reader(7, 11, old_ref).unwrap();
        std::hint::black_box(reader.logical_bytes_for_test());
    }
    let old_ms = t_old.elapsed().as_secs_f64() * 1000.0;

    println!(
        "LAT1_3_BLOB_READER_BENCH={{\"segments\":64,\"iters\":{iters},\"legacy_snapshot_ms\":{legacy_ms:.3},\"streaming_active_wal_ms\":{wal_ms:.3},\"streaming_oldest_segment_ms\":{old_ms:.3},\"wal_speedup\":{:.2},\"oldest_speedup\":{:.2}}}",
        legacy_ms / wal_ms.max(1e-6),
        legacy_ms / old_ms.max(1e-6)
    );
}
