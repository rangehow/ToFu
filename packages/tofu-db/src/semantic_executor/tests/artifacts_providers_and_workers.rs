//! Domain semantic-executor tests: artifacts providers and workers.

use super::*;

#[test]
fn artifact_domain_matches_versions_receipts_owner_scope_and_unicode_casefold() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let base = json!({
        "conv_id": "artifact-contract", "task_id": "task-a",
        "msg_id": "message-a", "source": "write_file",
        "format": "markdown", "title": "report.md",
        "source_ref": {"path": "report.md"}, "meta": {"words": 2},
    });
    let mut first_payload = base.as_object().unwrap().clone();
    first_payload.extend(
        json!({
            "artifact_id": "artifact-v1", "content": "# first\n", "created_at": 100
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let first_request = request(
        "artifact.create",
        11,
        Value::Object(first_payload),
        Some("artifact-create-v1"),
    );
    let first = execute(&mut database, &first_request, 1_000).unwrap();
    assert_eq!(first["artifact"]["version"], 1);
    assert_eq!(
        execute(&mut database, &first_request, 1_001).unwrap(),
        first
    );

    let mut second_payload = base.as_object().unwrap().clone();
    second_payload.extend(
        json!({
            "artifact_id": "artifact-v2", "content": "# second\n", "created_at": 102
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let second = execute(
        &mut database,
        &request(
            "artifact.create",
            11,
            Value::Object(second_payload),
            Some("artifact-create-v2"),
        ),
        1_002,
    )
    .unwrap();
    assert_eq!(second["artifact"]["version"], 2);
    assert_eq!(second["artifact"]["parent_id"], "artifact-v1");
    let versions = execute(
        &mut database,
        &request(
            "artifact.versions",
            11,
            json!({"artifact_id":"artifact-v2"}),
            None,
        ),
        1_003,
    )
    .unwrap();
    assert_eq!(versions[0]["id"], "artifact-v1");
    assert_eq!(versions[1]["id"], "artifact-v2");
    assert_eq!(
        execute(
            &mut database,
            &request(
                "artifact.pin",
                11,
                json!({"artifact_id":"artifact-v1","pinned":true}),
                Some("artifact-pin-v1")
            ),
            1_004
        )
        .unwrap(),
        json!({"changed": true})
    );
    let library = execute(
        &mut database,
        &request("artifact.library", 11, json!({"limit":20}), None),
        1_005,
    )
    .unwrap();
    assert_eq!(library[0]["id"], "artifact-v1");
    let foreign = execute(
        &mut database,
        &request(
            "artifact.get",
            12,
            json!({"artifact_id":"artifact-v1","include_content":true}),
            None,
        ),
        1_006,
    )
    .unwrap();
    assert!(foreign.is_null());

    let source_prefix = format!("Straße{}", "x".repeat(500));
    let searchable = format!("{source_prefix}STRASSE İ");
    let put = execute(
        &mut database,
        &request(
            "tool_result_artifact.put",
            11,
            json!({
                "user_id":11, "content":searchable, "media_type":"text/plain",
                "created_at_ms":2_000, "expires_at_ms":3_000
            }),
            Some("tool-result-unicode"),
        ),
        2_000,
    )
    .unwrap();
    let artifact_ref = put["artifactRef"].as_str().unwrap();
    let search = execute(
        &mut database,
        &request(
            "tool_result_artifact.search",
            11,
            json!({
                "user_id":11, "artifact_ref":artifact_ref, "query":"STRASSE",
                "now_ms":2_500, "cursor":0, "limit":8
            }),
            None,
        ),
        2_001,
    )
    .unwrap();
    assert_eq!(search["items"][0]["offset"], 0);
    // Search positions address the original Unicode text, not the
    // case-folded expansion (where sharp-s becomes two characters).
    assert_eq!(search["items"][1]["offset"], source_prefix.chars().count());
    assert_eq!(
        crate::generated_unicode_casefold::PYTHON_UNICODE_CASEFOLD_VERSION,
        (15, 0, 0)
    );
    assert_eq!(
        crate::generated_unicode_casefold::PYTHON_UNICODE_CASEFOLD_MAPPING_COUNT,
        1530
    );
}

#[test]
fn tool_result_semantics_admit_exact_sixteen_mib_without_outbox_duplication() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[73; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let content = "z".repeat(crate::generated_tofudb_ir::MAX_TOOL_RESULT_ARTIFACT_BYTES);
    let put_request = request(
        "tool_result_artifact.put",
        11,
        json!({
            "user_id":11, "content":content, "media_type":"text/plain",
            "created_at_ms":1_000, "expires_at_ms":2_000
        }),
        Some("tool-result-exact-sixteen-mib"),
    );
    let put = execute(&mut database, &put_request, 1_000).unwrap();
    assert_eq!(
        put["sizeBytes"],
        crate::generated_tofudb_ir::MAX_TOOL_RESULT_ARTIFACT_BYTES
    );
    let pending = database.logical_outbox_pending(7, 11, 1).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].record_bytes < 1024);
    let tail = execute(
        &mut database,
        &request(
            "tool_result_artifact.read",
            11,
            json!({
                "user_id":11,
                "artifact_ref":put["artifactRef"],
                "now_ms":1_500,
                "offset":crate::generated_tofudb_ir::MAX_TOOL_RESULT_ARTIFACT_BYTES - 7,
                "limit":64
            }),
            None,
        ),
        1_001,
    )
    .unwrap();
    assert_eq!(tail["content"], "zzzzzzz");
    assert_eq!(tail["truncated"], false);
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[73; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(execute(&mut reopened, &put_request, 1_002).unwrap(), put);
}

#[test]
fn desktop_domain_matches_get_initialize_set_and_receipt_replay_semantics() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[71; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let get = request(
        "desktop.egress_agent.get",
        11,
        json!({"owner_user_id": 11}),
        None,
    );
    assert_eq!(
        execute(&mut database, &get, 1_000).unwrap(),
        missing_preference()
    );

    let initialize = request(
        "desktop.egress_agent.initialize",
        11,
        json!({"owner_user_id": 11, "agent_id": "agent-1"}),
        Some("desktop-initialize-1"),
    );
    let initialized = execute(&mut database, &initialize, 2_000).unwrap();
    assert_eq!(initialized, present_preference("agent-1", 2_000));
    assert_eq!(
        execute(&mut database, &initialize, 9_000).unwrap(),
        initialized
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        1
    );

    let losing_initialize = request(
        "desktop.egress_agent.initialize",
        11,
        json!({"owner_user_id": 11, "agent_id": "agent-late"}),
        Some("desktop-initialize-2"),
    );
    assert_eq!(
        execute(&mut database, &losing_initialize, 3_000).unwrap(),
        initialized
    );
    let set = request(
        "desktop.egress_agent.set",
        11,
        json!({"owner_user_id": 11, "agent_id": "agent-2"}),
        Some("desktop-set-1"),
    );
    assert_eq!(
        execute(&mut database, &set, 4_000).unwrap(),
        present_preference("agent-2", 4_000)
    );
    assert_eq!(
        execute(&mut database, &get, 5_000).unwrap(),
        present_preference("agent-2", 4_000)
    );
    let status = database.logical_outbox_status(7, 11).unwrap();
    assert_eq!(status.last_sequence, 3);
    assert_eq!(status.published_sequence, 0);
}

#[test]
fn provider_domain_is_owner_scoped_ordered_blob_capable_and_receipted() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 1024 * 1024)
        .unwrap();
    let create = |id: &str, owner: u64, command: &str| {
        request(
            "provider.create",
            owner,
            json!({
                "owner_user_id": owner,
                "tenant_id": "workspace-a",
                "provider_id": id,
                "name": id,
                "base_url": "https://provider.invalid/v1",
                "api_key_ciphertext": "x".repeat(10_000),
                "key_hint": "…tail",
                "models": [{"model_id": "model-a"}],
                "extra_headers": {"X-Trace": "enabled"},
                "thinking_format": "none",
                "created_at": 1.25
            }),
            Some(command),
        )
    };
    let first = create("provider-a", 11, "provider-create-a");
    let created = execute(&mut database, &first, 1_250).unwrap();
    assert_eq!(
        created["api_key_ciphertext"].as_str().unwrap().len(),
        10_000
    );
    assert_eq!(execute(&mut database, &first, 9_000).unwrap(), created);
    execute(
        &mut database,
        &create("provider-b", 11, "provider-create-b"),
        1_251,
    )
    .unwrap();

    let list = request(
        "provider.list",
        11,
        json!({"owner_user_id": 11, "tenant_id": "workspace-a"}),
        None,
    );
    let listed = execute(&mut database, &list, 2_000).unwrap();
    assert_eq!(listed[0]["id"], "provider-b");
    assert_eq!(listed[1]["id"], "provider-a");
    assert!(listed[0].get("api_key_ciphertext").is_none());

    let update = request(
        "provider.update",
        11,
        json!({
            "owner_user_id": 11,
            "tenant_id": "workspace-a",
            "provider_id": "provider-a",
            "updates": {"name": "renamed", "disabled": true},
            "updated_at": 2.5
        }),
        Some("provider-update-a"),
    );
    assert_eq!(
        execute(&mut database, &update, 2_500).unwrap()["name"],
        "renamed"
    );
    let touch = request(
        "provider.touch",
        11,
        json!({
            "owner_user_id": 11,
            "tenant_id": "workspace-a",
            "provider_id": "provider-a",
            "used_at": 3.5
        }),
        Some("provider-touch-a"),
    );
    assert_eq!(
        execute(&mut database, &touch, 3_500).unwrap(),
        json!({"touched": true})
    );
    let get = request(
        "provider.get",
        11,
        json!({
            "owner_user_id": 11,
            "tenant_id": "workspace-a",
            "provider_id": "provider-a"
        }),
        None,
    );
    let touched = execute(&mut database, &get, 4_000).unwrap();
    assert_eq!(touched["updated_at"], 2.5);
    assert_eq!(touched["last_used_at"], 3.5);

    let internal_update = request(
        "provider.update",
        11,
        json!({
            "owner_user_id": 11,
            "tenant_id": "workspace-a",
            "provider_id": "provider-a",
            "updates": {"name": "valid"},
            "updated_at": 4.1
        }),
        Some("provider-internal-update"),
    );
    let admitted = admit_request(
        &internal_update,
        NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: STORAGE_SCHEMA_VERSION,
        },
        AuthenticatedScope {
            owner_id: internal_update.owner_id,
            tenant_id: internal_update.tenant_id,
        },
        4_001,
    )
    .unwrap();
    let mut ir = compile_provider(admitted, 4_001).unwrap();
    let TransactionIrStep::ProviderUpdate { updates_json, .. } = &mut ir.steps[0] else {
        panic!("provider update must compile to its dedicated IR step");
    };
    *updates_json = br#"{"owner_user_id":12}"#.to_vec();
    assert_eq!(
        crate::transaction_ir::execute_transaction_ir(&mut database, &ir)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );

    assert_eq!(
        execute(
            &mut database,
            &create("provider-a", 12, "provider-create-collision"),
            4_100,
        )
        .unwrap_err(),
        SemanticExecutionError::Conflict
    );
    let delete = request(
        "provider.delete",
        11,
        json!({
            "owner_user_id": 11,
            "tenant_id": "workspace-a",
            "provider_id": "provider-a"
        }),
        Some("provider-delete-a"),
    );
    assert_eq!(
        execute(&mut database, &delete, 5_000).unwrap(),
        json!({"deleted": true})
    );
    assert_eq!(execute(&mut database, &get, 5_001).unwrap(), Value::Null);

    for index in 0..32 {
        execute(
            &mut database,
            &create(
                &format!("quota-provider-{index:02}"),
                13,
                &format!("provider-quota-create-{index:02}"),
            ),
            6_000 + index,
        )
        .unwrap();
    }
    execute(
        &mut database,
        &create("quota-provider-overflow", 13, "provider-quota-overflow"),
        7_000,
    )
    .unwrap();
    let quota_delete = request(
        "provider.delete",
        13,
        json!({
            "owner_user_id": 13,
            "tenant_id": "workspace-a",
            "provider_id": "quota-provider-00"
        }),
        Some("provider-quota-delete"),
    );
    assert_eq!(
        execute(&mut database, &quota_delete, 7_001).unwrap(),
        json!({"deleted": true})
    );
    execute(
        &mut database,
        &create("quota-provider-reused", 13, "provider-quota-reused"),
        7_002,
    )
    .unwrap();
}

#[test]
fn model_routing_preserves_cas_migration_backup_secret_indexes_and_owner_scope() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[79; 32], 8 * 1024 * 1024, 1024 * 1024)
        .unwrap();
    let boundary = |operation: &str, owner: u64, extra: Value, command: Option<&str>| {
        let mut payload = json!({
            "owner_user_id": owner,
            "tenant_id": "workspace-a"
        });
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        request(operation, owner, payload, command)
    };
    let empty_document = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 0,
        "connections": [],
        "credentials": [],
        "models": [],
        "providers": [],
        "routes": []
    });
    assert_eq!(
        execute(
            &mut database,
            &boundary("model_routing.get", 11, json!({}), None),
            1_000,
        )
        .unwrap(),
        Value::Null
    );

    let rejected_receipt = boundary(
        "model_routing.migration_receipt.put",
        11,
        json!({
            "migration_receipt": {"status": "rejected", "reason": "invalid legacy"},
            "document": empty_document,
            "updated_at": 1.0
        }),
        Some("routing-rejected-receipt"),
    );
    assert_eq!(
        execute(&mut database, &rejected_receipt, 1_000).unwrap()["revision"],
        0
    );
    let receipt_get = boundary("model_routing.migration_receipt", 11, json!({}), None);
    let rejected = execute(&mut database, &receipt_get, 1_001).unwrap();
    assert_eq!(rejected["receipt"]["status"], "rejected");
    assert!(rejected["backup"].is_null());

    let committed_document = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "connections": [],
        "credentials": [],
        "models": [],
        "providers": [],
        "routes": [],
        "diagnostic_padding": "r".repeat(20_000)
    });
    let commit = boundary(
        "model_routing.commit",
        11,
        json!({
            "expected_revision": 0,
            "document": committed_document,
            "migration_receipt": {"status": "committed"},
            "updated_at": 2.0
        }),
        Some("routing-commit-1"),
    );
    let acknowledgement = execute(&mut database, &commit, 2_000).unwrap();
    assert_eq!(acknowledgement["revision"], 1);
    assert!(acknowledgement.get("document").is_none());
    assert_eq!(
        execute(&mut database, &commit, 9_000).unwrap(),
        acknowledgement
    );
    let authority = execute(
        &mut database,
        &boundary("model_routing.get", 11, json!({}), None),
        2_001,
    )
    .unwrap();
    assert_eq!(authority["revision"], 1);
    assert_eq!(
        authority["document"]["diagnostic_padding"]
            .as_str()
            .unwrap()
            .len(),
        20_000
    );
    let committed_receipt = execute(&mut database, &receipt_get, 2_002).unwrap();
    assert_eq!(committed_receipt["receipt"]["status"], "committed");
    assert_eq!(committed_receipt["backup"]["revision"], 0);
    let stale = boundary(
        "model_routing.commit",
        11,
        json!({
            "expected_revision": 0,
            "document": {"contract_version": "tofu.model-routing/v2", "revision": 1},
            "updated_at": 3.0
        }),
        Some("routing-stale"),
    );
    assert_eq!(
        execute(&mut database, &stale, 3_000).unwrap_err(),
        SemanticExecutionError::Conflict
    );

    let secret_put =
        |reference: &str, ciphertext: &str, hint: &str, updated_at: f64, command: &str| {
            boundary(
                "model_routing.secret.put",
                11,
                json!({
                    "secret_reference": reference,
                    "ciphertext": ciphertext,
                    "key_hint": hint,
                    "updated_at": updated_at
                }),
                Some(command),
            )
        };
    execute(
        &mut database,
        &secret_put("secret-b", &"b".repeat(20_000), "…bbb", 10.0, "secret-b"),
        10_000,
    )
    .unwrap();
    execute(
        &mut database,
        &secret_put("secret-a", "sealed-a", "…aaa", 20.0, "secret-a"),
        20_000,
    )
    .unwrap();
    execute(
        &mut database,
        &secret_put("secret-b", "sealed-b-new", "…new", 30.0, "secret-b-update"),
        30_000,
    )
    .unwrap();
    let listed = execute(
        &mut database,
        &boundary("model_routing.secret.list", 11, json!({}), None),
        30_001,
    )
    .unwrap();
    assert_eq!(listed[0]["secret_reference"], "secret-a");
    assert_eq!(listed[1]["secret_reference"], "secret-b");
    assert!(listed[0].get("ciphertext").is_none());
    assert_eq!(listed[1]["created_at"], 10.0);
    assert_eq!(listed[1]["updated_at"], 30.0);
    let secret = execute(
        &mut database,
        &boundary(
            "model_routing.secret.get",
            11,
            json!({"secret_reference": "secret-b"}),
            None,
        ),
        30_002,
    )
    .unwrap();
    assert_eq!(secret["ciphertext"], "sealed-b-new");
    assert!(secret.get("owner_user_id").is_none());
    assert!(secret.get("tenant_id").is_none());

    let pruned = execute(
        &mut database,
        &boundary(
            "model_routing.secret.prune",
            11,
            json!({
                "active_secret_references": ["secret-b"],
                "updated_before": 40.0
            }),
            Some("secret-prune"),
        ),
        40_000,
    )
    .unwrap();
    assert_eq!(pruned["removed"], json!(["secret-a"]));
    assert_eq!(pruned["count"], 1);
    assert_eq!(pruned["limit"], 256);
    assert_eq!(
        execute(
            &mut database,
            &boundary("model_routing.secret.list", 12, json!({}), None),
            40_001,
        )
        .unwrap(),
        json!([])
    );
    assert_eq!(
        execute(
            &mut database,
            &boundary("model_routing.get", 12, json!({}), None),
            40_002,
        )
        .unwrap(),
        Value::Null
    );
    let deleted = execute(
        &mut database,
        &boundary(
            "model_routing.secret.delete",
            11,
            json!({"secret_reference": "secret-b"}),
            Some("secret-b-delete"),
        ),
        40_003,
    )
    .unwrap();
    assert_eq!(
        deleted,
        json!({"deleted": true, "secret_reference": "secret-b"})
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        7
    );

    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let authority = execute(
        &mut reopened,
        &boundary("model_routing.get", 11, json!({}), None),
        50_000,
    )
    .unwrap();
    assert_eq!(authority["revision"], 1);
    assert_eq!(
        authority["document"]["diagnostic_padding"]
            .as_str()
            .unwrap()
            .len(),
        20_000
    );
    let backup = tempfile::tempdir().unwrap();
    let restored_directory = tempfile::tempdir().unwrap();
    // The raw-engine backup checkpoints without merging; drain the
    // overlay first so the backup covers every committed mutation
    // (same contract as the production CLI backup).
    reopened.merge_entity_overlay_fully().unwrap();
    crate::backup::create_incremental_backup(reopened.engine_mut_for_test(), backup.path())
        .unwrap();
    drop(reopened);
    crate::backup::restore_latest_backup(backup.path(), restored_directory.path()).unwrap();
    let mut restored = AuthorityDatabase::open(restored_directory.path()).unwrap();
    let restored_authority = execute(
        &mut restored,
        &boundary("model_routing.get", 11, json!({}), None),
        50_001,
    )
    .unwrap();
    assert_eq!(restored_authority["revision"], 1);
    assert_eq!(
        restored_authority["document"]["diagnostic_padding"]
            .as_str()
            .unwrap()
            .len(),
        20_000
    );
    let restored_receipt = execute(&mut restored, &receipt_get, 50_002).unwrap();
    assert_eq!(restored_receipt["receipt"]["status"], "committed");
    assert_eq!(restored_receipt["backup"]["revision"], 0);
}

#[test]
fn worker_jobs_preserve_idempotency_priority_leases_fencing_and_cancellation() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[73; 32], 8 * 1024 * 1024, 1024 * 1024)
        .unwrap();
    let enqueue = |task_id: &str,
                   owner: u64,
                   key: &str,
                   value: &str,
                   priority: u64,
                   available_at_ms: u64,
                   command: &str| {
        request(
            "worker_job.enqueue",
            owner,
            json!({
                "task_id": task_id,
                "user_id": owner,
                "tenant_id": "tenant-a",
                "task_kind": "queue-contract-test",
                "idempotency_key": key,
                "payload": {"value": value},
                "priority": priority,
                "available_at_ms": available_at_ms,
                "now_ms": 1_000
            }),
            Some(command),
        )
    };
    let claim = |owner: u64, worker: &str, now_ms: u64, command: &str| {
        request(
            "worker_job.claim_next",
            owner,
            json!({
                "worker_id": worker,
                "now_ms": now_ms,
                "lease_ms": 60_000,
                "task_kinds": ["queue-contract-test"]
            }),
            Some(command),
        )
    };

    let large_value = "x".repeat(20_000);
    let first = enqueue(
        "worker-large",
        41,
        "stable-key",
        &large_value,
        100,
        1_000,
        "worker-enqueue-large",
    );
    let created = execute(&mut database, &first, 1_000).unwrap();
    assert_eq!(created["created"], true);
    assert_eq!(created["job"]["payload"]["value"], large_value);
    assert_eq!(execute(&mut database, &first, 1_001).unwrap(), created);

    let semantic_replay = enqueue(
        "ignored-task-id",
        41,
        "stable-key",
        &large_value,
        999,
        9_000,
        "worker-enqueue-semantic-replay",
    );
    let replayed = execute(&mut database, &semantic_replay, 1_002).unwrap();
    assert_eq!(replayed["created"], false);
    assert_eq!(replayed["job"]["taskId"], "worker-large");
    assert_eq!(
        execute(
            &mut database,
            &enqueue(
                "changed-task-id",
                41,
                "stable-key",
                "changed",
                100,
                1_000,
                "worker-enqueue-conflict",
            ),
            1_003,
        )
        .unwrap_err(),
        SemanticExecutionError::Conflict
    );

    let cross_owner_get = request(
        "worker_job.get",
        42,
        json!({"task_id": "worker-large", "user_id": 42}),
        None,
    );
    assert_eq!(
        execute(&mut database, &cross_owner_get, 1_004).unwrap(),
        Value::Null
    );
    execute(
        &mut database,
        &enqueue(
            "worker-cancel-queued",
            43,
            "cancel-key",
            "cancel",
            0,
            1_000,
            "worker-enqueue-cancel",
        ),
        1_004,
    )
    .unwrap();
    let queued_cancel = request(
        "worker_job.request_cancel",
        43,
        json!({
            "task_id": "worker-cancel-queued",
            "user_id": 43,
            "now_ms": 1_005,
            "reason": "cancel before claim"
        }),
        Some("worker-cancel-queued"),
    );
    assert_eq!(
        execute(&mut database, &queued_cancel, 1_005).unwrap()["job"]["status"],
        "cancelled"
    );
    execute(
        &mut database,
        &enqueue(
            "worker-high-priority",
            42,
            "high-key",
            "high",
            10,
            2_000,
            "worker-enqueue-high",
        ),
        1_005,
    )
    .unwrap();

    database.set_worker_lease_test_time(1500);
    let first_claim = execute(
        &mut database,
        &claim(90, "replica-a/worker", 1_500, "worker-claim-first"),
        1_500,
    )
    .unwrap();
    assert_eq!(first_claim["taskId"], "worker-large");
    assert_eq!(first_claim["fencingToken"], 1);
    database.set_worker_lease_test_time(2000);
    let second_claim = execute(
        &mut database,
        &claim(90, "replica-b/worker", 2_000, "worker-claim-second"),
        2_000,
    )
    .unwrap();
    assert_eq!(second_claim["taskId"], "worker-high-priority");
    let complete_second = request(
        "worker_job.complete",
        90,
        json!({
            "task_id": "worker-high-priority",
            "worker_id": "replica-b/worker",
            "fencing_token": 1,
            "now_ms": 2_001,
            "terminal_status": "failed",
            "error": {"detail": "e".repeat(20_000)}
        }),
        Some("worker-complete-second"),
    );
    assert_eq!(
        execute(&mut database, &complete_second, 2_001).unwrap()["job"]["status"],
        "failed"
    );

    database.set_worker_lease_test_time(61500);
    let reclaimed = execute(
        &mut database,
        &claim(91, "replica-c/worker", 61_500, "worker-claim-reclaim"),
        61_500,
    )
    .unwrap();
    assert_eq!(reclaimed["taskId"], "worker-large");
    assert_eq!(reclaimed["fencingToken"], 2);
    assert_eq!(reclaimed["attempt"], 2);

    let stale_heartbeat = request(
        "worker_job.heartbeat",
        90,
        json!({
            "task_id": "worker-large",
            "worker_id": "replica-a/worker",
            "fencing_token": 1,
            "now_ms": 61_501,
            "lease_ms": 60_000,
            "replay_cursor": 99
        }),
        Some("worker-stale-heartbeat"),
    );
    assert_eq!(
        execute(&mut database, &stale_heartbeat, 61_501).unwrap(),
        json!({"ok": false, "error": "stale_fence"})
    );
    let heartbeat = request(
        "worker_job.heartbeat",
        91,
        json!({
            "task_id": "worker-large",
            "worker_id": "replica-c/worker",
            "fencing_token": 2,
            "now_ms": 61_502,
            "lease_ms": 60_000,
            "replay_cursor": 12
        }),
        Some("worker-heartbeat"),
    );
    database.set_worker_lease_test_time(61502);
    let heartbeat_result = execute(&mut database, &heartbeat, 61_502).unwrap();
    assert_eq!(heartbeat_result["ok"], true);
    assert_eq!(heartbeat_result["job"]["replayCursor"], 12);
    let lower_cursor = request(
        "worker_job.heartbeat",
        91,
        json!({
            "task_id": "worker-large",
            "worker_id": "replica-c/worker",
            "fencing_token": 2,
            "now_ms": 61_503,
            "lease_ms": 60_000,
            "replay_cursor": 4
        }),
        Some("worker-heartbeat-lower-cursor"),
    );
    assert_eq!(
        execute(&mut database, &lower_cursor, 61_503).unwrap()["job"]["replayCursor"],
        12
    );

    let cancel = request(
        "worker_job.request_cancel",
        41,
        json!({
            "task_id": "worker-large",
            "user_id": 41,
            "now_ms": 61_504,
            "reason": "owner changed direction"
        }),
        Some("worker-cancel-running"),
    );
    let cancelled_request = execute(&mut database, &cancel, 61_504).unwrap();
    assert_eq!(cancelled_request["accepted"], true);
    assert_eq!(cancelled_request["job"]["status"], "running");
    let state = request(
        "worker_job.claim_state",
        91,
        json!({
            "task_id": "worker-large",
            "worker_id": "replica-c/worker",
            "fencing_token": 2,
            "now_ms": 61_505
        }),
        None,
    );
    assert_eq!(
        execute(&mut database, &state, 61_505).unwrap()["cancelSequence"],
        1
    );

    let complete = |status: &str, command: &str| {
        request(
            "worker_job.complete",
            91,
            json!({
                "task_id": "worker-large",
                "worker_id": "replica-c/worker",
                "fencing_token": 2,
                "now_ms": 61_506,
                "terminal_status": status,
                "result_ref": "record:result",
                "replay_cursor": 19,
                "error": {}
            }),
            Some(command),
        )
    };
    assert_eq!(
        execute(
            &mut database,
            &complete("succeeded", "worker-refused-success"),
            61_506,
        )
        .unwrap(),
        json!({"ok": false, "error": "stale_fence_or_cancelled"})
    );
    let completed = execute(
        &mut database,
        &complete("cancelled", "worker-complete-cancelled"),
        61_506,
    )
    .unwrap();
    assert_eq!(completed["job"]["status"], "cancelled");
    assert_eq!(completed["job"]["replayCursor"], 19);

    let missing_kinds = request(
        "worker_job.claim_next",
        90,
        json!({"worker_id": "unsafe-worker", "now_ms": 61_507}),
        Some("worker-missing-kinds"),
    );
    assert_eq!(
        execute(&mut database, &missing_kinds, 61_507).unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "worker_job.claim_next: invalid payload".to_owned()
        )
    );
    let future_clock = request(
        "worker_job.enqueue",
        41,
        json!({
            "task_id": "worker-future-clock",
            "user_id": 41,
            "task_kind": "queue-contract-test",
            "idempotency_key": "future-clock-key",
            "payload": {},
            "now_ms": 86_461_508_u64
        }),
        Some("worker-future-clock"),
    );
    assert_eq!(
        execute(&mut database, &future_clock, 61_507).unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "worker_job.enqueue: invalid payload".to_owned()
        )
    );
    let oversized_payload = request(
        "worker_job.enqueue",
        41,
        json!({
            "task_id": "worker-oversized",
            "user_id": 41,
            "task_kind": "queue-contract-test",
            "idempotency_key": "oversized-key",
            "payload": {"blob": "x".repeat(MAX_WORKER_JOB_PAYLOAD_BYTES)},
            "now_ms": 61_507
        }),
        Some("worker-oversized"),
    );
    assert_eq!(
        execute(&mut database, &oversized_payload, 61_507).unwrap_err(),
        SemanticExecutionError::PayloadTooLarge
    );
    assert_eq!(
        SemanticExecutionError::PayloadTooLarge.code(),
        "storage_payload_too_large"
    );
    assert!(!SemanticExecutionError::PayloadTooLarge.retryable());

    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[73; 32], 8 * 1024 * 1024, 1024 * 1024)
        .unwrap();
    let owned_get = request(
        "worker_job.get",
        41,
        json!({"task_id": "worker-large", "user_id": 41}),
        None,
    );
    let durable = execute(&mut reopened, &owned_get, 61_507).unwrap();
    assert_eq!(durable["payload"]["value"], large_value);
    assert_eq!(durable["status"], "cancelled");

    let backup = tempfile::tempdir().unwrap();
    let restored_directory = tempfile::tempdir().unwrap();
    // The raw-engine backup checkpoints without merging; drain the
    // overlay first so the backup covers every committed mutation
    // (same contract as the production CLI backup).
    reopened.merge_entity_overlay_fully().unwrap();
    crate::backup::create_incremental_backup(reopened.engine_mut_for_test(), backup.path())
        .unwrap();
    drop(reopened);
    crate::backup::restore_latest_backup(backup.path(), restored_directory.path()).unwrap();
    let mut restored = AuthorityDatabase::open(restored_directory.path()).unwrap();
    let restored_job = execute(&mut restored, &owned_get, 61_508).unwrap();
    assert_eq!(restored_job["payload"]["value"], large_value);
    assert_eq!(restored_job["status"], "cancelled");
}

fn browser_observation() -> Value {
    json!({
        "schema_version": 1,
        "strategy": "captured_api",
        "api_hints": [{
            "method": "POST",
            "origin": "https://api.internal.example",
            "path_template": "/people/{segment}/reports",
            "shape_summary": {"$": "object", "$.data": "array(2)"},
            "score": 0.91,
            "passive_only": true
        }],
        "anti_bot_vendor": "cloudflare",
        "auth_signal": "none",
        "elapsed_ms": 321,
        "capture_hint_used": false,
        "capture_hint_matched": false
    })
}

fn browser_identity(owner_user_id: u64) -> Value {
    json!({
        "owner_user_id": owner_user_id,
        "origin": "https://internal.example",
        "route_family": "/teams/{segment}/reports",
        "operation": "research"
    })
}

#[test]
fn browser_observations_preserve_owner_expiry_and_confidence_semantics() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[92; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let mut record_payload = browser_identity(11);
    record_payload["outcome"] = Value::String("success".to_owned());
    record_payload["observed_at_ms"] = Value::from(10_000);
    record_payload["observation"] = browser_observation();
    let record = request(
        "browser.site_observation.record",
        11,
        record_payload,
        Some("browser-observation-success"),
    );
    let first = execute(&mut database, &record, 1_000).unwrap();
    assert_eq!(first["confidence_milli"], 500);
    assert_eq!(first["visit_count"], 1);
    assert_eq!(first["successful_visits"], 1);
    assert_eq!(first["api_hints"][0]["passive_only"], true);
    let replayed = execute(&mut database, &record, 9_000).unwrap();
    assert_eq!(replayed["confidence_milli"], 600);
    assert_eq!(replayed["visit_count"], 2);
    assert_eq!(replayed["successful_visits"], 2);

    let mut foreign_get = browser_identity(12);
    foreign_get["now_ms"] = Value::from(10_001);
    assert_eq!(
        execute(
            &mut database,
            &request("browser.site_observation.get", 12, foreign_get, None),
            2_000,
        )
        .unwrap(),
        Value::Null
    );
    let mut get_payload = browser_identity(11);
    get_payload["now_ms"] = Value::from(10_001);
    let get = request("browser.site_observation.get", 11, get_payload, None);
    assert_eq!(execute(&mut database, &get, 2_000).unwrap(), replayed);

    for (offset, command) in [(1, "drift-1"), (2, "drift-2"), (3, "drift-3")] {
        let mut payload = browser_identity(11);
        payload["outcome"] = Value::String("structure_mismatch".to_owned());
        payload["observed_at_ms"] = Value::from(10_000 + offset);
        let drifted = execute(
            &mut database,
            &request(
                "browser.site_observation.record",
                11,
                payload,
                Some(command),
            ),
            3_000 + offset,
        )
        .unwrap();
        if offset == 3 {
            assert_eq!(drifted["status"], "quarantined");
            assert_eq!(drifted["confidence_milli"], 0);
            let mut expired_get = browser_identity(11);
            expired_get["now_ms"] = drifted["expires_at_ms"].clone();
            assert_eq!(
                execute(
                    &mut database,
                    &request("browser.site_observation.get", 11, expired_get, None,),
                    7_000,
                )
                .unwrap(),
                Value::Null
            );
        }
    }
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        5
    );
}

#[test]
fn browser_observation_rejects_active_or_sensitive_hints() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[93; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    for (command, mutate) in [
        ("active-hint", 0_u8),
        ("sensitive-hint", 1_u8),
        ("query-hint", 2_u8),
    ] {
        let mut observation = browser_observation();
        match mutate {
            0 => observation["api_hints"][0]["passive_only"] = Value::Bool(false),
            1 => observation["api_hints"][0]["shape_summary"] = json!({"$.accessToken": "string"}),
            _ => {
                observation["api_hints"][0]["path_template"] =
                    Value::String("/people?token=secret".to_owned())
            }
        }
        let mut payload = browser_identity(11);
        payload["outcome"] = Value::String("success".to_owned());
        payload["observed_at_ms"] = Value::from(10_000);
        payload["observation"] = observation;
        assert_eq!(
            execute(
                &mut database,
                &request(
                    "browser.site_observation.record",
                    11,
                    payload,
                    Some(command),
                ),
                1_000,
            )
            .unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence(
                "browser.site_observation.record: invalid payload".to_owned()
            )
        );
    }
}

#[test]
fn browser_observation_owner_lru_is_hard_bounded() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[94; 32], 4 * 1024 * 1024, 2 * 1024 * 1024)
        .unwrap();
    for index in 0..=crate::generated_tofudb_ir::MAX_BROWSER_SITE_OBSERVATIONS_PER_OWNER {
        let operation = format!("research{index}");
        let payload = json!({
            "owner_user_id": 11,
            "origin": "https://internal.example",
            "route_family": "/teams/{segment}/reports",
            "operation": operation,
            "outcome": "success",
            "observed_at_ms": 20_000 + index as u64,
            "observation": browser_observation()
        });
        execute(
            &mut database,
            &request(
                "browser.site_observation.record",
                11,
                payload,
                Some(&format!("browser-lru-{index}")),
            ),
            1_000 + index as u64,
        )
        .unwrap();
    }
    for (operation, expected) in [
        ("research0", Value::Null),
        ("research200", Value::Bool(true)),
    ] {
        let payload = json!({
            "owner_user_id": 11,
            "origin": "https://internal.example",
            "route_family": "/teams/{segment}/reports",
            "operation": operation,
            "now_ms": 21_000
        });
        let found = execute(
            &mut database,
            &request("browser.site_observation.get", 11, payload, None),
            2_000,
        )
        .unwrap();
        if expected.is_null() {
            assert!(found.is_null());
        } else {
            assert_eq!(found["operation"], operation);
        }
    }
}

fn assert_browser_observation_replay_converges(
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
    let replayed = execute(&mut recovered, command, 3_000).unwrap();
    assert!(matches!(replayed["visit_count"].as_u64(), Some(1 | 2)));
    let mut get_payload = browser_identity(11);
    get_payload["now_ms"] = Value::from(10_001);
    assert_eq!(
        execute(
            &mut recovered,
            &request("browser.site_observation.get", 11, get_payload, None),
            3_001,
        )
        .unwrap(),
        replayed
    );
    let mut transaction = recovered.begin(7, 11).unwrap();
    let (start, end) = EntityKey::prefix_range(
        7,
        11,
        crate::generated_tofudb_ir::BROWSER_SITE_OBSERVATION_LRU_NAMESPACE,
        b"",
    )
    .unwrap();
    assert_eq!(
        recovered
            .entity_scan(&mut transaction, &start, &end, 2)
            .unwrap()
            .len(),
        1
    );
    let outbox_sequence = recovered
        .logical_outbox_status(7, 11)
        .unwrap()
        .last_sequence;
    assert!(matches!(outbox_sequence, 1 | 2));
}

#[test]
fn every_browser_observation_commit_fault_recovers_document_lru_and_outbox_atomically() {
    let mut payload = browser_identity(11);
    payload["outcome"] = Value::String("success".to_owned());
    payload["observed_at_ms"] = Value::from(10_000);
    payload["observation"] = browser_observation();
    let command = request(
        "browser.site_observation.record",
        11,
        payload,
        Some("faulted-browser-observation"),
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
        assert_browser_observation_replay_converges(vfs, &command);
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
        assert_browser_observation_replay_converges(vfs, &command);
    }
}

#[test]
fn worker_job_claim_horizon_is_a_query_over_claim_eligibility() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.set_worker_lease_test_time(50_000);
    database.set_worker_queue_test_time(1_000);
    let horizon = |kinds: Value| {
        request(
            "worker_job.claim_horizon",
            41,
            json!({"task_kinds": kinds, "user_id": 41}),
            None,
        )
    };
    assert_eq!(
        execute(&mut database, &horizon(json!(["horizon-kind"])), 1_000).unwrap(),
        json!({"claimableInMs": null})
    );
    let enqueue = request(
        "worker_job.enqueue",
        41,
        json!({
            "task_id": "horizon-job", "user_id": 41, "tenant_id": "tenant-a",
            "task_kind": "horizon-kind", "idempotency_key": "horizon-job",
            "available_at_ms": 4_000, "now_ms": 1_000
        }),
        Some("horizon-enqueue"),
    );
    execute(&mut database, &enqueue, 1_000).unwrap();
    assert_eq!(
        execute(
            &mut database,
            &horizon(json!(["other", "horizon-kind", "other"])),
            1_000
        )
        .unwrap(),
        json!({"claimableInMs": 3_000})
    );
    let too_many: Vec<String> = (0..=MAX_WORKER_JOB_CLAIM_KINDS)
        .map(|i| format!("k{i}"))
        .collect();
    for invalid in [
        json!([]),
        json!([""]),
        json!("horizon-kind"),
        json!(too_many),
    ] {
        assert_eq!(
            execute(&mut database, &horizon(invalid), 1_000).unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence(
                "worker_job.claim_horizon: invalid payload".to_owned()
            )
        );
    }
    database.set_worker_queue_test_time(4_000);
    assert_eq!(
        execute(&mut database, &horizon(json!(["horizon-kind"])), 4_000).unwrap(),
        json!({"claimableInMs": 0})
    );
}

#[test]
fn recent_projects_are_owner_scoped_bounded_blob_capable_and_receipted() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[91; 32], 1024 * 1024, 128 * 1024)
        .unwrap();

    let touch_a = request(
        "project.recent.touch",
        11,
        json!({"user_id": 11, "project_path": "/a", "last_used": 10}),
        Some("recent-touch-a"),
    );
    let first = execute(&mut database, &touch_a, 1_000).unwrap();
    assert_eq!(first, json!({"path": "/a", "count": 1, "last_used": 10}));
    assert_eq!(execute(&mut database, &touch_a, 9_000).unwrap(), first);

    let touch_many = request(
        "project.recent.touch_many",
        11,
        json!({
            "user_id": 11,
            "project_paths": ["/b", "/a", "/b"],
            "last_used": 20
        }),
        Some("recent-touch-many"),
    );
    assert_eq!(
        execute(&mut database, &touch_many, 2_000).unwrap(),
        json!({"touched": 2})
    );

    let long_path = "界".repeat(MAX_RECENT_PROJECT_PATH_CHARACTERS);
    let touch_long = request(
        "project.recent.touch",
        11,
        json!({"user_id": 11, "project_path": long_path, "last_used": 30}),
        Some("recent-touch-long"),
    );
    assert_eq!(
        execute(&mut database, &touch_long, 3_000).unwrap()["count"],
        1
    );

    let list = request("project.recent.list", 11, json!({"user_id": 11}), None);
    let listed = execute(&mut database, &list, 4_000).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 3);
    assert_eq!(listed[0]["path"], long_path);
    assert_eq!(
        listed[1],
        json!({"path": "/a", "count": 2, "last_used": 20})
    );
    assert_eq!(
        listed[2],
        json!({"path": "/b", "count": 1, "last_used": 20})
    );
    assert_eq!(
        execute(
            &mut database,
            &request("project.recent.list", 12, json!({"user_id": 12}), None,),
            4_000,
        )
        .unwrap(),
        json!([])
    );
    assert_eq!(
        execute(
            &mut database,
            &request("project.recent.list", 11, json!({"user_id": 12}), None,),
            4_000,
        )
        .unwrap_err(),
        SemanticExecutionError::AuthorityScopeMismatch
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        3
    );
    drop(database);

    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[91; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut reopened, &list, 5_000)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let clear = request(
        "project.recent.clear",
        11,
        json!({"user_id": 11}),
        Some("recent-clear"),
    );
    assert_eq!(
        execute(&mut reopened, &clear, 6_000).unwrap(),
        json!({"deleted": 3})
    );
    assert_eq!(
        execute(&mut reopened, &clear, 7_000).unwrap(),
        json!({"deleted": 3})
    );
    assert_eq!(execute(&mut reopened, &list, 8_000).unwrap(), json!([]));
    assert_eq!(
        reopened.logical_outbox_status(7, 11).unwrap().last_sequence,
        4
    );
}

#[test]
fn daily_cost_demand_preserves_large_documents_complete_months_and_date_probes() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let large = "x".repeat(9 * 1024 * 1024);
    for first in "0123456789٠".chars() {
        for second in "0123456789".chars() {
            let date = format!("2026-10-{first}{second}");
            execute(&mut database, &request("daily_cost.upsert",11,
                    json!({"user_id":11,"date":date,"cost":1.0,"conversations":{},"computed_at":1000}),
                    Some(&format!("daily-demand-{date}"))),1000).unwrap();
        }
    }
    execute(&mut database,&request("daily_cost.upsert",11,
            json!({"user_id":11,"date":"2026-10-12","cost":2.0,"conversations":{"large":large},"computed_at":1001}),
            Some("daily-demand-large")),1001).unwrap();
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let month = execute(
        &mut database,
        &request(
            "daily_cost.month",
            11,
            json!({"user_id":11,"year":2026,"month":10}),
            None,
        ),
        1002,
    )
    .unwrap();
    assert_eq!(month.as_array().unwrap().len(), 110);
    let row = month
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["date"] == "2026-10-12")
        .unwrap();
    assert_eq!(row["conversations"]["large"].as_str().unwrap(), large);
    for year in [2600, 2970] {
        execute(&mut database,&request("daily_cost.upsert",11,
                json!({"user_id":11,"date":format!("{year}-10-12"),"cost":1.0,"conversations":{},"computed_at":1002}),
                Some(&format!("daily-probe-{year}"))),1002).unwrap();
    }
    let mut dates = (1970..2971)
        .map(|year| format!("{year:04}-10-12"))
        .collect::<Vec<_>>();
    dates.extend(["2026-10-12".to_owned(), "2026-10-13".to_owned()]);
    let found = execute(
        &mut database,
        &request(
            "daily_cost.persisted_dates",
            11,
            json!({"user_id":11,"dates":dates}),
            None,
        ),
        1003,
    )
    .unwrap();
    assert_eq!(
        found,
        json!({"dates":["2026-10-12","2600-10-12","2970-10-12","2026-10-13"]})
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "daily_cost.month",
                12,
                json!({"user_id":12,"year":2026,"month":10}),
                None
            ),
            1004
        )
        .unwrap(),
        json!([])
    );
}

#[test]
fn worker_job_active_list_validates_fields_enforces_owner_isolation_and_defer_accepts_owner() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.set_worker_lease_test_time(50_000);
    database.set_worker_queue_test_time(1_000);

    // Enqueue jobs for owner 41 and owner 42.
    execute(
        &mut database,
        &request(
            "worker_job.enqueue",
            41,
            json!({
                "task_id": "conversation-attempt:att-41",
                "user_id": 41,
                "tenant_id": "tenant-7",
                "task_kind": "conversation-attempt",
                "payload": {"conversationId": "conv-41", "attemptId": "att-41"},
                "idempotency_key": "idem-41",
                "now_ms": 1_000
            }),
            Some("enq-41"),
        ),
        1_000,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "worker_job.enqueue",
            42,
            json!({
                "task_id": "conversation-attempt:att-42",
                "user_id": 42,
                "tenant_id": "tenant-7",
                "task_kind": "conversation-attempt",
                "payload": {"conversationId": "conv-42", "attemptId": "att-42"},
                "idempotency_key": "idem-42",
                "now_ms": 1_000
            }),
            Some("enq-42"),
        ),
        1_000,
    )
    .unwrap();

    // Field-level validation errors name user_id vs task_kinds distinctly.
    let missing_user = execute(
        &mut database,
        &request(
            "worker_job.active.list",
            41,
            json!({"task_kinds": ["conversation-attempt"]}),
            None,
        ),
        1_000,
    )
    .unwrap_err();
    assert_eq!(
        missing_user,
        SemanticExecutionError::InvalidPayloadFence(
            "worker_job.active.list: missing required field user_id".to_owned()
        )
    );
    let bad_user = execute(
        &mut database,
        &request(
            "worker_job.active.list",
            41,
            json!({"user_id": "bad", "task_kinds": ["conversation-attempt"]}),
            None,
        ),
        1_000,
    )
    .unwrap_err();
    assert_eq!(
        bad_user,
        SemanticExecutionError::InvalidPayloadFence(
            "worker_job.active.list: invalid field user_id".to_owned()
        )
    );
    let bad_kinds = execute(
        &mut database,
        &request(
            "worker_job.active.list",
            41,
            json!({"user_id": 41, "task_kinds": []}),
            None,
        ),
        1_000,
    )
    .unwrap_err();
    assert_eq!(
        bad_kinds,
        SemanticExecutionError::InvalidPayloadFence(
            "worker_job.active.list: invalid or missing field task_kinds".to_owned()
        )
    );

    // Cross-owner user_id is rejected with AuthorityScopeMismatch.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "worker_job.active.list",
                41,
                json!({"user_id": 42, "task_kinds": ["conversation-attempt"]}),
                None,
            ),
            1_000,
        )
        .unwrap_err(),
        SemanticExecutionError::AuthorityScopeMismatch
    );

    // Passing user_id: null with an authenticated owner_id != 0 stays isolated to owner 41
    // and projects attemptId.
    let scoped = execute(
        &mut database,
        &request(
            "worker_job.active.list",
            41,
            json!({"user_id": null, "task_kinds": ["conversation-attempt"]}),
            None,
        ),
        1_000,
    )
    .unwrap();
    assert_eq!(scoped.as_array().unwrap().len(), 1);
    assert_eq!(scoped[0]["userId"], 41);
    assert_eq!(scoped[0]["attemptId"], "att-41");

    // Reserved orchestration text-role kind/task_id and swarm task_id prefix are refused.
    for (task_id, task_kind) in [
        ("role-task-1", crate::orchestration::text_role::TASK_KIND),
        ("orchestration-role:run-1", "ordinary-kind"),
        ("orchestration-role-step:run-1:0", "ordinary-kind"),
        ("swarm-native-worker:session-1:child-1", "ordinary-kind"),
    ] {
        assert_eq!(
            execute(
                &mut database,
                &request(
                    "worker_job.enqueue",
                    41,
                    json!({
                        "task_id": task_id,
                        "user_id": 41,
                        "tenant_id": "tenant-7",
                        "task_kind": task_kind,
                        "idempotency_key": format!("reserved-{task_id}"),
                        "now_ms": 1_000
                    }),
                    Some(&format!("reserved-cmd-{task_id}")),
                ),
                1_000,
            )
            .unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence(
                "worker_job.enqueue: invalid payload".to_owned()
            )
        );
    }

    // Claim owner 41's job with optional user_id and defer it with optional user_id.
    let claimed = execute(
        &mut database,
        &request(
            "worker_job.claim_next",
            41,
            json!({
                "worker_id": "worker-41",
                "user_id": 41,
                "now_ms": 1_000,
                "task_kinds": ["conversation-attempt"]
            }),
            Some("claim-41"),
        ),
        1_000,
    )
    .unwrap();
    assert_eq!(claimed["taskId"], "conversation-attempt:att-41");
    let fence = claimed["fencingToken"].as_u64().unwrap();

    let deferred = execute(
        &mut database,
        &request(
            "worker_job.defer",
            41,
            json!({
                "task_id": "conversation-attempt:att-41",
                "worker_id": "worker-41",
                "user_id": 41,
                "fencing_token": fence,
                "now_ms": 1_100,
                "available_at_ms": 2_000,
                "replay_cursor": 0,
                "observed_cancel_sequence": 0
            }),
            Some("defer-41"),
        ),
        1_100,
    )
    .unwrap();
    assert_eq!(deferred["ok"], true);
    assert_eq!(deferred["job"]["status"], "suspended");
}
