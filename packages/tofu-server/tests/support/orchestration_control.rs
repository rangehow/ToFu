//! Run deterministic branching through the real HTTP and storage owners.
#![cfg(target_os = "linux")]

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const LIVE: &str = "/api/v4/orchestrations/run";
const DURABLE: &str = "/api/v4/orchestrations/tasks";

#[test]
fn sqlite_orchestration_control_follows_first_edge() {
    verify(true);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_control_follows_first_edge() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("orchestration-control-branch");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = if let Some(sql) = &sql {
        json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().address.port(),
            "token":TOKEN,"tenantId":1,"ownerId":1})
    };
    let start = |root, connection| {
        start_server_at_connection(root, connection, |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env_remove("TOFU_PROJECT_PATH");
        })
    };
    let server = start(root.clone(), connection.clone());

    let definition = json!({
        "schema":"tofu.orchestration/v1",
        "name":"First authored edge",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"choose","type":"control","kind":"branch","params":{}},
            {"id":"a-unused","type":"role","role":"worker","params":{"objective":"Never enter this role"}},
            {"id":"z-selected","type":"control","kind":"barrier"},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[
            {"from":"start","to":"choose"},{"from":"choose","to":"z-selected"},
            {"from":"choose","to":"a-unused"},{"from":"z-selected","to":"stop"},
            {"from":"a-unused","to":"stop"}
        ]
    });
    let input = "retain this first-edge context";
    let post = |path, graph: &Value| {
        request_with_body(
            server.address,
            "POST",
            path,
            None,
            &json!({"definition":graph,"input":input}).to_string(),
        )
    };
    let ephemeral = post(LIVE, &definition);
    let durable = post(DURABLE, &definition);
    assert!(
        ephemeral.starts_with("HTTP/1.1 200 ") && durable.starts_with("HTTP/1.1 201 "),
        "ephemeral start {ephemeral}\ndurable start {durable}"
    );
    let live = json_response(&ephemeral, 200);
    let durable = json_response(&durable, 201);
    let live_id = live["data"]["start"]["id"].as_str().unwrap();
    let run_id = durable["data"]["start"]["id"].as_str().unwrap();
    assert_eq!(live["data"]["start"]["kind"], "ephemeral");
    assert_eq!(durable["data"]["start"]["kind"], "durable");

    let live_poll = json_response(&get(server.address, &format!("{LIVE}/poll/{live_id}")), 200);
    let live_poll = &live_poll["data"];
    assert_eq!(live_poll["status"], "done");
    assert_eq!(live_poll["result"]["final"], input);
    let run_detail = json_response(&get(server.address, &format!("{DURABLE}/{run_id}")), 200);
    assert_eq!(run_detail["data"]["run"]["status"], "done");
    assert_eq!(run_detail["data"]["run"]["final"], input);
    let durable_poll = json_response(
        &get(server.address, &format!("{DURABLE}/{run_id}/events")),
        200,
    );
    let durable_poll = &durable_poll["data"];
    for events in [&live_poll["events"], &durable_poll["events"]] {
        let events = events.as_array().unwrap();
        let picks = events
            .iter()
            .filter(|event| event["type"] == "branch_pick")
            .collect::<Vec<_>>();
        assert_eq!(picks.len(), 1, "{events:?}");
        assert_eq!(picks[0]["node_id"], "choose");
        assert_eq!(picks[0]["chosen"], "z-selected");
        assert_eq!(picks[0]["options"], 2);
        assert_eq!(picks[0]["how"], "first-edge");
        let timeline = events
            .iter()
            .filter_map(|event| event["type"].as_str())
            .filter(|kind| {
                matches!(
                    *kind,
                    "flow_start" | "branch_pick" | "flow_complete" | "step_start"
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(timeline, ["flow_start", "branch_pick", "flow_complete"]);
    }

    let wrong_choice = json!({
        "run_id":"incorrect-control-choice","user_id":1,"tenant_id":"",
        "completed_control_flow":{
            "definition":definition,"final":input,"events":[
                {"type":"execution_journal_start"},
                {"type":"execution_journal_ready"},
                {"type":"flow_start"},
                {"type":"branch_pick","node_id":"choose","chosen":"a-unused","options":2,"how":"first-edge"},
                {"type":"flow_complete","lifecycle_status":"done","ok":true,"agents_run":0}
            ]
        }
    });
    if let Some(sql) = &sql {
        let error = sql
            .try_seed(
                "orchestration.run.create",
                wrong_choice,
                "incorrect-branch-choice",
            )
            .unwrap_err();
        assert!(
            error
                .message
                .contains("completed control flow requires its ordered events"),
            "{error:?}"
        );
    } else {
        let config = read_connection_file(&root.join("storage-connection.json")).unwrap();
        let client = StorageV2Client::new(config).unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let error = client
            .command(
                "orchestration.run.create",
                wrong_choice.as_object(),
                Some("incorrect-branch-choice"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_protocol_error");
    }

    let mut effect = definition.clone();
    effect["edges"].as_array_mut().unwrap().swap(1, 2);
    let mut classifier = definition.clone();
    classifier["nodes"][1]["params"] = json!({"classifier":"router"});
    let mut parallel = definition.clone();
    parallel["nodes"][1]["kind"] = json!("parallel");
    parallel["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"join","type":"control","kind":"barrier"}));
    parallel["edges"][3]["to"] = json!("join");
    parallel["edges"][4]["to"] = json!("join");
    parallel["edges"]
        .as_array_mut()
        .unwrap()
        .push(json!({"from":"join","to":"stop"}));
    let mut looping = definition.clone();
    looping["nodes"][1] = json!({"id":"choose","type":"control","kind":"loop","params":{
        "max_iterations":2,"stop_condition":"verdict:STOP","verifier":"critic"
    }});
    looping["nodes"].as_array_mut().unwrap().remove(2);
    looping["edges"][2]["to"] = json!("stop");
    looping["edges"][3]["to"] = json!("choose");
    looping["edges"].as_array_mut().unwrap().pop();
    for graph in [&effect, &classifier, &parallel, &looping] {
        for path in [LIVE, DURABLE] {
            let refusal = json_response(&post(path, graph), 501);
            assert_eq!(refusal["code"], "execution_operation_unsupported");
        }
    }
    if let Some(sql) = &sql {
        sql.execute_fixture_sql(concat!(
            "CREATE TRIGGER fail_control_terminal BEFORE INSERT ON orchestration_run_events ",
            "WHEN NEW.type='flow_complete' BEGIN SELECT RAISE(ABORT, 'fixture terminal failure'); END",
        ));
        let failed = post(DURABLE, &definition);
        sql.execute_fixture_sql("DROP TRIGGER fail_control_terminal");
        assert!(failed.starts_with("HTTP/1.1 500 "), "{failed}");
        let failed_run = sql
            .authority
            .seen
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(operation, payload)| {
                operation == "orchestration.run.create"
                    && payload.get("completed_control_flow").is_some()
            })
            .unwrap()
            .1["run_id"]
            .clone();
        let events = sql.query_fixture(
            "orchestration.event.page",
            json!({"run_id":failed_run,"user_id":1,"tenant_id":"","cursor":0}),
        );
        assert_eq!(events["events"], json!([]));
    }
    let list = json_response(&get(server.address, DURABLE), 200);
    assert_eq!(list["data"]["runs"].as_array().unwrap().len(), 1);

    drop(server);
    let restarted = start(root, connection);
    let reopened = json_response(
        &get(restarted.address, &format!("{DURABLE}/{run_id}/events")),
        200,
    );
    assert_eq!(reopened["data"]["events"], durable_poll["events"]);
    assert_eq!(reopened["data"]["status"], "done");
}
