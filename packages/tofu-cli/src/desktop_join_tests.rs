use super::*;

#[test]
fn parses_tofu_pair_uri_and_direct_pairing_links() {
    let raw_link =
        "https://home.example.com/proxy/15000/#tofu-pair=abcDEF_012345&via=http%3A%2F%2F192.168.1.9%3A15000";
    let uri = "tofu://pair?link=https%3A%2F%2Fhome.example.com%2Fproxy%2F15000%2F%23tofu-pair%3DabcDEF_012345%26via%3Dhttp%253A%252F%252F192.168.1.9%253A15000";
    assert!(is_tofu_uri(uri));
    assert!(is_tofu_uri("TOFU://PAIR?link=x"));
    assert!(!is_tofu_uri("https://example.com"));

    let parsed = parse_join_target(uri).expect("parse tofu://pair URI");
    assert_eq!(parsed.pairing_link, raw_link);
    assert_eq!(parsed.server_url, "https://home.example.com/proxy/15000");
    assert_eq!(parsed.via_candidates, vec!["http://192.168.1.9:15000"]);

    let direct = parse_join_target(raw_link).expect("parse direct pairing link");
    assert_eq!(direct, parsed);
}

#[test]
fn rejects_invalid_or_unsafe_join_targets() {
    for bad in [
        "tofu://connect?url=https://example.com",
        "tofu://pair",
        "tofu://pair?link=javascript:alert(1)#tofu-pair=abcdef12",
        "tofu://pair?link=https%3A%2F%2Fuser%3Apass%40host%2F%23tofu-pair%3Dabcdef12",
        "https://home.example/#tofu-pair=short",
        "https://home.example/",
    ] {
        assert!(parse_join_target(bad).is_err(), "expected error for {bad}");
    }
}

#[test]
fn join_html_escapes_server_and_matches_desktop_theme_palette() {
    let target = ParsedJoinTarget {
        pairing_link: "https://srv.test/#tofu-pair=abcdef1234".into(),
        server_url: "https://srv.test/<script>".into(),
        via_candidates: vec!["http://10.0.0.5:15000".into()],
    };
    let zh = render_join_html(DesktopLang::Zh, "0.19.4", &target, "tok1");
    assert!(zh.contains("lang=\"zh-CN\""));
    assert!(zh.contains("<title>Tofu</title>"));
    assert!(zh.contains("name=\"theme-color\" content=\"#F1EADC\""));
    assert!(zh.contains("name=\"theme-color\" content=\"#1C1B18\""));
    assert!(zh.contains("https://srv.test/&lt;script&gt;"));
    assert!(!zh.contains("https://srv.test/<script>"));
    assert!(zh.contains("http://10.0.0.5:15000"));
    assert!(zh.contains("立即融入资源网络"));
}

#[test]
fn join_server_enforces_csrf_and_transitions_to_joined_with_fingerprint() {
    let target = ParsedJoinTarget {
        pairing_link: "https://home.test/#tofu-pair=abcdef1234".into(),
        server_url: "https://home.test".into(),
        via_candidates: vec![],
    };
    let seen_opts = Arc::new(Mutex::new(None::<JoinRequestOptions>));
    let seen_clone = Arc::clone(&seen_opts);
    let exec: JoinExecutor = Arc::new(move |parsed, opts, _cancel| {
        *seen_clone.lock().unwrap() = Some(opts.clone());
        Ok(JoinResult {
            fingerprint: "AB12-CD34".into(),
            label: parsed.server_url.clone(),
            url: parsed.server_url.clone(),
            permissions_applied: opts.preset != CapabilityPreset::ReadOnly,
            permissions_note: (opts.preset == CapabilityPreset::ReadOnly)
                .then(|| "mock warning".into()),
            share_root_applied: opts.share_folder.as_ref().map(|_| true),
            share_root_note: None,
            autostart_applied: opts.enable_autostart,
            autostart_note: None,
            background_started: opts.start_background,
        })
    });
    let mut srv = DesktopJoinServer::start(DesktopLang::En, "0.19.4".into(), target, exec)
        .expect("start join server");
    let addr = srv.addr;
    let csrf = srv.inner.csrf_token.clone();

    let send = |req: &str| -> String {
        let mut s = TcpStream::connect(addr).expect("connect");
        s.write_all(req.as_bytes()).expect("write");
        let mut resp = String::new();
        s.read_to_string(&mut resp).expect("read");
        resp
    };

    // Missing CSRF token must return 403.
    let unauth = send(
        "POST /action HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 17\r\n\r\n{\"action\":\"join\"}",
    );
    assert!(unauth.starts_with("HTTP/1.1 403"), "{unauth}");

    // Oversized body must return 413 Payload Too Large rather than silently truncating.
    let oversized = send(&format!(
        "POST /action HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Tofu-Token: {csrf}\r\nContent-Length: {}\r\n\r\n",
        MAX_JOIN_BODY_BYTES + 1
    ));
    assert!(oversized.starts_with("HTTP/1.1 413"), "{oversized}");

    // Valid CSRF triggers join executor with developer preset + share folder.
    let body = r#"{"action":"join","preset":"developer","shareFolder":"/srv/work","autostart":true,"startBackground":false}"#;
    let ok = send(&format!(
        "POST /action HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Tofu-Token: {csrf}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");

    // Poll /status until phase == "joined".
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut joined = false;
    while Instant::now() < deadline {
        let st = send("GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        if st.contains("\"phase\":\"joined\"") && st.contains("AB12-CD34") {
            joined = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(joined, "join server did not transition to joined state");
    let opts = seen_opts.lock().unwrap().clone().expect("options captured");
    assert_eq!(opts.preset, CapabilityPreset::Developer);
    assert_eq!(opts.share_folder.as_deref(), Some("/srv/work"));
    assert!(opts.enable_autostart);
    assert!(!opts.start_background);

    // Close unblocks wait_until_closed.
    let close_body = r#"{"action":"close"}"#;
    let closed = send(&format!(
        "POST /action HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Tofu-Token: {csrf}\r\nContent-Length: {}\r\n\r\n{close_body}",
        close_body.len()
    ));
    assert!(closed.starts_with("HTTP/1.1 200"), "{closed}");
    srv.wait_until_closed(Duration::from_secs(1));
    srv.shutdown();
}

#[test]
fn capability_presets_use_deny_all_and_never_nonexistent_flags() {
    assert_eq!(
        CapabilityPreset::ReadOnly.set_permissions_args(),
        &[
            "config",
            "set-permissions",
            "--enable",
            "--deny-all",
            "--json"
        ]
    );
    assert_eq!(
        CapabilityPreset::Developer.set_permissions_args(),
        &[
            "config",
            "set-permissions",
            "--enable",
            "--deny-all",
            "--allow-write",
            "--allow-exec",
            "--json"
        ]
    );
    assert_eq!(
        CapabilityPreset::Full.set_permissions_args(),
        &[
            "config",
            "set-permissions",
            "--enable",
            "--allow-all",
            "--json"
        ]
    );
    assert_eq!(
        CapabilityPreset::from_action_payload(&json!({"fullPermissions": false})),
        CapabilityPreset::ReadOnly
    );
    assert_eq!(
        CapabilityPreset::from_action_payload(&json!({"preset": "developer"})),
        CapabilityPreset::Developer
    );
    assert_eq!(
        derive_share_root_name("/home/user/MyProjects"),
        "MyProjects"
    );
    assert_eq!(derive_share_root_name("/"), "shared");
}

#[test]
fn attach_stdin_payload_encodes_pairing_link_for_stdin_not_argv() {
    let link = "https://home.example.com/#tofu-pair=superSecretToken123";
    let raw = build_attach_stdin_payload(link);
    let parsed: Value = serde_json::from_str(&raw).expect("valid JSON stdin payload");
    assert_eq!(parsed["input"], link);
    assert_eq!(parsed["kind"], "computer");
}

#[cfg(unix)]
#[test]
fn cancel_terminates_and_reaps_running_child_without_orphan() {
    let cancel = Arc::new(JoinCancelHandle::default());
    let cancel_bg = Arc::clone(&cancel);
    let worker = std::thread::spawn(move || {
        run_node_json_command_cancellable(Path::new("/bin/sleep"), &["30"], &cancel_bg)
    });
    let wait_started = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wait_started {
        if cancel.active_child.lock().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        cancel.active_child.lock().unwrap().is_some(),
        "child should be tracked while running"
    );
    let t0 = Instant::now();
    cancel.cancel();
    let outcome = worker.join().expect("worker joined");
    assert_eq!(outcome.unwrap_err(), "cancelled");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "cancellation must terminate child promptly"
    );
    assert!(cancel.active_child.lock().unwrap().is_none());
}
