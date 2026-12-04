//! Native My Day link and live Worker evidence over each real storage authority.

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_project::dispatch_repo_ext::seg_build_changes;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

#[test]
fn myday_linked_workers_run_through_sqlite() {
    let root = scratch("myday-linked-sqlite");
    let sqlite = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sqlite.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1});
    verify(root, connection, |op, body, cmd| sqlite.seed(op, body, cmd));
}

#[test]
fn myday_linked_workers_run_through_tofu_db() {
    let root = scratch("myday-linked-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let connection =
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1});
    let config = root.join("seed-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    verify(root, connection, |op, body, cmd| {
        client
            .command(op, body.as_object(), Some(cmd), None)
            .unwrap()
    });
}

fn verify(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str) -> Value) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let project = root.join("project").display().to_string();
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

    let server = start_server_at_connection(root, connection, |_, _| {});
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
    assert_eq!(fresh["items"][1]["evidence"]["reason"], "accepted");
    let refused = request_with_body(
        server.address,
        "POST",
        &route,
        None,
        &json!({"projectPath":format!("{project}-unowned"),"sourceAttemptId":source}).to_string(),
    );
    json_response(&refused, 400);
}
