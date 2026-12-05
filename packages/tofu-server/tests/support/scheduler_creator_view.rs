//! Public scheduled-task attribution through the selected owner authority.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_project::dispatch_repo_ext::{seg_build_changes, seg_key};

#[test]
fn sqlite_scheduler_projects_live_creator_attribution() {
    let root = scratch("sqlite-scheduler-creator-view");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |op, payload, id| sql.seed(op, payload, id),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_scheduler_projects_live_creator_attribution() {
    let root = scratch("tofudb-scheduler-creator-view");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    let fixture = root.join("creator-view-connection.json");
    std::fs::write(&fixture, connection.to_string()).unwrap();
    let storage = tofu_front_host::storage_auth::open_storage_client(&fixture, 1).unwrap();
    verify(root, connection, |op, payload, id| {
        storage
            .command(op, payload.as_object(), Some(id), None)
            .unwrap()
    });
}

fn verify(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str) -> Value) {
    let project = root.join("project").to_string_lossy().into_owned();
    let now = "2026-12-05T00:00:00Z";
    let legacy_project = root.join("legacy-project").to_string_lossy().into_owned();
    let different_project = root
        .join("different-project")
        .to_string_lossy()
        .into_owned();
    let assignment = |revoked, review| {
        json!({
            "id":"assignment",
            "request":{"projectPath":project,"coordinatorId":"lead","recipientId":"worker",
                "delegation":{"attemptId":"request-attempt"},"profile":{"mode":"project"}},
            "grant":{"revoked":revoked},"review":review,
        })
    };
    let commit = |revision, record: Value, command| {
        seed(
            "project.dispatch.commit",
            json!({
                "user_id":1,"project_path":project,"expected_revision":revision,
                "head":{"format":"tofu.project-dispatch-cutover/v2","phase":"ready","nextSequence":1,
                    "counts":{"assignments":1,"batches":0,"coordinatorSettlements":0,"requestBudgets":0,"scopeChanges":0}},
                "changes":seg_build_changes("assignments", &record, 0, revision, revision == 0, &Value::Null),
            }),
            command,
        )
    };
    commit(0, assignment(false, Value::Null), "assignment-created");
    let mut legacy = assignment(false, json!({"decision":"reject"}));
    legacy["request"]["projectPath"] = json!(legacy_project);
    seed(
        "record.put",
        json!({
            "namespace":"project.dispatch.v1","user_id":1,
            "key":format!("1:{}",seg_key(&legacy_project)),"expected_version":0,
            "value":{"projectPath":legacy_project,"assignments":[legacy]},
        }),
        "legacy-dispatch",
    );
    for conv in ["lead", "replacement-lead"] {
        seed(
            "conversation.create",
            json!({"conv_id":conv,"user_id":1,"settings":{"projectPath":project}}),
            conv,
        );
    }
    let bind = |revision, conversation, command| {
        seed(
            "record.put",
            json!({
                "namespace":"project.coordination.binding.v1",
                "user_id":1,"key":format!("1:{}",seg_key(&project)),"expected_version":revision,
                "value":{"user_id":1,"projectPath":project,"conversationId":conversation},
            }),
            command,
        )
    };
    bind(0, "lead", "initial-binding");
    let creator = |role, conversation, assignment_id| {
        json!({
            "version":1,"scope":"project","projectPath":project,"coordinatorId":"lead",
            "reason":"Review the plan","creator":{"role":role,"conversationId":conversation,
            "assignmentId":assignment_id,"turnId":"turn","attemptId":"attempt","requestAttemptId":"request-attempt"},
        })
    };
    let mut legacy_grant = creator("worker", "worker", json!("assignment"));
    legacy_grant["projectPath"] = json!(legacy_project);
    let mut other_grant = creator("worker", "worker", json!("assignment"));
    other_grant["projectPath"] = json!(different_project);
    for (id, config) in [
        ("legacy-worker", json!({"creatorGrant":legacy_grant})),
        ("different-project", json!({"creatorGrant":other_grant})),
        ("regular", json!({})),
        (
            "project-worker",
            json!({"creatorGrant":creator("worker", "worker", json!("assignment"))}),
        ),
        (
            "project-lead",
            json!({"creatorGrant":creator("coordinator", "lead", Value::Null)}),
        ),
        (
            "missing-evidence",
            json!({"creatorGrant":creator("worker", "worker", json!("missing"))}),
        ),
    ] {
        seed(
            "scheduler.task.create",
            json!({
                "task_id":id,"user_id":1,"name":id,"schedule":"0 9 * * *","task_type":"prompt",
                "command":"Review the plan","enabled":true,"tools_config":config,
                "created_at":now,"updated_at":now,
            }),
            id,
        );
    }

    let server = start_server_at_connection(root, connection, |_, _| {});
    let task = |id| {
        let path = format!("/api/v4/scheduler/tasks/{id}");
        json_response(&request(server.address, "GET", &path), 200)["data"]["task"].clone()
    };
    let listing = || {
        json_response(
            &request(server.address, "GET", "/api/v4/scheduler/tasks"),
            200,
        )["data"]["tasks"]
            .as_array()
            .unwrap()
            .clone()
    };
    let rows = listing();
    assert_eq!(rows.len(), 6);
    assert_eq!(
        task("legacy-worker")["creator_state"],
        json!({"state":"ended","reason":"reviewed_reject"})
    );
    assert_eq!(
        task("different-project")["creator_state"]["state"],
        "unknown"
    );
    let regular = task("regular");
    assert!(regular.get("created_by").is_none());
    assert!(regular.get("purpose").is_none());
    assert!(regular.get("creator_state").is_none());

    let worker = task("project-worker");
    let attribution = json!({
        "role":"worker","conversationId":"worker","turnId":"turn","attemptId":"attempt",
        "assignmentId":"assignment","requestAttemptId":"request-attempt","projectPath":project,
        "leadConversationId":"lead",
    });
    assert_eq!(worker["created_by"], attribution);
    assert_eq!(worker["purpose"], "Review the plan");
    assert_eq!(worker["creator_state"], json!({"state":"active"}));
    assert_eq!(
        task("project-lead")["creator_state"],
        json!({"state":"active"})
    );
    assert_eq!(
        task("missing-evidence")["creator_state"]["state"],
        "unknown"
    );
    let listed_worker = rows
        .iter()
        .find(|row| row["id"] == "project-worker")
        .unwrap();
    assert_eq!(listed_worker["created_by"], attribution);
    assert_eq!(listed_worker["creator_state"], worker["creator_state"]);

    commit(
        1,
        assignment(false, json!({"decision":"accept"})),
        "assignment-reviewed",
    );
    assert_eq!(
        task("project-worker")["creator_state"],
        json!({"state":"ended","reason":"reviewed_accept"})
    );
    commit(
        2,
        assignment(true, json!({"decision":"accept"})),
        "assignment-revoked",
    );
    bind(1, "replacement-lead", "replaced-binding");
    let rows = listing();
    let state = |id| &rows.iter().find(|row| row["id"] == id).unwrap()["creator_state"];
    assert_eq!(
        state("project-worker"),
        &json!({"state":"ended","reason":"grant_revoked"})
    );
    assert_eq!(
        state("project-lead"),
        &json!({"state":"ended","reason":"binding_changed"})
    );
}
