//! Exercise bound Coordinator Attempt admission through the public route and real storage.
#![cfg(target_os = "linux")]

use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect, connect_authority, launch_server, read_request, send, MODEL};
use super::*;
use tofu_core_rs::engine::checkpoint::{build_checkpoint, CheckpointInput};
use tofu_core_rs::engine::cost::TurnUsageTotals;
use tofu_core_rs::engine::events::Emitter;
use tofu_core_rs::engine::ports::{DurableStore, StoreError};
use tofu_core_rs::engine::serve::LiveProjection;
use tofu_core_rs::engine::storage_v2::{
    claim_next_worker_job, complete_worker_job, read_attempt, read_checkpoint_archive,
    read_turn_record, retire_attempt_interrupted, start_attempt, CheckpointArchive, SteerRequeue,
    StorageIdentity, StorageV2DurableStore, WorkerClaim,
};
use tofu_core_rs::engine::types::{Message as ModelMessage, Role, ToolCall};

const CONVERSATION: &str = "coordinator-native-attempts";
const MESSAGE: &str = "Continue with the checked project result.";
const TOOL_RESULT: &str = "The owned project result was already recorded.";
const EFFECT: &str = "coordinator-fixture-read";
const UNPUBLISHED_DRAFT: &str = "Discard the unpublished Coordinator draft.";

#[test]
fn sqlite_bound_coordinator_continue() {
    verify_attempt(true, "continue");
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_bound_coordinator_continue() {
    verify_attempt(false, "continue");
}

#[test]
fn sqlite_bound_coordinator_regenerate() {
    verify_attempt(true, "regenerate");
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_bound_coordinator_regenerate() {
    verify_attempt(false, "regenerate");
}

#[test]
fn sqlite_bound_coordinator_checkpoint_resume() {
    verify_attempt(true, "checkpoint_resume");
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_bound_coordinator_checkpoint_resume() {
    verify_attempt(false, "checkpoint_resume");
}

fn verify_attempt(sqlite: bool, operation: &str) {
    let rewinding = operation == "checkpoint_resume";
    let continuing = operation != "regenerate";
    let root = scratch("bound-coordinator-attempt");
    let sql = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let (connection, client) = if let Some(sql) = &sql {
        let config = json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1});
        (config.clone(), connect_authority(&root, &config))
    } else {
        connect(&root, native.as_ref().unwrap())
    };
    let client = Arc::new(client);
    let seed = |operation, payload: Value, command| {
        if let Some(sql) = &sql {
            sql.seed(operation, payload, command)
        } else {
            client
                .command(operation, payload.as_object(), Some(command), None)
                .unwrap()
        }
    };
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let project = project.to_str().unwrap();
    seed(
        "conversation.create",
        json!({
            "conv_id":CONVERSATION,"user_id":1,"settings":{"projectPath":project},
        }),
        "coordinator-attempt-conversation",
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
        "coordinator-attempt-binding",
    );

    let provider = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut catalog = super::paper_podcast_reads::routing(provider.local_addr().unwrap(), false, 1);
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
            Some("coordinator-attempt-model"),
            None,
        )
        .unwrap();
    let server = launch_server(&root, &connection, false);
    let turns = format!("/api/v4/conversations/{CONVERSATION}/turns");
    let source = json_response(&request_with_body(
        server.address, "POST", &turns, None, &json!({
            "commandId":"coordinator-source","message":MESSAGE,
            "config":{"model":MODEL,"projectPath":project,"projectPaths":[project],"readOnlyPaths":[]},
        }).to_string(),
    ), 200);
    let identity = StorageIdentity {
        owner_user_id: 1,
        conversation_id: CONVERSATION.into(),
        turn_id: source["data"]["turn"]["turnId"]
            .as_str()
            .unwrap()
            .to_owned(),
        attempt_id: source["data"]["attempt"]["attemptId"]
            .as_str()
            .unwrap()
            .to_owned(),
        task_id: source["data"]["attempt"]["taskId"]
            .as_str()
            .unwrap()
            .to_owned(),
    };
    let scope = json!({
        "owner":1,"projectPath":project,"coordinatorId":CONVERSATION,"bindingRevision":1,
    });
    let source = read_attempt(&client, 1, &identity.attempt_id, true).unwrap();
    assert_eq!(source["config"]["_coordinatorReportScope"], scope);
    let revision = interrupt_with_checkpoint(&client, &identity, rewinding);
    let metadata = client
        .query(
            "conversation.get",
            json!({
                "user_id":1,"conv_id":CONVERSATION,"derive_messages":false,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    for (reason, config) in [
        ("missing-scope", {
            let mut config = source["config"].clone();
            config
                .as_object_mut()
                .unwrap()
                .remove("_coordinatorReportScope");
            config
        }),
        ("different-tenant", {
            let mut config = source["config"].clone();
            config["_conversationExecutionIdentity"]["principal"]["tenant_id"] = json!("99");
            config
        }),
    ] {
        let command = format!("coordinator-source-{reason}");
        let payload = json!({
            "conversation_id":CONVERSATION,"turn_id":identity.turn_id,"user_id":1,"command_id":command,
            "expected_conversation_revision":metadata["metadata"]["rev"],
            "expected_projection_revision":revision,"operation":"regenerate",
            "dispatch_mode":"conversation_executor","target_actor":"assistant","target_kind":"reply",
            "dispatch_principal":config["_conversationExecutionIdentity"]["principal"],"config":config,
        });
        let failure = client
            .command(
                "turn.attempt.create",
                payload.as_object(),
                Some(&command),
                None,
            )
            .unwrap_err();
        let expected = if reason == "different-tenant" && !sqlite {
            "database_protocol_error"
        } else {
            "database_conflict"
        };
        assert_eq!(failure.code, expected, "{reason}: {failure:?}");
    }
    let route = format!("{turns}/{}/attempts", identity.turn_id);
    let mut body = json!({
        "commandId":format!("coordinator-{operation}"),"operation":operation,
        "expectedProjectionRevision":revision,"config":{"model":MODEL},
    });
    if continuing {
        body["resumeAnchor"] = json!({});
    }
    let post_attempt = |request: &Value| {
        request_with_body(server.address, "POST", &route, None, &request.to_string())
    };
    let mut unrelated = body.clone();
    unrelated["config"]["projectPath"] = json!(root.join("unrelated"));
    assert!(post_attempt(&unrelated).starts_with("HTTP/1.1 403 "));
    let mut forged = body.clone();
    forged["config"]["_coordinatorReportScope"] = scope.clone();
    assert!(post_attempt(&forged).starts_with("HTTP/1.1 403 "));
    let accepted = json_response(
        &request_with_body(server.address, "POST", &route, None, &body.to_string()),
        200,
    );
    assert_eq!(accepted["data"]["attempt"]["operation"], operation);
    assert_eq!(accepted["data"]["attempt"]["turnId"], identity.turn_id);
    let next = accepted["data"]["attempt"]["attemptId"].as_str().unwrap();
    assert_ne!(next, identity.attempt_id);
    let successor = read_attempt(&client, 1, next, true).unwrap();
    assert_eq!(successor["config"]["_coordinatorReportScope"], scope);
    if continuing {
        assert_eq!(
            successor["config"]["_resumeSource"]["attemptId"],
            identity.attempt_id
        );
        assert_eq!(
            successor["config"]["_checkpointArchiveId"],
            format!("ckpt-{}", identity.attempt_id)
        );
    }
    if rewinding {
        assert_eq!(
            accepted["data"]["attempt"]["resumeAnchor"]["keptToolRounds"],
            1
        );
        let projection = &accepted["data"]["turn"]["projection"];
        assert_eq!(projection["content"], "");
        assert_eq!(projection["toolRounds"][0]["toolCallId"], "retained");
        assert_eq!(projection["rolledBack"][0]["content"], UNPUBLISHED_DRAFT);
    }
    assert_eq!(
        json_response(&post_attempt(&body), 200)["data"]["attempt"]["attemptId"],
        next
    );
    run_successor(&client, &root, provider, next, continuing);
    let final_turn = read_turn_record(&client, 1, CONVERSATION, &identity.turn_id).unwrap();
    assert_eq!(final_turn["currentAttemptId"], next);
    assert_eq!(final_turn["status"], "completed");
    assert!(final_turn["projection"]["content"]
        .as_str()
        .is_some_and(|text| text.contains("Coordinator successor verified.")));

    seed(
        "record.put",
        json!({
            "namespace":"project.coordination.binding.v1","key":format!("1:{binding}"),
            "user_id":1,"expected_version":1,"value":{
                "user_id":1,"projectPath":project,"conversationId":CONVERSATION,
            },
        }),
        "advance-bound-coordinator-beyond-saved-attempt",
    );
    let stale = post_attempt(&json!({
        "commandId":"coordinator-regenerate-after-binding-change",
        "operation":"regenerate","expectedProjectionRevision":final_turn["projectionRevision"],
        "config":{"model":MODEL},
    }));
    assert!(stale.starts_with("HTTP/1.1 409 "), "{stale}");
    assert_eq!(
        read_turn_record(&client, 1, CONVERSATION, &identity.turn_id).unwrap(),
        final_turn
    );
}

fn run_successor(
    client: &tofu_storage_client::StorageV2Client,
    root: &Path,
    provider: TcpListener,
    attempt: &str,
    continued: bool,
) {
    let state = root.join("data/execution-service.json");
    let log = root.join("resident-coordinator-attempt.stderr");
    let address = provider.local_addr().unwrap();
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", root)
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .env_remove("TOFU_CHECKPOINT_MOCK")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.to_path_buf(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    let (observation, observed) = mpsc::channel();
    let handler = thread::spawn(move || {
        let (socket, _) = provider.accept().unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(socket);
        let request = read_request(&mut wire);
        send(
            &mut wire,
            json!({"content":"Coordinator successor verified.\n[END_TURN: done]"}),
            "stop",
        );
        observation.send(request).unwrap();
    });
    wait_for_resident_ready(&mut resident, &state, &log);
    let request = observed
        .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
        .unwrap_or_else(|error| panic!("{error}\n{}", std::fs::read_to_string(&log).unwrap()));
    let messages = request["messages"].as_array().unwrap();
    assert!(!messages.iter().any(|message| message["content"]
        .as_str()
        .is_some_and(|content| content.contains(UNPUBLISHED_DRAFT))));
    assert!(messages
        .iter()
        .any(|message| message["role"] == "user" && message["content"] == MESSAGE));
    assert_eq!(
        messages.iter().any(|message| {
            message["role"] == "tool"
                && message["tool_call_id"] == "retained"
                && message["content"] == TOOL_RESULT
        }),
        continued,
        "{request}"
    );
    let has_reporting = request["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "report_to_user")
    });
    assert_eq!(has_reporting, !continued, "{request}");
    wait_for_resident_attempt(client, attempt, &mut resident, &log);
    handler.join().unwrap();
}

fn interrupt_with_checkpoint(
    client: &Arc<tofu_storage_client::StorageV2Client>,
    id: &StorageIdentity,
    rewinding: bool,
) -> u64 {
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let job = claim_next_worker_job(
        client,
        "coordinator-source-fixture",
        &["conversation-attempt"],
        now(),
        60_000,
        "claim-coordinator-source",
    )
    .unwrap();
    assert_eq!(job["taskId"], id.task_id);
    let claim = WorkerClaim::from_job_document(&job, "coordinator-source-fixture").unwrap();
    start_attempt(
        client,
        1,
        &id.attempt_id,
        &id.task_id,
        &claim,
        None,
        "start-coordinator-source",
    )
    .unwrap();
    let initial = read_turn_record(client, 1, CONVERSATION, &id.turn_id).unwrap();
    let archive_id = format!("ckpt-{}", id.attempt_id);
    let durable = StorageV2DurableStore::new(
        Arc::clone(client),
        id.clone(),
        CheckpointArchive {
            archive_id: archive_id.clone(),
            created_at_ms: now(),
        },
        Arc::new(LiveProjection::new(
            initial["projectionRevision"].as_u64().unwrap(),
            1,
            String::new(),
            String::new(),
            Vec::new(),
        )),
        Arc::new(Requeue),
    )
    .unwrap()
    .with_publication_fence(claim.to_json(), None);
    let mut emitter = Emitter::new(&id.task_id, &id.attempt_id);
    let usage = TurnUsageTotals::default().record_round(
        1,
        MODEL,
        "R1",
        &json!({"prompt_tokens":12,"completion_tokens":4}),
    );
    durable
        .record_events(&[
            emitter.emit("round_start", json!({"roundNum":1})).unwrap(),
            emitter.emit("round_usage", usage).unwrap(),
        ])
        .unwrap();
    let mut effect = json!({"type":"tool_effect","roundNum":1,"toolCallId":"retained",
        "toolName":"read_file","executionEffect":{"operationId":EFFECT,"state":"entered",
        "recovery":"reconcile","scope":"attempt"}});
    durable.commit_tool_intent(&effect).unwrap();
    effect["executionEffect"]["state"] = json!("returned");
    effect["toolContent"] = json!(TOOL_RESULT);
    durable.commit_tool_settlement(&effect).unwrap();
    durable
        .record_events(&[emitter
            .emit("round_end", json!({"roundNum":1,"reason":"tool_calls"}))
            .unwrap()])
        .unwrap();
    let mut assistant = ModelMessage::text(Role::Assistant, "");
    assistant.tool_calls.push(ToolCall {
        id: "retained".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    });
    let messages: Vec<std::sync::Arc<ModelMessage>> = [
        ModelMessage::text(Role::User, MESSAGE),
        assistant,
        ModelMessage::tool_result("retained", TOOL_RESULT),
    ]
    .into_iter()
    .map(std::sync::Arc::new)
    .collect();
    let checkpoint = build_checkpoint(
        &CheckpointInput {
            turn_id: &id.turn_id,
            attempt_id: &id.attempt_id,
            messages: &messages,
            includes_current_run: true,
            unverified_inbox_delivery: false,
            repeatable_cut_call_ids: &[],
            content: "",
            thinking: "",
        },
        None,
    )
    .unwrap();
    durable.save_checkpoint(&checkpoint).unwrap();
    if rewinding {
        let receipt = TurnUsageTotals::default().record_round(
            2,
            MODEL,
            "R2",
            &json!({"prompt_tokens":15,"completion_tokens":5}),
        );
        durable
            .record_events(&[
                emitter.emit("round_start", json!({"roundNum":2})).unwrap(),
                emitter
                    .emit("delta", json!({"content":UNPUBLISHED_DRAFT}))
                    .unwrap(),
                emitter.emit("round_usage", receipt).unwrap(),
                emitter
                    .emit("round_end", json!({"roundNum":2,"reason":"complete"}))
                    .unwrap(),
            ])
            .unwrap();
        let draft = durable.read_turn().unwrap();
        assert_eq!(draft["projection"]["content"], UNPUBLISHED_DRAFT);
    }
    assert!(
        !read_checkpoint_archive(client, 1, CONVERSATION, &archive_id)
            .unwrap()
            .is_null()
    );
    let events = durable.read_task_events(0, 20).unwrap();
    let next_sequence = events.as_array().unwrap().last().unwrap()["sequence"]
        .as_u64()
        .unwrap()
        + 1;
    let state = durable.read_turn().unwrap();
    retire_attempt_interrupted(
        client,
        id,
        state["projectionRevision"].as_u64().unwrap(),
        state["projection"].as_object().unwrap().clone(),
        next_sequence,
        "server_restart",
        now(),
        Some(&claim),
        "retire-coordinator-source",
    )
    .unwrap();
    complete_worker_job(
        client,
        &id.task_id,
        &claim,
        "cancelled",
        &id.task_id,
        json!({}),
        now(),
        "close-coordinator-source",
    )
    .unwrap();
    let state = read_turn_record(client, 1, CONVERSATION, &id.turn_id).unwrap();
    assert_eq!(state["status"], "interrupted");
    state["projectionRevision"].as_u64().unwrap()
}

struct Requeue;
impl SteerRequeue for Requeue {
    fn confirm(&self, _: &StorageIdentity, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn requeue(&self, _: &StorageIdentity, _: &Value, _: &str) -> Result<(), StoreError> {
        Ok(())
    }
}
