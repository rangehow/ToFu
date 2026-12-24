//! Domain semantic-executor tests: continuations and live guidance.

use super::*;

fn seed_completed_turn(
    database: &mut AuthorityDatabase,
    conversation_id: &str,
    turn_id: &str,
    parent_content: &str,
) {
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::append_settled(
        database,
        &mut seed,
        &crate::turn::AppendSettledRequest {
            conversation_id: conversation_id.to_owned(),
            actor: "assistant".to_owned(),
            status: "completed".to_owned(),
            projection_json: serde_json::to_vec(&json!({"content": parent_content})).unwrap(),
            projection_timestamp: None,
            settlement_json: b"{}".to_vec(),
            lane_id: "main".to_owned(),
            command_id: format!("{turn_id}-seed"),
            kind: "reply".to_owned(),
            run_id: String::new(),
            turn_id: turn_id.to_owned(),
            attempt_id: None,
            created_at_ms: 1_000,
            committed_at_ms: 1_000,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: true,
                title: "Continuation".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1_000,
            },
        },
    )
    .unwrap();
    database.commit(seed).unwrap();
}

fn continuation_witness(
    database: &mut AuthorityDatabase,
    conversation_id: &str,
    turn_id: &str,
) -> Value {
    let turn = execute(
        database,
        &request(
            "turn.get",
            11,
            json!({"conversation_id": conversation_id, "turn_id": turn_id, "user_id": 11}),
            None,
        ),
        1_100,
    )
    .unwrap();
    crate::model_continuation::settled_witness(turn.as_object().unwrap())
}

fn continuation_projection(messages: Value, turns: Vec<Value>) -> Value {
    json!({"messages": messages, "turns": turns})
}

fn continuation_put_request(conversation_id: &str, projection: Value, command_id: &str) -> Request {
    request(
        "model_continuation.put",
        11,
        json!({
            "user_id": 11,
            "conversation_id": conversation_id,
            "lane_id": "main",
            "projection": projection,
        }),
        Some(command_id),
    )
}

fn continuation_get_request(conversation_id: &str) -> Request {
    request(
        "model_continuation.get",
        11,
        json!({
            "user_id": 11,
            "conversation_id": conversation_id,
            "lane_id": "main",
        }),
        None,
    )
}

#[test]
fn model_continuation_is_owner_scoped_frontier_cas_idempotent_and_durable() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    seed_completed_turn(&mut database, "cont-conversation", "cont-turn", "answer");
    let witness = continuation_witness(&mut database, "cont-conversation", "cont-turn");
    let projection = continuation_projection(
        json!([{"role": "user", "content": "q"}, {"role": "assistant", "content": "answer"}]),
        vec![witness.clone()],
    );
    assert_eq!(
        execute(
            &mut database,
            &continuation_get_request("cont-conversation"),
            1_200
        )
        .unwrap(),
        Value::Null
    );
    // Malformed and foreign-witness candidates never replace state.
    let mut malformed = projection.clone();
    malformed["messages"] = json!([]);
    assert_eq!(
        execute(
            &mut database,
            &continuation_put_request("cont-conversation", malformed, "cont-put-bad"),
            1_201
        )
        .unwrap(),
        Value::Bool(false)
    );
    let foreign = continuation_projection(
        json!([{"role": "assistant", "content": "answer"}]),
        vec![json!(["foreign-turn", witness[1].clone()])],
    );
    assert_eq!(
        execute(
            &mut database,
            &continuation_put_request("cont-conversation", foreign, "cont-put-foreign"),
            1_202
        )
        .unwrap(),
        Value::Bool(false)
    );
    // First write at frontier 1.
    assert_eq!(
        execute(
            &mut database,
            &continuation_put_request("cont-conversation", projection.clone(), "cont-put-1"),
            1_203
        )
        .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        execute(
            &mut database,
            &continuation_get_request("cont-conversation"),
            1_204
        )
        .unwrap(),
        projection
    );
    // Equal-frontier retry with the identical payload is a read-only
    // idempotent acknowledgement; a diverging payload is rejected.
    assert_eq!(
        execute(
            &mut database,
            &continuation_put_request("cont-conversation", projection.clone(), "cont-put-2"),
            1_205
        )
        .unwrap(),
        Value::Bool(true)
    );
    let mut diverged = projection.clone();
    diverged["messages"][1]["content"] = json!("edited");
    assert_eq!(
        execute(
            &mut database,
            &continuation_put_request("cont-conversation", diverged, "cont-put-3"),
            1_206
        )
        .unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        execute(
            &mut database,
            &continuation_get_request("cont-conversation"),
            1_207
        )
        .unwrap(),
        projection
    );
    // Owner scoping: another owner sees nothing and cannot write.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "model_continuation.get",
                12,
                json!({"user_id": 12, "conversation_id": "cont-conversation", "lane_id": "main"}),
                None,
            ),
            1_208,
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "model_continuation.get",
                12,
                json!({"user_id": 11, "conversation_id": "cont-conversation", "lane_id": "main"}),
                None,
            ),
            1_209,
        ),
        Err(SemanticExecutionError::AuthorityScopeMismatch)
    );
    // A second settled Turn advances the lane ordinal; frontier 2 admits
    // the extended checkpoint, and the stale frontier-1 payload is rejected.
    seed_completed_turn(
        &mut database,
        "cont-conversation",
        "cont-turn-2",
        "answer-2",
    );
    let witness_2 = continuation_witness(&mut database, "cont-conversation", "cont-turn-2");
    let projection_2 = continuation_projection(
        json!([{"role": "assistant", "content": "answer-2"}]),
        vec![witness.clone(), witness_2],
    );
    assert_eq!(
        execute(
            &mut database,
            &continuation_put_request("cont-conversation", projection_2.clone(), "cont-put-4"),
            1_210
        )
        .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        execute(
            &mut database,
            &continuation_put_request("cont-conversation", projection.clone(), "cont-put-5"),
            1_211
        )
        .unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        execute(
            &mut database,
            &continuation_get_request("cont-conversation"),
            1_212
        )
        .unwrap(),
        projection_2
    );
    // Durability across reopen.
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    assert_eq!(
        execute(
            &mut reopened,
            &continuation_get_request("cont-conversation"),
            2_000
        )
        .unwrap(),
        projection_2
    );
    // Delete reports whether a record existed.
    let delete = request(
        "model_continuation.delete",
        11,
        json!({"user_id": 11, "conversation_id": "cont-conversation", "lane_id": "main"}),
        Some("cont-delete-1"),
    );
    assert_eq!(
        execute(&mut reopened, &delete, 2_001).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        execute(
            &mut reopened,
            &continuation_get_request("cont-conversation"),
            2_002
        )
        .unwrap(),
        Value::Null
    );
    let delete_again = request(
        "model_continuation.delete",
        11,
        json!({"user_id": 11, "conversation_id": "cont-conversation", "lane_id": "main"}),
        Some("cont-delete-2"),
    );
    assert_eq!(
        execute(&mut reopened, &delete_again, 2_003).unwrap(),
        Value::Bool(false)
    );
    // A missing conversation never manufactures a record.
    assert_eq!(
        execute(
            &mut reopened,
            &continuation_get_request("missing-conversation"),
            2_004
        )
        .unwrap(),
        Value::Null
    );
}

#[test]
fn terminal_event_settles_continuation_atomically_without_manufactured_acks() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let attempt_id = "cont-settle-attempt".to_owned();
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::append_settled(
        &database,
        &mut seed,
        &crate::turn::AppendSettledRequest {
            conversation_id: "cont-settle-conversation".to_owned(),
            actor: "assistant".to_owned(),
            status: "pending".to_owned(),
            projection_json: serde_json::to_vec(&json!({"content": "draft"})).unwrap(),
            projection_timestamp: None,
            settlement_json: b"{}".to_vec(),
            lane_id: "main".to_owned(),
            command_id: "cont-settle-seed".to_owned(),
            kind: "reply".to_owned(),
            run_id: String::new(),
            turn_id: "cont-settle-turn".to_owned(),
            attempt_id: Some(attempt_id.clone()),
            created_at_ms: 1_000,
            committed_at_ms: 1_000,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: true,
                title: "Settle".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1_000,
            },
        },
    )
    .unwrap();
    database.commit(seed).unwrap();
    let mut bind = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::attempt_bind(
        &database,
        &mut bind,
        &attempt_id,
        "cont-settle-task",
        "",
        1_100,
    )
    .unwrap();
    database.commit(bind).unwrap();

    let terminal = request(
        "turn.event.record",
        11,
        json!({
            "attempt_id": attempt_id,
            "task_id": "cont-settle-task",
            "user_id": 11,
            "terminal": true,
            "status": "completed",
            "slim": true,
            "content": "final",
            "thinking": "done",
            "settlement": {"outcome": "completed", "cause": "finished", "resumeOptions": []},
            "model_continuation": {
                "content": "final",
                "projection": {
                    "messages": [{"role": "assistant", "content": "final"}],
                    "turns": [["cont-settle-turn", "0000000000000000000000000000000000000000000000000000000000000000"]],
                },
            },
            "now": 1_300
        }),
        Some("cont-settle-terminal"),
    );
    let settled = execute(&mut database, &terminal, 1_300).unwrap();
    assert_eq!(settled["model_continuation_status"], "stored");
    let stored = execute(
        &mut database,
        &continuation_get_request("cont-settle-conversation"),
        1_301,
    )
    .unwrap();
    assert_eq!(
        stored["messages"],
        json!([{"role": "assistant", "content": "final"}])
    );
    let stored_witness = stored["turns"][0].as_array().unwrap();
    assert_eq!(stored_witness[0], "cont-settle-turn");
    assert_ne!(
        stored_witness[1],
        "0000000000000000000000000000000000000000000000000000000000000000"
    );
    assert_eq!(stored_witness[1].as_str().unwrap().len(), 64);
    // The settled attempt rejects a second terminal command.
    let second = request(
        "turn.event.record",
        11,
        json!({
            "attempt_id": attempt_id,
            "task_id": "cont-settle-task",
            "user_id": 11,
            "terminal": true,
            "status": "completed",
            "slim": true,
            "content": "final",
            "thinking": "done",
            "settlement": {"outcome": "completed", "cause": "finished", "resumeOptions": []},
            "now": 1_400
        }),
        Some("cont-settle-terminal-2"),
    );
    assert_eq!(
        execute(&mut database, &second, 1_400).unwrap(),
        json!({"applied": false})
    );
}

fn seeded_continuation_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, Value) {
    let mut database =
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap();
    seed_completed_turn(
        &mut database,
        "fault-cont-conversation",
        "fault-cont-turn",
        "durable",
    );
    let witness = continuation_witness(&mut database, "fault-cont-conversation", "fault-cont-turn");
    let projection = continuation_projection(
        json!([{"role": "system", "content": "x".repeat(16 * 1024)},
                   {"role": "assistant", "content": "durable"}]),
        vec![witness],
    );
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    vfs.arm_fault(None).unwrap();
    (database, projection)
}

fn assert_continuation_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    projection: &Value,
) {
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    let stored = execute(
        &mut recovered,
        &continuation_get_request("fault-cont-conversation"),
        2_000,
    )
    .unwrap();
    assert!(
        stored == Value::Null || &stored == projection,
        "partial continuation record recovered: {stored}"
    );
    // Whether the faulted command committed or not, replaying it converges
    // to the stored checkpoint without duplicating or skipping state.
    assert_eq!(
        execute(
            &mut recovered,
            &continuation_put_request(
                "fault-cont-conversation",
                projection.clone(),
                "fault-cont-put"
            ),
            2_001,
        )
        .unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        execute(
            &mut recovered,
            &continuation_get_request("fault-cont-conversation"),
            2_002,
        )
        .unwrap(),
        *projection
    );
}

#[test]
fn every_model_continuation_put_commit_fault_recovers_one_atomic_prefix() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, projection) = seeded_continuation_fault_database(baseline_vfs.clone());
    assert_eq!(
        execute(
            &mut baseline,
            &continuation_put_request(
                "fault-cont-conversation",
                projection.clone(),
                "fault-cont-put"
            ),
            1_500,
        )
        .unwrap(),
        Value::Bool(true)
    );
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_continuation_fault_replay_converges(baseline_vfs, &projection);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, projection) = seeded_continuation_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(
            &mut database,
            &continuation_put_request(
                "fault-cont-conversation",
                projection.clone(),
                "fault-cont-put",
            ),
            1_500,
        );
        drop(database);
        assert_continuation_fault_replay_converges(vfs, &projection);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, projection) = seeded_continuation_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(
            &mut database,
            &continuation_put_request(
                "fault-cont-conversation",
                projection.clone(),
                "fault-cont-put",
            ),
            1_500,
        );
        drop(database);
        assert_continuation_fault_replay_converges(vfs, &projection);
    }
}

#[test]
fn execution_rechecks_deadline_after_admission() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let request = request(
        "desktop.egress_agent.get",
        11,
        json!({"owner_user_id": 11}),
        None,
    );
    let admitted = admit_request(
        &request,
        NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: STORAGE_SCHEMA_VERSION,
        },
        AuthenticatedScope {
            owner_id: 11,
            tenant_id: Some(7),
        },
        request.deadline_unix_ms - 1,
    )
    .unwrap();
    assert_eq!(
        execute_admitted_request(&mut database, admitted, request.deadline_unix_ms).unwrap_err(),
        SemanticExecutionError::DeadlineElapsed
    );
}

// ---- turn_append_large raw admission (2026-09-19): the split raw path
// must produce byte-identical projection/settlement JSON to the legacy
// typed normalization for canonical inputs, preserve the producer's
// escape spelling verbatim, and fail closed on malformed shapes.

fn legacy_projection_json(projection: &Value) -> Vec<u8> {
    let Value::Object(map) = projection.clone() else {
        panic!("fixture projection must be an object");
    };
    canonical_json(&Value::Object(normalized_turn_projection(map))).unwrap()
}

fn raw_projection_json(payload: &[u8]) -> Vec<u8> {
    let AppendSettledRawFields { mut raw, .. } = split_append_settled_payload(payload).unwrap();
    let projection: std::collections::BTreeMap<String, Box<serde_json::value::RawValue>> =
        serde_json::from_str(
            raw.remove("projection")
                .expect("fixture carries projection")
                .get(),
        )
        .unwrap();
    serde_json::to_vec(&normalized_turn_projection_raw(projection)).unwrap()
}

#[test]
fn append_settled_raw_admission_matches_legacy_encoding_for_canonical_inputs() {
    let cases: Vec<Value> = vec![
        json!({"content": "heavily \"escaped\" \\ content 雪 and a tab\t", "provider_id": "p", "turnId": "x", "attemptId": "y"}),
        json!({"text": "plain", "role": "assistant"}),
        json!({"text": null}),
        json!({}),
        json!({"content": "", "providerId": "q", "provider_id": "drop-me"}),
        json!({"thinking": "t", "temperature": 1.5, "nested": {"a": [1, 2.5, null, {"雪": true}]}}),
        json!({"content": "x", "branches": {"drop": true}, "_turnId": "drop", "_commandPending": 1}),
    ];
    for (index, projection) in cases.iter().enumerate() {
        let payload = serde_json::to_vec(&json!({"projection": projection})).unwrap();
        let expected = legacy_projection_json(projection);
        let actual = raw_projection_json(&payload);
        assert_eq!(
            expected, actual,
            "case {index}: raw admission diverged from legacy encoding"
        );
    }
}

#[test]
fn append_settled_raw_admission_preserves_the_producers_escape_spelling() {
    // Non-canonical escape spellings (A for A, \/ for /) survive the
    // raw path verbatim — the legacy typed path canonicalized them away.
    let payload = br#"{"projection":{"content":"A\/\u96ea"}}"#;
    let encoded = raw_projection_json(payload);
    let encoded_text = String::from_utf8(encoded).unwrap();
    assert!(
        encoded_text.contains("\\/"),
        "raw path must preserve the producer's escape spelling, got {encoded_text}"
    );
    let value: Value = serde_json::from_str(&encoded_text).unwrap();
    assert_eq!(value["content"], Value::String("A/雪".to_owned()));
}

#[test]
fn append_settled_raw_admission_fails_closed_on_malformed_shapes() {
    // projection present but not an object.
    let payload = serde_json::to_vec(&json!({"projection": "not-an-object"})).unwrap();
    let AppendSettledRawFields { mut raw, .. } = split_append_settled_payload(&payload).unwrap();
    assert!(
            serde_json::from_str::<
                std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>,
            >(raw.remove("projection").unwrap().get())
            .is_err(),
            "non-object projection must fail the raw object validation"
        );
    // malformed outer JSON.
    assert!(split_append_settled_payload(b"{\"projection\":").is_err());
    // settlement present but not an object fails its object validation too.
    let payload = serde_json::to_vec(&json!({"settlement": [1, 2, 3]})).unwrap();
    let AppendSettledRawFields { mut raw, .. } = split_append_settled_payload(&payload).unwrap();
    assert!(serde_json::from_str::<
        std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>,
    >(raw.remove("settlement").unwrap().get())
    .is_err());
}

#[test]
fn append_settled_raw_canonical_request_matches_typed_digest_and_outbox() {
    // The receipt digest and outbox bytes must cover the full payload
    // and match the typed path byte for byte on canonical producers
    // (the compact form the wire client emits).
    let payloads: Vec<Value> = vec![
        json!({"conversation_id": "c", "user_id": 11, "command_id": "cmd",
                   "projection": {"content": "escaped \"quotes\" \\ and 雪", "provider_id": "p"}}),
        json!({"user_id": 1}),
        json!({"user_id": 2, "z": 1, "a": {"nested": [true, null, 2.5]}, "projection": {}}),
    ];
    for (index, payload) in payloads.iter().enumerate() {
        let bytes = serde_json::to_vec(payload).unwrap();
        let typed = canonical_request("turn.append_settled", &payload_object(&bytes).unwrap(), 0);
        let AppendSettledRawFields { raw, .. } = split_append_settled_payload(&bytes).unwrap();
        let rawd = canonical_request_raw("turn.append_settled", &raw, 0);
        assert_eq!(rawd.digest, typed.digest, "case {index}: digest diverged");
        assert_eq!(
            rawd.bytes, typed.bytes,
            "case {index}: canonical bytes diverged"
        );
        assert_eq!(
            rawd.ownerless_digest, typed.ownerless_digest,
            "case {index}: ownerless digest diverged"
        );
    }
}

/// Regression test for the production integrity fence `CONTROL payload
/// manifest references a missing segment`: an out-of-band-deleted
/// segment holding a blob-carried record value must fail the affected
/// operation with `SemanticExecutionError::Integrity`, mutate nothing,
/// and stay fenced across a restart.
///
/// Deterministic by construction: the blob chunk is pre-packed into the
/// FIRST published segment while no entity exists at all, so nothing
/// else (entity pages, receipts, outbox state) can reference that
/// segment. The record write then dedupes its blob chunk onto the
/// packed block instead of restaging it, and a later checkpoint places
/// every entity page in a second segment — deleting the first fences
/// the blob read but not open/replay, exactly the production shape.
#[test]
fn missing_payload_segment_fences_the_operation_with_integrity_and_no_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 2 * 1024 * 1024)
        .unwrap();
    // A value above the inline envelope threshold is blob-carried. Its
    // single chunk block is committed and checkpointed alone, so the
    // first segment holds exactly that block and nothing else.
    let value = json!("x".repeat(100_000));
    let chunk = crate::blob::encode_chunk(&serde_json::to_vec(&value).unwrap()).unwrap();
    database.commit_block_payloads_for_test(&[chunk]).unwrap();
    database.checkpoint_for_test().unwrap();
    let segments_dir = directory.path().join("payload-segments");
    let first_generation: Vec<std::path::PathBuf> = std::fs::read_dir(&segments_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pseg"))
        .collect();
    assert_eq!(
        first_generation.len(),
        1,
        "the lone chunk block must pack into exactly one segment"
    );
    // The record's blob chunk dedupes onto the packed block; the second
    // checkpoint lands every entity page in a new segment.
    let put_blob = request(
        "record.put",
        11,
        json!({"namespace": "fenced", "key": "doc", "value": value}),
        Some("fenced-put-doc"),
    );
    execute(&mut database, &put_blob, 1_000).unwrap();
    database.checkpoint_for_test().unwrap();
    let after_second: Vec<std::path::PathBuf> = std::fs::read_dir(&segments_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pseg"))
        .collect();
    assert_eq!(after_second.len(), 2, "expected one segment per checkpoint");
    let durable_before = database.writer_engine().unwrap().state().durable_sequence;
    drop(database);
    // Out-of-band loss of the segment holding the blob-carried value.
    std::fs::remove_file(&first_generation[0]).unwrap();
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let get_blob = request(
        "record.get",
        11,
        json!({"namespace": "fenced", "key": "doc"}),
        None,
    );
    match execute(&mut database, &get_blob, 2_000).unwrap_err() {
        SemanticExecutionError::Integrity(message) => assert!(
            message.contains("missing segment"),
            "unexpected integrity diagnostic: {message}"
        ),
        other => panic!("expected an integrity fence, got {other:?}"),
    }
    // The fenced operation mutated nothing, and the fence persists
    // across a restart — the production symptom.
    let durable_after = database.writer_engine().unwrap().state().durable_sequence;
    assert_eq!(durable_after, durable_before);
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    match execute(&mut database, &get_blob, 2_100).unwrap_err() {
        SemanticExecutionError::Integrity(message) => assert!(
            message.contains("missing segment"),
            "unexpected integrity diagnostic after reopen: {message}"
        ),
        other => panic!("expected a persistent integrity fence, got {other:?}"),
    }
    assert_eq!(
        database.writer_engine().unwrap().state().durable_sequence,
        durable_before
    );
}

#[test]
fn integrity_failure_bounds_its_diagnostic_to_the_wire_budget() {
    let long = "x".repeat(5000);
    match integrity_failure(&long) {
        SemanticExecutionError::Integrity(message) => {
            assert!(message.len() <= 403, "len={}", message.len());
            assert!(message.ends_with("..."));
        }
        other => panic!("unexpected variant: {other:?}"),
    }
    match integrity_failure("stored turn projection\nis missing segments") {
        SemanticExecutionError::Integrity(message) => {
            assert_eq!(message, "stored turn projection is missing segments");
        }
        other => panic!("unexpected variant: {other:?}"),
    }
    // Multibyte input truncates on a char boundary, never mid-UTF-8.
    match integrity_failure("界".repeat(200)) {
        SemanticExecutionError::Integrity(message) => {
            assert!(message.len() <= 403, "len={}", message.len());
            assert!(std::str::from_utf8(message.as_bytes()).is_ok());
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn background_receipt_pages_bound_bytes_without_losing_results() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"receipt-pages","user_id":11}),
            Some("pages-create"),
        ),
        1000,
    )
    .unwrap();
    let text = "汉\\\"".repeat(30_000);
    for index in 0..32 {
        execute(&mut database, &request("queue.enqueue", 11,
                json!({"conv_id":"receipt-pages","user_id":11,"queue_id":format!("page-{index}"),
                    "kind":"background_receipt","priority":80,"created_at_ms":1001,
                    "message":{"text":text,"_backgroundCommand":format!("bg_{index}")},"config":{}}),
                Some(&format!("pages-enqueue-{index}"))), 1001).unwrap();
    }
    let mut cursor = Value::Null;
    let mut seen = std::collections::BTreeSet::new();
    let mut pages = 0;
    loop {
        let page = execute(
            &mut database,
            &request(
                "queue.list",
                11,
                json!({"conv_id":"receipt-pages","user_id":11,"mode":"background_page",
                    "cursor":cursor,"max_bytes":1_000_000}),
                None,
            ),
            1002,
        )
        .unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() <= 1_000_000);
        assert!(!page["items"].as_array().unwrap().is_empty());
        for item in page["items"].as_array().unwrap() {
            assert_eq!(item["payload"]["text"], text);
            assert!(seen.insert(item["queueId"].as_str().unwrap().to_owned()));
        }
        pages += 1;
        let next = page["nextCursor"].clone();
        if next.is_null() {
            break;
        }
        assert_ne!(next, cursor);
        cursor = next;
        assert!(pages <= 32);
    }
    assert!(pages > 1);
    assert_eq!(seen.len(), 32);
    let first = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"receipt-pages","user_id":11,"mode":"background_page", "max_bytes":1}),
            None,
        ),
        1003,
    )
    .unwrap();
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert!(!first["nextCursor"].is_null());
}

#[test]
fn event_list_materialized_page_is_complete_beyond_former_byte_quota() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let text = "x".repeat(5 * 1024 * 1024);
    for sequence in 0..2 {
        execute(
            &mut database,
            &request(
                "event.append",
                11,
                json!({
                    "task_id": "large-inspector-page", "sequence": sequence,
                    "event": {"type": "messages_snapshot", "text": text},
                    "created_at_ms": 1000
                }),
                Some(&format!("page-seed-{sequence}")),
            ),
            1000,
        )
        .unwrap();
    }
    let read = |after, limit| {
        request(
            "event.list",
            11,
            json!({
                "task_id": "large-inspector-page", "after_sequence": after,
                "limit": limit, "types": ["messages_snapshot"]
            }),
            None,
        )
    };
    let complete = execute(&mut database, &read(-1, 1000), 1000).unwrap();
    assert_eq!(complete.as_array().unwrap().len(), 2);
    for (index, row) in complete.as_array().unwrap().iter().enumerate() {
        assert_eq!(row["sequence"], index);
        let received = row["event"]["text"].as_str().unwrap();
        assert_eq!(received.len(), text.len());
        assert!(received.bytes().all(|byte| byte == b'x'));
    }
    for after in [-1, 0] {
        let rows = execute(&mut database, &read(after, 1), 1000).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["sequence"], after + 1);
        assert_eq!(rows[0]["event"]["text"].as_str().unwrap().len(), text.len());
    }
    assert_eq!(
        execute(&mut database, &read(1, 1), 1000).unwrap(),
        json!([])
    );
}

#[test]
fn event_list_preserves_selected_inline_events_above_eight_mib_after_reopen() {
    // Every event stays inline (below MAX_STREAM_EVENT_BYTES); only the
    // selected page's stored bytes exceed the former point-read quota.
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let text = "x".repeat(crate::generated_tofudb_ir::MAX_STREAM_EVENT_BYTES / 2);
    let count = crate::generated_tofudb_ir::MAX_STREAM_READ_BYTES / text.len() + 2;
    for sequence in 0..count {
        execute(
            &mut database,
            &request(
                "event.append",
                11,
                json!({
                    "task_id": "inline-inspector-page", "sequence": sequence,
                    "event": {"type": "messages_snapshot", "text": text},
                    "created_at_ms": 1000
                }),
                Some(&format!("inline-page-seed-{sequence}")),
            ),
            1000,
        )
        .unwrap();
    }
    let read = |after: i64, limit: usize, filtered: bool| {
        let mut payload = json!({
            "task_id": "inline-inspector-page", "after_sequence": after, "limit": limit
        });
        if filtered {
            payload["types"] = json!(["messages_snapshot"]);
        }
        request("event.list", 11, payload, None)
    };
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    for filtered in [true, false] {
        let rows = execute(&mut database, &read(-1, 1000, filtered), 1000).unwrap();
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), count);
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row["sequence"], index);
            assert_eq!(row["event"]["text"].as_str().unwrap(), text);
        }
        assert_eq!(
            execute(&mut database, &read(count as i64 - 1, 1000, filtered), 1000).unwrap(),
            json!([])
        );
    }
}

#[test]
fn generic_record_get_and_list_preserve_large_blob_documents_after_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let value = json!({"text":"x".repeat(9 * 1024 * 1024),"keep":7});
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut tx = database.begin(7, 11).unwrap();
        for logical_key in ["large-a", "large-b"] {
            crate::versioned_document::put(
                &database,
                &mut tx,
                crate::versioned_document::PutRequest {
                    key: crate::versioned_document::record_key(7, 11, "large-record", logical_key)
                        .unwrap(),
                    namespace: "large-record".to_owned(),
                    logical_key: logical_key.to_owned(),
                    value_json: serde_json::to_vec(&value).unwrap(),
                    expected_version: Some(0),
                    updated_at_ms: 1000,
                },
            )
            .unwrap();
        }
        database.commit(tx).unwrap();
    }
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let item = execute(
        &mut database,
        &request(
            "record.get",
            11,
            json!({"namespace":"large-record","key":"large-a"}),
            None,
        ),
        1001,
    )
    .unwrap();
    assert_eq!(item["version"], 1);
    assert_eq!(
        item["value"]["text"].as_str().unwrap().len(),
        9 * 1024 * 1024
    );
    assert_eq!(item["value"]["keep"], 7);
    let rows = execute(
        &mut database,
        &request(
            "record.list",
            11,
            json!({"namespace":"large-record","limit":10}),
            None,
        ),
        1001,
    )
    .unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    for (index, row) in rows.as_array().unwrap().iter().enumerate() {
        assert_eq!(row["key"], if index == 0 { "large-a" } else { "large-b" });
        assert_eq!(row["value"], value);
    }
    assert!(execute(
        &mut database,
        &request(
            "record.get",
            12,
            json!({"namespace":"large-record","key":"large-a"}),
            None
        ),
        1001
    )
    .unwrap()
    .is_null());
}

#[test]
fn event_payload_demand_exceeds_former_quota_with_complete_replay_reopen_and_owner_scope() {
    let directory = tempfile::tempdir().unwrap();
    let event = json!({"type":"messages_snapshot","text":"x".repeat(9 * 1024 * 1024),"keep":7});
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        for sequence in [1, 2] {
            let append = request(
                "event.append",
                11,
                json!({"task_id":"large-event-demand",
                "sequence":sequence,"event":event}),
                Some(&format!("large-event-{sequence}")),
            );
            assert_eq!(
                execute(&mut database, &append, 1000).unwrap()["inserted"],
                true
            );
            assert_eq!(
                execute(&mut database, &append, 1000).unwrap()["inserted"],
                false
            );
        }
    }
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let list = request(
        "event.list",
        11,
        json!({"task_id":"large-event-demand","limit":10}),
        None,
    );
    let rows = execute(&mut database, &list, 1001).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    for (index, row) in rows.as_array().unwrap().iter().enumerate() {
        assert_eq!(row["sequence"], index + 1);
        let text = row["event"]["text"].as_str().unwrap();
        assert_eq!(text.len(), 9 * 1024 * 1024);
        assert!(text.bytes().all(|byte| byte == b'x'));
        assert_eq!(row["event"]["keep"], 7);
    }
    let foreign = execute(
        &mut database,
        &request(
            "event.list",
            12,
            json!({"task_id":"large-event-demand","limit":10}),
            None,
        ),
        1001,
    )
    .unwrap();
    assert!(foreign.as_array().unwrap().is_empty());
}

#[test]
fn scheduler_execution_settlement_uses_semantic_receipts_and_exact_current_identity() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let create = request(
        "scheduler.task.create",
        11,
        json!({"user_id":11,"task_id":"scheduled","name":"scheduled","schedule":"* * * * *","command":"run","task_type":"agent","created_at":"now","updated_at":"now","last_execution_task_id":"old","last_execution_status":"running"}),
        Some("create-execution"),
    );
    execute(&mut database, &create, 1000).unwrap();
    let settled = request(
        "scheduler.task.settle_execution",
        11,
        json!({"user_id":11,"execution_task_id":"old","status":"ok","now":"terminal"}),
        Some("settled-execution"),
    );
    assert_eq!(
        execute(&mut database, &settled, 1001).unwrap(),
        json!({"changed":1})
    );
    let update = request(
        "scheduler.task.update",
        11,
        json!({"user_id":11,"task_id":"scheduled","last_execution_task_id":"new","last_execution_status":"running"}),
        Some("new-execution"),
    );
    execute(&mut database, &update, 1002).unwrap();
    assert_eq!(
        execute(&mut database, &settled, 1003).unwrap(),
        json!({"changed":1})
    );
    let late = request(
        "scheduler.task.settle_execution",
        11,
        json!({"user_id":11,"execution_task_id":"old","status":"ok","now":"late"}),
        Some("late-execution"),
    );
    assert_eq!(
        execute(&mut database, &late, 1004).unwrap(),
        json!({"changed":0})
    );
    let foreign = request(
        "scheduler.task.settle_execution",
        12,
        json!({"user_id":12,"execution_task_id":"new","status":"error","now":"late"}),
        Some("foreign-execution"),
    );
    assert_eq!(
        execute(&mut database, &foreign, 1005).unwrap(),
        json!({"changed":0})
    );
    let row = execute(
        &mut database,
        &request(
            "scheduler.task.get",
            11,
            json!({"user_id":11,"task_id":"scheduled"}),
            None,
        ),
        1006,
    )
    .unwrap();
    assert_eq!(row["last_execution_status"], "running");
}

#[test]
fn scheduler_readonly_lookup_exposes_legacy_uncertainty_and_exact_owner_match() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let lookup = |owner| {
        request(
            "scheduler.task.execution_lookup",
            owner,
            json!({"user_id":owner,"execution_task_id":"old"}),
            None,
        )
    };
    assert_eq!(
        execute(&mut database, &lookup(11), 1000).unwrap(),
        json!({"indexed":true,"matched":false})
    );
    let create = request(
        "scheduler.task.create",
        11,
        json!({"user_id":11,"task_id":"lookup","name":"lookup","schedule":"* * * * *","command":"run","task_type":"agent","created_at":"now","updated_at":"now","last_execution_task_id":"old"}),
        Some("readonly-create"),
    );
    execute(&mut database, &create, 1001).unwrap();
    assert_eq!(
        execute(&mut database, &lookup(11), 1002).unwrap(),
        json!({"indexed":false,"matched":false})
    );
    execute(
        &mut database,
        &request(
            "scheduler.task.settle_execution",
            11,
            json!({"user_id":11,"execution_task_id":"old","status":"ok","now":"terminal"}),
            Some("readonly-settle"),
        ),
        1003,
    )
    .unwrap();
    assert_eq!(
        execute(&mut database, &lookup(11), 1004).unwrap(),
        json!({"indexed":true,"matched":true})
    );
    assert_eq!(
        execute(&mut database, &lookup(12), 1005).unwrap(),
        json!({"indexed":true,"matched":false})
    );
}

#[test]
fn live_guidance_answer_is_owned_first_wins_reopens_and_survives_worker_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let created = execute(&mut database, &request("turn.create_pair", 11, json!({
        "conversation_id": "live-guidance", "user_id": 11, "command_id": "birth-live-guidance",
        "input_projection": {"content": "Ask"}, "config": {},
        "conversation_defaults": {"allowCreate": true, "title": "Live", "settings": {}}
    }), Some("birth-live-guidance")), 1000).unwrap();
    let turn_id = created["turn"]["turnId"].as_str().unwrap();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({
                "attempt_id": attempt_id, "task_id": "live-task", "user_id": 11
            }),
            Some("bind-live-guidance"),
        ),
        1001,
    )
    .unwrap();
    let projection = json!({"content": "", "thinking": "", "toolRounds": [{
        "roundNum": 1, "llmRound": 0, "toolCallId": "call-live", "toolName": "ask_human",
        "toolArgs": {"question": "Choose"}, "status": "awaiting_human",
        "guidanceId": "hg_live", "guidanceType": "choice", "guidanceQuestion": "Choose",
        "guidanceOptions": ["Client", "Server"]
    }]});
    let event = |projection: Value| {
        request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": attempt_id, "task_id": "live-task", "user_id": 11,
                "projection": projection, "status": "running", "event_type": "tool_result"
            }),
            Some("record-live-guidance"),
        )
    };
    execute(&mut database, &event(projection.clone()), 1002).unwrap();
    let answer = |owner, response: &str, command: &str, guidance: &str| {
        request(
            "turn.projection.update",
            owner,
            json!({
                "conversation_id": "live-guidance", "turn_id": turn_id, "user_id": owner,
                "expected_projection_revision": 1,
                "human_guidance_answer": {"guidanceId": guidance, "response": response, "commandId": command}
            }),
            Some(command),
        )
    };
    assert!(execute(
        &mut database,
        &answer(12, "Server", "foreign", "hg_live"),
        1003
    )
    .is_err());
    assert!(execute(
        &mut database,
        &answer(11, "Server", "missing", "hg_absent"),
        1003
    )
    .is_err());
    assert!(execute(
        &mut database,
        &answer(11, "   ", "invalid", "hg_live"),
        1003
    )
    .is_err());
    let accepted = execute(
        &mut database,
        &answer(11, "Server", "answer-live", "hg_live"),
        1004,
    )
    .unwrap();
    assert_eq!(accepted["turn"]["status"], "running");
    assert_eq!(
        accepted["turn"]["projection"]["toolRounds"][0]["toolContent"],
        "Human response: Server"
    );
    assert!(execute(
        &mut database,
        &answer(11, "Client", "conflict", "hg_live"),
        1005
    )
    .is_err());
    assert_eq!(
        execute(
            &mut database,
            &answer(11, "Server", "answer-live", "hg_live"),
            1005
        )
        .unwrap()["idempotentReplay"],
        true
    );
    // A stale worker emits an unanswered round: accepted data must win.
    execute(&mut database, &event(projection), 1006).unwrap();
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let read = request(
        "turn.get",
        11,
        json!({"conversation_id": "live-guidance", "turn_id": turn_id, "user_id": 11}),
        None,
    );
    let restored = execute(&mut database, &read, 1007).unwrap();
    assert_eq!(
        restored["projection"]["toolRounds"][0]["guidanceResponse"],
        "Server"
    );
    execute(
        &mut database,
        &request(
            "turn.recover",
            11,
            json!({"user_id": 11}),
            Some("recover-live"),
        ),
        1008,
    )
    .unwrap();
    let recovered = execute(&mut database, &read, 1009).unwrap();
    assert_eq!(recovered["status"], "interrupted");
    assert_eq!(
        recovered["projection"]["toolRounds"][0]["guidanceResponse"],
        "Server"
    );
    assert_eq!(
        recovered["projection"]["toolRounds"][0]["status"],
        "completed"
    );
    assert_eq!(
        execute(
            &mut database,
            &answer(11, "Server", "answer-live", "hg_live"),
            1010
        )
        .unwrap()["idempotentReplay"],
        true
    );
}

#[test]
fn live_choice_guidance_accepts_the_owners_own_answer_when_no_option_fits() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let created = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "own-answer", "user_id": 11, "command_id": "birth-own-answer",
                "input_projection": {"content": "Ask"}, "config": {},
                "conversation_defaults": {"allowCreate": true, "title": "Own", "settings": {}}
            }),
            Some("birth-own-answer"),
        ),
        1000,
    )
    .unwrap();
    let turn_id = created["turn"]["turnId"].as_str().unwrap();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({
                "attempt_id": attempt_id, "task_id": "own-task", "user_id": 11
            }),
            Some("bind-own-answer"),
        ),
        1001,
    )
    .unwrap();
    execute(&mut database, &request("turn.event.record", 11, json!({
        "attempt_id": attempt_id, "task_id": "own-task", "user_id": 11, "status": "running",
        "event_type": "tool_result", "projection": {"content": "", "thinking": "", "toolRounds": [{
            "roundNum": 1, "llmRound": 0, "toolCallId": "call-own", "toolName": "ask_human",
            "toolArgs": {"question": "Choose"}, "status": "awaiting_human",
            "guidanceId": "hg_own", "guidanceType": "choice", "guidanceQuestion": "Choose",
            "guidanceOptions": [{"label": "Client"}, {"label": "Server"}]
        }]}
    }), Some("record-own-answer")), 1002).unwrap();
    let accepted = execute(&mut database, &request("turn.projection.update", 11, json!({
        "conversation_id": "own-answer", "turn_id": turn_id, "user_id": 11,
        "expected_projection_revision": 1,
        "human_guidance_answer": {"guidanceId": "hg_own", "response": "Neither: keep both", "commandId": "own"}
    }), Some("own")), 1003).unwrap();
    assert_eq!(
        accepted["turn"]["projection"]["toolRounds"][0]["guidanceResponse"],
        "Neither: keep both"
    );
    assert_eq!(
        accepted["turn"]["projection"]["toolRounds"][0]["toolContent"],
        "Human response: Neither: keep both"
    );
}

#[test]
fn record_list_headers_skip_blob_values_and_keep_scope_versions_and_cursors() {
    let directory = tempfile::tempdir().unwrap();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        for index in 0..3 {
            execute(
                &mut database,
                &request(
                    "record.put",
                    11,
                    json!({"namespace":"header-contract","key":format!("owned:{index}"),
                       "value":{"dialogue":"large original ".repeat(8000)}}),
                    Some(&format!("header-{index}")),
                ),
                1000 + index,
            )
            .unwrap();
        }
    }
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let rows = execute(&mut database, &request("record.list",11,
        json!({"namespace":"header-contract","prefix":"owned:","limit":2,"include_value":false}),
        None),2000).unwrap();
    assert_eq!(
        rows,
        json!([
            {"key":"owned:0","version":1,"updated_at_ms":1000},
            {"key":"owned:1","version":1,"updated_at_ms":1001}
        ])
    );
    for (cursor, expected) in [
        (
            json!({"after_key":"owned:1"}),
            json!([{"key":"owned:2","version":1,"updated_at_ms":1002}]),
        ),
        (
            json!({"before_key":"owned:2"}),
            json!([
            {"key":"owned:1","version":1,"updated_at_ms":1001},
            {"key":"owned:0","version":1,"updated_at_ms":1000}]),
        ),
    ] {
        let mut payload = json!({"namespace":"header-contract","prefix":"owned:","limit":2,"include_value":false});
        payload
            .as_object_mut()
            .unwrap()
            .extend(cursor.as_object().unwrap().clone());
        assert_eq!(
            execute(
                &mut database,
                &request("record.list", 11, payload, None),
                2001
            )
            .unwrap(),
            expected
        );
    }
    assert_eq!(
        execute(
            &mut database,
            &request(
                "record.list",
                12,
                json!({"namespace":"header-contract","include_value":false}),
                None
            ),
            2002
        )
        .unwrap(),
        json!([])
    );
    for invalid in [
        Value::Null,
        json!(0),
        json!(1),
        json!("false"),
        json!([]),
        json!({}),
    ] {
        assert_eq!(
            execute(
                &mut database,
                &request(
                    "record.list",
                    11,
                    json!({"namespace":"header-contract","include_value":invalid}),
                    None
                ),
                2003
            )
            .unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence("record.list: invalid payload".to_owned())
        );
    }
    let ordinary = execute(
        &mut database,
        &request(
            "record.list",
            11,
            json!({"namespace":"header-contract","prefix":"owned:","limit":1}),
            None,
        ),
        2004,
    )
    .unwrap();
    assert_eq!(
        ordinary[0]["value"]["dialogue"].as_str().unwrap().len(),
        15 * 8000
    );
}

#[test]
fn record_list_updated_at_bounds_filter_before_limit_and_preserve_cursors() {
    let directory = tempfile::tempdir().unwrap();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        for (index, updated_at) in [1000u64, 2000, 3000, 4000, 5000].into_iter().enumerate() {
            let value = if index == 4 {
                json!({"text":"x".repeat(9 * 1024 * 1024),"keep":7})
            } else {
                json!({"index":index})
            };
            execute(
                &mut database,
                &request(
                    "record.put",
                    11,
                    json!({"namespace":"window-contract","key":format!("k-{index}"),"value":value}),
                    Some(&format!("window-put-{index}")),
                ),
                updated_at,
            )
            .unwrap();
        }
    }
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let filtered = execute(&mut database, &request("record.list", 11,
        json!({"namespace":"window-contract","updated_at_gte":2000,"updated_at_lt":4000,"limit":10}),
        None), 6000).unwrap();
    let keys = |rows: &Value| {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| row["key"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(&filtered), vec!["k-1", "k-2"]);
    assert_eq!(filtered[0]["updated_at_ms"], json!(2000));
    assert_eq!(filtered[0]["value"], json!({"index":1}));
    assert_eq!(filtered[1]["updated_at_ms"], json!(3000));

    // A filtered list only counts matching rows toward the page limit and
    // continues strictly after the last matched key.
    let first = execute(
        &mut database,
        &request(
            "record.list",
            11,
            json!({"namespace":"window-contract","updated_at_gte":2000,"limit":1}),
            None,
        ),
        6001,
    )
    .unwrap();
    assert_eq!(keys(&first), vec!["k-1"]);
    let second = execute(&mut database, &request("record.list", 11,
        json!({"namespace":"window-contract","updated_at_gte":2000,"limit":1,"after_key":"k-1"}),
        None), 6002).unwrap();
    assert_eq!(keys(&second), vec!["k-2"]);

    // Reverse cursors also filter before applying the limit.
    let reverse = execute(&mut database, &request("record.list", 11,
        json!({"namespace":"window-contract","updated_at_gte":3000,"before_key":"k-4","limit":2}),
        None), 6003).unwrap();
    assert_eq!(keys(&reverse), vec!["k-3", "k-2"]);

    // Header-only listings honor the same bounds without reading blobs.
    let headers = execute(&mut database, &request("record.list", 11,
        json!({"namespace":"window-contract","updated_at_gte":4000,"include_value":false,"limit":10}),
        None), 6004).unwrap();
    assert_eq!(keys(&headers), vec!["k-3", "k-4"]);
    assert!(headers[0].get("value").is_none());

    // Blob-backed values remaining in range are still fully projected.
    let blob = execute(
        &mut database,
        &request(
            "record.list",
            11,
            json!({"namespace":"window-contract","updated_at_gte":5000,"limit":10}),
            None,
        ),
        6005,
    )
    .unwrap();
    assert_eq!(keys(&blob), vec!["k-4"]);
    assert_eq!(
        blob[0]["value"]["text"].as_str().unwrap().len(),
        9 * 1024 * 1024
    );

    // Owner isolation, unbounded listing, and invalid filter payloads.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "record.list",
                12,
                json!({"namespace":"window-contract","updated_at_gte":0,"limit":10}),
                None
            ),
            6006
        )
        .unwrap(),
        json!([])
    );
    let all = execute(
        &mut database,
        &request(
            "record.list",
            11,
            json!({"namespace":"window-contract","limit":10}),
            None,
        ),
        6007,
    )
    .unwrap();
    assert_eq!(all.as_array().unwrap().len(), 5);
    for invalid in [
        json!(-1),
        json!("2000"),
        json!(1.5),
        json!(true),
        json!([]),
        json!({}),
    ] {
        assert_eq!(
            execute(
                &mut database,
                &request(
                    "record.list",
                    11,
                    json!({"namespace":"window-contract","updated_at_gte":invalid}),
                    None
                ),
                6008
            )
            .unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence("record.list: invalid payload".to_owned())
        );
        assert_eq!(
            execute(
                &mut database,
                &request(
                    "record.list",
                    11,
                    json!({"namespace":"window-contract","updated_at_lt":invalid}),
                    None
                ),
                6009
            )
            .unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence("record.list: invalid payload".to_owned())
        );
    }
}

#[test]
fn usage_recovery_parent_revision_is_atomic_and_replay_safe() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let source = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id":"usage-recovery", "user_id":11,
                "command_id":"usage-source", "actor":"assistant", "status":"failed",
                "turn_id":"usage-source", "projection":{"content":"saved", "usageComplete":false},
                "settlement":{"outcome":"failed", "cause":"model_error", "resumeOptions":[]},
                "conversation_defaults":{"allowCreate":true}, "now":1000
            }),
            Some("usage-source"),
        ),
        1000,
    )
    .unwrap();
    let revision = source["turn"]["projectionRevision"].as_u64().unwrap();
    let proposal = |command: &str, expected: u64| {
        request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"usage-recovery", "user_id":11, "command_id":command,
                "parent_turn_id":"usage-source", "require_parent_is_lane_tail":true,
                "expected_parent_projection_revision":expected, "require_lane_idle":true,
                "input_projection":{"content":"Continue with a newly confirmed bounded budget"},
                "config":{"executionLimits":{"max_tokens":1000,"max_tool_calls":2,"deadline":100}}
            }),
            Some(command),
        )
    };
    assert_eq!(
        execute(&mut database, &proposal("stale-source", revision + 1), 2000).unwrap_err(),
        SemanticExecutionError::TurnLaneAdvanced
    );
    let accepted = execute(&mut database, &proposal("recover-source", revision), 2100).unwrap();
    let repeated = execute(&mut database, &proposal("recover-source", revision), 2200).unwrap();
    assert_eq!(
        accepted["attempt"]["attemptId"],
        repeated["attempt"]["attemptId"]
    );
    assert_eq!(repeated["idempotentReplay"], true);
    assert!(execute(
        &mut database,
        &proposal("recover-source-again", revision),
        2300
    )
    .is_err());
    let retained = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id":"usage-recovery", "turn_id":"usage-source", "user_id":11
            }),
            None,
        ),
        2400,
    )
    .unwrap();
    assert_eq!(retained["projection"]["usageComplete"], false);
    assert_eq!(retained["projection"]["content"], "saved");
    assert_eq!(retained["projectionRevision"], revision);
}

#[test]
fn turn_sync_changes_admits_max_bytes_only_within_the_subscription_window_contract() {
    use crate::generated_conversation_change_page::{CHANGE_PAGE_MAX_BYTES, CHANGE_PAGE_MIN_BYTES};
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let read = |max_bytes: Option<Value>| {
        let mut payload = json!({
            "conversation_id": "bounded-conversation", "user_id": 11, "after": 0, "limit": 10,
        });
        if let Some(max_bytes) = max_bytes {
            payload["max_bytes"] = max_bytes;
        }
        request("turn.sync.changes", 11, payload, None)
    };
    for invalid in [
        json!(CHANGE_PAGE_MIN_BYTES - 1),
        json!(CHANGE_PAGE_MAX_BYTES + 1),
        json!(true),
        json!("65536"),
        json!(65_536.5),
        json!(-1),
        Value::Null,
    ] {
        assert!(
            matches!(
                execute(&mut database, &read(Some(invalid.clone())), 2_000),
                Err(SemanticExecutionError::InvalidPayloadFence(_))
            ),
            "admitted max_bytes {invalid}"
        );
    }
    for valid in [CHANGE_PAGE_MIN_BYTES, CHANGE_PAGE_MAX_BYTES] {
        execute(&mut database, &read(Some(json!(valid))), 2_000).unwrap();
    }
    execute(&mut database, &read(None), 2_000).unwrap();
}
