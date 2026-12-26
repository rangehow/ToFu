use super::*;

fn valid_raw_request(
    service_id: &str,
    token: &str,
    method: &str,
    task_id: &str,
    params: Value,
) -> Value {
    json!({
        "format": FORMAT,
        "serviceId": service_id,
        "token": token,
        "requestId": "req-1",
        "ownerId": 7,
        "method": method,
        "taskId": task_id,
        "params": params,
        "deadlineUnixMs": now_unix_ms() + 10_000,
    })
}

#[test]
fn storage_rpc_metrics_observer_accumulates_buckets_and_normalizes_unknown_outcomes() {
    let observer = StorageRpcMetricsObserver::new();
    observer.rpc(
        "query",
        "turn.get",
        Duration::from_micros(400),
        "success",
        "",
        None,
        1,
    );
    observer.rpc(
        "query",
        "turn.get",
        Duration::from_millis(20),
        "success",
        "",
        None,
        1,
    );
    observer.rpc(
        "command",
        "record.put",
        Duration::from_secs(10),
        "weird_status",
        "boom",
        None,
        2,
    );
    observer.rpc(
        "query",
        "turn.get",
        Duration::from_millis(3),
        "cancelled",
        "",
        None,
        1,
    );

    let rows = observer.snapshot();
    assert_eq!(rows.len(), 3);

    let ok_row = rows
        .iter()
        .find(|r| r["labels"]["operation"] == "turn.get" && r["labels"]["outcome"] == "success")
        .expect("success row");
    assert_eq!(ok_row["count"], 2);
    let counts: Vec<u64> = ok_row["counts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    assert_eq!(counts[0], 1, "400us lands in 0.0005s bucket");
    assert_eq!(counts[5], 2, "20ms lands in 0.025s bucket");
    assert_eq!(*counts.last().unwrap(), 2);

    let err_row = rows
        .iter()
        .find(|r| r["labels"]["operation"] == "record.put")
        .expect("normalized error row");
    assert_eq!(err_row["labels"]["outcome"], "error");
    assert_eq!(err_row["labels"]["code"], "database_internal");
    assert_eq!(err_row["count"], 1);
    assert_eq!(
        *err_row["counts"].as_array().unwrap().last().unwrap(),
        json!(0),
        "10s exceeds top 5.0s bucket so cumulative finite buckets stay 0 while count=1"
    );
}

#[test]
fn validate_request_and_allowlists_fail_closed_on_auth_method_scope_and_params() {
    let svc = "svc-auth";
    let tok = "a".repeat(64);

    // Non-object / missing / extra fields.
    assert_eq!(
        validate_request(&json!("bad"), svc, &tok),
        Err("control_refused")
    );
    let mut extra = valid_raw_request(svc, &tok, "health", "", json!({}));
    extra["unexpected"] = json!(1);
    assert_eq!(validate_request(&extra, svc, &tok), Err("control_refused"));

    // Wrong format, serviceId, token, empty requestId, zero ownerId.
    for mutate in [
        Box::new(|v: &mut Value| v["format"] = json!("wrong/v1")) as Box<dyn Fn(&mut Value)>,
        Box::new(|v: &mut Value| v["serviceId"] = json!("other-svc")),
        Box::new(|v: &mut Value| v["token"] = json!("b".repeat(64))),
        Box::new(|v: &mut Value| v["requestId"] = json!("")),
        Box::new(|v: &mut Value| v["ownerId"] = json!(0)),
        Box::new(|v: &mut Value| v["method"] = json!("totally_unknown_method")),
        Box::new(|v: &mut Value| v["params"] = json!(["not", "object"])),
    ] {
        let mut req = valid_raw_request(svc, &tok, "health", "", json!({}));
        mutate(&mut req);
        assert_eq!(validate_request(&req, svc, &tok), Err("control_refused"));
    }

    // Scope mismatch: owner method with taskId OR task method with empty taskId refused.
    assert_eq!(
        validate_request(
            &valid_raw_request(svc, &tok, "health", "task-1", json!({})),
            svc,
            &tok
        ),
        Err("control_refused")
    );
    assert_eq!(
        validate_request(
            &valid_raw_request(svc, &tok, "task_view", "", json!({})),
            svc,
            &tok
        ),
        Err("control_refused")
    );

    // Per-method param allowlists: valid accepted, invalid/extra params refused.
    let ok_health = validate_request(
        &valid_raw_request(svc, &tok, "health", "", json!({})),
        svc,
        &tok,
    )
    .unwrap();
    assert_eq!(ok_health.method, "health");
    assert_eq!(ok_health.owner_id, 7);
    assert_eq!(
        validate_request(
            &valid_raw_request(svc, &tok, "health", "", json!({"extra": 1})),
            svc,
            &tok
        ),
        Err("control_refused")
    );

    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "background",
                "t-1",
                json!({"round_num": 0, "tool_call_id": "c1"})
            ),
            svc,
            &tok
        ),
        Err("control_refused")
    );
    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "background",
                "t-1",
                json!({"round_num": 1, "tool_call_id": "c1"})
            ),
            svc,
            &tok
        )
        .unwrap()
        .method,
        "background"
    );

    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "mcp_reconcile",
                "",
                json!({"server": "s", "action": "delete_all"})
            ),
            svc,
            &tok
        ),
        Err("control_refused")
    );
    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "mcp_reconcile",
                "",
                json!({"server": "s", "action": "connect"})
            ),
            svc,
            &tok
        )
        .unwrap()
        .method,
        "mcp_reconcile"
    );

    assert_eq!(
        validate_request(
            &valid_raw_request(svc, &tok, "steer", "t-1", json!({"text": "   "})),
            svc,
            &tok
        ),
        Err("control_refused")
    );
    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "steer",
                "t-1",
                json!({"text": "focus", "badKey": 1})
            ),
            svc,
            &tok
        ),
        Err("control_refused")
    );
    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "steer",
                "t-1",
                json!({"text": "focus", "commandId": "cmd-1"})
            ),
            svc,
            &tok
        )
        .unwrap()
        .task_id,
        "t-1"
    );

    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "channel_github_account_probe",
                "",
                json!({"plan": {}, "token": "has space"})
            ),
            svc,
            &tok
        ),
        Err("control_refused")
    );
    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "channel_github_account_probe",
                "",
                json!({"plan": {}, "token": "ghp_valid123"})
            ),
            svc,
            &tok
        )
        .unwrap()
        .method,
        "channel_github_account_probe"
    );

    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "scheduled_compaction_hint",
                "",
                json!({"tenantId": "1", "conversationId": "c1", "requestId": ""})
            ),
            svc,
            &tok
        ),
        Err("control_refused")
    );
    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "scheduled_compaction_hint",
                "",
                json!({"tenantId": "1", "conversationId": "c1", "requestId": "r1"})
            ),
            svc,
            &tok
        )
        .unwrap()
        .method,
        "scheduled_compaction_hint"
    );

    assert_eq!(
        validate_request(
            &valid_raw_request(
                svc,
                &tok,
                "paper_build",
                "",
                json!({
                    "viewer_task_id": "invalid",
                    "project_id": "0123456789abcdef01234567",
                    "mcp_server": "overleaf",
                    "main_file": "main.tex",
                    "conversation_id": "c1"
                })
            ),
            svc,
            &tok
        ),
        Err("control_refused")
    );
}

#[test]
fn wire_framing_and_live_server_reject_malformed_frames_expired_deadlines_and_survive_handler_panics(
) {
    // Empty service_id or token fails closed at startup.
    let reg = ActiveTurnRegistry::new();
    let h = ResidentControlHandler::new(Arc::clone(&reg));
    assert_eq!(
        CommandControlServer::start_with_token("", "tok", h.clone(), None)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        CommandControlServer::start_with_token("svc", "", h, None)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::InvalidInput
    );

    struct PanicOnWakeHandler;
    impl ControlHandler for PanicOnWakeHandler {
        fn handle(&self, request: &ControlRequest, _closing: bool) -> Result<Value, String> {
            if request.method == "wake" {
                panic!("simulated control handler panic");
            }
            Ok(json!({"echo": request.method}))
        }
    }

    let server = CommandControlServer::start_with_token(
        "svc-wire",
        "secret-token-0123456789abcdef",
        Arc::new(PanicOnWakeHandler),
        None,
    )
    .unwrap();
    let ep = server.endpoint().clone();
    let addr: SocketAddr = format!("{}:{}", ep.host, ep.port).parse().unwrap();

    let send_raw = |bytes: &[u8]| -> Value {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream.write_all(bytes).unwrap();
        stream.flush().unwrap();
        read_frame(&mut stream).unwrap()
    };

    // 1. Zero-length frame is refused cleanly.
    let r0 = send_raw(&0u32.to_be_bytes());
    assert_eq!(r0["format"], FORMAT);
    assert_eq!(r0["error"], "control_refused");
    assert_eq!(r0["result"], Value::Null);

    // 2. Oversized length header (`MAX_CONTROL_FRAME_BYTES + 1`) is refused immediately without allocation.
    let r_big = send_raw(&((MAX_CONTROL_FRAME_BYTES as u32) + 1).to_be_bytes());
    assert_eq!(r_big["error"], "control_refused");

    // 3. Invalid UTF-8 / non-JSON body is refused.
    let bad_json = b"{not-valid-json";
    let mut bad_frame = (bad_json.len() as u32).to_be_bytes().to_vec();
    bad_frame.extend_from_slice(bad_json);
    let r_json = send_raw(&bad_frame);
    assert_eq!(r_json["error"], "control_refused");

    // 4. Expired deadline returns `control_unavailable` preserving `requestId`.
    let mut expired = valid_raw_request(&ep.service_id, &ep.token, "health", "", json!({}));
    expired["requestId"] = json!("req-expired");
    expired["deadlineUnixMs"] = json!(1);
    let r_exp = send_raw(&encode_frame(&expired).unwrap());
    assert_eq!(r_exp["requestId"], "req-expired");
    assert_eq!(r_exp["error"], "control_unavailable");

    // 5. Handler panic is caught as `control_failed`, and server continues serving!
    let panic_err = CommandControlClient::call(&ep, "wake", "", 7, json!({}), None).unwrap_err();
    assert_eq!(panic_err.code, "control_failed");
    let after_panic = CommandControlClient::call(&ep, "health", "", 7, json!({}), None).unwrap();
    assert_eq!(after_panic, json!({"echo": "health"}));

    server.close();
}

#[test]
fn resident_handler_enforces_owner_isolation_hooks_and_unavailable_boundaries() {
    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::with_source_fingerprint(
        Arc::clone(&registry),
        RetainedSourceFingerprint {
            source_sha256: "deadbeef".into(),
            source_files: 42,
        },
    );
    let req = |owner: u64, method: &str, task_id: &str, params: Value| ControlRequest {
        request_id: "r-1".into(),
        owner_id: owner,
        method: method.into(),
        task_id: task_id.into(),
        params: params.as_object().unwrap().clone(),
        deadline_unix_ms: now_unix_ms() + 10_000,
    };

    // Source fingerprint matches configured pin; default handler returns control_unavailable.
    assert_eq!(
        handler.handle(&req(7, "retained_source_fingerprint", "", json!({})), false),
        Ok(json!({"sourceSha256": "deadbeef", "sourceFiles": 42}))
    );
    let plain = ResidentControlHandler::new(Arc::clone(&registry));
    assert_eq!(
        plain.handle(&req(7, "retained_source_fingerprint", "", json!({})), false),
        Err("control_unavailable".into())
    );

    // Device policy reconcile invalidates only the calling owner's cached policy.
    handler.cache_device_policy(7, json!({"allow": true}));
    handler.cache_device_policy(8, json!({"allow": false}));
    assert_eq!(
        handler.handle(&req(7, "device_policy_reconcile", "", json!({})), false),
        Ok(json!({"applied": true}))
    );
    assert_eq!(handler.cached_device_policy(7), None);
    assert_eq!(
        handler.cached_device_policy(8),
        Some(json!({"allow": false}))
    );
    assert_eq!(
        handler.device_policy_invalidations.load(Ordering::SeqCst),
        1
    );

    // Channel outbox state & wake isolate per owner.
    let woken7 = Arc::new(AtomicUsize::new(0));
    let woken7_bg = Arc::clone(&woken7);
    handler.register_channel_executor(
        7,
        "telegram",
        Arc::new(move || {
            woken7_bg.fetch_add(1, Ordering::SeqCst);
        }),
    );
    assert_eq!(
        handler.handle(&req(7, "channel_outbox_state", "", json!({})), false),
        Ok(json!({"channels": ["telegram"]}))
    );
    assert_eq!(
        handler.handle(&req(8, "channel_outbox_state", "", json!({})), false),
        Ok(json!({"channels": []}))
    );
    assert_eq!(
        handler.handle(&req(7, "channel_outbox_wake", "", json!({})), false),
        Ok(json!({"woken": true}))
    );
    assert_eq!(woken7.load(Ordering::SeqCst), 1);
    assert_eq!(
        handler.handle(&req(8, "channel_outbox_wake", "", json!({})), false),
        Ok(json!({"woken": false}))
    );

    // GitHub probe unavailable until bound; once bound forwards owner + params.
    assert_eq!(
        handler.handle(
            &req(
                7,
                "channel_github_account_probe",
                "",
                json!({"plan": {}, "token": "t"})
            ),
            false
        ),
        Err("control_unavailable".into())
    );
    handler.bind_github_account_probe(Arc::new(|owner, params| {
        Ok(json!({"owner": owner, "hasToken": params["token"].is_string()}))
    }));
    assert_eq!(
        handler.handle(
            &req(
                7,
                "channel_github_account_probe",
                "",
                json!({"plan": {}, "token": "t"})
            ),
            false
        ),
        Ok(json!({"owner": 7, "hasToken": true}))
    );

    // `mcp_reconcile` refuses when closing, records when open.
    assert_eq!(
        handler.handle(
            &req(
                7,
                "mcp_reconcile",
                "",
                json!({"server": "srv", "action": "connect"})
            ),
            true
        ),
        Ok(json!({"scheduled": false}))
    );
    assert_eq!(
        handler.handle(
            &req(
                7,
                "mcp_reconcile",
                "",
                json!({"server": "srv", "action": "connect"})
            ),
            false
        ),
        Ok(json!({"scheduled": true}))
    );
    assert_eq!(
        handler.recorded_mcp_reconciles(),
        vec![(7, "srv".into(), "connect".into())]
    );

    // Unbound browser/MCP/unknown methods fail closed with typed error codes.
    assert_eq!(
        handler.handle(&req(7, "browser_status", "", json!({})), false),
        Err("browser_bridge_unavailable".into())
    );
    assert_eq!(
        handler.handle(
            &req(7, "mcp_catalog_snapshot", "", json!({"tenantId": 1})),
            false
        ),
        Err("control_unavailable".into())
    );
    assert_eq!(
        handler.handle(&req(7, "unknown_rpc", "", json!({})), false),
        Err("control_refused".into())
    );

    // Wake & shutdown invoke bound hooks cleanly.
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let wake_hits_bg = Arc::clone(&wake_hits);
    handler.bind_wake_hook(Arc::new(move || {
        wake_hits_bg.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(
        handler.handle(&req(7, "wake", "", json!({})), false),
        Ok(json!({"woken": true, "dispatchedAttemptId": Value::Null}))
    );
    assert_eq!(wake_hits.load(Ordering::SeqCst), 1);

    let shutdown_reason = Arc::new(Mutex::new(None::<String>));
    let sr_bg = Arc::clone(&shutdown_reason);
    handler.bind_shutdown_hook(Arc::new(move |reason| {
        *sr_bg.lock().unwrap() = Some(reason.to_owned());
    }));
    assert_eq!(
        handler.handle(
            &req(7, "shutdown", "", json!({"reason": "planned_test"})),
            false
        ),
        Ok(json!({"draining": true, "activeTurns": 0}))
    );
    assert_eq!(
        shutdown_reason.lock().unwrap().as_deref(),
        Some("planned_test")
    );
}

#[test]
fn quiescing_registry_reports_closing_health_and_serves_abort_and_typed_errors() {
    use super::super::control_client::CommandControlClient;
    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();
    let _guard = registry
        .register(ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "task-drain".into(),
            conversation_id: "c-drain".into(),
            turn_id: "turn-drain".into(),
            attempt_id: "att-drain".into(),
            status: "running".into(),
            cancel: cancel.clone(),
            pid: None,
        })
        .unwrap();

    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let server =
        CommandControlServer::start("svc-drain", handler.clone(), Some(Arc::clone(&registry)))
            .unwrap();
    let endpoint = server.endpoint().clone();
    handler.bind_endpoint(endpoint.clone());

    // Begin quiescing: `health` must immediately report `state = "closing"`
    // and `durableJobs = null`, while `active_turns` and `task_abort` still work.
    registry.begin_quiesce();
    let deadline = Some(now_unix_ms() + 2_000);
    let health =
        CommandControlClient::call(&endpoint, "health", "", 7, json!({}), deadline).unwrap();
    assert_eq!(health["state"], "closing");
    assert!(health["durableJobs"].is_null());

    let mcp = CommandControlClient::call(
        &endpoint,
        "mcp_reconcile",
        "",
        7,
        json!({"server": "s", "action": "connect"}),
        deadline,
    )
    .unwrap();
    assert_eq!(mcp["scheduled"], false);

    let turns =
        CommandControlClient::call(&endpoint, "active_turns", "", 7, json!({}), deadline).unwrap();
    assert_eq!(turns["turns"].as_array().unwrap().len(), 1);

    let abort_res = CommandControlClient::call(
        &endpoint,
        "task_abort",
        "task-drain",
        7,
        json!({}),
        deadline,
    )
    .unwrap();
    assert_eq!(abort_res["aborting"], true);
    assert_eq!(abort_res["alreadyCancelled"], false);

    // 256-char conversationId must be accepted by `abort_conversation_background_commands`.
    let long_conv = "c".repeat(256);
    let bg_res = CommandControlClient::call(
        &endpoint,
        "abort_conversation_background_commands",
        "",
        7,
        json!({"conversationId": long_conv}),
        deadline,
    )
    .unwrap();
    assert_eq!(bg_res["stopped"], 0);

    // Pre-send frame limit applies to ALL RPC methods (not just `browser_poll`).
    let oversized = "x".repeat(MAX_CONTROL_FRAME_BYTES + 128);
    let err = CommandControlClient::call(
        &endpoint,
        "steer",
        "task-drain",
        7,
        json!({"text": oversized}),
        deadline,
    )
    .unwrap_err();
    assert_eq!(err.code, "control_refused");

    server.close();
}

#[test]
fn guidance_answer_forwards_typed_storage_errors_without_live_command_and_maps_invalid_request() {
    use super::super::control_client::CommandControlClient;
    struct StubErrorHandler;
    impl ControlHandler for StubErrorHandler {
        fn handle(&self, request: &ControlRequest, _closing: bool) -> Result<Value, String> {
            match request.method.as_str() {
                "guidance_answer" => Err("turn_projection_stale".into()),
                "mcp_remove_configured" => Err("invalid_request".into()),
                _ => Ok(Value::Null),
            }
        }
    }
    let server = CommandControlServer::start("svc-err", Arc::new(StubErrorHandler), None).unwrap();
    let endpoint = server.endpoint().clone();
    let deadline = Some(now_unix_ms() + 2_000);

    // `guidance_answer` without `liveCommand` must still forward typed storage errors.
    let guidance_err = CommandControlClient::call(
        &endpoint,
        "guidance_answer",
        "task-1",
        7,
        json!({"response": "yes"}),
        deadline,
    )
    .unwrap_err();
    assert_eq!(guidance_err.code, "turn_projection_stale");

    // `invalid_request` must map to `control_refused` (not `control_failed`).
    let invalid_err = CommandControlClient::call(
        &endpoint,
        "mcp_remove_configured",
        "",
        7,
        json!({"server": "demo"}),
        deadline,
    )
    .unwrap_err();
    assert_eq!(invalid_err.code, "control_refused");

    server.close();
}
