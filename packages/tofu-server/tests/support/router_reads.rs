//! Public Router projections over the SQLite and TofuDB authorities.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const INSTRUCTION: &str = "router.instruction.v1";
const APPLICATION: &str = "router.instruction.application.v1";
const PORTFOLIO: &str = "router.portfolio.opportunity.v1";
const BINDING: &str = "project.coordination.binding.v1";

#[test]
fn sqlite_router_projects_read_owned_bindings() {
    let root = scratch("sqlite-router-project-list");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let (project, key) = seed_project(&root, 1, |operation, payload, id| {
        sidecar.seed(operation, payload, id);
    });
    seed_project(&root, 2, |operation, payload, id| {
        sidecar.seed(operation, payload, id);
    });
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |_, _| {},
    );
    verify_projects(&server, &project, &key, |op, payload, id| {
        sidecar.seed(op, payload, id)
    });
}

#[test]
fn tofudb_router_projects_read_owned_bindings() {
    let root = scratch("tofudb-router-project-list");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database.clone()));
    let other = authority_with_owner(Some(database), 2);
    let client = |owner, port| {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            port,
            TOKEN.as_bytes(),
            owner,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    };
    let own_client = client(1, authority.port);
    let other_client = client(2, other.port);
    let seed = |client: &StorageV2Client, operation: &str, payload: Value, id: &str| {
        client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap()
    };
    let (project, key) = seed_project(&root, 1, |op, payload, id| {
        seed(&own_client, op, payload, id);
    });
    seed_project(&root, 2, |op, payload, id| {
        seed(&other_client, op, payload, id);
    });
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
        |_, _| {},
    );
    verify_projects(&server, &project, &key, |op, payload, id| {
        seed(&own_client, op, payload, id)
    });
}

fn seed_project(root: &Path, owner: u64, seed: impl Fn(&str, Value, &str)) -> (String, String) {
    let dir = root.join(format!("router-project-{owner}"));
    std::fs::create_dir(&dir).unwrap();
    let project = dir.to_str().unwrap().to_owned();
    let key = tofu_project::dispatch_repo_ext::seg_key(&project);
    let conversation = format!("project-router-conv-{owner}");
    seed(
        "conversation.create",
        json!({
            "conv_id":conversation,"user_id":owner,"created_at":1,"updated_at":1,
            "settings":{"projectPath":project},
        }),
        &format!("router-project-conversation-{owner}"),
    );
    seed(
        "record.put",
        json!({
            "namespace":BINDING,"user_id":owner,"key":format!("{owner}:{key}"),"expected_version":0,
            "value":{"user_id":owner,"projectPath":project,"conversationId":conversation},
        }),
        &format!("router-project-binding-{owner}"),
    );
    (project, key)
}

fn verify_projects(
    server: &RunningServer,
    project: &str,
    key: &str,
    seed: impl Fn(&str, Value, &str) -> Value,
) {
    let path = "/api/v4/router/projects";
    let body = json_response(&get(server.address, path), 200);
    let entries = body["data"]["projects"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{body}");
    let entry = &entries[0];
    assert_eq!(entry["projectPath"], project);
    assert_eq!(entry["coordinatorConversationId"], "project-router-conv-1");
    assert_eq!(entry["availability"], "available");
    assert_eq!(entry["bindingRevision"], 1);
    assert_eq!(
        entry["executionHealth"],
        json!({"state":"no_bound_attempt"})
    );
    assert_eq!(body["data"]["nextCursor"], Value::Null);
    let next = format!("{path}?cursor={key}");
    assert_eq!(
        json_response(&get(server.address, &next), 200)["data"]["projects"],
        json!([])
    );

    let pair = seed(
        "turn.create_pair",
        json!({
            "user_id":1,"conversation_id":"project-router-conv-1",
            "command_id":"router-health-pair","expected_conversation_revision":0,
            "input_projection":{"content":"private coordinator input"},
        }),
        "router-health-pair",
    );
    let turn = &pair["turn"]["turnId"];
    let attempt = &pair["attempt"]["attemptId"];
    let unbound = json_response(&get(server.address, path), 200);
    assert_eq!(
        unbound["data"]["projects"][0]["executionHealth"],
        json!({"state":"no_bound_attempt"})
    );
    seed(
        "turn.attempt.bind",
        json!({
            "user_id":1,"attempt_id":attempt,"task_id":"router-health-task",
        }),
        "router-health-bind",
    );
    let bound = json_response(&get(server.address, path), 200);
    assert_eq!(
        bound["data"]["projects"][0]["executionHealth"],
        json!({
            "state":"observed","turnId":turn,"status":"pending","authorityWithdrawn":false,
        })
    );
    assert!(!bound.to_string().contains("private coordinator input"));

    let report = seed(
        "turn.append_settled",
        json!({
            "user_id":1,"conversation_id":"project-router-conv-1","command_id":"router-report-turn",
            "turn_id":"router-report-turn","actor":"assistant","kind":"coordinator_report.decision",
            "projection":{"content":"private full report body"},
        }),
        "router-report-turn",
    );
    let key = tofu_project::dispatch_repo_ext::seg_key(&serde_json::to_string(project).unwrap());
    let pointer = json!({
        "turnId":"router-report-turn","kind":"decision","title":"Project outcome",
        "createdAt":1000,"ordinal":report["turn"]["ordinal"],
    });
    seed(
        "record.put",
        json!({
            "namespace":"project.coordinator.reports.v1","user_id":1,
            "key":format!("1:{key}"),"expected_version":0,
            "value":{"scope":{"owner":1,"projectPath":project,
                "coordinatorId":"project-router-conv-1","bindingRevision":1},
                "latest":pointer,"readOrdinal":-1},
        }),
        "router-report-head",
    );
    let encoded_path: String = project.bytes().map(|byte| format!("%{byte:02X}")).collect();
    let reports_path = format!("/api/v4/project/coordination/reports?path={encoded_path}");
    let detailed = json_response(&get(server.address, &reports_path), 200);
    assert_eq!(detailed["data"]["latest"]["turnId"], "router-report-turn");
    assert_eq!(
        detailed["data"]["latest"]["content"],
        "private full report body"
    );
    let directory = json_response(&get(server.address, path), 200);
    assert_eq!(
        directory["data"]["projects"][0]["lastReport"],
        json!({
            "turnId":"router-report-turn","kind":"decision","title":"Project outcome",
            "createdAt":1000,"unread":true,
        })
    );
    assert!(!directory.to_string().contains("private full report body"));

    let mut board = json!({
        "scope":{"owner":1,"projectPath":project,"coordinatorId":"project-router-conv-1","bindingRevision":2},
        "board":{"summary":"Review the prototype","revision":7,"updatedAt":2,"tasks":[]},
        "commitments":[
            {"title":"Reviewed after wake","state":"open","firstDueAt":1,"dueAt":1,"createdAt":0,"slips":0,
                "wake":{"dueAt":1,"at":2,"via":"notice","commandId":"board-wake"}},
            {"title":"Due without a wake","state":"open","firstDueAt":1,"dueAt":1,"createdAt":0,"slips":0},
            {"title":"Future deliverable","state":"open","firstDueAt":4_102_444_800_000_i64,
                "dueAt":4_102_444_800_000_i64,"createdAt":0,"slips":0},
            {"title":"Completed deliverable","state":"kept","firstDueAt":1,"dueAt":1,
                "createdAt":0,"slips":0,"closedAt":1},
        ],
    });
    let write_board = |board: &Value, version: i64, id| {
        seed(
            "record.put",
            json!({
                "namespace":"project.coordinator.progress.v1","user_id":1,
                "key":format!("1:{key}"),"expected_version":version,"value":board,
            }),
            id,
        )
    };
    write_board(&board, 0, "router-progress-stale");
    let stale = json_response(&get(server.address, path), 200);
    assert!(stale["data"]["projects"][0].get("boardSummary").is_none());
    assert!(stale["data"]["projects"][0]
        .get("openCommitments")
        .is_none());
    board["scope"]["bindingRevision"] = json!(1);
    write_board(&board, 1, "router-progress-current");

    let progress_path = format!("/api/v4/project/coordination/progress?path={encoded_path}");
    let detailed = json_response(&get(server.address, &progress_path), 200);
    assert_eq!(
        detailed["data"]["board"]["summary"],
        "Review the prototype"
    );
    let directory = json_response(&get(server.address, path), 200);
    let summary = &directory["data"]["projects"][0];
    assert_eq!(summary["boardSummary"], "Review the prototype");
    assert_eq!(summary["boardRevision"], 7);
    assert_eq!(summary["openCommitments"], 3);
    assert_eq!(summary["overdueCommitments"], 1);
    assert_eq!(summary["overdueTitles"], json!(["Reviewed after wake"]));
}

#[test]
fn sqlite_router_reads_filter_exact_partitions() {
    let root = scratch("sqlite-router-reads");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    for (namespace, key, owner, id, state) in [
        (
            INSTRUCTION,
            "1:instruction-live",
            1,
            "instruction-live",
            "active",
        ),
        (
            INSTRUCTION,
            "1:instruction-cancelled",
            1,
            "instruction-cancelled",
            "cancelled",
        ),
        (
            INSTRUCTION,
            "2:instruction-foreign",
            2,
            "instruction-foreign",
            "active",
        ),
        (
            APPLICATION,
            "1:instruction-live:application-visible",
            1,
            "application-visible",
            "applied",
        ),
        (
            APPLICATION,
            "1:instruction-cancelled:application-other",
            1,
            "application-other",
            "applied",
        ),
        (
            APPLICATION,
            "2:instruction-live:application-foreign",
            2,
            "application-foreign",
            "applied",
        ),
        (
            PORTFOLIO,
            "1:portfolio-visible",
            1,
            "portfolio-visible",
            "proposed",
        ),
        (
            PORTFOLIO,
            "2:portfolio-foreign",
            2,
            "portfolio-foreign",
            "proposed",
        ),
    ] {
        sidecar.seed(
            "record.put",
            json!({
                "namespace":namespace,"key":key,"expected_version":0,
                "value":{"owner":owner,"id":id,"state":state}
            }),
            id,
        );
    }
    let connection = root.join("storage-connection.json");
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    let fetch = |suffix: &str, status| {
        let body = json_response(
            &get(server.address, &format!("/api/v4/router/{suffix}")),
            status,
        );
        if status == 200 {
            body["data"].clone()
        } else {
            body
        }
    };
    let list = fetch("instructions", 200);
    assert_eq!(list["instructions"].as_array().unwrap().len(), 1);
    assert_eq!(list["instructions"][0]["id"], "instruction-live");
    let cancelled = fetch("instructions?includeCancelled=true", 200);
    assert_eq!(cancelled["instructions"].as_array().unwrap().len(), 2);
    let detail = fetch("instructions?instructionId=instruction-live", 200);
    assert_eq!(detail["instruction"], list["instructions"][0]);
    assert_eq!(detail["applications"].as_array().unwrap().len(), 1);
    assert_eq!(detail["applications"][0]["id"], "application-visible");
    assert_eq!(
        fetch(
            "instructions?instructionId=instruction-live&cursor=application-visible",
            200
        )["applications"],
        json!([])
    );
    fetch("instructions?instructionId=instruction-foreign", 400);
    assert_eq!(fetch("portfolio", 200)["counts"]["proposed"], 1);

    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    for (operation, payload) in [
        (
            "record.get",
            json!({"namespace":INSTRUCTION, "key":"2:instruction-foreign"}),
        ),
        ("record.list", json!({"namespace":PORTFOLIO, "prefix":"2:"})),
        (
            "record.list",
            json!({"namespace":APPLICATION, "prefix":"1:"}),
        ),
        (
            "record.list",
            json!({"namespace":APPLICATION, "prefix":"1:instruction-live:", "after_key":"1:instruction-cancelled:application-other"}),
        ),
        (
            "record.list",
            json!({"namespace":PORTFOLIO, "prefix":"1:", "tenant_id":"wrong"}),
        ),
    ] {
        let error = storage
            .query(operation, payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden", "{operation} {payload}");
    }
}
