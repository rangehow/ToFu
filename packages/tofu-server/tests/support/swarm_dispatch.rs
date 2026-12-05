//! Ordinary parent Turn, native Swarm admission and one real local child inference.
#![cfg(target_os = "linux")]

use super::checkpoint_continue::wait_for_resident_ready;
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const CONVERSATION: &str = "native-swarm-dispatch-proof";
const SWARM: &str = "swarm:1:native-swarm-dispatch-proof";
const OBJECTIVE: &str = "Return the exact marker ORIOLE_37 from this child.";
const CHILD_RESULT: &str = "Child verified ORIOLE_37.";
const MODEL: &str = "fixture-voice";

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_swarm_dispatch_runs_and_settles_one_fenced_local_worker() {
    let root = scratch("native-swarm-dispatch");
    let db = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":db.address.port(),"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    let config = root.join("resident-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = provider.local_addr().unwrap();
    let mut catalog = super::paper_podcast_reads::routing(address, false, 1);
    catalog["document"]["offerings"][0]["actual_pricing"] = json!({
        "input":0,"output":0,"cache_read":0,"cache_write":0,
        "currency":"USD","unit":"per_million_tokens"
    });
    client
        .command(
            "model_routing.commit",
            catalog.as_object(),
            Some("swarm-local-model"),
            None,
        )
        .unwrap();

    let launch_server = |split| {
        start_server_at_connection(root.clone(), connection.clone(), |_, command| {
            command.env_remove("TOFU_PROJECT_PATH");
            if split {
                command.env("TOFU_PROCESS_ROLE", "api");
            } else {
                command.env_remove("TOFU_PROCESS_ROLE");
            }
        })
    };
    let initial = launch_server(false);
    let submitted = request_with_body(
        initial.address,
        "POST",
        &format!("/api/v4/conversations/{CONVERSATION}/turns"),
        None,
        &json!({"commandId":"first-swarm-parent","message":"Delegate one exact text task.",
            "conversation":{"allowCreate":true},"config":{"model":MODEL}})
        .to_string(),
    );
    json_response(&submitted, 200);
    drop(initial);

    let log_path = root.join("resident.stderr");
    let state = root.join("data/execution-service.json");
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
    let api = launch_server(true);
    let (publish, received) = mpsc::channel();
    let (resume, blocked) = mpsc::channel();

    let provider_thread = thread::spawn(move || {
        let mut handlers = Vec::new();
        let mut release = Some(blocked);
        for _ in 0..3 {
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let request = read_request(&mut wire);
            let child = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "user" && m["content"] == OBJECTIVE);
            let receipt = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == "spawn-one")
                .and_then(|m| m["content"].as_str())
                .map(|text| {
                    serde_json::from_str::<Value>(text)
                        .unwrap_or_else(|error| panic!("Invalid Swarm tool reply {text:?}: {error}"))
                });
            if child {
                assert!(request["tools"].is_null() || request["tools"] == json!([]));
                publish.send(("child", request)).unwrap();
                let resume = release.take().expect("the child model may be called once");
                handlers.push(thread::spawn(move || {
                    resume.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
                    send(&mut wire, json!({"content":CHILD_RESULT}), "stop");
                }));
            } else if let Some(receipt) = receipt {
                publish.send(("receipt", receipt)).unwrap();
                send(
                    &mut wire,
                    json!({"content":"Child accepted.\n[END_TURN: done]"}),
                    "stop",
                );
            } else {
                assert!(request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "spawn_agents"));
                publish.send(("parent", request)).unwrap();
                let arguments = json!({"agents":[{"agent_id":"native-agent","role":"researcher","objective":OBJECTIVE}]}).to_string();
                send(
                    &mut wire,
                    json!({"tool_calls":[{"index":0,"id":"spawn-one","type":"function",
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
    let mut saw_child = false;
    for _ in 0..3 {
        let (event, value) = received
            .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
            .unwrap_or_else(|error| {
                panic!(
                    "missing Swarm provider work: {error}\n{}",
                    std::fs::read_to_string(&log_path).unwrap()
                )
            });
        match event {
            "receipt" => receipt = Some(value),
            "child" => saw_child = true,
            "parent" => {}
            _ => unreachable!(),
        }
    }
    let receipt = receipt.expect("parent tool acknowledgement");
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert!(saw_child);
    let run = receipt["swarm_run_id"].as_str().unwrap();
    let task = receipt["task_id"].as_str().unwrap();
    assert_eq!(receipt["swarm_key"], SWARM);
    let status = format!("/api/v4/swarm/status/{SWARM}?run={run}");
    let live = json_response(&get(api.address, &status), 200);
    assert_eq!(live["data"]["source"], "live");
    assert_eq!(live["data"]["agents"][0]["id"], "native-agent");
    assert_eq!(live["data"]["agents"][0]["status"], "running");
    resume.send(()).unwrap();
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let result = json_response(&get(api.address, &status), 200);
        if result["data"]["terminated"] == true {
            assert_eq!(
                result["data"]["agents"][0]["status"], "completed",
                "{result}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline && resident.child.try_wait().unwrap().is_none(),
            "Swarm failed to finish: {result}\n{}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }
    provider_thread.join().unwrap();
    drop(resident);
    drop(api);
    let cold = launch_server(false);
    let persisted = json_response(&get(cold.address, &status), 200);
    assert_eq!(persisted["data"]["source"], "persisted");
    assert_eq!(persisted["data"]["agents"][0]["status"], "completed");
    let snapshot = client
        .query(
            "swarm.session.get",
            json!({"swarm_key":SWARM,"include_agents":true}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        snapshot["agents"][0]["result"]["final_answer"],
        CHILD_RESULT
    );
    let job = client
        .query(
            "worker_job.get",
            json!({"task_id":task,"user_id":1}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(job["status"], "succeeded");
    assert_eq!(job["resultRef"], run);
}

fn read_request(wire: &mut BufReader<TcpStream>) -> Value {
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

fn send(wire: &mut BufReader<TcpStream>, delta: Value, finish: &str) {
    let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}],
        "usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}});
    let stream = format!("data: {data}\n\ndata: [DONE]\n\n");
    write!(wire.get_mut(),"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",stream.len()).unwrap();
}
