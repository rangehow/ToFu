use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn project_consultation_birth_and_paid_entry_are_atomic_and_replay_safe() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let run = |operation: &str, command: &str, payload: Value| {
        let spec = &registry()[operation];
        let payload_digest = hex::encode(Sha256::digest(payload.to_string()));
        let payload = payload.as_object().unwrap();
        backend
            .command(
                operation,
                &payload_digest,
                Some(command),
                &|session| {
                    let value = (spec.handler)(session, payload)?;
                    if let Some(after) = spec.after {
                        after(session, operation, payload, value)
                    } else {
                        Ok(value)
                    }
                },
                deadline(),
                spec.receipt_required,
                spec.transaction_timeout_s,
            )
            .map(|value| if value["_storageCommitContract"].is_string() { value["value"].clone() } else { value })
    };
    let sql = |statement| {
        backend
            .command(
                "test.setup",
                "",
                None,
                &|session| {
                    session.execute(statement, &[])?;
                    Ok(Value::Null)
                },
                deadline(),
                false,
                None,
            )
            .unwrap()
    };
    let project = "/project";
    for (id, command) in [("lead", "make-lead"), ("worker", "make-worker")] {
        run(
            "conversation.create",
            command,
            json!({
                "conv_id":id,"user_id":11,"settings":{"projectPath":project}
            }),
        )
        .unwrap();
    }
    let source = run(
        "turn.append_settled",
        "human-source",
        json!({
            "conversation_id":"lead","user_id":11,"command_id":"human-source",
            "actor":"human","kind":"input","projection":{"content":"human"},
            "turn_id":"source"
        }),
    )
    .unwrap();
    let key = format!("11:{:x}", Sha256::digest(project.as_bytes()));
    run("record.put", "project-binding", json!({
        "namespace":"project.coordination.binding.v1","key":key,
        "expected_version":0,"value":{"projectPath":project,"conversationId":"lead","revision":8,"availability":"available"}
    })).unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    let storage_id = hex::encode(Sha256::digest(b"assignment"));
    let legacy = json!({
        "binding":{"owner":11,"projectPath":project},
        "assignments":[{
            "id":"assignment","execution":null,"originalMetadata":"retained",
            "grant":{"owner":11,"tenant":null,"createdAt":now - 1.0,"revoked":false,"revision":2,"bindingRevision":8},
            "request":{
                "projectPath":project,"coordinatorId":"lead","recipientId":"worker",
                "authorizationSource":{"conversationId":"lead","turnId":"source","projectionRevision":source["turn"]["projectionRevision"]},
                "brief":"Compare both choices","model":"frozen-model",
                "budget":{"deadline":now + 60.0,"maxTokens":800,"maxModelRequests":1}
            }
        }]
    });
    run(
        "record.put",
        "legacy-project-grant",
        json!({
            "namespace":"project.dispatch.v1","key":key,"expected_version":0,"value":legacy,
        }),
    )
    .unwrap();
    let cutover = |command| {
        run(
            "project.dispatch.commit",
            command,
            json!({
                "user_id":11,"project_path":project,"legacy_cutover":true,
            }),
        )
    };
    let read_source = || {
        let operation = &registry()["record.get"];
        let request = json!({"namespace":"project.dispatch.v1","key":key});
        backend.query(|session| (operation.handler)(session, request.as_object().unwrap()), deadline()).unwrap()
    };
    assert_eq!(cutover("legacy-freeze").unwrap(), json!({"ready":false}));
    assert_eq!(cutover("legacy-copy").unwrap(), json!({"ready":false}));
    sql("CREATE TRIGGER fail_legacy_publish BEFORE UPDATE ON storage_records
         WHEN new.namespace = 'project.dispatch.heads.v2'
         BEGIN SELECT RAISE(ABORT, 'injected publish failure'); END");
    let failed_publish = cutover("legacy-publish").unwrap_err();
    assert_eq!(failed_publish.code, "database_integrity", "{failed_publish:?}");
    assert_eq!(read_source()["version"], 2);
    assert_eq!(read_source()["value"]["original"], legacy);
    sql("DROP TRIGGER fail_legacy_publish");
    assert_eq!(cutover("legacy-publish").unwrap(), json!({"ready":true}));
    assert_eq!(cutover("legacy-publish").unwrap(), json!({"ready":true}));
    assert_eq!(read_source()["version"], 3);
    assert_eq!(read_source()["value"]["original"], Value::Null);
    let read_grant = || {
        let operation = &registry()["project.dispatch.get"];
        backend
            .query(
                |session| {
                    (operation.handler)(
                        session,
                        json!({
                            "user_id":11,"project_path":project,"collection":"assignments","id":storage_id
                        })
                        .as_object()
                        .unwrap(),
                    )
                },
                deadline(),
            )
            .map(|mut envelope| {
                envelope["document"] = envelope["value"].take();
                envelope["value"] = envelope["document"]["record"].clone();
                envelope
            })
            .unwrap()
    };
    let count_turns = || {
        backend
            .query(
                |session| {
                    let row = session
                        .fetch_one(
                            "SELECT COUNT(*) AS count FROM storage_conversation_turns WHERE conversation_id='worker'",
                            &[],
                        )?
                        .unwrap();
                    Ok(json!(row.int("count")?))
                },
                deadline(),
            )
            .unwrap()
    };
    let birth = json!({
        "user_id":11,"conversation_id":"worker","dispatch_mode":"project_dispatch_birth_v1",
        "command_id":"project-dispatch:assignment","expected_conversation_revision":0,
        "project_birth":{"project_path":project,"assignment_id":"assignment","assignment_version":1,"tenant":null}
    });
    sql("CREATE TRIGGER fail_birth_receipt BEFORE INSERT ON storage_records WHEN NEW.record_key LIKE '%:birth_receipts:%' BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END");
    assert!(run("turn.create_pair", "atomic-birth", birth.clone()).is_err());
    assert_eq!(count_turns(), 0);
    assert!(read_grant()["value"]["execution"].is_null());
    sql("DROP TRIGGER fail_birth_receipt");
    let created = run("turn.create_pair", "atomic-birth", birth.clone()).unwrap();
    assert_eq!(created["projectExecution"]["attemptId"], created["attempt"]["attemptId"]);
    assert_eq!(created["submittedTurn"]["actor"], "virtual_user");
    assert_eq!(created["_needsStart"], false);
    assert_eq!(read_grant()["value"]["execution"], created["projectExecution"]);
    assert_eq!(count_turns(), 2);
    let replay = run("turn.create_pair", "atomic-birth", birth).unwrap();
    assert_eq!(replay["projectExecution"], created["projectExecution"]);
    assert_eq!(count_turns(), 2);

    let query = |operation: &str, payload: Value| {
        backend
            .query(|session| (registry()[operation].handler)(session, payload.as_object().unwrap()), deadline())
            .unwrap()
    };
    let attempt_id = created["projectExecution"]["attemptId"].as_str().unwrap();
    let task = format!("conversation-attempt:{attempt_id}");
    let read_attempt = || {
        query(
            "turn.attempt.get",
            json!({
                "user_id":11,"attempt_id":attempt_id,"include_execution_config":true,
            }),
        )
    };
    assert_eq!(query("system.schema_version", json!({}))["projectConsultationDispatch"], 1);
    let read_job = || query("worker_job.get", json!({"user_id":11,"task_id":task}));
    assert!(read_attempt()["config"]["_projectConsultationV1"].is_string());
    let mut queue = json!({
        "user_id":11,"attempt_id":attempt_id,"project_assignment":"different",
        "principal":{"kind":"user","subject_id":"11","owner_user_id":11,"tenant_id":null,"scopes":[]},
    });
    assert!(run("turn.attempt.dispatch_worker", "foreign-queue", queue.clone()).is_err());
    assert!(read_job().is_null());
    queue["project_assignment"] = json!("assignment");
    let queued = run("turn.attempt.dispatch_worker", "queue", queue.clone()).unwrap();
    assert_eq!(queued["attempt"]["taskId"], task);
    assert_eq!(run("turn.attempt.dispatch_worker", "queue-retry", queue).unwrap()["job"]["taskId"], task);
    let wall_now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let job = run(
        "worker_job.claim_next",
        "claim",
        json!({
            "worker_id":"consultation-worker","task_kinds":["conversation-attempt"],
            "now_ms":wall_now_ms,"lease_ms":60_000,
        }),
    )
    .unwrap();
    assert_eq!(job["taskId"], task);
    let mut start = json!({"user_id":11,"task_id":task,"attempt_id":attempt_id});
    assert!(run("turn.attempt.start", "unfenced-entry", start.clone()).is_err());
    start["worker_claim"] = json!({"worker_id":"consultation-worker","fencing_token":job["fencingToken"]});
    let unsupported = run("turn.attempt.start", "old-worker-entry", start.clone()).unwrap_err();
    assert!(format!("{unsupported:?}").contains("cannot settle a segmented project grant"));
    assert_eq!(read_attempt()["status"], "pending");
    assert!(read_grant()["value"]["modelAttempts"].is_null());
    start[tofu_contracts::project_dispatch::SEGMENTED_GRANTS_WORKER] = json!(true);
    let stop_key = format!("11:{:x}", Sha256::digest(b"lead"));
    run(
        "record.put",
        "stop-coordinator",
        json!({
            "namespace":"project.dispatch.stop.v1","key":stop_key,"expected_version":0,
            "value":{"owner":11,"conversationId":"lead","occurredAt":wall_now_ms as f64 / 1000.0},
        }),
    )
    .unwrap();
    assert!(run("turn.attempt.start", "stopped-entry", start.clone()).is_err());
    assert_eq!(read_attempt()["status"], "pending");
    assert!(read_grant()["value"]["modelAttempts"].is_null());
    run(
        "record.delete",
        "remove-stop-fixture",
        json!({
            "namespace":"project.dispatch.stop.v1","key":stop_key,"expected_version":1,
        }),
    )
    .unwrap();
    // Storage must roll back the money intent when the subsequent Attempt
    // transition fails in the same transaction.
    sql("CREATE TRIGGER fail_paid_entry BEFORE UPDATE ON storage_generation_attempts WHEN NEW.status='running' BEGIN SELECT RAISE(ABORT, 'injected paid entry failure'); END");
    assert!(run("turn.attempt.start", "atomic-entry", start.clone()).is_err());
    assert_eq!(read_attempt()["status"], "pending");
    assert!(read_grant()["value"]["modelAttempts"].is_null());
    sql("DROP TRIGGER fail_paid_entry");

    let entered = run("turn.attempt.start", "atomic-entry", start.clone()).unwrap();
    let occurrence = &entered["projectModelReservation"]["event"];
    assert_eq!(entered["status"], "running");
    assert_eq!(entered["projectModelReservation"]["brief"], "Compare both choices");
    assert_eq!(occurrence["phase"], "dispatch_intent");
    assert_eq!(occurrence["reserved_tokens"], 800);
    assert_eq!(occurrence["attempt_ordinal"], 1);
    let stored = read_grant();
    assert_eq!(stored["value"]["modelAttempts"], json!([occurrence]));
    let second_start = run("turn.attempt.start", "duplicate-entry", start).unwrap();
    assert!(second_start["projectModelReservation"].is_null());
    assert_eq!(read_grant()["value"]["modelAttempts"], json!([occurrence]));

    let mut settled = stored["value"].clone();
    settled["modelAttempts"][0]["phase"] = json!("settled");
    settled["modelAttempts"][0]["usage_complete"] = json!(true);
    settled["modelAttempts"][0]["reported_tokens"] = json!(16);
    settled["modelAttempts"][0]["account_observed_tokens"] = json!(16);
    let mut document = stored["document"].clone();
    document["record"] = settled.clone();
    let patch = json!({
        "user_id":11,"project_path":project,
        "changes":[{"collection":"assignments","id":storage_id,
            "expected_version":stored["version"],"value":document}],
    });
    sql("CREATE TRIGGER fail_paid_settlement BEFORE UPDATE ON storage_records WHEN NEW.record_key LIKE '%:assignments:%' BEGIN SELECT RAISE(ABORT, 'injected settlement failure'); END");
    assert!(run("project.dispatch.commit", "settle-usage", patch.clone()).is_err());
    assert_eq!(read_grant()["value"]["modelAttempts"], json!([occurrence]));
    sql("DROP TRIGGER fail_paid_settlement");
    let result = run("project.dispatch.commit", "settle-usage", patch.clone()).unwrap();
    assert_eq!(run("project.dispatch.commit", "settle-usage", patch).unwrap(), result);
    assert_eq!(read_grant()["value"]["modelAttempts"], settled["modelAttempts"]);
    assert_eq!(read_grant()["value"]["originalMetadata"], "retained");
    assert_eq!(count_turns(), 2);
    backend.close();
}
