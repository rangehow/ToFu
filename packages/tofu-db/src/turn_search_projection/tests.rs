#[test]
fn cached_grams_preserve_exact_bloom_bits_with_unicode_and_collisions() {
    fn reference(value: &str) -> [u8; super::BLOOM_BYTES] {
        let chars: Vec<char> = value.chars().collect();
        let mut bloom = [0_u8; super::BLOOM_BYTES];
        for width in [2, 3] {
            for window in chars.windows(width) {
                let gram: String = window.iter().collect();
                let hash = super::digest(b"tofu-db:turn-search:gram:v1\0", &[gram.as_bytes()]);
                for index in 0..super::BLOOM_HASHES {
                    let bit = u16::from_be_bytes([hash[index * 2], hash[index * 2 + 1]]) as usize
                        % (super::BLOOM_BYTES * 8);
                    bloom[bit / 8] |= 1 << (bit % 8);
                }
            }
        }
        bloom
    }
    let mixed: String = (0..20_000)
        .map(|i| ['a', '中', '🙂', '\0', '\u{301}', 'Ω', '\n', 'z'][(i * i + i / 7) % 8])
        .collect();
    for value in [
        String::new(),
        "a".into(),
        "中🙂".into(),
        "0123456789abcdef".repeat(1_000),
        mixed,
    ] {
        let mut actual = [0_u8; super::BLOOM_BYTES];
        super::bloom_add(&mut actual, &value);
        assert_eq!(actual, reference(&value));
    }
}

#[test]
fn repetitive_search_text_has_bounded_scratch_and_hash_work() {
    assert!(std::mem::size_of::<super::CachedGram>() * super::GRAM_CACHE_ENTRIES <= 4096);
    let value = "0123456789abcdef".repeat(1_000);
    let mut hashes = 0;
    super::visit_cached_grams(&value, |_| hashes += 1);
    assert!(
        hashes < value.len() / 4,
        "repeated grams were hashed {hashes} times"
    );
}

use super::*;
use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Operation};
use std::sync::Arc;
use tempfile::tempdir;

const BUDGET: u64 = 16 * 1024 * 1024;

#[test]
fn stop_during_posting_updates_rolls_back_and_allows_clean_checkpoint() {
    use crate::test_stop_vfs::StopVfs;
    use crate::vfs::Vfs;
    use std::path::Path;
    // "append" stops while a new item emits its postings; "retract" stops
    // while a changed item's remaining postings are recomputed.
    for phase in ["append", "retract"] {
        let vfs = Arc::new(StopVfs::new());
        vfs.create_dir(Path::new("/index")).unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize_with_vfs(Path::new("/index"), vfs.clone(), BUDGET)
                .unwrap();
        let text: String = (0..200).map(|i| format!("oldneedle word{i:04} ")).collect();
        replace(
            &mut projection,
            11,
            "conversation",
            1,
            &[document("old-turn", 1, &text)],
        );
        projection.checkpoint_wal_window_for_shutdown().unwrap();
        // Committed search work in the new WAL window, before the stop.
        projection
            .publish_scope(7, 11, "conversation", 2, "")
            .unwrap();
        projection.database.configure_hot_data_caches(0, 0).unwrap();
        projection.install_stop(Arc::clone(&vfs.stop));
        vfs.arm(if phase == "append" { 15 } else { 3 });
        let new_turn = ScopeItemKey::turn("new-turn");
        let new_documents = [document(
            "new-turn",
            2,
            &text.replace("oldneedle", "newneedle"),
        )];
        let result = if phase == "append" {
            projection.index_scope_items(
                7,
                11,
                "conversation",
                "",
                &[turn_item(&new_turn, &new_documents)],
            )
        } else {
            projection
                .retract_scope_items(
                    7,
                    11,
                    "conversation",
                    &[ScopeItemKey::turn("old-turn")],
                    "",
                    false,
                )
                .map(|_| ())
        };
        assert!(
            vfs.stop.load(std::sync::atomic::Ordering::Acquire),
            "{phase} did not reach injected read: {}",
            vfs.reads()
        );
        assert_eq!(
            result.unwrap_err().kind(),
            io::ErrorKind::Interrupted,
            "{phase}"
        );
        assert!(
            vfs.reads() < 40,
            "{phase} kept scanning after stop: {}",
            vfs.reads()
        );
        assert_eq!(
            projection.search(&request(11, "oldneedle")).unwrap().len(),
            1
        );
        assert!(projection
            .search(&request(11, "newneedle"))
            .unwrap()
            .is_empty());
        // The stop token stays set: checkpoint is a distinct durability
        // operation and must remain usable after cancelled search work.
        projection.checkpoint_wal_window_for_shutdown().unwrap();
        drop(projection);
        let reopened =
            OpenTurnSearchProjection::open_with_vfs(Path::new("/index"), vfs, BUDGET).unwrap();
        assert_eq!(reopened.search(&request(11, "oldneedle")).unwrap().len(), 1);
        assert!(reopened
            .search(&request(11, "newneedle"))
            .unwrap()
            .is_empty());
    }
}

fn document(turn_id: &str, ordinal: u64, text: &str) -> TurnSearchDocument {
    TurnSearchDocument {
        turn_id: turn_id.to_owned(),
        ordinal,
        search_text: text.to_owned(),
        chunk_index: 0,
        role: "user".into(),
        match_field: "content".into(),
    }
}

fn request(owner: u64, query: &str) -> ConversationSearchRequest {
    ConversationSearchRequest {
        tenant_id: 7,
        owner_user_id: owner,
        query: query.to_owned(),
        limit: 50,
        snippet_radius: 10,
    }
}

fn replace(
    projection: &mut OpenTurnSearchProjection,
    owner: u64,
    conversation: &str,
    updated_at: u64,
    documents: &[TurnSearchDocument],
) {
    projection
        .replace_conversation(7, owner, conversation, updated_at, "", documents)
        .unwrap();
}

fn turn_item<'a>(key: &'a ScopeItemKey, documents: &'a [TurnSearchDocument]) -> ScopeItem<'a> {
    ScopeItem {
        key,
        revision: 1,
        content: ScopeItemContent::Documents {
            documents,
            last: true,
        },
    }
}

#[test]
fn startup_admission_blocks_foreign_source_before_any_worker_runs() {
    let directory = tempdir().unwrap();
    let source = uuid::Uuid::new_v4();
    let other_source = uuid::Uuid::new_v4();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    let (activation, _) = projection.prepare_owner(7, 11, source, None).unwrap();
    projection
        .acknowledge_owner_backfill(7, 11, source, activation)
        .unwrap();
    replace(
        &mut projection,
        11,
        "secret",
        100,
        &[document("t1", 1, "old secret")],
    );
    projection.set_owner_indexing(7, 11, false).unwrap();
    assert_eq!(projection.search(&request(11, "secret")).unwrap().len(), 1);

    projection.require_source_admission(other_source);
    assert!(projection
        .search(&request(11, "secret"))
        .unwrap()
        .is_empty());
    assert!(projection.owner_indexing(7, 11).unwrap());
    assert!(projection.set_owner_indexing(7, 11, false).is_err());
    let (activation, pending) = projection.prepare_owner(7, 11, other_source, None).unwrap();
    assert!(pending);
    projection
        .acknowledge_owner_backfill(7, 11, other_source, activation)
        .unwrap();
    projection.set_owner_indexing(7, 11, true).unwrap();
    assert!(projection
        .search(&request(11, "secret"))
        .unwrap()
        .is_empty());
    replace(
        &mut projection,
        11,
        "new",
        200,
        &[document("t2", 1, "new phrase")],
    );
    projection.set_owner_indexing(7, 11, false).unwrap();
    assert_eq!(
        projection.search(&request(11, "new phrase")).unwrap().len(),
        1
    );
    assert!(!projection.owner_indexing(7, 11).unwrap());
}

#[test]
fn startup_admission_rechecks_stale_ready_flags_per_owner() {
    let directory = tempdir().unwrap();
    let source = uuid::Uuid::new_v4();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    let mut activations = Vec::new();
    for owner in [11, 22] {
        let (activation, _) = projection.prepare_owner(7, owner, source, None).unwrap();
        projection
            .acknowledge_owner_backfill(7, owner, source, activation)
            .unwrap();
        activations.push(activation);
        replace(
            &mut projection,
            owner,
            "shared-id",
            100,
            &[document("t1", 1, "needle")],
        );
        projection.set_owner_indexing(7, owner, false).unwrap();
    }
    projection.checkpoint_wal_window_for_shutdown().unwrap();
    drop(projection);
    let mut projection = OpenTurnSearchProjection::open(directory.path(), BUDGET).unwrap();
    projection.require_source_admission(source);
    for owner in [11, 22] {
        assert!(projection.owner_indexing(7, owner).unwrap());
        assert!(projection
            .search(&request(owner, "needle"))
            .unwrap()
            .is_empty());
    }
    assert!(
        !projection
            .prepare_owner(7, 11, source, Some(activations[0]))
            .unwrap()
            .1
    );
    projection.set_owner_indexing(7, 11, true).unwrap();
    assert_eq!(projection.search(&request(11, "needle")).unwrap().len(), 1);
    assert!(projection.owner_indexing(7, 11).unwrap());
    assert!(projection
        .search(&request(22, "needle"))
        .unwrap()
        .is_empty());
    projection.set_owner_indexing(7, 11, false).unwrap();
    assert!(!projection.owner_indexing(7, 11).unwrap());
    projection.set_owner_indexing(7, 22, false).unwrap();
    assert!(!projection.owner_indexing(7, 22).unwrap());
}

#[test]
fn phrase_multi_turn_and_owner_order_semantics_match_contract() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    replace(
        &mut projection,
        11,
        "older",
        100,
        &[document("t1", 1, "the quick brown fox")],
    );
    replace(
        &mut projection,
        11,
        "newer",
        200,
        &[
            document("t2", 1, "alpha here"),
            document("t3", 2, "gamma there"),
        ],
    );
    replace(
        &mut projection,
        12,
        "private",
        300,
        &[document("t4", 1, "fox")],
    );

    let fox = projection.search(&request(11, "FOX")).unwrap();
    assert_eq!(
        fox.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
        ["older"]
    );
    assert!(fox[0].snippet.contains("fox"));
    let across_turns = projection.search(&request(11, "alpha gamma")).unwrap();
    assert_eq!(
        across_turns,
        [ConversationSearchHit {
            id: "newer".to_owned(),
            snippet: "…alpha here…".to_owned(),
            role: Some("user".into()),
            match_field: "content".into(),
            turn_id: Some("t2".into()),
            ordinal: Some(1),
        }]
    );
    assert!(projection.search(&request(11, "a")).unwrap().is_empty());
}

#[test]
fn a_new_scope_is_invisible_until_published_and_a_changed_item_retracts_old_text() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    projection
        .stage_conversation(
            7,
            11,
            "conversation",
            "",
            &[document("t1", 1, "old phrase")],
        )
        .unwrap();
    assert!(projection
        .search(&request(11, "old phrase"))
        .unwrap()
        .is_empty());
    projection
        .publish_scope(7, 11, "conversation", 100, "")
        .unwrap();
    assert_eq!(
        projection.search(&request(11, "old phrase")).unwrap().len(),
        1
    );
    // The source moved the Turn to a new revision: the scope retracts the
    // recorded item and indexes the new text under the same scope.
    let source = std::collections::BTreeMap::from([("t1".to_owned(), 2)]);
    let diff = projection
        .diff_scope(7, 11, "conversation", &source, &[])
        .unwrap();
    assert_eq!(diff.retract, [ScopeItemKey::turn("t1")]);
    assert_eq!(diff.turns, [("t1".to_owned(), 2)]);
    projection
        .retract_scope_items(7, 11, "conversation", &diff.retract, "", diff.rebuild)
        .unwrap();
    let key = ScopeItemKey::turn("t1");
    let documents = [document("t1", 1, "new phrase")];
    projection
        .index_scope_items(
            7,
            11,
            "conversation",
            "",
            &[ScopeItem {
                key: &key,
                revision: 2,
                content: ScopeItemContent::Documents {
                    documents: &documents,
                    last: true,
                },
            }],
        )
        .unwrap();
    projection
        .publish_scope(7, 11, "conversation", 200, "")
        .unwrap();
    assert!(projection
        .search(&request(11, "old phrase"))
        .unwrap()
        .is_empty());
    assert_eq!(
        projection.search(&request(11, "new phrase")).unwrap().len(),
        1
    );
    assert!(projection
        .diff_scope(7, 11, "conversation", &source, &[])
        .unwrap()
        .retract
        .is_empty());
    drop(projection);
    let reopened = OpenTurnSearchProjection::open(directory.path(), BUDGET).unwrap();
    assert_eq!(
        reopened.search(&request(11, "new phrase")).unwrap().len(),
        1
    );
}

#[test]
fn phrase_pass_precedes_word_pass_and_equal_timestamps_sort_id_descending() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    replace(
        &mut projection,
        11,
        "z-word-only",
        300,
        &[
            document("t1", 1, "alpha apart"),
            document("t2", 2, "gamma apart"),
        ],
    );
    replace(
        &mut projection,
        11,
        "a-phrase",
        100,
        &[document("t3", 1, "literal alpha gamma phrase")],
    );
    for id in ["a", "aa", "b"] {
        replace(
            &mut projection,
            11,
            id,
            200,
            &[document(id, 1, "same_time_literal_%")],
        );
    }
    let mixed = projection.search(&request(11, "alpha gamma")).unwrap();
    assert_eq!(
        mixed.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
        ["a-phrase", "z-word-only"]
    );
    let tied = projection.search(&request(11, "literal_%")).unwrap();
    assert_eq!(
        tied.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
        ["b", "aa", "a"]
    );
}

#[test]
fn query_deadline_stops_before_projection_scan() {
    let directory = tempfile::tempdir().unwrap();
    let projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    let error = projection
        .search_until(&request(7, "deadline"), || true)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn logical_budget_rejects_page_without_exposing_it() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), 8192).unwrap();
    let key = ScopeItemKey::turn("t1");
    let documents = [document("t1", 1, &"bounded ".repeat(512))];
    let error = projection
        .index_scope_items(7, 11, "conversation", "", &[turn_item(&key, &documents)])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
    assert!(projection
        .search(&request(11, "bounded"))
        .unwrap()
        .is_empty());
}

#[test]
fn owner_activation_fences_old_index_without_rebuilding_unchanged_launches() {
    let directory = tempdir().unwrap();
    let source = uuid::Uuid::new_v4();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    let (a, _) = projection.prepare_owner(7, 11, source, None).unwrap();
    projection
        .acknowledge_owner_backfill(7, 11, source, a)
        .unwrap();
    replace(
        &mut projection,
        11,
        "old",
        1,
        &[document("t", 1, "oldneedle")],
    );
    let (other, _) = projection.prepare_owner(7, 22, source, None).unwrap();
    projection
        .acknowledge_owner_backfill(7, 22, source, other)
        .unwrap();
    replace(
        &mut projection,
        22,
        "other",
        1,
        &[document("t", 1, "otherneedle")],
    );
    drop(projection);
    let mut projection = OpenTurnSearchProjection::open(directory.path(), BUDGET).unwrap();
    assert_eq!(
        projection.prepare_owner(7, 11, source, Some(a)).unwrap(),
        (a, false)
    );
    assert_eq!(
        projection.search(&request(11, "oldneedle")).unwrap().len(),
        1
    );
    let (next_a, pending) = projection
        .prepare_owner(7, 11, source, Some(uuid::Uuid::new_v4()))
        .unwrap();
    assert!(pending);
    assert_ne!(
        next_a, a,
        "A→B→A must generate a new activation, not recycle A's identity"
    );
    assert!(projection
        .search(&request(11, "oldneedle"))
        .unwrap()
        .is_empty());
    assert!(projection
        .acknowledge_owner_backfill(7, 11, source, a)
        .is_err());
    assert_eq!(
        projection
            .prepare_owner(7, 22, source, Some(other))
            .unwrap(),
        (other, false)
    );
    assert_eq!(
        projection
            .search(&request(22, "otherneedle"))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn legacy_uuid_only_marker_rebuilds_once() {
    let directory = tempdir().unwrap();
    let source = uuid::Uuid::new_v4();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    let (activation, _) = projection.prepare_owner(7, 11, source, None).unwrap();
    projection
        .acknowledge_owner_backfill(7, 11, source, activation)
        .unwrap();
    let mut transaction = projection.database.begin(7, 11).unwrap();
    let format_key = key(&transaction, "search_format", b"version").unwrap();
    projection
        .database
        .entity_put(
            &mut transaction,
            format_key,
            [&[FORMAT_VERSION, 1], source.as_bytes().as_slice()].concat(),
        )
        .unwrap();
    projection.database.commit(transaction).unwrap();
    let (next, pending) = projection.prepare_owner(7, 11, source, None).unwrap();
    assert!(pending);
    assert_ne!(next, activation);
    projection
        .acknowledge_owner_backfill(7, 11, source, next)
        .unwrap();
    assert_eq!(
        projection.prepare_owner(7, 11, source, Some(next)).unwrap(),
        (next, false)
    );
}

#[test]
fn every_earlier_format_marker_wipes_and_rebuilds_the_projection() {
    for version in FIRST_MARKER_FORMAT_VERSION..FORMAT_VERSION {
        for acknowledged in [false, true] {
            for uuid_only in [false, true] {
                let directory = tempdir().unwrap();
                let source = uuid::Uuid::new_v4();
                let mut projection =
                    OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
                let (activation, _) = projection.prepare_owner(7, 11, source, None).unwrap();
                projection
                    .acknowledge_owner_backfill(7, 11, source, activation)
                    .unwrap();
                replace(
                    &mut projection,
                    11,
                    "stale",
                    1,
                    &[document("t", 1, "staleneedle")],
                );
                let mut transaction = projection.database.begin(7, 11).unwrap();
                let format_key = key(&transaction, "search_format", b"version").unwrap();
                let mut marker = vec![version, u8::from(acknowledged)];
                marker.extend_from_slice(source.as_bytes());
                if !uuid_only {
                    marker.extend_from_slice(activation.as_bytes());
                }
                projection
                    .database
                    .entity_put(&mut transaction, format_key, marker)
                    .unwrap();
                projection.database.commit(transaction).unwrap();

                let (next, pending) = projection
                    .prepare_owner(7, 11, source, Some(activation))
                    .unwrap_or_else(|error| {
                        panic!("format {version} marker must rebuild, not fail: {error}")
                    });
                assert!(pending);
                assert_ne!(next, activation);
                assert!(projection
                    .search(&request(11, "staleneedle"))
                    .unwrap()
                    .is_empty());
                projection
                    .acknowledge_owner_backfill(7, 11, source, next)
                    .unwrap();
                assert_eq!(
                    projection.prepare_owner(7, 11, source, Some(next)).unwrap(),
                    (next, false)
                );
            }
        }
    }
}

#[test]
fn newer_format_marker_fails_closed_without_wiping() {
    let directory = tempdir().unwrap();
    let source = uuid::Uuid::new_v4();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    let (activation, _) = projection.prepare_owner(7, 11, source, None).unwrap();
    projection
        .acknowledge_owner_backfill(7, 11, source, activation)
        .unwrap();
    replace(
        &mut projection,
        11,
        "kept",
        1,
        &[document("t", 1, "keptneedle")],
    );
    projection
        .set_format_marker_version_for_test(7, 11, FORMAT_VERSION + 1)
        .unwrap();
    let error = projection
        .prepare_owner(7, 11, source, Some(activation))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    projection
        .set_format_marker_version_for_test(7, 11, FORMAT_VERSION)
        .unwrap();
    assert_eq!(
        projection
            .prepare_owner(7, 11, source, Some(activation))
            .unwrap(),
        (activation, false)
    );
    assert_eq!(
        projection.search(&request(11, "keptneedle")).unwrap().len(),
        1
    );
}

#[test]
fn disposable_upgrade_binds_source_and_preserves_other_owners() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    let first_source = uuid::Uuid::new_v4();
    let (activation, pending) = projection.prepare_owner(7, 11, first_source, None).unwrap();
    assert!(pending);
    assert_eq!(
        projection.prepare_owner(7, 11, first_source, None).unwrap(),
        (activation, true)
    );
    projection
        .acknowledge_owner_backfill(7, 11, first_source, activation)
        .unwrap();
    replace(
        &mut projection,
        11,
        "local",
        1,
        &[document("t", 1, "needle")],
    );
    replace(
        &mut projection,
        12,
        "foreign",
        1,
        &[document("t", 1, "needle")],
    );
    assert!(
        !projection
            .prepare_owner(7, 11, first_source, Some(activation))
            .unwrap()
            .1
    );
    assert!(
        projection
            .prepare_owner(7, 11, uuid::Uuid::new_v4(), Some(activation))
            .unwrap()
            .1
    );
    assert!(projection
        .search(&request(11, "needle"))
        .unwrap()
        .is_empty());
    assert_eq!(projection.search(&request(12, "needle")).unwrap().len(), 1);
    let reopened = OpenTurnSearchProjection::open(directory.path(), BUDGET);
    assert!(
        reopened.is_err(),
        "live projection lease must remain exclusive"
    );
}

#[test]
fn digest_posting_upgrade_retires_only_the_selected_owner_and_stays_pending() {
    for old_version in [2_u8, 3] {
        let directory = tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
        let source = uuid::Uuid::new_v4();
        let (old_activation, _) = projection.prepare_owner(7, 11, source, None).unwrap();
        projection
            .acknowledge_owner_backfill(7, 11, source, old_activation)
            .unwrap();
        replace(
            &mut projection,
            11,
            "local",
            1,
            &[document("t", 1, "oldneedle")],
        );
        replace(
            &mut projection,
            12,
            "foreign",
            1,
            &[document("t", 1, "foreignneedle")],
        );
        let mut tx = projection.database.begin(7, 11).unwrap();
        let format_key = key(&tx, "search_format", b"version").unwrap();
        projection
            .database
            .entity_put(
                &mut tx,
                format_key,
                [
                    &[old_version, 1],
                    source.as_bytes().as_slice(),
                    old_activation.as_bytes().as_slice(),
                ]
                .concat(),
            )
            .unwrap();
        // A real old packed-digest posting must be retired without decoding
        // it as an ID list. The other owner's dictionary must survive.
        let posting_key = key(&tx, GRAM_NAMESPACE, &gram_digest(b"old")).unwrap();
        projection
            .database
            .entity_put(
                &mut tx,
                posting_key,
                [&[old_version, 0], scope_digest("local", "g").as_slice()].concat(),
            )
            .unwrap();
        projection.database.commit(tx).unwrap();
        drop(projection);
        let mut projection = OpenTurnSearchProjection::open(directory.path(), BUDGET).unwrap();
        let (activation, pending) = projection
            .prepare_owner(7, 11, source, Some(old_activation))
            .unwrap();
        assert!(pending);
        assert_ne!(activation, old_activation);
        assert!(projection
            .search(&request(11, "oldneedle"))
            .unwrap()
            .is_empty());
        assert_eq!(
            projection
                .search(&request(12, "foreignneedle"))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(gram_row_count(&projection, 11), 0);
        let mut tx = projection.database.begin(7, 11).unwrap();
        assert_eq!(
            generation_dictionary::lookup(
                &projection.database,
                &mut tx,
                &scope_digest("local", "g")
            )
            .unwrap(),
            None
        );
        assert_eq!(read_usage(&projection.database, &mut tx).unwrap(), 0);
        drop(tx);
        drop(projection);
        let mut projection = OpenTurnSearchProjection::open(directory.path(), BUDGET).unwrap();
        assert_eq!(
            projection
                .prepare_owner(7, 11, source, Some(old_activation))
                .unwrap(),
            (activation, true)
        );
        assert!(projection
            .acknowledge_owner_backfill(7, 11, source, old_activation)
            .is_err());
        replace(
            &mut projection,
            11,
            "local",
            2,
            &[document("t", 1, "newneedle")],
        );
        projection
            .acknowledge_owner_backfill(7, 11, source, activation)
            .unwrap();
        assert_eq!(
            projection
                .prepare_owner(7, 11, source, Some(activation))
                .unwrap(),
            (activation, false)
        );
        assert_eq!(
            projection.search(&request(11, "newneedle")).unwrap().len(),
            1
        );
    }
}

#[test]
fn empty_headers_and_titles_consume_the_owner_budget_and_are_reclaimed() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), 8192).unwrap();
    let mut inserted = 0;
    for index in 0..100 {
        let id = format!("header-{index}");
        if let Err(error) = projection.publish_scope(7, 11, &id, index, "") {
            assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
            break;
        }
        inserted += 1;
    }
    assert!(inserted > 0 && inserted < 100);
    for index in 0..inserted {
        projection
            .remove_conversation(7, 11, &format!("header-{index}"))
            .unwrap();
    }
    let mut transaction = projection.database.begin(7, 11).unwrap();
    let leftover = read_usage(&projection.database, &mut transaction).unwrap();
    if leftover != 0 {
        let (start, end) = EntityKey::prefix_range(7, 11, GRAM_NAMESPACE, b"").unwrap();
        let rows = projection
            .database
            .entity_scan(&mut transaction, &start, &end, 1000)
            .unwrap();
        eprintln!("leftover usage {leftover}, {} gram rows", rows.len());
        let (start, end) = EntityKey::prefix_range(7, 11, GRAM_EXCLUSION_NAMESPACE, b"").unwrap();
        let rows = projection
            .database
            .entity_scan(&mut transaction, &start, &end, 1000)
            .unwrap();
        eprintln!("{} exclusion rows", rows.len());
    }
    assert_eq!(
        leftover,
        generation_dictionary::retained_counter_bytes(&projection.database, &mut transaction)
            .unwrap()
    );
    drop(transaction);
    projection.publish_scope(7, 11, "title", 1, "").unwrap();
    assert_eq!(
        projection
            .retract_scope_items(7, 11, "title", &[], &"x".repeat(2000), false)
            .unwrap_err()
            .kind(),
        io::ErrorKind::OutOfMemory
    );
    assert_eq!(
        projection
            .publish_scope(7, 11, "fresh", 1, &"x".repeat(2000))
            .unwrap_err()
            .kind(),
        io::ErrorKind::OutOfMemory
    );
}

fn gram_list_for(
    projection: &OpenTurnSearchProjection,
    owner: u64,
    gram: &str,
) -> io::Result<Option<GramList>> {
    let mut transaction = projection.database.begin(7, owner)?;
    let posting_key = key(&transaction, GRAM_NAMESPACE, &gram_digest(gram.as_bytes()))?;
    match projection
        .database
        .entity_get(&mut transaction, &posting_key)?
    {
        None => Ok(None),
        Some(raw) => Ok(Some(decode_gram_list(&raw)?)),
    }
}

fn scope_of(projection: &OpenTurnSearchProjection, owner: u64, conversation_id: &str) -> String {
    let mut transaction = projection.database.begin(7, owner).unwrap();
    projection
        .current_scope(&mut transaction, conversation_id)
        .unwrap()
        .expect("conversation has a scope")
        .0
        .scope
}

fn excluded(projection: &OpenTurnSearchProjection, owner: u64, conversation_id: &str) -> bool {
    let scope = scope_of(projection, owner, conversation_id);
    let mut transaction = projection.database.begin(7, owner).unwrap();
    let exclusion_key = key(
        &transaction,
        GRAM_EXCLUSION_NAMESPACE,
        &scope_digest(conversation_id, &scope),
    )
    .unwrap();
    projection
        .database
        .entity_get(&mut transaction, &exclusion_key)
        .unwrap()
        .is_some()
}

fn gram_contains(
    projection: &OpenTurnSearchProjection,
    owner: u64,
    gram: &str,
    conversation_id: &str,
) -> bool {
    let digest = scope_digest(
        conversation_id,
        &scope_of(projection, owner, conversation_id),
    );
    match gram_list_for(projection, owner, gram).unwrap() {
        Some(GramList::Entries(entries)) => {
            let mut transaction = projection.database.begin(7, owner).unwrap();
            generation_dictionary::lookup(&projection.database, &mut transaction, &digest)
                .unwrap()
                .is_some_and(|id| entries.contains(&id))
        }
        Some(GramList::Omni) => panic!("gram {gram} unexpectedly universal"),
        None => false,
    }
}

fn set_gram_state(projection: &mut OpenTurnSearchProjection, owner: u64, state: u8) {
    let mut transaction = projection.database.begin(7, owner).unwrap();
    let stored_key = gram_state_key(&transaction).unwrap();
    projection
        .database
        .entity_put(&mut transaction, stored_key, vec![state])
        .unwrap();
    projection.database.commit(transaction).unwrap();
}

fn gram_row_count(projection: &OpenTurnSearchProjection, owner: u64) -> usize {
    let mut transaction = projection.database.begin(7, owner).unwrap();
    let (start, end) = EntityKey::prefix_range(7, owner, GRAM_NAMESPACE, b"").unwrap();
    let mut total = 0;
    let mut start = start;
    loop {
        let rows = projection
            .database
            .entity_scan(&mut transaction, &start, &end, 1000)
            .unwrap();
        total += rows.len();
        if rows.len() < 1000 {
            return total;
        }
        let mut next = rows.last().unwrap().0.key_bytes().to_vec();
        next.push(0);
        start = key(&transaction, GRAM_NAMESPACE, &next).unwrap();
    }
}

#[test]
fn gram_postings_follow_the_scope_lifecycle() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    projection
        .replace_conversation(
            7,
            11,
            "conversation",
            100,
            "alpha title",
            &[
                document("t1", 1, "needle body"),
                document("t2", 2, "second turn"),
            ],
        )
        .unwrap();
    for gram in ["eed", "tur", "alp", "con", "n"] {
        assert!(
            gram_contains(&projection, 11, gram, "conversation"),
            "{gram} posting missing after build"
        );
    }
    assert!(gram_list_for(&projection, 11, "zzq").unwrap().is_none());
    let scope = scope_of(&projection, 11, "conversation");
    // Retracting both items and retitling removes exactly the grams no
    // remaining text, title or ID emits; the new item adds its own.
    projection
        .replace_conversation(
            7,
            11,
            "conversation",
            200,
            "other",
            &[document("t3", 1, "fresh content")],
        )
        .unwrap();
    assert_eq!(scope_of(&projection, 11, "conversation"), scope);
    assert!(!gram_contains(&projection, 11, "eed", "conversation"));
    assert!(gram_contains(&projection, 11, "esh", "conversation"));
    assert!(gram_contains(&projection, 11, "oth", "conversation"));
    assert!(!gram_contains(&projection, 11, "alp", "conversation"));
    assert!(gram_contains(&projection, 11, "con", "conversation"));
    // A gram shared by retracted and remaining text stays posted.
    assert!(gram_contains(&projection, 11, "t", "conversation"));
    // Removal retracts the rest.
    projection
        .remove_conversation(7, 11, "conversation")
        .unwrap();
    assert_eq!(gram_row_count(&projection, 11), 0);
    let mut transaction = projection.database.begin(7, 11).unwrap();
    assert_eq!(
        read_usage(&projection.database, &mut transaction).unwrap(),
        generation_dictionary::retained_counter_bytes(&projection.database, &mut transaction)
            .unwrap()
    );
}

#[test]
fn one_retraction_removes_more_items_than_a_transaction_can_retire_as_ranges() {
    // A compaction or an explicit rebuild retracts many items at once;
    // each item's rows are two key ranges, and one transaction retires at
    // most MAX_ENTITY_RETIRED_RANGES of them.
    let items = crate::generated_tofudb_ir::MAX_ENTITY_RETIRED_RANGES as u64;
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    let many: Vec<_> = (0..items)
        .map(|index| document(&format!("t{index:03}"), index, &format!("oldneedle{index}")))
        .collect();
    replace(&mut projection, 11, "conversation", 100, &many);
    assert_eq!(
        projection.search(&request(11, "oldneedle7")).unwrap().len(),
        1
    );
    replace(
        &mut projection,
        11,
        "conversation",
        200,
        &[document("fresh", 1, "freshneedle")],
    );
    assert!(projection
        .search(&request(11, "oldneedle"))
        .unwrap()
        .is_empty());
    assert_eq!(
        projection
            .search(&request(11, "freshneedle"))
            .unwrap()
            .len(),
        1
    );
    // Exact accounting: the same owner bytes as a projection that only
    // ever indexed the remaining Turn.
    let fresh_directory = tempdir().unwrap();
    let mut fresh = OpenTurnSearchProjection::initialize(fresh_directory.path(), BUDGET).unwrap();
    replace(
        &mut fresh,
        11,
        "conversation",
        200,
        &[document("fresh", 1, "freshneedle")],
    );
    let usage = |projection: &OpenTurnSearchProjection| {
        let mut transaction = projection.database.begin(7, 11).unwrap();
        read_usage(&projection.database, &mut transaction).unwrap()
    };
    assert_eq!(usage(&projection), usage(&fresh));
}

#[test]
fn an_item_record_past_one_entity_value_pages_its_entries_and_retracts_exactly() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    let usage = |projection: &OpenTurnSearchProjection| {
        let mut transaction = projection.database.begin(7, 11).unwrap();
        read_usage(&projection.database, &mut transaction).unwrap()
    };
    projection
        .publish_scope(7, 11, "conversation", 1, "")
        .unwrap();
    let empty = usage(&projection);
    // One archive item with one ~100-byte chunk identity per message,
    // written SOURCE_PAGE_ROWS documents per transaction: its record
    // crosses the inline bound part-way and keeps growing as pages.
    let key = ScopeItemKey::archive("archive");
    let documents: Vec<_> = (0..200u64)
        .map(|index| {
            document(
                &format!("history:[\"archive\",{index}]{}", "x".repeat(80)),
                index,
                &format!("pagedneedle{index:03}"),
            )
        })
        .collect();
    let pages: Vec<_> = documents.chunks(SOURCE_PAGE_ROWS).collect();
    for (index, page) in pages.iter().enumerate() {
        projection
            .index_scope_items(
                7,
                11,
                "conversation",
                "",
                &[ScopeItem {
                    key: &key,
                    revision: 0,
                    content: ScopeItemContent::Documents {
                        documents: page,
                        last: index + 1 == pages.len(),
                    },
                }],
            )
            .unwrap();
    }
    let mut transaction = projection.database.begin(7, 11).unwrap();
    let header = projection
        .current_scope(&mut transaction, "conversation")
        .unwrap()
        .unwrap()
        .0;
    let state = projection
        .load_item(&mut transaction, &header, &key)
        .unwrap()
        .unwrap();
    drop(transaction);
    assert!(state.complete);
    assert_eq!(state.entries.len(), 200);
    assert!(encode_item(&state).unwrap().pages.len() > 1);
    assert_eq!(
        projection
            .search(&request(11, "pagedneedle199"))
            .unwrap()
            .len(),
        1
    );
    projection
        .retract_scope_items(7, 11, "conversation", &[key], "", false)
        .unwrap();
    assert_eq!(usage(&projection), empty);
    let mut transaction = projection.database.begin(7, 11).unwrap();
    let (start, end) = EntityKey::prefix_range(7, 11, ITEM_ENTRIES_NAMESPACE, b"").unwrap();
    assert!(projection
        .database
        .entity_scan(&mut transaction, &start, &end, 16)
        .unwrap()
        .is_empty());
}

#[test]
fn interrupted_item_postings_retract_before_it_is_indexed_again() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    // The first page of a two-page item: its record stays incomplete.
    let key = ScopeItemKey::turn("t1");
    let documents = [document("t1", 1, "abandoned text")];
    projection
        .index_scope_items(
            7,
            11,
            "conversation",
            "",
            &[ScopeItem {
                key: &key,
                revision: 1,
                content: ScopeItemContent::Documents {
                    documents: &documents,
                    last: false,
                },
            }],
        )
        .unwrap();
    assert!(gram_contains(&projection, 11, "ban", "conversation"));
    // Even at an unchanged source revision the incomplete item is retracted.
    let source = std::collections::BTreeMap::from([("t1".to_owned(), 1)]);
    let diff = projection
        .diff_scope(7, 11, "conversation", &source, &[])
        .unwrap();
    assert_eq!(diff.retract, [ScopeItemKey::turn("t1")]);
    assert_eq!(diff.turns, [("t1".to_owned(), 1)]);
    projection
        .retract_scope_items(7, 11, "conversation", &diff.retract, "", diff.rebuild)
        .unwrap();
    assert!(!gram_contains(&projection, 11, "ban", "conversation"));
    let replacement = [document("t1", 1, "replacement text")];
    projection
        .index_scope_items(7, 11, "conversation", "", &[turn_item(&key, &replacement)])
        .unwrap();
    projection
        .publish_scope(7, 11, "conversation", 200, "")
        .unwrap();
    assert!(gram_contains(&projection, 11, "pla", "conversation"));
    assert_eq!(
        projection.search(&request(11, "abandoned")).unwrap().len(),
        0
    );
    assert_eq!(
        projection
            .search(&request(11, "replacement"))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn gram_emission_budget_trip_degrades_and_the_walk_still_answers() {
    let directory = tempdir().unwrap();
    // Room for one conversation's content plus a bounded slice of its
    // postings; the emission must trip into DEGRADED, never overspend.
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), 16 * 1024).unwrap();
    let key = ScopeItemKey::turn("t1");
    let documents = [document(
        "t1",
        1,
        &(0..200)
            .map(|i| format!("distinct{i} search"))
            .collect::<Vec<_>>()
            .join(" "),
    )];
    projection
        .index_scope_items(7, 11, "conversation", "", &[turn_item(&key, &documents)])
        .unwrap();
    let mut transaction = projection.database.begin(7, 11).unwrap();
    assert_eq!(
        read_gram_state(&projection.database, &mut transaction).unwrap(),
        Some(GRAM_STATE_DEGRADED)
    );
    assert!(read_usage(&projection.database, &mut transaction).unwrap() <= 16 * 1024);
    drop(transaction);
    projection
        .publish_scope(7, 11, "conversation", 100, "")
        .unwrap();
    // Degraded means the exact legacy walk, with the same answer.
    assert_eq!(
        projection.search(&request(11, "distinct42")).unwrap().len(),
        1
    );
    projection
        .remove_conversation(7, 11, "conversation")
        .unwrap();
    let mut transaction = projection.database.begin(7, 11).unwrap();
    assert_eq!(
        read_usage(&projection.database, &mut transaction).unwrap(),
        generation_dictionary::retained_counter_bytes(&projection.database, &mut transaction)
            .unwrap(),
        "retraction frees charged postings even after a degradation"
    );
}

#[test]
fn common_gram_list_promotes_to_universal_and_search_stays_exact() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    for index in 0..(GRAM_LIST_MAX_ENTRIES + 5) {
        replace(
            &mut projection,
            11,
            &format!("conversation-{index:03}"),
            index as u64,
            &[document("t1", 1, "commonterm payload")],
        );
    }
    assert!(matches!(
        gram_list_for(&projection, 11, "omm").unwrap(),
        Some(GramList::Omni)
    ));
    set_gram_state(&mut projection, 11, GRAM_STATE_READY);
    let hits = projection.search(&request(11, "commonterm")).unwrap();
    assert_eq!(hits.len(), 50);
    assert!(hits.iter().all(|hit| hit.snippet.contains("commonterm")));
}

#[test]
fn gram_list_codec_rejects_malformed_values() {
    let mut oversized = vec![FORMAT_VERSION, 0];
    oversized.extend_from_slice(
        &posting_codec::encode(
            &(1..=GRAM_LIST_MAX_ENTRIES as u64 + 1).collect::<Vec<_>>(),
            8192,
        )
        .unwrap(),
    );
    for raw in [
        vec![0],
        vec![FORMAT_VERSION],
        vec![FORMAT_VERSION, 2],
        vec![FORMAT_VERSION, 1, 0],
        vec![FORMAT_VERSION, 0, 1, 0],
        oversized,
    ] {
        assert!(decode_gram_list(&raw).is_err(), "accepted {raw:?}");
    }
    let mut entries = vec![1_u64, 2, 3];
    assert!(matches!(
        decode_gram_list(&encode_gram_entries(&entries).unwrap()).unwrap(),
        GramList::Entries(_)
    ));
    entries.swap(0, 2);
    assert!(encode_gram_entries(&entries).is_err());
}

fn diverse_document(turn_id: &str, ordinal: u64, seed: u64, chars: usize) -> TurnSearchDocument {
    // A deterministic high-diversity alphabet stream: thousands of
    // distinct grams per document, to force posting-write overflow.
    let mut value = String::new();
    let mut state = seed;
    while value.chars().count() < chars {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        value.push(char::from_u32(0x20 + (state >> 33) as u32 % 0x5F).unwrap_or('x'));
    }
    document(turn_id, ordinal, &value)
}

#[test]
fn overflowing_page_excludes_one_conversation_and_keeps_the_index() {
    let directory = tempdir().unwrap();
    let mut projection = OpenTurnSearchProjection::initialize(directory.path(), BUDGET).unwrap();
    projection
        .replace_conversation(
            7,
            11,
            "huge",
            100,
            "",
            &(0..4u64)
                .map(|i| diverse_document(&format!("t{i}"), i, 77 + i, 4_096))
                .collect::<Vec<_>>(),
        )
        .unwrap();
    assert!(
        excluded(&projection, 11, "huge"),
        "an overflowing page must exclude the conversation scope"
    );
    replace(
        &mut projection,
        11,
        "small",
        200,
        &[document("t1", 1, "needle")],
    );
    set_gram_state(&mut projection, 11, GRAM_STATE_READY);
    // The indexed conversation resolves through postings; the excluded
    // one is always walked and still answers.
    assert_eq!(projection.search(&request(11, "needle")).unwrap().len(), 1);
    let huge_text_probe = {
        let text: String = {
            let mut state = 77u64;
            let mut value = String::new();
            while value.chars().count() < 64 {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                value.push(char::from_u32(0x20 + (state >> 33) as u32 % 0x5F).unwrap_or('x'));
            }
            value
        };
        text.chars().skip(3).take(12).collect::<String>()
    };
    assert_eq!(
        projection
            .search(&request(11, &huge_text_probe))
            .unwrap()
            .len(),
        1,
        "excluded conversation must still answer through the exact walk"
    );
    // Retracting the overflowing items leaves content whose grams fit one
    // emission: the scope is indexed again and its exclusion is cleared.
    replace(
        &mut projection,
        11,
        "huge",
        300,
        &[document("t9", 1, "needle")],
    );
    assert!(!excluded(&projection, 11, "huge"));
    assert!(gram_contains(&projection, 11, "eed", "huge"));
    assert!(gram_contains(&projection, 11, "hug", "huge"));
    assert_eq!(
        projection
            .search(&request(11, &huge_text_probe))
            .unwrap()
            .len(),
        0
    );
}

fn prepared_simulated_projection(vfs: Arc<DeterministicVfs>) -> OpenTurnSearchProjection {
    vfs.create_dir(Path::new("/search")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut projection =
        OpenTurnSearchProjection::initialize_with_vfs(Path::new("/search"), vfs, BUDGET).unwrap();
    replace(
        &mut projection,
        11,
        "conversation",
        100,
        &[document("turn", 1, "old durable phrase")],
    );
    projection
}

/// The write under test: a new item plus an oversized one, so its rows,
/// item records, header and the coverage counter move in one commit.
fn index_new_items(projection: &mut OpenTurnSearchProjection) -> io::Result<()> {
    let new_turn = ScopeItemKey::turn("new-turn");
    let oversized = ScopeItemKey::turn("oversized-turn");
    let documents = [document("new-turn", 2, "new durable phrase")];
    projection.index_scope_items(
        7,
        11,
        "conversation",
        "",
        &[
            turn_item(&new_turn, &documents),
            ScopeItem {
                key: &oversized,
                revision: 1,
                content: ScopeItemContent::Oversized,
            },
        ],
    )
}

fn assert_recovered_scope_write(vfs: Arc<DeterministicVfs>) {
    vfs.arm_fault(None).unwrap();
    vfs.crash().unwrap();
    let projection =
        OpenTurnSearchProjection::open_with_vfs(Path::new("/search"), vfs, BUDGET).unwrap();
    let old = projection
        .search(&request(11, "old durable phrase"))
        .unwrap();
    let new = projection
        .search(&request(11, "new durable phrase"))
        .unwrap();
    assert_eq!(old.len(), 1, "recovery lost committed text");
    assert_eq!(
        projection.source_incomplete(7, 11).unwrap(),
        !new.is_empty()
    );
    assert!(!projection.source_incomplete(7, 12).unwrap());
    let source = std::collections::BTreeMap::from([
        ("new-turn".to_owned(), 1),
        ("oversized-turn".to_owned(), 1),
        ("turn".to_owned(), 1),
    ]);
    let diff = projection
        .diff_scope(7, 11, "conversation", &source, &[])
        .unwrap();
    assert!(diff.retract.is_empty());
    if new.is_empty() {
        assert_eq!(
            diff.turns,
            [("new-turn".to_owned(), 1), ("oversized-turn".to_owned(), 1)],
            "item records disagree with the recovered rows"
        );
    } else {
        assert!(
            diff.turns.is_empty(),
            "item records disagree with the recovered rows"
        );
    }
}

#[test]
fn every_scope_write_io_fault_recovers_the_state_before_or_after_it() {
    let baseline_vfs = Arc::new(DeterministicVfs::new(None));
    let mut baseline = prepared_simulated_projection(Arc::clone(&baseline_vfs));
    baseline_vfs.arm_fault(None).unwrap();
    index_new_items(&mut baseline).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = Arc::new(DeterministicVfs::new(None));
        let mut projection = prepared_simulated_projection(Arc::clone(&vfs));
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = index_new_items(&mut projection);
        drop(projection);
        assert_recovered_scope_write(vfs);
    }

    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = Arc::new(DeterministicVfs::new(None));
        let mut projection = prepared_simulated_projection(Arc::clone(&vfs));
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = index_new_items(&mut projection);
        drop(projection);
        assert_recovered_scope_write(vfs);
    }
}
#[test]
fn gram_dense_rebuilds_stay_within_transaction_reference_boundary() {
    let directory = tempdir().unwrap();
    let mut projection =
        OpenTurnSearchProjection::initialize(directory.path(), 4 * 1024 * 1024 * 1024).unwrap();
    let mut state = 0xd5a1_804b_56c2_9041_u64;
    for index in 0..128_u64 {
        let mut text = String::with_capacity(32 * 1024);
        for _ in 0..32 * 1024 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            text.push(b"0123456789abcdef"[(state & 15) as usize] as char);
        }
        if index >= 35 {
            let root = projection.database.authority_state_root();
            let mut leaves = 0_u64;
            let mut leaf_bytes = 0_u64;
            let mut posting_rows = 0_u64;
            let mut posting_bytes = 0_u64;
            let mut max_posting = 0_usize;

            let metrics = crate::entity::visit_entity_page_graph_with_values(
                root,
                |id| projection.database.read_block_for_test(id),
                |_, bytes| {
                    if bytes.starts_with(b"TDBENT01") && bytes[12] == 0 {
                        leaves += 1;
                        leaf_bytes += bytes.len() as u64;
                    }
                    Ok(())
                },
                |key, bytes| {
                    if key.namespace() == GRAM_NAMESPACE {
                        posting_rows += 1;
                        posting_bytes += bytes.len() as u64;
                        max_posting = max_posting.max(bytes.len());
                        decode_gram_list(bytes)?;
                    }
                    Ok(())
                },
            )
            .unwrap();
            eprintln!("dense_search_physical_tree before_conversation={index} pages={} leaves={leaves} leaf_bytes={leaf_bytes} posting_rows={posting_rows} posting_bytes={posting_bytes} max_posting_bytes={max_posting}",metrics.page_count);
        }
        let before = crate::fsync_stats::stage_calls(crate::fsync_stats::STAGE_STORE_PAGE);
        let conversation = format!("dense-{index:04}");
        let documents: Vec<_> = text
            .as_bytes()
            .chunks(CHUNK_CHARACTERS)
            .enumerate()
            .map(|(chunk, bytes)| {
                let mut value = document("t1", 1, std::str::from_utf8(bytes).unwrap());
                value.chunk_index = chunk as u32;
                value
            })
            .collect();
        let result =
            projection.replace_conversation(7, 11, &conversation, index + 1, "", &documents);
        let pages = crate::fsync_stats::stage_calls(crate::fsync_stats::STAGE_STORE_PAGE) - before;
        eprintln!("dense_search_reference_probe conversation={index} stored_pages={pages} append_error={:?}", result.as_ref().err());
        result.unwrap_or_else(|error| {
            panic!("dense conversation {index} failed after {pages} page stores: {error}")
        });
    }
    set_gram_state(&mut projection, 11, GRAM_STATE_READY);
    assert_eq!(projection.search(&request(11, "dense-")).unwrap().len(), 50);
    assert_eq!(
        projection.search(&request(11, "dense-0127")).unwrap().len(),
        1
    );
    projection.remove_conversation(7, 11, "dense-0127").unwrap();
    assert!(projection
        .search(&request(11, "dense-0127"))
        .unwrap()
        .is_empty());
    drop(projection);
    let projection =
        OpenTurnSearchProjection::open(directory.path(), 4 * 1024 * 1024 * 1024).unwrap();
    assert_eq!(
        projection.search(&request(11, "dense-0126")).unwrap().len(),
        1
    );
    assert!(projection
        .search(&request(11, "dense-0127"))
        .unwrap()
        .is_empty());
}

#[test]
fn decode_item_rejects_undefined_flag_bits() {
    let mut valid = Vec::new();
    valid.push(FORMAT_VERSION);
    valid.push(ITEM_TURN);
    // Undefined flag bit (0x08) must be rejected even if numeric value <= (3 | ITEM_FLAG_PAGED).
    let undefined_bit = (0..8u8)
        .map(|shift| 1u8 << shift)
        .find(|&bit| bit & (3 | ITEM_FLAG_PAGED) == 0)
        .expect("at least one undefined flag bit exists");
    valid.push(undefined_bit);
    valid.extend_from_slice(&1u64.to_be_bytes());
    valid.extend_from_slice(&0u64.to_be_bytes());
    valid.extend_from_slice(&2u32.to_be_bytes());
    valid.extend_from_slice(b"t1");
    valid.extend_from_slice(&0u32.to_be_bytes());
    assert!(matches!(
        decode_item(&valid),
        Err(err) if err.kind() == io::ErrorKind::InvalidData
    ));
}
