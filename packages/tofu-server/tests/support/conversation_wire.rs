//! Cold Request Inspector feed over owner-scoped native task snapshots.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

#[test]
fn sqlite_request_inspector_reads_populated_conversation_wire() {
    let root = scratch("sqlite-conversation-wire");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed(
        "task_results.checkpoint",
        json!({
            "key":"foreign-wire-task","expected_version":0,
            "value":{"user_id":2,"task_id":"foreign-wire-task","status":"completed"},
        }),
        "foreign-wire-task-result",
    );
    sidecar.seed(
        "event.append",
        json!({
            "user_id":2,"task_id":"foreign-wire-task","sequence":1,
            "event":{"type":"messages_snapshot","roundNum":1,"kind":"request",
                     "messages":[{"role":"user","content":"Foreign request"}]},
        }),
        "foreign-wire-snapshot",
    );
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |operation, value, command| sidecar.seed(operation, value, command),
    );
}

#[test]
fn tofudb_request_inspector_reads_populated_conversation_wire() {
    let root = scratch("tofudb-conversation-wire");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_owner(Some(database), 1);
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    verify(
        root,
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        |operation, value, command| {
            client
                .command(operation, value.as_object(), Some(command), None)
                .unwrap()
        },
    );
}

fn verify(root: PathBuf, connection: Value, mut seed: impl FnMut(&str, Value, &str) -> Value) {
    const CONVERSATION: &str = "owned-wire-conversation";
    const TASK: &str = "owned-wire-task";
    seed(
        "conversation.create",
        json!({"user_id":1,"conv_id":CONVERSATION}),
        "wire-conversation",
    );
    let pair = seed(
        "turn.create_pair",
        json!({
            "user_id":1, "conversation_id":CONVERSATION, "command_id":"wire-pair",
            "expected_conversation_revision":0, "input_projection":{"content":"Wire input"},
        }),
        "wire-pair",
    );
    let attempt = pair["attempt"]["attemptId"].as_str().unwrap();
    let turn = pair["turn"]["turnId"].as_str().unwrap();
    let bound = seed(
        "turn.attempt.bind",
        json!({
            "user_id":1, "attempt_id":attempt, "task_id":TASK,
        }),
        "wire-bind",
    );
    assert_eq!(bound["taskId"], TASK);
    let appended = seed(
        "event.append",
        json!({
            "user_id":1,"task_id":TASK,"sequence":1,
            "event":{"type":"messages_snapshot","roundNum":1,"kind":"request",
                     "messages":[{"role":"user","content":"Wire input"}]},
        }),
        "wire-snapshot",
    );
    assert_eq!(appended["inserted"], true);
    let delta = seed(
        "event.append",
        json!({
            "user_id":1,"task_id":TASK,"sequence":2,
            "event":{"type":"messages_snapshot","roundNum":2,"kind":"request",
                     "prefixLen":1,"newMessages":[{"role":"assistant","content":"Wire continuation"}],
                     "messageCount":2},
        }),
        "wire-snapshot-delta",
    );
    assert_eq!(delta["inserted"], true);
    let child = seed(
        "event.append",
        json!({
            "user_id":1,"task_id":format!("{TASK}#agent:review"),"sequence":1,
            "event":{"type":"messages_snapshot","roundNum":1,"kind":"request",
                     "messages":[{"role":"user","content":"Wire input"},
                                 {"role":"assistant","content":"Agent wire"}]},
        }),
        "wire-agent",
    );
    assert_eq!(child["inserted"], true);

    let server = start_server_at_connection(root, connection, |_, _| {});
    let response = get(
        server.address,
        &format!("/api/v4/tasks/conv-wire/{CONVERSATION}"),
    );
    let data = &json_response(&response, 200)["data"];
    assert_eq!(data["convId"], CONVERSATION);
    assert_eq!(data["coverage"], "full");
    assert_eq!(data["turns"][0]["turnId"], turn);
    assert_eq!(data["turns"][0]["taskId"], TASK);
    assert_eq!(data["turns"][0]["preview"], "Wire input");
    assert_eq!(data["sections"][0]["type"], "turn");
    assert_eq!(data["messages"][0]["role"], "user");
    assert_eq!(data["messages"][0]["content"], "Wire input");
    assert_eq!(data["messages"][1]["content"], "Wire continuation");
    assert_eq!(data["messages"][2]["content"], "Agent wire");
    assert_eq!(data["sections"][1]["type"], "agent");
    let record = seed(
        "task_results.checkpoint",
        json!({
            "key":TASK,"expected_version":0,
            "value":{"user_id":1,"task_id":TASK,"conv_id":CONVERSATION,"created_at":1000,
                     "status":"completed","completed_at":2000},
        }),
        "request-round-task-result",
    );
    assert_eq!(record["version"], 1);
    let round = json_response(
        &get(server.address, &format!("/api/v4/tasks/{TASK}/requests/2")),
        200,
    );
    assert_eq!(round["data"]["messages"][1]["content"], "Wire continuation");
    let agent_round = json_response(
        &get(
            server.address,
            &format!("/api/v4/tasks/{TASK}%23agent%3Areview/requests/1"),
        ),
        200,
    );
    assert_eq!(agent_round["data"]["messages"][1]["content"], "Agent wire");
    json_response(
        &get(
            server.address,
            &format!("/api/v4/tasks/{TASK}%23agent%3Aabsent/requests/1"),
        ),
        404,
    );
    seed(
        "task_results.checkpoint",
        json!({
            "key":"standalone-wire-task","expected_version":0,
            "value":{"user_id":1,"task_id":"standalone-wire-task","status":"completed"},
        }),
        "standalone-wire-task-result",
    );
    seed(
        "event.append",
        json!({
            "user_id":1,"task_id":"standalone-wire-task","sequence":1,
            "event":{"type":"messages_snapshot","roundNum":1,"kind":"request",
                     "messages":[{"role":"user","content":"Standalone request"}]},
        }),
        "standalone-wire-snapshot",
    );
    let standalone = json_response(
        &get(
            server.address,
            "/api/v4/tasks/standalone-wire-task/requests/1",
        ),
        200,
    );
    assert_eq!(
        standalone["data"]["messages"][0]["content"],
        "Standalone request"
    );
    json_response(
        &get(server.address, "/api/v4/tasks/foreign-wire-task/requests/1"),
        404,
    );
    let head = request(
        server.address,
        "HEAD",
        &format!("/api/v4/tasks/conv-wire/{CONVERSATION}"),
    );
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert!(head.ends_with("\r\n\r\n"), "{head}");
    let invalid = seed(
        "event.append",
        json!({
            "user_id":1,"task_id":TASK,"sequence":3,
            "event":{"type":"messages_snapshot","roundNum":3,"kind":"request",
                     "prefixLen":2,"prefixHash":"wrong-prefix-proof","newMessages":[{"role":"assistant","content":"Missing baseline"}],
                     "messageCount":3},
        }),
        "wire-snapshot-incomplete",
    );
    assert_eq!(invalid["inserted"], true);
    let invalid_round = json_response(
        &get(server.address, &format!("/api/v4/tasks/{TASK}/requests/3")),
        200,
    );
    assert_eq!(invalid_round["data"]["degraded"], true);
    assert_eq!(invalid_round["data"]["messages"], json!([]));
    let partial = json_response(
        &get(
            server.address,
            &format!("/api/v4/tasks/conv-wire/{CONVERSATION}"),
        ),
        200,
    );
    assert_eq!(partial["data"]["coverage"], "partial");
    assert_eq!(partial["data"]["readError"], true);
    assert_eq!(partial["data"]["messages"], json!([]));
    assert_eq!(partial["data"]["turns"][0]["turnId"], turn);
    let earlier = json_response(
        &get(server.address, &format!("/api/v4/tasks/{TASK}/requests/2")),
        200,
    );
    assert_eq!(
        earlier["data"]["messages"][1]["content"],
        "Wire continuation"
    );

    let record_snapshot =
        |sequence, round, fields: Value, seed: &mut dyn FnMut(&str, Value, &str) -> Value| {
            let mut event = json!({"type":"messages_snapshot","roundNum":round,"kind":"request"});
            event
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            seed(
                "event.append",
                json!({"user_id":1,"task_id":TASK,"sequence":sequence,"event":event}),
                &format!("wire-lineage-{sequence}"),
            )
        };
    record_snapshot(
        4,
        4,
        json!({
            "prefixLen":3,"newMessages":[{"role":"assistant","content":"Dependent delta"}],
            "messageCount":4,
        }),
        &mut seed,
    );
    let dependent = json_response(
        &get(server.address, &format!("/api/v4/tasks/{TASK}/requests/4")),
        200,
    );
    assert_eq!(dependent["data"]["degraded"], true);
    assert_eq!(dependent["data"]["messages"], json!([]));

    record_snapshot(
        5,
        5,
        json!({
            "messages":[{"role":"user","content":"New baseline"}],
            "toolsHash":"registered-tools",
            "tools":[{"type":"function","function":{"name":"local_fixture"}}],
        }),
        &mut seed,
    );
    record_snapshot(
        6,
        6,
        json!({
            "prefixLen":1,"deltaMessages":[{"role":"assistant","content":"Recovered history"}],
            "messageCount":2,"toolsHash":"registered-tools",
        }),
        &mut seed,
    );
    let recovered = json_response(
        &get(server.address, &format!("/api/v4/tasks/{TASK}/requests/6")),
        200,
    );
    assert_eq!(
        recovered["data"]["messages"][1]["content"],
        "Recovered history"
    );
    assert_eq!(
        recovered["data"]["tools"][0]["function"]["name"],
        "local_fixture"
    );
    assert_eq!(recovered["data"]["degraded"], Value::Null);
    record_snapshot(
        7,
        7,
        json!({
            "prefixLen":2,"newMessages":[],"messageCount":2,
            "tools":[{"type":"function","function":{"name":"replacement_fixture"}}],
        }),
        &mut seed,
    );
    let inline_tools = json_response(
        &get(server.address, &format!("/api/v4/tasks/{TASK}/requests/7")),
        200,
    );
    assert_eq!(
        inline_tools["data"]["tools"][0]["function"]["name"],
        "replacement_fixture"
    );
    json_response(
        &get(
            server.address,
            "/api/v4/tasks/conv-wire/missing-conversation",
        ),
        404,
    );
}

#[test]
fn sqlite_flow_trace_reads_an_active_worker_checkpoint() {
    verify_active_flow_trace(true);
}

#[test]
fn tofudb_flow_trace_reads_an_active_worker_checkpoint() {
    verify_active_flow_trace(false);
}

fn verify_active_flow_trace(sqlite: bool) {
    const TASK: &str = "active-flow-checkpoint";
    let root = scratch(if sqlite {
        "sqlite-flow-trace"
    } else {
        "tofudb-flow-trace"
    });
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let port = if let Some(sql) = &sql {
        sql.authority.port
    } else {
        native.as_ref().unwrap().address.port()
    };
    let mut connection = json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":1});
    if sqlite {
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["tenantId"] = json!(1);
    }
    let storage = swarm_dispatch::connect_authority(&root, &connection);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let seed = |operation: &str, payload: Value, command: &str| {
        storage
            .command(operation, payload.as_object(), Some(command), None)
            .unwrap()
    };
    assert_eq!(
        seed(
            "worker_job.enqueue",
            json!({
                "task_id":TASK,"task_kind":"conversation-attempt","user_id":1,
                "idempotency_key":TASK,"now_ms":now,"payload":{},
            }),
            "queue-active-flow"
        )["created"],
        true
    );
    let claim = seed(
        "worker_job.claim_next",
        json!({
            "user_id":1,"worker_id":"flow-trace-fixture","now_ms":now,"task_kinds":["conversation-attempt"],
        }),
        "claim-active-flow",
    );
    assert_eq!(claim["taskId"], TASK);
    let trace = json!([{"step":"review","brief":"Review the evidence","elapsedMs":42}]);
    let checkpoint = json!({
        "key":TASK,"expected_version":0,
        "value":{"user_id":1,"task_id":TASK,"status":"running",
                 "metadata":{"flowLabel":"Fixture Flow","flowTrace":trace}},
    });
    let saved = match &sql {
        Some(sql) => sql.seed(
            "task_results.checkpoint",
            checkpoint,
            "write-flow-checkpoint",
        ),
        None => seed(
            "task_results.checkpoint",
            checkpoint,
            "write-flow-checkpoint",
        ),
    };
    assert_eq!(saved["version"], 1);

    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let reply = json_response(
        &get(server.address, &format!("/api/v4/chat/flow-trace/{TASK}")),
        200,
    );
    assert_eq!(
        reply["data"],
        json!({"taskId":TASK,"flowLabel":"Fixture Flow","trace":trace})
    );
    json_response(
        &get(server.address, "/api/v4/chat/flow-trace/unknown-checkpoint"),
        404,
    );
}
