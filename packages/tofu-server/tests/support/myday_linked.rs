//! Native My Day link and live Worker evidence over each real storage authority.

use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use tofu_business_domains::myday::evidence_item_id;
use tofu_project::dispatch_repo_ext::{seg_build_changes, seg_key};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

#[test]
fn myday_linked_workers_run_through_sqlite() {
    let root = scratch("myday-linked-sqlite");
    let sqlite = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sqlite.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1});
    seed_other(|op, body, cmd| sqlite.seed(op, body, cmd));
    let mut foreign = connection.clone();
    foreign["ownerId"] = json!(2);
    verify(root, connection, foreign, None, |op, body, cmd| {
        sqlite.seed(op, body, cmd)
    });
}

#[test]
fn myday_linked_workers_run_through_tofu_db() {
    let root = scratch("myday-linked-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database.clone()));
    let other = authority_with_owner(Some(database), 2);
    let connection =
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1});
    let config = root.join("seed-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let foreign =
        json!({"host":"127.0.0.1","port":other.port,"token":TOKEN,"ownerId":2,"tenantId":1});
    let config = root.join("seed-foreign-storage.json");
    std::fs::write(&config, foreign.to_string()).unwrap();
    let other_client = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    other_client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed_other(|op, body, cmd| {
        other_client
            .command(op, body.as_object(), Some(cmd), None)
            .unwrap()
    });
    verify(
        root,
        connection,
        foreign,
        Some(&authority.pause),
        |op, body, cmd| {
            client
                .command(op, body.as_object(), Some(cmd), None)
                .unwrap()
        },
    );
}

fn verify(
    root: PathBuf,
    connection: Value,
    foreign: Value,
    pause: Option<&Mutex<Option<PausedStorageCommand>>>,
    seed: impl Fn(&str, Value, &str) -> Value,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let dispatch_contract: Value = serde_json::from_str(include_str!(
        "../../../../contracts/project_dispatch_storage_v2.json"
    ))
    .unwrap();
    let binding_page_rows = dispatch_contract["limits"]["pageRows"].as_u64().unwrap();
    let mut projects: Vec<_> = (0..=binding_page_rows)
        .map(|index| root.join(format!("project-{index}")).display().to_string())
        .collect();
    projects.sort_by_key(|path| seg_key(path));
    let project = projects.last().unwrap().clone();
    let source = "older-source-attempt";
    let coordinator = "owner-coordinator";
    let job = seed(
        "worker_job.enqueue",
        json!({"user_id":1,"task_id":"myday-worker-task",
        "task_kind":"conversation-attempt", "idempotency_key":"myday-worker-task", "now_ms":now,
        "payload":{"conversationId":"busy-worker-conversation"}}),
        "myday-job",
    );
    assert_eq!(job["job"]["status"], "queued", "{job}");
    let claimed = seed(
        "worker_job.claim_next",
        json!({"user_id":1,"worker_id":"myday-fixture-worker",
        "task_kinds":["conversation-attempt"], "now_ms":now}),
        "myday-job-claim",
    );
    assert_eq!(claimed["status"], "running", "{claimed}");
    let worker = |id: &str, source: &str, conversation: &str, review: Value| {
        json!({
            "id":id,"request":{"coordinatorId":coordinator,"recipientId":conversation,"brief":"Worker proof\nprivate body",
                "delegation":{"attemptId":source},"profile":{"mode":"project"},
                "authorizationSource":{"turnId":"owner-source-turn","steerId":"test-steer"}},
            "grant":{"createdAt":1,"revoked":false},"execution":{"attemptId":"stored-worker-attempt"},"review":review,
        })
    };
    let mut rows = vec![
        worker(
            "busy-worker",
            source,
            "busy-worker-conversation",
            Value::Null,
        ),
        worker(
            "settled-worker",
            source,
            "settled-worker-conversation",
            json!({"decision":"accept"}),
        ),
    ];
    // A history-only reader cannot see the wanted workers past the newest page.
    for index in 0..64 {
        rows.push(worker(
            &format!("other-worker-{index}"),
            "other-source-attempt",
            "other-worker-conversation",
            Value::Null,
        ));
    }
    let mut changes: Vec<Value> = rows
        .iter()
        .enumerate()
        .flat_map(|(sequence, row)| {
            seg_build_changes("assignments", row, sequence as i64, 0, true, &Value::Null)
        })
        .collect();
    changes.extend(seg_build_changes(
        "coordinatorSettlements",
        &json!({"sourceAttemptId":source}),
        rows.len() as i64,
        0,
        true,
        &Value::Null,
    ));
    seed(
        "project.dispatch.commit",
        json!({"user_id":1,"project_path":project,"expected_revision":0,
        "head":{"format":"tofu.project-dispatch-cutover/v2","phase":"ready","nextSequence":rows.len()+1,
        "counts":{"assignments":rows.len(),"batches":0,"coordinatorSettlements":1,"requestBudgets":0,"scopeChanges":0}},
        "changes":changes}),
        "myday-project-cohort",
    );
    seed(
        "conversation.create",
        json!({"conv_id":coordinator,"user_id":1,
        "created_at":now,"updated_at":now,"settings":{"projectPath":project}}),
        "myday-coordinator",
    );
    for (index, path) in projects.iter().enumerate() {
        let conversation = if path == &project {
            json!(coordinator)
        } else {
            Value::Null
        };
        seed(
            "record.put",
            json!({"namespace":"project.coordination.binding.v1",
            "user_id":1, "key":format!("1:{}",seg_key(path)), "expected_version":0,
            "value":{"user_id":1,"projectPath":path,"conversationId":conversation}}),
            &format!("myday-project-binding-{index}"),
        );
    }

    let server = start_server_at_connection(root.clone(), connection, |_, _| {});
    let stranger =
        start_server_at_connection(scratch("foreign-myday-link-owner"), foreign, |_, cmd| {
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        });
    let requests_route = "/api/v4/myday/requests";
    let response = json_response(&get(server.address, requests_route), 200);
    let requests = response["data"]["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1, "{response}");
    let expected = &requests[0];
    assert_eq!(expected["projectPath"], project);
    assert_eq!(expected["coordinatorId"], coordinator);
    assert_eq!(expected["sourceAttemptId"], "other-source-attempt");
    assert_eq!(expected["requestTurnId"], "owner-source-turn");
    assert_eq!(expected["label"], "Worker proof");
    let history: Value = serde_json::from_str(include_str!(
        "../../../../contracts/project_dispatch_v1.schema.json"
    ))
    .unwrap();
    assert_eq!(
        expected["workers"],
        history["$defs"]["historyPage"]["properties"]["assignments"]["maxItems"]
    );
    let foreign = request_with_token(stranger.address, "GET", requests_route, Some(OTHER_KEY));
    assert_eq!(json_response(&foreign, 200)["data"]["requests"], json!([]));
    let create = |text| {
        json_response(
            &request_with_body(
                server.address,
                "POST",
                "/api/v4/myday/goals",
                None,
                &json!({"text":text}).to_string(),
            ),
            200,
        )["data"]["goal"]
            .clone()
    };
    let goal = create("Track the owned workers");
    let detached = create("Another goal remains visible");
    let route = format!("/api/v4/myday/goals/{}/link", goal["id"].as_str().unwrap());
    let response = request_with_body(
        server.address,
        "POST",
        &route,
        None,
        &json!({"projectPath":project,"sourceAttemptId":source}).to_string(),
    );
    let linked = json_response(&response, 200)["data"]["goal"].clone();
    assert_eq!(linked["link"]["coordinatorId"], coordinator, "{linked}");
    assert_eq!(
        linked["request"],
        json!({"available":true,"settled":true,"workers":2,"reason":null})
    );
    assert_eq!(linked["items"][0]["evidence"]["reason"], "running");
    assert_eq!(linked["items"][1]["evidence"]["reason"], "accepted");
    assert_eq!(linked["progress"]["percent"], 50);
    let listed = json_response(&get(server.address, "/api/v4/myday/goals"), 200);
    let goals = listed["data"]["goals"].as_array().unwrap();
    assert_eq!(goals.len(), 2);
    assert!(goals.contains(&linked));
    assert!(goals.contains(&detached));
    assert!(!listed.to_string().contains("other-worker"));
    assert!(!listed.to_string().contains("private body"));
    let goal_id = goal["id"].as_str().unwrap();
    let item_id = evidence_item_id("busy-worker");
    let item_route = |goal: &str, item: &str| format!("/api/v4/myday/goals/{goal}/items/{item}");
    let item = item_route(goal_id, &item_id);
    let other_item = item_route(goal_id, &evidence_item_id("other-worker-0"));
    let detached_item = item_route(detached["id"].as_str().unwrap(), &item_id);
    let storage = tofu_front_host::storage_auth::open_storage_client(
        &root.join("storage-connection.json"),
        1,
    )
    .unwrap();
    let record = || {
        storage
            .query(
                "record.get",
                json!({"namespace":"myday.goal.v1", "user_id":1,
        "key":format!("1:{goal_id}")})
                .as_object(),
                None,
                None,
            )
            .unwrap()
    };
    let patch = |address, path: &str, token, body: &str, status| {
        json_response(
            &request_with_body(address, "PATCH", path, token, body),
            status,
        )
    };
    let original = record();
    let override_status = r#"{"status":"completed"}"#;
    patch(
        stranger.address,
        &item,
        Some(OTHER_KEY),
        override_status,
        404,
    );
    patch(server.address, &other_item, None, override_status, 400);
    patch(server.address, &detached_item, None, override_status, 400);
    patch(
        server.address,
        &item,
        None,
        r#"{"followEvidence":true,"status":"completed"}"#,
        400,
    );
    assert_eq!(record(), original);

    let manual = patch(server.address, &item, None, override_status, 200)["data"]["goal"].clone();
    let stored_override = record();
    assert_eq!(manual["items"][0]["status"], "completed", "{manual}");
    assert_eq!(manual["items"][0]["manual"], true);
    assert_eq!(manual["items"][0]["evidence"]["reason"], "running");
    assert_eq!(manual["progress"]["percent"], 100);
    assert_eq!(
        stored_override["version"].as_u64(),
        original["version"].as_u64().map(|v| v + 1)
    );
    assert_eq!(
        stored_override["value"]["items"][0]["assignmentId"],
        "busy-worker"
    );
    assert_eq!(
        patch(server.address, &item, None, override_status, 200)["data"]["goal"],
        manual
    );
    assert_eq!(record(), stored_override);
    let ended = seed(
        "worker_job.complete",
        json!({"user_id":1,"task_id":"myday-worker-task",
        "worker_id":"myday-fixture-worker","fencing_token":claimed["fencingToken"],
        "terminal_status":"succeeded","now_ms":now,"result_ref":"myday-worker-result"}),
        "myday-job-complete",
    );
    assert_eq!(ended["ok"], true, "{ended}");
    let fresh = json_response(&get(server.address, "/api/v4/myday/goals"), 200);
    let fresh = fresh["data"]["goals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["id"] == linked["id"])
        .unwrap();
    assert_eq!(fresh["items"][0]["evidence"]["reason"], "awaiting_review");
    assert_eq!(fresh["items"][0]["status"], "completed");
    assert_eq!(fresh["items"][0]["manual"], true);
    assert_eq!(fresh["items"][1]["evidence"]["reason"], "accepted");

    let follow = r#"{"followEvidence":true}"#;
    let following = patch(server.address, &item, None, follow, 200)["data"]["goal"].clone();
    assert_eq!(
        following["items"][0]["evidence"]["reason"],
        "awaiting_review"
    );
    assert_eq!(following["items"][0]["status"], "in_progress");
    assert_eq!(following["items"][0]["manual"], false);
    assert_eq!(following["progress"]["percent"], 50);
    let stored_follow = record();
    assert_eq!(
        stored_follow["version"].as_u64(),
        stored_override["version"].as_u64().map(|v| v + 1)
    );
    assert_eq!(stored_follow["value"]["items"], json!([]));
    assert_eq!(
        patch(server.address, &item, None, follow, 200)["data"]["goal"],
        following
    );
    assert_eq!(record(), stored_follow);
    let refused = request_with_body(
        server.address,
        "POST",
        &route,
        None,
        &json!({"projectPath":format!("{project}-unowned"),"sourceAttemptId":source}).to_string(),
    );
    json_response(&refused, 400);
    if let Some(pause) = pause {
        let (arrived, reached) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *pause.lock().unwrap() = Some(PausedStorageCommand {
            operation: "record.put",
            kind: None,
            disconnect: false,
            arrived,
            release: released,
        });
        let address = server.address;
        let patching = thread::spawn(move || {
            request_with_body(address, "PATCH", &item, None, override_status)
        });
        reached.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut unlinked = stored_follow["value"].clone();
        unlinked["link"] = Value::Null;
        seed(
            "record.put",
            json!({"namespace":"myday.goal.v1", "user_id":1, "key":format!("1:{goal_id}"),
            "expected_version":stored_follow["version"], "value":unlinked}),
            "myday-link-race",
        );
        release.send(()).unwrap();
        let response = patching.join().unwrap();
        assert_eq!(json_response(&response, 409)["code"], "goal_link_changed");
        let final_record = record();
        assert_eq!(final_record["value"], unlinked);
        assert_eq!(
            final_record["version"].as_u64(),
            stored_follow["version"].as_u64().map(|v| v + 1)
        );
    }

    let restored = json_response(
        &request_with_body(
            server.address,
            "POST",
            &route,
            None,
            &json!({"projectPath":project, "sourceAttemptId":source}).to_string(),
        ),
        200,
    )["data"]["goal"]
        .clone();
    let saved_link = restored["link"].clone();
    let goal_route = format!("/api/v4/myday/goals/{goal_id}");
    let items_route = format!("{goal_route}/items");
    let owner_request = |method: &str, path: &str, body: &str| {
        let response = request_with_body(server.address, method, path, None, body);
        let view = json_response(&response, 200)["data"]["goal"].clone();
        assert_eq!(view["link"], saved_link, "{view}");
        assert_eq!(view["request"]["workers"], 2, "{view}");
        assert!(view["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["evidence"]["reason"] == "awaiting_review" }));
        view
    };

    let archived = r#"{"text":"Review linked delivery","state":"archived"}"#;
    let view = owner_request("PATCH", &goal_route, archived);
    assert_eq!(view["text"], "Review linked delivery");
    assert_eq!(view["state"], "archived");
    assert!(view["archivedAt"].as_u64().is_some());
    let archived_record = record();
    assert_eq!(owner_request("PATCH", &goal_route, archived), view);
    assert_eq!(record(), archived_record);
    patch(
        stranger.address,
        &goal_route,
        Some(OTHER_KEY),
        r#"{"text":"Foreign title"}"#,
        404,
    );
    assert_eq!(record(), archived_record);

    let view = owner_request("POST", &items_route, r#"{"text":"Check constraints"}"#);
    let row = &view["items"][0];
    assert_eq!(row["text"], "Check constraints");
    assert_eq!(row["origin"], "owner");
    assert_eq!(view["progress"]["percent"], 33);
    let manual_item = item_route(goal_id, row["id"].as_str().unwrap());
    let edit = r#"{"text":"Check deployment constraints","status":"completed"}"#;
    let view = owner_request("PATCH", &manual_item, edit);
    assert_eq!(view["items"][0]["text"], "Check deployment constraints");
    assert_eq!(view["items"][0]["status"], "completed");
    assert_eq!(view["progress"]["percent"], 66);
    let edited_record = record();
    assert_eq!(owner_request("PATCH", &manual_item, edit), view);
    assert_eq!(record(), edited_record);
    let view = owner_request("DELETE", &manual_item, "");
    assert_eq!(view["items"].as_array().unwrap().len(), 2);
    assert_eq!(view["progress"]["percent"], 50);

    let view = owner_request("PATCH", &goal_route, r#"{"state":"active"}"#);
    assert_eq!(view["state"], "active");
    assert!(view["archivedAt"].is_null());
    assert_eq!(view["progress"]["percent"], 50);
    let stored = record();
    assert_eq!(stored["value"]["link"], saved_link);
    assert_eq!(stored["value"]["items"], json!([]));

    let suggestions_route = format!("{goal_route}/suggestions");
    for (index, decision, expected, percent) in [
        (1, "accept", "accepted", 33),
        (2, "dismiss", "dismissed", 33),
    ] {
        let before = record();
        let mut goal_record = before["value"].clone();
        let id = format!("a-{index:016x}");
        goal_record["items"].as_array_mut().unwrap().push(json!({
            "id": id, "origin":"agent", "proposal":"pending", "status":"pending",
            "text":"Confirm the checklist evidence", "manual":false,
            "createdAt":now, "statusChangedAt":now, "startedAt":null, "completedAt":null,
        }));
        seed(
            "record.put",
            json!({
                "namespace":"myday.goal.v1","user_id":1,"key":format!("1:{goal_id}"),
                "expected_version":before["version"],"value":goal_record,
            }),
            &format!("linked-suggestion-{index}"),
        );
        let pending = record();
        let body = json!({"decision":decision}).to_string();
        json_response(
            &request_with_body(
                stranger.address,
                "POST",
                &suggestions_route,
                Some(OTHER_KEY),
                &body,
            ),
            404,
        );
        assert_eq!(record(), pending);
        let view = owner_request("POST", &suggestions_route, &body);
        assert_eq!(view["progress"]["percent"], percent);
        let saved = record();
        assert_eq!(
            saved["version"].as_u64(),
            pending["version"].as_u64().map(|v| v + 1)
        );
        let item = saved["value"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == id)
            .unwrap();
        assert_eq!(item["proposal"], expected);
        assert_eq!(owner_request("POST", &suggestions_route, &body), view);
        assert_eq!(record(), saved);
    }
}
