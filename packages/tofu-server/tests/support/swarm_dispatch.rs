//! Native Swarm admission, controls and archived outcomes through real local Workers.
#![cfg(target_os = "linux")]

use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use tofu_core_rs::engine::storage_v2::{read_all_task_events, read_attempt};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

pub(super) const CONVERSATION: &str = "native-swarm-dispatch-proof";
pub(super) const SWARM: &str = "swarm:1:native-swarm-dispatch-proof";
const OBJECTIVE: &str = "Return the exact marker ORIOLE_37 from this child.";
const CHILD_RESULT: &str = "Child verified ORIOLE_37.";
pub(super) const MODEL: &str = "fixture-voice";

#[derive(Clone, Copy, PartialEq, Eq)]
enum PollProbe {
    Disabled,
    Immediate,
    Wait,
    Stop,
    CrossResident,
    CrossResidentStop,
}

#[test]
fn sqlite_swarm_isolates_sibling_failure_and_preserves_both_archives() {
    verify_independent_swarm_roster(true);
}

#[test]
fn tofudb_swarm_isolates_sibling_failure_and_preserves_both_archives() {
    verify_independent_swarm_roster(false);
}

#[test]
fn sqlite_poll_reads_only_the_current_conversations_swarm() {
    verify_swarm_poll(true, PollProbe::Immediate);
}

#[test]
fn tofudb_poll_reads_only_the_current_conversations_swarm() {
    verify_swarm_poll(false, PollProbe::Immediate);
}

#[test]
fn sqlite_swarm_poll_waits_for_the_actual_member_completion() {
    verify_swarm_poll(true, PollProbe::Wait);
}

#[test]
fn tofudb_swarm_poll_waits_for_the_actual_member_completion() {
    verify_swarm_poll(false, PollProbe::Wait);
}

#[test]
fn sqlite_swarm_poll_stop_interrupts_the_wait_without_stopping_the_member() {
    verify_swarm_poll(true, PollProbe::Stop);
}

#[test]
fn tofudb_swarm_poll_stop_interrupts_the_wait_without_stopping_the_member() {
    verify_swarm_poll(false, PollProbe::Stop);
}

#[test]
fn sqlite_swarm_poll_waits_for_a_member_on_another_resident() {
    verify_swarm_poll(true, PollProbe::CrossResident);
}

#[test]
fn tofudb_swarm_poll_waits_for_a_member_on_another_resident() {
    verify_swarm_poll(false, PollProbe::CrossResident);
}

#[test]
fn sqlite_swarm_poll_stop_interrupts_the_remote_wait() {
    verify_swarm_poll(true, PollProbe::CrossResidentStop);
}

#[test]
fn tofudb_swarm_poll_stop_interrupts_the_remote_wait() {
    verify_swarm_poll(false, PollProbe::CrossResidentStop);
}

fn verify_swarm_poll(sqlite: bool, probe: PollProbe) {
    let root = scratch("swarm-poll-proof");
    let sql = sqlite.then(|| super::manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let (connection, client) = if let Some(sql) = &sql {
        let connection = json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        });
        let client = connect_authority(&root, &connection);
        (connection, client)
    } else {
        connect(&root, native.as_ref().unwrap())
    };
    let member = MemberFixture {
        id: "native-agent",
        role: "researcher",
        objective: OBJECTIVE,
        outcome: MemberOutcome::Answer(CHILD_RESULT),
    };
    run_roster_with_poll(&root, &connection, &client, 1, &[member], probe);
}

fn verify_independent_swarm_roster(sqlite: bool) {
    let root = scratch("multi-swarm-dispatch");
    let start_sql = || super::manual_compaction_sql::Sidecar::start(&root);
    let sqlite_config = |port| {
        json!({
            "host":"127.0.0.1","port":port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        })
    };
    let sql = sqlite.then(start_sql);
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let (connection, client) = if let Some(sql) = &sql {
        let connection = sqlite_config(sql.authority.port);
        let client = connect_authority(&root, &connection);
        (connection, client)
    } else {
        connect(&root, native.as_ref().unwrap())
    };
    let run = run_roster(
        &root,
        &connection,
        &client,
        1,
        &[
            MemberFixture {
                id: "member-failed",
                role: "analyst",
                objective: "Return exact DOVE_45.",
                outcome: MemberOutcome::Incomplete,
            },
            MemberFixture {
                id: "member-succeeded",
                role: "researcher",
                objective: OBJECTIVE,
                outcome: MemberOutcome::Answer(CHILD_RESULT),
            },
        ],
    );
    let replacement = run_round(
        &root,
        &connection,
        &client,
        2,
        "Return exact LARK_20.",
        "Verified LARK_20.",
    );
    assert_ne!(run, replacement);
    drop(client);
    drop(sql);
    drop(native);

    let sql = sqlite.then(start_sql);
    let native = (!sqlite).then(|| serve_native_authority_for_owner(&root, 1, false));
    let (connection, client) = if let Some(sql) = &sql {
        let connection = sqlite_config(sql.authority.port);
        let client = connect_authority(&root, &connection);
        (connection, client)
    } else {
        connect(&root, native.as_ref().unwrap())
    };
    let api = launch_server(&root, &connection, false);
    let old = json_response(
        &get(
            api.address,
            &format!(
                "/api/v4/swarm/status/{SWARM}?run={run}&agent=member-failed&agent=member-succeeded"
            ),
        ),
        200,
    );
    assert_eq!(old["data"]["source"], "run_record", "{old}");
    assert_eq!(old["data"]["swarm_run_id"], run);
    assert_eq!(member_status(&old["data"], "member-failed"), Some("failed"));
    assert_eq!(
        member_status(&old["data"], "member-succeeded"),
        Some("completed")
    );
    let (_, failed) = read_member_archive(&client, &run, "member-failed");
    let (_, succeeded) = read_member_archive(&client, &run, "member-succeeded");
    assert_eq!(failed["value"]["sealedByTeardown"], true);
    assert!(failed["value"]["result"]["error_message"]
        .as_str()
        .is_some_and(|message| !message.is_empty()));
    assert_eq!(succeeded["value"]["sealedByTeardown"], true);
    assert_eq!(succeeded["value"]["result"]["final_answer"], CHILD_RESULT);
}

#[test]
fn sqlite_swarm_stops_an_exact_running_member() {
    verify_swarm_member_stop(true);
}

#[test]
fn tofudb_swarm_stops_an_exact_running_member() {
    verify_swarm_member_stop(false);
}

fn verify_swarm_member_stop(sqlite: bool) {
    let root = scratch("native-swarm-member-stop");
    let sql = sqlite.then(|| super::manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let (connection, client) = if let Some(sql) = &sql {
        let connection = json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        });
        let client = connect_authority(&root, &connection);
        (connection, client)
    } else {
        connect(&root, native.as_ref().unwrap())
    };
    let run = run_roster(
        &root,
        &connection,
        &client,
        1,
        &[
            MemberFixture {
                id: "stopped-member",
                role: "analyst",
                objective: "Return exact DOVE_45.",
                outcome: MemberOutcome::Stop,
            },
            MemberFixture {
                id: "sibling",
                role: "researcher",
                objective: OBJECTIVE,
                outcome: MemberOutcome::Answer(CHILD_RESULT),
            },
        ],
    );
    let (_, stopped) = read_member_archive(&client, &run, "stopped-member");
    let (_, sibling) = read_member_archive(&client, &run, "sibling");
    assert_eq!(stopped["value"]["status"], "cancelled");
    assert!(stopped["value"]["result"]["final_answer"].is_null());
    assert_eq!(sibling["value"]["result"]["final_answer"], CHILD_RESULT);
}

#[test]
fn sqlite_native_swarm_dispatch_runs_the_advertised_worker() {
    let root = scratch("sqlite-native-swarm-dispatch");
    let sidecar = super::manual_compaction_sql::Sidecar::start(&root);
    let sqlite_connection = |port| {
        json!({
            "host":"127.0.0.1","port":port,"token":TOKEN,"backend":"sqlite",
            "protocol":"storage.v1","ownerId":1,
        })
    };
    let connection = sqlite_connection(sidecar.authority.port);
    let client = connect_authority(&root, &connection);
    let wrong_owner = client
        .command(
            "swarm.session.save",
            json!({"save_mode":"native_launch","user_id":2}).as_object(),
            Some("foreign-swarm-owner"),
            None,
        )
        .unwrap_err();
    assert_eq!(wrong_owner.code, "database_forbidden");
    assert!(sidecar
        .try_seed(
            "worker_job.enqueue",
            json!({
                "user_id":1,"task_kind":"swarm-native-worker",
                "task_id":"swarm-native-worker:fixture","idempotency_key":"forged",
            }),
            "forged-swarm-worker"
        )
        .is_err());
    let run = run_round(&root, &connection, &client, 1, OBJECTIVE, CHILD_RESULT);
    let (key, archive) = read_archive(&client, &run);
    assert_eq!(archive["value"]["result"]["final_answer"], CHILD_RESULT);
    assert!(sidecar
        .try_seed(
            "record.delete",
            json!({
                "namespace":"swarm.run_results.v1","key":key,"user_id":1,
                "expected_version":archive["version"],
            }),
            "delete-active-native-archive"
        )
        .is_err());
    const SECOND: &str = "The SQLite child verified PINE_73.";
    let second = run_round(
        &root,
        &connection,
        &client,
        2,
        "Return marker PINE_73.",
        SECOND,
    );
    assert_ne!(run, second);
    drop(client);
    drop(sidecar);
    let sidecar = super::manual_compaction_sql::Sidecar::start(&root);
    let connection = sqlite_connection(sidecar.authority.port);
    let client = connect_authority(&root, &connection);
    let cold = launch_server(&root, &connection, false);
    let older = json_response(
        &get(
            cold.address,
            &format!("/api/v4/swarm/status/{SWARM}?run={run}&agent=native-agent"),
        ),
        200,
    );
    assert_eq!(older["data"]["source"], "run_record", "{older}");
    assert_eq!(older["data"]["swarm_run_id"], run);
    let (_, old_archive) = read_archive(&client, &run);
    assert_eq!(old_archive["value"]["sealedByTeardown"], true);
    assert_eq!(old_archive["value"]["result"]["final_answer"], CHILD_RESULT);
    let (_, new_archive) = read_archive(&client, &second);
    assert_eq!(new_archive["value"]["result"]["final_answer"], SECOND);
    assert_archived_tool_scope(&root, &connection, &run, &second, SECOND);
}

#[test]
fn native_swarm_dispatch_archives_two_fenced_local_runs_after_restart() {
    let root = scratch("native-swarm-dispatch");
    let db = start_native_authority(&root, false);
    let (connection, client) = connect(&root, &db);
    let first = run_round(&root, &connection, &client, 1, OBJECTIVE, CHILD_RESULT);
    let (first_record_key, first_archive) = read_archive(&client, &first);
    assert_eq!(
        first_archive["value"]["result"]["final_answer"], CHILD_RESULT,
        "{first_archive}"
    );
    let wrong_value =
        json!({"swarmRunId":"foreign-run","result":{"final_answer":"Forged replacement"}});
    assert!(client
        .command(
            "record.put",
            json!({
                "namespace":"swarm.run_results.v1","key":first_record_key,"value":wrong_value,
                "expected_version":first_archive["version"],
            })
            .as_object(),
            Some("forged-native-swarm-archive"),
            None
        )
        .is_err());
    assert!(client
        .command(
            "record.delete",
            json!({
                "namespace":"swarm.run_results.v1","key":first_record_key,
                "expected_version":first_archive["version"],
            })
            .as_object(),
            Some("delete-native-swarm-archive"),
            None
        )
        .is_err());

    const SECOND_ANSWER: &str = "The second child verified AMBER_19.";
    let second = run_round(
        &root,
        &connection,
        &client,
        2,
        "Return marker AMBER_19.",
        SECOND_ANSWER,
    );
    assert_ne!(first, second);
    drop(client);
    drop(db);

    let db = serve_native_authority_for_owner(&root, 1, false);
    let (connection, client) = connect(&root, &db);
    let cold = launch_server(&root, &connection, false);
    let original = json_response(
        &get(
            cold.address,
            &format!("/api/v4/swarm/status/{SWARM}?run={first}&agent=native-agent"),
        ),
        200,
    );
    assert_eq!(original["data"]["source"], "run_record", "{original}");
    assert_eq!(original["data"]["swarm_run_id"], first);
    assert_eq!(original["data"]["agents"][0]["status"], "completed");
    let (_, first_cold) = read_archive(&client, &first);
    assert_eq!(first_cold["value"]["sealedByTeardown"], true);
    assert_eq!(
        first_cold["value"]["result"],
        first_archive["value"]["result"]
    );
    let (_, second_cold) = read_archive(&client, &second);
    assert_eq!(
        second_cold["value"]["result"]["final_answer"],
        SECOND_ANSWER
    );
    assert_archived_tool_scope(&root, &connection, &first, &second, SECOND_ANSWER);
}

fn assert_archived_tool_scope(
    root: &Path,
    connection: &Value,
    first: &str,
    second: &str,
    latest_answer: &str,
) {
    use tofu_core_rs::engine::{
        cancel::CancelToken,
        ports::ToolPort,
        tools::ProductionToolPort,
        types::{ToolCall, ToolRun},
    };

    let config = root.join("archive-tool-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let client = Arc::new(StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap());
    let invoke_raw = |conversation: &str, args: Value| {
        let tools =
            ProductionToolPort::new(root.to_path_buf(), 1, "archived-swarm-read", None, None)
                .with_storage(Arc::clone(&client), conversation);
        match tools.run(
            &ToolCall {
                id: "historical-result".into(),
                name: "get_agent_result".into(),
                arguments: args.to_string(),
            },
            &CancelToken::new(),
        ) {
            ToolRun::Finished { output, is_error } => (output, is_error),
            outcome => panic!("unexpected tool outcome: {outcome:?}"),
        }
    };
    let invoke = |conversation: &str, args: Value| {
        let (output, is_error) = invoke_raw(conversation, args);
        (
            serde_json::from_str::<Value>(&output).unwrap_or_else(|_| panic!("{output}")),
            is_error,
        )
    };
    let input = |run: &str| json!({"swarm_run_id":run,"agent_id":"native-agent"});
    let (old, old_error) = invoke(CONVERSATION, input(first));
    assert!(!old_error, "{old}");
    assert_eq!(old["swarm_run_id"], first);
    assert_eq!(old["source"], "run_record");
    assert_eq!(old["final_answer"], CHILD_RESULT);
    let (new, new_error) = invoke(CONVERSATION, input(second));
    assert!(!new_error, "{new}");
    assert_eq!(new["swarm_run_id"], second);
    assert_eq!(new["final_answer"], latest_answer);

    let (wrong_scope, wrong_scope_error) = invoke_raw("another-owned-conversation", input(first));
    assert!(wrong_scope_error);
    assert!(
        wrong_scope.contains("result_not_found") && !wrong_scope.trim_start().starts_with('{'),
        "expected concise semantic result_not_found error, got {wrong_scope}"
    );
    let (missing, missing_error) = invoke_raw(CONVERSATION, input("absent-run"));
    assert!(missing_error);
    assert!(
        missing.contains("result_not_found") && !missing.trim_start().starts_with('{'),
        "expected concise semantic result_not_found error, got {missing}"
    );
    let (batch, batch_error) = invoke(
        CONVERSATION,
        json!({"swarm_run_id":first,"agent_ids":["native-agent","other-agent"]}),
    );
    assert!(!batch_error);
    assert_eq!(batch["results"][0], old);
    assert_eq!(batch["results"][1]["error_code"], "result_not_found");
    assert!(batch["results"][1]["final_answer"].is_null());
}

pub(super) fn connect(root: &Path, db: &NativeAuthority) -> (Value, StorageV2Client) {
    let connection = json!({
        "host":"127.0.0.1","port":db.address.port(),"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    let client = connect_authority(root, &connection);
    (connection, client)
}

pub(super) fn connect_authority(root: &Path, connection: &Value) -> StorageV2Client {
    let config = root.join("resident-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    client
}

pub(super) fn launch_server(root: &Path, connection: &Value, split: bool) -> RunningServer {
    start_server_at_connection(root.to_path_buf(), connection.clone(), |_, command| {
        command.env_remove("TOFU_PROJECT_PATH");
        if split {
            command.env("TOFU_PROCESS_ROLE", "api");
        } else {
            command.env_remove("TOFU_PROCESS_ROLE");
        }
    })
}

#[derive(Clone)]
struct MemberFixture {
    id: &'static str,
    role: &'static str,
    objective: &'static str,
    outcome: MemberOutcome,
}

impl MemberFixture {
    fn status(&self) -> &'static str {
        match self.outcome {
            MemberOutcome::Answer(_) => "completed",
            MemberOutcome::Incomplete => "failed",
            MemberOutcome::Stop => "cancelled",
        }
    }
}

#[derive(Clone, Copy)]
enum MemberOutcome {
    Answer(&'static str),
    Incomplete,
    Stop,
}

fn run_round(
    root: &Path,
    connection: &Value,
    client: &StorageV2Client,
    revision: u64,
    objective: &'static str,
    answer: &'static str,
) -> String {
    run_roster(
        root,
        connection,
        client,
        revision,
        &[MemberFixture {
            id: "native-agent",
            role: "researcher",
            objective,
            outcome: MemberOutcome::Answer(answer),
        }],
    )
}

fn run_roster(
    root: &Path,
    connection: &Value,
    client: &StorageV2Client,
    revision: u64,
    members: &[MemberFixture],
) -> String {
    run_roster_with_poll(
        root,
        connection,
        client,
        revision,
        members,
        PollProbe::Disabled,
    )
}

pub(super) fn start_swarm_resident(
    root: &Path,
    log: &Path,
    address: SocketAddr,
    worker: &str,
) -> RunningServer {
    let state = root.join("data/execution-service.json");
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
            .env("TOFU_FIXTURE_WORKER_ID", worker)
            .env_remove("TOFU_CHECKPOINT_MOCK")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(log).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.to_path_buf(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, log);
    resident
}

fn wait_for_poll_start(client: &StorageV2Client, task: &str) {
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let events = read_all_task_events(client, task).unwrap();
        if events.iter().any(|row| {
            let event = &row["event"];
            event["type"] == "tool_start" && event["toolName"] == "poll"
        }) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Parent did not start poll: {events:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn stop_waiting_parent(
    api: &RunningServer,
    client: &StorageV2Client,
    attempt: &str,
    resident: &mut RunningServer,
) {
    let stopped = json_response(
        &request_with_body(
            api.address,
            "POST",
            &format!("/api/v4/attempts/{attempt}/abort"),
            None,
            "",
        ),
        200,
    );
    assert_eq!(stopped["status"], "abort_signaled", "{stopped}");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = read_attempt(client, client.owner_id(), attempt, false).unwrap();
        if state["status"] == "interrupted" {
            return;
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "Stop did not interrupt the waiting parent: {state}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn run_roster_with_poll(
    root: &Path,
    connection: &Value,
    client: &StorageV2Client,
    revision: u64,
    members: &[MemberFixture],
    probe: PollProbe,
) -> String {
    let probe_poll = probe != PollProbe::Disabled;
    let probe_wait = matches!(probe, PollProbe::Wait | PollProbe::Stop);
    let poll_from_launch = matches!(
        probe,
        PollProbe::Immediate | PollProbe::Wait | PollProbe::Stop
    );
    let call_id = format!("spawn-{revision}");
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = provider.local_addr().unwrap();
    let mut catalog = super::paper_podcast_reads::routing(address, false, revision);
    // This text fixture carries the full ordinary tool catalog and its tool
    // receipts through a second parent model round.
    let text_context_window = 128_000;
    catalog["document"]["models"][0]["context_window"] = json!(text_context_window);
    catalog["document"]["offerings"][0]["context_window"] = json!(text_context_window);
    catalog["document"]["offerings"][0]["actual_pricing"] = json!({
        "input":0,"output":0,"cache_read":0,"cache_write":0,
        "currency":"USD","unit":"per_million_tokens"
    });
    client
        .command(
            "model_routing.commit",
            catalog.as_object(),
            Some(&format!("swarm-local-model-{revision}")),
            None,
        )
        .unwrap();

    let initial = launch_server(root, connection, false);
    let submitted = request_with_body(
        initial.address,
        "POST",
        &format!("/api/v4/conversations/{CONVERSATION}/turns"),
        None,
        &json!({"commandId":format!("swarm-parent-{revision}"),"message":format!("Delegate exact text task {revision}."),
            "conversation":{"allowCreate":true},"config":{"model":MODEL}})
        .to_string(),
    );
    let submitted = json_response(&submitted, 200);
    let attempt = submitted["data"]["attempt"]["attemptId"].as_str().unwrap();
    let task = submitted["data"]["attempt"]["taskId"].as_str().unwrap();
    drop(initial);

    let log_path = root.join(format!("resident-{revision}.stderr"));
    let mut resident = start_swarm_resident(root, &log_path, address, "swarm-worker-resident");
    let api = launch_server(root, connection, true);
    let (publish, received) = mpsc::channel();
    let (allow_poll, poll_allowed) = mpsc::channel();
    let mut requests = BTreeMap::new();
    let mut resumes = BTreeMap::new();
    for member in members {
        let (resume, request) = mpsc::channel();
        requests.insert(member.id, request);
        resumes.insert(member.id, resume);
    }
    let offered = members.to_vec();
    let provider_thread = thread::spawn(move || {
        let mut handlers = Vec::new();
        let mut poll_allowed = Some(poll_allowed);
        let poll_requests = match probe {
            PollProbe::Disabled => 0,
            PollProbe::Stop => 6,
            PollProbe::Immediate | PollProbe::Wait | PollProbe::CrossResidentStop => 7,
            PollProbe::CrossResident => 8,
        };
        let mut remaining = offered.len() + 2 + poll_requests;
        while remaining > 0 {
            remaining -= 1;
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let request = read_request(&mut wire);
            let child = offered.iter().find(|member| {
                request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["role"] == "user" && m["content"] == member.objective)
            });
            let history = request["messages"].as_array().unwrap();
            // On TofuDB's unified context ledger (`turn.ledger.*`), earlier turns'
            // `tool` messages remain in `history`; inspect only the current turn's
            // slice starting at the latest non-meta `user` prompt.
            let current_turn = history
                .iter()
                .rposition(|m| m["role"] == "user")
                .map_or(history.as_slice(), |idx| &history[idx..]);
            let receipt = current_turn
                .iter()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
                .and_then(|m| m["content"].as_str())
                .map(|text| {
                    serde_json::from_str::<Value>(text).unwrap_or_else(|error| {
                        panic!("Invalid Swarm tool reply {text:?}: {error}")
                    })
                });
            let poll_reply = current_turn.iter().rev().find(|message| {
                message["role"] == "tool"
                    && message["tool_call_id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("swarm-poll-"))
            });
            let followup = current_turn
                .first()
                .filter(|message| message["role"] == "user")
                .and_then(|message| message["content"].as_str())
                .and_then(|text| {
                    [
                        ("Poll the finished fixture member.", "swarm-poll-completed"),
                        ("Poll the foreign fixture member.", "swarm-poll-foreign"),
                        (
                            "Poll the fixture member from an unrelated run.",
                            "swarm-poll-wrong-run",
                        ),
                        ("Wait for the remote fixture member.", "swarm-poll-live"),
                    ]
                    .into_iter()
                    .find_map(|(prompt, id)| text.trim_end().ends_with(prompt).then_some(id))
                });
            if let Some(child) = child {
                const READ_ONLY_CHILD_TOOLS: &[&str] = &[
                    "read_file",
                    "list_files",
                    "glob",
                    "grep_search",
                    "repo_map",
                    "code_symbols",
                    "git_status",
                    "git_diff",
                    "git_log",
                    "store_artifact",
                    "read_artifact",
                    "list_artifacts",
                    "search_memories",
                    "project_memory",
                ];
                let child_tools = request["tools"].as_array();
                assert!(
                    request["tools"].is_null()
                        || child_tools.is_some_and(|tools| tools.iter().all(|tool| {
                            tool["function"]["name"]
                                .as_str()
                                .is_some_and(|name| READ_ONLY_CHILD_TOOLS.contains(&name))
                        })),
                    "read-only Swarm child received non-readonly tools: {}",
                    request["tools"]
                );
                publish.send(("child", json!(child.id))).unwrap();
                let resume = requests
                    .remove(child.id)
                    .expect("each child model may be called once");
                let outcome = child.outcome;
                handlers.push(thread::spawn(move || {
                    // The test owns this deliberate hold after the provider request arrives.
                    // Dropping the sender on an assertion failure also releases the handler.
                    if resume.recv().is_err() {
                        return;
                    }
                    match outcome {
                        MemberOutcome::Answer(answer) => {
                            send(&mut wire, json!({"content":answer}), "stop")
                        }
                        MemberOutcome::Incomplete => send(
                            &mut wire,
                            json!({"content":"An intentionally incomplete child reply."}),
                            "length",
                        ),
                        MemberOutcome::Stop => {
                            let mut unexpected = [0];
                            let closed = match wire.read(&mut unexpected) {
                                Ok(0) => true,
                                Err(error) => error.kind() == std::io::ErrorKind::ConnectionReset,
                                Ok(_) => false,
                            };
                            assert!(
                                closed,
                                "The stopped member's local provider connection was not closed"
                            );
                        }
                    }
                }));
            } else if let Some(result) = poll_reply {
                let label = match result["tool_call_id"].as_str().unwrap() {
                    "swarm-poll-live" => "poll-live",
                    "swarm-poll-completed" => "poll-completed",
                    "swarm-poll-foreign" => "poll-foreign",
                    "swarm-poll-wrong-run" => "poll-wrong-run",
                    id => panic!("unexpected poll response {id}"),
                };
                publish.send((label, result["content"].clone())).unwrap();
                send(
                    &mut wire,
                    json!({"content":"Swarm observation checked.\n[END_TURN: done]"}),
                    "stop",
                );
            } else if let Some(id) = followup {
                let mut arguments = json!({"agent_id":offered[0].id});
                if id == "swarm-poll-wrong-run" {
                    arguments["swarm_run_id"] = json!("swarm-run-unrelated");
                } else if matches!(id, "swarm-poll-completed" | "swarm-poll-live") {
                    arguments["wait_s"] = json!(90);
                }
                let arguments = arguments.to_string();
                send(
                    &mut wire,
                    json!({"tool_calls":[{"index":0,"id":id,"type":"function",
                    "function":{"name":"poll","arguments":arguments}}]}),
                    "tool_calls",
                );
            } else if let Some(receipt) = receipt {
                publish.send(("receipt", receipt)).unwrap();
                if poll_from_launch {
                    let permit = poll_allowed.take().unwrap();
                    let mut arguments = json!({"ids":[offered[0].id,offered[0].id]});
                    if probe_wait {
                        arguments["wait_s"] = json!(90);
                    }
                    let arguments = arguments.to_string();
                    handlers.push(thread::spawn(move || {
                        permit.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
                        send(&mut wire, json!({"tool_calls":[{"index":0,"id":"swarm-poll-live","type":"function",
                            "function":{"name":"poll","arguments":arguments}}]}), "tool_calls");
                    }));
                } else {
                    send(
                        &mut wire,
                        json!({"content":"Child accepted.\n[END_TURN: done]"}),
                        "stop",
                    );
                }
            } else {
                let searched_spawn = current_turn
                    .iter()
                    .find(|m| m["role"] == "tool" && m["tool_call_id"] == "search-spawn-agents")
                    .and_then(|m| m["content"].as_str())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                let eager_spawn = request["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|t| t["function"]["name"] == "spawn_agents")
                });
                if !eager_spawn && searched_spawn.is_none() {
                    assert!(
                        request["tools"].as_array().is_some_and(|tools| {
                            tools.iter().any(|t| t["function"]["name"] == "search_tools")
                                && tools.iter().any(|t| t["function"]["name"] == "execute")
                        }),
                        "Ordinary parent request advertised neither spawn_agents nor search_tools/execute"
                    );
                    remaining += 1;
                    send(
                        &mut wire,
                        json!({"tool_calls":[{"index":0,"id":"search-spawn-agents","type":"function",
                        "function":{"name":"search_tools","arguments":"{\"query\":\"spawn_agents\"}"}}]}),
                        "tool_calls",
                    );
                    continue;
                }
                if let Some(doc) = searched_spawn {
                    assert!(
                        doc["items"]
                            .as_array()
                            .is_some_and(|items| items.iter().any(|i| i["name"] == "spawn_agents")),
                        "Ordinary parent search_tools did not discover native Swarm tool: {doc}"
                    );
                }
                publish.send(("parent", request)).unwrap();
                let roster: Vec<Value> = offered
                    .iter()
                    .map(|member| {
                        json!({
                            "agent_id":member.id,"role":member.role,"objective":member.objective,
                        })
                    })
                    .collect();
                let arguments = json!({"agents":roster}).to_string();
                send(
                    &mut wire,
                    json!({"tool_calls":[{"index":0,"id":call_id,"type":"function",
                    "function":{"name":"spawn_agents","arguments":arguments}}]}),
                    "tool_calls",
                );
            }
        }
        for handler in handlers {
            handler.join().unwrap();
        }
    });
    let mut receipt = None;
    let mut children = BTreeSet::new();
    for _ in 0..members.len() + 2 {
        let (event, value) = received
            .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
            .unwrap_or_else(|error| {
                let attempt_state = read_attempt(client, client.owner_id(), attempt, false);
                panic!(
                    "missing Swarm provider work: {error}; parent={attempt_state:?}; observed={children:?}\n{}",
                    std::fs::read_to_string(&log_path).unwrap()
                )
            });
        match event {
            "receipt" => receipt = Some(value),
            "child" => assert!(children.insert(value.as_str().unwrap().to_owned())),
            "parent" => {}
            _ => unreachable!(),
        }
    }
    let receipt = receipt.expect("parent tool acknowledgement");
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert_eq!(children.len(), members.len());
    let run = receipt["swarm_run_id"].as_str().unwrap();
    assert_eq!(receipt["swarm_key"], SWARM);
    let status = format!("/api/v4/swarm/status/{SWARM}?run={run}");
    let live = json_response(&get(api.address, &status), 200);
    assert_eq!(live["data"]["source"], "live");
    assert_eq!(live["data"]["agent_count"], members.len());
    for member in members {
        assert_eq!(
            member_status(&live["data"], member.id),
            Some("running"),
            "{live}"
        );
    }
    if poll_from_launch {
        allow_poll.send(()).unwrap();
    }
    let mut remote_poll = None;
    if matches!(
        probe,
        PollProbe::CrossResident | PollProbe::CrossResidentStop
    ) {
        wait_for_resident_attempt(client, attempt, &mut resident, &log_path);
        let remote_root = root.join("poll-resident");
        std::fs::create_dir(&remote_root).unwrap();
        let _ = connect_authority(&remote_root, connection);
        let remote_log = remote_root.join("stderr");
        let mut remote =
            start_swarm_resident(&remote_root, &remote_log, address, "swarm-poll-resident");
        assert_ne!(resident.child.id(), remote.child.id());

        let worker_job = |task: &str| {
            client
                .query(
                    "worker_job.get",
                    json!({
                        "task_id":task,"user_id":client.owner_id(),
                    })
                    .as_object(),
                    None,
                    None,
                )
                .unwrap()
        };
        let accepted = &receipt["spawned"][0];
        let worker_task = accepted["task_id"]
            .as_str()
            .or_else(|| receipt["task_id"].as_str())
            .unwrap();
        let running_worker = worker_job(worker_task);
        assert_eq!(
            running_worker["claimOwner"], "swarm-worker-resident",
            "{running_worker}"
        );

        // With its model response already held, briefly pause only the first
        // fixture process so the second resident deterministically claims the Turn.
        let worker_pid = resident.child.id().to_string();
        let signal = |signal: &str| {
            assert!(Command::new("kill")
                .args([signal, &worker_pid])
                .status()
                .unwrap()
                .success())
        };
        signal("-STOP");
        let submitted = json_response(&request_with_body(
            api.address, "POST", &format!("/api/v4/conversations/{CONVERSATION}/turns"), None,
            &json!({"commandId":"swarm-cross-resident-poll","message":"Wait for the remote fixture member.",
                "config":{"model":MODEL}}).to_string(),
        ), 200);
        let remote_task = submitted["data"]["attempt"]["taskId"].as_str().unwrap();
        let remote_attempt = submitted["data"]["attempt"]["attemptId"]
            .as_str()
            .unwrap()
            .to_owned();
        wait_for_poll_start(client, remote_task);
        signal("-CONT");
        let polling_job = worker_job(remote_task);
        assert_eq!(
            polling_job["claimOwner"], "swarm-poll-resident",
            "{polling_job}"
        );
        let early = received.recv_timeout(Duration::from_secs(2));
        assert!(
            matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
            "Swarm poll returned while the actual remote member was still held: {early:?}"
        );
        if probe == PollProbe::CrossResidentStop {
            stop_waiting_parent(&api, client, &remote_attempt, &mut remote);
            let still_running = json_response(&get(api.address, &status), 200);
            assert_eq!(
                member_status(&still_running["data"], members[0].id),
                Some("running")
            );
        } else {
            remote_poll = Some((remote, remote_log, remote_attempt));
        }
    }
    if probe_wait {
        wait_for_poll_start(client, task);
        let early = received.recv_timeout(Duration::from_secs(2));
        assert!(
            matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
            "Swarm poll returned while the actual member was still held: {early:?}"
        );
        if probe == PollProbe::Stop {
            stop_waiting_parent(&api, client, attempt, &mut resident);
            let still_running = json_response(&get(api.address, &status), 200);
            assert_eq!(
                member_status(&still_running["data"], members[0].id),
                Some("running")
            );
        }
    } else if probe == PollProbe::Immediate {
        let (event, output) = received.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
        assert_eq!(event, "poll-live");
        let output = output.as_str().unwrap();
        assert!(output.contains("\"agent_status\":\"running\""), "{output}");
        assert!(
            output.contains(&format!("\"swarm_run_id\":\"{run}\"")),
            "{output}"
        );
        assert_eq!(output.matches("(swarm agent)").count(), 1, "{output}");
        assert!(!output.contains(CHILD_RESULT), "{output}");
    }
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    for (index, member) in members.iter().enumerate() {
        if matches!(member.outcome, MemberOutcome::Stop) {
            let activity = json_response(&get(api.address, "/api/v4/activity/background"), 200);
            let running = activity["data"]["swarms"].as_array().unwrap();
            assert!(
                running
                    .iter()
                    .any(|swarm| swarm["swarm_id"] == run && swarm["swarm_key"] == SWARM),
                "{activity}"
            );
            let stop_path = |key| format!("/api/v4/swarm/runs/{key}/agents/{}/stop", member.id);
            let stop = |key| request_with_body(api.address, "POST", &stop_path(key), None, "");
            let receipt = json_response(&stop(run), 200);
            assert_eq!(receipt["data"]["stopped"], true);
            assert_eq!(receipt["data"]["swarmId"], run);
            assert_eq!(receipt["data"]["agentId"], member.id);
            let repeated = json_response(&stop(run), 409);
            assert_eq!(repeated["code"], "swarm_agent_not_running");
            let alias = json_response(&stop(SWARM), 404);
            assert_eq!(alias["code"], "swarm_agent_not_found");
        }
        resumes.remove(member.id).unwrap().send(()).unwrap();
        loop {
            let result = json_response(&get(api.address, &status), 200);
            if member_status(&result["data"], member.id) == Some(member.status()) {
                let terminal = index + 1 == members.len();
                assert_eq!(result["data"]["terminated"], terminal, "{result}");
                for remaining in &members[index + 1..] {
                    assert_eq!(
                        member_status(&result["data"], remaining.id),
                        Some("running"),
                        "{result}"
                    );
                }
                break;
            }
            assert!(
                Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
                "Swarm member failed to finish: {result}\n{}",
                std::fs::read_to_string(&log_path).unwrap()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
    if probe_poll {
        if matches!(probe, PollProbe::Wait | PollProbe::CrossResident) {
            let (event, value) = received
                .recv_timeout(Duration::from_secs(15))
                .expect("committed member completion woke poll before its deadline");
            assert_eq!(event, "poll-live");
            let output = value.as_str().unwrap();
            assert!(
                output.contains("\"agent_status\":\"completed\"") && output.contains(CHILD_RESULT),
                "{output}"
            );
            assert!(
                output.contains(&format!("\"swarm_run_id\":\"{run}\"")),
                "{output}"
            );
        }
        if let Some((mut remote, log, attempt)) = remote_poll {
            wait_for_resident_attempt(client, &attempt, &mut remote, &log);
        }
        if probe != PollProbe::Stop {
            wait_for_resident_attempt(client, attempt, &mut resident, &log_path);
        }
        for (conversation, prompt, expected) in [
            (
                CONVERSATION,
                "Poll the finished fixture member.",
                "poll-completed",
            ),
            (
                CONVERSATION,
                "Poll the fixture member from an unrelated run.",
                "poll-wrong-run",
            ),
            (
                "other-swarm-poll-conversation",
                "Poll the foreign fixture member.",
                "poll-foreign",
            ),
        ] {
            let submitted = json_response(
                &request_with_body(
                    api.address,
                    "POST",
                    &format!("/api/v4/conversations/{conversation}/turns"),
                    None,
                    &json!({"commandId":format!("{expected}-{revision}"),"message":prompt,
                    "conversation":{"allowCreate":true},"config":{"model":MODEL}})
                    .to_string(),
                ),
                200,
            );
            let followup = submitted["data"]["attempt"]["attemptId"].as_str().unwrap();
            let (event, output) = received.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
            assert_eq!(
                event, expected,
                "unexpected provider event payload: {output}"
            );
            let output = output.as_str().unwrap();
            if expected == "poll-completed" {
                assert!(
                    output.contains("\"agent_status\":\"completed\"")
                        && output.contains(CHILD_RESULT),
                    "{output}"
                );
                assert!(
                    output.contains(&format!("\"swarm_run_id\":\"{run}\"")),
                    "{output}"
                );
            } else {
                assert!(
                    output.contains("unavailable in this conversation")
                        && !output.contains(CHILD_RESULT),
                    "{output}"
                );
            }
            wait_for_resident_attempt(client, followup, &mut resident, &log_path);
        }
    }
    provider_thread.join().unwrap();
    if probe == PollProbe::Stop {
        let state = read_attempt(client, client.owner_id(), attempt, false).unwrap();
        assert_eq!(state["status"], "interrupted", "{state}");
    } else {
        wait_for_resident_attempt(client, attempt, &mut resident, &log_path);
    }
    drop(resident);
    drop(api);
    let cold = launch_server(root, connection, false);
    let persisted = json_response(&get(cold.address, &status), 200);
    assert_eq!(persisted["data"]["source"], "persisted");
    let snapshot = client
        .query(
            "swarm.session.get",
            json!({"swarm_key":SWARM,"include_agents":true}).as_object(),
            None,
            None,
        )
        .unwrap();
    for member in members {
        assert_eq!(
            member_status(&persisted["data"], member.id),
            Some(member.status())
        );
        let member_record = snapshot["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["agent_id"] == member.id)
            .unwrap();
        if let MemberOutcome::Answer(answer) = member.outcome {
            assert_eq!(member_record["result"]["final_answer"], answer);
        } else {
            assert!(member_record["result"]["error_message"]
                .as_str()
                .is_some_and(|error| !error.is_empty()));
        }
        let accepted = receipt["spawned"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["agent_id"] == member.id)
            .unwrap();
        let task = accepted["task_id"]
            .as_str()
            .or_else(|| receipt["task_id"].as_str())
            .unwrap();
        let job = client
            .query(
                "worker_job.get",
                json!({"task_id":task,"user_id":1}).as_object(),
                None,
                None,
            )
            .unwrap();
        let terminal = if member.status() == "completed" {
            "succeeded"
        } else {
            member.status()
        };
        assert_eq!(job["status"], terminal);
        assert_eq!(job["resultRef"], run);
    }
    run.to_owned()
}

pub(super) fn member_status<'a>(status: &'a Value, id: &str) -> Option<&'a str> {
    status["agents"]
        .as_array()?
        .iter()
        .find(|entry| entry["id"] == id)?["status"]
        .as_str()
}

fn read_archive(client: &StorageV2Client, run: &str) -> (String, Value) {
    read_member_archive(client, run, "native-agent")
}

pub(super) fn read_member_archive(
    client: &StorageV2Client,
    run: &str,
    agent_id: &str,
) -> (String, Value) {
    let digest = |bytes: &[u8]| -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    let archive_key = format!(
        "1:{}:{}",
        digest(run.as_bytes()),
        digest(agent_id.as_bytes())
    );
    let archive = client
        .query(
            "record.get",
            json!({"namespace":"swarm.run_results.v1","key":archive_key,"user_id":1}).as_object(),
            None,
            None,
        )
        .unwrap();
    (archive_key, archive)
}

pub(super) fn read_request(wire: &mut BufReader<TcpStream>) -> Value {
    let mut size = 0;
    for line in wire.by_ref().lines() {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            size = length.trim().parse::<usize>().unwrap();
        }
    }
    let mut body = vec![0; size];
    wire.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

pub(super) fn send(wire: &mut BufReader<TcpStream>, delta: Value, finish: &str) {
    let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}],
        "usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}});
    let stream = format!("data: {data}\n\ndata: [DONE]\n\n");
    write!(wire.get_mut(),"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",stream.len()).unwrap();
}
