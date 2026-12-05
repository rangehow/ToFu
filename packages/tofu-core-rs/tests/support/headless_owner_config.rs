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
        let request = read_http_post_json(&mut socket);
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
