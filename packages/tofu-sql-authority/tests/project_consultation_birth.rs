use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn project_consultation_birth_rolls_back_turn_if_the_receipt_cannot_commit() {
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
    run("project.dispatch.commit", "project-grant", json!({
        "user_id":11,"project_path":project,"head":{},"expected_revision":0,
        "changes":[{"collection":"assignments","id":"assignment","expected_version":0,"value":{
            "id":"assignment","execution":null,
            "grant":{"owner":11,"tenant":null,"createdAt":now - 1.0,"revoked":false,"revision":2,"bindingRevision":8},
            "request":{
                "projectPath":project,"coordinatorId":"lead","recipientId":"worker",
                "authorizationSource":{"conversationId":"lead","turnId":"source","projectionRevision":source["turn"]["projectionRevision"]},
                "brief":"Compare both choices","model":"frozen-model",
                "budget":{"deadline":now + 60.0,"maxTokens":800,"maxModelRequests":1}
            }
        }}]
    })).unwrap();
    let read_grant = || {
        let operation = &registry()["project.dispatch.get"];
        backend
            .query(
                |session| {
                    (operation.handler)(
                        session,
                        json!({
                            "user_id":11,"project_path":project,"collection":"assignments","id":"assignment"
                        })
                        .as_object()
                        .unwrap(),
                    )
                },
                deadline(),
            )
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
    backend.close();
}
