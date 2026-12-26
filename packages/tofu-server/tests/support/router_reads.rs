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
    let office = json_response(&get(server.address, "/api/v4/router/office"), 200);
    assert_eq!(office["data"]["contract"], "tofu.office-facts/v1");
    assert_eq!(office["data"]["coverage"]["reports"], "complete");
    let facts = office["data"]["facts"].as_array().unwrap();
    assert!(
        facts.contains(&json!({
            "fact":"report","key":"report:project-router-conv-1:router-report-turn",
            "conversationId":"project-router-conv-1","source":"coordinator_report",
            "projectPath":project,"turnId":"router-report-turn","ordinal":report["turn"]["ordinal"],
            "reportKind":"decision","unread":true,
        })),
        "{office}"
    );
    assert_eq!(facts.len(), 1, "{office}");
    assert!(!office.to_string().contains("private full report body"));
    assert!(!office.to_string().contains("Project outcome"));
    verify_report_read_receipt(server, project, &key, &reports_path, path);

    let report_task_key = "a1111111111111111111111111111111";
    let mut board = json!({
        "scope":{"owner":1,"projectPath":project,"coordinatorId":"project-router-conv-stale","bindingRevision":2},
        "board":{"summary":"Review the prototype","revision":7,"updatedAt":2,
            "tasks":[{"title":"Review the prototype","status":"completed"}]},
        "taskKeys":[report_task_key],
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
    board["scope"]["coordinatorId"] = json!("project-router-conv-1");
    board["scope"]["bindingRevision"] = json!(1);
    write_board(&board, 1, "router-progress-current");

    let progress_path = format!("/api/v4/project/coordination/progress?path={encoded_path}");
    let detailed = json_response(&get(server.address, &progress_path), 200);
    assert_eq!(detailed["data"]["board"]["summary"], "Review the prototype");
    let directory = json_response(&get(server.address, path), 200);
    let summary = &directory["data"]["projects"][0];
    assert_eq!(summary["boardSummary"], "Review the prototype");
    assert_eq!(summary["boardRevision"], 7);
    assert_eq!(summary["openCommitments"], 3);
    assert_eq!(summary["overdueCommitments"], 1);
    assert_eq!(summary["overdueTitles"], json!(["Reviewed after wake"]));
    verify_report_task_link(server, project, report_task_key);

    let worker = |id: &str, source: &str| {
        json!({
            "id":id,
            "request":{"projectPath":project,"coordinatorId":"project-router-conv-1",
                "recipientId":"project-router-conv-1","brief":"private Worker brief",
                "profile":{"mode":"project"},"authorizationSource":{"turnId":source}},
            "grant":{"owner":1,"tenant":null,"bindingRevision":1,"revoked":false},
            "execution":null,
        })
    };
    let mut pending = worker("pending", "request-a");
    pending["execution"] = json!({"attemptId":attempt,"turnId":turn});
    let mut completed = worker("completed", "request-c");
    completed["execution"] = json!({
        "attemptId":report["attempt"]["attemptId"],"turnId":report["turn"]["turnId"],
    });
    let mut revoked = worker("revoked", "request-d");
    revoked["grant"]["revoked"] = json!(true);
    let mut stale = worker("stale", "request-e");
    stale["grant"]["bindingRevision"] = json!(2);
    let mut coordinator = worker("coordinator-wake", "request-f");
    coordinator["request"]["profile"]["mode"] = json!("coordinator");
    let mut foreign = worker("foreign", "request-g");
    foreign["grant"]["tenant"] = json!("unrelated-tenant");
    let newest = vec![
        worker("queued-a", "request-a"),
        worker("queued-b", "request-b"),
        pending,
        completed,
        revoked,
        stale,
        coordinator,
        foreign,
    ];
    let worker_key = tofu_project::dispatch_repo_ext::seg_key(project);
    seed(
        "record.put",
        json!({
            "namespace":"project.dispatch.v1","user_id":1,
            "key":format!("1:{worker_key}"),"expected_version":0,
            "value":{"assignments":newest},
        }),
        "router-worker-assignment-page",
    );
    let history_path = format!("/api/v4/project/coordination/assignments?path={encoded_path}");
    let history = json_response(&get(server.address, &history_path), 200);
    let visible = history["data"]["assignments"].as_array().unwrap();
    assert_eq!(visible.len(), 7, "{history}");
    assert_eq!(visible[0]["assignmentId"], "coordinator-wake");
    assert!(history["data"]["olderCursor"].is_null());
    let directory = json_response(&get(server.address, path), 200);
    let summary = &directory["data"]["projects"][0];
    assert_eq!(summary["activeWorkers"], 3, "{summary}");
    assert_eq!(summary["activeRequests"], 2, "{summary}");
    assert_eq!(summary["workersCoverage"], "complete", "{summary}");
    assert!(!directory.to_string().contains("private Worker brief"));

    let contract: Value = serde_json::from_str(include_str!(
        "../../../../contracts/project_dispatch_v1.schema.json"
    ))
    .unwrap();
    let page_rows = contract["$defs"]["historyPage"]["properties"]["assignments"]["maxItems"]
        .as_u64()
        .unwrap();
    let mut rows: Vec<_> = (0..page_rows)
        .map(|index| {
            let mut archived = worker(&format!("archived-worker-{index}"), "old-request");
            archived["grant"]["revoked"] = json!(true);
            archived
        })
        .collect();
    rows.extend(newest);
    let changes: Vec<_> = rows
        .iter()
        .enumerate()
        .flat_map(|(index, row)| {
            tofu_project::dispatch_repo_ext::seg_build_changes(
                "assignments",
                row,
                index as i64 + 1,
                0,
                true,
                &Value::Null,
            )
        })
        .collect();
    seed(
        "project.dispatch.commit",
        json!({
            "user_id":1,"project_path":project,"expected_revision":0,
            "head":{"format":"tofu.project-dispatch-cutover/v2","phase":"ready","nextSequence":rows.len()+1,
                "counts":{"assignments":rows.len(),"batches":0,"coordinatorSettlements":0,"requestBudgets":0,"scopeChanges":0}},
            "changes":changes,
        }),
        "router-worker-segmented-page",
    );
    let paged = json_response(&get(server.address, path), 200);
    let summary = &paged["data"]["projects"][0];
    assert_eq!(summary["activeWorkers"], 3, "{summary}");
    assert_eq!(summary["activeRequests"], 2, "{summary}");
    assert_eq!(summary["workersCoverage"], "newest_page", "{summary}");
    let history = json_response(&get(server.address, &history_path), 200);
    let older = history["data"]["olderCursor"].as_str().unwrap();
    let older_path = format!("{history_path}&cursor={older}");
    let older = json_response(&get(server.address, &older_path), 200);
    let visible = older["data"]["assignments"].as_array().unwrap();
    assert_eq!(visible.len(), 8, "{older}");
    assert!(older["data"]["newerCursor"].is_string());
}

fn verify_report_task_link(server: &RunningServer, project: &str, task_key: &str) {
    let link_path = "/api/v4/project/coordination/report-links";
    let request = json!({
        "path":project,"conversationId":"project-router-conv-1",
        "links":[{"turnId":"router-report-turn","tasks":["Review the prototype"]}],
    });
    let link = |request: Value| {
        let response = request_with_body(
            server.address,
            "POST",
            link_path,
            None,
            &request.to_string(),
        );
        let body = json_response(&response, 200);
        assert_eq!(
            body["data"]["linked"],
            json!([{
                "turnId":"router-report-turn","tasks":[{"key":task_key,"title":"Review the prototype"}]
            }])
        );
        assert_eq!(body["data"]["unlinked"], json!([]));
    };
    let mut alias = request.clone();
    alias["path"] = json!(format!("{project}/"));
    thread::scope(|scope| {
        scope.spawn(|| link(request.clone()));
        scope.spawn(|| link(alias));
    });
    link(request);
    let project_json = serde_json::to_string(project).unwrap();
    let digest = tofu_project::dispatch_repo_ext::seg_key(&format!(
        "[{project_json}, \"project-router-conv-1\"]"
    ));
    let query =
        json!({"namespace":"project.coordinator.report_links.v1","prefix":format!("1:{digest}:")});
    let connection = server
        .data_dir
        .parent()
        .unwrap()
        .join("storage-connection.json");
    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    if storage.backend() == tofu_storage_client::StorageBackend::Sqlite {
        storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let forged = json!({
            "namespace":query["namespace"],
            "key":format!("1:{digest}:missing-report:{task_key}"),
            "expected_version":0,
            "value":{
                "owner":1,"projectPath":project,"coordinatorId":"project-router-conv-1",
                "reportTurnId":"missing-report",
                "task":{"key":task_key,"title":"Review the prototype"},"linkedAt":1,
            },
        });
        let error = storage
            .command(
                "record.put",
                forged.as_object(),
                Some("invalid-report-link"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
    }
    let records = storage
        .query("record.list", query.as_object(), None, None)
        .unwrap();
    let rows = records.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{records}");
    assert_eq!(rows[0]["version"], 1);
    assert_eq!(rows[0]["value"]["task"]["key"], task_key);
    assert_eq!(rows[0]["value"]["reportTurnId"], "router-report-turn");
    assert_eq!(rows[0]["value"]["projectPath"], project);
    let path: String = format!("{project}/")
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect();
    let deliverables = json_response(
        &get(
            server.address,
            &format!("/api/v4/project/coordination/deliverables?conversationId=project-router-conv-1&path={path}&task={task_key}"),
        ),
        200,
    );
    let items = deliverables["data"]["items"].as_array().unwrap();
    let report = items
        .iter()
        .find(|item| item["id"] == "report:router-report-turn")
        .unwrap();
    assert_eq!(
        report["tasks"],
        json!([{"key":task_key,"title":"Review the prototype"}])
    );
}

fn verify_report_read_receipt(
    server: &RunningServer,
    project: &str,
    key: &str,
    reports_path: &str,
    directory_path: &str,
) {
    let read_path = "/api/v4/project/coordination/reports/read";
    let address = server.address;
    let mark_read = |binding_revision, turn: &str, status| {
        let body = json!({
            "path":project,"conversationId":"project-router-conv-1",
            "bindingRevision":binding_revision,"turnId":turn,
        });
        json_response(
            &request_with_body(address, "POST", read_path, None, &body.to_string()),
            status,
        )
    };
    assert_eq!(mark_read(1, "older-report", 200)["data"]["unread"], true);
    mark_read(2, "router-report-turn", 403);
    assert_eq!(
        json_response(&get(server.address, reports_path), 200)["data"]["unread"],
        true
    );
    let connection = server
        .data_dir
        .parent()
        .unwrap()
        .join("storage-connection.json");
    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    let query = json!({"namespace":"project.coordinator.reports.v1","key":format!("1:{key}")});
    if storage.backend() == tofu_storage_client::StorageBackend::Sqlite {
        storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let head = storage
            .query("record.get", query.as_object(), None, None)
            .unwrap();
        let mut altered = head["value"].clone();
        altered["readOrdinal"] = altered["latest"]["ordinal"].clone();
        altered["latest"]["title"] = json!("Forged report title");
        let update = json!({"namespace":query["namespace"],"key":query["key"],
            "expected_version":head["version"],"value":altered});
        let error = storage
            .command(
                "record.put",
                update.as_object(),
                Some("forged-report-read"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
        let after = storage
            .query("record.get", query.as_object(), None, None)
            .unwrap();
        assert_eq!(after, head);
    }
    thread::scope(|scope| {
        let first = scope.spawn(|| mark_read(1, "router-report-turn", 200));
        let second = scope.spawn(|| mark_read(1, "router-report-turn", 200));
        for read in [first.join().unwrap(), second.join().unwrap()] {
            assert_eq!(read["data"]["unread"], false);
            assert_eq!(
                read["data"]["latest"]["content"],
                "private full report body"
            );
        }
    });
    let state = json_response(&get(address, directory_path), 200);
    assert_eq!(state["data"]["projects"][0]["lastReport"]["unread"], false);
    let office = json_response(&get(address, "/api/v4/router/office"), 200);
    assert_eq!(
        office["data"]["facts"][0]["key"],
        "report:project-router-conv-1:router-report-turn"
    );
    assert_eq!(office["data"]["facts"][0]["unread"], false, "{office}");
    let head = storage
        .query("record.get", query.as_object(), None, None)
        .unwrap();
    assert_eq!(head["version"], 2, "{head}");
    assert_eq!(
        head["value"]["readOrdinal"],
        head["value"]["latest"]["ordinal"]
    );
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
