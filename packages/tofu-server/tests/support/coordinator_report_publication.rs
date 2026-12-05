//! The resident Coordinator must publish through the same authority the browser reads.
#![cfg(target_os = "linux")]
use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect, connect_authority, launch_server, read_request, send, MODEL};
use super::*;

const CONVERSATION: &str = "coordinator-native-report-publication";
const TITLE: &str = "Verified project checkpoint";
const MESSAGE: &str = "The staged prototype passed the scoped verification.";
const CALL: &str = "publish-report-fixture";

#[test]
fn sqlite_coordinator_tool_publishes_a_visible_report() {
    verify(true, true);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_coordinator_tool_publishes_a_visible_report() {
    verify(false, true);
}

#[test]
fn sqlite_coordinator_turn_reaches_the_model() {
    verify(true, false);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_coordinator_turn_reaches_the_model() {
    verify(false, false);
}

fn verify(sqlite: bool, publish: bool) {
    let root = scratch("coordinator-report-publication");
    let sql = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let (connection, client) = if let Some(sql) = &sql {
        let config = json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1});
        let client = connect_authority(&root, &config);
        (config, client)
    } else {
        connect(&root, native.as_ref().unwrap())
    };
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let project = project.to_str().unwrap();
    let seed = |operation, payload: Value, command| {
        if let Some(sql) = &sql {
            sql.seed(operation, payload, command)
        } else {
            client
                .command(operation, payload.as_object(), Some(command), None)
                .unwrap()
        }
    };
    seed(
        "conversation.create",
        json!({
            "conv_id":CONVERSATION,"user_id":1,"settings":{"projectPath":project},
        }),
        "report-coordinator-conversation",
    );
    let binding = tofu_project::dispatch_repo_ext::seg_key(project);
    seed(
        "record.put",
        json!({
            "namespace":"project.coordination.binding.v1","key":format!("1:{binding}"),
            "user_id":1,"expected_version":0,"value":{
                "user_id":1,"projectPath":project,"conversationId":CONVERSATION,
            },
        }),
        "report-coordinator-binding",
    );

    let provider = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = provider.local_addr().unwrap();
    let mut catalog = super::paper_podcast_reads::routing(address, false, 1);
    catalog["document"]["models"][0]["context_window"] = json!(32768);
    catalog["document"]["offerings"][0]["context_window"] = json!(32768);
    catalog["document"]["offerings"][0]["actual_pricing"] = json!({
        "input":0,"output":0,"cache_read":0,"cache_write":0,
        "currency":"USD","unit":"per_million_tokens",
    });
    client
        .command(
            "model_routing.commit",
            catalog.as_object(),
            Some("report-local-model"),
            None,
        )
        .unwrap();
    let initial = launch_server(&root, &connection, false);
    let path = format!("/api/v4/conversations/{CONVERSATION}/turns");
    let unrelated = root.join("unrelated-project");
    std::fs::create_dir(&unrelated).unwrap();
    let escaped = request_with_body(
        initial.address,
        "POST",
        &path,
        None,
        &json!({"commandId":"report-unrelated-project","message":"Attempt to change the workspace.",
            "config":{"model":MODEL,"projectPath":unrelated,"projectPaths":[unrelated]}}).to_string(),
    );
    assert!(escaped.starts_with("HTTP/1.1 403 "), "{escaped}");
    let forged = request_with_body(
        initial.address,
        "POST",
        &path,
        None,
        &json!({"commandId":"report-forged-binding","message":"Attempt to claim another binding.",
        "config":{"model":MODEL,"projectPath":project,"_coordinatorReportScope":{
            "owner":1,"projectPath":project,"coordinatorId":CONVERSATION,"bindingRevision":2,
        }}})
        .to_string(),
    );
    assert!(forged.starts_with("HTTP/1.1 403 "), "{forged}");
    let submitted = json_response(&request_with_body(
        initial.address, "POST", &path, None,
        &json!({"commandId":"report-coordinator-turn","message":"Publish the verified checkpoint.",
            "config":{"model":MODEL,"projectPath":project,"projectPaths":[project],"readOnlyPaths":[]}}).to_string(),
    ), 200);
    let attempt = submitted["data"]["attempt"]["attemptId"].as_str().unwrap();
    drop(initial);

    let state = root.join("data/execution-service.json");
    let log = root.join("resident-report.stderr");
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .env_remove("TOFU_CHECKPOINT_MOCK")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log);
    let api = launch_server(&root, &connection, true);
    let (offer, observed) = mpsc::channel();
    let responder = thread::spawn(move || {
        let receive = || {
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let request = read_request(&mut wire);
            (wire, request)
        };
        let (mut wire, request) = receive();
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"] == "Publish the verified checkpoint."
                }),
            "{request}"
        );
        if !publish {
            send(
                &mut wire,
                json!({"content":"Project checkpoint verified.\n[END_TURN: done]"}),
                "stop",
            );
            offer.send(None).unwrap();
            return;
        }
        let arguments = json!({"title":TITLE,"message":MESSAGE,"kind":"progress"});
        send(
            &mut wire,
            json!({"tool_calls":[{"index":0,"id":CALL,"type":"function",
            "function":{"name":"report_to_user","arguments":arguments.to_string()}}]}),
            "tool_calls",
        );
        let (mut wire, request) = receive();
        let receipt = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == CALL)
            .map(|message| message["content"].clone());
        send(
            &mut wire,
            json!({"content":"Project checkpoint recorded.\n[END_TURN: done]"}),
            "stop",
        );
        offer.send(receipt).unwrap();
        let (mut wire, fresh) = receive();
        let messages = fresh["messages"].as_array().unwrap();
        assert!(
            messages.iter().any(|message| message["role"] == "user"
                && message["content"] == "Check the next project step."),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|message| message["role"] == "assistant"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("Project checkpoint recorded."))),
            "{messages:?}"
        );
        assert!(
            !messages.iter().any(|message| message["role"] == "assistant"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains(MESSAGE))),
            "{messages:?}"
        );
        send(
            &mut wire,
            json!({"content":"Next step verified.\n[END_TURN: done]"}),
            "stop",
        );
    });
    let receipt = observed
        .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
        .unwrap_or_else(|error| panic!("{error}\n{}", std::fs::read_to_string(&log).unwrap()));
    wait_for_resident_attempt(&client, attempt, &mut resident, &log);
    let settled =
        tofu_core_rs::engine::storage_v2::read_attempt(&client, 1, attempt, true).unwrap();
    assert_eq!(
        settled["config"]["_coordinatorReportScope"],
        json!({
            "owner":1,"projectPath":project,"coordinatorId":CONVERSATION,"bindingRevision":1,
        })
    );
    if !publish {
        responder.join().unwrap();
        let conversation_query =
            json!({"user_id":1,"conv_id":CONVERSATION,"derive_messages":false});
        let read_revision = || {
            client
                .query(
                    "conversation.get",
                    conversation_query.as_object(),
                    None,
                    None,
                )
                .unwrap()["metadata"]["rev"]
                .clone()
        };
        let revision = read_revision();
        seed(
            "record.put",
            json!({
                "namespace":"project.coordination.binding.v1","key":format!("1:{binding}"),
                "user_id":1,"expected_version":1,"value":{
                    "user_id":1,"projectPath":project,"conversationId":CONVERSATION,
                },
            }),
            "advance-coordinator-binding",
        );
        let stale = json!({
            "user_id":1,"conversation_id":CONVERSATION,"lane_id":"main",
            "input_actor":"human","output_actor":"assistant",
            "command_id":"stale-coordinator-turn","input_projection":{"content":"stale"},
            "dispatch_worker":true,"dispatch_mode":"conversation_executor",
            "expected_conversation_revision":revision,
            "dispatch_principal":settled["config"]["_conversationExecutionIdentity"]["principal"],
            "config":settled["config"],
        });
        let refusal = client
            .command(
                "turn.create_pair",
                stale.as_object(),
                Some("stale-coordinator-turn"),
                None,
            )
            .unwrap_err();
        assert_eq!(refusal.code, "database_conflict", "{refusal:?}");
        assert_eq!(read_revision(), revision);
        return;
    }
    let encoded: String = project.bytes().map(|byte| format!("%{byte:02X}")).collect();
    let reports = json_response(
        &get(
            api.address,
            &format!("/api/v4/project/coordination/reports?path={encoded}"),
        ),
        200,
    );
    let receipt = receipt.expect("the model received the report tool receipt");
    let receipt: Value = serde_json::from_str(receipt.as_str().expect("tool receipt text"))
        .unwrap_or_else(|error| panic!("invalid report tool receipt {receipt}: {error}"));
    assert_eq!(receipt["published"], true, "{receipt}");
    assert_eq!(receipt["conversationId"], CONVERSATION, "{receipt}");
    assert_eq!(reports["data"]["latest"]["turnId"], receipt["turnId"]);
    assert_eq!(
        reports["data"]["latest"]["title"], TITLE,
        "receipt={receipt:?}, reports={reports}"
    );
    assert_eq!(
        reports["data"]["latest"]["content"],
        format!("{TITLE}\n\n{MESSAGE}")
    );
    assert_eq!(reports["data"]["unread"], true);
    drop(api);
    let cold_api = launch_server(&root, &connection, true);
    let reopened = json_response(
        &get(
            cold_api.address,
            &format!("/api/v4/project/coordination/reports?path={encoded}"),
        ),
        200,
    );
    assert_eq!(reopened["data"], reports["data"]);
    let followup = json_response(&request_with_body(
        cold_api.address, "POST", &path, None,
        &json!({"commandId":"report-coordinator-followup","message":"Check the next project step.",
            "parentTurnId":receipt["turnId"],"requireParentIsLaneTail":true,
            "config":{"model":MODEL,"projectPath":project,"projectPaths":[project]}}).to_string(),
    ), 200);
    assert_eq!(
        followup["data"]["submittedTurn"]["parentTurnId"],
        receipt["turnId"]
    );
    let attempt = followup["data"]["attempt"]["attemptId"].as_str().unwrap();
    wait_for_resident_attempt(&client, attempt, &mut resident, &log);
    responder.join().unwrap();
}
