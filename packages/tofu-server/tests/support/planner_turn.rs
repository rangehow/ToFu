//! Generate a proposal through the public API without admitting any tool.
use super::checkpoint_continue::wait_for_resident_attempt;
use super::knowledge_batch_upload::json_response;
use super::plan_execution::{start_plan_resident, start_plan_resident_with};
use super::swarm_dispatch::{connect_authority, read_request, send};
use super::*;
use tofu_core_rs::engine::storage_v2::{read_all_task_events, read_attempt, read_turn_record};

const PROPOSAL: &str =
    "<proposed_plan>\nCheck the synthetic report without changing files.\n</proposed_plan>";

#[test]
fn sqlite_managed_planner_proposes_without_tool_entry() {
    verify(true);
}

#[test]
#[ignore = "requires the standalone TofuDB authority"]
fn tofudb_managed_planner_proposes_without_tool_entry() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("managed-planner");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = match &sql {
        Some(sql) => json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "ownerId":1,"backend":"sqlite","protocol":"storage.v1"}),
        None => json!({"host":"127.0.0.1","port":native.as_ref().unwrap().address.port(),
            "token":TOKEN,"ownerId":1,"tenantId":1}),
    };
    let client = connect_authority(&root, &connection);
    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_PROJECT_PATH");
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, requests) = mpsc::channel();
    let marker = root.join("model-requested-write");
    let shell = format!("touch -- '{}'", marker.display());
    let old_resident = std::env::var_os("TOFU_PLANNER_BASELINE_RESIDENT").map(PathBuf::from);
    let old_resident_expected = old_resident.is_some();
    let provider = thread::spawn(move || {
        let cases = old_resident_expected
            .then_some("old-barrier")
            .into_iter()
            .chain(["propose", "unsolicited", "ordinary", "execute"]);
        for case in cases {
            let (wire, _) = listener.accept().unwrap();
            wire.set_read_timeout(Some(FIXTURE_STARTUP_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(wire);
            tx.send(read_request(&mut wire)).unwrap();
            if case == "old-barrier" {
                send(
                    &mut wire,
                    json!({"content":"Ordinary Turn from the older resident."}),
                    "stop",
                );
            } else if case == "unsolicited" {
                send(
                    &mut wire,
                    json!({"content":PROPOSAL,"tool_calls":[{
                        "index":0,"id":"fixture-write","type":"function","function":{
                            "name":"run_command","arguments":json!({"command":shell}).to_string(),
                        }
                    }]}),
                    "tool_calls",
                );
            } else if case == "execute" {
                send(
                    &mut wire,
                    json!({"content":"Executed only after the explicit decision."}),
                    "stop",
                );
            } else {
                send(&mut wire, json!({"content":PROPOSAL}), "stop");
            }
        }
    });
    let (mut resident, mut log) = match &old_resident {
        Some(executable) => start_plan_resident_with(executable, &root, address, "old-resident"),
        None => start_plan_resident(&root, address),
    };
    let post = |path: &str, body: Value| {
        let response = request_with_body(server.address, "POST", path, None, &body.to_string());
        assert!(!response.is_empty(), "{}", server.stderr.lock().unwrap());
        json_response(&response, 200)["data"].clone()
    };
    let submit = |name: &str, planning| {
        client
            .command(
                "conversation.create",
                json!({
                    "user_id":1,"conv_id":name,"settings":{"model":"fixture","planMode":planning},
                })
                .as_object(),
                Some(&format!("create-{name}")),
                None,
            )
            .unwrap();
        let mut config = json!({"model":"fixture","schedulerEnabled":true});
        if name != "managed-proposal" {
            config["planMode"] = json!(planning);
        }
        post(
            &format!("/api/v4/conversations/{name}/turns"),
            json!({
                "commandId":format!("submit-{name}"),"message":format!("Fixture request for {name}."),
                "config":config,
            }),
        )
    };

    let planned = submit("managed-proposal", true);
    assert_eq!(planned["turn"]["actor"], "planner");
    assert_eq!(planned["turn"]["kind"], "plan");
    assert!(planned["turn"]["projection"]["proposedPlan"].is_null());
    let attempt = planned["attempt"]["attemptId"].as_str().unwrap();
    let task = planned["attempt"]["taskId"].as_str().unwrap();
    let job = || {
        client
            .query(
                "worker_job.get",
                json!({"task_id":task,"user_id":1}).as_object(),
                None,
                None,
            )
            .unwrap()
    };
    assert_eq!(job()["taskKind"], "conversation-planner");
    if old_resident_expected {
        let barrier = submit("managed-old-barrier", false);
        let barrier_attempt = barrier["attempt"]["attemptId"].as_str().unwrap();
        wait_for_resident_attempt(&client, barrier_attempt, &mut resident, &log);
        let ordinary_wire = requests.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
        assert!(
            ordinary_wire["messages"]
                .to_string()
                .contains("managed-old-barrier"),
            "{ordinary_wire}"
        );
        assert_eq!(
            read_attempt(&client, 1, attempt, false).unwrap()["status"],
            "pending"
        );
        let waiting = job();
        assert_eq!(waiting["status"], "queued", "{waiting}");
        assert_eq!(waiting["claimOwner"], "", "{waiting}");
        drop(resident);
        (resident, log) = start_plan_resident(&root, address);
    }
    let admitted = read_attempt(&client, 1, attempt, true).unwrap();
    assert!(admitted["config"]["_conversationExecutionIdentity"]["capabilities"].is_null());
    wait_for_resident_attempt(&client, attempt, &mut resident, &log);
    let turn_id = planned["turn"]["turnId"].as_str().unwrap();
    let proposal = read_turn_record(&client, 1, "managed-proposal", turn_id).unwrap();
    assert_eq!(proposal["status"], "completed");
    let plan = &proposal["projection"]["proposedPlan"];
    assert_eq!(
        plan["text"], "Check the synthetic report without changing files.",
        "{proposal}"
    );
    assert!(plan["planId"].as_str().is_some());
    assert_no_tool_entry(&client, &planned);
    let wire = requests.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
    assert!(wire["tools"].as_array().is_none_or(Vec::is_empty), "{wire}");
    assert!(
        wire["messages"].to_string().contains("<proposed_plan>"),
        "{wire}"
    );

    let refused = submit("managed-refused", true);
    let attempt = refused["attempt"]["attemptId"].as_str().unwrap();
    let until = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let state = read_attempt(&client, 1, attempt, false).unwrap();
        if state["status"] == "failed" {
            break;
        }
        assert!(
            state["status"] != "completed" && Instant::now() < until,
            "{state}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert_no_tool_entry(&client, &refused);
    let refused_turn = read_turn_record(
        &client,
        1,
        "managed-refused",
        refused["turn"]["turnId"].as_str().unwrap(),
    )
    .unwrap();
    assert!(
        refused_turn["projection"]["proposedPlan"].is_null(),
        "{refused_turn}"
    );
    assert!(!marker.exists());
    let wire = requests.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
    assert!(wire["tools"].as_array().is_none_or(Vec::is_empty), "{wire}");

    let ordinary = submit("managed-ordinary", false);
    let attempt = ordinary["attempt"]["attemptId"].as_str().unwrap();
    wait_for_resident_attempt(&client, attempt, &mut resident, &log);
    let saved = read_turn_record(
        &client,
        1,
        "managed-ordinary",
        ordinary["turn"]["turnId"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(saved["actor"], "assistant");
    assert!(saved["projection"]["proposedPlan"].is_null(), "{saved}");
    requests.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();

    let execution = post(
        &format!("/api/v4/conversations/managed-proposal/turns/{turn_id}/plan/execute"),
        json!({
            "commandId":"approve-fixture-plan","planId":plan["planId"],"expectedProjectionRevision":proposal["projectionRevision"],
            "contextMode":"fresh","config":{"model":"fixture"},
        }),
    );
    wait_for_resident_attempt(
        &client,
        execution["attempt"]["attemptId"].as_str().unwrap(),
        &mut resident,
        &log,
    );
    let wire = requests.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
    assert!(
        wire["messages"].to_string().contains("accepted_plan_json"),
        "{wire}"
    );
    provider.join().unwrap();
    assert!(!marker.exists());
}

fn assert_no_tool_entry(client: &tofu_storage_client::StorageV2Client, outcome: &Value) {
    let task = outcome["attempt"]["taskId"].as_str().unwrap();
    let events = read_all_task_events(client, task).unwrap();
    assert!(
        events.iter().all(|row| {
            !matches!(
                row["event"]["type"].as_str(),
                Some("tool_start" | "tool_effect" | "human_guidance_request")
            )
        }),
        "{events:?}"
    );
}
