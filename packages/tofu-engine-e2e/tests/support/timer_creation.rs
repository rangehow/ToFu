//! Real resident Agent tool creation followed by the public timer check.

use super::*;

#[test]
fn tofudb_literal_timer_create_and_check() {
    create_and_check(false, false);
}

#[test]
fn sqlite_literal_timer_create_and_check() {
    create_and_check(true, false);
}

#[cfg(target_os = "linux")]
#[test]
fn tofudb_workspace_file_timer_create_and_check() {
    create_and_check(false, true);
}

#[cfg(target_os = "linux")]
#[test]
fn sqlite_workspace_file_timer_create_and_check() {
    create_and_check(true, true);
}

fn create_and_check(sqlite: bool, workspace_predicate: bool) {
    let root = unique_test_dir("timer-create-check");
    let storage = root.join("storage.json");
    let mut db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let mut sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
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
    let phase = Arc::new(AtomicUsize::new(0));
    let provider_phase = Arc::clone(&phase);
    let provider = MockHttpServer::start(move |mut socket| {
        let body = read_http_post_json(&mut socket);
        let messages = body["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        let phase = provider_phase.load(Ordering::Acquire);
        let timer_call_for_phase = |phase: usize| {
            let code = if phase == 1 && workspace_predicate {
                "test -f ../ready.txt"
            } else if phase == 1 {
                "true;false"
            } else if workspace_predicate {
                "test -f ready.txt"
            } else {
                "true"
            };
            sse_tool_call(
                &format!("make-literal-timer-{phase}"),
                "timer_create",
                &json!({
                    "condition_command":code,"continuation_message":"Resume the literal timer fixture",
                })
                .to_string(),
            ) + &sse_finish("tool_calls")
        };
        let last_tool_name = (last["role"] == "tool").then(|| {
            messages
                .iter()
                .rev()
                .find(|msg| msg["role"] == "assistant")
                .and_then(|msg| msg["tool_calls"].as_array())
                .and_then(|calls| calls.last())
                .and_then(|call| call["function"]["name"].as_str())
                .unwrap_or("")
        });
        let output = if phase == 4
            || (last["role"] == "tool" && last_tool_name != Some("search_tools"))
        {
            sse_text("Timer fixture finished.") + &sse_finish("stop")
        } else if last["role"] == "tool" && last_tool_name == Some("search_tools") {
            let discovered = last["content"]
                .as_str()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|val| val["items"].as_array().cloned())
                .into_iter()
                .flatten()
                .any(|item| item["name"] == "timer_create");
            reported.lock().unwrap().push((phase, discovered));
            timer_call_for_phase(phase)
        } else {
            let has_search_tools = body["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|tool| tool["function"]["name"] == "search_tools");
            let directly_advertised = body["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|tool| tool["function"]["name"] == "timer_create");
            if has_search_tools {
                assert!(
                    !directly_advertised,
                    "timer_create should remain deferred off Round-0 wire when search_tools is active"
                );
                sse_tool_call(
                    &format!("discover-timer-create-{phase}"),
                    "search_tools",
                    &json!({"query": "timer_create"}).to_string(),
                ) + &sse_finish("tool_calls")
            } else {
                reported.lock().unwrap().push((phase, directly_advertised));
                timer_call_for_phase(phase)
            }
        };
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &(output + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
        socket.flush().unwrap();
    });
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    if let Some(sidecar) = &sidecar {
        seed_sql_fixture_model_route(&sidecar.backend, &data, &provider.base_url());
    } else {
        seed_orchestration_role_model_route(&client, &data, &provider.base_url());
    }
    let state = root.join("resident.json");
    let child = ResidentChild::spawn_with_state(
        &storage,
        &data,
        &root.join("control.json"),
        "",
        "worker-create-literal-timer",
        root.join("engine.stderr"),
        Some(&state),
    );
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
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
    let mut phases = vec![
        ("disabled", false, 0),
        ("unsupported", true, 0),
        ("valid", true, 1),
    ];
    if workspace_predicate {
        phases.push(("cancel-valid", true, 2));
    }
    let cancel_conv = "owned-cancelled-file-condition";
    for (index, (label, enabled, count)) in phases.into_iter().enumerate() {
        phase.store(index, Ordering::Release);
        let command = format!("create-literal-{label}");
        let target = match label {
            "valid" => conv,
            "cancel-valid" => cancel_conv,
            _ => "other-timer-creation",
        };
        let payload = json!({
            "conversation_id":target,"user_id":OWNER_ID,"command_id":command,
            "input_projection":{"content":format!("Create a {label} literal timer")},
            "config":{"model":"gpt-4.1","schedulerEnabled":enabled},
            "dispatch_mode":"conversation_executor","dispatch_worker":true,"now":now_unix_ms(),
            "conversation_defaults":{"allowCreate":true,"title":"Timer fixture","settings":{}},
        });
        let pair = if matches!(label, "valid" | "cancel-valid") {
            app.request(
                "POST",
                &format!("/api/v4/conversations/{target}/turns"),
                token,
                Some(json!({
                    "commandId":command,"message":{"text":"Create a valid literal timer"},
                    "config":{"model":"gpt-4.1","schedulerEnabled":true},
                    "conversation":{"allowCreate":true},
                })),
                200,
            )["data"]
                .clone()
        } else {
            client
                .command(
                    "turn.create_pair",
                    payload.as_object(),
                    Some(&command),
                    None,
                )
                .unwrap()
        };
        let attempt = &pair["attempt"];
        let turn_id = attempt["turnId"].as_str().unwrap();
        wait_until("literal timer tool Turn settlement", || {
            let row = read_turn_record(&client, OWNER_ID, target, turn_id).ok()?;
            (row["status"] == "completed").then_some(row)
        });
        assert_eq!(read_timers().as_array().unwrap().len(), count, "{label}");
        if label == "valid" {
            source = Some(attempt.clone());
        }
    }
    let calls = calls.lock().unwrap();
    for (index, advertised) in [(0, false), (1, true), (2, true)] {
        assert!(calls.contains(&(index, advertised)), "{calls:?}");
    }
    drop(calls);

    let list = read_timers();
    let timer = list
        .as_array()
        .unwrap()
        .iter()
        .find(|timer| timer["conv_id"] == conv)
        .unwrap();
    let timer_id = timer["id"].as_str().unwrap();
    assert_eq!(timer["conv_id"], conv);
    assert_eq!(timer["condition_kind"], "code");
    assert_eq!(
        timer["condition_command"],
        if workspace_predicate {
            "test -f ready.txt"
        } else {
            "true"
        }
    );
    assert_eq!(timer["poll_count"], 0);
    let source = source.unwrap();
    assert_eq!(timer["source_task_id"], source["taskId"]);
    child.terminate_and_expect_clean_exit();
    drop(app);
    drop(client);
    drop(db.take());
    drop(sidecar.take());
    db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let app = ComposedHttp::start(&root, &storage);
    let read_creator = |id: &str| {
        client
            .query(
                "timer.get",
                json!({
                    "timer_id":id,"user_id":OWNER_ID,"creator_evidence":true,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap()["creator_evidence"]
            .clone()
    };
    let evidence = read_creator(timer_id);
    assert_eq!(
        evidence,
        json!({
            "version":1,"owner_user_id":OWNER_ID,"conversation_id":conv,
            "turn_id":source["turnId"],"attempt_id":source["attemptId"],
        })
    );
    let replay_scope = client.query("turn.attempt.get", json!({
        "attempt_id":evidence["attempt_id"],"user_id":OWNER_ID,"include_execution_config":true,
    }).as_object(), None, None).unwrap();
    assert_eq!(replay_scope["taskId"], source["taskId"]);
    let cfg = replay_scope["config"].as_object().unwrap();
    let (identity_contract, _) =
        tofu_conversation_sync::execution_identity::IdentityContract::load_from_repo_root(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../.."
        ))
        .unwrap();
    let creator = tofu_conversation_sync::execution_identity::validate_restore_execution_identity(
        &identity_contract,
        cfg,
        OWNER_ID as i64,
    )
    .unwrap();
    assert_eq!(creator["owner_user_id"], OWNER_ID);
    let tenant = if sqlite {
        assert!(creator["tenant_id"].is_null());
        String::new()
    } else {
        let tenant = client.tenant_id().unwrap().to_string();
        assert_eq!(creator["tenant_id"], tenant);
        tenant
    };
    let runtime_root = data
        .canonicalize()
        .unwrap()
        .join("conversation-tenants")
        .join(format!("{:x}", sha2::Sha256::digest(tenant.as_bytes())));
    let accepted = tofu_conversation_sync::workspace::verify_workspace_binding(
        cfg,
        runtime_root.to_str().unwrap(),
        conv,
        OWNER_ID as i64,
        false,
    )
    .unwrap();
    assert_eq!(
        Path::new(&accepted).canonicalize().unwrap(),
        Path::new(&accepted)
    );
    let check_path = format!("/api/v4/timer/{timer_id}/check");
    #[cfg(unix)]
    if workspace_predicate {
        let reply = app.request("POST", &check_path, token, Some(json!({})), 200);
        assert_eq!(reply["data"]["decision"], "wait");
        let file = Path::new(&accepted).join("ready.txt");
        let outside = root.join("outside-workspace");
        fs::write(&outside, "fixture outside workspace").unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        let denied = app.request("POST", &check_path, token, Some(json!({})), 503);
        assert_eq!(denied["code"], "timer_readiness_unavailable");
        fs::remove_file(&file).unwrap();
        fs::write(file, "fixture ready").unwrap();

        let cancel_timer = list
            .as_array()
            .unwrap()
            .iter()
            .find(|timer| timer["conv_id"] == cancel_conv)
            .unwrap();
        let cancel_id = cancel_timer["id"].as_str().unwrap();
        let cancel_evidence = read_creator(cancel_id);
        assert_eq!(cancel_evidence["conversation_id"], cancel_conv);
        app.request(
            "POST",
            &format!("/api/v4/timer/{cancel_id}/cancel"),
            token,
            Some(json!({})),
            200,
        );
        let cancelled = app.request(
            "POST",
            &format!("/api/v4/timer/{cancel_id}/check"),
            token,
            Some(json!({})),
            409,
        );
        assert_eq!(cancelled["code"], "timer_inactive");
        let late = client.command("timer.update", json!({
            "timer_id":cancel_id,"user_id":OWNER_ID,
            "workspace_check":{
                "check":{"poll_count":0,"now":"2026-12-05T00:00:00Z","worker_id":"timer-check:late-fixture"},
                "condition_command":"test -f ready.txt","creator_evidence":cancel_evidence,"ready":true,
            },
        }).as_object(), Some("cancelled-file-observation"), None).unwrap();
        assert_eq!(late["outcome"], "inactive");
        let status = app.request(
            "GET",
            &format!("/api/v4/timer/{cancel_id}/status"),
            token,
            None,
            200,
        );
        assert_eq!(status["data"]["timer"]["status"], "cancelled");
        assert_eq!(status["data"]["timer"]["poll_count"], 0);
        assert_eq!(status["data"]["poll_log"], json!([]));
    }
    let fixture_command = |operation: &str, id: &str, body: Value| {
        if let Some(sidecar) = &sidecar {
            sqlite_fixture_command(&sidecar.backend, operation, id, body);
        } else {
            client
                .command(operation, body.as_object(), Some(id), None)
                .unwrap();
        }
    };
    fixture_command(
        "timer.create",
        "legacy-with-forged-creator",
        json!({
            "timer_id":"legacy-with-forged-creator","user_id":OWNER_ID,"conv_id":conv,
            "source_task_id":source["taskId"],"condition_kind":"code",
            "condition_command":if workspace_predicate { "test -f ready.txt" } else { "false" },
            "continuation_message":"Legacy fixture", "creator_evidence":evidence,
            "tools_config":{"creator_evidence":evidence},
        }),
    );
    assert!(read_creator("legacy-with-forged-creator").is_null());
    if workspace_predicate {
        let forged = app.request(
            "POST",
            "/api/v4/timer/legacy-with-forged-creator/check",
            token,
            Some(json!({})),
            503,
        );
        assert_eq!(forged["code"], "timer_readiness_unavailable");
    }
    let update_settings = |id: &str, updates: Value| {
        fixture_command(
            "conversation.settings.update",
            id,
            json!({"conv_id":conv,"user_id":OWNER_ID,"updates":updates}),
        )
    };
    update_settings("withdraw-schedule", json!({"schedulerEnabled":false}));
    assert!(read_creator(timer_id).is_null());
    if workspace_predicate {
        let revoked = app.request("POST", &check_path, token, Some(json!({})), 503);
        assert_eq!(revoked["code"], "timer_readiness_unavailable");
    }
    update_settings(
        "select-project",
        json!({
            "schedulerEnabled":true,"projectPath":"/explicit-workspace-fixture",
        }),
    );
    assert!(read_creator(timer_id).is_null());
    update_settings("restore-managed-workspace", json!({"projectPath":null}));
    assert_eq!(read_creator(timer_id), evidence);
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

    phase.store(4, Ordering::Release);
    let response = app.request(
        "POST",
        &format!("/api/v4/timer/{timer_id}/check"),
        token,
        Some(json!({})),
        200,
    );
    assert_eq!(response["data"]["ready"], true);
    assert_eq!(response["data"]["delivery"], "started");
    if workspace_predicate {
        let repeated = app.request("POST", &check_path, token, Some(json!({})), 409);
        assert_eq!(repeated["code"], "timer_inactive");
    }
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
    assert_eq!(
        status["data"]["poll_log"].as_array().unwrap().len(),
        if workspace_predicate { 2 } else { 1 }
    );
    assert!(read_creator(timer_id).is_null());
    drop(app);
    drop(provider);
    drop(db);
    drop(sidecar);
    let _ = fs::remove_dir_all(&root);
}
