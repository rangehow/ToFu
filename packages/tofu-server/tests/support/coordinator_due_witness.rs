//! Exercise the deadline evidence on the ordinary project dispatch CAS in both stores.
#![cfg(target_os = "linux")]

use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect, connect_authority};
use super::*;
use tofu_project::dispatch_repo_ext::{seg_build_changes, seg_key};

#[test]
fn sqlite_project_dispatch_fences_the_exact_due_commitment() {
    verify(true);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_project_dispatch_fences_the_exact_due_commitment() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("coordinator-due-witness");
    let sql = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let client = if let Some(sql) = &sql {
        connect_authority(
            &root,
            &json!({"host":"127.0.0.1","port":sql.authority.port,
            "token":TOKEN,"backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        )
    } else {
        connect(&root, native.as_ref().unwrap()).1
    };
    let seed = |op: &str, body: Value, command: &str| {
        if let Some(sql) = &sql {
            sql.seed(op, body, command)
        } else {
            client
                .command(op, body.as_object(), Some(command), None)
                .unwrap()
        }
    };
    let path = root.join("project");
    let project = path.to_str().unwrap();
    let scope =
        json!({"owner":1,"projectPath":project,"coordinatorId":"due-lead","bindingRevision":1});
    seed(
        "conversation.create",
        json!({"user_id":1,"conv_id":"due-lead",
        "settings":{"projectPath":project}}),
        "due-witness-lead",
    );
    seed(
        "record.put",
        json!({"namespace":"project.coordination.binding.v1","user_id":1,
        "key":format!("1:{}",seg_key(project)), "expected_version":0,
        "value":{"user_id":1,"projectPath":project,"conversationId":"due-lead"}}),
        "due-witness-binding",
    );
    let due = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        * 1000
        - 120_000;
    let board_identity = json!({"namespace":"project.coordinator.progress.v1","user_id":1,
        "key":format!("1:{}",seg_key(&json!(project).to_string()))});
    let record_board = |version, due_at, status| {
        let mut board = board_identity.clone();
        board["expected_version"] = json!(version);
        board["value"] = json!({"scope":scope,"board":{"summary":"A retained promise",
            "revision":version + 1, "updatedAt":due_at,"tasks":[{
                "title":"Deliver prototype","status":status,
                "due":tofu_contracts::utc::format_utc_iso8601((due_at / 1000) as i64),
            }]},
            "commitments":[{"title":"Deliver prototype","dueAt":due_at,"state":"open"}]});
        seed("record.put", board, &format!("due-witness-board-{version}"))
    };
    record_board(0, due, "in_progress");
    let origin = json!({"turnId":"source-turn","attemptId":"source-attempt","taskId":"source-task",
        "policy":{"requestBudgetId":"source-account","continuation":{"tools":[],"model":"fixture-voice"}}});
    let grant = json!({"owner":1,"tenant":null,"bindingRevision":1,"revision":1,
        "revoked":false,"subject":"fixture-owner"});
    let source = json!({"id":"initial-worker","grant":grant,"execution":null,"review":null,
        "request":{"projectPath":project,"coordinatorId":"due-lead","recipientId":"due-worker",
            "profile":{"mode":"project"},"delegation":origin,
            "authorizationSource":{"conversationId":"due-lead","turnId":"source-turn","revision":1}}});
    let head = |count| {
        json!({"format":"tofu.project-dispatch-cutover/v2","phase":"ready",
        "nextSequence":count,"counts":{"assignments":count,"batches":0,"coordinatorSettlements":0,
            "requestBudgets":0,"scopeChanges":0}})
    };
    let source_changes = seg_build_changes("assignments", &source, 0, 0, true, &Value::Null);
    seed(
        "project.dispatch.commit",
        json!({"user_id":1,"project_path":project,
        "expected_revision":0,"head":head(1),"changes":source_changes}),
        "due-witness-source",
    );

    // The planner observed version 1. The original promise was since re-dated.
    record_board(1, due + 60_000, "in_progress");
    let write = |board_version, due_at| {
        let commitments = json!([{"title":"Deliver prototype","dueAt":due_at}]);
        let wake = json!({"id":"due-recovery","grant":grant,"execution":null,"review":null,
            "request":{"projectPath":project,"coordinatorId":"due-lead","recipientId":"due-lead",
                "profile":{"mode":"coordinator"},"delegation":origin,
                "authorizationSource":source["request"]["authorizationSource"],
                "coordinatorWake":{"reason":"commitment_due","previousAttemptId":"source-attempt",
                    "frontier":"worker-frontier","progress":"worker-progress","commitments":commitments}}});
        let changes = seg_build_changes("assignments", &wake, 1, 0, true, &Value::Null);
        json!({"user_id":1,"project_path":project,"expected_revision":1,"head":head(2),"changes":changes,
            "coordination_binding_version":1,
            "coordination_due_witness":{"scope":scope,"board_version":board_version,
                "source_assignment_id":"initial-worker","source_grant_revision":1,
                "source_attempt_id":"source-attempt","commitments":commitments}})
    };
    let read = |collection, id: &str| {
        let input = json!({"user_id":1,"project_path":project,"collection":collection,"id":id});
        client
            .query("project.dispatch.get", input.as_object(), None, None)
            .unwrap()
    };
    let apply = |request: &Value, id| {
        client.command(
            "project.dispatch.commit",
            request.as_object(),
            Some(id),
            None,
        )
    };
    let initial = read("head", "root");
    let stale = apply(&write(1, due), "due-witness-stale");
    assert!(
        stale.is_err(),
        "stale due commitment advanced the project CAS: {stale:?}"
    );
    assert_eq!(stale.unwrap_err().code, "database_conflict");
    assert_eq!(client.health(None)["ownerScopedCoordinatorDueWitness"], 1);
    assert_eq!(read("head", "root"), initial);
    assert!(read("assignments", &seg_key("due-recovery")).is_null());
    assert_eq!(
        apply(&write(2, due), "due-witness-wrong-time")
            .unwrap_err()
            .code,
        "database_conflict"
    );
    let current = write(2, due + 60_000);
    let mut wrong_grant = current.clone();
    wrong_grant["coordination_due_witness"]["source_grant_revision"] = json!(2);
    assert_eq!(
        apply(&wrong_grant, "due-witness-wrong-source-grant")
            .unwrap_err()
            .code,
        "database_conflict"
    );
    let source_id = seg_key("initial-worker");
    let source_before = read("assignments", &source_id);
    let mut changed_source = source_before["value"].clone();
    changed_source["record"]["grant"]["revoked"] = json!(true);
    let mut mixed = current.clone();
    mixed["changes"].as_array_mut().unwrap().push(json!({
        "collection":"assignments", "id":source_id, "expected_version":source_before["version"],
        "value":changed_source,
    }));
    assert!(apply(&mixed, "due-witness-change-witnessed-source").is_err());
    assert_eq!(read("assignments", &source_id), source_before);
    let receipt = apply(&current, "due-witness-current").unwrap();
    assert_eq!(receipt["version"], 2);
    assert_eq!(apply(&current, "due-witness-current").unwrap(), receipt);
    let saved = read("assignments", &seg_key("due-recovery"));
    assert_eq!(saved["value"]["record"]["request"]["delegation"], origin);
    assert!(saved["value"]["record"]["execution"].is_null());
}
