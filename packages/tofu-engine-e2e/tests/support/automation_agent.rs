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
    const ARTIFACT: &str = "verified-automation-artifact";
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
        "scopes":["chat","conversations","automations:read","automations:manage","automations:execute","conversation.execute","skills:install"],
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
    let (artifact_ready, allow_reply) = mpsc::channel();
    let allow_reply = Mutex::new(allow_reply);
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
        if observed.fetch_add(1, Ordering::SeqCst) == 0 {
            allow_reply
                .lock()
                .unwrap()
                .recv_timeout(WATCHDOG)
                .expect("artifact lineage fixture");
        }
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
    let verification_steps = |producer: Value| {
        json!([
            {"id":"agent","action":"agent.run","after":[],"arguments":producer},
            {"id":"verify","action":"result.verify","after":["agent"],"arguments":{
                "resultRef":{"$source":{"from":"steps/agent","pointer":"/resultRef"}},
                "checks":[{"id":ARTIFACT,"kind":"artifact"}],
            }},
        ])
    };
    let (runs, trigger, id) = publish(
        "native-agent-new",
        verification_steps(json!({"objective":OBJECTIVE,"conversationPolicy":"new"})),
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
    let producing = wait_until("owned automation producer", || {
        let current = app.request("GET", &runs, TOKEN, None, 200);
        let run = current["data"]["items"]
            .as_array()?
            .iter()
            .find(|run| run["id"] == id)?;
        let output = &run["steps"]["agent"]["output"];
        (output["taskId"].is_string() && output["conversationId"].is_string())
            .then(|| output.clone())
    });
    let fixture = json!({
        "user_id":OWNER_ID,"artifact_id":ARTIFACT,"conv_id":producing["conversationId"],
        "task_id":producing["taskId"],"source":"automation_fixture","format":"markdown",
        "title":"Automation artifact","content":"Verified artifact body","created_at":now_unix_ms(),
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(&sidecar.backend, "artifact.create", ARTIFACT, fixture);
    } else {
        client
            .command("artifact.create", fixture.as_object(), Some(ARTIFACT), None)
            .unwrap();
    }
    let artifact = client
        .query(
            "artifact.get",
            json!({"user_id":OWNER_ID,"artifact_id":ARTIFACT}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(artifact["id"], ARTIFACT);
    artifact_ready.send(()).unwrap();
    let finished = wait_for_run(&runs, &id);
    assert_eq!(
        finished["steps"]["verify"]["output"]["passed"], true,
        "{finished}"
    );
    assert!(
        finished["steps"]["verify"]["output"]["checks"][0]["evidenceRef"]
            .as_str()
            .is_some_and(|id| id.starts_with("artifact:"))
    );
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

    let definition_id = "native-automation-static-graph";
    let graph = json!({
        "schema":"tofu.orchestration/v1","name":"Owned automation control flow",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"step","type":"control","kind":"barrier"},
            {"id":"stop","type":"control","kind":"stop"},
        ],
        "edges":[{"from":"start","to":"step"},{"from":"step","to":"stop"}],
    });
    let definition = json!({
        "orchestration_id":definition_id,"user_id":OWNER_ID,"tenant_id":"",
        "now_ms":now_unix_ms(),"definition":graph,
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "orchestration.definition.create",
            "automation-flow-graph",
            definition,
        );
    } else {
        client
            .command(
                "orchestration.definition.create",
                definition.as_object(),
                Some("automation-flow-graph"),
                None,
            )
            .unwrap();
    }
    let flow_steps = |definition_id| {
        json!([
            {"id":"flow","action":"flow.run","after":[],
             "arguments":{"definitionId":definition_id,"inputs":{"message":"Bound flow input"}}},
            {"id":"optional","action":"skills.activate","after":["flow"],
             "when":{"source":{"from":"steps/flow","pointer":"/status"},"operator":"eq","value":"failed"},
             "arguments":{"snapshotId":"unused-staged-snapshot"}},
        ])
    };
    let (flow_runs, flow_trigger, flow_id) =
        publish("native-automation-flow", flow_steps(definition_id), 1);
    let flow = wait_for_run(&flow_runs, &flow_id);
    assert_eq!(
        flow["status"],
        "succeeded",
        "sqlite={sqlite} {flow}\n{}",
        fs::read_to_string(&engine_log).unwrap_or_default()
    );
    assert_eq!(flow["steps"]["optional"]["status"], "skipped");
    let output = &flow["steps"]["flow"]["output"];
    let run_id = output["runId"].as_str().unwrap();
    let conversation_id = output["conversationId"].as_str().unwrap();
    let stored = client
        .query(
            "orchestration.run.get",
            json!({"user_id":OWNER_ID,"tenant_id":"","run_id":run_id}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(stored["status"], "done");
    assert_eq!(stored["input"], r#"{"message":"Bound flow input"}"#);
    assert_eq!(stored["final"], stored["input"]);
    let version = format!(
        "{:x}",
        sha2::Sha256::digest(stored["final"].as_str().unwrap())
    );
    assert_eq!(
        output["resultRef"],
        format!("orchestration:{run_id}:{version}")
    );
    assert_eq!(
        app.request(
            "GET",
            &format!("/api/v4/conversations/{conversation_id}"),
            TOKEN,
            None,
            200
        )["data"]["id"],
        conversation_id
    );
    let sync_path = format!("/api/v4/conversations/{conversation_id}/sync");
    let snapshot = app.request("GET", &sync_path, TOKEN, None, 200);
    let turns = snapshot["turns"]
        .as_array()
        .expect("visible flow result Turns");
    assert_eq!(turns.len(), 1, "{snapshot}");
    assert_eq!(turns[0]["turnId"], format!("{run_id}:result"));
    assert_eq!(turns[0]["runId"], run_id);
    assert_eq!(turns[0]["status"], "completed");
    assert_eq!(turns[0]["projection"]["content"], stored["final"]);
    assert_eq!(
        app.request("POST", &flow_runs, TOKEN, Some(flow_trigger), 200)["data"]["id"],
        flow_id
    );
    assert_eq!(
        wait_for_run(&flow_runs, &flow_id)["steps"]["flow"]["output"],
        *output
    );
    assert_eq!(
        app.request("GET", &sync_path, TOKEN, None, 200)["turns"],
        snapshot["turns"]
    );

    let fabricated = json!({
        "user_id":OWNER_ID,"tenant_id":"","run_id":"automation-flow-fabricated",
        "orch_id":definition_id,"name":"Owned automation control flow","input":"fake",
        "created_by":"automation-flow-fabricated","completed_control_flow":{},
    });
    let refusal = client
        .command(
            "orchestration.run.create",
            fabricated.as_object(),
            Some("unbound-flow"),
            None,
        )
        .unwrap_err();
    assert_eq!(refusal.code, "database_conflict");
    let (missing_runs, _, missing_id) = publish(
        "native-automation-flow-missing",
        flow_steps("missing-graph"),
        1,
    );
    let missing = wait_for_run(&missing_runs, &missing_id);
    assert_eq!(
        missing["steps"]["flow"]["error"]["code"], "flow_definition_unavailable",
        "{missing}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 6);

    let (wrong_runs, _, wrong_id) = publish(
        "native-agent-wrong-artifact",
        verification_steps(
            json!({"objective":OBJECTIVE,"conversationPolicy":"reuse","conversationId":conversation}),
        ),
        512,
    );
    let wrong = wait_for_run(&wrong_runs, &wrong_id);
    assert_eq!(wrong["steps"]["agent"]["status"], "succeeded", "{wrong}");
    assert_eq!(
        wrong["steps"]["verify"]["error"]["code"], "verification_failed",
        "{wrong}"
    );
    assert_eq!(
        wrong["steps"]["verify"]["output"]["checks"][0]["passed"],
        false
    );
    assert!(
        wrong["steps"]["verify"]["output"]["checks"][0]["evidenceRef"]
            .as_str()
            .is_some_and(|reference| reference.starts_with("artifact-check:"))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 7);
}
