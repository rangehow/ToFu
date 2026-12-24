//! Domain semantic-executor tests: desktop waits and cleanup.

use super::*;

#[test]
fn project_consultation_birth_binds_turn_and_receipt_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut call = |operation, payload, command| {
        execute(
            &mut database,
            &request(operation, 11, payload, command),
            2_000,
        )
    };
    let project = "/project";
    for (id, command) in [("lead", "make-lead"), ("worker", "make-worker")] {
        call(
            "conversation.create",
            json!({
                "conv_id":id,"user_id":11,"settings":{"projectPath":project}
            }),
            Some(command),
        )
        .unwrap();
    }
    let source = call(
        "turn.append_settled",
        json!({
            "conversation_id":"lead","user_id":11,"command_id":"human-source",
            "actor":"human","kind":"input","projection":{"content":"human"},
            "turn_id":"source"
        }),
        Some("human-source"),
    )
    .unwrap();
    let key = format!("11:{:x}", Sha256::digest(project.as_bytes()));
    call("record.put", json!({
            "namespace":"project.coordination.binding.v1","key":key,
            "expected_version":0,"value":{"projectPath":project,"conversationId":"lead","revision":8,"availability":"available"}
        }), Some("project-binding")).unwrap();
    let row = json!({
        "id":"assignment","execution":null,
        "grant":{"owner":11,"tenant":null,"createdAt":1.0,"revoked":false,"revision":2,"bindingRevision":8},
        "request":{
            "projectPath":project,"coordinatorId":"lead","recipientId":"worker",
            "authorizationSource":{"conversationId":"lead","turnId":"source","projectionRevision":source["turn"]["projectionRevision"]},
            "brief":"Compare both choices","model":"frozen-model",
            "budget":{"deadline":10.0,"maxTokens":800,"maxModelRequests":1}
        }
    });
    call("project.dispatch.commit", json!({
            "user_id":11,"project_path":project,"head":{},"expected_revision":0,
            "changes":[{"collection":"assignments","id":"assignment","expected_version":0,"value":row}]
        }), Some("project-grant")).unwrap();
    let mut birth = json!({
        "user_id":11,"conversation_id":"worker","dispatch_mode":"project_dispatch_birth_v1",
        "command_id":"project-dispatch:assignment","expected_conversation_revision":1,
        "project_birth":{"project_path":project,"assignment_id":"assignment","assignment_version":1,"tenant":null}
    });
    assert!(call("turn.create_pair", birth.clone(), Some("stale-birth")).is_err());
    let read_grant =
        json!({"user_id":11,"project_path":project,"collection":"assignments","id":"assignment"});
    assert!(
        call("project.dispatch.get", read_grant.clone(), None).unwrap()["value"]["execution"]
            .is_null()
    );
    birth["expected_conversation_revision"] = json!(0);
    let result = call("turn.create_pair", birth.clone(), Some("atomic-birth")).unwrap();
    let execution = &result["projectExecution"];
    assert_eq!(execution["turnId"], result["turn"]["turnId"]);
    assert_eq!(execution["attemptId"], result["attempt"]["attemptId"]);
    assert_eq!(result["submittedTurn"]["actor"], "virtual_user");
    assert_eq!(result["_needsStart"], false);
    let config = call(
        "turn.attempt.get",
        json!({
            "user_id":11,"attempt_id":execution["attemptId"],"include_execution_config":true
        }),
        None,
    )
    .unwrap();
    assert_eq!(config["config"]["model"], "frozen-model");
    assert_eq!(config["config"]["executionLimits"]["max_model_requests"], 1);
    assert_eq!(config["config"]["executionLimits"]["max_tool_calls"], 0);
    assert_eq!(
        call("project.dispatch.get", read_grant, None).unwrap()["value"]["execution"],
        *execution
    );
    let replay = call("turn.create_pair", birth.clone(), Some("replay-birth")).unwrap();
    assert_eq!(replay["projectExecution"], *execution);
    birth["expected_conversation_revision"] = json!(1);
    assert!(call("turn.create_pair", birth, Some("different-birth")).is_err());
    let task_id = format!(
        "conversation-attempt:{}",
        execution["attemptId"].as_str().unwrap()
    );
    let mut queue = json!({
        "user_id":11,"attempt_id":execution["attemptId"],"project_assignment":"other",
        "principal":{"kind":"user","subject_id":"11","owner_user_id":11,"tenant_id":null,"scopes":[]}
    });
    assert!(call(
        "turn.attempt.dispatch_worker",
        queue.clone(),
        Some("wrong-assignment")
    )
    .is_err());
    assert!(call(
        "worker_job.get",
        json!({"user_id":11,"task_id":task_id}),
        None
    )
    .unwrap()
    .is_null());
    queue["project_assignment"] = json!("assignment");
    let queued = call(
        "turn.attempt.dispatch_worker",
        queue.clone(),
        Some("exact-queue"),
    )
    .unwrap();
    assert_eq!(queued["attempt"]["taskId"], task_id);
    let replay = call("turn.attempt.dispatch_worker", queue, Some("exact-queue")).unwrap();
    assert_eq!(replay["attempt"]["taskId"], task_id);
}

#[test]
fn record_put_conflicts_distinguish_version_cas_from_command_id_reuse() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let put = |expected_version, value, command| {
        request(
            "record.put",
            11,
            json!({
                "namespace":"record.put.conflict.detail.v1","key":"entry",
                "expected_version":expected_version,"value":value,
            }),
            Some(command),
        )
    };
    let created = execute(
        &mut database,
        &put(0, json!({"n":1}), "record-put-create"),
        2_000,
    )
    .unwrap();
    assert_eq!(created["version"], 1);
    let cas = execute(
        &mut database,
        &put(0, json!({"n":2}), "record-put-stale-cas"),
        2_001,
    )
    .unwrap_err();
    assert_eq!(
        cas,
        SemanticExecutionError::ConflictFence(VERSION_CONFLICT),
        "{cas:?}"
    );
    let reused = execute(
        &mut database,
        &put(1, json!({"n":2}), "record-put-create"),
        2_002,
    )
    .unwrap_err();
    assert_eq!(
        reused,
        SemanticExecutionError::ConflictFence(COMMAND_ID_REUSED),
        "{reused:?}"
    );
    assert_ne!(cas, reused);
}

#[test]
fn create_pair_replays_live_command_attempt_when_command_index_row_is_missing() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let create = request(
        "turn.create_pair",
        11,
        json!({
            "conversation_id": "replay-live-command",
            "user_id": 11,
            "command_id": "birth-replay-live",
            "input_projection": {"content": "hello"},
            "config": {},
            "conversation_defaults": {"allowCreate": true, "title": "Replay", "settings": {}}
        }),
        Some("birth-replay-live"),
    );
    let created = execute(&mut database, &create, 1_000).unwrap();
    assert_eq!(created["idempotentReplay"], false, "{created:?}");
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();

    let mut transaction = database.begin(7, 11).unwrap();
    crate::turn::remove_attempt_command_for_test(
        &database,
        &mut transaction,
        "replay-live-command",
        "birth-replay-live",
    )
    .unwrap();
    database.commit(transaction).unwrap();

    let replayed = execute(&mut database, &create, 1_001).unwrap();
    assert_eq!(replayed["idempotentReplay"], true, "{replayed:?}");
    assert_eq!(replayed["attempt"]["attemptId"], attempt_id);
    assert_eq!(replayed["turn"], created["turn"]);
}

#[test]
fn attempt_get_resolves_committed_command_identity() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let create = request(
        "turn.create_pair",
        11,
        json!({
            "conversation_id": "command-lookup",
            "user_id": 11,
            "command_id": "birth-command-lookup",
            "input_projection": {"content": "hello"},
            "config": {},
            "conversation_defaults": {"allowCreate": true, "title": "Lookup", "settings": {}}
        }),
        Some("birth-command-lookup"),
    );
    let created = execute(&mut database, &create, 1_000).unwrap();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();

    let found = execute(
        &mut database,
        &request(
            "turn.attempt.get",
            11,
            json!({
                "user_id": 11,
                "conversation_id": "command-lookup",
                "command_id": "birth-command-lookup",
            }),
            None,
        ),
        1_001,
    )
    .unwrap();
    assert_eq!(found["attemptId"], attempt_id, "{found:?}");
    assert_eq!(found["commandId"], "birth-command-lookup", "{found:?}");

    let missing = execute(
        &mut database,
        &request(
            "turn.attempt.get",
            11,
            json!({
                "user_id": 11,
                "conversation_id": "command-lookup",
                "command_id": "unknown-command",
            }),
            None,
        ),
        1_002,
    )
    .unwrap();
    assert!(missing.is_null(), "{missing:?}");
}

#[test]
fn stale_turn_event_patch_rebases_once_for_live_attempt() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let created = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "stale-rebase",
                "user_id": 11,
                "command_id": "stale-rebase-pair",
                "input_projection": {"content": "question"},
                "config": {},
                "conversation_defaults": {"allowCreate": true, "title": "Stale", "settings": {}}
            }),
            Some("stale-rebase-pair"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id": attempt_id, "task_id": "stale-task", "user_id": 11}),
            Some("stale-rebase-bind"),
        ),
        1_010,
    )
    .unwrap();
    let turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "stale-rebase",
                "turn_id": created["turn"]["turnId"],
                "user_id": 11
            }),
            None,
        ),
        1_020,
    )
    .unwrap();
    let base = turn["projectionRevision"].as_u64().unwrap();
    let event = |sequence: u64, base: u64, command: &str, operations: Value| {
        request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "task_id": "stale-task",
                "event_type": "projection_updated",
                "event_payload": {"phase": "calling", "updateKind": "tool_start"},
                "projection_patch": {
                    "version": 1,
                    "baseRevision": base,
                    "targetRevision": base + 1,
                    "operations": operations
                },
                "task_event": {
                    "task_id": "stale-task",
                    "sequence": sequence,
                    "event": {"type": "tool_start", "roundNum": sequence}
                },
                "now": 1_300 + sequence
            }),
            Some(command),
        )
    };
    let first = execute(
        &mut database,
        &event(
            1,
            base,
            "stale-event-first",
            json!([{"op": "set", "path": ["content"], "value": "base"}]),
        ),
        1_301,
    )
    .unwrap();
    assert_eq!(first["projection_revision"], base + 1);

    let second = event(
        2,
        base,
        "stale-event-second",
        json!([{"op": "append_text", "path": ["content"], "value": "!"}]),
    );
    let rebased = execute(&mut database, &second, 1_302).unwrap();
    assert_eq!(rebased["applied"], true);
    assert_eq!(rebased["projection_revision"], base + 2);
    assert_eq!(
        execute(&mut database, &second, 1_304).unwrap_err(),
        SemanticExecutionError::TurnProjectionStale
    );
    let turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "stale-rebase",
                "turn_id": created["turn"]["turnId"],
                "user_id": 11
            }),
            None,
        ),
        1_303,
    )
    .unwrap();
    assert_eq!(turn["projection"]["content"], "base!");
}

#[test]
fn large_agent_checkpoint_uses_blob_budget_and_compact_outbox() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "swarm.session.save",
            11,
            json!({
                "swarm_key":"large-semantic", "specs":[], "config":{"user_id":11}, "now_ms":100
            }),
            Some("large-session"),
        ),
        1_000,
    )
    .unwrap();
    let content = "界".repeat(3 * 1024 * 1024);
    let checkpoint = request(
        "swarm.agent.save",
        11,
        json!({
            "swarm_key":"large-semantic", "agent_id":"worker", "status":"completed",
            "messages":[{"role":"tool", "content":content}],
            "result":{"final_answer":"done"}, "delivered":false, "now_ms":200
        }),
        Some("large-checkpoint"),
    );
    assert!(checkpoint.payload.len() > crate::protocol::MAX_PAYLOAD_BYTES);
    let saved = execute(&mut database, &checkpoint, 2_000).unwrap();
    assert_eq!(execute(&mut database, &checkpoint, 2_001).unwrap(), saved);
    let mut divergent = checkpoint.clone();
    let mut value: Value = serde_json::from_slice(&divergent.payload).unwrap();
    value["result"]["final_answer"] = json!("different");
    divergent.payload = serde_json::to_vec(&value).unwrap();
    assert!(execute(&mut database, &divergent, 2_002).is_err());
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let query = request(
        "swarm.session.get",
        11,
        json!({"swarm_key":"large-semantic"}),
        None,
    );
    let recovered = execute(&mut database, &query, 3_000).unwrap();
    assert_eq!(recovered["agents"][0]["messages"][0]["content"], content);
    let other = request(
        "swarm.session.get",
        12,
        json!({"swarm_key":"large-semantic"}),
        None,
    );
    assert!(execute(&mut database, &other, 3_001).unwrap().is_null());
}

fn seed_desktop_wait_registration(database: &mut AuthorityDatabase) -> (Request, Request, String) {
    use tofu_contracts::desktop_device_waits::{REGISTER, WAITS};
    let mut call = |operation, value, command| {
        execute(
            database,
            &request(operation, 11, value, Some(command)),
            1_000,
        )
        .unwrap()
    };
    let conversation = "native-wait-conversation";
    let device = "native-wait-desktop";
    let hash = format!("{:x}", Sha256::digest(format!("id:{device}")));
    let device_key = &hash[..32];
    call(
        "record.put",
        json!({
            "namespace":"desktop.node.v1","key":format!("11:{device}"),"expected_version":0,
            "value":{"version":1,"owner":11,"nodeId":device,"state":"active"},
        }),
        "desktop-fixture-node",
    );
    call(
        "conversation.create",
        json!({
            "conv_id":conversation,"user_id":11,"settings":{"desktopEnabled":true},
        }),
        "desktop-fixture-conversation",
    );
    let pair = call(
        "turn.create_pair",
        json!({
            "conversation_id":conversation,"user_id":11,"command_id":"desktop-fixture-turn",
            "input_projection":{"content":"Wait for the registered desktop"},
            "dispatch_mode":"conversation_executor","dispatch_worker":true,
            "config":{"model":"wait-model","desktopEnabled":true,"schedulerEnabled":true,"toolSchemas":[{}]},
        }),
        "desktop-fixture-turn",
    );
    let attempt = &pair["attempt"]["attemptId"];
    let turn = &pair["turn"]["turnId"];
    let task = &pair["attempt"]["taskId"];
    let job = call(
        "worker_job.claim_next",
        json!({
            "user_id":11,"worker_id":"desktop-wait-worker","task_kinds":["conversation-attempt"],
            "now_ms":1_000,"lease_ms":60_000,
        }),
        "desktop-fixture-worker",
    );
    assert_eq!(job["taskId"], *task, "{job}");
    let claim = json!({"worker_id":"desktop-wait-worker","fencing_token":job["fencingToken"]});
    let start = request(
        "turn.attempt.start",
        11,
        json!({
            "user_id":11,"attempt_id":attempt,"task_id":task,"worker_claim":claim,
        }),
        Some("desktop-fixture-attempt"),
    );
    let put = request(
        "record.put",
        11,
        json!({
            "namespace":WAITS,"user_id":11,
            REGISTER:{
                "conversationId":conversation,"turnId":turn,"attemptId":attempt,"workerClaim":claim,
                "device":{"selector":device,"agentId":device,"name":null,"key":device_key},
                "reason":"The current turn needs this desktop",
            },
        }),
        Some("native-desktop-wait"),
    );
    (put, start, format!("11:{device_key}:{conversation}"))
}

fn desktop_wait_registration_rows(
    database: &mut AuthorityDatabase,
    pointer: &str,
) -> (usize, Value) {
    use tofu_contracts::desktop_device_waits::{PENDING, WAITS};
    let waits = execute(
        database,
        &request(
            "record.list",
            11,
            json!({"namespace":WAITS,"prefix":"11:"}),
            None,
        ),
        2_100,
    )
    .unwrap();
    let pending = execute(
        database,
        &request(
            "record.get",
            11,
            json!({"namespace":PENDING,"key":pointer}),
            None,
        ),
        2_100,
    )
    .unwrap();
    let waits = waits.as_array().expect("native wait rows");
    if let Some(wait) = waits.first() {
        assert_eq!(wait["value"]["waitId"], pending["value"]["waitId"]);
        assert_eq!(
            wait["value"]["conversationId"],
            pending["value"]["conversationId"]
        );
    } else {
        assert!(
            pending.is_null(),
            "wait index remained without its record: {pending}"
        );
    }
    (waits.len(), pending)
}

#[test]
fn scheduled_compaction_marker_requires_current_worker_and_exact_old_value() {
    use tofu_contracts::{desktop_device_waits, scheduled_compaction};
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let (existing_worker, start, _) = seed_desktop_wait_registration(&mut database);
    let body: Value = serde_json::from_slice(&existing_worker.payload).unwrap();
    let worker = &body[desktop_device_waits::REGISTER];
    let conversation = worker["conversationId"].as_str().unwrap();
    let selector = json!({
        "namespace":scheduled_compaction::NAMESPACE,
        "key":format!("11:{:x}", Sha256::digest(conversation.as_bytes())),
        "conversation_id":conversation,"user_id":11,
    });
    let marker = |id: &str| {
        json!({
            "owner":11,"conversationId":conversation,"requestId":id,"requestedAt":2_000,
            "reason":"compaction_conversation_busy",
        })
    };
    let schedule = |database: &mut AuthorityDatabase, id: &str| {
        let mut put = selector.clone();
        put["expected_version"] = json!(0);
        put["value"] = marker(id);
        execute(database, &request("record.put", 11, put, Some(id)), 2_000).unwrap()
    };
    assert_eq!(schedule(&mut database, "before-cancel")["version"], 1);
    let mut claim = selector.clone();
    claim["expected_version"] = json!(1);
    claim["expected_value"] = marker("before-cancel");
    claim[scheduled_compaction::CLAIM] = json!({
        "turn_id":worker["turnId"],"attempt_id":worker["attemptId"],"worker_claim":worker["workerClaim"],
    });
    let put = |payload, id| request("record.put", 11, payload, Some(id));
    let pending = put(claim.clone(), "not-started");
    let error = execute(&mut database, &pending, 2_000).unwrap_err();
    assert_eq!(error.code(), "database_conflict", "{error:?}");
    assert_eq!(
        execute(&mut database, &start, 2_000).unwrap()["status"],
        "running"
    );
    let mut generic_update = selector.clone();
    generic_update["expected_version"] = json!(1);
    generic_update["value"] = marker("different-request");
    let generic_update = put(generic_update, "unfenced-replace-marker");
    let error = execute(&mut database, &generic_update, 2_000).unwrap_err();
    assert_eq!(error.code(), "database_protocol_error", "{error:?}");

    let mut cancel = selector.clone();
    cancel["expected_version"] = json!(1);
    cancel["expected_value"] = marker("before-cancel");
    let remove = request("record.delete", 11, cancel, Some("cancel-old"));
    assert_eq!(
        execute(&mut database, &remove, 2_000).unwrap()["deleted"],
        true
    );
    let mut generic_claim = selector.clone();
    generic_claim["expected_version"] = json!(0);
    generic_claim["value"] = marker("forged-claim");
    generic_claim["value"]["claim"] = json!({
        "turnId":worker["turnId"],"attemptId":worker["attemptId"],
        "workerId":worker["workerClaim"]["worker_id"],
        "fencingToken":worker["workerClaim"]["fencing_token"],
    });
    let generic_claim = put(generic_claim, "unfenced-create-marker");
    let error = execute(&mut database, &generic_claim, 2_000).unwrap_err();
    assert_eq!(error.code(), "database_protocol_error", "{error:?}");
    assert_eq!(schedule(&mut database, "after-cancel")["version"], 1);
    let raced = put(claim.clone(), "raced-replacement");
    assert_eq!(
        execute(&mut database, &raced, 2_000).unwrap_err().code(),
        "database_conflict"
    );

    claim["expected_value"] = marker("after-cancel");
    let mut foreign = put(claim.clone(), "wrong-tenant");
    foreign.tenant_id = Some(8);
    assert_eq!(
        execute(&mut database, &foreign, 2_000).unwrap_err().code(),
        "database_conflict"
    );
    let mut stale = claim.clone();
    stale[scheduled_compaction::CLAIM]["worker_claim"]["fencing_token"] = json!(99);
    let stale = put(stale, "stale-worker");
    assert_eq!(
        execute(&mut database, &stale, 2_000).unwrap_err().code(),
        "database_conflict"
    );
    let claim = put(claim, "authorized-worker");
    let receipt = execute(&mut database, &claim, 2_000).unwrap();
    assert_eq!(receipt["version"], 2);
    assert_eq!(execute(&mut database, &claim, 2_000).unwrap(), receipt);
    let get = request("record.get", 11, selector.clone(), None);
    let stored = execute(&mut database, &get, 2_000).unwrap();
    assert_eq!(stored["value"]["requestId"], "after-cancel");
    assert_eq!(stored["value"]["claim"]["attemptId"], worker["attemptId"]);
    assert_eq!(
        stored["value"]["claim"]["workerId"],
        worker["workerClaim"]["worker_id"]
    );
    let mut duplicate: Value = serde_json::from_slice(&claim.payload).unwrap();
    duplicate["expected_version"] = stored["version"].clone();
    duplicate["expected_value"] = stored["value"].clone();
    let duplicate = put(duplicate, "duplicate-applying-worker");
    assert_eq!(
        execute(&mut database, &duplicate, 2_000)
            .unwrap_err()
            .code(),
        "database_conflict"
    );
    let mut cancel = selector;
    cancel["expected_version"] = stored["version"].clone();
    cancel["expected_value"] = stored["value"].clone();
    let cancel = request("record.delete", 11, cancel, Some("cancel-while-applying"));
    assert_eq!(
        execute(&mut database, &cancel, 2_000).unwrap(),
        json!({"deleted":false,"applying":true}),
    );
    assert_eq!(execute(&mut database, &get, 2_000).unwrap(), stored);
}

#[test]
fn desktop_wait_registration_requires_a_live_owned_attempt_and_replays() {
    use tofu_contracts::desktop_device_waits::REGISTER;
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let (put, start, pointer) = seed_desktop_wait_registration(&mut database);
    let pending = execute(&mut database, &put, 2_000).unwrap_err();
    assert_eq!(pending.code(), "database_conflict");
    assert_eq!(
        execute(&mut database, &start, 2_000).unwrap()["status"],
        "running"
    );
    let original: Value = serde_json::from_slice(&put.payload).unwrap();
    for (field, value) in [
        ("conversationId", json!("another-conversation")),
        ("turnId", json!("another-turn")),
        (
            "workerClaim",
            json!({"worker_id":"desktop-wait-worker","fencing_token":99}),
        ),
    ] {
        let mut modified = original.clone();
        modified[REGISTER][field] = value;
        let rejected = execute(
            &mut database,
            &request("record.put", 11, modified, Some(field)),
            2_010,
        );
        assert_eq!(rejected.unwrap_err().code(), "database_conflict");
    }
    for (owner, tenant, command) in [(12, 7, "other-owner"), (11, 8, "other-tenant")] {
        let mut foreign = put.clone();
        let mut payload = original.clone();
        payload["user_id"] = json!(owner);
        foreign.payload = serde_json::to_vec(&payload).unwrap();
        foreign.owner_id = owner;
        foreign.tenant_id = Some(tenant);
        foreign.command_id = Some(command.to_owned());
        assert_eq!(
            execute(&mut database, &foreign, 2_020).unwrap_err().code(),
            "database_conflict"
        );
    }
    let request_desktop = |enabled, command| {
        request(
            "conversation.settings.update",
            11,
            json!({
                "conv_id":original[REGISTER]["conversationId"],"user_id":11,"updates":{"desktopEnabled":enabled},
            }),
            Some(command),
        )
    };
    execute(
        &mut database,
        &request_desktop(false, "disable-native-desktop-wait"),
        2_030,
    )
    .unwrap();
    assert_eq!(
        execute(&mut database, &put, 2_040).unwrap_err().code(),
        "authority_scope_mismatch"
    );
    assert_eq!(
        desktop_wait_registration_rows(&mut database, &pointer),
        (0, Value::Null)
    );
    execute(
        &mut database,
        &request_desktop(true, "enable-native-desktop-wait"),
        2_050,
    )
    .unwrap();

    let accepted = execute(&mut database, &put, 2_100).unwrap();
    assert_eq!(accepted["created"], true);
    assert_eq!(
        accepted["wait"]["wake"]["toolsConfig"],
        json!({"model":"wait-model","schedulerEnabled":true})
    );
    assert_eq!(execute(&mut database, &put, 2_101).unwrap(), accepted);
    let mut retry = put.clone();
    retry.command_id = Some("different-call-same-device".into());
    assert_eq!(
        execute(&mut database, &retry, 2_102).unwrap(),
        json!({"wait":accepted["wait"],"created":false})
    );
    let stopped = request(
        "worker_job.request_cancel",
        11,
        json!({
            "user_id":11,"task_id":accepted["wait"]["source"]["taskId"],
            "now_ms":2_103,"reason":"test owner stop",
        }),
        Some("stop-native-wait-attempt"),
    );
    execute(&mut database, &stopped, 2_103).unwrap();
    retry.command_id = Some("register-after-owner-stop".into());
    assert_eq!(
        execute(&mut database, &retry, 2_104).unwrap_err().code(),
        "database_conflict"
    );
    assert_eq!(desktop_wait_registration_rows(&mut database, &pointer).0, 1);
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    assert_eq!(desktop_wait_registration_rows(&mut reopened, &pointer).0, 1);
    assert_eq!(execute(&mut reopened, &put, 2_200).unwrap(), accepted);
}

#[test]
fn desktop_wait_registration_wal_fault_recovers_both_record_and_pointer_or_neither() {
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    let (put, start, _) = seed_desktop_wait_registration(&mut baseline);
    execute(&mut baseline, &start, 2_000).unwrap();
    baseline_vfs.arm_fault(None).unwrap();
    assert_eq!(
        execute(&mut baseline, &put, 2_100).unwrap()["created"],
        true
    );
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    let mut failed_before_commit = false;
    for (index, operation) in trace.iter().enumerate() {
        if !matches!(
            operation,
            Operation::Write | Operation::SyncData | Operation::SyncAll
        ) {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        let (put, start, pointer) = seed_desktop_wait_registration(&mut database);
        execute(&mut database, &start, 2_000).unwrap();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let result = execute(&mut database, &put, 2_100);
        drop(database);
        vfs.crash().unwrap();
        vfs.arm_fault(None).unwrap();
        let mut recovered =
            AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
        let (waits, _) = desktop_wait_registration_rows(&mut recovered, &pointer);
        assert!(waits <= 1);
        if result.is_ok() {
            assert_eq!(waits, 1);
        }
        failed_before_commit |= result.is_err() && waits == 0;
    }
    assert!(
        failed_before_commit,
        "fault campaign must exercise a failed commit"
    );
}

fn prepare_desktop_wait_wake(
    database: &mut AuthorityDatabase,
) -> (Request, Request, String, String) {
    use tofu_contracts::desktop_device_waits::{DELIVER, WAITS};
    let (register, start, pointer) = seed_desktop_wait_registration(database);
    let wait = execute(database, &start, 2_000).unwrap();
    assert_eq!(wait["status"], "running");
    let registered = execute(database, &register, 2_010).unwrap();
    let wait_id = registered["wait"]["waitId"].as_str().unwrap().to_owned();
    let mut call = |operation, payload, name| {
        execute(
            database,
            &request(operation, 11, payload, Some(name)),
            2_020,
        )
        .unwrap()
    };
    call(
        "credential.create",
        json!({
            "credential_id":"native-wait-bridge","owner_user_id":11,
            "tenant_id":"","name":"Native desktop","prefix":"tofu_live_",
            "secret_hash":"a".repeat(64),"scopes":["agents:bridge"],
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":2.0,
        }),
        "native-wait-credential",
    );
    call(
        "record.put",
        json!({
            "namespace":"desktop.node.v1","key":"11:native-wait-desktop","expected_version":1,
            "value":{"version":1,"owner":11,"nodeId":"native-wait-desktop","state":"active",
                     "name":"Fixture desktop","credentialId":"native-wait-bridge"},
        }),
        "native-wait-node-binding",
    );
    call(
        "record.put",
        json!({
            "namespace":"desktop.node.credential.v1","key":"11:native-wait-bridge","expected_version":0,
            "value":{"version":1,"owner":11,"nodeId":"native-wait-desktop","credentialId":"native-wait-bridge"},
        }),
        "native-wait-reverse-binding",
    );
    let start: Value = serde_json::from_slice(&start.payload).unwrap();
    let settle = request(
        "turn.event.record",
        11,
        json!({
            "user_id":11, "attempt_id":start["attempt_id"], "task_id":start["task_id"],
            "worker_claim":start["worker_claim"], "terminal":true,"status":"completed",
            "projection":{"content":"I’ll continue when the device comes online."},
            "settlement":{"outcome":"completed","cause":"completed","resumeOptions":[]},
        }),
        Some("finish-registering-attempt"),
    );
    let wake = request(
        "record.put",
        11,
        json!({
            "namespace":WAITS,DELIVER:{
                "waitId":wait_id,"agentId":"native-wait-desktop", "credentialId":"native-wait-bridge",
                "connectedAt":2_100,"observedAt":2_100,"connectionEpoch":2,
            },
        }),
        Some("wake-native-wait"),
    );
    (wake, settle, pointer, wait_id)
}

#[test]
fn desktop_wait_wake_leaves_a_busy_or_planning_lane_parked_and_delivers_once() {
    use tofu_contracts::desktop_device_waits::{DELIVER, PENDING, WAITS};
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let (mut wake, settle, pointer, wait_id) = prepare_desktop_wait_wake(&mut database);
    let mut attempt = wake.clone();
    let payload: Value = serde_json::from_slice(&wake.payload).unwrap();
    let mut unrelated = payload.clone();
    unrelated[DELIVER]["credentialId"] = json!("some-other-token");
    attempt.payload = serde_json::to_vec(&unrelated).unwrap();
    attempt.command_id = Some("wake-with-wrong-credential".into());
    assert_eq!(
        execute(&mut database, &attempt, 2_100).unwrap_err().code(),
        "authority_scope_mismatch"
    );
    let mut stale = payload.clone();
    stale[DELIVER]["observedAt"] = json!(2_005);
    stale[DELIVER]["connectedAt"] = json!(2_005);
    attempt.payload = serde_json::to_vec(&stale).unwrap();
    attempt.command_id = Some("wake-observation-before-registration".into());
    assert_eq!(
        execute(&mut database, &attempt, 2_100).unwrap()["outcome"],
        "stale"
    );
    attempt.payload = wake.payload.clone();
    attempt.command_id = Some("wake-with-busy-conversation".into());
    assert_eq!(
        execute(&mut database, &attempt, 2_100).unwrap()["outcome"],
        "busy"
    );
    assert_eq!(desktop_wait_registration_rows(&mut database, &pointer).0, 1);
    execute(&mut database, &settle, 2_120).unwrap();
    let plan_mode = |enabled, id| {
        request(
            "conversation.settings.update",
            11,
            json!({
                "conv_id":"native-wait-conversation","user_id":11,"updates":{"planMode":enabled},
            }),
            Some(id),
        )
    };
    execute(&mut database, &plan_mode(true, "enter-wake-plan"), 2_130).unwrap();
    attempt.command_id = Some("wake-with-planning-conversation".into());
    assert_eq!(
        execute(&mut database, &attempt, 2_140).unwrap()["outcome"],
        "busy"
    );
    execute(&mut database, &plan_mode(false, "leave-wake-plan"), 2_150).unwrap();

    let nonhuman_pause = request(
        "queue.enqueue",
        11,
        json!({
            "conv_id":"native-wait-conversation","user_id":11,"queue_id":"queued-goal","kind":"goal_continuation",
            "message":{"content":"Goal continuation"},"config":{},"created_at_ms":2_152,
        }),
        Some("enqueue-goal-before-device-wake"),
    );
    execute(&mut database, &nonhuman_pause, 2_152).unwrap();
    attempt.command_id = Some("wake-with-queued-goal".into());
    assert_eq!(
        execute(&mut database, &attempt, 2_153).unwrap()["outcome"],
        "busy"
    );
    let queued = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"native-wait-conversation","user_id":11}),
            None,
        ),
        2_153,
    )
    .unwrap();
    assert_eq!(queued[0]["queueId"], "queued-goal");
    execute(
        &mut database,
        &request(
            "queue.remove",
            11,
            json!({"conv_id":"native-wait-conversation","queue_id":"queued-goal","user_id":11}),
            Some("remove-queued-goal"),
        ),
        2_154,
    )
    .unwrap();

    let stop_key = format!("11:{:x}", Sha256::digest("native-wait-conversation"));
    execute(
        &mut database,
        &request(
            "record.put",
            11,
            json!({
                "namespace":"conversation.pending_abort.v1","key":stop_key,"expected_version":0,
                "value":{"owner":11,"conversationId":"native-wait-conversation","occurredAt":2.155},
            }),
            Some("stop-before-device-wake"),
        ),
        2_155,
    )
    .unwrap();
    attempt.command_id = Some("wake-observed-before-stop".into());
    assert_eq!(
        execute(&mut database, &attempt, 2_156).unwrap()["outcome"],
        "busy"
    );
    let mut fresh_observation = payload.clone();
    fresh_observation[DELIVER]["connectionEpoch"] = json!(3);
    fresh_observation[DELIVER]["connectedAt"] = json!(2_190);
    fresh_observation[DELIVER]["observedAt"] = json!(2_190);
    wake.payload = serde_json::to_vec(&fresh_observation).unwrap();
    let delivery = execute(&mut database, &wake, 2_200).unwrap();

    assert_eq!(delivery["outcome"], "started", "{delivery}");
    assert_eq!(delivery["wait"]["state"], "delivered");
    assert_eq!(delivery["wait"]["delivery"]["disposition"], "started");
    assert_eq!(
        delivery["wait"]["delivery"]["agentId"],
        "native-wait-desktop"
    );
    assert_eq!(execute(&mut database, &wake, 2_201).unwrap(), delivery);
    attempt.command_id = Some("wake-after-delivery-with-new-receipt".into());
    let already_closed = execute(&mut database, &attempt, 2_202).unwrap();
    assert_eq!(
        already_closed,
        json!({"outcome":"closed","wait":delivery["wait"]})
    );
    let read = |namespace, key: &str| {
        request(
            "record.get",
            11,
            json!({"namespace":namespace,"key":key}),
            None,
        )
    };
    assert_eq!(
        execute(&mut database, &read(PENDING, &pointer), 2_202).unwrap(),
        Value::Null
    );

    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let row = execute(&mut reopened, &read(WAITS, &format!("11:{wait_id}")), 2_210).unwrap();
    assert_eq!(row["value"], delivery["wait"]);
    let worker = execute(
        &mut reopened,
        &request(
            "worker_job.get",
            11,
            json!({
                "task_id":delivery["execution_task_id"],"user_id":11,
            }),
            None,
        ),
        2_210,
    )
    .unwrap();
    assert_eq!(worker["status"], "queued");
    let attempt_id = worker["payload"]["attemptId"].as_str().unwrap();
    let attempt = execute(
        &mut reopened,
        &request(
            "turn.attempt.get",
            11,
            json!({
                "attempt_id":attempt_id, "user_id":11,"include_execution_config":true,
            }),
            None,
        ),
        2_210,
    )
    .unwrap();
    assert_eq!(attempt["config"]["model"], "wait-model");
    assert_eq!(attempt["config"]["desktopEnabled"], true);
    assert!(attempt["config"]["toolSchemas"].is_null());
    assert_eq!(
        attempt["commandId"],
        delivery["wait"]["delivery"]["commandId"]
    );
    let turns = execute(
        &mut reopened,
        &request(
            "turn.sync.snapshot",
            11,
            json!({
                "conversation_id":"native-wait-conversation","user_id":11,
            }),
            None,
        ),
        2_210,
    )
    .unwrap();
    let inputs = turns["turns"].as_array().expect("conversation turns");
    let notices: Vec<_> = inputs
        .iter()
        .filter(|turn| turn["projection"]["_deviceWaitId"] == wait_id)
        .collect();
    assert_eq!(notices.len(), 1);
    assert!(
        notices[0]["projection"].get("initiator").is_none(),
        "top-level initiator must not leak into snapshot projection: {}",
        notices[0]["projection"]
    );
    assert_eq!(notices[0]["projection"]["origin"]["initiator"], "proactive");
}

#[test]
fn desktop_wait_wake_wal_fault_never_splits_dispatch_and_pointer_retirement() {
    use tofu_contracts::desktop_device_waits::{PENDING, WAITS};
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    let (wake, settle, _, _) = prepare_desktop_wait_wake(&mut baseline);
    execute(&mut baseline, &settle, 2_120).unwrap();
    baseline_vfs.arm_fault(None).unwrap();
    assert_eq!(
        execute(&mut baseline, &wake, 2_200).unwrap()["outcome"],
        "started"
    );
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    let mut rolled_back = false;
    for (index, operation) in trace.iter().enumerate() {
        if !matches!(
            operation,
            Operation::Write | Operation::SyncData | Operation::SyncAll
        ) {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        let (wake, settle, pointer, wait_id) = prepare_desktop_wait_wake(&mut database);
        execute(&mut database, &settle, 2_120).unwrap();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let result = execute(&mut database, &wake, 2_200);
        drop(database);
        vfs.crash().unwrap();
        vfs.arm_fault(None).unwrap();
        let mut recovered =
            AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
        let wait = execute(
            &mut recovered,
            &request(
                "record.get",
                11,
                json!({
                    "namespace":WAITS,"key":format!("11:{wait_id}"),
                }),
                None,
            ),
            2_210,
        )
        .unwrap();
        let index = execute(
            &mut recovered,
            &request(
                "record.get",
                11,
                json!({
                    "namespace":PENDING,"key":pointer,
                }),
                None,
            ),
            2_210,
        )
        .unwrap();
        let snapshot = execute(
            &mut recovered,
            &request(
                "turn.sync.snapshot",
                11,
                json!({
                    "conversation_id":"native-wait-conversation","user_id":11,
                }),
                None,
            ),
            2_210,
        )
        .unwrap();
        let turn_count = snapshot["turns"].as_array().unwrap().len();
        if wait["value"]["state"] == "delivered" {
            assert!(index.is_null());
            assert_eq!(turn_count, 4);
        } else {
            assert_eq!(wait["value"]["state"], "pending");
            assert_eq!(index["value"]["waitId"], wait_id);
            assert_eq!(turn_count, 2);
            assert!(result.is_err());
            rolled_back = true;
        }
    }
    assert!(
        rolled_back,
        "fault campaign must exercise rollback of wake delivery"
    );
}

#[test]
fn turn_cleanup_is_bounded_owner_scoped_receipted_and_reference_safe() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    // A superseded Attempt that is still its Turn's current attempt is
    // referenced and must survive every cleanup round.
    let seeded = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "cleanup-conversation",
                "user_id": 11,
                "command_id": "cleanup-seed",
                "actor": "assistant",
                "kind": "reply",
                "status": "superseded",
                "projection": {"content": "stale answer"},
                "settlement": {"outcome": "superseded", "cause": "regenerate", "resumeOptions": []},
                "turn_id": "cleanup-turn",
                "conversation_defaults": {"allowCreate": true, "title": "Cleanup"},
                "now": 1_000
            }),
            Some("cleanup-seed-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let superseded_attempt_id = seeded["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let cleanup_payload =
        |retention_ms: u64| json!({"user_id": 11, "retention_ms": retention_ms, "limit": 8});

    // The retention fence rejects candidates newer than the cutoff before
    // any deletion is considered.
    let retained = execute(
        &mut database,
        &request(
            "turn.cleanup",
            11,
            cleanup_payload(10_000),
            Some("cleanup-retained"),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(retained["deletedAttempts"], 0);
    assert_eq!(retained["moreCandidates"], false);
    // An aged-out candidate is still fenced while a live Turn references
    // it as its current attempt.
    let referenced = execute(
        &mut database,
        &request(
            "turn.cleanup",
            11,
            cleanup_payload(0),
            Some("cleanup-referenced"),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(referenced["deletedAttempts"], 0);
    assert_eq!(referenced["skippedAttempts"], 1);

    // Regeneration installs a fresh current Attempt; the superseded one
    // is no longer referenced and becomes eligible.
    let regenerated = execute(
        &mut database,
        &request(
            "turn.attempt.create",
            11,
            json!({
                "conversation_id": "cleanup-conversation",
                "turn_id": "cleanup-turn",
                "user_id": 11,
                "command_id": "cleanup-regenerate",
                "operation": "regenerate",
                "target_actor": "assistant",
                "target_kind": "reply",
                "expected_projection_revision": 1,
                "config": {"model": "cleanup-model"}
            }),
            Some("cleanup-regenerate-receipt"),
        ),
        3_000,
    )
    .unwrap();
    let current_attempt_id = regenerated["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(current_attempt_id, superseded_attempt_id);

    let cleanup_request = request(
        "turn.cleanup",
        11,
        cleanup_payload(0),
        Some("cleanup-round-1"),
    );
    let cleaned = execute(&mut database, &cleanup_request, 4_000).unwrap();
    assert_eq!(cleaned["deletedAttempts"], 1);
    assert_eq!(cleaned["deletedAttemptIds"], json!([superseded_attempt_id]));
    assert_eq!(cleaned["skippedAttempts"], 0);
    assert_eq!(cleaned["moreCandidates"], false);
    assert_eq!(cleaned["backend"], "tofu-db");
    // The stored receipt makes the lost-ACK replay exact instead of
    // re-executing the bounded deletion.
    assert_eq!(
        execute(&mut database, &cleanup_request, 9_000).unwrap(),
        cleaned
    );
    let drained = execute(
        &mut database,
        &request(
            "turn.cleanup",
            11,
            cleanup_payload(0),
            Some("cleanup-round-2"),
        ),
        5_000,
    )
    .unwrap();
    assert_eq!(drained["deletedAttempts"], 0);
    assert_eq!(drained["scannedIndexEntries"], 0);

    // The Turn and its live Attempt are untouched; the deleted Attempt is
    // gone while its tenant-global identity claim stays fenced.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.attempt.get",
                11,
                json!({"attempt_id": superseded_attempt_id, "user_id": 11}),
                None,
            ),
            5_001,
        )
        .unwrap(),
        Value::Null,
    );
    let turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "cleanup-conversation",
                "turn_id": "cleanup-turn",
                "user_id": 11
            }),
            None,
        ),
        5_002,
    )
    .unwrap();
    assert_eq!(turn["currentAttemptId"], json!(current_attempt_id));
    assert_eq!(turn["status"], "pending");

    // Owner scoping and payload bounds fail before any deletion.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.cleanup",
                11,
                json!({"user_id": 12, "retention_ms": 0}),
                Some("cleanup-foreign-payload"),
            ),
            6_000,
        )
        .unwrap_err(),
        SemanticExecutionError::AuthorityScopeMismatch,
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.cleanup",
                11,
                json!({"user_id": 11, "limit": 5000}),
                Some("cleanup-too-wide"),
            ),
            6_000,
        )
        .unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence("turn.cleanup: invalid payload".to_owned()),
    );
    let foreign = execute(
        &mut database,
        &request(
            "turn.cleanup",
            12,
            json!({"user_id": 12, "retention_ms": 0}),
            Some("cleanup-other-owner"),
        ),
        6_001,
    )
    .unwrap();
    assert_eq!(foreign["deletedAttempts"], 0);
    assert_eq!(foreign["scannedIndexEntries"], 0);
}

fn seeded_cleanup_scenario(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, String, String, Request) {
    let mut database = simulated_database(vfs);
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "cleanup-fault-conversation",
                "user_id": 11,
                "command_id": "cleanup-fault-pair",
                "input_projection": {"content": "question"},
                "conversation_defaults": {"allowCreate": true},
                "now": 1_000
            }),
            Some("cleanup-fault-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let superseded_attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let turn_id = pair["turn"]["turnId"].as_str().unwrap().to_owned();
    let settled = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": superseded_attempt_id,
                "user_id": 11,
                "terminal": true,
                "status": "superseded",
                "settlement": {"outcome": "superseded", "cause": "regenerate", "resumeOptions": []},
                "now": 2_000
            }),
            Some("cleanup-fault-settle"),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(settled["applied"], true);
    let regenerated = execute(
        &mut database,
        &request(
            "turn.attempt.create",
            11,
            json!({
                "conversation_id": "cleanup-fault-conversation",
                "turn_id": turn_id,
                "user_id": 11,
                "command_id": "cleanup-fault-regenerate",
                "operation": "regenerate",
                "target_actor": "assistant",
                "target_kind": "reply",
                "expected_projection_revision": 2,
                "config": {"model": "cleanup-fault-model"}
            }),
            Some("cleanup-fault-regenerate-receipt"),
        ),
        3_000,
    )
    .unwrap();
    let current_attempt_id = regenerated["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    // The terminal settlement's replay envelope fences the superseded
    // Attempt through an exact sync reference; only expiring that replay
    // data releases the fence and makes cleanup eligible.
    let pruned = execute(
        &mut database,
        &request(
            "turn.sync.prune",
            11,
            json!({"user_id": 11, "created_before_ms": 4_000, "max_rows": 512}),
            Some("cleanup-fault-sync-prune"),
        ),
        3_500,
    )
    .unwrap();
    assert!(pruned["deletedRows"].as_u64().unwrap() >= 1);
    let command = request(
        "turn.cleanup",
        11,
        json!({"user_id": 11, "retention_ms": 0, "limit": 8}),
        Some("cleanup-fault-round"),
    );
    (database, superseded_attempt_id, current_attempt_id, command)
}

fn assert_turn_cleanup_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
    superseded_attempt_id: &str,
    current_attempt_id: &str,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    // Whether the faulted commit landed or not, replay converges to one
    // complete cleanup: either the stored receipt or one re-execution.
    let replayed = execute(&mut recovered, command, 4_000).unwrap();
    assert_eq!(replayed["deletedAttempts"], 1);
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "turn.attempt.get",
                11,
                json!({"attempt_id": superseded_attempt_id, "user_id": 11}),
                None,
            ),
            4_001,
        )
        .unwrap(),
        Value::Null,
    );
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "turn.attempt.get",
                11,
                json!({"attempt_id": current_attempt_id, "user_id": 11}),
                None,
            ),
            4_002,
        )
        .unwrap()["attemptId"],
        json!(current_attempt_id),
    );
    let drained = execute(
        &mut recovered,
        &request(
            "turn.cleanup",
            11,
            json!({"user_id": 11, "retention_ms": 0, "limit": 8}),
            Some("cleanup-fault-drain"),
        ),
        4_003,
    )
    .unwrap();
    assert_eq!(drained["deletedAttempts"], 0);
}

#[test]
fn every_turn_cleanup_commit_fault_recovers_attempt_and_turn_atomically() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, _, _, command) = seeded_cleanup_scenario(baseline_vfs.clone());
    execute(&mut baseline, &command, 4_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, superseded_attempt_id, current_attempt_id, command) =
            seeded_cleanup_scenario(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_turn_cleanup_replay_converges(
            vfs,
            &command,
            &superseded_attempt_id,
            &current_attempt_id,
        );
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, superseded_attempt_id, current_attempt_id, command) =
            seeded_cleanup_scenario(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_turn_cleanup_replay_converges(
            vfs,
            &command,
            &superseded_attempt_id,
            &current_attempt_id,
        );
    }
}

#[test]
fn turn_search_backfill_rejects_owner_scoped_payloads_without_authority_io() {
    // A global rebuild must never be disguised as, or narrowed into, an
    // authenticated-owner rebuild: any payload identity fails closed
    // before touching storage.
    let vfs = std::sync::Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(std::path::Path::new("/data")).unwrap();
    vfs.sync_directory(std::path::Path::new("/")).unwrap();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap();
    vfs.arm_fault(None).unwrap();
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.search.backfill",
                11,
                json!({"user_id": 13, "cursor": "", "max_rows": 8}),
                Some("backfill-foreign-owner"),
            ),
            1_000,
        ),
        Err(SemanticExecutionError::AuthorityScopeMismatch),
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.search.backfill",
                11,
                json!({"tenant_id": 8}),
                Some("backfill-foreign-tenant"),
            ),
            1_000,
        ),
        Err(SemanticExecutionError::AuthorityScopeMismatch),
    );
    for payload in [
        json!({"user_id": 11}),
        json!({"tenant_id": 7}),
        json!({"cursor": "x".repeat(1025)}),
        json!({"max_rows": 0}),
        json!({"max_rows": 65}),
        json!({"max_bytes": 0}),
    ] {
        assert_eq!(
            execute(
                &mut database,
                &request(
                    "turn.search.backfill",
                    11,
                    payload,
                    Some("backfill-invalid")
                ),
                1_000,
            ),
            Err(SemanticExecutionError::InvalidPayloadFence(
                "turn.search.backfill: invalid payload".to_owned()
            )),
        );
    }
    assert!(
        vfs.trace().unwrap().is_empty(),
        "rejected backfill payloads performed authority IO"
    );
}
