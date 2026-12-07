//! Exercise retained plan acceptance through the selected store and resident.
use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::swarm_dispatch::{connect_authority, read_request, send};
use super::*;
use tofu_core_utils::turn_contracts::proposed_plan_document;
use tofu_core_rs::engine::storage_v2::read_turn_record;

#[test]
fn sqlite_retained_plan_executes_exact_handoff() {
    verify(true);
}

#[test]
#[ignore = "requires the standalone TofuDB authority"]
fn tofudb_retained_plan_executes_exact_handoff() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("retained-plan-execution");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let mut connection = json!({"host":"127.0.0.1","token":TOKEN,"ownerId":1});
    if let Some(sql) = &sql {
        connection["port"] = json!(sql.authority.port);
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["port"] = json!(native.as_ref().unwrap().address.port());
        connection["tenantId"] = json!(1);
    }
    let client = connect_authority(&root, &connection);
    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_PROJECT_PATH");
    });

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, requests) = mpsc::channel();
    let provider = thread::spawn(move || {
        for _ in 0..2 {
            let (wire, _) = listener.accept().unwrap();
            wire.set_read_timeout(Some(FIXTURE_STARTUP_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(wire);
            tx.send(read_request(&mut wire)).unwrap();
            send(
                &mut wire,
                json!({"content":"Completed the retained fixture plan."}),
                "stop",
            );
        }
    });
    let (mut resident, log) = start_plan_resident(&root, address);

    let store = |operation: &str, command: &str, body: Value| {
        client
            .command(operation, body.as_object(), Some(command), None)
            .unwrap()
    };
    for mode in ["current", "fresh"] {
        let conversation = format!("retained-execution-{mode}");
        let original = format!("fixture-history-{mode}");
        let plan_markdown = format!("Verify only the synthetic {mode} output.");
        let transcript = format!("<proposed_plan>\n{plan_markdown}\n</proposed_plan>");
        let proposed = proposed_plan_document(None, true, Some(&json!(transcript))).unwrap();
        store(
            "conversation.create",
            &format!("create-{mode}"),
            json!({
                "conv_id":conversation,"user_id":1,"settings":{"planMode":true,"model":"fixture"}
            }),
        );
        store(
            "turn.append_settled",
            &format!("input-{mode}"),
            json!({
                "conversation_id":conversation,"user_id":1,"command_id":format!("input-{mode}"),
                "actor":"human","projection":{"content":original},
            }),
        );
        let plan = store(
            "turn.append_settled",
            &format!("plan-{mode}"),
            json!({
                "conversation_id":conversation,"user_id":1,"command_id":format!("plan-{mode}"),
                "actor":"planner","projection":{"content":transcript,"proposedPlan":proposed},
            }),
        );
        let source = plan["turn"]["turnId"].as_str().unwrap();
        let retained = read_turn_record(&client, 1, &conversation, source).unwrap();
        assert_eq!(
            retained["projection"]["proposedPlan"], proposed,
            "{retained}"
        );
        let body = json!({
            "commandId":format!("execute-{mode}"), "expectedProjectionRevision":retained["projectionRevision"],
            "planId":proposed["planId"], "contextMode":mode,
            "config":{"model":"fixture","messages":[{"role":"user","content":"forged-history"}]},
        });
        let endpoint = format!("/api/v4/conversations/{conversation}/turns/{source}/plan/execute");
        let post = |endpoint: &str, body: &Value| {
            request_with_body(server.address, "POST", endpoint, None, &body.to_string())
        };
        if mode == "fresh" {
            let mut stale = body.clone();
            stale["planId"] = json!("not-the-retained-plan");
            json_response(&post(&endpoint, &stale), 409);
            stale["planId"] = body["planId"].clone();
            stale["expectedProjectionRevision"] =
                json!(retained["projectionRevision"].as_u64().unwrap() + 1);
            json_response(&post(&endpoint, &stale), 409);
        }
        let accepted = json_response(&post(&endpoint, &body), 200);
        let replay = json_response(&post(&endpoint, &body), 200);
        let accepted = &accepted["data"];
        let replay = &replay["data"];
        assert_eq!(
            replay["attempt"]["attemptId"],
            accepted["attempt"]["attemptId"]
        );
        assert_eq!(replay["idempotentReplay"], true, "{replay}");
        assert_eq!(accepted["submittedTurn"]["parentTurnId"], source);
        assert_eq!(
            accepted["submittedTurn"]["projection"]["planExecution"]["planText"],
            plan_markdown
        );
        assert_eq!(
            accepted["submittedTurn"]["projection"]["planExecution"]["contextMode"],
            mode
        );
        assert_eq!(accepted["turn"]["kind"], "plan_execution_result");
        let attempt = accepted["attempt"]["attemptId"].as_str().unwrap();
        wait_for_resident_attempt(&client, attempt, &mut resident, &log);
        let mut stale_tail = body.clone();
        stale_tail["commandId"] = json!(format!("{mode}-old-tail"));
        json_response(&post(&endpoint, &stale_tail), 409);
        let settings = client
            .query(
                "conversation.get",
                json!({"conv_id":conversation,"user_id":1,"include_messages":false}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert!(
            settings["settings"]["planMode"] == false
                || settings["metadata"]["settings"]["planMode"] == false,
            "{settings}"
        );
        let model_input =
            requests.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap()["messages"].to_string();
        assert!(
            model_input.contains("accepted_plan_json") && model_input.contains(&plan_markdown),
            "{model_input}"
        );
        assert_eq!(
            model_input.contains(&original),
            mode == "current",
            "{model_input}"
        );
        assert!(!model_input.contains("forged-history"), "{model_input}");
        assert_eq!(
            read_turn_record(&client, 1, &conversation, source).unwrap(),
            retained
        );
    }
    provider.join().unwrap();
}

pub(super) fn start_plan_resident(root: &Path, address: SocketAddr) -> (RunningServer, PathBuf) {
    start_plan_resident_with(&std::env::current_exe().unwrap(), root, address, "resident")
}

pub(super) fn start_plan_resident_with(
    executable: &Path,
    root: &Path,
    address: SocketAddr,
    name: &str,
) -> (RunningServer, PathBuf) {
    let state = root.join("data/execution-service.json");
    let log = root.join(format!("{name}.stderr"));
    let mut resident = RunningServer {
        child: Command::new(executable)
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_CHECKPOINT_MOCK", format!("http://{address}"))
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.to_path_buf(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log);

    (resident, log)
}
