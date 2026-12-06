//! Live managed edit receipt through HTTP, a resident, and the selected authority.
use super::checkpoint_continue::wait_for_resident_attempt;
use super::knowledge_batch_upload::json_response;
use super::plan_execution::start_plan_resident;
use super::swarm_dispatch::{connect_authority, read_request, send};
use super::*;
use tofu_core_rs::engine::storage_v2::{read_attempt, read_turn_record};

#[test]
fn sqlite_managed_edit_has_durable_file_history() {
    verify(true);
}

#[test]
#[ignore = "requires the standalone TofuDB authority"]
fn tofudb_managed_edit_has_durable_file_history() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("managed-file-edit-history");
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
            "path":"synthetic-notes.txt","anchor":"original fixture line","content":"updated fixture line"
        });
        send(
            &mut wire,
            json!({"tool_calls":[{"index":0,"id":"synthetic-file-edit","type":"function",
                "function":{"name":"edit_file","arguments":args.to_string()}}]}),
            "tool_calls",
        );
        let (wire, _) = listener.accept().unwrap();
        wire.set_read_timeout(Some(FIXTURE_STARTUP_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(wire);
        let result = read_request(&mut wire);
        send(
            &mut wire,
            json!({"content":"Edited the synthetic note."}),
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
    proceed.send(()).unwrap();

    wait_for_resident_attempt(&client, attempt_id, &mut resident, &log);
    let model = result.recv_timeout(FIXTURE_STARTUP_TIMEOUT).unwrap();
    provider.join().unwrap();
    assert_eq!(
        std::fs::read(&file).unwrap(),
        b"updated fixture line\n",
        "{model}"
    );
    let turn = read_turn_record(&client, 1, conversation, turn_id).unwrap();
    let block = &turn["projection"]["fileChanges"];
    assert_eq!(block["taskId"], task_id, "{turn}");
    assert_eq!(block["count"], 1, "{block}");
    let file = &block["files"][0];
    assert_eq!(file["path"], "synthetic-notes.txt", "{block}");
    assert_eq!(file["rootPath"], workspace.to_str().unwrap(), "{block}");
    assert!(
        file["changeId"].as_str().is_some_and(|id| !id.is_empty()),
        "{block}"
    );
}
