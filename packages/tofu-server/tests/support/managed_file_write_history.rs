//! Live managed write receipt through HTTP, a resident, and the selected authority.
use super::checkpoint_continue::wait_for_resident_attempt;
use super::knowledge_batch_upload::json_response;
use super::plan_execution::start_plan_resident;
use super::swarm_dispatch::{connect_authority, read_request, send};
use super::*;
use std::net::Shutdown;
use tofu_core_rs::engine::storage_v2::{read_all_task_events, read_attempt, read_turn_record};

#[test]
fn sqlite_managed_write_requires_ack_before_publication() {
    verify(true);
}

#[test]
#[ignore = "requires the standalone TofuDB authority"]
fn tofudb_managed_write_requires_ack_before_publication() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("managed-file-write-history");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let relay = native
        .as_ref()
        .map(|server| relay_native_authority(server.address));
    let authority = sql
        .as_ref()
        .map(|sql| &sql.authority)
        .or(relay.as_ref())
        .unwrap();
    let mut connection = json!({"host":"127.0.0.1","token":TOKEN,"ownerId":1});
    if let Some(sql) = &sql {
        connection["port"] = json!(sql.authority.port);
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["port"] = json!(authority.port);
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
    let (proceed, started) = mpsc::channel();
    let (reported, result) = mpsc::channel();
    let provider = thread::spawn(move || {
        let (wire, _) = listener.accept().unwrap();
        wire.set_read_timeout(Some(FIXTURE_STARTUP_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(wire);
        let _request = read_request(&mut wire);
        started.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
        let args = json!({
            "path":"synthetic-notes.txt","overwrite":true,"content":"updated fixture line\n"
        });
        send(
            &mut wire,
            json!({"tool_calls":[{"index":0,"id":"synthetic-file-edit","type":"function",
                "function":{"name":"write_file","arguments":args.to_string()}}]}),
            "tool_calls",
        );
        let (wire, _) = listener.accept().unwrap();
        wire.set_read_timeout(Some(FIXTURE_STARTUP_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(wire);
        let result = read_request(&mut wire);
        send(
            &mut wire,
            json!({"content":"Updated the synthetic note."}),
            "stop",
        );
        reported.send(result).unwrap();
    });
    let (mut resident, log) = start_plan_resident(&root, address);
    let conversation = "managed-file-history";
    let reply = request_with_body(
        server.address, "POST", &format!("/api/v4/conversations/{conversation}/turns"), None,
        &json!({
            "commandId":"request-synthetic-edit","message":"Edit the synthetic note in the managed workspace.",
            "conversation":{"allowCreate":true,"title":"Synthetic file write"},
            "config":{"model":"fixture"},
        }).to_string(),
    );
    let accepted = json_response(&reply, 200);
    let attempt_id = accepted["data"]["attempt"]["attemptId"].as_str().unwrap();
    let turn_id = accepted["data"]["turn"]["turnId"].as_str().unwrap();
    let task_id = accepted["data"]["attempt"]["taskId"].as_str().unwrap();
    let saved = read_attempt(&client, 1, attempt_id, true).unwrap();
    let workspace = PathBuf::from(saved["config"]["projectPath"].as_str().unwrap())
        .canonicalize()
        .unwrap();
    assert!(workspace.starts_with(root.join("data")), "{workspace:?}");
    let file = workspace.join("synthetic-notes.txt");
    std::fs::write(&file, b"original fixture line\n").unwrap();
    let (observed, waiting) = mpsc::channel();
    let (release, permit) = mpsc::channel();
    *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
        operation: "turn.event.record",
        kind: Some("project_file_write"),
        disconnect: false,
        arrived: observed,
        release: permit,
    });
    proceed.send(()).unwrap();

    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    let (ack_preceded_write, model) = loop {
        if let Ok(command) = waiting.try_recv() {
            assert!(command.is_some());
            assert_eq!(std::fs::read(&file).unwrap(), b"original fixture line\n");
            release.send(()).unwrap();
            break (true, result.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap());
        }
        match result.recv_timeout(Duration::from_millis(20)) {
            Ok(model) => break (false, model),
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(error) => panic!("waiting for file publication gate or tool result: {error}"),
        }
    };
    wait_for_resident_attempt(&client, attempt_id, &mut resident, &log);
    provider.join().unwrap();
    assert_eq!(
        std::fs::read(&file).unwrap(),
        b"updated fixture line\n",
        "{model}"
    );
    let events = read_all_task_events(&client, task_id).unwrap();
    let turn = read_turn_record(&client, 1, conversation, turn_id).unwrap();
    let block = &turn["projection"]["fileChanges"];
    assert!(
        ack_preceded_write,
        "Managed write reached disk before the exact reconciliation ACK. File changes: {block}"
    );
    let prepared = events
        .iter()
        .find_map(|entry| {
            let effect = &entry["event"]["executionEffect"];
            (effect["state"] == "entered"
                && effect["reconciliation"]["kind"] == "project_file_write")
                .then_some(&effect["reconciliation"])
        })
        .expect("durable prepared file reconciliation");
    assert_eq!(prepared["taskId"], task_id);
    assert_eq!(prepared["path"], "synthetic-notes.txt");
    assert_eq!(prepared["basePath"], workspace.to_str().unwrap());
    assert_eq!(prepared["postBytes"], b"updated fixture line\n".len());
    assert_eq!(
        prepared["postDigest"],
        tofu_project::undo_intents_core::blake2b_256_hex(b"updated fixture line\n")
    );
    assert_eq!(block["taskId"], task_id, "{turn}");
    assert_eq!(block["count"], 1, "{block}");
    let file = &block["files"][0];
    assert_eq!(file["path"], "synthetic-notes.txt", "{block}");
    assert_eq!(file["rootPath"], workspace.to_str().unwrap(), "{block}");
    assert_eq!(file["changeId"], prepared["changeId"], "{block}");
}

fn relay_native_authority(address: SocketAddr) -> FakeAuthority {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let pause = Arc::new(Mutex::new(None));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stopping = Arc::new(AtomicBool::new(false));
    let accept = {
        let pause = pause.clone();
        let seen = seen.clone();
        let stopping = stopping.clone();
        thread::spawn(move || {
            for socket in listener.incoming() {
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                let Ok(socket) = socket else { break };
                let pause = pause.clone();
                let seen = seen.clone();
                thread::spawn(move || {
                    let mut upstream = TcpStream::connect(address).unwrap();
                    let mut upstream_read = upstream.try_clone().unwrap();
                    let mut downstream = socket.try_clone().unwrap();
                    let replies = thread::spawn(move || {
                        let _ = std::io::copy(&mut upstream_read, &mut downstream);
                        let _ = downstream.shutdown(Shutdown::Both);
                    });
                    let mut reader = BufReader::new(socket);
                    while let Ok(message) = read_frame(&mut reader) {
                        if let Message::Request(request) = &message {
                            let payload: Value = serde_json::from_slice(&request.payload).unwrap();
                            seen.lock()
                                .unwrap()
                                .push((request.operation.clone(), payload.clone()));
                            if pause_before_command(
                                &pause,
                                &request.operation,
                                &payload,
                                request.command_id.clone(),
                            ) {
                                break;
                            }
                        }
                        if write_frame(&mut upstream, &message).is_err() {
                            break;
                        }
                    }
                    let _ = upstream.shutdown(Shutdown::Both);
                    replies.join().unwrap();
                });
            }
        })
    };
    FakeAuthority {
        port,
        seen,
        pause,
        listener: Some((stopping, accept)),
    }
}
