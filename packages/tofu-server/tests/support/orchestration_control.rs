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

#[test]
fn sqlite_orchestration_human_gate_follows_first_edge() {
    verify_human_gate(true);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_human_gate_follows_first_edge() {
    verify_human_gate(false);
}

fn verify_human_gate(sqlite: bool) {
    let root = scratch("orchestration-human-gate-branch");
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
        "schema":"tofu.orchestration/v1","name":"Review with first-edge routing",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"before","type":"control","kind":"branch"},
            {"id":"gate","type":"control","kind":"human","params":{"mode":"approve","timeout_sec":300}},
            {"id":"unused-before","type":"control","kind":"barrier"},
            {"id":"after","type":"control","kind":"branch"},
            {"id":"chosen","type":"control","kind":"barrier"},
            {"id":"unused-after","type":"control","kind":"barrier"},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[
            {"from":"start","to":"before"},{"from":"before","to":"gate"},
            {"from":"before","to":"unused-before"},{"from":"unused-before","to":"gate"},
            {"from":"gate","to":"after"},{"from":"after","to":"chosen"},
            {"from":"after","to":"unused-after"},{"from":"chosen","to":"stop"},
            {"from":"unused-after","to":"stop"}
        ]
    });
    let launch = |address, graph: &Value| {
        let run = json_response(
            &request_with_body(
                address,
                "POST",
                DURABLE,
                None,
                &json!({"definition":graph,"input":"review this"}).to_string(),
            ),
            201,
        );
        assert_eq!(run["data"]["start"]["kind"], "durable");
        run["data"]["start"]["id"].as_str().unwrap().to_owned()
    };
    let replay = |address, run_id: &str| {
        json_response(&get(address, &format!("{DURABLE}/{run_id}/events")), 200)["data"].clone()
    };
    let open_gate = |page: &Value| {
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["type"] == "human_request")
            .unwrap()
            .clone()
    };
    let answer = |address, mode, gate: &Value, response| {
        let body = if mode == "approve" {
            json!({"requestId":gate["request_id"], "approved":response})
        } else {
            json!({"requestId":gate["request_id"], "response":response})
        };
        request_with_body(
            address,
            "POST",
            &format!("{LIVE}/human-{mode}"),
            None,
            &body.to_string(),
        )
    };
    let timeline = |page: &Value| {
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|event| {
                let kind = event["type"].as_str()?;
                match kind {
                    "branch_pick" => Some(format!(
                        "{}:{}",
                        event["node_id"].as_str()?,
                        event["chosen"].as_str()?
                    )),
                    "human_request" | "human_resolved" | "flow_complete" => Some(kind.to_owned()),
                    _ => None,
                }
            })
            .collect::<Vec<_>>()
    };

    let approval = launch(server.address, &definition);
    let paused = replay(server.address, &approval);
    assert_eq!(paused["status"], "paused");
    assert_eq!(timeline(&paused), ["before:gate", "human_request"]);
    let gate = open_gate(&paused);
    drop(server);
    let server = start(root.clone(), connection.clone());
    assert_eq!(
        replay(server.address, &approval)["events"],
        paused["events"]
    );
    json_response(&answer(server.address, "approve", &gate, json!(true)), 200);
    let settled = replay(server.address, &approval);
    assert_eq!(settled["status"], "done");
    assert_eq!(
        timeline(&settled),
        [
            "before:gate",
            "human_request",
            "human_resolved",
            "after:chosen",
            "flow_complete",
        ]
    );
    drop(server);
    let server = start(root, connection);
    json_response(&answer(server.address, "approve", &gate, json!(true)), 200);
    json_response(&answer(server.address, "approve", &gate, json!(false)), 409);
    assert_eq!(
        replay(server.address, &approval)["events"],
        settled["events"]
    );

    let mut input = definition.clone();
    input["nodes"][1]["kind"] = json!("barrier");
    input["nodes"][2]["params"]["mode"] = json!("input");
    input["nodes"].as_array_mut().unwrap().remove(3);
    input["edges"].as_array_mut().unwrap().drain(2..4);
    let input_run = launch(server.address, &input);
    let waiting = replay(server.address, &input_run);
    assert_eq!(timeline(&waiting), ["human_request"]);
    let gate = open_gate(&waiting);
    assert_eq!(gate["continuation"]["expires_at"], 0);
    json_response(
        &answer(server.address, "input", &gate, json!("The retained answer")),
        200,
    );
    let answered = replay(server.address, &input_run);
    assert_eq!(
        timeline(&answered),
        [
            "human_request",
            "human_resolved",
            "after:chosen",
            "flow_complete"
        ]
    );
    assert!(answered["run"]["final"]
        .as_str()
        .unwrap()
        .contains("The retained answer"));

    let mut expiry = definition.clone();
    expiry["nodes"][2]["params"]["timeout_sec"] = json!(if sqlite { 5 } else { 1 });
    let overdue = launch(server.address, &expiry);
    let paused = replay(server.address, &overdue);
    let gate = open_gate(&paused);
    let deadline = Duration::from_secs_f64(gate["continuation"]["expires_at"].as_f64().unwrap());
    let await_deadline = || {
        if let Some(remaining) = deadline.checked_sub(std::time::UNIX_EPOCH.elapsed().unwrap()) {
            thread::sleep(remaining + Duration::from_millis(10));
        }
    };
    if let Some(sql) = &sql {
        let (arrived, reached) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *sql.authority.pause.lock().unwrap() = Some(PausedStorageCommand {
            operation: "orchestration.run.update_status",
            kind: None,
            disconnect: false,
            arrived,
            release: released,
        });
        thread::scope(|scope| {
            let approval = scope.spawn(|| answer(server.address, "approve", &gate, json!(true)));
            reached.recv_timeout(Duration::from_secs(5)).unwrap();
            let seen = sql.authority.seen.lock().unwrap();
            assert!(seen.iter().any(|(operation, body)| {
                operation == "orchestration.run.update_status"
                    && body["run_id"] == overdue
                    && body["native_human_gate_decision"]["events"][1]["resolution"] == "approved"
                    && body["native_human_gate_decision"]["events"][2]["chosen"] == "chosen"
            }));
            drop(seen);
            await_deadline();
            release.send(()).unwrap();
            json_response(&approval.join().unwrap(), 409);
        });
    } else {
        await_deadline();
    }
    let cancelled = replay(server.address, &overdue);
    assert_eq!(cancelled["status"], "aborted");
    assert_eq!(
        timeline(&cancelled),
        [
            "before:gate",
            "human_request",
            "human_resolved",
            "flow_complete"
        ]
    );
    assert!(cancelled["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| event["type"] == "human_resolved" && event["continuation_expired"] == true));
    json_response(&answer(server.address, "approve", &gate, json!(true)), 409);

    let stopped = launch(server.address, &definition);
    let paused = replay(server.address, &stopped);
    assert_eq!(paused["status"], "paused");
    json_response(
        &request_with_body(
            server.address,
            "POST",
            &format!("{DURABLE}/{stopped}/abort"),
            None,
            "{}",
        ),
        200,
    );
    let stopped = replay(server.address, &stopped);
    assert_eq!(stopped["status"], "aborted");
    assert_eq!(
        timeline(&stopped),
        [
            "before:gate",
            "human_request",
            "human_resolved",
            "flow_complete"
        ]
    );

    let mut effect = definition;
    effect["nodes"][5] = json!({"id":"chosen","type":"role","role":"worker"});
    let denied = json_response(
        &request_with_body(
            server.address,
            "POST",
            DURABLE,
            None,
            &json!({"definition":effect}).to_string(),
        ),
        501,
    );
    assert_eq!(denied["code"], "execution_operation_unsupported");
}

#[test]
fn sqlite_orchestration_inline_control_branches_within_subflow() {
    verify_inline_branch(true);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_inline_control_branches_within_subflow() {
    verify_inline_branch(false);
}

fn verify_inline_branch(sqlite: bool) {
    let root = scratch("orchestration-inline-control-branch");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = if let Some(sql) = &sql {
        json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().address.port(),
            "token":TOKEN,"tenantId":1,"ownerId":1})
    };
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_PROJECT_PATH");
    });
    let child = json!({
        "schema":"tofu.orchestration/v1","name":"Inline rule",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"select","type":"control","kind":"branch"},
            {"id":"z-chosen","type":"control","kind":"barrier"},
            {"id":"a-other","type":"control","kind":"barrier"},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[
            {"from":"start","to":"select"},{"from":"select","to":"z-chosen"},
            {"from":"select","to":"a-other"},{"from":"z-chosen","to":"stop"},
            {"from":"a-other","to":"stop"}
        ]
    });
    let definition = json!({
        "schema":"tofu.orchestration/v1","name":"Run inline rule",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"child","type":"subflow","params":{"scope":"inline","definition":child}},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"child"},{"from":"child","to":"stop"}]
    });
    let post = |path, graph: &Value| {
        request_with_body(
            server.address,
            "POST",
            path,
            None,
            &json!({"definition":graph,"input":"retain me"}).to_string(),
        )
    };
    let check = |graph: &Value, branch, chosen| {
        let live = post(LIVE, graph);
        let durable = post(DURABLE, graph);
        assert!(
            live.starts_with("HTTP/1.1 200 ") && durable.starts_with("HTTP/1.1 201 "),
            "ephemeral start {live}\ndurable start {durable}"
        );
        let live = json_response(&live, 200);
        let run = json_response(&durable, 201);
        let live_id = live["data"]["start"]["id"].as_str().unwrap();
        let run_id = run["data"]["start"]["id"].as_str().unwrap();
        let live = json_response(&get(server.address, &format!("{LIVE}/poll/{live_id}")), 200);
        let persisted = json_response(
            &get(server.address, &format!("{DURABLE}/{run_id}/events")),
            200,
        );
        let retained = &persisted["data"]["run"]["definition"];
        assert_eq!(retained["nodes"][1]["type"], "subflow");
        assert_eq!(
            retained["nodes"][1]["params"]["definition"],
            graph["nodes"][1]["params"]["definition"]
        );
        assert_eq!(persisted["data"]["run"]["final"], "retain me");
        assert_eq!(live["data"]["result"]["final"], "retain me");
        for page in [&live["data"], &persisted["data"]] {
            let picks = page["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| event["type"] == "branch_pick")
                .collect::<Vec<_>>();
            assert_eq!(picks.len(), 1);
            assert_eq!(picks[0]["node_id"], branch);
            assert_eq!(picks[0]["chosen"], chosen);
            assert_eq!(picks[0]["options"], 2);
            assert_eq!(picks[0]["how"], "first-edge");
        }
    };
    check(&definition, "child/select", "child/z-chosen");

    let mut direct = definition;
    let inner = &mut direct["nodes"][1]["params"]["definition"];
    inner["edges"][2]["to"] = json!("stop");
    inner["edges"].as_array_mut().unwrap().pop();
    inner["nodes"].as_array_mut().unwrap().remove(3);
    let mut nested = json!({
        "schema":"tofu.orchestration/v1","name":"Nested inline rule",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"outer","type":"subflow","params":{"scope":"inline","definition":direct}},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"outer"},{"from":"outer","to":"stop"}]
    });
    check(&nested, "outer/child/select", "outer/child/z-chosen");
    nested["nodes"][1]["params"]["definition"]["nodes"][1]["params"]["definition"]["edges"]
        .as_array_mut()
        .unwrap()
        .swap(1, 2);
    check(&nested, "outer/child/select", "stop");

    let omitted_pick = json!({
        "run_id":"inline-omitted-pick","user_id":1,"tenant_id":"",
        "completed_control_flow":{
            "definition":nested,"final":"retain me","events":[
                {"type":"execution_journal_start"},{"type":"execution_journal_ready"},
                {"type":"flow_start"},{"type":"flow_complete","lifecycle_status":"done","ok":true,"agents_run":0}
            ]
        }
    });
    if let Some(sql) = &sql {
        let error = sql
            .try_seed(
                "orchestration.run.create",
                omitted_pick,
                "inline-omitted-pick",
            )
            .unwrap_err();
        assert!(
            error
                .message
                .contains("completed control flow requires its ordered events"),
            "{error:?}"
        );
    } else {
        let config = read_connection_file(
            &server
                .data_dir
                .parent()
                .unwrap()
                .join("storage-connection.json"),
        )
        .unwrap();
        let client = StorageV2Client::new(config).unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let error = client
            .command(
                "orchestration.run.create",
                omitted_pick.as_object(),
                Some("inline-omitted-pick"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_protocol_error");
    }

    let mut classified = nested.clone();
    classified["nodes"][1]["params"]["definition"]["nodes"][1]["params"]["definition"]["nodes"]
        [1]["params"] = json!({"classifier":"router"});
    let mut isolated = nested;
    isolated["nodes"][1]["params"]["scope"] = json!("isolated");
    for graph in [&classified, &isolated] {
        for endpoint in [LIVE, DURABLE] {
            assert_eq!(
                json_response(&post(endpoint, graph), 501)["code"],
                "execution_operation_unsupported"
            );
        }
    }
    let runs = json_response(&get(server.address, DURABLE), 200);
    assert_eq!(runs["data"]["runs"].as_array().unwrap().len(), 3);
}

#[test]
fn sqlite_orchestration_parallel_control_retains_branch_context() {
    verify_parallel_control(true, ForkLayout::Single);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_parallel_control_retains_branch_context() {
    verify_parallel_control(false, ForkLayout::Single);
}

#[test]
fn sqlite_orchestration_sequential_parallel_regions_keep_order_and_context() {
    verify_parallel_control(true, ForkLayout::Sequential);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_sequential_parallel_regions_keep_order_and_context() {
    verify_parallel_control(false, ForkLayout::Sequential);
}

#[test]
fn sqlite_orchestration_enclosed_parallel_keeps_inner_context_and_order() {
    verify_parallel_control(true, ForkLayout::Nested);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_enclosed_parallel_keeps_inner_context_and_order() {
    verify_parallel_control(false, ForkLayout::Nested);
}

#[test]
fn sqlite_orchestration_sibling_inner_forks_replay_in_authored_arm_order() {
    verify_parallel_control(true, ForkLayout::Siblings);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_sibling_inner_forks_replay_in_authored_arm_order() {
    verify_parallel_control(false, ForkLayout::Siblings);
}

#[test]
fn sqlite_orchestration_sequential_inner_forks_replay_within_one_arm() {
    verify_parallel_control(true, ForkLayout::InnerSequence);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_sequential_inner_forks_replay_within_one_arm() {
    verify_parallel_control(false, ForkLayout::InnerSequence);
}

#[derive(PartialEq, Eq)]
enum ForkLayout {
    Single,
    Sequential,
    Nested,
    Siblings,
    InnerSequence,
}

fn enclose_second_fork(definition: &mut Value) {
    for edge in definition["edges"].as_array_mut().unwrap() {
        if edge["from"] == "z-right" {
            edge["to"] = json!("fork");
        } else if edge["from"] == "join" {
            edge["to"] = json!("z-join");
        } else if edge["from"] == "z-join" {
            edge["to"] = json!("stop");
        }
    }
}

fn verify_parallel_control(sqlite: bool, layout: ForkLayout) {
    let multiple = layout != ForkLayout::Single;
    let enclosed = matches!(
        layout,
        ForkLayout::Nested | ForkLayout::Siblings | ForkLayout::InnerSequence
    );
    let root = scratch("orchestration-parallel-control");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = |sql: Option<&manual_compaction_sql::Sidecar>,
                      native: Option<&RunningServer>| {
        if let Some(sql) = sql {
            json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
        } else {
            json!({"host":"127.0.0.1","port":native.unwrap().address.port(),
            "token":TOKEN,"tenantId":1,"ownerId":1})
        }
    };
    let start = |root, connection| {
        start_server_at_connection(root, connection, |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env_remove("TOFU_PROJECT_PATH");
        })
    };
    let server = start(root.clone(), connection(sql.as_ref(), native.as_ref()));
    let mut definition = json!({
        "schema":"tofu.orchestration/v1","name":"Pure fork with common barrier",
        "nodes":[
            {"id":"start","type":"control","kind":"start","params":{"seed":"seeded context"}},
            {"id":"fork","type":"control","kind":"parallel"},
            {"id":"left","type":"control","kind":"barrier"},
            {"id":"right","type":"control","kind":"barrier"},
            {"id":"join","type":"control","kind":"barrier"},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[
            {"from":"start","to":"fork"},
            {"from":"fork","to":"left"},{"from":"fork","to":"right"},
            {"from":"left","to":"join"},{"from":"right","to":"join"},
            {"from":"join","to":"stop"}
        ]
    });
    let forks = if multiple {
        definition["name"] = json!("Two independent parallel regions");
        definition["nodes"].as_array_mut().unwrap().extend([
            json!({"id":"z-fork","type":"control","kind":"parallel"}),
            json!({"id":"z-left","type":"control","kind":"barrier"}),
            json!({"id":"z-middle","type":"control","kind":"barrier"}),
            json!({"id":"z-right","type":"control","kind":"barrier"}),
            json!({"id":"z-join","type":"control","kind":"barrier"}),
        ]);
        definition["edges"][0]["to"] = json!("z-fork");
        definition["edges"].as_array_mut().unwrap().extend([
            json!({"from":"z-fork","to":"z-right"}),
            json!({"from":"z-fork","to":"z-middle"}),
            json!({"from":"z-fork","to":"z-left"}),
            json!({"from":"z-right","to":"z-join"}),
            json!({"from":"z-middle","to":"z-join"}),
            json!({"from":"z-left","to":"z-join"}),
            json!({"from":"z-join","to":"fork"}),
        ]);
        if enclosed {
            definition["name"] = json!("Enclosed parallel region");
            enclose_second_fork(&mut definition);
        }
        let mut forks = vec![("z-fork", 3), ("fork", 2)];
        if matches!(layout, ForkLayout::Siblings | ForkLayout::InnerSequence) {
            definition["name"] = json!("Independent nested regions in sibling arms");
            definition["nodes"].as_array_mut().unwrap().extend([
                json!({"id":"m-fork","type":"control","kind":"parallel"}),
                json!({"id":"m-left","type":"control","kind":"barrier"}),
                json!({"id":"m-right","type":"control","kind":"barrier"}),
                json!({"id":"m-third","type":"control","kind":"barrier"}),
                json!({"id":"m-join","type":"control","kind":"barrier"}),
            ]);
            let edges = definition["edges"].as_array_mut().unwrap();
            edges
                .iter_mut()
                .find(|edge| edge["from"] == "z-middle")
                .unwrap()["to"] = json!("m-fork");
            for arm in ["m-left", "m-right", "m-third"] {
                edges.push(json!({"from":"m-fork","to":arm}));
                edges.push(json!({"from":arm,"to":"m-join"}));
            }
            edges.push(json!({"from":"m-join","to":"z-join"}));
            if layout == ForkLayout::InnerSequence {
                definition["name"] = json!("Sequential nested regions in the same arm");
                let edges = definition["edges"].as_array_mut().unwrap();
                edges
                    .iter_mut()
                    .find(|edge| edge["from"] == "z-middle")
                    .unwrap()["to"] = json!("z-join");
                edges
                    .iter_mut()
                    .find(|edge| edge["from"] == "join")
                    .unwrap()["to"] = json!("m-fork");
            }
            forks.push(("m-fork", 3));
        }
        forks
    } else {
        vec![("fork", 2)]
    };
    let copies = match layout {
        ForkLayout::Single => 3,
        ForkLayout::Sequential => 12,
        ForkLayout::Nested => 6,
        ForkLayout::Siblings => 9,
        ForkLayout::InnerSequence => 15,
    };
    let post = |path: &str, graph: &Value, input: &str| {
        request_with_body(
            server.address,
            "POST",
            path,
            None,
            &json!({"definition":graph,"input":input}).to_string(),
        )
    };
    let validation = json_response(
        &post("/api/v4/orchestrations/validate", &definition, ""),
        200,
    );
    assert_eq!(validation["data"]["valid"], true, "{validation}");
    let verify = |graph: &Value, input: &str, expected: &str, expected_forks: &[(&str, usize)]| {
        let live = post(LIVE, graph, input);
        let durable = post(DURABLE, graph, input);
        assert!(
            live.starts_with("HTTP/1.1 200 ") && durable.starts_with("HTTP/1.1 201 "),
            "ephemeral start {live}\ndurable start {durable}"
        );
        let live = json_response(&live, 200);
        let run = json_response(&durable, 201);
        let live_id = live["data"]["start"]["id"].as_str().unwrap();
        let run_id = run["data"]["start"]["id"].as_str().unwrap();
        let live = json_response(&get(server.address, &format!("{LIVE}/poll/{live_id}")), 200);
        let persisted = json_response(
            &get(server.address, &format!("{DURABLE}/{run_id}/events")),
            200,
        );
        assert_eq!(persisted["data"]["run"]["final"], expected);
        assert_eq!(live["data"]["result"]["final"], expected);
        for page in [&live["data"], &persisted["data"]] {
            assert_eq!(page["status"], "done");
            let events = page["events"].as_array().unwrap();
            let timeline = events
                .iter()
                .filter_map(|event| event["type"].as_str())
                .filter(|kind| {
                    matches!(
                        *kind,
                        "flow_start" | "parallel_start" | "flow_complete" | "step_start"
                    )
                })
                .collect::<Vec<_>>();
            let expected_timeline = std::iter::once("flow_start")
                .chain(std::iter::repeat_n("parallel_start", expected_forks.len()))
                .chain(std::iter::once("flow_complete"))
                .collect::<Vec<_>>();
            assert_eq!(timeline, expected_timeline);
            let selected = events
                .iter()
                .filter(|event| event["type"] == "parallel_start")
                .map(|event| {
                    (
                        event["node_id"].as_str().unwrap(),
                        event["branches"].as_u64().unwrap() as usize,
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(selected, expected_forks);
        }
        (run_id.to_owned(), persisted["data"].clone())
    };

    let expected = vec!["shared context"; copies].join("\n\n");
    let (run_id, persisted) = verify(&definition, "shared context", &expected, &forks);
    let mut reordered = definition.clone();
    let mut reordered_forks = forks.clone();
    if enclosed {
        let edges = reordered["edges"].as_array_mut().unwrap();
        let arms: Vec<_> = edges
            .iter()
            .enumerate()
            .filter_map(|(index, edge)| (edge["from"] == "z-fork").then_some(index))
            .collect();
        if layout == ForkLayout::Siblings {
            edges.swap(arms[0], arms[1]);
            reordered_forks.swap(1, 2);
        } else if layout == ForkLayout::InnerSequence {
            edges
                .iter_mut()
                .find(|edge| edge["from"] == "z-right")
                .unwrap()["to"] = json!("m-fork");
            edges
                .iter_mut()
                .find(|edge| edge["from"] == "m-join")
                .unwrap()["to"] = json!("fork");
            edges
                .iter_mut()
                .find(|edge| edge["from"] == "join")
                .unwrap()["to"] = json!("z-join");
            reordered_forks.swap(1, 2);
        } else {
            edges.swap(arms[0], arms[2]);
        }
    }
    verify(
        &reordered,
        " ",
        &vec!["seeded context"; copies].join("\n\n"),
        &reordered_forks,
    );

    let mut effect = definition.clone();
    effect["nodes"][2] = json!({"id":"left","type":"role","role":"worker"});
    let removed_join = if layout == ForkLayout::InnerSequence {
        "m-join"
    } else {
        "join"
    };
    let mut without_join = definition.clone();
    without_join["nodes"]
        .as_array_mut()
        .unwrap()
        .retain(|node| node["id"] != removed_join);
    let edges = without_join["edges"].as_array_mut().unwrap();
    edges.retain(|edge| edge["from"] != removed_join);
    for edge in edges.iter_mut().filter(|edge| edge["to"] == removed_join) {
        edge["to"] = if enclosed {
            json!("z-join")
        } else {
            json!("stop")
        };
    }
    let mut unsupported = vec![effect, without_join];
    if multiple {
        let mut crossing = definition.clone();
        if layout == ForkLayout::Sequential {
            enclose_second_fork(&mut crossing);
        }
        let sibling = crossing["edges"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|edge| edge["from"] == "z-left")
            .unwrap();
        sibling["to"] = json!("left");
        assert_eq!(
            json_response(&post("/api/v4/orchestrations/validate", &crossing, ""), 200)["data"]
                ["valid"],
            true
        );
        unsupported.push(crossing);
    }
    if layout == ForkLayout::Sequential {
        let mut oversized = definition.clone();
        for (fork, join) in [("z-fork", "z-join"), ("fork", "join")] {
            for index in 0..32 {
                let id = format!("{fork}-extra-{index}");
                oversized["nodes"].as_array_mut().unwrap().push(json!({
                    "id":id,"type":"control","kind":"barrier",
                }));
                oversized["edges"]
                    .as_array_mut()
                    .unwrap()
                    .extend([json!({"from":fork,"to":id}), json!({"from":id,"to":join})]);
            }
        }
        assert_eq!(
            json_response(
                &post("/api/v4/orchestrations/validate", &oversized, ""),
                200
            )["data"]["valid"],
            true
        );
        for path in [LIVE, DURABLE] {
            assert_eq!(
                json_response(&post(path, &oversized, &"x".repeat(8000)), 501)["code"],
                "execution_operation_unsupported"
            );
        }
    }
    if layout == ForkLayout::InnerSequence {
        // Move the second fork before the first join, making it a third-level fork.
        let mut deeper = definition.clone();
        let edges = deeper["edges"].as_array_mut().unwrap();
        edges
            .iter_mut()
            .find(|edge| edge["from"] == "left")
            .unwrap()["to"] = json!("m-fork");
        edges
            .iter_mut()
            .find(|edge| edge["from"] == "join")
            .unwrap()["to"] = json!("z-join");
        edges
            .iter_mut()
            .find(|edge| edge["from"] == "m-join")
            .unwrap()["to"] = json!("join");
        assert_eq!(
            json_response(&post("/api/v4/orchestrations/validate", &deeper, ""), 200)["data"]
                ["valid"],
            true
        );
        assert_eq!(
            json_response(
                &post("/api/v4/orchestrations/validate", &unsupported[1], ""),
                200,
            )["data"]["valid"],
            true
        );
        unsupported.push(deeper);
    }
    for graph in &unsupported {
        for path in [LIVE, DURABLE] {
            assert_eq!(
                json_response(&post(path, graph, "shared context"), 501)["code"],
                "execution_operation_unsupported"
            );
        }
    }

    let events: Vec<_> = persisted["events"]
        .as_array()
        .unwrap()
        .iter()
        .cloned()
        .map(|mut event| {
            event.as_object_mut().unwrap().remove("seq");
            event
        })
        .collect();
    let mut wrong_output = json!({
        "run_id":"parallel-wrong-output","user_id":1,"tenant_id":"","input":"shared context",
        "completed_control_flow":{"definition":definition,"final":expected,"events":events},
    });
    let mut missing_fork = wrong_output.clone();
    missing_fork["run_id"] = json!("parallel-omitted-fork");
    let last_fork = 3 + forks.len() - 1;
    missing_fork["completed_control_flow"]["events"]
        .as_array_mut()
        .unwrap()
        .remove(last_fork);
    let mut wrong_events = Vec::new();
    if multiple {
        let mut reversed = wrong_output.clone();
        reversed["run_id"] = json!("parallel-reversed-forks");
        reversed["completed_control_flow"]["events"]
            .as_array_mut()
            .unwrap()
            .swap(last_fork - 1, last_fork);
        wrong_events.push(reversed);
        let mut altered = wrong_output.clone();
        altered["run_id"] = json!("parallel-wrong-final-branch-count");
        let wrong_count = forks.last().unwrap().1 + 1;
        altered["completed_control_flow"]["events"][last_fork]["branches"] = json!(wrong_count);
        wrong_events.push(altered);
    }
    wrong_output["completed_control_flow"]["final"] = match layout {
        ForkLayout::Siblings => json!(["shared context"; 48].join("\n\n")),
        ForkLayout::InnerSequence => json!(["shared context"; 9].join("\n\n")),
        ForkLayout::Nested => json!(["shared context"; 12].join("\n\n")),
        _ => json!("shared context"),
    };
    wrong_events.extend([wrong_output, missing_fork]);
    for proof in wrong_events {
        let command_id = proof["run_id"].as_str().unwrap().to_owned();
        if let Some(sql) = &sql {
            let error = sql
                .try_seed("orchestration.run.create", proof, &command_id)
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
                    proof.as_object(),
                    Some(&command_id),
                    None,
                )
                .unwrap_err();
            assert_eq!(error.code, "database_protocol_error");
        }
    }
    let runs = json_response(&get(server.address, DURABLE), 200);
    assert_eq!(runs["data"]["runs"].as_array().unwrap().len(), 2);

    if let Some(sql) = sql.as_ref().filter(|_| multiple) {
        let sequence = last_fork + 1;
        sql.execute_fixture_sql(&format!(
            "CREATE TRIGGER fail_last_parallel BEFORE INSERT ON orchestration_run_events \
             WHEN NEW.seq={sequence} AND NEW.type='parallel_start' \
             BEGIN SELECT RAISE(ABORT, 'fixture final fork failure'); END",
        ));
        let failure = post(DURABLE, &definition, "shared context");
        sql.execute_fixture_sql("DROP TRIGGER fail_last_parallel");
        assert!(failure.starts_with("HTTP/1.1 500 "), "{failure}");
        let failed = sql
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
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            get(server.address, &format!("{DURABLE}/{failed}/events")).starts_with("HTTP/1.1 404 ")
        );
    }

    drop(server);
    let (sql, native) = if multiple {
        drop(sql);
        drop(native);
        (
            sqlite.then(|| manual_compaction_sql::Sidecar::start(&root)),
            (!sqlite).then(|| serve_native_authority_for_owner(&root, 1, false)),
        )
    } else {
        (sql, native)
    };
    let server = start(root, connection(sql.as_ref(), native.as_ref()));
    let events_path = format!("{DURABLE}/{run_id}/events");
    let reopened = json_response(&get(server.address, &events_path), 200);
    assert_eq!(reopened["data"]["events"], persisted["events"]);
    assert_eq!(reopened["data"]["run"]["final"], expected);
    if multiple {
        let suffix = json_response(
            &get(server.address, &format!("{events_path}?cursor=5")),
            200,
        );
        assert_eq!(
            suffix["data"]["cursor"],
            json!({"requested":5,"next":5+forks.len(),"reset":false})
        );
        assert_eq!(
            suffix["data"]["events"].as_array().unwrap(),
            &persisted["events"].as_array().unwrap()[4..]
        );
        assert_eq!(suffix["data"]["events"][0]["node_id"], "fork");
    }
}

#[test]
fn sqlite_orchestration_passive_loop_keeps_incomplete_outcome() {
    verify_passive_loop(true, false, ForkPlacement::Absent);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_passive_loop_keeps_incomplete_outcome() {
    verify_passive_loop(false, false, ForkPlacement::Absent);
}

#[test]
fn sqlite_orchestration_passive_loop_selects_first_inner_branch() {
    verify_passive_loop(true, true, ForkPlacement::Absent);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_passive_loop_selects_first_inner_branch() {
    verify_passive_loop(false, true, ForkPlacement::Absent);
}

#[test]
fn sqlite_orchestration_passive_loop_then_parallel_joins_after_exhaustion() {
    verify_passive_loop(true, false, ForkPlacement::Exit);
    verify_passive_loop(true, true, ForkPlacement::Exit);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_passive_loop_then_parallel_joins_after_exhaustion() {
    verify_passive_loop(false, false, ForkPlacement::Exit);
    verify_passive_loop(false, true, ForkPlacement::Exit);
}

#[test]
fn sqlite_orchestration_passive_fork_before_loop_preserves_merged_input() {
    verify_passive_loop(true, false, ForkPlacement::Entry);
    verify_passive_loop(true, true, ForkPlacement::Entry);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_passive_fork_before_loop_preserves_merged_input() {
    verify_passive_loop(false, false, ForkPlacement::Entry);
    verify_passive_loop(false, true, ForkPlacement::Entry);
}

#[test]
fn sqlite_orchestration_passive_fork_joins_each_loop_iteration() {
    verify_passive_loop(true, false, ForkPlacement::Body);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_orchestration_passive_fork_joins_each_loop_iteration() {
    verify_passive_loop(false, false, ForkPlacement::Body);
}

#[derive(PartialEq, Eq)]
enum ForkPlacement {
    Absent,
    Entry,
    Body,
    Exit,
}

fn verify_passive_loop(sqlite: bool, inner_branch: bool, fork: ForkPlacement) {
    let has_fork = fork != ForkPlacement::Absent;
    let entry_fork = fork == ForkPlacement::Entry;
    let body_fork = fork == ForkPlacement::Body;
    let fork_end = if entry_fork || body_fork {
        "cycle"
    } else {
        "stop"
    };
    let root = scratch("orchestration-passive-loop");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = |sql: Option<&manual_compaction_sql::Sidecar>,
                      native: Option<&RunningServer>| {
        if let Some(sql) = sql {
            json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
                "backend":"sqlite","protocol":"storage.v1","ownerId":1})
        } else {
            json!({"host":"127.0.0.1","port":native.unwrap().address.port(),
                "token":TOKEN,"tenantId":1,"ownerId":1})
        }
    };
    let start = |root, connection| {
        start_server_at_connection(root, connection, |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env_remove("TOFU_PROJECT_PATH");
        })
    };
    let server = start(root.clone(), connection(sql.as_ref(), native.as_ref()));
    let mut definition = json!({
        "schema":"tofu.orchestration/v1","name":"Bounded passive loop",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"cycle","type":"control","kind":"loop","params":{
                "max_iterations":2,"stop_condition":"verdict:STOP","verifier":"none"
            }},
            {"id":"body","type":"control","kind":"barrier"},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[
            {"from":"start","to":"cycle"},{"from":"cycle","to":"stop"},
            {"from":"cycle","to":"body"},{"from":"body","to":"cycle","kind":"loop"}
        ]
    });
    if inner_branch {
        definition["nodes"][2]["kind"] = json!("branch");
        definition["nodes"].as_array_mut().unwrap().extend([
            json!({"id":"z-first","type":"control","kind":"barrier"}),
            json!({"id":"a-second","type":"control","kind":"barrier"}),
        ]);
        definition["edges"][3] = json!({"from":"body","to":"z-first"});
        definition["edges"].as_array_mut().unwrap().extend([
            json!({"from":"body","to":"a-second"}),
            json!({"from":"z-first","to":"cycle","kind":"loop"}),
            json!({"from":"a-second","to":"cycle","kind":"loop"}),
        ]);
    }
    if has_fork {
        definition["nodes"].as_array_mut().unwrap().extend([
            json!({"id":"fork","type":"control","kind":"parallel"}),
            json!({"id":"fork-left","type":"control","kind":"barrier"}),
            json!({"id":"fork-right","type":"control","kind":"barrier"}),
            json!({"id":"fork-join","type":"control","kind":"barrier"}),
        ]);
        let edge_before_fork = match fork {
            ForkPlacement::Entry => 0,
            ForkPlacement::Exit => 1,
            ForkPlacement::Body => 3,
            ForkPlacement::Absent => unreachable!("no fork"),
        };
        definition["edges"][edge_before_fork]["to"] = json!("fork");
        if body_fork {
            definition["edges"][edge_before_fork]
                .as_object_mut()
                .unwrap()
                .remove("kind");
        }
        let mut join = json!({"from":"fork-join","to":fork_end});
        if body_fork {
            join["kind"] = json!("loop");
        }
        definition["edges"].as_array_mut().unwrap().extend([
            json!({"from":"fork","to":"fork-left"}),
            json!({"from":"fork","to":"fork-right"}),
            json!({"from":"fork-left","to":"fork-join"}),
            json!({"from":"fork-right","to":"fork-join"}),
            join,
        ]);
    }
    let input = "preserve the passive loop context";
    let copies = match fork {
        ForkPlacement::Absent => 1,
        ForkPlacement::Entry | ForkPlacement::Exit => 3,
        ForkPlacement::Body => 9,
    };
    let expected_final = vec![input; copies].join("\n\n");
    let post = |path, payload: &Value| {
        request_with_body(server.address, "POST", path, None, &payload.to_string())
    };
    let validation = json_response(
        &post(
            "/api/v4/orchestrations/validate",
            &json!({
                "definition":definition
            }),
        ),
        200,
    );
    assert_eq!(validation["data"]["valid"], true, "{validation}");
    let payload = json!({"definition":definition,"input":input});
    let live = post(LIVE, &payload);
    let durable = post(DURABLE, &payload);
    assert!(
        live.starts_with("HTTP/1.1 200 ") && durable.starts_with("HTTP/1.1 201 "),
        "ephemeral start {live}\ndurable start {durable}"
    );
    let live = json_response(&live, 200);
    let durable = json_response(&durable, 201);
    let live_id = live["data"]["start"]["id"].as_str().unwrap();
    let run_id = durable["data"]["start"]["id"].as_str().unwrap();
    let live = json_response(&get(server.address, &format!("{LIVE}/poll/{live_id}")), 200);
    let events_path = format!("{DURABLE}/{run_id}/events");
    let durable = json_response(&get(server.address, &events_path), 200);
    let live = &live["data"];
    let durable = &durable["data"];
    assert_eq!(live["result"]["final"], expected_final);
    assert_eq!(
        live["result"]["loop_exits"],
        json!([
            {"node_id":"cycle","reason":"max_iterations","iterations":2}
        ])
    );
    assert_eq!(durable["run"]["final"], expected_final);
    assert_eq!(durable["run"]["outcome"], live["result"]["outcome"]);
    let outcome = &durable["run"]["outcome"];
    assert_eq!(outcome["category"], "incomplete");
    assert_eq!(outcome["stop_reason"], "max_iterations");
    assert_eq!(outcome["ok"], false);
    for page in [live, durable] {
        assert_eq!(page["status"], "error");
        assert_eq!(page["done"], true);
        let timeline: Vec<&str> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|event| event["type"].as_str())
            .filter(|kind| {
                matches!(
                    *kind,
                    "flow_start"
                        | "loop_start"
                        | "loop_iteration"
                        | "branch_pick"
                        | "parallel_start"
                        | "flow_complete"
                        | "step_start"
                )
            })
            .collect();
        let mut expected = vec!["flow_start"];
        if entry_fork {
            expected.push("parallel_start");
        }
        expected.push("loop_start");
        for _ in 0..2 {
            expected.push("loop_iteration");
            if inner_branch {
                expected.push("branch_pick");
            }
            if body_fork {
                expected.push("parallel_start");
            }
        }
        if fork == ForkPlacement::Exit {
            expected.push("parallel_start");
        }
        let fork_events: Vec<_> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "parallel_start")
            .collect();
        assert_eq!(
            fork_events.len(),
            if body_fork { 2 } else { usize::from(has_fork) }
        );
        for event in fork_events {
            assert_eq!(event["node_id"], "fork");
            assert_eq!(event["branches"], 2);
        }
        expected.push("flow_complete");
        assert_eq!(timeline, expected);
        if inner_branch {
            for pick in page["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| event["type"] == "branch_pick")
            {
                assert_eq!(pick["node_id"], "body");
                assert_eq!(pick["chosen"], "z-first");
                assert_eq!(pick["options"], 2);
                assert_eq!(pick["how"], "first-edge");
            }
        }
        let iterations: Vec<Value> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "loop_iteration")
            .map(|event| event["iteration"].clone())
            .collect();
        assert_eq!(iterations, [json!(1), json!(2)]);
    }

    let mut effect = definition.clone();
    effect["nodes"][2] = json!({"id":"body","type":"role","role":"worker"});
    for path in [LIVE, DURABLE] {
        let response = post(path, &json!({"definition":effect,"input":input}));
        assert_eq!(
            json_response(&response, 501)["code"],
            "execution_operation_unsupported"
        );
    }

    if inner_branch {
        let mut alternate_effect = definition.clone();
        alternate_effect["nodes"][5] = json!({"id":"a-second","type":"role","role":"worker"});
        let mut classifier = definition.clone();
        classifier["nodes"][2]["params"] = json!({"classifier":"critic"});
        let mut escaping = definition.clone();
        escaping["edges"][6] = json!({"from":"a-second","to":"stop"});
        for graph in [alternate_effect, classifier, escaping] {
            for path in [LIVE, DURABLE] {
                let response = post(path, &json!({"definition":graph,"input":input}));
                assert_eq!(
                    json_response(&response, 501)["code"],
                    "execution_operation_unsupported"
                );
            }
        }

        let mut reordered = definition.clone();
        let edges = reordered["edges"].as_array_mut().unwrap();
        edges.swap(3, 4);
        edges[5] = json!({"from":"z-first","to":"body-join"});
        edges[6] = json!({"from":"a-second","to":"body-join"});
        edges.push(json!({"from":"body-join","to":"cycle","kind":"loop"}));
        reordered["nodes"].as_array_mut().unwrap().push(json!({
            "id":"body-join","type":"control","kind":"barrier"
        }));
        let response = json_response(
            &post(DURABLE, &json!({"definition":reordered,"input":input})),
            201,
        );
        let reversed_id = response["data"]["start"]["id"].as_str().unwrap();
        let reversed = json_response(
            &get(server.address, &format!("{DURABLE}/{reversed_id}/events")),
            200,
        );
        let picks = reversed["data"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "branch_pick")
            .map(|event| event["chosen"].clone())
            .collect::<Vec<_>>();
        assert_eq!(picks, [json!("a-second"), json!("a-second")]);
    }

    if has_fork {
        let mut effect = definition.clone();
        let nodes = effect["nodes"].as_array_mut().unwrap();
        let arm = nodes
            .iter_mut()
            .find(|node| node["id"] == "fork-left")
            .unwrap();
        *arm = json!({"id":"fork-left","type":"role","role":"worker"});
        let mut implicit = definition.clone();
        implicit["nodes"]
            .as_array_mut()
            .unwrap()
            .retain(|node| node["id"] != "fork-join");
        let edges = implicit["edges"].as_array_mut().unwrap();
        edges.retain(|edge| edge["from"] != "fork-join");
        for edge in edges.iter_mut().filter(|edge| edge["to"] == "fork-join") {
            edge["to"] = json!(fork_end);
            if body_fork {
                edge["kind"] = json!("loop");
            }
        }
        for graph in [effect, implicit] {
            for path in [LIVE, DURABLE] {
                let response = post(path, &json!({"definition":graph,"input":input}));
                assert_eq!(
                    json_response(&response, 501)["code"],
                    "execution_operation_unsupported"
                );
            }
        }
    }

    if body_fork {
        let mut too_large = definition.clone();
        too_large["nodes"][1]["params"]["max_iterations"] = json!(12);
        for path in [LIVE, DURABLE] {
            let response = post(
                path,
                &json!({"definition":too_large,"input":"x".repeat(8000)}),
            );
            assert_eq!(
                json_response(&response, 501)["code"],
                "execution_operation_unsupported"
            );
        }
    }

    let mut evidence = json!({
        "run_id":"forged-loop-proof","user_id":1,"tenant_id":"","input":input,
        "completed_control_flow":{
            "definition":definition,"final":expected_final,"events":[
                {"type":"execution_journal_start"},{"type":"execution_journal_ready"},
                {"type":"flow_start","name":definition["name"],"nodes":definition["nodes"].as_array().unwrap().len()},
                {"type":"loop_start","node_id":"cycle","max_iterations":2,"planner":null},
                {"type":"loop_iteration","node_id":"cycle","iteration":1,"max":2},
                {"type":"loop_iteration","node_id":"cycle","iteration":2,"max":2},
                {"type":"flow_complete","status":"completed","agents_run":0,"ok":false,
                 "lifecycle_status":"error","stop_reason":"max_iterations",
                 "outcome_category":"incomplete","finish_reason":"incomplete","outcome":outcome}
            ]
        }
    });
    if inner_branch {
        let events = evidence["completed_control_flow"]["events"]
            .as_array_mut()
            .unwrap();
        for index in [5, 7] {
            events.insert(index, json!({
                "type":"branch_pick","node_id":"body","chosen":"z-first","options":2,"how":"first-edge"
            }));
        }
    }
    if has_fork {
        let events = evidence["completed_control_flow"]["events"]
            .as_array_mut()
            .unwrap();
        let parallel_event = json!({"type":"parallel_start","node_id":"fork","branches":2});
        if body_fork {
            events.insert(5, parallel_event.clone());
            events.insert(7, parallel_event);
        } else {
            events.insert(
                if entry_fork { 3 } else { events.len() - 1 },
                parallel_event,
            );
        }
    }
    let mut missing = evidence.clone();
    missing["completed_control_flow"]["events"]
        .as_array_mut()
        .unwrap()
        .remove(if entry_fork { 5 } else { 4 });
    let mut bad_outcome = evidence.clone();
    let finish = bad_outcome["completed_control_flow"]["events"]
        .as_array_mut()
        .unwrap()
        .last_mut()
        .unwrap();
    finish["lifecycle_status"] = json!("done");
    finish["ok"] = json!(true);
    let mut invalid_proofs = vec![
        ("missing-iteration", missing),
        ("false-success", bad_outcome),
    ];
    if inner_branch {
        let mut wrong_pick = evidence.clone();
        let second_pick = if entry_fork { 8 } else { 7 };
        wrong_pick["completed_control_flow"]["events"][second_pick]["chosen"] = json!("a-second");
        let mut missing_pick = evidence.clone();
        missing_pick["completed_control_flow"]["events"]
            .as_array_mut()
            .unwrap()
            .remove(second_pick);
        invalid_proofs.extend([
            ("wrong-branch", wrong_pick),
            ("missing-branch-pick", missing_pick),
        ]);
    }
    if has_fork {
        let mut wrong_fork = evidence.clone();
        let events = wrong_fork["completed_control_flow"]["events"]
            .as_array_mut()
            .unwrap();
        let event = events
            .iter_mut()
            .rfind(|event| event["type"] == "parallel_start")
            .unwrap();
        event["branches"] = json!(3);
        invalid_proofs.push(("wrong-fork-branches", wrong_fork));
        let mut wrong_order = evidence.clone();
        let events = wrong_order["completed_control_flow"]["events"]
            .as_array_mut()
            .unwrap();
        let fork = events
            .iter()
            .position(|event| event["type"] == "parallel_start")
            .unwrap();
        let adjacent = if entry_fork { fork + 1 } else { fork - 1 };
        events.swap(fork, adjacent);
        invalid_proofs.push(("wrong-fork-order", wrong_order));
        if body_fork {
            let mut missing_fork = evidence.clone();
            missing_fork["completed_control_flow"]["events"]
                .as_array_mut()
                .unwrap()
                .remove(7);
            invalid_proofs.push(("missing-second-fork", missing_fork));
            let mut merged_once = evidence.clone();
            merged_once["completed_control_flow"]["final"] = json!([input; 3].join("\n\n"));
            invalid_proofs.push(("wrong-merge-count", merged_once));
        }
    }
    evidence["completed_control_flow"]["final"] = json!("forged result");
    invalid_proofs.push(("wrong-final", evidence));
    for (name, mut evidence) in invalid_proofs {
        evidence["run_id"] = json!(name);
        if let Some(sql) = &sql {
            assert!(sql
                .try_seed("orchestration.run.create", evidence.clone(), name)
                .unwrap_err()
                .message
                .contains("completed control flow requires its ordered events"));
        } else {
            let config = read_connection_file(&root.join("storage-connection.json")).unwrap();
            let client = StorageV2Client::new(config).unwrap();
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            assert_eq!(
                client
                    .command(
                        "orchestration.run.create",
                        evidence.as_object(),
                        Some(name),
                        None
                    )
                    .unwrap_err()
                    .code,
                "database_protocol_error"
            );
        }
        assert!(
            get(server.address, &format!("{DURABLE}/{name}/events")).starts_with("HTTP/1.1 404 ")
        );
    }

    if !has_fork {
        let mut bypass = definition.clone();
        bypass["nodes"][1]["params"]["verifier"] = json!("critic");
        bypass["nodes"].as_array_mut().unwrap().push(json!({
            "id":"choose","type":"control","kind":"branch"
        }));
        bypass["edges"][0]["to"] = json!("choose");
        bypass["edges"].as_array_mut().unwrap().extend([
            json!({"from":"choose","to":"stop"}),
            json!({"from":"choose","to":"cycle"}),
        ]);
        for (path, status) in [(LIVE, 200), (DURABLE, 201)] {
            let response = post(path, &json!({"definition":bypass,"input":input}));
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "{response}"
            );
        }
    }

    if let Some(sql) = &sql {
        let event = if body_fork {
            "parallel_start"
        } else {
            "loop_iteration"
        };
        sql.execute_fixture_sql(&format!(
            "CREATE TRIGGER fail_control_loop BEFORE INSERT ON orchestration_run_events \
             WHEN NEW.type='{event}' BEGIN SELECT RAISE(ABORT, 'fixture loop failure'); END",
        ));
        let failed = post(DURABLE, &payload);
        sql.execute_fixture_sql("DROP TRIGGER fail_control_loop");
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
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            get(server.address, &format!("{DURABLE}/{failed_run}/events"))
                .starts_with("HTTP/1.1 404 ")
        );
    }

    drop(server);
    let (sql, native) = if has_fork {
        drop(sql);
        drop(native);
        (
            sqlite.then(|| manual_compaction_sql::Sidecar::start(&root)),
            (!sqlite).then(|| serve_native_authority_for_owner(&root, 1, false)),
        )
    } else {
        (sql, native)
    };
    let server = start(root, connection(sql.as_ref(), native.as_ref()));
    let reopened = json_response(&get(server.address, &events_path), 200);
    assert_eq!(reopened["data"]["events"], durable["events"]);
    assert_eq!(reopened["data"]["run"]["outcome"], outcome.clone());
    assert_eq!(reopened["data"]["run"]["final"], expected_final);
    if body_fork {
        let suffix = json_response(
            &get(server.address, &format!("{events_path}?cursor=6")),
            200,
        );
        assert_eq!(
            suffix["data"]["cursor"],
            json!({"requested":6,"next":10,"reset":false})
        );
        let suffix = suffix["data"]["events"].as_array().unwrap();
        assert_eq!(suffix, &durable["events"].as_array().unwrap()[5..]);
        assert_eq!(suffix[0]["type"], "parallel_start");
        assert_eq!(suffix[1]["iteration"], 2);
        assert_eq!(suffix[2]["type"], "parallel_start");
        assert_eq!(suffix[3]["type"], "flow_complete");
    }
}

#[test]
fn owned_orchestration_definitions_round_trip_through_both_authorities() {
    for sqlite in [true, false] {
        let root = scratch("orchestration-definitions");
        let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
        let native = (!sqlite).then(|| {
            let db = AuthorityDatabase::initialize(&root.join("authority")).unwrap();
            authority_with_database(Some(Arc::new(Mutex::new(db))))
        });
        let connection = if let Some(sql) = &sql {
            json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
                "backend":"sqlite","protocol":"storage.v1","ownerId":1})
        } else {
            json!({"host":"127.0.0.1","port":native.as_ref().unwrap().port,
                "token":TOKEN,"tenantId":1,"ownerId":1})
        };
        let server = start_server_at_connection(root, connection, |_, cmd| {
            cmd.env("TOFU_PROCESS_ROLE", "api");
        });
        let address = server.address;
        const COLLECTION: &str = "/api/v4/orchestrations";
        let mut graph = json!({
            "schema":"tofu.orchestration/v1","name":"Definition fixture",
            "nodes":[{"id":"start","type":"control","kind":"start"},
                     {"id":"stop","type":"control","kind":"stop"}],
            "edges":[{"from":"start","to":"stop"}],
        });
        let created = json_response(
            &request_with_body(
                address,
                "POST",
                COLLECTION,
                None,
                &json!({"id":"native-definition-roundtrip","definition":graph}).to_string(),
            ),
            201,
        );
        let id = created["data"]["id"].as_str().unwrap();
        let endpoint = format!("{COLLECTION}/{id}");
        let original = created["data"]["updatedAt"].as_i64().unwrap();
        let listed = json_response(&get(address, COLLECTION), 200);
        assert!(listed["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == id));
        assert_eq!(
            json_response(&get(address, &endpoint), 200)["data"]["definition"],
            graph
        );

        let conditional = |method, version, body: &str| {
            let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
            stream
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            write!(stream, "{method} {endpoint} HTTP/1.1\r\nHost: test\r\nIf-Match: \"{version}\"\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        };
        graph["name"] = json!("Updated definition fixture");
        let body = json!({"definition":graph}).to_string();
        let updated = json_response(&conditional("PUT", original, &body), 200);
        let current = updated["data"]["updatedAt"].as_i64().unwrap();
        assert!(current > original);
        json_response(&conditional("PUT", original, &body), 409);
        json_response(&conditional("DELETE", original, ""), 409);

        let run = json_response(
            &request_with_body(
                address,
                "POST",
                DURABLE,
                None,
                &json!({"id":id,"input":"stored definition input"}).to_string(),
            ),
            201,
        );
        let run_id = run["data"]["start"]["id"].as_str().unwrap();
        let settled = json_response(&get(address, &format!("{DURABLE}/{run_id}")), 200);
        assert_eq!(settled["data"]["run"]["final"], "stored definition input");
        assert_eq!(settled["data"]["run"]["name"], "Updated definition fixture");
        json_response(&conditional("DELETE", current, ""), 200);
        json_response(&get(address, &endpoint), 404);
    }
}
