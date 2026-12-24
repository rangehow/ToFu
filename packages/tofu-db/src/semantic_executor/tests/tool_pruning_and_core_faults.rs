//! Domain semantic-executor tests: tool pruning and core faults.

use super::*;

fn tool_result_put_request(owner_id: u64, content: &str, expires_at_ms: u64) -> Request {
    request(
        "tool_result_artifact.put",
        owner_id,
        json!({
            "user_id":owner_id, "content":content, "media_type":"text/plain",
            "created_at_ms":100, "expires_at_ms":expires_at_ms,
        }),
        Some(&format!("put-{owner_id}-{content}")),
    )
}

fn tool_result_prune_request(command_id: &str, limit: usize) -> Request {
    request(
        "tool_result_artifact.prune",
        11,
        json!({"now_ms":300,"limit":limit}),
        Some(command_id),
    )
}

#[test]
fn tool_result_prune_is_owner_scoped_bounded_and_receiptless() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[74; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let expired_refs: Vec<String> = ["expired-a", "expired-b"]
        .into_iter()
        .map(|content| {
            execute(
                &mut database,
                &tool_result_put_request(11, content, 200),
                1_000,
            )
            .unwrap()["artifactRef"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let future_ref = execute(
        &mut database,
        &tool_result_put_request(11, "future", 1_000),
        1_001,
    )
    .unwrap()["artifactRef"]
        .as_str()
        .unwrap()
        .to_owned();
    let foreign_ref = execute(
        &mut database,
        &tool_result_put_request(12, "foreign-expired", 200),
        1_002,
    )
    .unwrap()["artifactRef"]
        .as_str()
        .unwrap()
        .to_owned();

    let first = tool_result_prune_request("prune-first", 1);
    assert_eq!(
        execute(&mut database, &first, 1_003).unwrap(),
        json!({"deleted":1,"hasMore":true})
    );
    let remaining = tool_result_prune_request("prune-remaining", 5_000);
    assert_eq!(
        execute(&mut database, &remaining, 1_004).unwrap(),
        json!({"deleted":1,"hasMore":false})
    );
    assert_eq!(
        execute(&mut database, &remaining, 1_005).unwrap(),
        json!({"deleted":0,"hasMore":false})
    );
    for artifact_ref in expired_refs {
        assert!(execute(
            &mut database,
            &request(
                "tool_result_artifact.read",
                11,
                json!({"user_id":11,"artifact_ref":artifact_ref,"now_ms":150}),
                None,
            ),
            1_006,
        )
        .unwrap()
        .is_null());
    }
    assert!(!execute(
        &mut database,
        &request(
            "tool_result_artifact.read",
            11,
            json!({"user_id":11,"artifact_ref":future_ref,"now_ms":150}),
            None,
        ),
        1_007,
    )
    .unwrap()
    .is_null());
    assert!(!execute(
        &mut database,
        &request(
            "tool_result_artifact.read",
            12,
            json!({"user_id":12,"artifact_ref":foreign_ref,"now_ms":150}),
            None,
        ),
        1_008,
    )
    .unwrap()
    .is_null());
    assert_eq!(
        database
            .logical_outbox_pending(7, 11, 16)
            .unwrap()
            .iter()
            .filter(|record| { record.record.identity.operation == "tool_result_artifact.prune" })
            .count(),
        2
    );
    for (payload, command_id) in [
        (json!({"now_ms":0}), "prune-zero-time"),
        (json!({"now_ms":300,"limit":5_001}), "prune-over-limit"),
    ] {
        assert!(matches!(
            execute(
                &mut database,
                &request("tool_result_artifact.prune", 11, payload, Some(command_id),),
                1_009,
            )
            .unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence(ref message)
                if message.starts_with("tool_result_artifact.prune:")
        ));
    }
}

#[test]
fn tool_result_prune_executes_five_thousand_rows_across_entity_pages() {
    let vfs = prepared_vfs();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    for chunk in 0..10 {
        let mut transaction = database.begin(7, 11).unwrap();
        for offset in 0..500 {
            crate::artifact::tool_put(
                &database,
                &mut transaction,
                &format!("bulk-expired-{}", chunk * 500 + offset),
                "text/plain",
                100,
                200,
            )
            .unwrap();
        }
        database.commit(transaction).unwrap();
    }
    let mut transaction = database.begin(7, 11).unwrap();
    crate::artifact::tool_put(
        &database,
        &mut transaction,
        "bulk-future",
        "text/plain",
        100,
        1_000,
    )
    .unwrap();
    database.commit(transaction).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();

    assert_eq!(
        execute(
            &mut database,
            &tool_result_prune_request("prune-five-thousand", 5_000),
            2_000,
        )
        .unwrap(),
        json!({"deleted":5_000,"hasMore":true})
    );
    assert_eq!(
        execute(
            &mut database,
            &tool_result_prune_request("prune-after-five-thousand", 5_000),
            2_001,
        )
        .unwrap(),
        json!({"deleted":0,"hasMore":false})
    );
}

fn prepared_tool_result_prune_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs);
    execute(
        &mut database,
        &tool_result_put_request(11, "fault-expired", 200),
        1_000,
    )
    .unwrap();
    database
}

fn assert_tool_result_prune_recovers_atomic_prefix(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replay = execute(&mut recovered, command, 2_000).unwrap();
    assert!(
        replay == json!({"deleted":0,"hasMore":false})
            || replay == json!({"deleted":1,"hasMore":true})
    );
    let artifact_ref = format!("tool-result:{:x}", Sha256::digest(b"fault-expired"));
    assert!(execute(
        &mut recovered,
        &request(
            "tool_result_artifact.read",
            11,
            json!({"user_id":11,"artifact_ref":artifact_ref,"now_ms":150}),
            None,
        ),
        2_001,
    )
    .unwrap()
    .is_null());
    assert_eq!(
        recovered
            .logical_outbox_pending(7, 11, 16)
            .unwrap()
            .iter()
            .filter(|record| { record.record.identity.operation == "tool_result_artifact.prune" })
            .count(),
        1
    );
}

#[test]
fn every_tool_result_semantic_prune_fault_recovers_delete_index_and_outbox_atomically() {
    let command = tool_result_prune_request("fault-prune", 1);
    let baseline_vfs = prepared_vfs();
    let mut baseline = prepared_tool_result_prune_database(baseline_vfs.clone());
    baseline_vfs.arm_fault(None).unwrap();
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = prepared_tool_result_prune_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_tool_result_prune_recovers_atomic_prefix(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = prepared_tool_result_prune_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_tool_result_prune_recovers_atomic_prefix(vfs, &command);
    }
}

#[test]
fn canonical_request_reuses_exact_bytes_for_owner_and_legacy_digests() {
    for payload in [
        json!({}),
        json!({"user_id": 11}),
        json!({"user_id": 11, "z": "last"}),
        json!({"a": "first", "user_id": 11}),
        json!({"a": {"escape": "\"\\\n中🙂", "float": 1.25},
                "user_id": 11, "z": [true, null, "tail"]}),
        json!({"content": "\"\\\n中🙂".repeat(32_000), "user_id": 11}),
    ] {
        let payload = payload.as_object().unwrap();
        let encoded = canonical_request("turn.append_settled", payload, 0);
        let reference = serde_json::to_vec(&json!({
            "operation": "turn.append_settled", "payload": payload,
        }))
        .unwrap();
        assert_eq!(encoded.bytes, reference);
        assert_eq!(encoded.digest, <[u8; 32]>::from(Sha256::digest(&reference)));
        let mut legacy = payload.clone();
        if legacy.remove("user_id").is_some() {
            let reference = serde_json::to_vec(&json!({
                "operation": "turn.append_settled", "payload": legacy,
            }))
            .unwrap();
            assert_eq!(
                encoded.ownerless_digest,
                Some(Sha256::digest(reference).into())
            );
        } else {
            assert_eq!(encoded.ownerless_digest, None);
        }
    }
}

#[test]
fn request_digest_matches_storage_v1_sorted_canonical_json() {
    let payload = payload_object(br#"{"owner_user_id":11,"agent_id":"agent-1"}"#).unwrap();
    let digest = request_digest("desktop.egress_agent.set", &payload);
    let hexadecimal = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(
        hexadecimal,
        "15ea6d6b77231a8aa86e959934bd4225566fbd98a99b28ee4cd38ebb07983e49"
    );
}

#[test]
fn migrated_ownerless_receipt_replays_past_injected_owner() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    // A receipt exactly as the offline migration restores it: the v1
    // authority hashed the payload precisely as received, without the
    // storage.v2 session-injected owner.
    let legacy_digest = request_digest(
        "record.put",
        &payload_object(br#"{"namespace":"history","key":"k1","value":{"n":1}}"#).unwrap(),
    );
    let migrated_response = br#"{"version":4}"#;
    let mut transaction = database.begin(7, 11).unwrap();
    database
        .receipt_insert(
            &mut transaction,
            "migrated-command-1",
            "record.put",
            legacy_digest,
            migrated_response,
            1_000,
        )
        .unwrap();
    database.commit(transaction).unwrap();

    // Live replay carries the injected owner; the migrated receipt must
    // still resolve instead of reporting command-ID reuse, and it must
    // not re-execute the mutation.
    let replay = execute(
        &mut database,
        &request(
            "record.put",
            11,
            json!({"user_id": 11, "namespace": "history", "key": "k1", "value": {"n": 1}}),
            Some("migrated-command-1"),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(replay, json!({"version": 4}));
    let absent = execute(
        &mut database,
        &request(
            "record.get",
            11,
            json!({"user_id": 11, "namespace": "history", "key": "k1"}),
            None,
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(absent, Value::Null);

    // A genuinely different request under the same command ID conflicts.
    let conflict = execute(
        &mut database,
        &request(
            "record.put",
            11,
            json!({"user_id": 11, "namespace": "history", "key": "k1", "value": {"n": 2}}),
            Some("migrated-command-1"),
        ),
        2_000,
    )
    .unwrap_err();
    assert_eq!(conflict.code(), "database_conflict");
}

#[test]
fn command_receipt_prune_binds_to_the_admitted_owner() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let existing = request(
        "record.put",
        12,
        json!({
            "user_id": 12,
            "namespace": "receipt-retention-owner",
            "key": "row",
            "value": {"n": 1}
        }),
        Some("owner-12-command"),
    );
    let stored = execute(&mut database, &existing, 1_000).unwrap();
    assert_eq!(stored["version"], 1);

    let forged = request(
        "command.receipt.prune",
        11,
        json!({"user_id": 12, "created_before_ms": 5_000, "limit": 100}),
        Some("owner-11-forged-prune"),
    );
    let refused = execute(&mut database, &forged, 2_000).unwrap_err();
    assert_eq!(refused.code(), "authority_scope_mismatch");
    assert_eq!(refused, SemanticExecutionError::AuthorityScopeMismatch);
    // The owner's receipt survived the forged prune and still replays.
    assert_eq!(execute(&mut database, &existing, 2_000).unwrap(), stored);

    let own = request(
        "command.receipt.prune",
        12,
        json!({"user_id": 12, "created_before_ms": 5_000, "limit": 100}),
        Some("owner-12-prune"),
    );
    assert_eq!(
        execute(&mut database, &own, 2_000).unwrap(),
        json!({"deleted": 1, "has_more": false})
    );
}

fn create_conversation(database: &mut AuthorityDatabase, conv_id: &str) {
    execute(
        database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": conv_id,
                "user_id": 11,
                "title": "t",
                "settings": {},
                "created_at": 1_000,
                "updated_at": 1_000
            }),
            Some(&format!("conversation-create-{conv_id}")),
        ),
        1_000,
    )
    .unwrap();
}

fn checkpoint_task(
    database: &mut AuthorityDatabase,
    key: &str,
    value: Value,
    expected_version: u64,
    command_id: &str,
) -> Result<Value, SemanticExecutionError> {
    execute(
        database,
        &request(
            "task_results.checkpoint",
            11,
            json!({
                "user_id": 11,
                "key": key,
                "value": value,
                "expected_version": expected_version,
            }),
            Some(command_id),
        ),
        2_000,
    )
}

fn register_child(
    database: &mut AuthorityDatabase,
    conversation_id: &str,
    parent_task_id: &str,
    child_task_id: &str,
    command_id: &str,
) -> Result<Value, SemanticExecutionError> {
    execute(
        database,
        &request(
            "invocation.register_child",
            11,
            json!({
                "user_id": 11,
                "conversation_id": conversation_id,
                "parent_task_id": parent_task_id,
                "child_task_id": child_task_id,
            }),
            Some(command_id),
        ),
        2_000,
    )
}

fn birth_identity(parent_task_id: &str) -> Value {
    json!({
        "user_id": 11,
        "conversation_id": "conv-1",
        "parent_task_id": parent_task_id,
        "child_task_id": "child-task",
        "archive_scope": "invocation:11:child-task",
    })
}

#[test]
fn invocation_registration_resolves_and_fences_identity() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    create_conversation(&mut database, "conv-1");
    checkpoint_task(
        &mut database,
        "parent-task",
        json!({"task_id": "parent-task", "user_id": 11, "conv_id": "conv-1", "status": "running"}),
        0,
        "parent-birth",
    )
    .unwrap();

    let identity = register_child(
        &mut database,
        "conv-1",
        "parent-task",
        "child-task",
        "reg-1",
    )
    .unwrap();
    assert_eq!(identity, birth_identity("parent-task"));
    // Natural replay (no receipt on this op) returns the same identity.
    let replayed = register_child(
        &mut database,
        "conv-1",
        "parent-task",
        "child-task",
        "reg-2",
    )
    .unwrap();
    assert_eq!(replayed, identity);

    // Rebinding the immutable child identity conflicts.
    checkpoint_task(
            &mut database,
            "parent-task-2",
            json!({"task_id": "parent-task-2", "user_id": 11, "conv_id": "conv-1", "status": "running"}),
            0,
            "parent-birth-2",
        )
        .unwrap();
    let rebind = register_child(
        &mut database,
        "conv-1",
        "parent-task-2",
        "child-task",
        "reg-3",
    )
    .unwrap_err();
    assert_eq!(rebind.code(), "database_conflict");

    // Resolution authorizes the exact persisted identity only.
    let resolved = execute(
        &mut database,
        &request(
            "invocation.resolve_child",
            11,
            json!({"user_id": 11, "archive_scope": "invocation:11:child-task"}),
            None,
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(resolved, identity);
    for scope in ["invocation:11:other-child", "invocation:12:child-task"] {
        let missing = execute(
            &mut database,
            &request(
                "invocation.resolve_child",
                11,
                json!({"user_id": 11, "archive_scope": scope}),
                None,
            ),
            2_000,
        )
        .unwrap_err();
        assert_eq!(missing.code(), "database_not_found");
    }

    // Missing conversation and missing parent fail closed.
    let no_conversation = register_child(
        &mut database,
        "missing-conv",
        "parent-task",
        "child-2",
        "reg-4",
    )
    .unwrap_err();
    assert_eq!(no_conversation.code(), "database_not_found");
    let no_parent = register_child(
        &mut database,
        "conv-1",
        "missing-parent",
        "child-2",
        "reg-5",
    )
    .unwrap_err();
    assert_eq!(no_parent.code(), "database_not_found");
}

#[test]
fn task_result_checkpoint_enforces_child_identity_guard() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    create_conversation(&mut database, "conv-1");
    checkpoint_task(
        &mut database,
        "parent-task",
        json!({"task_id": "parent-task", "user_id": 11, "conv_id": "conv-1", "status": "running"}),
        0,
        "parent-birth",
    )
    .unwrap();
    register_child(
        &mut database,
        "conv-1",
        "parent-task",
        "child-task",
        "reg-1",
    )
    .unwrap();

    // A checkpoint preserving the exact birth identity advances.
    let preserved = checkpoint_task(
        &mut database,
        "child-task",
        json!({
            "task_id": "child-task",
            "user_id": 11,
            "conv_id": "conv-1",
            "status": "running",
            "created_at": 2,
            "child_invocation": birth_identity("parent-task"),
        }),
        1,
        "child-checkpoint-1",
    )
    .unwrap();
    assert_eq!(preserved["version"], json!(2));

    // Dropping or altering the identity is immutable-identity conflict.
    for forged in [
        json!({"task_id": "child-task", "user_id": 11, "conv_id": "conv-1", "status": "running"}),
        json!({
            "task_id": "child-task",
            "user_id": 11,
            "conv_id": "conv-1",
            "status": "running",
            "child_invocation": birth_identity("other-parent"),
        }),
    ] {
        let conflict =
            checkpoint_task(&mut database, "child-task", forged, 2, "child-checkpoint-x")
                .unwrap_err();
        assert_eq!(conflict.code(), "database_conflict");
    }

    // A generic write may never introduce a birth identity by itself.
    let forge = checkpoint_task(
        &mut database,
        "forged-child",
        json!({
            "task_id": "forged-child",
            "user_id": 11,
            "conv_id": "conv-1",
            "status": "registered",
            "child_invocation": birth_identity("parent-task"),
        }),
        0,
        "child-forge",
    )
    .unwrap_err();
    assert_eq!(forge.code(), "database_protocol_error");
}

#[test]
fn system_schema_version_reports_the_negotiated_storage_authority() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let response = execute(
        &mut database,
        &request("system.schema_version", 11, json!({}), None),
        1_000,
    )
    .unwrap();
    assert_eq!(
        response["version"],
        crate::generated_storage_operations::STORAGE_SCHEMA_VERSION
    );
    // Capability negotiation is additive. Every supported contract still
    // needs its exact revision, while newer authorities may expose more.
    for capability in [
        "projectConsultationDispatch",
        "projectConsultationTextDependencies",
        "projectFileGrantDispatch",
        "projectFileGrantDependencies",
        tofu_contracts::project_dispatch::LINKED_REWORK_CAPABILITY,
        tofu_contracts::project_dispatch::SEGMENTED_GRANTS_CAPABILITY,
        tofu_contracts::project_dispatch_cutover::CAPABILITY,
        tofu_contracts::project_dispatch::SCOPE_WRITES_CAPABILITY,
        tofu_contracts::coordinator_board::CAPABILITY,
        tofu_contracts::coordinator_deadline::CAPABILITY,
        tofu_contracts::coordinator_deadline::RECOVERY_CAPABILITY,
        tofu_contracts::coordinator_deadline::DUE_WITNESS_CAPABILITY,
        tofu_contracts::coordinator_report::PUBLICATION_CAPABILITY,
        tofu_contracts::coordinator_report::FILES_CAPABILITY,
        tofu_contracts::router_report_notice::CAPABILITY,
    ] {
        assert_eq!(response[capability], json!(1), "capability {capability}");
    }
    assert_eq!(
        execute(
            &mut database,
            &request("system.schema_version", 11, json!({"user_id": 11}), None,),
            1_001,
        )
        .unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "system.schema_version: invalid payload".to_owned()
        )
    );
}

#[test]
fn system_reclaim_reports_online_progress_without_io_or_deletion() {
    let vfs = prepared_vfs();
    let mut database = simulated_database(vfs.clone());
    database
        .commit_block_payload_for_test(b"reclaim-live")
        .unwrap();
    let orphan = database
        .write_orphan_block_for_test(b"reclaim-dead")
        .unwrap();
    // Without a daemon-installed collector the RPC still answers with
    // bounded latency and performs no physical I/O, but says so: only
    // the offline CLI reclaims in that configuration (matching the
    // SQL authority's answer), instead of success-shaped zeros.
    for payload in [
        json!({}),
        json!({"min_free_pages": 0}),
        json!({"max_pages": 1, "min_free_pages": 0, "budget_ms": 10}),
    ] {
        vfs.arm_fault(None).unwrap();
        let result = execute(
            &mut database,
            &request("system.reclaim", 11, payload, Some("reclaim-online")),
            1_000,
        )
        .unwrap();
        assert_eq!(result["offline_required"], true);
        assert_eq!(result["reason_code"], "collector_not_running");
        assert_eq!(result["held"], false);
        assert_eq!(result["statistics_complete"], false);
        assert_eq!(result["reclaimed"], 0);
        assert_eq!(result["more_candidates"], false);
        assert!(
            vfs.trace().unwrap().is_empty(),
            "online RPC must not start a graph walk"
        );
    }
    // With a collector handle installed the RPC rings the doorbell and
    // still performs no physical I/O itself.
    let collector = crate::authority_gc_online::OnlineGarbageCollector::new(
        AuthorityGarbageCollectionBudget::conservative(),
    );
    let handle = collector.handle();
    database.set_online_garbage_collection(handle.clone());
    vfs.arm_fault(None).unwrap();
    let result = execute(
        &mut database,
        &request("system.reclaim", 11, json!({}), Some("reclaim-doorbell")),
        1_000,
    )
    .unwrap();
    assert_eq!(result["offline_required"], false);
    assert_eq!(result["statistics_complete"], false);
    assert!(vfs.trace().unwrap().is_empty());
    handle.request_expedited_epoch();
    assert!(database.read_block_for_test(orphan).is_ok());
    // The explicit offline lane retains the actual collection capability.
    let collected = database
        .collect_garbage(AuthorityGarbageCollectionBudget::conservative())
        .unwrap();
    assert_eq!(collected.removed_blocks, 1);
}

#[test]
fn system_reclaim_validates_legacy_bounds_before_storage_io() {
    let vfs = prepared_vfs();
    let mut database = simulated_database(vfs.clone());
    vfs.arm_fault(None).unwrap();
    let invalid = request(
        "system.reclaim",
        11,
        json!({"max_pages": 0, "min_free_pages": 0, "budget_ms": 10}),
        Some("system-reclaim-invalid"),
    );
    assert_eq!(
        execute(&mut database, &invalid, 1_000).unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence("system.reclaim: invalid payload".to_owned())
    );
    assert!(vfs.trace().unwrap().is_empty());
}

fn rate_limit_request(event_id: &str, command_id: &str) -> Request {
    request(
        "rate_limit.record_and_check",
        11,
        json!({
            "endpoint": "/fault-rate-limit",
            "client_key": "198.51.100.40",
            "event_id": event_id,
            "limit": 1,
            "per_seconds": 604800,
        }),
        Some(command_id),
    )
}

#[test]
fn rate_limit_is_receipted_owner_scoped_and_exact_at_the_limit() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let first = rate_limit_request("rate-event-1", "rate-command-1");
    let allowed = execute(&mut database, &first, 1_000).unwrap();
    assert_eq!(allowed, json!({"allowed":true,"count":1,"pruned":0}));
    assert_eq!(execute(&mut database, &first, 2_000).unwrap(), allowed);
    assert_eq!(
        execute(
            &mut database,
            &rate_limit_request("rate-event-2", "rate-command-2"),
            2_001,
        )
        .unwrap(),
        json!({"allowed":false,"count":1,"pruned":0})
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        2
    );

    let mut other_owner = rate_limit_request("rate-event-owner-12", "rate-command-owner-12");
    other_owner.owner_id = 12;
    assert_eq!(
        execute(&mut database, &other_owner, 2_002).unwrap(),
        json!({"allowed":true,"count":1,"pruned":0})
    );
}

fn assert_rate_limit_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut recovered, command, 1).unwrap(),
        json!({"allowed":true,"count":1,"pruned":0})
    );
    assert_eq!(
        execute(
            &mut recovered,
            &rate_limit_request("fault-rate-event-2", "fault-rate-command-2"),
            2,
        )
        .unwrap(),
        json!({"allowed":false,"count":1,"pruned":0})
    );
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        2
    );
}

#[test]
fn every_rate_limit_commit_fault_recovers_event_counters_receipt_and_outbox_atomically() {
    let command = rate_limit_request("fault-rate-event-1", "fault-rate-command-1");
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 1).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1);
        drop(database);
        assert_rate_limit_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1);
        drop(database);
        assert_rate_limit_fault_replay_converges(vfs, &command);
    }
}

fn provider_fault_create() -> Request {
    request(
        "provider.create",
        11,
        json!({
            "owner_user_id": 11,
            "tenant_id": "fault-label",
            "provider_id": "fault-provider",
            "name": "Fault Provider",
            "base_url": "https://provider.invalid/v1",
            "api_key_ciphertext": "sealed",
            "key_hint": "…aled",
            "models": [],
            "extra_headers": {},
            "thinking_format": "",
            "created_at": 10.0
        }),
        Some("provider-fault-create"),
    )
}

fn assert_provider_create_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let created = execute(&mut recovered, command, 20_000).unwrap();
    assert_eq!(created["id"], "fault-provider");
    let listed = execute(
        &mut recovered,
        &request(
            "provider.list",
            11,
            json!({"owner_user_id": 11, "tenant_id": "fault-label"}),
            None,
        ),
        20_001,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_provider_create_commit_fault_recovers_one_atomic_semantic_prefix() {
    let command = provider_fault_create();
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 10_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 10_000);
        drop(database);
        assert_provider_create_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 10_000);
        drop(database);
        assert_provider_create_replay_converges(vfs, &command);
    }
}

#[test]
fn large_model_routing_commit_retains_configured_outbox_and_replays_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.configure_logical_outbox(&[18; 32], 1, 1).unwrap();
    let document = json!({"contract_version": "tofu.model-routing/v2", "revision": 1,
            "padding": "r".repeat(9 * 1024 * 1024)});
    let command = request(
        "model_routing.commit",
        51,
        json!({"owner_user_id": 51, "tenant_id": "large-demand", "expected_revision": 0,
                   "document": document, "updated_at": 2.0}),
        Some("large-outbox-routing"),
    );
    let acknowledged = execute(&mut database, &command, 2_000).unwrap();
    assert_eq!(acknowledged["revision"], 1);
    assert_eq!(
        execute(&mut database, &command, 3_000).unwrap(),
        acknowledged
    );
    let pending = database
        .logical_outbox_pending_bounded(7, 51, 10, 1)
        .unwrap();
    assert_eq!(pending.len(), 1);
    let clear = database.logical_outbox_decrypt(&pending[0].record).unwrap();
    assert!(clear.len() > 9 * 1024 * 1024);
    let captured: Value = serde_json::from_slice(&clear).unwrap();
    assert_eq!(captured["payload"]["document"], document);
}

fn model_routing_fault_commit(revision: u64, command_id: &str) -> Request {
    request(
        "model_routing.commit",
        51,
        json!({
            "owner_user_id": 51,
            "tenant_id": "fault-routing",
            "expected_revision": revision - 1,
            "document": {
                "contract_version": "tofu.model-routing/v2",
                "revision": revision,
                "connections": [],
                "credentials": [],
                "models": [],
                "providers": [],
                "routes": [],
                "diagnostic_padding": if revision == 1 {
                    "old".repeat(7_000)
                } else {
                    "new".repeat(7_000)
                }
            },
            "migration_receipt": {
                "status": "committed",
                "revision": revision,
                "evidence": "receipt".repeat(3_000)
            },
            "updated_at": revision as f64
        }),
        Some(command_id),
    )
}

fn seeded_model_routing_fault_database() -> (std::sync::Arc<DeterministicVfs>, AuthorityDatabase) {
    let vfs = prepared_vfs();
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &model_routing_fault_commit(1, "routing-fault-seed"),
        1_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    (vfs, database)
}

fn assert_model_routing_commit_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut recovered, command, 2_000).unwrap()["revision"],
        2
    );
    let get = request(
        "model_routing.get",
        51,
        json!({"owner_user_id": 51, "tenant_id": "fault-routing"}),
        None,
    );
    let authority = execute(&mut recovered, &get, 2_001).unwrap();
    assert_eq!(authority["revision"], 2);
    assert!(authority["document"]["diagnostic_padding"]
        .as_str()
        .unwrap()
        .starts_with("new"));
    let receipt = request(
        "model_routing.migration_receipt",
        51,
        json!({"owner_user_id": 51, "tenant_id": "fault-routing"}),
        None,
    );
    let migration = execute(&mut recovered, &receipt, 2_002).unwrap();
    assert_eq!(migration["receipt"]["revision"], 2);
    assert_eq!(migration["backup"]["revision"], 1);
    assert!(migration["backup"]["diagnostic_padding"]
        .as_str()
        .unwrap()
        .starts_with("old"));
    assert_eq!(
        recovered
            .logical_outbox_status(7, 51)
            .unwrap()
            .last_sequence,
        2
    );
}

#[test]
fn every_model_routing_migration_commit_fault_recovers_one_complete_revision() {
    let command = model_routing_fault_commit(2, "routing-fault-migrate");
    let (baseline_vfs, mut baseline) = seeded_model_routing_fault_database();
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let (vfs, mut database) = seeded_model_routing_fault_database();
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_model_routing_commit_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let (vfs, mut database) = seeded_model_routing_fault_database();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_model_routing_commit_replay_converges(vfs, &command);
    }
}

fn model_routing_receipt_only_fault_command() -> Request {
    request(
        "model_routing.migration_receipt.put",
        51,
        json!({
            "owner_user_id": 51,
            "tenant_id": "fault-routing",
            "migration_receipt": {
                "status": "rejected",
                "evidence": "receipt-only".repeat(3_000)
            },
            "updated_at": 2.0
        }),
        Some("routing-fault-receipt-only"),
    )
}

fn assert_model_routing_receipt_only_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let acknowledgement = execute(&mut recovered, command, 2_000).unwrap();
    assert_eq!(acknowledgement["revision"], 1);
    assert_eq!(acknowledgement["status"], "rejected");
    let authority = execute(
        &mut recovered,
        &request(
            "model_routing.get",
            51,
            json!({"owner_user_id": 51, "tenant_id": "fault-routing"}),
            None,
        ),
        2_001,
    )
    .unwrap();
    assert_eq!(authority["revision"], 1);
    assert!(authority["document"]["diagnostic_padding"]
        .as_str()
        .unwrap()
        .starts_with("old"));
    let migration = execute(
        &mut recovered,
        &request(
            "model_routing.migration_receipt",
            51,
            json!({"owner_user_id": 51, "tenant_id": "fault-routing"}),
            None,
        ),
        2_002,
    )
    .unwrap();
    assert_eq!(migration["receipt"]["status"], "rejected");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 51)
            .unwrap()
            .last_sequence,
        2
    );
}

#[test]
fn every_model_routing_receipt_only_fault_preserves_the_route_document() {
    let command = model_routing_receipt_only_fault_command();
    let (baseline_vfs, mut baseline) = seeded_model_routing_fault_database();
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let (vfs, mut database) = seeded_model_routing_fault_database();
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_model_routing_receipt_only_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let (vfs, mut database) = seeded_model_routing_fault_database();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_model_routing_receipt_only_replay_converges(vfs, &command);
    }
}

fn artifact_fault_create() -> Request {
    request(
        "artifact.create",
        61,
        json!({
            "artifact_id": "fault-artifact",
            "conv_id": "fault-conversation",
            "task_id": "fault-task",
            "msg_id": "fault-message",
            "source": "write_file",
            "source_ref": {"path":"fault.md"},
            "format": "markdown",
            "title": "fault.md",
            "content": "fault-content".repeat(2_000),
            "meta": {"fault":true},
            "created_at": 1_000
        }),
        Some("artifact-fault-create"),
    )
}

fn assert_artifact_create_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let response = execute(&mut recovered, command, 20_000).unwrap();
    assert_eq!(response["created"], true);
    assert_eq!(response["artifact"]["id"], "fault-artifact");
    let full = execute(
        &mut recovered,
        &request(
            "artifact.get",
            61,
            json!({"artifact_id":"fault-artifact","include_content":true}),
            None,
        ),
        20_001,
    )
    .unwrap();
    assert_eq!(full["content"], "fault-content".repeat(2_000));
    let listed = execute(
        &mut recovered,
        &request(
            "artifact.list",
            61,
            json!({"conv_id":"fault-conversation","include_deleted":false}),
            None,
        ),
        20_002,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(
        recovered
            .logical_outbox_status(7, 61)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_artifact_semantic_commit_fault_recovers_blob_indexes_receipt_and_outbox() {
    let command = artifact_fault_create();
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 10_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 10_000);
        drop(database);
        assert_artifact_create_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 10_000);
        drop(database);
        assert_artifact_create_replay_converges(vfs, &command);
    }
}

fn worker_fault_enqueue() -> Request {
    request(
        "worker_job.enqueue",
        41,
        json!({
            "task_id": "fault-worker-job",
            "user_id": 41,
            "tenant_id": "fault-tenant",
            "task_kind": "conversation-attempt",
            "idempotency_key": "fault-worker-key",
            "payload": {"large": "w".repeat(20_000)},
            "priority": 7,
            "available_at_ms": 1_000,
            "now_ms": 1_000
        }),
        Some("worker-fault-enqueue"),
    )
}

fn worker_fault_claim(command_id: &str) -> Request {
    request(
        "worker_job.claim_next",
        90,
        json!({
            "worker_id": "fault-worker",
            "task_kinds": ["conversation-attempt"],
            "now_ms": 1_001,
            "lease_ms": 60_000
        }),
        Some(command_id),
    )
}

fn assert_worker_enqueue_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replayed = execute(&mut recovered, command, 1_000).unwrap();
    assert_eq!(replayed["job"]["taskId"], "fault-worker-job");
    assert_eq!(
        replayed["job"]["payload"]["large"].as_str().unwrap().len(),
        20_000
    );
    let claimed = execute(
        &mut recovered,
        &worker_fault_claim("worker-fault-enqueue-claim"),
        1_001,
    )
    .unwrap();
    assert_eq!(claimed["taskId"], "fault-worker-job");
    assert_eq!(claimed["fencingToken"], 1);
}

#[test]
fn every_worker_enqueue_commit_fault_recovers_document_queue_blob_and_receipt_atomically() {
    let command = worker_fault_enqueue();
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 1_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1_000);
        drop(database);
        assert_worker_enqueue_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1_000);
        drop(database);
        assert_worker_enqueue_replay_converges(vfs, &command);
    }
}

fn seeded_worker_claim_database() -> (std::sync::Arc<DeterministicVfs>, AuthorityDatabase) {
    let vfs = prepared_vfs();
    let mut database = simulated_database(vfs.clone());
    execute(&mut database, &worker_fault_enqueue(), 1_000).unwrap();
    vfs.arm_fault(None).unwrap();
    (vfs, database)
}

fn assert_worker_claim_recovery_converges(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let get = request(
        "worker_job.get",
        41,
        json!({"task_id": "fault-worker-job", "user_id": 41}),
        None,
    );
    let before_retry = execute(&mut recovered, &get, 1_001).unwrap();
    if before_retry["status"] == "queued" {
        let claimed = execute(
            &mut recovered,
            &worker_fault_claim("worker-fault-claim-retry"),
            1_001,
        )
        .unwrap();
        assert_eq!(claimed["taskId"], "fault-worker-job");
    } else {
        assert_eq!(before_retry["status"], "running");
    }
    let final_job = execute(&mut recovered, &get, 1_002).unwrap();
    assert_eq!(final_job["status"], "running");
    assert_eq!(final_job["fencingToken"], 1);
    assert_eq!(final_job["claimOwner"], "fault-worker");
}

#[test]
fn every_worker_claim_commit_fault_recovers_one_fenced_queue_prefix() {
    let (baseline_vfs, mut baseline) = seeded_worker_claim_database();
    execute(
        &mut baseline,
        &worker_fault_claim("worker-fault-claim-baseline"),
        1_001,
    )
    .unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let (vfs, mut database) = seeded_worker_claim_database();
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(
            &mut database,
            &worker_fault_claim("worker-fault-claim-attempt"),
            1_001,
        );
        drop(database);
        assert_worker_claim_recovery_converges(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let (vfs, mut database) = seeded_worker_claim_database();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(
            &mut database,
            &worker_fault_claim("worker-fault-claim-attempt"),
            1_001,
        );
        drop(database);
        assert_worker_claim_recovery_converges(vfs);
    }
}

fn assert_conversation_create_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut recovered, command, 3_000).unwrap(),
        json!({"applied": true, "rev": 0})
    );
    let count = request("conversation.count", 11, json!({"user_id": 11}), None);
    assert_eq!(
        execute(&mut recovered, &count, 3_001).unwrap(),
        json!({"count": 1})
    );
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "conversation.activity_dates",
                11,
                json!({
                    "user_id": 11,
                    "updated_at_gte": 0,
                    "day_boundaries_ms": [0, 4_000]
                }),
                None,
            ),
            3_002,
        )
        .unwrap(),
        json!({"candidate_count": 1, "counts": [0]})
    );
    let duplicate = request(
        "conversation.create",
        12,
        json!({"conv_id": "fault-conversation", "user_id": 12}),
        Some("fault-conversation-other-owner"),
    );
    assert_eq!(
        execute(&mut recovered, &duplicate, 3_002).unwrap_err(),
        SemanticExecutionError::Conflict
    );
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_conversation_create_commit_fault_recovers_all_semantic_effects_atomically() {
    let command = request(
        "conversation.create",
        11,
        json!({
            "conv_id": "fault-conversation",
            "user_id": 11,
            "settings": {"model": "test"}
        }),
        Some("fault-conversation-create"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_conversation_create_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_conversation_create_replay_converges(vfs, &command);
    }
}
