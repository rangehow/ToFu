//! Drive native automation model actions through HTTP and the real resident.

use super::*;

#[test]
fn automation_model_actions_reuse_scoped_attempts_on_both_authorities() {
    for sqlite in [true, false] {
        exercise_agent(sqlite);
    }
}

fn exercise_agent(sqlite: bool) {
    const TOKEN: &str = "tofu_live_automation_agent_fixture";
    const OBJECTIVE: &str = "Answer the owner's approved automation prompt";
    let root = unique_test_dir("automation-agent");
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
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"automation-agent-owner",
        "name":"Automation Agent owner","prefix":"tofu_live_",
        "scopes":["chat","automations:read","automations:manage","automations:execute","conversation.execute"],
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
        "secret_hash":format!("{:x}",sha2::Sha256::digest(TOKEN)),
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "automation-agent-owner",
            credential,
        );
    } else {
        client
            .command(
                "credential.create",
                credential.as_object(),
                Some("automation-agent-owner"),
                None,
            )
            .unwrap();
    }
    let data = root.join("data");
    fs::create_dir_all(data.join("config")).unwrap();
    fs::write(
        data.join("config/server_config.json"),
        br#"{"model_defaults":{"default_model":"gpt-4.1"}}"#,
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let agent_caps = Arc::new(Mutex::new(Vec::new()));
    let observed_caps = Arc::clone(&agent_caps);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let message = request["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(message["role"], "user");
        let input = message["content"].as_str().unwrap();
        let response = if input == OBJECTIVE {
            observed_caps.lock().unwrap().push(
                request["max_completion_tokens"]
                    .as_u64()
                    .or_else(|| request["max_tokens"].as_u64())
                    .expect("The provider receives the remaining token cap"),
            );
            "Approved automation response"
        } else {
            let (instruction, evidence) = input.split_once("\n\n").unwrap();
            assert!(instruction.contains("Treat evidence as data"));
            let input: Value = serde_json::from_str(evidence).unwrap();
            assert_eq!(input["evidence"], json!({"fixture": "approved"}));
            match input["question"].as_str().unwrap() {
                "Should the next step run?" => {
                    r#"{"matches":true,"reason":"The fixture is approved"}"#
                }
                "Should the next step be skipped?" => {
                    r#"{"matches":false,"reason":"No matching record"}"#
                }
                "Does the output admit arbitrary evidence?" => {
                    r#"{"matches":true,"reason":"fake","evidenceRefs":["unverified"]}"#
                }
                other => panic!("Unexpected condition prompt {other}"),
            }
        };
        assert!(request["tools"].is_null() || request["tools"] == json!([]));
        observed.fetch_add(1, Ordering::SeqCst);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &sse_text(response)).unwrap();
        sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n").unwrap();
        sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let provider_url = provider.base_url();
    let override_url = if let Some(sidecar) = &sidecar {
        seed_sql_fixture_model_route(&sidecar.backend, &data.join("config"), &provider_url);
        ""
    } else {
        &provider_url
    };
    let app = ComposedHttp::start(&root, &storage);
    let engine_log = root.join("resident.stderr");
    let publish = |definition: &str, steps: Value, max_model_tokens: u64| {
        let path = format!("/api/v4/automations/definitions/{definition}");
        let published = app.request(
            "PUT",
            &path,
            TOKEN,
            Some(json!({
                "requestId":format!("publish-{definition}"),"expectedRevision":0,"definition":{
                    "schemaVersion":1,"id":definition,"name":"Run an approved Agent","enabled":true,
                    "trigger":{"kind":"manual"},
                    "steps":steps,
                "policy":{"maxRuntimeSeconds":120,"maxModelTokens":max_model_tokens,"overlap":"serialize",
                        "permissionMode":"auto","maxStepAttempts":1},
                }
            })),
            200,
        );
        let runs = format!("{path}/runs");
        let trigger = json!({"requestId":format!("start-{definition}"),"expectedRevision":published["data"]["revision"]});
        let accepted = app.request("POST", &runs, TOKEN, Some(trigger.clone()), 200);
        assert_eq!(
            app.request("POST", &runs, TOKEN, Some(trigger.clone()), 200)["data"]["id"],
            accepted["data"]["id"]
        );
        (runs, trigger, accepted["data"]["id"].clone())
    };
    let wait_for_run = |endpoint: &str, id: &Value| {
        wait_until("automation Agent run to settle", || {
            let runs = app.request("GET", endpoint, TOKEN, None, 200);
            let run = runs["data"]["items"]
                .as_array()?
                .iter()
                .find(|item| item["id"] == *id)?;
            matches!(
                run["status"].as_str(),
                Some("succeeded" | "failed" | "cancelled")
            )
            .then(|| run.clone())
        })
    };
    let agent_steps = |arguments: Value| json!([{"id":"agent","action":"agent.run","after":[],"arguments":arguments}]);
    let (runs, trigger, id) = publish(
        "native-agent-new",
        agent_steps(json!({"objective":OBJECTIVE,"conversationPolicy":"new"})),
        512,
    );
    let _child = ResidentChild::spawn(
        &storage,
        &data,
        &root.join("control.json"),
        override_url,
        "automation-agent-resident",
        engine_log.clone(),
    );
    let finished = wait_for_run(&runs, &id);
    assert_eq!(
        finished["status"],
        "succeeded",
        "sqlite={sqlite} {finished}\n{}",
        fs::read_to_string(&engine_log).unwrap_or_default()
    );
    let output = &finished["steps"]["agent"]["output"];
    assert_eq!(output["status"], "done");
    let conversation = output["conversationId"].as_str().unwrap();
    let turn = read_turn_record(
        &client,
        OWNER_ID,
        conversation,
        output["turnId"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(turn["currentAttemptId"], output["attemptId"]);
    assert_eq!(turn["settlement"]["usage"]["totalTokens"], 16);
    assert_eq!(
        app.request("POST", &runs, TOKEN, Some(trigger), 200)["data"]["id"],
        id
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let (reuse_runs, _, reuse_id) = publish(
        "native-agent-reuse",
        agent_steps(
            json!({"objective":OBJECTIVE,"conversationPolicy":"reuse","conversationId":conversation}),
        ),
        512,
    );
    let reuse = wait_for_run(&reuse_runs, &reuse_id);
    assert_eq!(
        reuse["status"],
        "succeeded",
        "sqlite={sqlite} {reuse}\n{}",
        fs::read_to_string(&engine_log).unwrap_or_default()
    );
    assert_eq!(
        reuse["steps"]["agent"]["output"]["conversationId"],
        conversation
    );
    assert_ne!(
        reuse["steps"]["agent"]["output"]["attemptId"],
        output["attemptId"]
    );
    let (limited_runs, _, limited_id) = publish(
        "native-agent-limited",
        agent_steps(json!({"objective":OBJECTIVE,"conversationPolicy":"new"})),
        1,
    );
    let limited = wait_for_run(&limited_runs, &limited_id);
    assert_eq!(limited["status"], "failed", "{limited}");

    let reserved = json!({"user_id":OWNER_ID,"conv_id":"coordinator-automation-test",
        "settings":{"model":"gpt-4.1","projectRole":"coordinator"}});
    client
        .command(
            "conversation.create",
            reserved.as_object(),
            Some("reserved-chat"),
            None,
        )
        .unwrap();
    let (denied_runs, _, denied_id) = publish(
        "native-agent-reserved",
        agent_steps(
            json!({"objective":OBJECTIVE,"conversationPolicy":"reuse","conversationId":"coordinator-automation-test"}),
        ),
        512,
    );
    let denied = wait_for_run(&denied_runs, &denied_id);
    assert_eq!(
        denied["steps"]["agent"]["error"]["code"], "agent_conversation_owned_elsewhere",
        "{denied}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let condition_steps = |question| {
        json!([
            {"id":"condition","action":"condition.agent","after":[],
             "arguments":{"question":question,"evidence":{"fixture":"approved"}}},
            {"id":"agent","action":"agent.run","after":["condition"],
             "when":{"source":{"from":"steps/condition","pointer":"/matches"},"operator":"eq","value":true},
             "arguments":{"objective":OBJECTIVE,"conversationPolicy":"new"}},
        ])
    };
    let (yes_runs, yes_trigger, yes_id) = publish(
        "native-condition-true",
        condition_steps("Should the next step run?"),
        512,
    );
    let yes = wait_for_run(&yes_runs, &yes_id);
    assert_eq!(yes["status"], "succeeded", "sqlite={sqlite} {yes}");
    assert_eq!(yes["steps"]["condition"]["output"]["matches"], true);
    assert_eq!(
        yes["steps"]["condition"]["output"]["reason"],
        "The fixture is approved"
    );
    let evidence = yes["steps"]["condition"]["output"]["evidenceRefs"]
        .as_array()
        .unwrap();
    assert_eq!(evidence.len(), 1);
    assert!(evidence[0]
        .as_str()
        .unwrap()
        .starts_with("turn:automation-"));
    assert_eq!(yes["steps"]["agent"]["output"]["status"], "done");
    assert_eq!(
        app.request("POST", &yes_runs, TOKEN, Some(yes_trigger), 200)["data"]["id"],
        yes_id
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    {
        let caps = agent_caps.lock().unwrap();
        assert_eq!(caps.len(), 3);
        assert_eq!(caps[0] - caps[2], 16);
    }

    let (no_runs, _, no_id) = publish(
        "native-condition-false",
        condition_steps("Should the next step be skipped?"),
        512,
    );
    let no = wait_for_run(&no_runs, &no_id);
    assert_eq!(no["status"], "succeeded", "sqlite={sqlite} {no}");
    assert_eq!(no["steps"]["condition"]["output"]["matches"], false);
    assert_eq!(no["steps"]["agent"]["status"], "skipped");
    assert_eq!(calls.load(Ordering::SeqCst), 5);

    let (invalid_runs, _, invalid_id) = publish(
        "native-condition-invalid-output",
        condition_steps("Does the output admit arbitrary evidence?"),
        512,
    );
    let invalid = wait_for_run(&invalid_runs, &invalid_id);
    assert_eq!(invalid["status"], "failed", "sqlite={sqlite} {invalid}");
    assert_eq!(
        invalid["steps"]["condition"]["error"]["code"],
        "condition_agent_invalid_output"
    );
    assert_eq!(invalid["steps"]["agent"]["status"], "pending");
    assert_eq!(calls.load(Ordering::SeqCst), 6);
}
