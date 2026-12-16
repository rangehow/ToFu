//! Consecutive scheduled agent runs through the real resident and HTTP route.

use super::*;

#[test]
fn sqlite_preserves_both_scheduled_agent_attempts() {
    scheduled_attempts(true);
}

#[test]
fn tofudb_preserves_both_scheduled_agent_attempts() {
    scheduled_attempts(false);
}

fn scheduled_attempts(sqlite: bool) {
    let root = unique_test_dir("scheduled-agent-history");
    let storage = root.join("storage.json");
    let database = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = match (database.as_ref(), sidecar.as_ref()) {
        (Some(database), _) => {
            database.write_storage_config(&storage);
            database.client()
        }
        (_, Some(sidecar)) => sidecar.client(&storage),
        _ => unreachable!("setup selects a storage authority"),
    };
    let seed = |operation, id, payload: Value| {
        if let Some(sidecar) = &sidecar {
            sqlite_fixture_command(&sidecar.backend, operation, id, payload);
        } else {
            client
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap();
        }
    };
    let token = "tofu_live_native_scheduled_agent_history_owner";
    seed(
        "credential.create",
        "schedule-history-owner",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"schedule-history-owner",
            "name":"Scheduled history fixture","prefix":"tofu_live_","scopes":["admin"],
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
            "secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
        }),
    );
    seed(
        "conversation.create",
        "schedule-history-conversation",
        json!({
            "conv_id":"history-conversation","user_id":OWNER_ID,"title":"Scheduled history",
            "settings":{"model":"gpt-4.1"},
        }),
    );
    seed(
        "scheduler.task.create",
        "schedule-history-definition",
        json!({
            "task_id":"repeated-agent","user_id":OWNER_ID,"name":"Repeated agent",
            "task_type":"agent","target_conv_id":"history-conversation",
            "schedule":"0 9 * * *","command":"Record a fixture completion",
            "created_at":"2026-12-05T00:00:00Z","updated_at":"2026-12-05T00:00:00Z",
        }),
    );
    let provider = MockHttpServer::start(move |mut socket| {
        read_http_post_json(&mut socket);
        let response = sse_text("Scheduled run complete.") + &sse_finish("stop");
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &(response + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
        socket.flush().unwrap();
    });
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let control = root.join("control.json");
    let _child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        &provider.base_url(),
        "worker-scheduled-agent-history",
        root.join("engine.stderr"),
    );
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&control));
    let mut executions = Vec::new();
    for _ in 0..2 {
        let response = app.request(
            "POST",
            "/api/v4/scheduler/tasks/repeated-agent/trigger",
            token,
            Some(json!({})),
            200,
        );
        let execution = response["data"]["execution_task_id"].as_str().unwrap();
        wait_until("resident scheduled agent completion", || {
            let task = client
                .query(
                    "scheduler.task.get",
                    json!({"task_id":"repeated-agent","user_id":OWNER_ID}).as_object(),
                    None,
                    None,
                )
                .ok()?;
            (task["last_execution_task_id"] == execution && task["last_execution_status"] == "ok")
                .then_some(())
        });
        executions.push(execution.to_owned());
    }
    let path = "/api/v4/scheduler/tasks/repeated-agent/history";
    let history = app.request("GET", path, token, None, 200);
    let entries = history["data"]["history"].as_array().unwrap();
    assert!(entries.iter().all(|entry| entry["status"] == "ok"));
    let projected = entries
        .iter()
        .map(|entry| entry["execution_task_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(projected, executions);
    let latest = app.request("GET", &format!("{path}?limit=1"), token, None, 200);
    assert_eq!(latest["data"]["history"], json!([entries.last().unwrap()]));
}
