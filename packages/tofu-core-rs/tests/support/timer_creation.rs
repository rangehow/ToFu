//! Real resident Agent tool creation followed by the public timer check.

use super::*;

#[test]
fn tofudb_literal_timer_create_and_check() {
    create_and_check(false);
}

#[test]
fn sqlite_literal_timer_create_and_check() {
    create_and_check(true);
}

fn create_and_check(sqlite: bool) {
    let root = unique_test_dir("timer-create-check");
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let token = "tofu_live_native_literal_timer_create_owner";
    let credential = json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"timer-create-owner",
        "name":"Timer create fixture","prefix":"tofu_live_","scopes":["admin"],
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
        "secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
    });
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        let client = db.client();
        client
            .command(
                "credential.create",
                credential.as_object(),
                Some("timer-create-owner"),
                None,
            )
            .unwrap();
        client
    } else {
        let sidecar = sidecar.as_ref().unwrap();
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "timer-create-owner",
            credential,
        );
        sidecar.client(&storage)
    };

    let calls = Arc::new(Mutex::new(Vec::new()));
    let reported = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let body = read_http_post_json(&mut socket);
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let content = last["content"].to_string();
        let output =
            if last["role"] == "tool" || content.contains("Resume the literal timer fixture") {
                sse_text("Timer fixture finished.") + &sse_finish("stop")
            } else {
                let phase = if content.contains("disabled literal timer") {
                    "disabled"
                } else if content.contains("unsupported literal timer") {
                    "unsupported"
                } else {
                    "valid"
                };
                let advertised = body["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|tool| tool["function"]["name"] == "timer_create");
                reported.lock().unwrap().push((phase, advertised));
                let code = if phase == "unsupported" {
                    "true;false"
                } else {
                    "true"
                };
                sse_tool_call("make-literal-timer", "timer_create", &json!({
                "condition_command":code,"continuation_message":"Resume the literal timer fixture",
            }).to_string()) + &sse_finish("tool_calls")
            };
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &(output + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
        socket.flush().unwrap();
    });
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &root.join("control.json"),
        &provider.base_url(),
        "worker-create-literal-timer",
        root.join("engine.stderr"),
    );
    let app = ComposedHttp::start(&root, &storage);
    let conv = "owned-literal-creation";
    let read_timers = || {
        client
            .query(
                "timer.list",
                json!({"user_id":OWNER_ID}).as_object(),
                None,
                None,
            )
            .unwrap()
    };
    let mut source = None;
    for (phase, enabled, count) in [
        ("disabled", false, 0),
        ("unsupported", true, 0),
        ("valid", true, 1),
    ] {
        let command = format!("create-literal-{phase}");
        let payload = json!({
            "conversation_id":conv,"user_id":OWNER_ID,"command_id":command,
            "input_projection":{"content":format!("Create a {phase} literal timer")},
            "config":{"model":"gpt-4.1","schedulerEnabled":enabled},
            "dispatch_mode":"conversation_executor","dispatch_worker":true,"now":now_unix_ms(),
            "conversation_defaults":{"allowCreate":true,"title":"Timer fixture","settings":{}},
        });
        let pair = client
            .command(
                "turn.create_pair",
                payload.as_object(),
                Some(&command),
                None,
            )
            .unwrap();
        let attempt = &pair["attempt"];
        let turn_id = attempt["turnId"].as_str().unwrap();
        wait_until("literal timer tool Turn settlement", || {
            let row = read_turn_record(&client, OWNER_ID, conv, turn_id).ok()?;
            (row["status"] == "completed").then_some(row)
        });
        assert_eq!(read_timers().as_array().unwrap().len(), count, "{phase}");
        if phase == "valid" {
            source = Some(attempt.clone());
        }
    }
    let calls = calls.lock().unwrap();
    for (phase, advertised) in [("disabled", false), ("unsupported", true), ("valid", true)] {
        assert!(calls.contains(&(phase, advertised)), "{calls:?}");
    }
    drop(calls);

    let list = read_timers();
    let timer = &list[0];
    let timer_id = timer["id"].as_str().unwrap();
    assert_eq!(timer["conv_id"], conv);
    assert_eq!(timer["condition_kind"], "code");
    assert_eq!(timer["condition_command"], "true");
    assert_eq!(timer["poll_count"], 0);
    let source = source.unwrap();
    assert_eq!(timer["source_task_id"], source["taskId"]);
    let worker = client
        .query(
            "worker_job.get",
            json!({
                "task_id":source["taskId"],"user_id":OWNER_ID,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let late = json!({
        "user_id":OWNER_ID,"literal_creation":{
            "timer_id":"late-timer","conversation_id":conv,
            "turn_id":source["turnId"],"attempt_id":source["attemptId"],
            "worker_claim":{"worker_id":worker["claimOwner"],"fencing_token":worker["fencingToken"]},
            "arguments":{"condition_command":"true","continuation_message":"Late continuation"},
        }
    });
    assert!(client
        .command("timer.create", late.as_object(), Some("late-timer"), None)
        .is_err());

    let response = app.request(
        "POST",
        &format!("/api/v4/timer/{timer_id}/check"),
        token,
        Some(json!({})),
        200,
    );
    assert_eq!(response["data"]["ready"], true);
    assert_eq!(response["data"]["delivery"], "started");
    let continuation = client
        .query(
            "worker_job.get",
            json!({
                "task_id":response["data"]["execution_task_id"],"user_id":OWNER_ID,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(continuation["payload"]["conversationId"], conv);
    let status = app.request(
        "GET",
        &format!("/api/v4/timer/{timer_id}/status"),
        token,
        None,
        200,
    );
    assert_eq!(status["data"]["timer"]["status"], "triggered");
    assert_eq!(status["data"]["poll_log"].as_array().unwrap().len(), 1);
    child.terminate_and_expect_clean_exit();
    drop(app);
    drop(provider);
    drop(db);
    drop(sidecar);
    let _ = fs::remove_dir_all(&root);
}
