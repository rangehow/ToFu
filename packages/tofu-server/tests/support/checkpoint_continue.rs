//! Exercise the public Continue route and its actual resident worker.
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect_authority, launch_server};
use super::*;
use tofu_core_rs::engine::checkpoint::{build_checkpoint, CheckpointInput};
use tofu_core_rs::engine::cost::TurnUsageTotals;
use tofu_core_rs::engine::events::Emitter;
use tofu_core_rs::engine::ports::{DurableStore, StoreError};
use tofu_core_rs::engine::serve::{run_serve, LiveProjection, ServeConfig};
use tofu_core_rs::engine::storage_v2::{
    claim_next_worker_job, complete_worker_job, read_attempt, read_turn_record,
    retire_attempt_interrupted, start_attempt, CheckpointArchive, SteerRequeue, StorageIdentity,
    StorageV2DurableStore, WorkerClaim,
};
use tofu_core_rs::engine::types::{Message as ModelMessage, Role, ToolCall};
use tofu_storage_client::StorageV2Client;

#[test]
fn sqlite_api_boot_recovers_a_pending_turn_from_the_previous_process() {
    let root = scratch("sqlite-api-boot-turn-recovery");
    let sql = Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1", "port":sql.authority.port, "token":TOKEN,
        "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
    });
    let client = connect_authority(&root, &connection);
    let conversation = "boot-orphan";
    sql.seed(
        "conversation.create",
        json!({"user_id":1,"conv_id":conversation}),
        "create-boot-orphan",
    );
    let turn = sql.seed(
        "turn.create_pair",
        json!({
            "user_id":1, "conversation_id":conversation, "command_id":"create-orphan-turn",
            "expected_conversation_revision":0, "input_projection":{"content":"Resume later."},
        }),
        "create-orphan-turn",
    );
    let read_turn = || {
        client
            .query(
                "turn.get",
                json!({"conversation_id":conversation,"turn_id":turn["turn"]["turnId"]})
                    .as_object(),
                None,
                None,
            )
            .unwrap()
    };
    assert_eq!(read_turn()["status"], "pending");
    let _server = launch_server(&root, &connection, false);
    let recovery_deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    let recovered = loop {
        let row = read_turn();
        if row["status"] == "interrupted" || Instant::now() >= recovery_deadline {
            break row;
        }
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(recovered["status"], "interrupted", "{recovered}");
}

pub(super) fn wait_for_resident_ready(
    resident: &mut RunningServer,
    state_path: &Path,
    log_path: &Path,
) {
    let stdout = resident.child.stdout.take().expect("piped resident stdout");
    let (ready, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut ready = Some(ready);
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if ready.is_none() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if event["event"] == "execution.ready" {
                let _ = ready.take().unwrap().send(event);
            }
        }
    });
    let event = receiver
        .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
        .unwrap_or_else(|error| {
            let status = resident.child.try_wait().unwrap();
            let stderr = std::fs::read_to_string(log_path).unwrap_or_default();
            panic!("resident readiness {error}; child status {status:?}\n{stderr}");
        });
    let state: Value = serde_json::from_slice(&std::fs::read(state_path).unwrap()).unwrap();
    assert_eq!(event["pid"], resident.child.id());
    assert_eq!(state["pid"], event["pid"]);
    assert_eq!(state["state"], "ready");
    assert!(resident.child.try_wait().unwrap().is_none());
}

#[test]
fn sqlite_resident_recovers_an_orphaned_assignment_and_protects_queued_work() {
    use tofu_contracts::worker_assignment::NAMESPACE;
    let root = scratch("sqlite-resident-assignment-recovery");
    let sql = Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1", "port":sql.authority.port, "token":TOKEN,
        "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
    });
    let client = connect_authority(&root, &connection);
    for conversation in ["assignment-parent", "orphaned-worker", "queued-worker"] {
        sql.seed(
            "conversation.create",
            json!({"user_id":1,"conv_id":conversation}),
            conversation,
        );
    }
    let birth = sql.seed(
        "turn.create_pair",
        json!({
            "user_id":1, "conversation_id":"orphaned-worker","command_id":"orphaned-worker-turn",
            "expected_conversation_revision":0,"input_projection":{"content":"Finish later."},
        }),
        "orphaned-worker-turn",
    );
    let attempt = &birth["attempt"]["attemptId"];
    sql.seed(
        "queue.enqueue",
        json!({
            "user_id":1,"conv_id":"queued-worker","queue_id":"worker-still-queued",
            "kind":"peer_msg","priority":tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
            "message":{"text":"Queued worker turn"},"config":{}
        }),
        "worker-still-queued",
    );
    for (key, id, worker, attempt_id) in [
        (
            "asgn-orphan",
            "asgn-orphan",
            "orphaned-worker",
            attempt.as_str().unwrap(),
        ),
        ("1:asgn-live", "asgn-live", "queued-worker", ""),
    ] {
        sql.seed(
            "record.put",
            json!({
                "user_id":1,"namespace":NAMESPACE,"key":key,"expected_version":0,
                "value":{"owner":1,"assignment_id":id,"worker_conversation_id":worker,
                    "parent_conversation_id":"assignment-parent","status":"running",
                    "attempt_id":attempt_id},
            }),
            key,
        );
    }
    let assignment = |key: &str| {
        client
            .query(
                "record.get",
                json!({"namespace":NAMESPACE,"key":key}).as_object(),
                None,
                None,
            )
            .unwrap()["value"]
            .clone()
    };
    assert_eq!(assignment("asgn-orphan")["status"], "running");
    let state = root.join("data/execution-service.json");
    let log_path = root.join("assignment-resident.stderr");
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_CHECKPOINT_MOCK", "http://127.0.0.1:9/v1")
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
        address: "127.0.0.1:0".parse().unwrap(),
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log_path);
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let recovered = assignment("asgn-orphan");
        if recovered["parent_notified_status"] == "cancelled" {
            assert_eq!(recovered["status"], "cancelled");
            assert_eq!(recovered["settled_attempt_id"], *attempt);
            break;
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "assignment was not recovered and acknowledged: {recovered}\n{}",
            std::fs::read_to_string(&log_path).unwrap_or_default(),
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(assignment("1:asgn-live")["status"], "running");
}

pub(super) fn wait_for_resident_attempt(
    client: &StorageV2Client,
    attempt_id: &str,
    resident: &mut RunningServer,
    log_path: &Path,
) -> Value {
    let start_deadline = Instant::now() + Duration::from_secs(25);
    let mut settlement_deadline = None;
    loop {
        let state = read_attempt(client, client.owner_id(), attempt_id, false).unwrap();
        if state["status"] == "completed" {
            return state;
        }
        // The process may start before its storage watch and work claim are ready.
        let (phase, deadline) = if state["startedAt"].as_u64().is_some() {
            let deadline =
                settlement_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(20));
            ("settlement", *deadline)
        } else {
            ("resident start", start_deadline)
        };
        if !(state["status"] != "failed"
            && Instant::now() < deadline
            && resident.child.try_wait().unwrap().is_none())
        {
            let turn_info = state["conversationId"]
                .as_str()
                .zip(state["turnId"].as_str())
                .and_then(|(conv, turn)| {
                    read_turn_record(client, client.owner_id(), conv, turn).ok()
                })
                .unwrap_or(Value::Null);
            panic!(
                "waiting for {phase}: attempt={state}\nturn={turn_info}\n{}",
                std::fs::read_to_string(log_path).unwrap(),
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[ignore = "resident child fixture"]
fn resident_child() {
    // A fixture entrypoint, not a standalone case: a global `--ignored` run
    // has no fixture root and must not execute it.
    let Some(root) = std::env::var_os("TOFU_CHECKPOINT_FIXTURE") else {
        return;
    };
    let root = PathBuf::from(root);
    // Serial libtest leaves its "test ... " banner unterminated on stdout.
    // Start the resident's JSON lines on a fresh line for every parent fixture.
    println!();
    run_serve(&ServeConfig {
        storage_config: root.join("resident-storage.json"),
        data_root: root.join("data"),
        provider_base_url: std::env::var("TOFU_CHECKPOINT_MOCK").ok(),
        worker_id: Some(
            std::env::var("TOFU_FIXTURE_WORKER_ID")
                .unwrap_or_else(|_| "checkpoint-fixture-resident".into()),
        ),
        control_file: None,
        state_file: std::env::var_os("TOFU_TEST_GUIDANCE_STATE").map(PathBuf::from),
        proxy_url: None,
        mcp_host_bin: None,
        search_cli_bin: None,
        search_endpoint: None,
        pyhost_bin: None,
        pyhost_worker: None,
        pyhost_python: None,
        allow_plugins: Vec::new(),
        service_id: None,
        manager_pid: None,
        manager_start: None,
        manager_fd: None,
        lease_fd: None,
    })
    .unwrap();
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

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn post(server: &RunningServer, path: &str, body: &Value, status: u16) -> Value {
    let response = request_with_body(server.address, "POST", path, None, &body.to_string());
    assert!(
        response.starts_with(&format!("HTTP/1.1 {status} ")),
        "{response}"
    );
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

#[test]
fn ordinary_browser_continue_uses_the_owned_checkpoints_paid_receipts() {
    verify_attended_resume("continue", false);
}

#[test]
fn ordinary_browser_checkpoint_resume_rewinds_the_paid_draft_in_place() {
    verify_attended_resume("checkpoint_resume", false);
}

#[test]
fn sqlite_ordinary_browser_continue_uses_the_owned_checkpoints_paid_receipts() {
    verify_attended_resume("continue", true);
}

#[test]
fn sqlite_ordinary_browser_checkpoint_resume_rewinds_the_paid_draft_in_place() {
    verify_attended_resume("checkpoint_resume", true);
}

#[test]
fn ordinary_browser_failed_turn_continue_preserves_tools_and_resumes_in_place() {
    verify_failed_turn_attended_continue(false);
}

#[test]
fn sqlite_ordinary_browser_failed_turn_continue_preserves_tools_and_resumes_in_place() {
    verify_failed_turn_attended_continue(true);
}

fn verify_failed_turn_attended_continue(sqlite: bool) {
    let root = scratch(if sqlite {
        "failed-continue-sqlite"
    } else {
        "failed-continue-tofudb"
    });
    let sql = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| {
        authority_with_database(Some(Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
        ))))
    });
    let connection = if let Some(sql) = &sql {
        json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().port,"token":TOKEN,
            "tenantId":1,"ownerId":1})
    };
    let client = Arc::new(connect_authority(&root, &connection));
    let server = launch_server(&root, &connection, true);

    let conversation = "failed-turn-continue";
    client
        .command(
            "conversation.create",
            json!({"user_id":1,"conv_id":conversation,"settings":{"model":"gpt-4.1"}}).as_object(),
            Some(conversation),
            None,
        )
        .unwrap();
    let born = post(
        &server,
        &format!("/api/v4/conversations/{conversation}/turns"),
        &json!({"commandId":conversation,"message":"Use the saved tool result","config":{"model":"gpt-4.1"}}),
        200,
    );
    let task = born["data"]["attempt"]["taskId"].as_str().unwrap();
    let attempt = born["data"]["attempt"]["attemptId"].as_str().unwrap();
    let turn = born["data"]["turn"]["turnId"].as_str().unwrap();
    let claimed = claim_next_worker_job(
        &client,
        "source-fixture",
        &["conversation-attempt"],
        now(),
        60_000,
        "claim-failed-continue",
    )
    .unwrap();
    let claim = WorkerClaim::from_job_document(&claimed, "source-fixture").unwrap();
    start_attempt(
        &client,
        1,
        attempt,
        task,
        &claim,
        None,
        "start-failed-continue",
    )
    .unwrap();
    let initial = read_turn_record(&client, 1, conversation, turn).unwrap();
    let identity = StorageIdentity {
        owner_user_id: 1,
        conversation_id: conversation.into(),
        task_id: task.into(),
        turn_id: turn.into(),
        attempt_id: attempt.into(),
    };
    let durable = StorageV2DurableStore::new(
        Arc::clone(&client),
        identity.clone(),
        CheckpointArchive {
            archive_id: format!("ckpt-{attempt}"),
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
    let results = "already committed failed-turn fixture result";
    let tool_args = r#"{"path":"AGENTS.md","start_line":1,"end_line":20}"#;
    let mut events = Emitter::new(task, attempt);
    let paid = TurnUsageTotals::default().record_round(
        1,
        "gpt-4.1",
        "R1",
        &json!({"prompt_tokens":90,"completion_tokens":10}),
    );
    durable
        .record_events(&[
            events.emit("round_start", json!({"roundNum":1})).unwrap(),
            events.emit("round_usage", paid).unwrap(),
            events
                .emit(
                    "delta_reset",
                    json!({"roundNum":1,"discard":false,"contentEpoch":1}),
                )
                .unwrap(),
            events
                .emit(
                    "tool_start",
                    json!({
                        "roundNum":1,
                        "llmRound":1,
                        "toolCallId":"retained",
                        "toolName":"read_file",
                        "toolArgs":tool_args,
                        "query":"Read AGENTS.md L1-20",
                        "status":"searching",
                    }),
                )
                .unwrap(),
        ])
        .unwrap();
    let mut effect = json!({
        "type":"tool_effect",
        "roundNum":1,
        "toolCallId":"retained",
        "toolName":"read_file",
        "executionEffect":{"operationId":"fixture-read","state":"entered","recovery":"reconcile","scope":"attempt"}
    });
    durable.commit_tool_intent(&effect).unwrap();
    effect["executionEffect"]["state"] = json!("returned");
    effect["toolContent"] = json!(results);
    durable.commit_tool_settlement(&effect).unwrap();
    durable
        .record_events(&[events
            .emit("round_end", json!({"roundNum":1,"reason":"tool_calls"}))
            .unwrap()])
        .unwrap();
    let mut assistant = ModelMessage::text(Role::Assistant, "");
    assistant.tool_calls.push(ToolCall {
        id: "retained".into(),
        name: "read_file".into(),
        arguments: tool_args.into(),
    });
    let messages = [
        ModelMessage::text(Role::User, "Use the saved tool result"),
        assistant,
        ModelMessage::tool_result("retained", results),
    ];
    let checkpoint = build_checkpoint(
        &CheckpointInput {
            turn_id: turn,
            attempt_id: attempt,
            messages: &messages,
            includes_current_run: true,
            unverified_inbox_delivery: false,
            repeatable_cut_call_ids: &[],
            prior_turn_tool_count: 0,
            content: "",
            thinking: "",
        },
        None,
    )
    .unwrap();
    durable.save_checkpoint(&checkpoint).unwrap();

    // Round 2 fails with a clean pre-response HTTP 429 rate limit.
    durable
        .record_events(&[
            events.emit("round_start", json!({"roundNum":2})).unwrap(),
            events
                .emit("round_end", json!({"roundNum":2,"reason":"error"}))
                .unwrap(),
        ])
        .unwrap();
    let terminal_done = events
        .emit(
            "done",
            json!({
                "finishReason":"error",
                "error":{"kind":"ratelimit","detail":"HTTP 429 spend-based rate limit"},
            }),
        )
        .unwrap();
    durable
        .settle_terminal(
            &terminal_done,
            &json!({"turnId":turn,"attemptId":attempt,"status":"error","content":"","checkpointCommitted":true}),
        )
        .unwrap();
    complete_worker_job(
        &client,
        task,
        &claim,
        "failed",
        task,
        json!({"kind":"ratelimit"}),
        now(),
        "close-failed-continue",
    )
    .unwrap();

    // Verify the settled failed Turn advertises `continue` first, not only `regenerate`.
    let failed_turn = read_turn_record(&client, 1, conversation, turn).unwrap();
    assert_eq!(failed_turn["status"], "failed");
    let resume_options = failed_turn["settlement"]["resumeOptions"]
        .as_array()
        .expect("resumeOptions array");
    assert_eq!(resume_options[0]["operation"], "continue", "{failed_turn}");
    assert_eq!(resume_options[1]["operation"], "checkpoint_resume");
    assert_eq!(resume_options[2]["operation"], "regenerate");

    // Browser clicks Continue with the exact advertised anchor.
    let route = format!("/api/v4/conversations/{conversation}/turns/{turn}/attempts");
    let accepted = post(
        &server,
        &route,
        &json!({
            "commandId":"resume-after-429",
            "operation":"continue",
            "expectedProjectionRevision":failed_turn["projectionRevision"],
            "resumeAnchor":resume_options[0]["anchor"],
            "config":{"model":"gpt-4.1"},
        }),
        200,
    );
    let resumed_attempt = accepted["data"]["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Resident engine adopts the checkpoint and continues from Round 1's tool call.
    let mock = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = mock.local_addr().unwrap();
    let (sent, received) = mpsc::channel();
    let listener = mock.try_clone().unwrap();
    let serving = thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
        let mut wire = BufReader::new(client);
        let mut size = 0;
        loop {
            let mut line = String::new();
            wire.read_line(&mut line).unwrap();
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = value.trim().parse().unwrap();
            }
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        let mut bytes = vec![0; size];
        wire.read_exact(&mut bytes).unwrap();
        sent.send(serde_json::from_slice::<Value>(&bytes).unwrap())
            .unwrap();
        let chunk = json!({"choices":[{"index":0,"delta":{"content":"Resumed cleanly after 429"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":30,"completion_tokens":5}});
        let stream = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        write!(
            wire.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
            stream.len()
        )
        .unwrap();
    });

    let state = root.join("data/execution-service.json");
    let log_path = root.join("resident.stderr");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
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
            .stderr(log)
            .spawn()
            .unwrap(),
        address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log_path);
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let st = read_attempt(&client, 1, &resumed_attempt, false).unwrap();
        assert_ne!(
            st["status"],
            "failed",
            "failed-turn continue refused: {}",
            read_turn_record(&client, 1, conversation, turn).unwrap()["settlement"]
        );
        if st["status"] == "completed" {
            break;
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "attempt={st}\n{}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }
    let prompt = received.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(
        prompt["messages"].to_string().contains(results),
        "resumed prompt must carry prior tool result: {prompt}"
    );
    serving.join().unwrap();
    let final_turn = read_turn_record(&client, 1, conversation, turn).unwrap();
    assert_eq!(final_turn["status"], "completed");
    assert_eq!(
        final_turn["projection"]["content"],
        "Resumed cleanly after 429"
    );
    assert_eq!(final_turn["projection"]["usage"]["inputTokens"], 120);
    assert_eq!(final_turn["projection"]["usage"]["outputTokens"], 15);
    let round0 = &final_turn["projection"]["toolRounds"][0];
    assert_eq!(round0["toolCallId"], "retained");
    assert_eq!(round0["toolArgs"], tool_args);
    assert_eq!(round0["query"], "Read AGENTS.md L1-20");
    assert_eq!(round0["toolContent"], results);
}

fn verify_attended_resume(operation: &str, sqlite: bool) {
    let rewind = operation == "checkpoint_resume";
    let root = scratch(operation);
    let draft = "Discard this paid but unpublished final draft";
    let sql = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| {
        authority_with_database(Some(Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
        ))))
    });
    let connection = if let Some(sql) = &sql {
        json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().port,"token":TOKEN,
            "tenantId":1,"ownerId":1})
    };
    let client = Arc::new(connect_authority(&root, &connection));
    let server = launch_server(&root, &connection, true);
    let prepare = |conversation: &str, unreceipted: bool| {
        let create = json!({"user_id":1,"conv_id":conversation,"settings":{"model":"gpt-4.1"}});
        client
            .command(
                "conversation.create",
                create.as_object(),
                Some(conversation),
                None,
            )
            .unwrap();
        let born = post(
            &server,
            &format!("/api/v4/conversations/{conversation}/turns"),
            &json!({"commandId":conversation,"message":"Use the saved result","config":{"model":"gpt-4.1"}}),
            200,
        );
        let task = born["data"]["attempt"]["taskId"].as_str().unwrap();
        let attempt = born["data"]["attempt"]["attemptId"].as_str().unwrap();
        let turn = born["data"]["turn"]["turnId"].as_str().unwrap();
        let claimed = claim_next_worker_job(
            &client,
            "source-fixture",
            &["conversation-attempt"],
            now(),
            60_000,
            &format!("claim-{conversation}"),
        )
        .unwrap();
        let claim = WorkerClaim::from_job_document(&claimed, "source-fixture").unwrap();
        assert_eq!(claimed["taskId"], task);
        start_attempt(
            &client,
            1,
            attempt,
            task,
            &claim,
            None,
            &format!("start-{conversation}"),
        )
        .unwrap();
        let initial = read_turn_record(&client, 1, conversation, turn).unwrap();
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: conversation.into(),
            task_id: task.into(),
            turn_id: turn.into(),
            attempt_id: attempt.into(),
        };
        let durable = StorageV2DurableStore::new(
            Arc::clone(&client),
            identity.clone(),
            CheckpointArchive {
                archive_id: format!("ckpt-{attempt}"),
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
        let results = "already committed fixture result";
        let mut events = Emitter::new(task, attempt);
        let paid = TurnUsageTotals::default().record_round(
            1,
            "gpt-4.1",
            "R1",
            &json!({"prompt_tokens":90,"completion_tokens":10}),
        );
        durable
            .record_events(&[
                events.emit("round_start", json!({"roundNum":1})).unwrap(),
                events.emit("round_usage", paid).unwrap(),
            ])
            .unwrap();
        // Mirror the live session: announce_tools emits a routine
        // presentation reset after the paid receipt of a tool round.
        durable
            .record_events(&[events
                .emit(
                    "delta_reset",
                    json!({"roundNum":1,"discard":false,"contentEpoch":1}),
                )
                .unwrap()])
            .unwrap();
        let mut effect = json!({"type":"tool_effect","roundNum":1,"toolCallId":"retained","toolName":"read_file",
            "executionEffect":{"operationId":"fixture-read","state":"entered",
                "recovery":"reconcile","scope":"attempt"}});
        durable.commit_tool_intent(&effect).unwrap();
        effect["executionEffect"]["state"] = json!("returned");
        effect["toolContent"] = json!(results);
        durable.commit_tool_settlement(&effect).unwrap();
        durable
            .record_events(&[events
                .emit("round_end", json!({"roundNum":1,"reason":"tool_calls"}))
                .unwrap()])
            .unwrap();
        let mut assistant = ModelMessage::text(Role::Assistant, "");
        assistant.tool_calls.push(ToolCall {
            id: "retained".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        });
        let messages = [
            ModelMessage::text(Role::User, "Use the saved result"),
            assistant,
            ModelMessage::tool_result("retained", results),
        ];
        let checkpoint = build_checkpoint(
            &CheckpointInput {
                turn_id: turn,
                attempt_id: attempt,
                messages: &messages,
                includes_current_run: true,
                unverified_inbox_delivery: false,
                repeatable_cut_call_ids: &[],
                prior_turn_tool_count: 0,
                content: "",
                thinking: "",
            },
            None,
        )
        .unwrap();
        durable.save_checkpoint(&checkpoint).unwrap();
        if rewind || unreceipted {
            let mut after_checkpoint =
                vec![events.emit("round_start", json!({"roundNum":2})).unwrap()];
            if rewind {
                after_checkpoint.push(events.emit("delta", json!({"content":draft})).unwrap());
            }
            if !unreceipted {
                let paid = TurnUsageTotals::default().record_round(
                    2,
                    "gpt-4.1",
                    "R2",
                    &json!({"prompt_tokens":20,"completion_tokens":4}),
                );
                after_checkpoint.push(events.emit("round_usage", paid).unwrap());
                after_checkpoint.push(
                    events
                        .emit("round_end", json!({"roundNum":2,"reason":"complete"}))
                        .unwrap(),
                );
            }
            durable.record_events(&after_checkpoint).unwrap();
        }
        let next_sequence = durable
            .read_task_events(0, 20)
            .unwrap()
            .as_array()
            .unwrap()
            .last()
            .unwrap()["sequence"]
            .as_u64()
            .unwrap()
            + 1;
        let head = durable.read_turn().unwrap();
        retire_attempt_interrupted(
            &client,
            &identity,
            head["projectionRevision"].as_u64().unwrap(),
            head["projection"].as_object().unwrap().clone(),
            next_sequence,
            "server_restart",
            now(),
            Some(&claim),
            &format!("retire-{conversation}"),
        )
        .unwrap();
        complete_worker_job(
            &client,
            task,
            &claim,
            "cancelled",
            task,
            json!({}),
            now(),
            &format!("close-{conversation}"),
        )
        .unwrap();
        let later = json!({"user_id":1,"conversation_id":conversation,"command_id":format!("note-{conversation}"),
            "turn_id":format!("note-{conversation}"),"actor":"assistant","kind":"reply",
            "projection":{"content":"Keep this later Turn"}});
        let retained_note = client
            .command(
                "turn.append_settled",
                later.as_object(),
                Some(&format!("note-{conversation}")),
                None,
            )
            .unwrap();
        if rewind {
            let branch_payload = json!({
                "conversation_id":conversation,"user_id":1,"parent_turn_id":format!("note-{conversation}"),
                "expected_projection_revision":retained_note["turn"]["projectionRevision"],
                "title":"Retain this saved branch",
            });
            let command = format!("branch-{conversation}");
            let branch = if let Some(sql) = &sql {
                sql.seed("turn.branch.create", branch_payload, &command)
            } else {
                client
                    .command(
                        "turn.branch.create",
                        branch_payload.as_object(),
                        Some(&command),
                        None,
                    )
                    .unwrap()
            };
            assert_eq!(branch["lane"]["title"], "Retain this saved branch");
        }
        (turn.to_owned(), attempt.to_owned())
    };
    let enqueue = |conversation: &str, turn: &str, old_attempt: &str| {
        let route = format!("/api/v4/conversations/{conversation}/turns/{turn}/attempts");
        let before = read_turn_record(&client, 1, conversation, turn).unwrap();
        if sqlite {
            let metadata = client
                .query(
                    "conversation.get",
                    json!({
                        "user_id":1,"conv_id":conversation,"derive_messages":false,
                    })
                    .as_object(),
                    None,
                    None,
                )
                .unwrap();
            let attempt = read_attempt(&client, 1, old_attempt, true).unwrap();
            let mut moved = attempt["config"].clone();
            let other = root.join("different-managed-workspace");
            moved["_conversationWorkspace"]["path"] = json!(other);
            moved["projectPath"] = json!(other);
            moved["projectPaths"] = json!([other]);
            let command = format!("moved-workspace-{conversation}");
            let payload = json!({
                "user_id":1,"conversation_id":conversation,"turn_id":turn,
                "command_id":command,"operation":operation,"dispatch_mode":"conversation_executor",
                "expected_conversation_revision":metadata["metadata"]["rev"],
                "expected_projection_revision":before["projectionRevision"],"resume_anchor":{},
                "dispatch_principal":moved["_conversationExecutionIdentity"]["principal"],"config":moved,
            });
            let rejected = client
                .command(
                    "turn.attempt.create",
                    payload.as_object(),
                    Some(&command),
                    None,
                )
                .unwrap_err();
            assert_eq!(rejected.code, "database_conflict", "{rejected:?}");
            assert_eq!(
                read_turn_record(&client, 1, conversation, turn).unwrap(),
                before
            );
        }
        let mut body = json!({"commandId":format!("resume-{conversation}"),"operation":operation,
            "expectedProjectionRevision":before["projectionRevision"],
            "resumeAnchor":{"bogus":true},"config":{"model":"gpt-4.1","checkpointArchiveId":"unowned"}});
        let attempt_response = |value: &Value| {
            request_with_body(server.address, "POST", &route, None, &value.to_string())
        };
        let forged = attempt_response(&body);
        body["resumeAnchor"] = json!({});
        let wrong_operation = rewind.then(|| {
            let mut plain = body.clone();
            plain["operation"] = json!("continue");
            attempt_response(&plain)
        });
        let mut discard = body.clone();
        discard["discardLaterTurnIds"] = json!([format!("note-{conversation}")]);
        post(&server, &route, &discard, 400);
        let accepted = post(&server, &route, &body, 200);
        assert!(forged.starts_with("HTTP/1.1 409 "), "{forged}");
        if let Some(response) = wrong_operation {
            assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
        }
        assert_eq!(accepted["data"]["deletedTurnIds"], json!([]));
        let attempt = &accepted["data"]["attempt"];
        assert_eq!(attempt["operation"], operation);
        assert_eq!(attempt["turnId"], turn);
        if rewind {
            assert_eq!(attempt["resumeAnchor"]["keptToolRounds"], 1);
            let projection = &accepted["data"]["turn"]["projection"];
            assert_eq!(projection["content"], "");
            assert_eq!(projection["toolRounds"][0]["toolCallId"], "retained");
            assert_eq!(projection["rolledBack"][0]["content"], draft);
        }
        assert_eq!(
            post(&server, &route, &body, 200)["data"]["attempt"],
            *attempt
        );
        let id = attempt["attemptId"].as_str().unwrap();
        let execution = read_attempt(&client, 1, id, true).unwrap();
        assert_eq!(
            execution["config"]["_resumeSource"]["attemptId"],
            old_attempt
        );
        assert_eq!(
            execution["config"]["_checkpointArchiveId"],
            format!("ckpt-{old_attempt}")
        );
        id.to_owned()
    };
    let (good_turn, good_source) = prepare("checked-continue", false);
    let (held_turn, held_source) = prepare("unreceipted-continue", true);
    let good = enqueue("checked-continue", &good_turn, &good_source);
    let held = enqueue("unreceipted-continue", &held_turn, &held_source);

    let mock = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = mock.local_addr().unwrap();
    let output = mpsc::channel();
    let (sent, received) = output;
    let listener = mock.try_clone().unwrap();
    let serving = thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
        let mut wire = BufReader::new(client);
        let mut size = 0;
        loop {
            let mut line = String::new();
            wire.read_line(&mut line).unwrap();
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = value.trim().parse().unwrap();
            }
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        let mut bytes = vec![0; size];
        wire.read_exact(&mut bytes).unwrap();
        sent.send(serde_json::from_slice::<Value>(&bytes).unwrap())
            .unwrap();
        let chunk = json!({"choices":[{"index":0,"delta":{"content":"Continued from receipts"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":30,"completion_tokens":5}});
        let stream = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        write!(wire.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}", stream.len()).unwrap();
    });
    let state = root.join("data/execution-service.json");
    let log_path = root.join("resident.stderr");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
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
            .stderr(log)
            .spawn()
            .unwrap(),
        address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log_path);
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let good_state = read_attempt(&client, 1, &good, false).unwrap();
        let held_state = read_attempt(&client, 1, &held, false).unwrap();
        assert_ne!(
            good_state["status"],
            "failed",
            "recoverable Turn refused: {}",
            read_turn_record(&client, 1, "checked-continue", &good_turn).unwrap()["settlement"]
        );
        assert_ne!(
            held_state["status"], "completed",
            "unreceipted Turn called the provider"
        );
        if good_state["status"] == "completed" && held_state["status"] == "failed" {
            break;
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "good={good_state} held={held_state}\n{}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }
    let prompt = received.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(prompt["messages"]
        .to_string()
        .contains("already committed fixture result"));
    assert!(!prompt["messages"]
        .to_string()
        .contains("Keep this later Turn"));
    assert!(!prompt["messages"].to_string().contains(draft));
    serving.join().unwrap();
    mock.set_nonblocking(true).unwrap();
    assert!(
        matches!(mock.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "unreceipted source must not call the provider"
    );
    let result = read_turn_record(&client, 1, "checked-continue", &good_turn).unwrap();
    assert_eq!(result["projection"]["content"], "Continued from receipts");
    assert_eq!(
        result["projection"]["usage"]["inputTokens"],
        if rewind { 140 } else { 120 }
    );
    assert_eq!(
        result["projection"]["usage"]["outputTokens"],
        if rewind { 19 } else { 15 }
    );
    assert_eq!(
        result["projection"]["toolRounds"][0]["toolCallId"],
        "retained"
    );
    if rewind {
        assert_eq!(result["projection"]["rolledBack"][0]["content"], draft);
        assert_eq!(
            result["projection"]["rolledBack"][0]["attemptId"],
            good_source
        );
    }
    let refused = read_turn_record(&client, 1, "unreceipted-continue", &held_turn).unwrap();
    assert_eq!(
        refused["settlement"]["error"]["code"],
        "checkpoint_usage_unconfirmed"
    );
    let later = read_turn_record(&client, 1, "checked-continue", "note-checked-continue").unwrap();
    assert_eq!(later["projection"]["content"], "Keep this later Turn");
    if rewind {
        assert_eq!(refused["projection"]["rolledBack"][0]["content"], draft);
        assert_eq!(
            later["projection"]["_branchLanes"][0]["title"],
            "Retain this saved branch"
        );
    }
}

#[test]
fn scoped_live_guidance_answers_the_running_attempt_over_http() {
    verify_guidance_http(false, GuidanceFixture::Ordinary);
}

#[test]
fn sqlite_ordinary_live_human_guidance() {
    verify_guidance_http(false, GuidanceFixture::SqliteOrdinary);
}

#[test]
fn tofudb_ordinary_live_human_guidance() {
    verify_guidance_http(false, GuidanceFixture::TofuDbOrdinary);
}

#[test]
fn sqlite_ordinary_late_human_guidance() {
    verify_guidance_http(true, GuidanceFixture::SqliteOrdinary);
}

#[test]
fn tofudb_ordinary_late_human_guidance() {
    verify_guidance_http(true, GuidanceFixture::TofuDbOrdinary);
}

#[test]
fn sqlite_expired_lease_takeover_preserves_human_guidance() {
    verify_guidance_http(true, GuidanceFixture::AutomaticTakeover { sqlite: true });
}

#[test]
fn tofudb_expired_lease_takeover_preserves_human_guidance() {
    verify_guidance_http(true, GuidanceFixture::AutomaticTakeover { sqlite: false });
}

#[test]
fn late_guidance_resumes_after_worker_exit_without_reasking_or_rebilling() {
    verify_guidance_http(true, GuidanceFixture::Ordinary);
}

#[test]
fn sqlite_coordinator_live_human_guidance() {
    verify_guidance_http(false, GuidanceFixture::Coordinator { sqlite: true });
}

#[test]
fn tofudb_coordinator_live_human_guidance() {
    verify_guidance_http(false, GuidanceFixture::Coordinator { sqlite: false });
}

#[test]
fn sqlite_coordinator_rebound_live_human_guidance() {
    verify_guidance_http(false, GuidanceFixture::ReboundCoordinator { sqlite: true });
}

#[test]
fn sqlite_coordinator_late_human_guidance() {
    verify_guidance_http(true, GuidanceFixture::Coordinator { sqlite: true });
}

#[test]
fn tofudb_coordinator_late_human_guidance() {
    verify_guidance_http(true, GuidanceFixture::Coordinator { sqlite: false });
}

enum GuidanceFixture {
    Ordinary,
    SqliteOrdinary,
    TofuDbOrdinary,
    AutomaticTakeover { sqlite: bool },
    Coordinator { sqlite: bool },
    ReboundCoordinator { sqlite: bool },
}

#[test]
fn sqlite_coordinator_rebound_human_guidance() {
    verify_guidance_http(true, GuidanceFixture::ReboundCoordinator { sqlite: true });
}

#[test]
fn tofudb_coordinator_rebound_human_guidance() {
    verify_guidance_http(true, GuidanceFixture::ReboundCoordinator { sqlite: false });
}

fn verify_guidance_http(late: bool, fixture: GuidanceFixture) {
    use tofu_core_rs::engine::recovery::{
        retire_dead_source_attempt, verify_process_dead, DeadProcessProof, RetireSourceRequest,
    };
    use tofu_core_rs::engine::resident::{CommandControlClient, ControlEndpoint};
    use tofu_core_rs::engine::serve::WORKER_LEASE_MS;
    use tofu_core_rs::engine::storage_v2::{
        read_all_task_events, read_checkpoint_archive, read_resume_source_plan,
    };

    const QUESTION_INPUT_TOKENS: u64 = 12;
    const QUESTION_OUTPUT_TOKENS: u64 = 7;
    const ANSWER_INPUT_TOKENS: u64 = 10;
    const ANSWER_OUTPUT_TOKENS: u64 = 5;
    let root = scratch(if late {
        "late-guidance"
    } else {
        "scoped-live-guidance"
    });
    let coordinator = matches!(
        fixture,
        GuidanceFixture::Coordinator { .. } | GuidanceFixture::ReboundCoordinator { .. }
    );
    let sqlite = matches!(
        fixture,
        GuidanceFixture::Coordinator { sqlite: true }
            | GuidanceFixture::ReboundCoordinator { sqlite: true }
            | GuidanceFixture::AutomaticTakeover { sqlite: true }
            | GuidanceFixture::SqliteOrdinary
    );
    let rebound = matches!(fixture, GuidanceFixture::ReboundCoordinator { .. });
    let automatic = matches!(fixture, GuidanceFixture::AutomaticTakeover { .. });
    let standalone_tofudb =
        !sqlite && (coordinator || automatic || matches!(fixture, GuidanceFixture::TofuDbOrdinary));
    let registered_model = sqlite || standalone_tofudb;
    let sql = sqlite.then(|| Sidecar::start(&root));
    let standalone = standalone_tofudb.then(|| start_native_authority(&root, false));
    let native = (!registered_model).then(|| {
        authority_with_database(Some(Arc::new(Mutex::new(
            AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
        ))))
    });
    let (connection, client) = if let Some(standalone) = &standalone {
        super::swarm_dispatch::connect(&root, standalone)
    } else {
        let connection = if let Some(sql) = &sql {
            json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
                "backend":"sqlite","protocol":"storage.v1","ownerId":1})
        } else {
            json!({"host":"127.0.0.1","port":native.as_ref().unwrap().port,"token":TOKEN,
                "tenantId":1,"ownerId":1})
        };
        (connection.clone(), connect_authority(&root, &connection))
    };
    let conversation = if coordinator {
        "coordinator-actual-guidance"
    } else {
        "guide-actual-resident"
    };
    let model = if registered_model {
        super::swarm_dispatch::MODEL
    } else {
        "gpt-4.1"
    };
    let project = root.join("project");
    let mut config = json!({"model":model});
    if coordinator {
        std::fs::create_dir(&project).unwrap();
        config["projectPath"] = json!(project);
    }
    let create = json!({"user_id":1,"conv_id":conversation,"settings":config});
    client
        .command(
            "conversation.create",
            create.as_object(),
            Some(conversation),
            None,
        )
        .unwrap();
    let mock = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = mock.local_addr().unwrap();
    let bind_coordinator = |version, command: &str| {
        let project = project.to_str().unwrap();
        let binding = json!({
            "namespace":"project.coordination.binding.v1",
            "key":format!("1:{}", tofu_project::dispatch_repo_ext::seg_key(project)),
            "user_id":1,"expected_version":version,"value":{
                "user_id":1,"projectPath":project,"conversationId":conversation,
            },
        });
        if let Some(sql) = &sql {
            sql.seed("record.put", binding, command);
        } else {
            client
                .command("record.put", binding.as_object(), Some(command), None)
                .unwrap();
        }
    };
    if coordinator {
        bind_coordinator(0, "coordinator-guidance-binding");
    }
    if registered_model {
        let mut catalog = super::paper_podcast_reads::routing(address, false, 1);
        catalog["document"]["models"][0]["context_window"] = json!(128000);
        catalog["document"]["offerings"][0]["context_window"] = json!(128000);
        catalog["document"]["offerings"][0]["actual_pricing"] = json!({
            "input":0,"output":0,"cache_read":0,"cache_write":0,
            "currency":"USD","unit":"per_million_tokens",
        });
        client
            .command(
                "model_routing.commit",
                catalog.as_object(),
                Some("coordinator-guidance-model"),
                None,
            )
            .unwrap();
    }
    let server = launch_server(&root, &connection, true);
    let started = post(
        &server,
        &format!("/api/v4/conversations/{conversation}/turns"),
        &json!({"commandId":"original","message":"Ask about a target","config":config}),
        200,
    );
    let turn_id = started["data"]["turn"]["turnId"].as_str().unwrap();
    let attempt_id = started["data"]["attempt"]["attemptId"].as_str().unwrap();

    let stored = read_attempt(&client, 1, attempt_id, true).unwrap();
    if coordinator {
        assert_eq!(
            stored["config"]["_coordinatorReportScope"]["coordinatorId"],
            conversation
        );
    }
    if sqlite && !coordinator {
        let envelope = &stored["config"]["_conversationExecutionIdentity"];
        let workspace = &stored["config"]["_conversationWorkspace"];
        assert_eq!(envelope["attended"], true);
        assert_eq!(envelope["principal"]["owner_user_id"], 1);
        assert_eq!(envelope["principal"].get("tenant_id"), Some(&Value::Null));
        assert_eq!(workspace["kind"], "managed");
        assert_eq!(workspace["ownerUserId"], 1);
        assert_eq!(workspace["conversationId"], conversation);
        assert!(
            stored["config"].get("_coordinatorReportScope").is_none(),
            "{stored}"
        );
    }
    let (sent, received) = mpsc::channel();
    let serving = thread::spawn(move || {
        for reply_to_tool in [false, true] {
            let (client, _) = mock.accept().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(client);
            let mut size = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = value.trim().parse().unwrap();
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).unwrap();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            let frames = if reply_to_tool {
                sent.send(payload).unwrap();
                vec![
                    json!({"choices":[{"index":0,"delta":{"content":"Answered the live question"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":ANSWER_INPUT_TOKENS,"completion_tokens":ANSWER_OUTPUT_TOKENS}}),
                ]
            } else {
                vec![
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"ask-live","type":"function",
                    "function":{"name":"ask_human","arguments":"{\"question\":\"Which target?\"}"}}]},"finish_reason":null}]}),
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
                        "usage":{"prompt_tokens":QUESTION_INPUT_TOKENS,"completion_tokens":QUESTION_OUTPUT_TOKENS}}),
                ]
            };
            let mut stream = String::new();
            for frame in frames {
                stream.push_str(&format!("data: {frame}\n\n"));
            }
            stream.push_str("data: [DONE]\n\n");
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",stream.len()).unwrap();
        }
    });

    let state = root.join("data/execution-service.json");
    let log_path = root.join("resident.stderr");
    let spawn_worker = |takeover| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .env(
                "TOFU_FIXTURE_WORKER_ID",
                if takeover {
                    "checkpoint-takeover-resident"
                } else {
                    "checkpoint-fixture-resident"
                },
            )
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log_path).unwrap());
        if registered_model {
            command.env_remove("TOFU_CHECKPOINT_MOCK");
        } else {
            command.env("TOFU_CHECKPOINT_MOCK", format!("http://{address}"));
        }
        RunningServer {
            child: command.spawn().unwrap(),
            address,
            data_dir: root.clone(),
            stderr: Arc::new(Mutex::new(String::new())),
        }
    };
    let mut worker = spawn_worker(false);
    wait_for_resident_ready(&mut worker, &state, &log_path);
    let deadline = Instant::now() + Duration::from_secs(25);
    let (current_turn, guidance_id) = loop {
        let current = read_turn_record(&client, 1, conversation, turn_id).unwrap();
        let guidance = current["projection"]["toolRounds"]
            .as_array()
            .and_then(|rounds| {
                rounds
                    .iter()
                    .find(|round| round["status"] == "awaiting_human")
                    .and_then(|round| round["guidanceId"].as_str())
                    .map(str::to_owned)
            });
        if let Some(guidance) = guidance.filter(|_| {
            !late
                || read_checkpoint_archive(&client, 1, conversation, &format!("ckpt-{attempt_id}"))
                    .is_ok_and(|archive| !archive.is_null())
        }) {
            break (current, guidance);
        }
        assert!(
            Instant::now() < deadline && worker.child.try_wait().unwrap().is_none(),
            "waiting for initial guidance: {current}\n{}",
            std::fs::read_to_string(&log_path).unwrap(),
        );
        thread::sleep(Duration::from_millis(25));
    };
    let route = format!("/api/v4/conversations/{conversation}/turns/{turn_id}/attempts");
    let command_id = if late { "answer-late" } else { "answer-live" };
    let answered_attempt = if late {
        if automatic {
            let revision = current_turn["projectionRevision"].as_u64().unwrap();
            let running =
                read_resume_source_plan(&client, 1, conversation, turn_id, attempt_id, revision)
                    .unwrap();
            assert_eq!(running, json!({"status":"source_unavailable"}));
        }
        let pid = worker.child.id();
        worker.child.kill().unwrap();
        worker.child.wait().unwrap();
        verify_process_dead(pid).unwrap();
        let task_id = format!("conversation-attempt:{attempt_id}");
        let source_events = read_all_task_events(&client, &task_id).unwrap();
        let archive =
            read_checkpoint_archive(&client, 1, conversation, &format!("ckpt-{attempt_id}"))
                .unwrap();
        let witness = tofu_db::pending_guidance::PendingGuidanceWitness::from_checkpoint(
            &archive["archive"]["receipt"],
        )
        .expect("checkpoint from the model's actual ask_human call");
        assert_eq!(witness.guidance_id, guidance_id);
        let paid_round = witness
            .paid_round(&source_events)
            .expect("the original tool call has one completed provider usage receipt");
        assert_eq!(paid_round["tokensIn"], QUESTION_INPUT_TOKENS);
        assert_eq!(paid_round["tokensOut"], QUESTION_OUTPUT_TOKENS);
        let query = json!({"task_id":task_id,"user_id":1});
        let job = client
            .query("worker_job.get", query.as_object(), None, None)
            .unwrap();
        let claim = WorkerClaim::from_job_document(&job, "checkpoint-fixture-resident").unwrap();
        if automatic {
            worker = spawn_worker(false);
            wait_for_resident_ready(&mut worker, &state, &log_path);
            let deadline =
                Instant::now() + Duration::from_millis(WORKER_LEASE_MS) + FIXTURE_STARTUP_TIMEOUT;
            loop {
                let recovered = client
                    .query("worker_job.get", query.as_object(), None, None)
                    .unwrap();
                if !matches!(recovered["status"].as_str(), Some("pending" | "running")) {
                    assert_eq!(
                        recovered["status"],
                        "cancelled",
                        "{recovered}\n{}",
                        std::fs::read_to_string(&log_path).unwrap()
                    );
                    assert_eq!(
                        recovered["error"]["code"], "server_restart_retired",
                        "{recovered}"
                    );
                    assert_eq!(recovered["claimOwner"], "checkpoint-fixture-resident");
                    assert!(
                        recovered["fencingToken"].as_u64().unwrap() > claim.fencing_token,
                        "{recovered}"
                    );
                    let stderr = std::fs::read_to_string(&log_path).unwrap();
                    assert!(
                        !stderr.contains("command_id was reused for a different request"),
                        "{stderr}"
                    );
                    assert!(
                        received.try_recv().is_err(),
                        "takeover answered the human question"
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "waiting for real worker lease takeover: {recovered}\n{}",
                    std::fs::read_to_string(&log_path).unwrap()
                );
                thread::sleep(Duration::from_millis(100));
            }
        } else if sqlite {
            let next_sequence = source_events.last().unwrap()["sequence"].as_u64().unwrap() + 1;
            let identity = StorageIdentity {
                owner_user_id: 1,
                conversation_id: conversation.into(),
                turn_id: turn_id.into(),
                attempt_id: attempt_id.into(),
                task_id: task_id.clone(),
            };
            retire_attempt_interrupted(
                &client,
                &identity,
                current_turn["projectionRevision"].as_u64().unwrap(),
                current_turn["projection"].as_object().unwrap().clone(),
                next_sequence,
                "server_restart",
                now(),
                Some(&claim),
                "retire-late-guidance-source",
            )
            .unwrap();
        } else {
            retire_dead_source_attempt(
                &client,
                &RetireSourceRequest {
                    owner_user_id: 1,
                    conversation_id: conversation.into(),
                    turn_id: turn_id.into(),
                    source_attempt_id: attempt_id.into(),
                    proof: DeadProcessProof::WorkerTakeoverClaim(claim.clone()),
                    cause: "server_restart".into(),
                    now_ms: now(),
                    command_id: "retire-late-guidance-source".into(),
                },
            )
            .unwrap();
        }
        if !automatic {
            complete_worker_job(
                &client,
                &task_id,
                &claim,
                "cancelled",
                &task_id,
                json!({"code":"server_restart_retired"}),
                now(),
                "close-late-guidance-source",
            )
            .unwrap();
        }
        let held = read_turn_record(&client, 1, conversation, turn_id).unwrap();
        let offer = &held["settlement"]["resumeOptions"][0];
        assert_eq!(offer["operation"], "answer_guidance", "{held}");
        assert_eq!(offer["anchor"]["guidanceId"], guidance_id);
        let revision = held["projectionRevision"].as_u64().unwrap();
        if automatic {
            let pinned =
                read_resume_source_plan(&client, 1, conversation, turn_id, attempt_id, revision)
                    .unwrap();
            assert_eq!(
                pinned,
                json!({"status":"source_pinned","sourceStatus":"interrupted",
                "conversationId":conversation,"turnId":turn_id,"attemptId":attempt_id,"projectionRevision":revision})
            );
            let stale = read_resume_source_plan(
                &client,
                1,
                conversation,
                turn_id,
                attempt_id,
                revision - 1,
            )
            .unwrap();
            assert_eq!(stale, json!({"status":"stale_source"}));
            if sqlite {
                let foreign = json!({"user_id":2,"conversation_id":conversation,"turn_id":turn_id,
                    "attempt_id":attempt_id,"projection_revision":revision});
                let error = client
                    .query("turn.resume.plan.read", foreign.as_object(), None, None)
                    .unwrap_err();
                assert_eq!(error.code, "database_forbidden");
            }
        }
        let mut request = json!({"commandId":command_id,"operation":"answer_guidance","config":{"model":model},
            "humanResponse":" Keep my exact answer ","expectedProjectionRevision":revision});
        let mut stale = request.clone();
        stale["expectedProjectionRevision"] = json!(revision - 1);
        let stale_response =
            request_with_body(server.address, "POST", &route, None, &stale.to_string());
        let mut mismatched = request.clone();
        mismatched["resumeAnchor"] = json!({"guidanceId":"different-question"});
        let mismatched_response = request_with_body(
            server.address,
            "POST",
            &route,
            None,
            &mismatched.to_string(),
        );
        request["resumeAnchor"] = offer["anchor"].clone();
        if coordinator {
            let mut forged = request.clone();
            let source = read_attempt(&client, 1, attempt_id, true).unwrap();
            forged["config"]["_coordinatorReportScope"] =
                source["config"]["_coordinatorReportScope"].clone();
            post(&server, &route, &forged, 403);
        }
        if rebound {
            bind_coordinator(1, "replace-coordinator-guidance-binding");
            let refusal = post(&server, &route, &request, 409);
            assert_eq!(refusal["code"], "database_conflict");
            assert_eq!(
                read_turn_record(&client, 1, conversation, turn_id).unwrap(),
                held
            );
            assert!(received.try_recv().is_err());
            return;
        }
        if sqlite && !coordinator {
            let metadata = client
                .query(
                    "conversation.get",
                    json!({
                        "user_id":1,"conv_id":conversation,"derive_messages":false,
                    })
                    .as_object(),
                    None,
                    None,
                )
                .unwrap();
            let mut config = stored["config"].clone();
            let other = root.join("different-managed-workspace");
            config["_conversationWorkspace"]["path"] = json!(other);
            config["projectPath"] = json!(other);
            config["projectPaths"] = json!([other]);
            config["_humanGuidanceAnswer"] = json!({"response":"Moved workspace"});
            config["_dispatchRequestStartedAtMs"] = json!(now());
            let command = "late-guidance-different-workspace";
            let payload = json!({
                "user_id":1,"conversation_id":conversation,"turn_id":turn_id,
                "command_id":command,"operation":"answer_guidance","dispatch_mode":"conversation_executor",
                "expected_conversation_revision":metadata["metadata"]["rev"],
                "expected_projection_revision":revision,"resume_anchor":offer["anchor"],
                "dispatch_principal":config["_conversationExecutionIdentity"]["principal"],"config":config,
            });
            let error = client
                .command(
                    "turn.attempt.create",
                    payload.as_object(),
                    Some(command),
                    None,
                )
                .unwrap_err();
            assert_eq!(error.code, "database_conflict", "{error:?}");
            assert_eq!(
                read_turn_record(&client, 1, conversation, turn_id).unwrap(),
                held
            );
            assert!(received.try_recv().is_err());
        }
        if sqlite {
            request.as_object_mut().unwrap().remove("resumeAnchor");
        }
        let accepted = post(&server, &route, &request, 200);
        assert!(
            stale_response.starts_with("HTTP/1.1 409 ")
                && stale_response.contains("turn_projection_stale"),
            "{stale_response}"
        );
        assert!(
            mismatched_response.starts_with("HTTP/1.1 409 "),
            "{mismatched_response}"
        );
        let next = accepted["data"]["attempt"]["attemptId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(next, attempt_id);
        if !coordinator && registered_model {
            let continued = read_attempt(&client, 1, &next, true).unwrap();
            for key in [
                "_conversationWorkspace",
                "projectPath",
                "projectPaths",
                "readOnlyPaths",
            ] {
                assert_eq!(continued["config"][key], stored["config"][key], "{key}");
            }
            let original = &stored["config"]["_conversationExecutionIdentity"]["principal"];
            assert_eq!(
                continued["config"]["_conversationExecutionIdentity"]["principal"],
                *original
            );
        }
        assert_eq!(
            accepted["data"]["attempt"]["resumeAnchor"]["guidanceId"],
            guidance_id
        );
        assert_eq!(accepted["data"]["idempotentReplay"], false);
        let replay = post(&server, &route, &request, 200);
        assert_eq!(replay["data"]["attempt"]["attemptId"], next);
        assert_eq!(replay["data"]["idempotentReplay"], true);
        request["humanResponse"] = json!("Different answer");
        post(&server, &route, &request, 409);
        if !automatic {
            worker = spawn_worker(true);
            wait_for_resident_ready(&mut worker, &state, &log_path);
        }
        next
    } else {
        let endpoint = ControlEndpoint::from_current_service_state(&state).unwrap();
        let tenant = if sqlite { Value::Null } else { json!(1) };
        let revision = current_turn["projectionRevision"].as_u64().unwrap();
        for (owner, tenant, conv, target, attempt) in [
            (2, tenant.clone(), conversation, turn_id, attempt_id),
            (1, json!(2), conversation, turn_id, attempt_id),
            (
                1,
                tenant.clone(),
                "different-conversation",
                turn_id,
                attempt_id,
            ),
            (
                1,
                tenant.clone(),
                conversation,
                "different-turn",
                attempt_id,
            ),
            (
                1,
                tenant.clone(),
                conversation,
                turn_id,
                "different-attempt",
            ),
        ] {
            let response = CommandControlClient::call(&endpoint,"guidance_answer",&guidance_id,owner,json!({
                "response":"forged","liveCommand":{"target":{"tenantId":tenant,"conversationId":conv,
                    "turnId":target,"attemptId":attempt},"commandId":"forged","expectedProjectionRevision":revision},
            }),None).unwrap();
            assert!(response.is_null());
        }
        let stale = CommandControlClient::call(&endpoint, "guidance_answer", &guidance_id, 1, json!({
            "response":"stale worker frame","liveCommand":{"target":{"tenantId":tenant,"conversationId":conversation,
                "turnId":turn_id,"attemptId":attempt_id},"commandId":"stale-frame","expectedProjectionRevision":revision - 1},
        }),None).unwrap_err();
        assert_eq!(stale.code, "turn_projection_stale");
        let mut request = json!({"commandId":command_id,"operation":"answer_guidance","config":{},
            "guidanceId":guidance_id,"humanResponse":" Keep my exact answer ","expectedProjectionRevision":revision});
        let mut wrong_question = request.clone();
        wrong_question["guidanceId"] = json!("another-question");
        let wrong_question_response = request_with_body(
            server.address,
            "POST",
            &route,
            None,
            &wrong_question.to_string(),
        );
        request["expectedProjectionRevision"] = json!(revision - 1);
        let stale_response =
            request_with_body(server.address, "POST", &route, None, &request.to_string());
        request["expectedProjectionRevision"] = json!(revision);
        if coordinator {
            let source = read_attempt(&client, 1, attempt_id, true).unwrap();
            let mut forged = request.clone();
            forged["config"]["_coordinatorReportScope"] =
                source["config"]["_coordinatorReportScope"].clone();
            post(&server, &route, &forged, 403);
        }
        if rebound {
            bind_coordinator(1, "replace-live-coordinator-guidance-binding");
            let refusal = post(&server, &route, &request, 409);
            assert_eq!(refusal["code"], "database_conflict");
            assert_eq!(
                read_turn_record(&client, 1, conversation, turn_id).unwrap(),
                current_turn
            );
            assert!(received.try_recv().is_err());
            return;
        }
        let accepted = post(&server, &route, &request, 200);
        assert!(accepted["data"]["attempt"].get("config").is_none());
        assert!(
            wrong_question_response.starts_with("HTTP/1.1 404 "),
            "{wrong_question_response}"
        );
        assert!(
            stale_response.starts_with("HTTP/1.1 409 ")
                && stale_response.contains("turn_projection_stale"),
            "{stale_response}"
        );
        assert_eq!(accepted["data"]["attempt"]["attemptId"], attempt_id);
        // The first response can recover the accepted command from storage if
        // the resident's acknowledgement misses the control deadline.
        assert!(
            accepted["data"]["idempotentReplay"].is_boolean(),
            "{accepted}"
        );
        let stored = read_turn_record(&client, 1, conversation, turn_id).unwrap();
        let question = stored["projection"]["toolRounds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|round| round["guidanceId"] == guidance_id)
            .expect("the original question retains the accepted answer");
        assert_eq!(question["guidanceAnswerCommandId"], command_id);
        assert_eq!(question["guidanceAnswerAttemptId"], attempt_id);
        assert_eq!(question["guidanceResponse"], " Keep my exact answer ");
        let replay = post(&server, &route, &request, 200);
        assert_eq!(replay["data"]["attempt"]["attemptId"], attempt_id);
        assert_eq!(replay["data"]["idempotentReplay"], true);
        let mut different = request.clone();
        different["humanResponse"] = json!("Different answer");
        post(&server, &route, &different, 409);
        different = request;
        different["commandId"] = json!("different-command");
        post(&server, &route, &different, 409);
        attempt_id.to_owned()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let wire = loop {
        if let Ok(wire) = received.try_recv() {
            break wire;
        }
        let turn = read_turn_record(&client, 1, conversation, turn_id).unwrap();
        assert!(
            turn["status"] != "failed" && turn["status"] != "interrupted",
            "{turn}"
        );
        assert!(
            Instant::now() < deadline && worker.child.try_wait().unwrap().is_none(),
            "No provider continuation for {turn}\n{}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    };
    if late {
        let messages = wire["messages"].as_array().unwrap();
        let calls = messages
            .iter()
            .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten())
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 1, "{wire}");
        assert_eq!(calls[0]["function"]["name"], "ask_human");
        assert_eq!(messages.iter().filter(|m| m["role"] == "tool").count(), 1);
    }
    let tool = wire["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let answer: Value = serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
    assert_eq!(answer["response"], " Keep my exact answer ");
    serving.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let turn = read_turn_record(&client, 1, conversation, turn_id).unwrap();
        if turn["status"] == "completed" {
            assert_eq!(turn["projection"]["content"], "Answered the live question");
            let receipts: Vec<_> = turn["projection"]["toolRounds"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|round| round["guidanceId"] == guidance_id)
                .collect();
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0]["guidanceAnswerAttemptId"], answered_attempt);
            assert_eq!(receipts[0]["guidanceAnswerCommandId"], command_id);
            assert_eq!(
                turn["projection"]["usage"]["inputTokens"],
                QUESTION_INPUT_TOKENS + ANSWER_INPUT_TOKENS
            );
            assert_eq!(
                turn["projection"]["usage"]["outputTokens"],
                QUESTION_OUTPUT_TOKENS + ANSWER_OUTPUT_TOKENS
            );
            break;
        }
        assert!(
            Instant::now() < deadline && worker.child.try_wait().unwrap().is_none(),
            "{turn}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn unattended_multi_hop_checkpoint_resume_preserves_cumulative_usage_cost_api_rounds_and_turn_timing(
) {
    use tofu_core_rs::engine::storage_v2::{create_successor_attempt, dispatch_attempt_worker};

    let root = scratch("unattended-multi-hop-accounting");
    let native = authority_with_database(Some(Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ))));
    let connection = json!({
        "host": "127.0.0.1",
        "port": native.port,
        "token": TOKEN,
        "tenantId": 1,
        "ownerId": 1,
    });
    let client = Arc::new(connect_authority(&root, &connection));
    let server = launch_server(&root, &connection, true);
    let conversation = "multi-hop-restart-accounting";
    let create = json!({"user_id": 1, "conv_id": conversation, "settings": {"model": "gpt-4.1"}});
    client
        .command(
            "conversation.create",
            create.as_object(),
            Some(conversation),
            None,
        )
        .unwrap();
    let born = post(
        &server,
        &format!("/api/v4/conversations/{conversation}/turns"),
        &json!({"commandId": "start-multi-hop", "message": "Fix favicon across restarts", "config": {"model": "gpt-4.1"}}),
        200,
    );
    let turn_id = born["data"]["turn"]["turnId"].as_str().unwrap().to_owned();
    let att1 = born["data"]["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let task1 = born["data"]["attempt"]["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    let turn_created_at = born["data"]["turn"]["createdAt"].as_u64().unwrap();

    // ── Attempt 1: runs 1 tool round (5000 in / 300 out / 4000 cached), saves checkpoint, hard-killed.
    let claimed1 = claim_next_worker_job(
        &client,
        "hop-worker-1",
        &["conversation-attempt"],
        now(),
        60_000,
        "claim-hop-1",
    )
    .unwrap();
    let claim1 = WorkerClaim::from_job_document(&claimed1, "hop-worker-1").unwrap();
    start_attempt(&client, 1, &att1, &task1, &claim1, None, "start-hop-1").unwrap();
    let initial1 = read_turn_record(&client, 1, conversation, &turn_id).unwrap();
    let id1 = StorageIdentity {
        owner_user_id: 1,
        conversation_id: conversation.into(),
        task_id: task1.clone(),
        turn_id: turn_id.clone(),
        attempt_id: att1.clone(),
    };
    let durable1 = StorageV2DurableStore::new(
        Arc::clone(&client),
        id1.clone(),
        CheckpointArchive {
            archive_id: format!("ckpt-{att1}"),
            created_at_ms: now(),
        },
        Arc::new(LiveProjection::new(
            initial1["projectionRevision"].as_u64().unwrap(),
            1,
            String::new(),
            String::new(),
            Vec::new(),
        )),
        Arc::new(Requeue),
    )
    .unwrap()
    .with_publication_fence(claim1.to_json(), None);
    let mut ev1 = Emitter::new(&task1, &att1);
    let paid1 = TurnUsageTotals::default().record_round(
        1,
        "gpt-4.1",
        "R1",
        &json!({
            "prompt_tokens": 5_000,
            "completion_tokens": 300,
            "prompt_tokens_details": {"cached_tokens": 4_000},
            "stream_elapsed_ms": 4_200,
            "ttft_ms": 950,
        }),
    );
    durable1
        .record_events(&[
            ev1.emit("round_start", json!({"roundNum": 1})).unwrap(),
            ev1.emit("round_usage", paid1).unwrap(),
            ev1.emit(
                "delta_reset",
                json!({"roundNum": 1, "discard": false, "contentEpoch": 1}),
            )
            .unwrap(),
            ev1.emit(
                "tool_start",
                json!({
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "hop1-call",
                    "toolName": "read_file",
                    "toolArgs": "{}",
                    "query": "Read hop1 file",
                    "tStart": turn_created_at + 10,
                    "status": "searching",
                }),
            )
            .unwrap(),
        ])
        .unwrap();
    let mut eff1 = json!({
        "type": "tool_effect",
        "roundNum": 1,
        "toolCallId": "hop1-call",
        "toolName": "read_file",
        "executionEffect": {"operationId": "op-hop1", "state": "entered", "recovery": "reconcile", "scope": "attempt"}
    });
    durable1.commit_tool_intent(&eff1).unwrap();
    eff1["executionEffect"]["state"] = json!("returned");
    eff1["toolContent"] = json!("hop1-result");
    durable1.commit_tool_settlement(&eff1).unwrap();
    durable1
        .record_events(&[ev1
            .emit("round_end", json!({"roundNum": 1, "reason": "tool_calls"}))
            .unwrap()])
        .unwrap();
    let mut a1 = ModelMessage::text(Role::Assistant, "");
    a1.tool_calls.push(ToolCall {
        id: "hop1-call".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    });
    let msgs1 = vec![
        ModelMessage::text(Role::User, "Fix favicon across restarts"),
        a1,
        ModelMessage::tool_result("hop1-call", "hop1-result"),
    ];
    let ckpt1 = build_checkpoint(
        &CheckpointInput {
            turn_id: &turn_id,
            attempt_id: &att1,
            messages: &msgs1,
            includes_current_run: true,
            unverified_inbox_delivery: false,
            repeatable_cut_call_ids: &[],
            prior_turn_tool_count: 0,
            content: "",
            thinking: "",
        },
        None,
    )
    .unwrap();
    durable1.save_checkpoint(&ckpt1).unwrap();
    let next_seq1 = durable1
        .read_task_events(0, 50)
        .unwrap()
        .as_array()
        .unwrap()
        .last()
        .unwrap()["sequence"]
        .as_u64()
        .unwrap()
        + 1;
    let head1 = durable1.read_turn().unwrap();
    retire_attempt_interrupted(
        &client,
        &id1,
        head1["projectionRevision"].as_u64().unwrap(),
        head1["projection"].as_object().unwrap().clone(),
        next_seq1,
        "server_restart",
        now(),
        Some(&claim1),
        "retire-hop-1",
    )
    .unwrap();
    complete_worker_job(
        &client,
        &task1,
        &claim1,
        "cancelled",
        &task1,
        json!({}),
        now(),
        "close-hop-1",
    )
    .unwrap();

    // ── Attempt 2 (unattended restart continue): adopts Attempt 1, runs 1 more tool round
    // (6000 in / 400 out / 5000 cached), saves checkpoint, hard-killed again.
    let after_retire1 = read_turn_record(&client, 1, conversation, &turn_id).unwrap();
    let created2 = create_successor_attempt(
        &client,
        1,
        conversation,
        &turn_id,
        "continue",
        after_retire1["projectionRevision"].as_u64().unwrap(),
        json!({"model": "gpt-4.1"}),
        "create-hop-2",
    )
    .unwrap();
    let att2 = created2["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let task2 = format!("conversation-attempt:{att2}");
    dispatch_attempt_worker(&client, 1, &att2, now(), "dispatch-hop-2").unwrap();
    let claimed2 = claim_next_worker_job(
        &client,
        "hop-worker-2",
        &["conversation-attempt"],
        now(),
        60_000,
        "claim-hop-2",
    )
    .unwrap();
    let claim2 = WorkerClaim::from_job_document(&claimed2, "hop-worker-2").unwrap();
    start_attempt(&client, 1, &att2, &task2, &claim2, None, "start-hop-2").unwrap();

    let adopted1 = tofu_core_rs::engine::recovery::verify_and_adopt_checkpoint(
        &client,
        &tofu_core_rs::engine::recovery::AdoptRecoveryRequest {
            owner_user_id: 1,
            conversation_id: conversation.into(),
            turn_id: turn_id.clone(),
            successor_attempt_id: att2.clone(),
            successor_task_id: task2.clone(),
            claim: claim2.clone(),
            archive_id: format!("ckpt-{att1}"),
            expectations: tofu_core_rs::engine::recovery::CheckpointPolicyExpectations {
                forbid_uncertain_effects: true,
                ..Default::default()
            },
            now_ms: now(),
        },
    )
    .unwrap();
    assert_eq!(adopted1.prior_usage.rounds, 1);
    assert_eq!(adopted1.prior_usage.input_tokens, 5_000);
    assert_eq!(adopted1.prior_usage.output_tokens, 300);

    let id2 = StorageIdentity {
        owner_user_id: 1,
        conversation_id: conversation.into(),
        task_id: task2.clone(),
        turn_id: turn_id.clone(),
        attempt_id: att2.clone(),
    };
    let proj2 = Arc::new(
        LiveProjection::new(
            adopted1.projection_revision,
            1,
            adopted1.committed_content.clone(),
            adopted1.committed_thinking.clone(),
            adopted1.adopted_tool_rounds.clone(),
        )
        .with_recovery_history(adopted1.prior_usage.clone(), adopted1.rolled_back.clone())
        .with_recovered_timing_history(adopted1.prior_timing.clone()),
    );
    let durable2 = StorageV2DurableStore::new(
        Arc::clone(&client),
        id2.clone(),
        CheckpointArchive {
            archive_id: format!("ckpt-{att2}"),
            created_at_ms: now(),
        },
        proj2,
        Arc::new(Requeue),
    )
    .unwrap()
    .with_publication_fence(claim2.to_json(), None);
    let mut ev2 = Emitter::new(&task2, &att2);
    let paid2 = TurnUsageTotals::default().record_round(
        1,
        "gpt-4.1",
        "R1",
        &json!({
            "prompt_tokens": 6_000,
            "completion_tokens": 400,
            "prompt_tokens_details": {"cached_tokens": 5_000},
            "stream_elapsed_ms": 5_100,
            "ttft_ms": 800,
        }),
    );
    durable2
        .record_events(&[
            ev2.emit("round_start", json!({"roundNum": 1})).unwrap(),
            ev2.emit("round_usage", paid2).unwrap(),
            ev2.emit(
                "delta_reset",
                json!({"roundNum": 1, "discard": false, "contentEpoch": 1}),
            )
            .unwrap(),
            ev2.emit(
                "tool_start",
                json!({
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "hop2-call",
                    "toolName": "read_file",
                    "toolArgs": "{}",
                    "query": "Read hop2 file",
                    "status": "searching",
                }),
            )
            .unwrap(),
        ])
        .unwrap();
    let mut eff2 = json!({
        "type": "tool_effect",
        "roundNum": 1,
        "toolCallId": "hop2-call",
        "toolName": "read_file",
        "executionEffect": {"operationId": "op-hop2", "state": "entered", "recovery": "reconcile", "scope": "attempt"}
    });
    durable2.commit_tool_intent(&eff2).unwrap();
    eff2["executionEffect"]["state"] = json!("returned");
    eff2["toolContent"] = json!("hop2-result");
    durable2.commit_tool_settlement(&eff2).unwrap();
    durable2
        .record_events(&[ev2
            .emit("round_end", json!({"roundNum": 1, "reason": "tool_calls"}))
            .unwrap()])
        .unwrap();
    let mut a2 = ModelMessage::text(Role::Assistant, "");
    a2.tool_calls.push(ToolCall {
        id: "hop2-call".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    });
    let mut msgs2 = adopted1.messages.clone();
    msgs2.push(a2);
    msgs2.push(ModelMessage::tool_result("hop2-call", "hop2-result"));
    let ckpt2 = build_checkpoint(
        &CheckpointInput {
            turn_id: &turn_id,
            attempt_id: &att2,
            messages: &msgs2,
            includes_current_run: true,
            unverified_inbox_delivery: false,
            repeatable_cut_call_ids: &[],
            prior_turn_tool_count: 0,
            content: "",
            thinking: "",
        },
        None,
    )
    .unwrap();
    durable2.save_checkpoint(&ckpt2).unwrap();
    let next_seq2 = durable2
        .read_task_events(0, 50)
        .unwrap()
        .as_array()
        .unwrap()
        .last()
        .unwrap()["sequence"]
        .as_u64()
        .unwrap()
        + 1;
    let head2 = durable2.read_turn().unwrap();
    retire_attempt_interrupted(
        &client,
        &id2,
        head2["projectionRevision"].as_u64().unwrap(),
        head2["projection"].as_object().unwrap().clone(),
        next_seq2,
        "server_restart",
        now(),
        Some(&claim2),
        "retire-hop-2",
    )
    .unwrap();
    complete_worker_job(
        &client,
        &task2,
        &claim2,
        "cancelled",
        &task2,
        json!({}),
        now(),
        "close-hop-2",
    )
    .unwrap();

    // ── Attempt 3 (unattended restart continue): runs in real resident engine child!
    // Sleep briefly so Attempt 3 starts strictly after Turn creation (crossing attempt boundary).
    thread::sleep(Duration::from_millis(25));
    let after_retire2 = read_turn_record(&client, 1, conversation, &turn_id).unwrap();
    let created3 = create_successor_attempt(
        &client,
        1,
        conversation,
        &turn_id,
        "continue",
        after_retire2["projectionRevision"].as_u64().unwrap(),
        json!({"model": "gpt-4.1"}),
        "create-hop-3",
    )
    .unwrap();
    let att3 = created3["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    dispatch_attempt_worker(&client, 1, &att3, now(), "dispatch-hop-3").unwrap();

    let mock = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = mock.local_addr().unwrap();
    let serving = thread::spawn(move || {
        let (stream, _) = mock.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut wire = BufReader::new(stream);
        let mut size = 0usize;
        loop {
            let mut line = String::new();
            wire.read_line(&mut line).unwrap();
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = value.trim().parse().unwrap();
            }
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        let mut bytes = vec![0; size];
        wire.read_exact(&mut bytes).unwrap();
        let chunk = json!({
            "choices": [{"index": 0, "delta": {"content": "Fixed after 3 attempts."}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 7_000,
                "completion_tokens": 500,
                "prompt_tokens_details": {"cached_tokens": 6_000}
            }
        });
        let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        write!(
            wire.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        )
        .unwrap();
    });

    let state = root.join("data/execution-service.json");
    let log_path = root.join("resident-multi-hop.stderr");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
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
            .stderr(log)
            .spawn()
            .unwrap(),
        address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log_path);

    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let state3 = read_attempt(&client, 1, &att3, false).unwrap();
        assert_ne!(
            state3["status"],
            "failed",
            "Attempt 3 failed: {}",
            read_turn_record(&client, 1, conversation, &turn_id).unwrap()["settlement"]
        );
        if state3["status"] == "completed" {
            break;
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "att3={state3}\n{}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }
    serving.join().unwrap();

    let final_turn = read_turn_record(&client, 1, conversation, &turn_id).unwrap();
    let proj = &final_turn["projection"];
    assert_eq!(proj["content"], "Fixed after 3 attempts.");
    // Cumulative usage across ALL 3 attempts (5k + 6k + 7k = 18k in, 300 + 400 + 500 = 1200 out, 4k + 5k + 6k = 15k cached).
    assert_eq!(proj["usage"]["rounds"], 3);
    assert_eq!(proj["usage"]["inputTokens"], 18_000);
    assert_eq!(proj["usage"]["outputTokens"], 1_200);
    assert_eq!(proj["usage"]["cacheReadTokens"], 15_000);
    assert!(proj["usage"]["stream_elapsed_ms"].as_u64().unwrap() >= 9_300);
    assert_eq!(final_turn["settlement"]["usage"]["inputTokens"], 18_000);
    assert_eq!(final_turn["settlement"]["usage"]["outputTokens"], 1_200);
    // All 3 apiRounds survive in monotonic Turn order R1..R3, and cost folds all 3 rounds.
    let api_rounds = proj["apiRounds"].as_array().expect("apiRounds");
    assert_eq!(api_rounds.len(), 3, "{proj}");
    assert_eq!(api_rounds[0]["round"], 1);
    assert_eq!(api_rounds[1]["round"], 2);
    assert_eq!(api_rounds[2]["round"], 3);
    assert_eq!(api_rounds[2]["tag"], "R3");
    assert_eq!(proj["lastRoundUsage"]["round"], 3);
    assert_eq!(proj["lastRoundUsage"]["tag"], "R3");
    assert_eq!(proj["cost"]["pricingSnapshot"]["rounds"], 3);
    assert_eq!(proj["cost"]["totalInputTokens"], 18_000);
    assert_eq!(proj["cost"]["cacheReadTokens"], 15_000);
    assert_eq!(proj["cost"]["outputTokens"], 1_200);
    assert!(proj["cost"]["costUsd"].as_f64().unwrap_or(0.0) > 0.0);
    // Cross-attempt timingTrace spans from original Turn creation (not Attempt 3 start).
    let trace = &proj["timingTrace"];
    assert_eq!(trace["taskId"], format!("conversation-attempt:{att3}"));
    assert_eq!(trace["clockSource"], "mixed");
    assert_eq!(trace["coverage"], "partial");
    assert_eq!(trace["coverageReason"], "clock-domain-change");
    let t_start = trace["tStart"].as_u64().unwrap();
    let t_end = trace["tEnd"].as_u64().unwrap();
    let total_ms = trace["totalMs"].as_u64().unwrap();
    assert!(t_start >= turn_created_at && t_start <= turn_created_at + 1000);
    assert_eq!(t_end - t_start, total_ms);
    assert!(total_ms >= 25, "totalMs={total_ms} must span across hops");
    assert!(trace["summary"]["llmMs"].as_u64().unwrap() > 0);
}

#[test]
fn multi_hop_midstream_interrupted_thinking_with_incomplete_usage_continues_in_place() {
    use tofu_core_rs::engine::cost::TurnUsageTotals;
    use tofu_core_rs::engine::events::Emitter;
    use tofu_core_rs::engine::ports::DurableStore;
    use tofu_core_rs::engine::serve::LiveProjection;
    use tofu_core_rs::engine::storage_v2::{
        claim_next_worker_job, complete_worker_job, create_successor_attempt,
        dispatch_attempt_worker, read_attempt, read_turn_record, retire_attempt_interrupted,
        start_attempt, CheckpointArchive, SteerRequeue, StorageIdentity, StorageV2DurableStore,
        WorkerClaim,
    };
    use tofu_core_rs::engine::types::{Message as ModelMessage, Role, ToolCall};
    struct Requeue;
    impl SteerRequeue for Requeue {
        fn confirm(
            &self,
            _: &StorageIdentity,
            _: &[Value],
        ) -> Result<(), tofu_core_rs::engine::ports::StoreError> {
            Ok(())
        }
        fn requeue(
            &self,
            _: &StorageIdentity,
            _: &Value,
            _: &str,
        ) -> Result<(), tofu_core_rs::engine::ports::StoreError> {
            Ok(())
        }
    }

    let root = scratch("multi-hop-midstream-restart-continue");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let native = authority_with_owner(Some(database), 1);
    let connection = json!({
        "backend": "tofudb",
        "protocol": "storage.v2",
        "host": "127.0.0.1",
        "port": native.port,
        "token": TOKEN,
        "tenantId": 1,
        "ownerId": 1,
    });
    let client = Arc::new(connect_authority(&root, &connection));
    let server = launch_server(&root, &connection, true);
    let conversation = "multi-hop-midstream-thinking";
    let create = json!({"user_id": 1, "conv_id": conversation, "settings": {"model": "gpt-4.1"}});
    client
        .command(
            "conversation.create",
            create.as_object(),
            Some(conversation),
            None,
        )
        .unwrap();
    let born = post(
        &server,
        &format!("/api/v4/conversations/{conversation}/turns"),
        &json!({
            "commandId": "start-midstream",
            "message": "Redesign UI across restarts",
            "config": {"model": "gpt-4.1"}
        }),
        200,
    );
    let turn_id = born["data"]["turn"]["turnId"].as_str().unwrap().to_owned();
    let att1 = born["data"]["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let task1 = born["data"]["attempt"]["taskId"]
        .as_str()
        .unwrap()
        .to_owned();

    // ── Hop 1: runs 1 tool call (`hop1-call`), commits checkpoint, interrupted by restart.
    let claimed1 = claim_next_worker_job(
        &client,
        "midstream-w1",
        &["conversation-attempt"],
        now(),
        60_000,
        "claim-ms-1",
    )
    .unwrap();
    let claim1 = WorkerClaim::from_job_document(&claimed1, "midstream-w1").unwrap();
    start_attempt(&client, 1, &att1, &task1, &claim1, None, "start-ms-1").unwrap();
    let initial1 = read_turn_record(&client, 1, conversation, &turn_id).unwrap();
    let id1 = StorageIdentity {
        owner_user_id: 1,
        conversation_id: conversation.into(),
        task_id: task1.clone(),
        turn_id: turn_id.clone(),
        attempt_id: att1.clone(),
    };
    let durable1 = StorageV2DurableStore::new(
        Arc::clone(&client),
        id1.clone(),
        CheckpointArchive {
            archive_id: format!("ckpt-{att1}"),
            created_at_ms: now(),
        },
        Arc::new(LiveProjection::new(
            initial1["projectionRevision"].as_u64().unwrap(),
            1,
            String::new(),
            String::new(),
            Vec::new(),
        )),
        Arc::new(Requeue),
    )
    .unwrap()
    .with_publication_fence(claim1.to_json(), None);
    let mut ev1 = Emitter::new(&task1, &att1);
    let paid1 = TurnUsageTotals::default().record_round(
        1,
        "gpt-4.1",
        "R1",
        &json!({"prompt_tokens": 5_000, "completion_tokens": 200}),
    );
    durable1
        .record_events(&[
            ev1.emit("round_start", json!({"roundNum": 1})).unwrap(),
            ev1.emit("round_usage", paid1).unwrap(),
            ev1.emit(
                "delta_reset",
                json!({"roundNum": 1, "discard": false, "contentEpoch": 1}),
            )
            .unwrap(),
            ev1.emit(
                "tool_start",
                json!({
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "ms-hop1-call",
                    "toolName": "read_file",
                    "toolArgs": "{}",
                    "query": "Read hop1",
                    "status": "searching",
                }),
            )
            .unwrap(),
        ])
        .unwrap();
    let mut eff1 = json!({
        "type": "tool_effect",
        "roundNum": 1,
        "toolCallId": "ms-hop1-call",
        "toolName": "read_file",
        "executionEffect": {"operationId": "op-ms-1", "state": "entered", "recovery": "reconcile", "scope": "attempt"}
    });
    durable1.commit_tool_intent(&eff1).unwrap();
    eff1["executionEffect"]["state"] = json!("returned");
    eff1["toolContent"] = json!("hop1-saved-body");
    durable1.commit_tool_settlement(&eff1).unwrap();
    durable1
        .record_events(&[ev1
            .emit("round_end", json!({"roundNum": 1, "reason": "tool_calls"}))
            .unwrap()])
        .unwrap();
    let mut a1 = ModelMessage::text(Role::Assistant, "");
    a1.tool_calls.push(ToolCall {
        id: "ms-hop1-call".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    });
    let msgs1 = vec![
        ModelMessage::text(Role::User, "Redesign UI across restarts"),
        a1,
        ModelMessage::tool_result("ms-hop1-call", "hop1-saved-body"),
    ];
    let ckpt1 = build_checkpoint(
        &CheckpointInput {
            turn_id: &turn_id,
            attempt_id: &att1,
            messages: &msgs1,
            includes_current_run: true,
            unverified_inbox_delivery: false,
            repeatable_cut_call_ids: &[],
            prior_turn_tool_count: 0,
            content: "",
            thinking: "",
        },
        None,
    )
    .unwrap();
    durable1.save_checkpoint(&ckpt1).unwrap();
    let next_seq1 = durable1
        .read_task_events(0, 50)
        .unwrap()
        .as_array()
        .unwrap()
        .last()
        .unwrap()["sequence"]
        .as_u64()
        .unwrap()
        + 1;
    let head1 = durable1.read_turn().unwrap();
    retire_attempt_interrupted(
        &client,
        &id1,
        head1["projectionRevision"].as_u64().unwrap(),
        head1["projection"].as_object().unwrap().clone(),
        next_seq1,
        "server_restart",
        now(),
        Some(&claim1),
        "retire-ms-1",
    )
    .unwrap();
    complete_worker_job(
        &client,
        &task1,
        &claim1,
        "cancelled",
        &task1,
        json!({}),
        now(),
        "close-ms-1",
    )
    .unwrap();

    // ── Hop 2: resumes from Hop 1, completes its own tool (`ms-hop2-call`),
    // then starts Round 2, streams partial thinking, and is force-settled by
    // `PLANNED_RESTART` with estimated partial usage (`usageComplete: false`)
    // — mirroring `my15b5tpvbhmpj` exactly.
    let after_retire1 = read_turn_record(&client, 1, conversation, &turn_id).unwrap();
    let att1_doc = read_attempt(&client, 1, &att1, true).unwrap();
    let mut hop2_cfg = att1_doc["config"].as_object().cloned().unwrap();
    hop2_cfg.remove("_workerExecution");
    hop2_cfg.remove("_resumeSource");
    let created2 = create_successor_attempt(
        &client,
        1,
        conversation,
        &turn_id,
        "continue",
        after_retire1["projectionRevision"].as_u64().unwrap(),
        Value::Object(hop2_cfg),
        "create-ms-2",
    )
    .unwrap();
    let att2 = created2["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let task2 = format!("conversation-attempt:{att2}");
    dispatch_attempt_worker(&client, 1, &att2, now(), "dispatch-ms-2").unwrap();
    let claimed2 = claim_next_worker_job(
        &client,
        "midstream-w2",
        &["conversation-attempt"],
        now(),
        60_000,
        "claim-ms-2",
    )
    .unwrap();
    let claim2 = WorkerClaim::from_job_document(&claimed2, "midstream-w2").unwrap();
    start_attempt(&client, 1, &att2, &task2, &claim2, None, "start-ms-2").unwrap();

    let adopted1 = tofu_core_rs::engine::recovery::verify_and_adopt_checkpoint(
        &client,
        &tofu_core_rs::engine::recovery::AdoptRecoveryRequest {
            owner_user_id: 1,
            conversation_id: conversation.into(),
            turn_id: turn_id.clone(),
            successor_attempt_id: att2.clone(),
            successor_task_id: task2.clone(),
            claim: claim2.clone(),
            archive_id: format!("ckpt-{att1}"),
            expectations: tofu_core_rs::engine::recovery::CheckpointPolicyExpectations {
                forbid_uncertain_effects: true,
                ..Default::default()
            },
            now_ms: now(),
        },
    )
    .unwrap();
    let id2 = StorageIdentity {
        owner_user_id: 1,
        conversation_id: conversation.into(),
        task_id: task2.clone(),
        turn_id: turn_id.clone(),
        attempt_id: att2.clone(),
    };
    let proj2 = Arc::new(
        LiveProjection::new(
            adopted1.projection_revision,
            1,
            adopted1.committed_content.clone(),
            adopted1.committed_thinking.clone(),
            adopted1.adopted_tool_rounds.clone(),
        )
        .with_recovery_history(adopted1.prior_usage.clone(), adopted1.rolled_back.clone())
        .with_recovered_timing_history(adopted1.prior_timing.clone()),
    );
    let durable2 = StorageV2DurableStore::new(
        Arc::clone(&client),
        id2.clone(),
        CheckpointArchive {
            archive_id: format!("ckpt-{att2}"),
            created_at_ms: now(),
        },
        proj2,
        Arc::new(Requeue),
    )
    .unwrap()
    .with_publication_fence(claim2.to_json(), None);
    let mut ev2 = Emitter::new(&task2, &att2);
    let mut usage2 = TurnUsageTotals::default();
    let paid2 = usage2.record_round(
        1,
        "gpt-4.1",
        "R1",
        &json!({"prompt_tokens": 6_000, "completion_tokens": 250}),
    );
    durable2
        .record_events(&[
            ev2.emit("round_start", json!({"roundNum": 1})).unwrap(),
            ev2.emit("round_usage", paid2).unwrap(),
            ev2.emit(
                "delta_reset",
                json!({"roundNum": 1, "discard": false, "contentEpoch": 1}),
            )
            .unwrap(),
            ev2.emit(
                "tool_start",
                json!({
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "ms-hop2-call",
                    "toolName": "read_file",
                    "toolArgs": "{}",
                    "query": "Read hop2",
                    "status": "searching",
                }),
            )
            .unwrap(),
        ])
        .unwrap();
    let mut eff2 = json!({
        "type": "tool_effect",
        "roundNum": 1,
        "toolCallId": "ms-hop2-call",
        "toolName": "read_file",
        "executionEffect": {"operationId": "op-ms-2", "state": "entered", "recovery": "reconcile", "scope": "attempt"}
    });
    durable2.commit_tool_intent(&eff2).unwrap();
    eff2["executionEffect"]["state"] = json!("returned");
    eff2["toolContent"] = json!("hop2-saved-body");
    durable2.commit_tool_settlement(&eff2).unwrap();
    durable2
        .record_events(&[ev2
            .emit("round_end", json!({"roundNum": 1, "reason": "tool_calls"}))
            .unwrap()])
        .unwrap();

    // Round 2 of Hop 2 streams 18 thinking tokens, then planned restart cancels mid-stream.
    let partial_thinking = "Thinking through final layout tokens before restart";
    let partial_usage = usage2.record_round(
        2,
        "gpt-4.1",
        "R2",
        &json!({
            "prompt_tokens": 8_000,
            "completion_tokens": 18,
            "reasoning_tokens": 18,
            "estimated": true,
            "interrupted": true,
            "partial": true,
        }),
    );
    durable2
        .record_events(&[
            ev2.emit("round_start", json!({"roundNum": 2})).unwrap(),
            ev2.emit("delta", json!({"thinking": partial_thinking}))
                .unwrap(),
            ev2.emit("round_usage", partial_usage).unwrap(),
            ev2.emit("round_end", json!({"roundNum": 2, "reason": "aborted"}))
                .unwrap(),
        ])
        .unwrap();
    let mut a2 = ModelMessage::text(Role::Assistant, "");
    a2.tool_calls.push(ToolCall {
        id: "ms-hop2-call".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    });
    let mut msgs2 = adopted1.messages.clone();
    msgs2.push(a2);
    msgs2.push(ModelMessage::tool_result("ms-hop2-call", "hop2-saved-body"));
    let ckpt2 = build_checkpoint(
        &CheckpointInput {
            turn_id: &turn_id,
            attempt_id: &att2,
            messages: &msgs2,
            includes_current_run: true,
            unverified_inbox_delivery: false,
            repeatable_cut_call_ids: &[],
            prior_turn_tool_count: 0,
            content: "",
            thinking: partial_thinking,
        },
        Some("planned_restart"),
    )
    .unwrap();
    durable2.save_checkpoint(&ckpt2).unwrap();
    let done2 = ev2
        .emit(
            "done",
            json!({"finishReason": "aborted", "model": "gpt-4.1"}),
        )
        .unwrap();
    durable2
        .settle_terminal(
            &done2,
            &json!({
                "turnId": turn_id,
                "attemptId": att2,
                "status": "interrupted",
                "content": "",
                "checkpointCommitted": true,
                "usageComplete": false,
            }),
        )
        .unwrap();
    complete_worker_job(
        &client,
        &task2,
        &claim2,
        "cancelled",
        &task2,
        json!({}),
        now(),
        "close-ms-2",
    )
    .unwrap();

    // Verify settlement preserves honest `usageComplete: false` AND advertises `continue` first!
    let settled2 = read_turn_record(&client, 1, conversation, &turn_id).unwrap();
    assert_eq!(settled2["status"], "interrupted", "{settled2}");
    assert_eq!(settled2["settlement"]["cause"], "server_restart");
    assert_eq!(settled2["projection"]["usageComplete"], false);
    let ops: Vec<&str> = settled2["settlement"]["resumeOptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["operation"].as_str().unwrap())
        .collect();
    assert_eq!(ops, vec!["continue", "checkpoint_resume", "regenerate"]);

    // ── Hop 3 (attended browser Continue over HTTP!): proves BOTH storage
    // admission (`usageComplete: false` on uncapped interrupted) AND multi-hop
    // resident worker adoption (`attempt_tool_rounds == settled_tools.len()`).
    let resumed = post(
        &server,
        &format!("/api/v4/conversations/{conversation}/turns/{turn_id}/attempts"),
        &json!({
            "commandId": "browser-continue-ms-3",
            "operation": "continue",
            "expectedProjectionRevision": settled2["projectionRevision"],
            "resumeAnchor": {"type": "replay_only", "contentChars": 0},
            "config": {"model": "gpt-4.1"},
        }),
        200,
    );
    let att3 = resumed["data"]["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();

    let mock = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = mock.local_addr().unwrap();
    let (sent_tx, sent_rx) = mpsc::channel();
    let serving = thread::spawn(move || {
        let (stream, _) = mock.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut wire = BufReader::new(stream);
        let mut size = 0usize;
        loop {
            let mut line = String::new();
            wire.read_line(&mut line).unwrap();
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = value.trim().parse().unwrap();
            }
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        let mut bytes = vec![0; size];
        wire.read_exact(&mut bytes).unwrap();
        sent_tx
            .send(serde_json::from_slice::<Value>(&bytes).unwrap())
            .unwrap();
        let chunk = json!({
            "choices": [{"index": 0, "delta": {"content": "Continued cleanly without regenerating."}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 9_000, "completion_tokens": 120}
        });
        let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        write!(
            wire.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        )
        .unwrap();
    });

    let state = root.join("data/execution-service.json");
    let log_path = root.join("resident-midstream.stderr");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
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
            .stderr(log)
            .spawn()
            .unwrap(),
        address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log_path);

    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let state3 = read_attempt(&client, 1, &att3, false).unwrap();
        assert_ne!(
            state3["status"],
            "failed",
            "Attempt 3 refused/failed: {}",
            read_turn_record(&client, 1, conversation, &turn_id).unwrap()["settlement"]
        );
        if state3["status"] == "completed" {
            break;
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "att3={state3}\n{}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }
    let prompt = sent_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    serving.join().unwrap();
    let prompt_str = prompt["messages"].to_string();
    assert!(
        prompt_str.contains("hop1-saved-body") && prompt_str.contains("hop2-saved-body"),
        "resumed prompt must replay both prior hops' tool results without re-executing: {prompt_str}"
    );
    let final_turn = read_turn_record(&client, 1, conversation, &turn_id).unwrap();
    assert_eq!(final_turn["status"], "completed");
    assert_eq!(
        final_turn["projection"]["content"],
        "Continued cleanly without regenerating."
    );
}
