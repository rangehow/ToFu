use std::io;
use std::time::Duration;

use serde_json::{json, Value};

use crate::authority::AuthorityDatabase;
use crate::entity::EntityKey;
use crate::generated_storage_operations::StorageOperationKind;
use crate::stream::{StreamEvent, StreamKey};

use super::response::{result_bytes, IrSlots};
use super::slots::SparseSlotValues;
use super::*;

fn key() -> EntityKey {
    EntityKey::new(7, 11, "ir-test", b"key").unwrap()
}

fn query(steps: Vec<TransactionIrStep>, result: TransactionIrResult) -> TransactionIr {
    TransactionIr {
        tenant_id: 7,
        owner_user_id: 11,
        operation: "record.get".to_owned(),
        operation_kind: StorageOperationKind::Query,
        steps,
        result,
        command_effects: None,
    }
}

#[test]
fn response_proof_follows_actual_slots_and_is_invalidated_before_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let record = crate::versioned_document::record_key(7, 11, "proof", "row").unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    crate::versioned_document::put(
        &database,
        &mut transaction,
        crate::versioned_document::PutRequest {
            key: record.clone(),
            namespace: "proof".into(),
            logical_key: "row".into(),
            value_json: br#"{"items":[1,true,"text"]}"#.to_vec(),
            expected_version: Some(0),
            updated_at_ms: 1,
        },
    )
    .unwrap();
    database.commit(transaction).unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    let projection = crate::versioned_document::get_with_response_proof(
        &database,
        &mut transaction,
        &record,
        "proof",
        "row",
    )
    .unwrap();
    let mut slots = IrSlots::new();
    slots.set_projection(0, projection);
    let selected = TransactionIrResult::SlotOrLiteral {
        slot: 0,
        missing: b"null".to_vec(),
    };
    let proven = result_bytes(&selected, &mut slots).unwrap();
    assert!(proven.json_proven());
    assert!(crate::response_json::validate(&proven).is_ok());
    assert!(proven.clone().json_proven());
    // The operation remains record.get, but a literal can never inherit
    // the previously selected slot's certificate.
    let literal = result_bytes(
        &TransactionIrResult::Literal(b"not JSON".to_vec()),
        &mut slots,
    )
    .unwrap();
    assert!(!literal.json_proven());
    assert!(crate::response_json::validate(&literal).is_err());
    assert!(slots.bytes[0].is_none());
    assert!(!slots.json_proven[0]);
    slots.set_projection(
        0,
        crate::versioned_document::get_with_response_proof(
            &database,
            &mut transaction,
            &record,
            "proof",
            "row",
        )
        .unwrap(),
    );
    slots[0].as_mut().unwrap().as_mut().unwrap()[0] = b'!';
    let mutated = result_bytes(&selected, &mut slots).unwrap();
    assert!(!mutated.json_proven());
    assert!(crate::response_json::validate(&mutated).is_err());
    slots[0] = Some(None);
    let missing = result_bytes(&selected, &mut slots).unwrap();
    assert!(!missing.json_proven());
    assert_eq!(missing.into_bytes(), b"null");
    slots[0] = Some(Some(b"{}".to_vec()));
    assert!(!result_bytes(&selected, &mut slots).unwrap().json_proven());
}

#[test]
fn final_result_transfers_large_allocation_and_preserves_missing_and_invalid_slots() {
    let mut slots = IrSlots::new();
    let bytes = vec![b' '; 1024 * 1024];
    let pointer = bytes.as_ptr();
    let capacity = bytes.capacity();
    slots[0] = Some(Some(bytes));
    let selected = TransactionIrResult::SlotOrLiteral {
        slot: 0,
        missing: b"null".to_vec(),
    };
    let response = result_bytes(&selected, &mut slots).unwrap();
    assert_eq!(response.bytes.as_ptr(), pointer);
    assert_eq!(response.bytes.capacity(), capacity);
    assert_eq!(response.len(), 1024 * 1024);
    assert!(!response.json_proven());
    assert!(result_bytes(&selected, &mut slots).is_err());
    slots[0] = Some(None);
    assert_eq!(
        result_bytes(&selected, &mut slots).unwrap().into_bytes(),
        b"null"
    );
    let invalid = TransactionIrResult::SlotOrLiteral {
        slot: usize::MAX,
        missing: Vec::new(),
    };
    assert!(result_bytes(&invalid, &mut slots).is_err());
}

fn settled_receipt_response_fixture() -> crate::turn::SettledAppendResponse {
    let directory = tempfile::tempdir().unwrap();
    let database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::append_settled_with_receipt_proof(
        &database,
        &mut transaction,
        &crate::turn::AppendSettledRequest {
            conversation_id: "receipt-producer".into(),
            actor: "human".into(),
            status: "completed".into(),
            projection_json: br#"{"content":"escaped \n text","ok":false}"#.to_vec(),
            projection_timestamp: None,
            settlement_json: br#"{"outcome":"completed"}"#.to_vec(),
            lane_id: "main".into(),
            command_id: "producer-command".into(),
            kind: "message".into(),
            run_id: String::new(),
            turn_id: "producer-turn".into(),
            attempt_id: None,
            created_at_ms: 1000,
            committed_at_ms: 1000,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: true,
                title: "Producer".into(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1000,
            },
        },
    )
    .unwrap()
}

#[test]
fn receipt_proof_follows_only_selected_immutable_producer_bytes() {
    let selected = TransactionIrResult::SlotOrLiteral {
        slot: 0,
        missing: b"null".to_vec(),
    };
    let mut slots = IrSlots::new();
    slots.set_settled_append_response(0, settled_receipt_response_fixture());
    let response = result_bytes(&selected, &mut slots).unwrap();
    assert!(response.receipt_cacheable_proven);
    assert!(
        !response.json_proven(),
        "receipt policy is not an integrity proof"
    );
    crate::response_json::validate(&response).unwrap();
    let parsed: Value = serde_json::from_slice(&response).unwrap();
    assert!(parsed.get("ok").is_none());
    assert_eq!(parsed["turn"]["projection"]["ok"], Value::Bool(false));
    assert!(!slots.receipt_cacheable_proven[0]);
    assert!(result_bytes(&selected, &mut slots).is_err());
    let exported = response.into_bytes();
    assert!(!IrResponse::unverified(exported).receipt_cacheable_proven);

    slots.set_settled_append_response(0, settled_receipt_response_fixture());
    let replacement = slots[0].as_mut().unwrap().as_mut().unwrap();
    replacement.clear();
    replacement.extend_from_slice(br#"{"ok":false}"#);
    assert!(
        !result_bytes(&selected, &mut slots)
            .unwrap()
            .receipt_cacheable_proven
    );

    slots.set_settled_append_response(0, settled_receipt_response_fixture());
    let literal =
        result_bytes(&TransactionIrResult::Literal(b"null".to_vec()), &mut slots).unwrap();
    assert!(!literal.receipt_cacheable_proven);
    slots[1] = Some(Some(br#"{"ok":false}"#.to_vec()));
    let alternate = TransactionIrResult::SlotOrLiteral {
        slot: 1,
        missing: b"null".to_vec(),
    };
    assert!(
        !result_bytes(&alternate, &mut slots)
            .unwrap()
            .receipt_cacheable_proven
    );
    slots.set_projection(0, None);
    assert!(
        !result_bytes(&selected, &mut slots)
            .unwrap()
            .receipt_cacheable_proven
    );
    eprintln!(
        "receipt_resource_layout: slots={} response={} slot_payloads={} slot_count={}",
        std::mem::size_of::<IrSlots>(),
        std::mem::size_of::<IrResponse>(),
        std::mem::size_of::<SparseSlotValues<Option<Option<Vec<u8>>>>>(),
        slots.bytes.len()
    );
}

#[test]
fn response_proof_does_not_survive_serialized_receipt_replay() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let record = crate::versioned_document::record_key(7, 11, "proof", "row").unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    crate::versioned_document::put(
        &database,
        &mut transaction,
        crate::versioned_document::PutRequest {
            key: record.clone(),
            namespace: "proof".into(),
            logical_key: "row".into(),
            value_json: b"[1,2]".to_vec(),
            expected_version: Some(0),
            updated_at_ms: 1,
        },
    )
    .unwrap();
    database.commit(transaction).unwrap();
    let mut command =
        stream_command(StreamKey::new(7, 11, "task_event", b"proof-receipt").unwrap());
    command.steps.push(TransactionIrStep::VersionedDocumentGet {
        key: record,
        namespace: "proof".into(),
        logical_key: "row".into(),
        slot: 0,
    });
    command.result = TransactionIrResult::SlotOrLiteral {
        slot: 0,
        missing: b"null".to_vec(),
    };
    command.command_effects.as_mut().unwrap().store_receipt = true;
    let initial = execute_transaction_ir_with_json_proof(
        &mut database,
        &command,
        &mut Vec::new(),
        Duration::MAX,
    )
    .unwrap();
    assert!(initial.json_proven());
    let before = database.wal_len().unwrap();
    let replay = execute_transaction_ir_with_json_proof(
        &mut database,
        &command,
        &mut Vec::new(),
        Duration::MAX,
    )
    .unwrap();
    assert!(!replay.json_proven());
    assert_eq!(initial.into_bytes(), replay.into_bytes());
    assert_eq!(database.wal_len().unwrap(), before);
}

#[test]
fn response_proof_is_not_inferred_from_raw_entity_reads_or_operation_names() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    database
        .entity_put(&mut transaction, key(), b"not JSON".to_vec())
        .unwrap();
    database.commit(transaction).unwrap();
    let ir = query(
        vec![TransactionIrStep::EntityRead {
            key: key(),
            slot: 0,
        }],
        TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
    );
    let result = execute_transaction_ir_with_json_proof(
        &mut database,
        &ir,
        &mut Vec::new(),
        Duration::MAX,
    )
    .unwrap();
    assert!(!result.json_proven());
    assert_eq!(result.into_bytes(), b"not JSON");
}

#[test]
fn turn_sync_changes_honors_the_execution_deadline_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for index in 0..2_u64 {
        let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::turn::append_settled(
            &database,
            &mut seed,
            &crate::turn::AppendSettledRequest {
                conversation_id: "deadline-conversation".to_owned(),
                actor: "assistant".to_owned(),
                status: "pending".to_owned(),
                projection_json:
                    br#"{"content":"","thinking":"","segments":[],"toolRounds":[]}"#.to_vec(),
                projection_timestamp: None,
                settlement_json: b"{}".to_vec(),
                lane_id: "main".to_owned(),
                command_id: format!("command-deadline-{index}"),
                kind: "reply".to_owned(),
                run_id: String::new(),
                turn_id: format!("deadline-turn-{index}"),
                attempt_id: Some(format!("deadline-attempt-{index}")),
                created_at_ms: 1,
                committed_at_ms: 1,
                defaults: crate::conversation_header::TurnDefaults {
                    allow_create: true,
                    title: "Deadline fixture".to_owned(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 1,
                },
            },
        )
        .unwrap();
        database.commit(seed).unwrap();
    }
    let ir = query(
        vec![TransactionIrStep::TurnSyncChanges {
            conversation_id: "deadline-conversation".to_owned(),
            after: 0,
            limit: 500,
            max_bytes: None,
            slot: 0,
        }],
        TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
    );
    // A spent budget reaches the read loop as `deadline_elapsed` instead of
    // a silent caught-up page; an unbounded budget returns the full page.
    let error = execute_transaction_ir_with_deadline(
        &mut database,
        &ir,
        &mut Vec::new(),
        Duration::ZERO,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    let full = execute_transaction_ir_with_deadline(
        &mut database,
        &ir,
        &mut Vec::new(),
        Duration::MAX,
    )
    .unwrap();
    let page: Value = serde_json::from_slice(&full).unwrap();
    assert_eq!(page["events"].as_array().unwrap().len(), 2);
    assert_eq!(page["hasMore"], json!(false));
}

fn stream_command(key: StreamKey) -> TransactionIr {
    TransactionIr {
        tenant_id: 7,
        owner_user_id: 11,
        operation: "event.append".to_owned(),
        operation_kind: StorageOperationKind::Command,
        steps: vec![TransactionIrStep::StreamAppend {
            key,
            expected_next_sequence: 1,
            events: vec![
                StreamEvent::new(2_000, "delta", br#"{"text":"x"}"#.to_vec()).unwrap(),
            ],
        }],
        result: TransactionIrResult::Literal(br#"{"inserted":true}"#.to_vec()),
        command_effects: Some(TransactionIrCommandEffects {
            legacy_receipt_owner_bound: false,
            command_id: "natural-event-key".to_owned(),
            request_digest: [4; 32],
            alternate_request_digest: None,
            request_id: "request-event-1".to_owned(),
            schema_version: 57,
            registry_version: 37,
            committed_at_ms: 2_000,
            outbox_payload: br#"{"operation":"event.append"}"#.to_vec(),
            store_receipt: false,
        }),
    }
}

#[test]
fn rotation_admission_precedes_semantic_work_but_preserves_receipt_replay_and_reads() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let stream = StreamKey::new(7, 11, "task_event", b"rotation-event").unwrap();
    let mut command = stream_command(stream);
    command.command_effects.as_mut().unwrap().store_receipt = true;
    let committed = execute_transaction_ir(&mut database, &command).unwrap();
    let engine = database.engine_mut_for_test();
    let store = engine.block_store_shared();
    let registration = store.register_background_packer().unwrap();
    let prepared = match engine.try_prepare_rotation_checkpoint().unwrap() {
        crate::engine::RotationCheckpointPreparation::Ready(prepared) => prepared,
        other => panic!("expected rotation, got {other:?}"),
    };
    let outcome = crate::engine::encode_rotation_segments(&prepared).unwrap();
    // Capture a legacy single-WAL snapshot before attaching the driver:
    // its install still retires window writes and requires this fence.
    engine.attach_rotation_driver();
    engine
        .commit_transaction(b"window", &[b"pending payload"])
        .unwrap();
    let mut adoption = engine.prepare_pack_publication_for_test();
    assert_eq!(
        engine
            .finish_rotation_checkpoint(prepared, Ok(outcome))
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(engine.online_rotation_blocks_writes());
    let wal_before = database.wal_len().unwrap();
    let staged_before = store.pending_staged_bytes().unwrap();

    assert_eq!(
        execute_transaction_ir(&mut database, &command).unwrap(),
        committed
    );
    let mut conflicting_replay = command.clone();
    conflicting_replay
        .command_effects
        .as_mut()
        .unwrap()
        .request_digest = [99; 32];
    assert_eq!(
        execute_transaction_ir(&mut database, &conflicting_replay)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        execute_transaction_ir(
            &mut database,
            &query(
                Vec::new(),
                TransactionIrResult::Literal(b"readable".to_vec())
            )
        )
        .unwrap(),
        b"readable"
    );

    let mut fresh = command.clone();
    fresh.command_effects.as_mut().unwrap().command_id = "new-command".to_owned();
    // The old stream position is deliberately stale. While fenced, the
    // write must be parked before even evaluating this semantic conflict.
    assert_eq!(
        execute_transaction_ir(&mut database, &fresh)
            .unwrap_err()
            .kind(),
        io::ErrorKind::ResourceBusy
    );
    assert_eq!(database.wal_len().unwrap(), wal_before);
    assert_eq!(store.pending_staged_bytes().unwrap(), staged_before);

    let published = crate::engine::publish_prepared_pack_adoption(&mut adoption);
    database
        .engine_mut_for_test()
        .finish_pack_adoption(adoption, published)
        .unwrap();
    drop(registration);
    let crate::engine::RotationWork::Deferred(prepared, outcome) =
        database.take_prepared_rotation().unwrap().unwrap()
    else {
        panic!()
    };
    database
        .finish_rotation_checkpoint(prepared, Ok(outcome))
        .unwrap();
    assert_eq!(
        execute_transaction_ir(&mut database, &fresh)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        execute_transaction_ir(&mut database, &command).unwrap(),
        committed
    );
}

#[test]
fn ordered_step_demand_exceeds_former_quota_with_late_conflict_rollback_and_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let stream = StreamKey::new(7, 11, "task_event", b"step-demand").unwrap();
    let make_key =
        |ordinal: u64| EntityKey::new(7, 11, "ir-test", &ordinal.to_be_bytes()).unwrap();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut command = stream_command(stream.clone());
        let mut tail = command.steps.pop().unwrap();
        if let TransactionIrStep::StreamAppend {
            expected_next_sequence,
            ..
        } = &mut tail
        {
            *expected_next_sequence = 2;
        }
        command.steps = (0..1001_u64)
            .map(|ordinal| TransactionIrStep::EntityPut {
                key: make_key(ordinal),
                value: ordinal.to_be_bytes().to_vec(),
                condition: EntityWriteCondition::Always,
            })
            .collect();
        command.steps.push(tail);
        command.validate().unwrap();
        let before = database.wal_len().unwrap();
        assert_eq!(
            execute_transaction_ir(&mut database, &command)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(database.wal_len().unwrap(), before);
        let mut read = database.begin(7, 11).unwrap();
        for ordinal in 0..1001 {
            assert_eq!(
                database.entity_get(&mut read, &make_key(ordinal)).unwrap(),
                None
            );
        }
        drop(read);
        if let TransactionIrStep::StreamAppend {
            expected_next_sequence,
            ..
        } = command.steps.last_mut().unwrap()
        {
            *expected_next_sequence = 1;
        }
        assert_eq!(
            execute_transaction_ir(&mut database, &command).unwrap(),
            br#"{"inserted":true}"#
        );
    }
    let database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    for ordinal in 0..1001_u64 {
        assert_eq!(
            database.entity_get(&mut read, &make_key(ordinal)).unwrap(),
            Some(ordinal.to_be_bytes().to_vec())
        );
    }
    assert_eq!(
        database
            .stream_read(7, 11, &stream, 1, 2)
            .unwrap()
            .events
            .len(),
        1
    );
}

#[test]
fn sparse_slot_demand_exceeds_former_capacity_and_large_identifier_reopens_exactly() {
    let directory = tempfile::tempdir().unwrap();
    let source_key =
        |ordinal: u64| EntityKey::new(7, 11, "ir-test", &ordinal.to_be_bytes()).unwrap();
    let target_key = |ordinal: u64| {
        EntityKey::new(7, 11, "ir-test", format!("target-{ordinal}").as_bytes()).unwrap()
    };
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut seed = database.begin(7, 11).unwrap();
        for ordinal in 0..513_u64 {
            database
                .entity_put(
                    &mut seed,
                    source_key(ordinal),
                    ordinal.to_be_bytes().to_vec(),
                )
                .unwrap();
        }
        database.commit(seed).unwrap();
        let stream = StreamKey::new(7, 11, "task_event", b"slot-demand").unwrap();
        let mut command = stream_command(stream);
        command.steps.clear();
        for ordinal in 0..513_u64 {
            command.steps.push(TransactionIrStep::EntityRead {
                key: source_key(ordinal),
                slot: ordinal as usize,
            });
            command.steps.push(TransactionIrStep::EntityPut {
                key: target_key(ordinal),
                value: ordinal.to_be_bytes().to_vec(),
                condition: EntityWriteCondition::SlotPresent(ordinal as usize),
            });
        }
        command.steps.push(TransactionIrStep::EntityRead {
            key: source_key(512),
            slot: usize::MAX,
        });
        command.result = TransactionIrResult::SlotOrLiteral {
            slot: usize::MAX,
            missing: Vec::new(),
        };
        command.validate().unwrap();
        let mut duplicate = command.clone();
        duplicate.steps.push(TransactionIrStep::EntityRead {
            key: source_key(0),
            slot: 0,
        });
        assert!(duplicate.validate().is_err());
        let mut unread = command.clone();
        unread.steps.push(TransactionIrStep::EntityPut {
            key: target_key(999),
            value: Vec::new(),
            condition: EntityWriteCondition::SlotPresent(999),
        });
        assert!(unread.validate().is_err());
        assert_eq!(
            execute_transaction_ir(&mut database, &command).unwrap(),
            512_u64.to_be_bytes()
        );
    }
    let database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    for ordinal in 0..513_u64 {
        assert_eq!(
            database
                .entity_get(&mut read, &target_key(ordinal))
                .unwrap(),
            Some(ordinal.to_be_bytes().to_vec())
        );
    }
}

#[test]
fn sparse_slot_proof_and_residency_follow_touched_identifiers() {
    let mut slots = IrSlots::new();
    assert!(slots.bytes.get(usize::MAX).is_none());
    assert_eq!(slots.bytes.len(), 0);
    slots.set_settled_append_response(usize::MAX, settled_receipt_response_fixture());
    assert_eq!(slots.bytes.len(), 1);
    let selected = TransactionIrResult::SlotOrLiteral {
        slot: usize::MAX,
        missing: Vec::new(),
    };
    assert!(slots.receipt_cacheable_proven[usize::MAX]);
    slots[usize::MAX].as_mut().unwrap().as_mut().unwrap()[0] = b'!';
    assert!(!slots.receipt_cacheable_proven[usize::MAX]);
    assert!(
        !result_bytes(&selected, &mut slots)
            .unwrap()
            .receipt_cacheable_proven
    );
    assert_eq!(slots.bytes.len(), 1);
    eprintln!(
        "sparse_ir_slots: resident_header_bytes={} touched_slots={}",
        std::mem::size_of::<IrSlots>(),
        slots.bytes.len()
    );
}

#[test]
fn literal_demand_exceeds_former_aggregate_quota_with_atomic_rollback_and_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let make_key =
        |ordinal: u64| EntityKey::new(7, 11, "ir-test", &ordinal.to_be_bytes()).unwrap();
    let stream = StreamKey::new(7, 11, "task_event", b"literal-demand").unwrap();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut command = stream_command(stream.clone());
        let mut tail = command.steps.pop().unwrap();
        if let TransactionIrStep::StreamAppend {
            expected_next_sequence,
            ..
        } = &mut tail
        {
            *expected_next_sequence = 2;
        }
        command.steps = (0..1501_u64)
            .map(|ordinal| TransactionIrStep::EntityPut {
                key: make_key(ordinal),
                value: vec![(ordinal % 251) as u8; 7000],
                condition: EntityWriteCondition::Always,
            })
            .collect();
        command.steps.push(tail);
        command.result = TransactionIrResult::Literal(vec![b'x'; 9 * 1024 * 1024]);
        command.validate().unwrap();
        let before = database.wal_len().unwrap();
        assert_eq!(
            execute_transaction_ir(&mut database, &command)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(database.wal_len().unwrap(), before);
        let mut read = database.begin(7, 11).unwrap();
        for ordinal in 0..1501 {
            assert!(database
                .entity_get(&mut read, &make_key(ordinal))
                .unwrap()
                .is_none());
        }
        drop(read);
        if let TransactionIrStep::StreamAppend {
            expected_next_sequence,
            ..
        } = command.steps.last_mut().unwrap()
        {
            *expected_next_sequence = 1;
        }
        let response = execute_transaction_ir(&mut database, &command).unwrap();
        if let TransactionIrResult::Literal(expected) = &command.result {
            assert_eq!(response.len(), expected.len());
            assert_eq!(blake3::hash(&response), blake3::hash(expected));
        } else {
            panic!("literal fixture changed");
        }
    }
    let database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    for ordinal in 0..1501_u64 {
        let value = database
            .entity_get(&mut read, &make_key(ordinal))
            .unwrap()
            .unwrap();
        assert_eq!(value.len(), 7000);
        assert!(value.iter().all(|byte| *byte == (ordinal % 251) as u8));
    }
    assert_eq!(
        database
            .stream_read(7, 11, &stream, 1, 2)
            .unwrap()
            .events
            .len(),
        1
    );
}

#[test]
fn validation_rejects_query_writes_and_uninitialized_slots() {
    assert!(query(
        vec![TransactionIrStep::EntityPut {
            key: key(),
            value: b"value".to_vec(),
            condition: EntityWriteCondition::Always,
        }],
        TransactionIrResult::Literal(b"result".to_vec()),
    )
    .validate()
    .is_err());
    assert!(query(
        Vec::new(),
        TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"missing".to_vec(),
        },
    )
    .validate()
    .is_err());
    assert!(query(
        vec![TransactionIrStep::EntityPut {
            key: key(),
            value: b"value".to_vec(),
            condition: EntityWriteCondition::SlotMissing(0),
        }],
        TransactionIrResult::Literal(b"result".to_vec()),
    )
    .validate()
    .is_err());
}

#[test]
fn explicit_entity_owner_scope_is_rejected_before_interpretation() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let ir = query(
        vec![TransactionIrStep::EntityRead {
            key: EntityKey::new(7, 12, "ir-test", b"foreign").unwrap(),
            slot: 0,
        }],
        TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"missing".to_vec(),
        },
    );
    assert_eq!(
        execute_transaction_ir(&mut database, &ir)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn stream_append_uses_the_same_atomic_ir_effect_boundary() {
    let directory = tempfile::tempdir().unwrap();
    let key = StreamKey::new(7, 11, "task_event", b"task-1").unwrap();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database
            .configure_logical_outbox(&[55; 32], 1024 * 1024, 128 * 1024)
            .unwrap();
        assert_eq!(
            execute_transaction_ir(&mut database, &stream_command(key.clone())).unwrap(),
            br#"{"inserted":true}"#
        );
        assert_eq!(
            database.logical_outbox_status(7, 11).unwrap().last_sequence,
            1
        );
    }
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[55; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let page = reopened.stream_read(7, 11, &key, 1, 10).unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].event.payload, br#"{"text":"x"}"#);
    assert_eq!(
        reopened.logical_outbox_status(7, 11).unwrap().last_sequence,
        1
    );
}

fn fenced_item(
    task_id: &str,
    sequence: u64,
    require_attempts_live: &[&str],
) -> IndexedStreamAppendItem {
    IndexedStreamAppendItem {
        task_id: task_id.to_owned(),
        worker_claim: None,
        application_sequence: sequence,
        event_type: "delta".to_owned(),
        payload_json: br#"{"type":"delta","text":"x"}"#.to_vec(),
        created_at_ms: 2_000,
        require_attempts_live: require_attempts_live
            .iter()
            .map(|id| (*id).to_owned())
            .collect(),
    }
}

fn fenced_step(
    task_id: &str,
    sequence: u64,
    require_attempts_live: &[&str],
) -> TransactionIrStep {
    let item = fenced_item(task_id, sequence, require_attempts_live);
    TransactionIrStep::IndexedStreamAppend {
        task_id: item.task_id,
        application_sequence: item.application_sequence,
        event_type: item.event_type,
        payload_json: item.payload_json,
        created_at_ms: item.created_at_ms,
        require_attempts_live: item.require_attempts_live,
        worker_claim: item.worker_claim,
        slot: 0,
    }
}

fn fenced_append_command(command_id: &str, step: TransactionIrStep) -> TransactionIr {
    TransactionIr {
        tenant_id: 7,
        owner_user_id: 11,
        operation: "event.append".to_owned(),
        operation_kind: StorageOperationKind::Command,
        steps: vec![step],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: Vec::new(),
        },
        command_effects: Some(TransactionIrCommandEffects {
            legacy_receipt_owner_bound: false,
            command_id: command_id.to_owned(),
            request_digest: [6; 32],
            alternate_request_digest: None,
            request_id: format!("request-{command_id}"),
            schema_version: 57,
            registry_version: 37,
            committed_at_ms: 2_000,
            outbox_payload: br#"{"operation":"event.append"}"#.to_vec(),
            store_receipt: false,
        }),
    }
}

fn seed_fence_attempt(database: &mut AuthorityDatabase, attempt_id: &str, status: &str) {
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::append_settled(
        database,
        &mut seed,
        &crate::turn::AppendSettledRequest {
            conversation_id: format!("fence-conversation-{attempt_id}"),
            actor: "assistant".to_owned(),
            status: status.to_owned(),
            projection_json: br#"{"content":"","thinking":"","segments":[],"toolRounds":[]}"#
                .to_vec(),
            projection_timestamp: None,
            settlement_json: b"{}".to_vec(),
            lane_id: "main".to_owned(),
            command_id: format!("seed-{attempt_id}"),
            kind: "reply".to_owned(),
            run_id: String::new(),
            turn_id: format!("turn-{attempt_id}"),
            attempt_id: Some(attempt_id.to_owned()),
            created_at_ms: 1,
            committed_at_ms: 1,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: true,
                title: "Fence fixture".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1,
            },
        },
    )
    .unwrap();
    database.commit(seed).unwrap();
}

#[test]
fn fenced_indexed_append_enforces_attempt_liveness_in_transaction() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    seed_fence_attempt(&mut database, "fence-live-attempt", "pending");
    seed_fence_attempt(&mut database, "fence-settled-attempt", "completed");

    // A live attempt fence inserts exactly like an unfenced append.
    let live = fenced_append_command(
        "fence-live",
        fenced_step("fence-task-live", 1, &["fence-live-attempt"]),
    );
    let live_result: Value =
        serde_json::from_slice(&execute_transaction_ir(&mut database, &live).unwrap()).unwrap();
    assert_eq!(live_result["inserted"], true);
    assert!(live_result.get("rejected").is_none());

    // A settled attempt rejects the row without failing the command.
    let settled = fenced_append_command(
        "fence-settled",
        fenced_step("fence-task-stale", 1, &["fence-settled-attempt"]),
    );
    let settled_result: Value =
        serde_json::from_slice(&execute_transaction_ir(&mut database, &settled).unwrap())
            .unwrap();
    assert_eq!(settled_result["inserted"], false);
    assert_eq!(settled_result["rejected"], "attempt_not_live");

    // A missing attempt fails closed the same way.
    let missing = fenced_append_command(
        "fence-missing",
        fenced_step("fence-task-missing", 1, &["fence-no-such-attempt"]),
    );
    let missing_result: Value =
        serde_json::from_slice(&execute_transaction_ir(&mut database, &missing).unwrap())
            .unwrap();
    assert_eq!(missing_result["inserted"], false);
    assert_eq!(missing_result["rejected"], "attempt_not_live");

    // The rejected rows never entered the stream.
    let list = query(
        vec![TransactionIrStep::IndexedStreamList {
            task_id: "fence-task-stale".to_owned(),
            after_sequence: None,
            limit: 10,
            types: Vec::new(),
            type_prefixes: Vec::new(),
            payload_types: None,
            inspector_projection: false,
            slot: 0,
        }],
        TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"[]".to_vec(),
        },
    );
    let listed: Value =
        serde_json::from_slice(&execute_transaction_ir(&mut database, &list).unwrap()).unwrap();
    assert_eq!(listed, json!([]));
}

#[test]
fn fenced_indexed_append_batch_rejects_only_the_stale_rows() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    seed_fence_attempt(&mut database, "fence-live-attempt", "pending");
    seed_fence_attempt(&mut database, "fence-settled-attempt", "completed");

    let batch = fenced_append_command(
        "fence-batch",
        TransactionIrStep::IndexedStreamAppendBatch {
            items: vec![
                fenced_item("fence-task-a", 1, &["fence-live-attempt"]),
                fenced_item("fence-task-b", 1, &["fence-settled-attempt"]),
                fenced_item("fence-task-c", 1, &[]),
            ],
            slot: 0,
        },
    );
    let result: Value =
        serde_json::from_slice(&execute_transaction_ir(&mut database, &batch).unwrap())
            .unwrap();
    assert_eq!(result["inserted"], 2);
    assert_eq!(result["deduplicated"], 0);
    assert_eq!(result["rejected"], 1);
    let results = result["results"].as_array().unwrap();
    assert_eq!(results[0]["inserted"], true);
    assert_eq!(results[1]["rejected"], "attempt_not_live");
    assert_eq!(results[2]["inserted"], true);

    // A batch with no fences at all keeps the original append_batch path.
    let plain = fenced_append_command(
        "fence-batch-plain",
        TransactionIrStep::IndexedStreamAppendBatch {
            items: vec![fenced_item("fence-task-d", 1, &[])],
            slot: 0,
        },
    );
    let plain_result: Value =
        serde_json::from_slice(&execute_transaction_ir(&mut database, &plain).unwrap())
            .unwrap();
    assert_eq!(plain_result["inserted"], 1);
    assert_eq!(plain_result["rejected"], 0);
}

#[test]
fn indexed_append_fence_validation_bounds() {
    let oversized = fenced_append_command(
        "fence-overwide",
        fenced_step("fence-task", 1, &["a", "b", "c"]),
    );
    assert_eq!(
        oversized.validate().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    let too_long_id = fenced_append_command(
        "fence-long-id",
        fenced_step("fence-task", 1, &[&"x".repeat(129)]),
    );
    assert_eq!(
        too_long_id.validate().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}
