//! Actual parent inference, fenced prerequisite evidence, and dependent Worker entry.
#![cfg(target_os = "linux")]

use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{
    connect, connect_authority, launch_server, member_status, read_member_archive, read_request,
    send, CONVERSATION, MODEL, SWARM,
};
use super::*;
use tofu_storage_client::StorageV2Client;

const PREREQUISITE: &str = "Check the prerequisite and report its synthetic outcome.";
const SECOND: &str = "Read the exact reported prerequisite, then reply.";
const THIRD: &str = "Use the verified prerequisite, then return the third worker answer.";
const CALL: &str = "one-swarmed-dependency";

#[derive(Clone, Copy, Debug)]
enum Predecessor {
    ConfirmedSuccess,
    ConfirmedFailure,
    AgentStop,
    RunStop,
    LostStream,
    LostResident,
    LateArchiveConflict,
}

impl Predecessor {
    fn final_status(self) -> &'static str {
        match self {
            Self::ConfirmedSuccess => "completed",
            Self::AgentStop | Self::RunStop => "cancelled",
            Self::ConfirmedFailure
            | Self::LostStream
            | Self::LostResident
            | Self::LateArchiveConflict => "failed",
        }
    }

    fn releases(self) -> bool {
        !matches!(
            self,
            Self::LostStream | Self::LostResident | Self::RunStop | Self::LateArchiveConflict
        )
    }
}

#[test]
fn sqlite_swarm_releases_only_confirmed_prerequisites() {
    for predecessor in [
        Predecessor::ConfirmedSuccess,
        Predecessor::ConfirmedFailure,
        Predecessor::AgentStop,
        Predecessor::RunStop,
        Predecessor::LostStream,
    ] {
        exercise(true, predecessor, &[("second", SECOND)]);
    }
}

#[test]
fn tofudb_swarm_releases_only_confirmed_prerequisites() {
    for predecessor in [
        Predecessor::ConfirmedSuccess,
        Predecessor::ConfirmedFailure,
        Predecessor::AgentStop,
        Predecessor::RunStop,
        Predecessor::LostStream,
    ] {
        exercise(false, predecessor, &[("second", SECOND)]);
    }
}

#[test]
fn sqlite_swarm_restart_does_not_replay_an_unconfirmed_prerequisite() {
    exercise(true, Predecessor::LostResident, &[("second", SECOND)]);
}

#[test]
fn tofudb_swarm_restart_does_not_replay_an_unconfirmed_prerequisite() {
    exercise(false, Predecessor::LostResident, &[("second", SECOND)]);
}

#[test]
fn sqlite_swarm_releases_and_recovers_the_same_root_fanout() {
    verify_fanout(true);
}

#[test]
fn tofudb_swarm_releases_and_recovers_the_same_root_fanout() {
    verify_fanout(false);
}

#[test]
fn sqlite_swarm_fanout_rolls_back_both_successors_on_late_archive_conflict() {
    exercise(
        true,
        Predecessor::LateArchiveConflict,
        &[("second", SECOND), ("third", THIRD)],
    );
}

fn verify_fanout(sqlite: bool) {
    let successors = &[("second", SECOND), ("third", THIRD)];
    exercise(sqlite, Predecessor::ConfirmedSuccess, successors);
    exercise(sqlite, Predecessor::LostResident, successors);
}

fn dependent_answer(agent: &str) -> String {
    format!("{agent} received the exact prerequisite archive.")
}

fn exercise(
    sqlite: bool,
    predecessor: Predecessor,
    successors: &'static [(&'static str, &'static str)],
) {
    let root = scratch("swarm-native-dependency");
    let mut sql = sqlite.then(|| Sidecar::start(&root));
    let mut native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = |sql: Option<&Sidecar>, native: Option<&NativeAuthority>| {
        if let Some(sql) = sql {
            let connection = json!({
                "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
                "backend":"sqlite","protocol":"storage.v1","ownerId":1,
            });
            let client = connect_authority(&root, &connection);
            (connection, client)
        } else {
            connect(&root, native.unwrap())
        }
    };
    let (mut config, mut client) = connection(sql.as_ref(), native.as_ref());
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
            Some("swarm-prerequisite-model"),
            None,
        )
        .unwrap();

    let initial = launch_server(&root, &config, false);
    let created = json_response(&request_with_body(
        initial.address, "POST", &format!("/api/v4/conversations/{CONVERSATION}/turns"), None,
        &json!({"commandId":"swarm-prerequisite","message":"Assign the prerequisite and its dependent.",
            "conversation":{"allowCreate":true},"config":{"model":MODEL}}).to_string(),
    ), 200);
    let attempt = created["data"]["attempt"]["attemptId"].as_str().unwrap();
    drop(initial);
    let state = root.join("data/execution-service.json");
    let log_path = root.join("resident-dependency.stderr");
    let make_resident = || {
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
                .stderr(std::fs::File::create(&log_path).unwrap())
                .spawn()
                .unwrap(),
            address,
            data_dir: root.clone(),
            stderr: Arc::new(Mutex::new(String::new())),
        };
        wait_for_resident_ready(&mut resident, &state, &log_path);
        resident
    };
    let mut resident = make_resident();
    let mut api = launch_server(&root, &config, true);

    let (published, observed) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let responder = thread::spawn(move || {
        let mut prerequisite = Some(proceed);
        let mut handlers = Vec::new();
        let mut remaining = 3 + if predecessor.releases() {
            successors.len()
        } else {
            0
        };
        while remaining > 0 {
            remaining -= 1;
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let request = read_request(&mut wire);
            let messages = request["messages"].as_array().unwrap();
            let child = messages
                .iter()
                .filter_map(|message| message["content"].as_str())
                .find(|content| {
                    content.starts_with(PREREQUISITE)
                        || successors
                            .iter()
                            .any(|(_, objective)| content.starts_with(objective))
                });
            if child == Some(PREREQUISITE) {
                let proceed = prerequisite
                    .take()
                    .expect("native prerequisite called once");
                published.send(("prerequisite", Value::Null)).unwrap();
                handlers.push(thread::spawn(move || {
                    // The fixture can restart the resident and authority before releasing this reply.
                    if proceed.recv().is_err() {
                        return;
                    }
                    match predecessor {
                        Predecessor::ConfirmedSuccess => send(
                            &mut wire,
                            json!({"content":"The first worker observed ORANGE_7."}),
                            "stop",
                        ),
                        Predecessor::ConfirmedFailure => send(
                            &mut wire,
                            json!({"content":"Stopped at provider length."}),
                            "length",
                        ),
                        Predecessor::AgentStop | Predecessor::RunStop => {
                            let mut unexpected = [0];
                            match wire.read(&mut unexpected) {
                                Ok(0) => {}
                                Err(error)
                                    if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                                unexpected => panic!(
                                    "Stopped prerequisite provider still held: {unexpected:?}"
                                ),
                            }
                        }
                        Predecessor::LostStream
                        | Predecessor::LostResident
                        | Predecessor::LateArchiveConflict => {}
                    }
                }));
            } else if let Some(content) = child {
                let (agent, objective) = successors
                    .iter()
                    .copied()
                    .find(|(_, objective)| content.starts_with(objective))
                    .unwrap();
                let evidence = content
                    .strip_prefix(objective)
                    .and_then(|rest| rest.strip_prefix("\n\nResults from prerequisite tasks:\n"))
                    .unwrap();
                let evidence: Value = serde_json::from_str(evidence).unwrap();
                assert_eq!(evidence["agent_id"], "first");
                assert_eq!(evidence["status"], predecessor.final_status());
                if matches!(predecessor, Predecessor::ConfirmedSuccess) {
                    assert_eq!(
                        evidence["result"]["final_answer"],
                        "The first worker observed ORANGE_7."
                    );
                } else {
                    assert!(evidence["result"]["error_message"].is_string());
                }
                published.send(("dependent", json!(agent))).unwrap();
                send(
                    &mut wire,
                    json!({"content":dependent_answer(agent)}),
                    "stop",
                );
            } else if let Some(receipt) = messages
                .iter()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == CALL)
            {
                let text = receipt["content"].as_str().unwrap();
                published
                    .send((
                        "receipt",
                        serde_json::from_str(text).unwrap_or_else(|_| panic!("{text}")),
                    ))
                    .unwrap();
                send(
                    &mut wire,
                    json!({"content":"The workers were accepted.\n[END_TURN: done]"}),
                    "stop",
                );
            } else {
                let searched_spawn = messages
                    .iter()
                    .find(|m| m["role"] == "tool" && m["tool_call_id"] == "search-spawn-agents")
                    .and_then(|m| m["content"].as_str())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                let eager_schema = request["tools"].as_array().and_then(|tools| {
                    tools
                        .iter()
                        .find(|tool| tool["function"]["name"] == "spawn_agents")
                        .map(|tool| tool["function"]["parameters"].clone())
                });
                let spawn_params = if let Some(params) = eager_schema {
                    params
                } else if let Some(doc) = searched_spawn {
                    doc["items"]
                        .as_array()
                        .and_then(|items| items.iter().find(|i| i["name"] == "spawn_agents"))
                        .and_then(|item| item.get("arguments_schema").cloned())
                        .unwrap_or_else(|| panic!("search_tools missed spawn_agents: {doc}"))
                } else {
                    assert!(
                        request["tools"].as_array().is_some_and(|tools| {
                            tools
                                .iter()
                                .any(|t| t["function"]["name"] == "search_tools")
                                && tools.iter().any(|t| t["function"]["name"] == "execute")
                        }),
                        "missing spawn_agents and search_tools/execute on parent wire"
                    );
                    remaining += 1;
                    send(
                        &mut wire,
                        json!({"tool_calls":[{"index":0,"id":"search-spawn-agents","type":"function",
                        "function":{"name":"search_tools","arguments":"{\"query\":\"spawn_agents\"}"}}]}),
                        "tool_calls",
                    );
                    continue;
                };
                assert_eq!(
                    spawn_params["properties"]["agents"]["items"]["properties"]["depends_on"]
                        ["type"],
                    "array",
                    "spawn_agents schema missing depends_on array: {spawn_params}"
                );
                let mut agents: Vec<Value> = successors.iter().map(|(agent, objective)|
                    json!({"agent_id":agent,"role":"analyst","objective":objective,"depends_on":["first"]})
                ).collect();
                agents.insert(
                    1,
                    json!({"agent_id":"first","role":"researcher","objective":PREREQUISITE}),
                );
                let agents = json!({"agents":agents});
                send(
                    &mut wire,
                    json!({"tool_calls":[{"index":0,"id":CALL,"type":"function",
                    "function":{"name":"spawn_agents","arguments":agents.to_string()}}]}),
                    "tool_calls",
                );
            }
        }
        for handler in handlers {
            handler.join().unwrap();
        }
        provider
    });

    let observe = || {
        observed
            .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
            .unwrap_or_else(|error| {
                panic!(
                    "{error}; {predecessor:?}\n{}",
                    std::fs::read_to_string(&log_path).unwrap()
                )
            })
    };
    let mut receipt = None;
    for _ in 0..2 {
        match observe() {
            ("prerequisite", _) => {}
            ("receipt", value) => receipt = Some(value),
            (phase, _) => panic!("Unexpected {phase} before prerequisite settlement"),
        }
    }
    let receipt = receipt.unwrap();
    assert_eq!(receipt["ok"], true);
    let run = receipt["swarm_run_id"].as_str().unwrap();
    let task = |id| {
        receipt["spawned"]
            .as_array()
            .unwrap()
            .iter()
            .find(|member| member["agent_id"] == id)
            .unwrap()["task_id"]
            .as_str()
            .unwrap()
    };
    let worker = |client: &StorageV2Client, id| {
        client
            .query(
                "worker_job.get",
                json!({"user_id":1,"task_id":task(id)}).as_object(),
                None,
                None,
            )
            .unwrap()
    };
    assert_eq!(
        receipt["spawned"].as_array().unwrap().len(),
        successors.len() + 1
    );
    for (agent, _) in successors {
        assert!(
            worker(&client, *agent).is_null(),
            "{agent} has a claimable job before the prerequisite settles"
        );
    }
    let status_path = format!("/api/v4/swarm/status/{SWARM}?run={run}");
    let live = json_response(&get(api.address, &status_path), 200);
    assert_eq!(member_status(&live["data"], "first"), Some("running"));
    for (agent, _) in successors {
        assert_eq!(member_status(&live["data"], agent), Some("pending"));
    }
    if matches!(predecessor, Predecessor::AgentStop) {
        let stop_path = format!("/api/v4/swarm/runs/{run}/agents/first/stop");
        let stop = json_response(
            &request_with_body(api.address, "POST", &stop_path, None, ""),
            200,
        );
        assert_eq!(stop["data"]["stopped"], true);
    }
    if matches!(predecessor, Predecessor::RunStop) {
        let abort_path = format!("/api/v4/agents/swarm/abort/{run}");
        let abort = json_response(
            &request_with_body(api.address, "POST", &abort_path, None, ""),
            200,
        );
        assert_eq!(abort["data"]["message"], "Swarm abort requested");
    }
    let late_conflict = matches!(predecessor, Predecessor::LateArchiveConflict);
    if late_conflict {
        let key = tofu_storage_client::swarm_archive::key(1, run, "third");
        let sidecar = sql.as_ref().unwrap();
        sidecar.execute_fixture_sql(&format!(
            "CREATE TRIGGER fixture_final_successor_conflict BEFORE INSERT ON storage_records \
             WHEN NEW.namespace='swarm.run_results.v1' AND NEW.record_key='{key}' \
             BEGIN SELECT RAISE(ABORT, 'fixture final successor archive conflict'); END"
        ));
        release.send(()).unwrap();
        let expected = format!("native Swarm worker {} did not settle", task("first"));
        let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
        loop {
            let diagnostic = std::fs::read_to_string(&log_path).unwrap();
            if diagnostic.contains(&expected) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Missing late settlement refusal: {diagnostic}"
            );
            thread::sleep(Duration::from_millis(25));
        }

        assert_eq!(worker(&client, "first")["status"], "running");
        for (agent, _) in successors {
            assert!(
                worker(&client, *agent).is_null(),
                "staged Worker {agent} escaped rollback"
            );
        }
        for agent in ["first", "second", "third"] {
            let record = client
                .query(
                    "record.get",
                    json!({
                        "namespace":"swarm.run_results.v1","user_id":1,
                        "key":tofu_storage_client::swarm_archive::key(1, run, agent),
                    })
                    .as_object(),
                    None,
                    None,
                )
                .unwrap();
            assert!(record.is_null(), "staged archive {agent} escaped rollback");
        }
        sidecar.execute_fixture_sql("DROP TRIGGER fixture_final_successor_conflict");
    }
    let lost_resident = late_conflict || matches!(predecessor, Predecessor::LostResident);
    if lost_resident {
        wait_for_resident_attempt(&client, attempt, &mut resident, &log_path);
        drop(resident);
        drop(api);
        drop(client);
        drop(sql.take());
        drop(native.take());
        sql = sqlite.then(|| Sidecar::start(&root));
        native = (!sqlite).then(|| serve_native_authority_for_owner(&root, 1, false));
        (config, client) = connection(sql.as_ref(), native.as_ref());
        resident = make_resident();
        api = launch_server(&root, &config, true);
    }
    if !late_conflict {
        release.send(()).unwrap();
    }
    if predecessor.releases() {
        let mut observed = std::collections::BTreeSet::new();
        for _ in successors {
            let (kind, agent) = observe();
            assert_eq!(kind, "dependent");
            assert!(
                observed.insert(agent.as_str().unwrap().to_owned()),
                "duplicate dependent {agent}"
            );
        }
        assert_eq!(
            observed,
            successors
                .iter()
                .map(|(agent, _)| agent.to_string())
                .collect()
        );
    }
    let provider = responder.join().unwrap();
    wait_for_resident_attempt(&client, attempt, &mut resident, &log_path);
    let until = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let status = json_response(&get(api.address, &status_path), 200);
        if status["data"]["terminated"] == true && status["data"]["source"] == "persisted" {
            assert_eq!(
                member_status(&status["data"], "first"),
                Some(predecessor.final_status())
            );
            for (agent, _) in successors {
                assert_eq!(
                    member_status(&status["data"], agent),
                    Some(if predecessor.releases() {
                        "completed"
                    } else {
                        "cancelled"
                    })
                );
            }
            break;
        }
        assert!(Instant::now() < until, "{predecessor:?}: {status}");
        thread::sleep(Duration::from_millis(25));
    }
    drop(resident);
    drop(api);
    drop(client);
    drop(sql);
    drop(native);
    let sql = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| serve_native_authority_for_owner(&root, 1, false));
    let (_, client) = connection(sql.as_ref(), native.as_ref());
    let first = worker(&client, "first");
    assert_eq!(first["attempt"], if lost_resident { 2 } else { 1 });
    assert_eq!(first["resultRef"], run);
    provider.set_nonblocking(true).unwrap();
    assert!(
        matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "The resident made a model call beyond the observed workers"
    );

    for (agent, _) in successors {
        let successor = worker(&client, *agent);
        assert_eq!(
            successor["attempt"],
            if predecessor.releases() { 1 } else { 0 }
        );
        let (_, archived) = read_member_archive(&client, run, agent);
        if predecessor.releases() {
            assert_eq!(
                archived["value"]["result"]["final_answer"],
                dependent_answer(agent)
            );
        } else {
            assert_eq!(
                archived["value"]["result"]["recovery_reason"],
                "swarm_dependency_not_released"
            );
            assert_eq!(successor["cancelReason"], "swarm_dependency_not_released");
        }
    }
}
