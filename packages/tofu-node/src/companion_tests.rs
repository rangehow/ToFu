use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct MockHttp {
    responses: Mutex<Vec<Result<HttpJsonResponse, String>>>,
    calls: Mutex<Vec<(String, String, Option<Value>)>>,
}

impl MockHttp {
    fn with(responses: Vec<Result<HttpJsonResponse, String>>) -> Self {
        Self {
            responses: Mutex::new(responses),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl CompanionHttp for MockHttp {
    fn request_json(
        &self,
        method: &str,
        url: &str,
        _headers: &[(&str, String)],
        body: Option<&Value>,
        _timeout: Duration,
    ) -> Result<HttpJsonResponse, String> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), url.to_owned(), body.cloned()));
        let mut q = self.responses.lock().unwrap();
        if q.is_empty() {
            Err("no mocked HTTP response".into())
        } else {
            q.remove(0)
        }
    }
}

struct MockCapture {
    clipboard: Result<String, CaptureError>,
    screen: Result<ScreenCapture, CaptureError>,
}

impl CaptureProvider for MockCapture {
    fn read_clipboard(&self) -> Result<String, CaptureError> {
        self.clipboard.clone()
    }
    fn capture_screen(&self, _max_dimension: Option<u32>) -> Result<ScreenCapture, CaptureError> {
        self.screen.clone()
    }
}

#[test]
fn hotkey_spec_parses_normalizes_and_rejects_invalid_combos() {
    let sp = HotkeySpec::parse("ctrl+shift+space").unwrap();
    assert!(sp.ctrl && sp.shift && !sp.alt && !sp.meta);
    assert_eq!(sp.key, "Space");
    assert_eq!(sp.display(), "Ctrl+Shift+Space");

    let f_key = HotkeySpec::parse("Alt+F12").unwrap();
    assert_eq!(f_key.display(), "Alt+F12");

    // Reject missing modifier, missing key, or duplicate keys
    assert!(HotkeySpec::parse("Space").is_err());
    assert!(HotkeySpec::parse("Ctrl+Shift").is_err());
    assert!(HotkeySpec::parse("Ctrl+A+B").is_err());
    assert!(HotkeySpec::parse("").is_err());
}

#[test]
fn local_server_health_restart_and_open_logs_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("logs");
    fs::create_dir_all(&logs).unwrap();
    let mgr_log = logs.join("server-manager.log");
    fs::write(&mgr_log, "boot ok\n").unwrap();

    let cfg = LocalServerConfig {
        server_url: "http://127.0.0.1:15000".into(),
        supervisor_host: "127.0.0.1".into(),
        supervisor_port: 15001,
        project_root: Some(dir.path().to_path_buf()),
        logs_dir: Some(logs.clone()),
    };

    // 1. Healthy server + reachable supervisor
    let http = MockHttp::with(vec![
        Ok(HttpJsonResponse {
            status: 200,
            body: json!({"ok": true, "version": "0.21.0"}),
        }),
        Ok(HttpJsonResponse {
            status: 200,
            body: json!({"running": true, "ready": true, "pid": 4242}),
        }),
        Ok(HttpJsonResponse {
            status: 200,
            body: json!({"ok": true, "message": "restarted"}),
        }),
    ]);
    let ctrl = LocalServerController::with_http(cfg.clone(), http);
    let health = ctrl.probe_health();
    assert_eq!(health.state, ServerHealthState::Running);
    assert!(health.ready && health.manager_reachable);
    assert_eq!(health.version.as_deref(), Some("0.21.0"));
    assert_eq!(health.pid, Some(4242));

    let restart = ctrl.restart_server().unwrap();
    assert!(restart.ok);
    assert_eq!(restart.action, "restart");

    let mut opened: Option<PathBuf> = None;
    let resolved = ctrl
        .open_logs_with(|p| {
            opened = Some(p.to_path_buf());
            Ok(())
        })
        .unwrap();
    assert_eq!(resolved, fs::canonicalize(&mgr_log).unwrap());
    assert_eq!(opened, Some(resolved));

    // 2. Starting state when supervisor says running=true, ready=false
    let starting_http = MockHttp::with(vec![
        Err("connection refused".into()),
        Ok(HttpJsonResponse {
            status: 200,
            body: json!({"running": true, "ready": false, "pid": 99}),
        }),
    ]);
    let starting_ctrl = LocalServerController::with_http(cfg, starting_http);
    let st = starting_ctrl.probe_health();
    assert_eq!(st.state, ServerHealthState::Starting);
    assert!(!st.ready && st.manager_reachable);
}

#[test]
fn companion_update_service_enforces_ed25519_verification_fail_closed() {
    struct ScriptedRunner(Mutex<Vec<UpdateCommandOutput>>);
    impl UpdateRunner for ScriptedRunner {
        fn run_tofu_update(&self, _args: &[String]) -> Result<UpdateCommandOutput, String> {
            Ok(self.0.lock().unwrap().remove(0))
        }
    }

    // Rejects unsigned response when allow_unsigned == false
    let svc_fail = CompanionUpdateService::with_runner(ScriptedRunner(Mutex::new(vec![
        UpdateCommandOutput {
            exit_code: 0,
            stdout: json!({
                "ok": true,
                "currentVersion": "0.20.0",
                "latestVersion": "0.21.0",
                "tag": "v0.21.0",
                "channel": "stable",
                "updateAvailable": true,
                "strategy": "full_release",
                "requiresRestart": true,
                "signatureVerified": false,
                "summary": "unsigned"
            })
            .to_string(),
            stderr: String::new(),
        },
    ])));
    let err = svc_fail
        .check(&CompanionUpdateRequest::default())
        .unwrap_err();
    assert!(err.contains("Ed25519"), "{err}");

    // Accepts verified Ed25519 check and apply
    let svc_ok = CompanionUpdateService::with_runner(ScriptedRunner(Mutex::new(vec![
        UpdateCommandOutput {
            exit_code: 0,
            stdout: json!({
                "ok": true,
                "currentVersion": "0.20.0",
                "latestVersion": "0.21.0",
                "tag": "v0.21.0",
                "channel": "stable",
                "updateAvailable": true,
                "strategy": "frontend_only",
                "requiresRestart": false,
                "signatureVerified": true,
                "verifiedKeyId": "tofu-prod-2026",
                "summary": "Fast UI-only update available"
            })
            .to_string(),
            stderr: String::new(),
        },
        UpdateCommandOutput {
            exit_code: 0,
            stdout: json!({
                "ok": true,
                "changed": true,
                "stagedOnly": false,
                "strategy": "frontend_only",
                "requiresRestart": false,
                "toVersion": "0.21.0",
                "summary": "Updated UI assets"
            })
            .to_string(),
            stderr: String::new(),
        },
    ])));
    let check = svc_ok.check(&CompanionUpdateRequest::default()).unwrap();
    assert!(check.update_available && check.signature_verified);
    assert_eq!(check.verified_key_id.as_deref(), Some("tofu-prod-2026"));

    let applied = svc_ok.apply(&CompanionUpdateRequest::default()).unwrap();
    assert!(applied.changed && !applied.requires_restart);
    assert_eq!(applied.to_version.as_deref(), Some("0.21.0"));
}

#[test]
fn quick_ask_clipboard_and_screen_capture_bridge_and_headless_fallback() {
    // 1. Prompt, clipboard, and screen capture success paths
    let http = MockHttp::with(vec![
        Ok(HttpJsonResponse {
            status: 200,
            body: json!({"data": {"convId": "conv-qa-1"}}),
        }),
        Ok(HttpJsonResponse {
            status: 200,
            body: json!({"data": {"convId": "conv-clip-2"}}),
        }),
        Ok(HttpJsonResponse {
            status: 200,
            body: json!({"data": {"id": "img-99"}}),
        }),
        Ok(HttpJsonResponse {
            status: 200,
            body: json!({"data": {"convId": "conv-scr-3"}}),
        }),
    ]);
    let capture = MockCapture {
        clipboard: Ok("fn hello() { println!(\"hi\"); }".into()),
        screen: Ok(ScreenCapture {
            width: 1280,
            height: 720,
            format: "jpeg".into(),
            base64: "AAAA".into(),
            size_bytes: 1024,
        }),
    };
    let bridge =
        QuickAskBridge::with_ports("http://127.0.0.1:15000", Some("tok".into()), http, capture);

    let r1 = bridge.ask_prompt("Explain shadow git", None).unwrap();
    assert_eq!(r1.conversation_id, "conv-qa-1");
    assert_eq!(r1.chat_url, "http://127.0.0.1:15000/?conv=conv-qa-1");

    let r2 = bridge
        .clipboard_to_chat(Some("Review this Rust code"), None)
        .unwrap();
    assert_eq!(r2.conversation_id, "conv-clip-2");
    assert_eq!(r2.mode, "clipboard_to_chat");

    let r3 = bridge
        .screen_to_chat(Some("What error is on screen?"), None, Some(1280))
        .unwrap();
    assert_eq!(r3.conversation_id, "conv-scr-3");
    assert!(r3.attachment_attached);

    // 2. Headless fallback returns typed HeadlessFallback error without panicking
    let headless_bridge = QuickAskBridge::with_ports(
        "http://127.0.0.1:15000",
        None,
        MockHttp::default(),
        MockCapture {
            clipboard: Err(CaptureError::HeadlessUnavailable(
                "DISPLAY is not set".into(),
            )),
            screen: Err(CaptureError::HeadlessUnavailable(
                "DISPLAY is not set".into(),
            )),
        },
    );
    assert!(matches!(
        headless_bridge.clipboard_to_chat(None, None),
        Err(QuickAskError::HeadlessFallback {
            source: "clipboard",
            ..
        })
    ));
    assert!(matches!(
        headless_bridge.screen_to_chat(None, None, None),
        Err(QuickAskError::HeadlessFallback {
            source: "screen",
            ..
        })
    ));

    // 3. Unauthorized server response maps to QuickAskError::Unauthorized
    let unauth_bridge = QuickAskBridge::with_ports(
        "http://127.0.0.1:15000",
        None,
        MockHttp::with(vec![Ok(HttpJsonResponse {
            status: 401,
            body: json!({"detail": "Authentication required"}),
        })]),
        MockCapture {
            clipboard: Ok("x".into()),
            screen: Err(CaptureError::Empty("".into())),
        },
    );
    assert!(matches!(
        unauth_bridge.ask_prompt("hi", None),
        Err(QuickAskError::Unauthorized(_))
    ));
}

#[cfg(unix)]
#[test]
fn w30_read_local_first_run_token_rejects_symlink_fifo_and_oversized() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let token_path = data_dir.join("first_run_token.txt");

    let real = dir.path().join("real.txt");
    fs::write(&real, "secret-token\n").unwrap();
    std::os::unix::fs::symlink(&real, &token_path).unwrap();
    assert_eq!(read_local_first_run_token_in(&data_dir), None);
    fs::remove_file(&token_path).unwrap();

    assert!(Command::new("mkfifo")
        .arg(&token_path)
        .status()
        .unwrap()
        .success());
    let data_clone = data_dir.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(read_local_first_run_token_in(&data_clone));
    });
    let tok = match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(v) => v,
        Err(_) => {
            let _ = fs::OpenOptions::new().write(true).open(&token_path);
            let _ = handle.join();
            panic!("read_local_first_run_token_in blocked on FIFO");
        }
    };
    handle.join().unwrap();
    assert_eq!(tok, None);
    fs::remove_file(&token_path).unwrap();

    let limit = crate::contract::limit("stream_bytes_floor");
    fs::write(&token_path, vec![b'a'; limit + 1]).unwrap();
    assert_eq!(read_local_first_run_token_in(&data_dir), None);

    fs::write(&token_path, "valid-token\n").unwrap();
    assert_eq!(
        read_local_first_run_token_in(&data_dir).as_deref(),
        Some("valid-token")
    );
}

#[cfg(unix)]
#[test]
fn w30_run_tofu_update_caps_and_drains_streams_with_no_timeout() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let fake_bin = dir.path().join("fake-tofu");
    let limit = crate::contract::limit("stream_bytes_floor");
    let chunks = (limit / 65_536) + 2;
    fs::write(
        &fake_bin,
        format!(
            "#!/bin/sh\ncat >/dev/null\ndd if=/dev/zero bs=65536 count={chunks} >&2 2>/dev/null\ndd if=/dev/zero bs=65536 count={chunks} 2>/dev/null\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let runner = TofuCliUpdateRunner::new(Some(fake_bin));
    let out = runner.run_tofu_update(&["check".into()]).unwrap();
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.stdout.len(), limit);
    assert_eq!(out.stderr.len(), limit);
}

#[test]
fn quick_ask_bridge_gates_first_run_token_to_loopback_urls_and_reads_conv_id() {
    assert!(tofu_contracts::net::is_loopback_url(
        "http://127.0.0.1:15000"
    ));
    assert!(tofu_contracts::net::is_loopback_url(
        "http://localhost:15000"
    ));
    assert!(!tofu_contracts::net::is_loopback_url("https://example.com"));
    assert!(!tofu_contracts::net::is_loopback_url(
        "http://10.0.0.5:15000"
    ));

    // Verify canonical snake_case `conv_id` returned by POST /api/v4/conversations is extracted.
    let http = MockHttp::with(vec![Ok(HttpJsonResponse {
        status: 200,
        body: json!({"data": {"conv_id": "conv-snake-1"}}),
    })]);
    let bridge = QuickAskBridge::with_ports(
        "http://127.0.0.1:15000",
        Some("tok".into()),
        http,
        MockCapture {
            clipboard: Err(CaptureError::Empty(String::new())),
            screen: Err(CaptureError::Empty(String::new())),
        },
    );
    let res = bridge.ask_prompt("hello", None).unwrap();
    assert_eq!(res.conversation_id, "conv-snake-1");
}
