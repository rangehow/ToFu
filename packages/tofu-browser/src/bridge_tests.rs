use super::*;
use std::thread;

fn body(device: &str, profile: &str, results: Value) -> Value {
    json!({"clientId":device,"profile":profile,"protocolVersion":2,
        "capabilities":["tabs","click"],"results":results})
}

fn poll(
    bridge: &Arc<BrowserBridge>,
    owner: u64,
    frame: Value,
) -> thread::JoinHandle<Result<Value, PollError>> {
    let bridge = Arc::clone(bridge);
    thread::spawn(move || bridge.poll(owner, &frame))
}

fn device(bridge: &Arc<BrowserBridge>) -> Device {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(device) = bridge.select_device(7, Some("device-a")) {
            return device;
        }
        assert!(Instant::now() < deadline, "fixture client did not register");
        thread::yield_now();
    }
}

#[test]
fn settles_only_an_exact_claim_and_withdraws_stopped_work() {
    let bridge = BrowserBridge::new(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
    let first = poll(&bridge, 7, body("device-a", "work", json!([])));
    let target = device(&bridge);
    let ticket = bridge
        .enqueue(
            &target,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| false),
        )
        .unwrap();
    let wire = first.join().unwrap().unwrap();
    let id = wire["commands"][0]["id"].as_str().unwrap();

    let foreign = poll(
        &bridge,
        8,
        body(
            "device-a",
            "work",
            json!([{"id":id,"result":"foreign","error":null}]),
        ),
    );
    let other_profile = poll(
        &bridge,
        7,
        body(
            "device-a",
            "personal",
            json!([{"id":id,"result":"wrong profile","error":null}]),
        ),
    );
    let receipt = poll(
        &bridge,
        7,
        body(
            "device-a",
            "work",
            json!([{"id":id,"result":"authorized","error":null},{"id":id,"result":"duplicate","error":null}]),
        ),
    );
    assert_eq!(ticket.wait().unwrap(), json!("authorized"));

    let next = bridge.enqueue(
        &target,
        "list_tabs",
        "tabs",
        json!({}),
        CommandAccess::default(),
        Duration::from_secs(5),
        Arc::new(|| true),
    );
    assert!(matches!(
        next,
        Err(CommandError::Cancelled { entered: false })
    ));
    assert_eq!(bridge.status(7).unwrap()["pendingCommands"], 0);
    bridge.close();
    for wait in [foreign, other_profile, receipt] {
        assert_eq!(wait.join().unwrap(), Err(PollError::Unavailable));
    }
}

#[test]
fn rejects_invalid_frames_before_registering_a_device() {
    let bridge = BrowserBridge::new(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
    assert_eq!(
        bridge.poll(7, &body("", "p", json!([]))),
        Err(PollError::Invalid)
    );
    let mut upgrade = body("device-a", "p", json!([]));
    upgrade["protocolVersion"] = json!(1);
    assert_eq!(bridge.poll(7, &upgrade), Err(PollError::Upgrade));
    assert!(bridge.status(7).unwrap()["clients"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(PollError::Invalid.code(), "invalid_browser_poll");
    assert_eq!(PollError::Upgrade.code(), "browser_upgrade_required");
    assert_eq!(PollError::Unavailable.code(), "browser_bridge_unavailable");
    assert_eq!(PollError::Oversized.code(), "browser_poll_too_large");
}

struct TempConfigDir(PathBuf);

impl TempConfigDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("tofu-bridge-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempConfigDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn cancellation_timeout_disconnect_and_extension_error_report_exact_entered_state() {
    let dir = TempConfigDir::new();
    let bridge = BrowserBridge::new(dir.0.clone());
    let first_poll = poll(&bridge, 7, body("device-a", "work", json!([])));
    let target = device(&bridge);

    // Claimed ticket cancelled explicitly reports `entered: true`.
    let claimed_ticket = bridge
        .enqueue(
            &target,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| false),
        )
        .unwrap();
    let wire = first_poll.join().unwrap().unwrap();
    assert_eq!(wire["commands"].as_array().unwrap().len(), 1);
    let cancel_claimed = claimed_ticket.cancellation();
    cancel_claimed();
    assert!(matches!(
        claimed_ticket.wait(),
        Err(CommandError::Cancelled { entered: true })
    ));

    // Unclaimed ticket cancelled explicitly reports `entered: false`.
    let unclaimed_ticket = bridge
        .enqueue(
            &target,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| false),
        )
        .unwrap();
    let cancel_unclaimed = unclaimed_ticket.cancellation();
    cancel_unclaimed();
    assert!(matches!(
        unclaimed_ticket.wait(),
        Err(CommandError::Cancelled { entered: false })
    ));

    // Zero-duration deadline on unclaimed ticket fails deterministically with Refused.
    let expired_unclaimed = bridge
        .enqueue(
            &target,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            Duration::ZERO,
            Arc::new(|| false),
        )
        .unwrap();
    match expired_unclaimed.wait() {
        Err(CommandError::Refused(msg)) => {
            assert!(msg.contains("did not claim"), "{msg}");
        }
        other => panic!("expected Refused timeout, got {other:?}"),
    }

    // Extension error receipt resolves to CommandError::Extension with preserved details.
    let err_poll = poll(&bridge, 7, body("device-a", "work", json!([])));
    let err_ticket = bridge
        .enqueue(
            &target,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| false),
        )
        .unwrap();
    let err_wire = err_poll.join().unwrap().unwrap();
    let err_id = err_wire["commands"][0]["id"].as_str().unwrap();
    let settle_poll = poll(
        &bridge,
        7,
        body(
            "device-a",
            "work",
            json!([{
                "id": err_id,
                "result": null,
                "error": "EvalError: Refused to evaluate a string as JavaScript because 'unsafe-eval'",
                "errorMeta": {"phase": "compile", "code": "EvalError"}
            }]),
        ),
    );
    match err_ticket.wait() {
        Err(CommandError::Extension(ext_err)) => {
            assert_eq!(ext_err.phase, ExtensionErrorPhase::Compile);
            assert!(!ext_err.phase.side_effects_possible());
            assert_eq!(ext_err.code.as_deref(), Some("EvalError"));
            assert!(
                ext_err.message.contains("unsafe-eval"),
                "{}",
                ext_err.message
            );
        }
        other => panic!("expected CommandError::Extension, got {other:?}"),
    }

    // Closing the bridge withdraws pending claimed and unclaimed tickets with exact `entered` flags.
    // `settle_poll` is already waiting on `device-a`, so it deterministically claims `entered_ticket`.
    let entered_ticket = bridge
        .enqueue(
            &target,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| false),
        )
        .unwrap();
    assert_eq!(
        settle_poll.join().unwrap().unwrap()["commands"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let queued_ticket = bridge
        .enqueue(
            &target,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| false),
        )
        .unwrap();

    bridge.close();
    assert!(matches!(
        entered_ticket.wait(),
        Err(CommandError::Cancelled { entered: true })
    ));
    assert!(matches!(
        queued_ticket.wait(),
        Err(CommandError::Cancelled { entered: false })
    ));
    assert_eq!(bridge.status(7), Err(PollError::Unavailable));
}

#[test]
fn concurrent_claims_and_policy_authorization_enforce_single_claim_and_grants() {
    let dir = TempConfigDir::new();
    fs::write(
        dir.0.join("browser_access.json"),
        serde_json::to_vec(&json!({
            "users": {
                "7": {
                    "read_denied_domains": ["denied.test"],
                    "write_grants": [{
                        "domain": "allowed.test",
                        "client_id": "device-a",
                        "profile": "work",
                        "granted_by": "7",
                        "granted_at": 1.0,
                        "last_used_at": 1.0,
                    }]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let bridge = BrowserBridge::new(dir.0.clone());
    let p1 = poll(&bridge, 7, body("device-a", "work", json!([])));
    let p2 = poll(&bridge, 7, body("device-b", "work", json!([])));
    let target = device(&bridge);

    // Wait until second device is also registered so ambiguity can be checked.
    let deadline = Instant::now() + Duration::from_secs(5);
    while bridge.select_device(7, Some("device-b")).is_err() {
        assert!(Instant::now() < deadline, "device-b did not register");
        thread::yield_now();
    }
    match bridge.select_device(7, None) {
        Err(CommandError::Refused(msg)) => assert!(msg.contains("Multiple browsers"), "{msg}"),
        other => panic!("expected ambiguity refusal, got {other:?}"),
    }
    // Foreign owner cannot see owner 7's devices.
    match bridge.select_device(8, Some("device-a")) {
        Err(CommandError::Refused(msg)) => assert!(msg.contains("disconnected"), "{msg}"),
        other => panic!("expected foreign owner refusal, got {other:?}"),
    }

    // Read denial and missing write grant are refused before enqueue.
    assert!(!bridge.read_allowed(7, "https://sub.denied.test/x"));
    assert!(bridge.read_allowed(7, "https://allowed.test/x"));
    match bridge.enqueue(
        &target,
        "read_tab",
        "tabs",
        json!({}),
        CommandAccess {
            read_urls: vec!["https://sub.denied.test/x".into()],
            write_url: None,
        },
        Duration::from_secs(5),
        Arc::new(|| false),
    ) {
        Err(CommandError::Refused(msg)) => assert_eq!(msg, "Browser read access denied."),
        Err(other) => panic!("expected read refusal, got {other:?}"),
        Ok(_) => panic!("expected read refusal, got Ok(Ticket)"),
    }
    match bridge.enqueue(
        &target,
        "page_click",
        "click",
        json!({}),
        CommandAccess {
            read_urls: vec![],
            write_url: Some("https://other.test/submit".into()),
        },
        Duration::from_secs(5),
        Arc::new(|| false),
    ) {
        Err(CommandError::Refused(msg)) => {
            assert!(msg.contains("write access requires a grant"), "{msg}");
        }
        Err(other) => panic!("expected write refusal, got {other:?}"),
        Ok(_) => panic!("expected write refusal, got Ok(Ticket)"),
    }
    // Missing capability refuses with upgrade message.
    match bridge.enqueue(
        &target,
        "screenshot_tab",
        "screenshot",
        json!({}),
        CommandAccess::default(),
        Duration::from_secs(5),
        Arc::new(|| false),
    ) {
        Err(CommandError::Refused(msg)) => {
            assert!(msg.contains("requires an upgrade"), "{msg}")
        }
        Err(other) => panic!("expected capability refusal, got {other:?}"),
        Ok(_) => panic!("expected capability refusal, got Ok(Ticket)"),
    }

    // Valid write grant succeeds and is claimed exactly once.
    let write_ticket = bridge
        .enqueue(
            &target,
            "page_click",
            "click",
            json!({"ref": "btn-1"}),
            CommandAccess {
                read_urls: vec!["https://allowed.test/form".into()],
                write_url: Some("https://allowed.test/form".into()),
            },
            Duration::from_secs(5),
            Arc::new(|| false),
        )
        .unwrap();
    let claimed = p1.join().unwrap().unwrap();
    assert_eq!(claimed["commands"].as_array().unwrap().len(), 1);
    let cmd_id = claimed["commands"][0]["id"].as_str().unwrap();

    // Operator ban (`search.skip_domains`) blocks active commands but still permits passive commands.
    fs::write(
        dir.0.join("server_config.json"),
        serde_json::to_vec(&json!({"search": {"skip_domains": ["blocked.example"]}})).unwrap(),
    )
    .unwrap();
    match bridge.enqueue(
        &target,
        "page_click",
        "click",
        json!({}),
        CommandAccess::default(),
        Duration::from_secs(5),
        Arc::new(|| false),
    ) {
        Err(CommandError::Refused(msg)) => assert_eq!(msg, OPERATOR_BAN_REFUSAL),
        Err(other) => panic!("expected operator ban refusal, got {other:?}"),
        Ok(_) => panic!("expected operator ban refusal, got Ok(Ticket)"),
    }
    let passive_ticket = bridge
        .enqueue(
            &target,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            Duration::from_secs(5),
            Arc::new(|| false),
        )
        .unwrap();

    // Settle write_ticket and claim passive_ticket in one poll.
    let p3 = poll(
        &bridge,
        7,
        body(
            "device-a",
            "work",
            json!([{"id": cmd_id, "result": {"clicked": true}, "error": null}]),
        ),
    );
    assert_eq!(write_ticket.wait().unwrap(), json!({"clicked": true}));
    let p3_wire = p3.join().unwrap().unwrap();
    assert_eq!(p3_wire["commands"].as_array().unwrap().len(), 1);

    bridge.close();
    drop(passive_ticket);
    assert_eq!(p2.join().unwrap(), Err(PollError::Unavailable));
}

#[test]
fn cookie_presence_filters_by_domain_and_policy_and_roundtrips_wire_frames() {
    let req = CookiePresenceRequest {
        domain: "example.test".into(),
        names: vec!["sid".into(), "csrf".into()],
        client_id: Some("device-a".into()),
    };
    let wire_req = req.to_wire();
    let parsed_req = CookiePresenceRequest::from_wire(wire_req.as_object().unwrap()).unwrap();
    assert_eq!(parsed_req.domain, "example.test");
    assert_eq!(parsed_req.names, vec!["sid", "csrf"]);
    assert_eq!(parsed_req.client_id.as_deref(), Some("device-a"));
    assert!(
        CookiePresenceRequest::from_wire(json!({"domain": "a.test"}).as_object().unwrap())
            .is_none()
    );

    let resp = CookiePresence {
        extension: true,
        matched: vec!["sid".into()],
        has_cookies: true,
    };
    let parsed_resp = CookiePresence::from_wire(&resp.to_wire()).unwrap();
    assert!(parsed_resp.extension);
    assert_eq!(parsed_resp.matched, vec!["sid"]);
    assert!(parsed_resp.has_cookies);

    let dir = TempConfigDir::new();
    fs::write(
        dir.0.join("browser_access.json"),
        serde_json::to_vec(&json!({
            "users": {"7": {"read_denied_domains": ["secret.example.test"], "write_grants": []}}
        }))
        .unwrap(),
    )
    .unwrap();
    let bridge = BrowserBridge::new(dir.0.clone());

    // Invalid domain rejected before talking to any extension.
    assert_eq!(
        Arc::clone(&bridge)
            .cookie_presence(
                7,
                CookiePresenceRequest {
                    domain: "not a host/path".into(),
                    names: vec!["sid".into()],
                    client_id: None,
                }
            )
            .err(),
        Some(PollError::Invalid)
    );

    let ext_body = |results: Value| {
        json!({
            "clientId": "device-a",
            "profile": "work",
            "protocolVersion": 2,
            "capabilities": ["cookie_presence"],
            "results": results,
        })
    };
    let first = poll(&bridge, 7, ext_body(json!([])));
    let _dev = device(&bridge);

    let bg = Arc::clone(&bridge);
    let check = thread::spawn(move || {
        bg.cookie_presence(
            7,
            CookiePresenceRequest {
                domain: "example.test".into(),
                names: vec!["sid".into(), "other".into()],
                client_id: Some("device-a".into()),
            },
        )
    });
    let wire = first.join().unwrap().unwrap();
    let cmd_id = wire["commands"][0]["id"].as_str().unwrap();
    let reply = poll(
        &bridge,
        7,
        ext_body(json!([{
            "id": cmd_id,
            "error": null,
            "result": [
                {"domain": "app.example.test", "name": "sid"},
                {"domain": "secret.example.test", "name": "other"},
                {"domain": "unrelated.test", "name": "other"},
                {"domain": "example.test", "name": null},
            ]
        }])),
    );
    let presence = check.join().unwrap().unwrap();
    assert!(presence.extension);
    assert!(presence.has_cookies);
    // Denied subdomain `secret.example.test` and `unrelated.test` are filtered out.
    assert_eq!(presence.matched, vec!["sid"]);

    bridge.close();
    assert_eq!(reply.join().unwrap(), Err(PollError::Unavailable));
}

#[test]
fn bridge_recovers_gracefully_when_state_mutex_is_poisoned() {
    let dir = TempConfigDir::new();
    let bridge = BrowserBridge::new(dir.0.clone());

    let poisoned_bridge = Arc::clone(&bridge);
    let _ = thread::spawn(move || {
        let _guard = poisoned_bridge.state.lock().unwrap();
        panic!("simulated mutex poison");
    })
    .join();
    assert!(bridge.state.is_poisoned());

    // Every state-touching method must recover without panicking.
    let status = bridge.status(7).unwrap();
    assert!(status["clients"].is_array());
    let dev = Device {
        owner: 7,
        id: "ext-1".into(),
        profile: "default".into(),
    };
    assert!(bridge.device_ext_version(&dev).is_none());
    assert!(!bridge.device_has_capability(&dev, "read"));
    let _ = bridge.select_device(7, Some("ext-1"));
    bridge.close();
    assert_eq!(bridge.status(7), Err(PollError::Unavailable));
}

#[test]
fn load_object_and_authorize_reject_symlinks_non_regular_files_and_oversized_configs() {
    let dir = TempConfigDir::new();
    let access_path = dir.0.join("browser_access.json");
    let server_path = dir.0.join("server_config.json");
    let bridge = BrowserBridge::with_headless_executable(dir.0.clone(), None);
    let dev = Device {
        owner: 7,
        id: "device-a".into(),
        profile: "work".into(),
    };
    let read_access = CommandAccess {
        read_urls: vec!["https://example.test/".into()],
        write_url: None,
    };

    // Missing config keeps NotFound -> empty object semantics.
    assert_eq!(load_object(&access_path).unwrap(), json!({}));

    // Exact MAX_POLL_BODY_BYTES JSON object is accepted.
    let mut exact = vec![b' '; MAX_POLL_BODY_BYTES];
    exact[0] = b'{';
    exact[MAX_POLL_BODY_BYTES - 1] = b'}';
    fs::write(&access_path, &exact).unwrap();
    assert_eq!(load_object(&access_path).unwrap(), json!({}));
    assert!(bridge.read_allowed(7, "https://example.test/"));

    // Oversized (MAX_POLL_BODY_BYTES + 1) browser_access.json fails closed.
    let mut oversized = vec![b' '; MAX_POLL_BODY_BYTES + 1];
    oversized[0] = b'{';
    oversized[MAX_POLL_BODY_BYTES] = b'}';
    fs::write(&access_path, &oversized).unwrap();
    match load_object(&access_path) {
        Err(CommandError::Refused(msg)) => assert_eq!(msg, "Browser policy cannot be verified."),
        other => panic!("expected Refused for oversized browser_access.json, got {other:?}"),
    }
    assert!(!bridge.read_allowed(7, "https://example.test/"));
    assert!(matches!(
        bridge.authorize(&dev, "list_tabs", &read_access),
        Err(CommandError::Refused(_))
    ));
    fs::remove_file(&access_path).unwrap();

    // Oversized server_config.json fails closed with OPERATOR_BAN_REFUSAL for active commands.
    fs::write(&server_path, &oversized).unwrap();
    match bridge.authorize(&dev, "page_click", &CommandAccess::default()) {
        Err(CommandError::Refused(msg)) => assert_eq!(msg, OPERATOR_BAN_REFUSAL),
        other => {
            panic!("expected OPERATOR_BAN_REFUSAL for oversized server_config.json, got {other:?}")
        }
    }
    fs::remove_file(&server_path).unwrap();

    // Directory (non-regular file) fails closed.
    fs::create_dir(&access_path).unwrap();
    assert!(matches!(
        load_object(&access_path),
        Err(CommandError::Refused(_))
    ));
    fs::remove_dir(&access_path).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let target = dir.0.join("real-policy.json");
        fs::write(&target, b"{}").unwrap();

        // Symlinked browser_access.json fails closed.
        symlink(&target, &access_path).unwrap();
        assert!(matches!(
            load_object(&access_path),
            Err(CommandError::Refused(_))
        ));
        assert!(!bridge.read_allowed(7, "https://example.test/"));
        assert!(matches!(
            bridge.authorize(&dev, "list_tabs", &read_access),
            Err(CommandError::Refused(_))
        ));
        fs::remove_file(&access_path).unwrap();

        // Symlinked server_config.json fails closed for active commands.
        symlink(&target, &server_path).unwrap();
        match bridge.authorize(&dev, "page_click", &CommandAccess::default()) {
            Err(CommandError::Refused(msg)) => assert_eq!(msg, OPERATOR_BAN_REFUSAL),
            other => panic!(
                "expected OPERATOR_BAN_REFUSAL for symlinked server_config.json, got {other:?}"
            ),
        }
        fs::remove_file(&server_path).unwrap();

        // Dangling symlink fails closed (never treated as NotFound).
        symlink(dir.0.join("missing.json"), &access_path).unwrap();
        assert!(matches!(
            load_object(&access_path),
            Err(CommandError::Refused(_))
        ));
        fs::remove_file(&access_path).unwrap();
    }
}
