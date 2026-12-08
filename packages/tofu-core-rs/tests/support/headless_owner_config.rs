//! Headless workers use the same configured owner keys as the API front door.

use super::*;
use std::sync::atomic::AtomicU64;

#[test]
fn public_headless_task_uses_owner_data_config_after_cold_start() {
    const TOKEN: &str = "tofu_live_headless_owner_config_test";
    const PROMPT: &str = "Write a short Markdown handoff.";
    const DELIVERABLE: &str = "# Handoff\n- Tests passed";
    let root = unique_test_dir("headless-owner-config");
    let storage = root.join("storage.json");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    db.write_storage_config(&storage);
    let client = db.client();
    client
        .command(
            "credential.create",
            json!({
                "owner_user_id":OWNER_ID, "tenant_id":"", "credential_id":"headless-owner-config",
                "name":"Headless owner", "prefix":"tofu_live_", "scopes":["tasks","agents:run"],
                "secret_hash":format!("{:x}", sha2::Sha256::digest(TOKEN)),
                "rate_limit_rpm":0, "rate_limit_tpd":0, "created_at":now_unix_ms() as f64 / 1000.0,
            })
            .as_object(),
            Some("headless-owner-config"),
            None,
        )
        .unwrap();

    let calls = Arc::new(AtomicU64::new(0));
    let observed_calls = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json_with_target(&mut socket, Some("/v1/chat/completions"));
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert_eq!(
            request["messages"].as_array().unwrap().last().unwrap()["content"],
            PROMPT
        );
        observed_calls.fetch_add(1, Ordering::SeqCst);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        let usage = json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":4,"total_tokens":11}});
        let response = sse_text(DELIVERABLE)
            + &sse_finish("stop")
            + &format!("data: {usage}\n\n")
            + "data: [DONE]\n\n";
        sse_chunk(&mut socket, &response).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let data = root.join("data");
    let config = data.join("config");
    fs::create_dir_all(&config).unwrap();
    seed_orchestration_role_model_route(&client, &config, &provider.base_url());

    let app = ComposedHttp::start(&root, &storage);
    let response = app.request(
        "POST",
        "/api/v4/agent/run",
        TOKEN,
        Some(json!({
            "async":true, "model":{"creator_id":"openai", "model_id":"gpt-4.1"},
            "messages":[{"role":"user","content":PROMPT}],
            "tools":[{"type":"function", "function":{
                "name":"custom__record_handoff", "description":"Record the acknowledged handoff.",
                "parameters":{"type":"object","properties":{}},
            }, "execution":{"mode":"client"}}],
        })),
        202,
    );
    let task_id = response["data"]["task_id"].as_str().unwrap();
    let checkpoint = wait_until("headless task settlement", || {
        let row = client
            .query(
                "task_results.replay_get",
                json!({"key":task_id, "user_id":OWNER_ID, "include_terminal_payload":true})
                    .as_object(),
                None,
                None,
            )
            .ok()?;
        matches!(row["status"].as_str(), Some("done" | "error" | "aborted")).then_some(row)
    });
    assert_eq!(checkpoint["status"], "done");
    assert_eq!(checkpoint["content"], DELIVERABLE);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(app);
    {
        let reopened = ComposedHttp::start(&root, &storage);
        let proof = reopened.request(
            "GET",
            &format!("/api/v4/tasks/{task_id}/proof"),
            TOKEN,
            None,
            200,
        );
        let bundle = &proof["data"]["proof"];
        let expected = format!(
            "sha256:{:x}",
            sha2::Sha256::digest(
                serde_json::to_vec(&json!({"content":DELIVERABLE,"thinking":""})).unwrap()
            )
        );
        assert_eq!(bundle["subject"]["identity"]["taskId"], task_id);
        assert_eq!(bundle["subject"]["contentDigest"], expected);
    }
    drop(client);
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_headless_client_tool_round_trip_tofudb() {
    public_headless_client_tool_round_trip(false);
}

#[test]
fn public_headless_client_tool_round_trip_sqlite() {
    public_headless_client_tool_round_trip(true);
}

fn public_headless_client_tool_round_trip(sqlite: bool) {
    const TOKEN: &str = "tofu_live_headless_callback_owner";
    const TENANT_TOKEN: &str = "tofu_live_headless_callback_foreign_tenant";
    const CALLBACK: &str = "The owner confirmed the handoff.";
    const OUTPUT: &str = "The acknowledged handoff is complete.";
    let root = unique_test_dir("headless-client-tool-http");
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let credential = json!({
        "owner_user_id": OWNER_ID, "tenant_id": "", "credential_id": "headless-callback-owner",
        "name": "Headless callback owner", "prefix": "tofu_live_",
        "scopes": ["tasks", "agents:run"], "rate_limit_rpm": 0, "rate_limit_tpd": 0,
        "created_at": now_unix_ms() as f64 / 1000.0,
        "secret_hash": format!("{:x}", sha2::Sha256::digest(TOKEN)),
    });
    if let Some(sidecar) = &sidecar {
        let mut other_tenant = credential.clone();
        other_tenant["credential_id"] = json!("headless-callback-foreign-tenant");
        other_tenant["tenant_id"] = json!("another-tenant");
        other_tenant["secret_hash"] = json!(format!("{:x}", sha2::Sha256::digest(TENANT_TOKEN)));
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "headless-callback-owner",
            credential,
        );
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "headless-callback-foreign-tenant",
            other_tenant,
        );
    } else {
        client
            .command(
                "credential.create",
                credential.as_object(),
                Some("headless-callback-owner"),
                None,
            )
            .unwrap();
    }
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert_eq!(
            request["tools"][0]["function"]["name"],
            "custom__record_handoff"
        );
        assert!(request["tools"][0]["execution"].is_null());
        observed.fetch_add(1, Ordering::SeqCst);
        let result = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool");
        let frames = if let Some(result) = result {
            assert_eq!(result["tool_call_id"], "handoff-tool");
            assert_eq!(result["content"], CALLBACK);
            sse_text(OUTPUT) + &sse_finish("stop")
        } else {
            sse_tool_call(
                "handoff-tool",
                "custom__record_handoff",
                r#"{"ticket":"fixture-1"}"#,
            ) + &sse_finish("tool_calls")
        };
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &(frames + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let mut catalog = fixture_model_routing(&provider.base_url(), "");
    catalog["credentials"][0]["kind"] = json!("local_identity");
    catalog["offerings"][0]["actual_pricing"] = json!({
        "currency": "USD", "unit": "per_million_tokens",
        "input": 0, "output": 0, "cache_read": 0, "cache_write": 0,
    });
    let routing = json!({
        "owner_user_id": OWNER_ID, "tenant_id": "", "expected_revision": 0,
        "document": catalog.clone(), "updated_at": 11.0,
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "model_routing.commit",
            "headless-callback-catalog",
            routing,
        );
    } else {
        client
            .command(
                "model_routing.commit",
                routing.as_object(),
                Some("headless-callback-catalog"),
                None,
            )
            .unwrap();
    }
    let app = ComposedHttp::start(&root, &storage);
    let run_request = json!({
        "async": true, "model": {"creator_id": "openai", "model_id": "gpt-4.1"},
        "messages": [{"role": "user", "content": "Record the handoff and report the result."}],
        "tools": [{
            "type": "function", "function": {
                "name": "custom__record_handoff", "description": "Record a handoff.",
                "parameters": {
                    "type": "object", "required": ["ticket"], "properties": {"ticket": {"type": "string"}},
                },
            },
            "execution": {"mode": "client"},
        }],
    });
    if sqlite {
        app.request(
            "POST",
            "/api/v4/agent/run",
            TENANT_TOKEN,
            Some(run_request.clone()),
            422,
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    let response = app.request(
        "POST",
        "/api/v4/agent/run",
        TOKEN,
        Some(run_request.clone()),
        202,
    );
    let task_id = response["data"]["task_id"].as_str().unwrap();
    let events = format!("/api/v4/tasks/{task_id}/events");
    let call = wait_until("owned headless client tool request", || {
        app.request("GET", &events, TOKEN, None, 200)["data"]["events"]
            .as_array()?
            .iter()
            .find(|event| event["type"] == "custom_tool_call")
            .cloned()
    });
    assert_eq!(call["toolCallId"], "handoff-tool");
    assert_eq!(call["arguments"], json!({"ticket": "fixture-1"}));
    let result = json!({"call_id": call["callId"], "content": CALLBACK, "is_error": false});
    app.request(
        "POST",
        "/api/v4/tasks/agent_000000000000000000000000/tool_result",
        TOKEN,
        Some(result.clone()),
        404,
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let callback = format!("/api/v4/tasks/{task_id}/tool_result");
    if sqlite {
        app.request("GET", &events, TENANT_TOKEN, None, 404);
        app.request(
            "GET",
            &format!("/api/v4/tasks/{task_id}/proof"),
            TENANT_TOKEN,
            None,
            404,
        );
        app.request("POST", &callback, TENANT_TOKEN, Some(result.clone()), 404);
        let batch = |owner, tenant| {
            json!({
                (tofu_contracts::headless_client_sqlite::EVENT_BATCH_SCOPE): true,
                "tenant_id": tenant, "user_id": OWNER_ID,
                "events": [{"task_id":task_id,"user_id":owner,"sequence":999,"event":{
                    "taskId":task_id,"seq":999,"type":"custom_tool_call",
                }}],
            })
        };
        for (owner, tenant, expected) in [
            (OWNER_ID, "another-tenant", "database_forbidden"),
            (OWNER_ID + 1, "", "database_forbidden"),
            (OWNER_ID, "", "database_conflict"),
        ] {
            let payload = batch(owner, tenant);
            let command = format!("headless-callback-invalid-batch:{owner}:{tenant}");
            assert_eq!(
                client
                    .command(
                        "event.append_batch",
                        payload.as_object(),
                        Some(&command),
                        None
                    )
                    .unwrap_err()
                    .code,
                expected
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
    let accepted = app.request("POST", &callback, TOKEN, Some(result.clone()), 200);
    assert_eq!(accepted["data"]["callId"], call["callId"]);
    assert_eq!(accepted["data"]["resolved"], true);
    app.request("POST", &callback, TOKEN, Some(result.clone()), 404);

    let live = wait_until("headless client tool terminal", || {
        let result = app.request("GET", &events, TOKEN, None, 200)["data"]["events"].clone();
        (result.as_array()?.last()?["type"] == "done").then_some(result)
    });
    assert_eq!(live.as_array().unwrap().last().unwrap()["content"], OUTPUT);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    drop(app);

    let reopened = ComposedHttp::start(&root, &storage);
    assert_eq!(
        reopened.request("GET", &events, TOKEN, None, 200)["data"]["events"],
        live
    );
    let cursor = call["seq"].as_u64().unwrap() + 1;
    let expected: Vec<_> = live
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["seq"].as_u64().is_some_and(|seq| seq >= cursor))
        .cloned()
        .collect();
    let resumed = reopened.request(
        "GET",
        &format!("{events}?cursor={cursor}"),
        TOKEN,
        None,
        200,
    );
    assert_eq!(resumed["data"]["events"], json!(expected));
    let task = reopened.request("GET", &format!("/api/v4/tasks/{task_id}"), TOKEN, None, 200);
    assert_eq!(task["data"]["status"], "done");
    reopened.request("POST", &callback, TOKEN, Some(result), 404);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    if let Some(sidecar) = &sidecar {
        catalog["revision"] = json!(2);
        catalog["offerings"][0]["actual_pricing"]["input"] = json!(1);
        sqlite_fixture_command(
            &sidecar.backend,
            "model_routing.commit",
            "headless-callback-paid-catalog",
            json!({
                "owner_user_id": OWNER_ID, "tenant_id": "", "expected_revision": 1,
                "document": catalog, "updated_at": 12.0,
            }),
        );
        reopened.request("POST", "/api/v4/agent/run", TOKEN, Some(run_request), 503);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    drop(reopened);
    drop(client);
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}
