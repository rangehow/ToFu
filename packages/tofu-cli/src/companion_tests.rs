use super::*;
use std::collections::BTreeMap;
use std::sync::Mutex;
use tempfile::TempDir;

#[derive(Default)]
struct InMemoryRegistryStore {
    entries: Mutex<BTreeMap<(String, String), String>>,
}

impl WindowsRegistryStore for InMemoryRegistryStore {
    fn get_value(&self, key: &str, name: &str) -> Result<Option<String>, String> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(&(key.to_owned(), name.to_owned()))
            .cloned())
    }

    fn set_value(&self, key: &str, name: &str, data: &str) -> Result<(), String> {
        self.entries
            .lock()
            .unwrap()
            .insert((key.to_owned(), name.to_owned()), data.to_owned());
        Ok(())
    }

    fn delete_value(&self, key: &str, name: &str) -> Result<(), String> {
        self.entries
            .lock()
            .unwrap()
            .remove(&(key.to_owned(), name.to_owned()));
        Ok(())
    }
}

struct MockHttp {
    handler: Box<
        dyn Fn(&str, &str, &[(&str, String)], Option<&Value>) -> Result<HttpJsonResponse, String>
            + Send
            + Sync,
    >,
}

impl CompanionHttp for MockHttp {
    fn request_json(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&Value>,
        _timeout: Duration,
    ) -> Result<HttpJsonResponse, String> {
        (self.handler)(method, url, headers, body)
    }
}

struct MockCapture {
    clipboard: Result<String, CaptureError>,
    screen: Result<Vec<u8>, CaptureError>,
}

impl CaptureProvider for MockCapture {
    fn read_clipboard_text(&self) -> Result<String, CaptureError> {
        self.clipboard.clone()
    }

    fn capture_screen_png(&self) -> Result<Vec<u8>, CaptureError> {
        self.screen.clone()
    }
}

fn sample_spec(root: &Path) -> AutostartSpec {
    AutostartSpec {
        executable: root.join("bin/tofu-node"),
        args: vec![
            "--tray".into(),
            "--local-server".into(),
            "http://127.0.0.1:15000".into(),
        ],
        working_dir: Some(root.to_path_buf()),
    }
}

#[test]
fn file_autostart_backend_rejects_windows_registry_kind_without_panicking() {
    let tmp = TempDir::new().unwrap();
    let backend = FileAutostartBackend {
        home_dir: tmp.path().to_path_buf(),
        kind: AutostartKind::WindowsRegistryRun,
    };
    assert!(backend.entry_path().is_err());
    assert!(backend.status().is_err());
    assert!(backend.enable(&sample_spec(tmp.path())).is_err());
    assert!(backend.disable().is_err());
}

#[test]
fn autostart_backends_manage_linux_desktop_systemd_macos_and_windows_registry_in_isolation() {
    let tmp = TempDir::new().unwrap();
    let spec = sample_spec(tmp.path());

    // 1. Linux XDG .desktop
    let linux_desktop =
        FileAutostartBackend::new(tmp.path().to_path_buf(), AutostartKind::LinuxDesktop).unwrap();
    assert!(!linux_desktop.status().unwrap().enabled);
    let enabled = linux_desktop.enable(&spec).unwrap();
    assert!(enabled.enabled);
    let desktop_text = fs::read_to_string(linux_desktop.entry_path().unwrap()).unwrap();
    assert!(desktop_text.contains("[Desktop Entry]"));
    assert!(desktop_text.contains("--tray"));
    assert!(!linux_desktop.disable().unwrap().enabled);

    // 2. Linux systemd user unit + default.target.wants symlink
    let linux_systemd =
        FileAutostartBackend::new(tmp.path().to_path_buf(), AutostartKind::LinuxSystemdUser)
            .unwrap();
    assert!(!linux_systemd.status().unwrap().enabled);
    let enabled = linux_systemd.enable(&spec).unwrap();
    assert!(enabled.enabled);
    let unit_text = fs::read_to_string(linux_systemd.entry_path().unwrap()).unwrap();
    assert!(unit_text.contains("[Service]"));
    assert!(unit_text.contains("ExecStart="));
    assert!(linux_systemd.systemd_wants_symlink_path().exists());
    assert!(!linux_systemd.disable().unwrap().enabled);
    assert!(!linux_systemd.entry_path().unwrap().exists());

    // 3. macOS LaunchAgent plist
    let macos =
        FileAutostartBackend::new(tmp.path().to_path_buf(), AutostartKind::MacOsLaunchAgent)
            .unwrap();
    assert!(!macos.status().unwrap().enabled);
    let enabled = macos.enable(&spec).unwrap();
    assert!(enabled.enabled);
    let plist = fs::read_to_string(macos.entry_path().unwrap()).unwrap();
    assert!(plist.contains(MACOS_LAUNCH_AGENT_LABEL));
    assert!(plist.contains("<key>RunAtLoad</key>"));
    assert!(!macos.disable().unwrap().enabled);

    // 4. Windows Registry HKCU Run key (in-memory mock store)
    let win = WindowsRegistryAutostartBackend::new(InMemoryRegistryStore::default());
    assert!(!win.status().unwrap().enabled);
    let enabled = win.enable(&spec).unwrap();
    assert!(enabled.enabled);
    assert!(enabled.location.contains(WINDOWS_RUN_VALUE));
    assert!(!win.disable().unwrap().enabled);
}

#[test]
fn local_server_controller_probes_health_restarts_and_opens_logs_with_headless_fallback() {
    let tmp = TempDir::new().unwrap();
    let logs_dir = tmp.path().join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    let log_file = logs_dir.join("server-manager.log");
    fs::write(&log_file, "line 1\nline 2\nline 3\n").unwrap();

    let cfg = CompanionServerConfig {
        project: tmp.path().to_path_buf(),
        server_url: "http://127.0.0.1:15000".into(),
        supervisor_host: "127.0.0.1".into(),
        supervisor_port: 15001,
        data_dir: tmp.path().join("data"),
        logs_dir,
        api_token: Some("tok-123".into()),
    };

    let http = MockHttp {
        handler: Box::new(|method, url, _headers, _body| {
            if method == "GET" && url.ends_with("/status") {
                Ok(HttpJsonResponse {
                    status: 200,
                    body: json!({ "running": true, "observed": "running", "pid": 4242, "version": "0.21.0" }),
                })
            } else if method == "GET" && url.ends_with("/api/health") {
                Ok(HttpJsonResponse {
                    status: 200,
                    body: json!({ "status": "ok", "version": "0.21.0" }),
                })
            } else if method == "POST" && url.ends_with("/restart") {
                Ok(HttpJsonResponse {
                    status: 200,
                    body: json!({ "ok": true, "restarted": true }),
                })
            } else {
                Err(format!("unexpected request {method} {url}"))
            }
        }),
    };

    let ctl = LocalServerController::with_http(cfg, http);
    let health = ctl.probe_health();
    assert_eq!(health.state, LocalServerState::Running);
    assert!(health.ready);
    assert!(health.manager_reachable);
    assert_eq!(health.pid, Some(4242));

    let restarted = ctl.restart().expect("restart succeeds");
    assert_eq!(restarted["ok"], json!(true));

    let (resolved, tail) = ctl.tail_log_lines(2).expect("tail logs");
    assert_eq!(resolved, log_file);
    assert_eq!(tail, vec!["line 2".to_owned(), "line 3".to_owned()]);

    let opened_headless = ctl
        .open_logs_with(|_| Err("no DISPLAY".into()))
        .expect("headless open returns graceful fallback");
    assert_eq!(opened_headless["headlessFallback"], json!(true));
    assert_eq!(opened_headless["opened"], json!(false));
}

#[test]
fn quick_ask_clipboard_and_screen_bridge_work_and_degrade_cleanly_when_headless() {
    let tmp = TempDir::new().unwrap();
    let cfg = CompanionServerConfig {
        project: tmp.path().to_path_buf(),
        server_url: "http://127.0.0.1:15000".into(),
        supervisor_host: "127.0.0.1".into(),
        supervisor_port: 15001,
        data_dir: tmp.path().join("data"),
        logs_dir: tmp.path().join("logs"),
        api_token: Some("secret-bearer".into()),
    };

    let recorded: std::sync::Arc<Mutex<Vec<(String, String, Value)>>> =
        std::sync::Arc::new(Mutex::new(Vec::new()));
    let rec_clone = recorded.clone();
    let http = MockHttp {
        handler: Box::new(move |method, url, headers, body| {
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| *k == "Authorization" && v == "Bearer secret-bearer"),
                "must attach bearer token"
            );
            rec_clone.lock().unwrap().push((
                method.to_owned(),
                url.to_owned(),
                body.cloned().unwrap_or(Value::Null),
            ));
            Ok(HttpJsonResponse {
                status: 201,
                body: json!({ "data": { "id": "conv-quick-1" } }),
            })
        }),
    };

    let capture = MockCapture {
        clipboard: Ok("fn hello() {}".into()),
        screen: Ok(vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a]),
    };
    let bridge = QuickAskBridge::with_deps(cfg.clone(), http, capture);

    let clip_res = bridge
        .clipboard_to_chat(None, Some("Explain this Rust function"))
        .expect("clipboard-to-chat succeeds");
    assert!(clip_res.ok);
    assert!(!clip_res.headless_fallback);
    assert_eq!(clip_res.conversation_id.as_deref(), Some("conv-quick-1"));

    let screen_res = bridge
        .screen_to_chat(Some("conv-existing"), Some("What error is shown?"))
        .expect("screen-to-chat succeeds");
    assert!(screen_res.ok);
    assert_eq!(screen_res.conversation_id.as_deref(), Some("conv-existing"));

    let calls = recorded.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].1.ends_with("/api/v4/conversations"));
    assert!(calls[0].2["initialMessage"]
        .as_str()
        .unwrap()
        .contains("fn hello() {}"));
    assert!(calls[1]
        .1
        .ends_with("/api/v4/conversations/conv-existing/intervene"));
    assert!(calls[1].2["attachments"][0]["dataUrl"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

    // Headless fallback returns structured non-crashing outcome instead of erroring blindly.
    let headless_bridge = QuickAskBridge::with_deps(
        cfg.clone(),
        MockHttp {
            handler: Box::new(|_, _, _, _| panic!("HTTP must not be called on headless capture")),
        },
        MockCapture {
            clipboard: Err(CaptureError::HeadlessUnavailable("no DISPLAY".into())),
            screen: Err(CaptureError::HeadlessUnavailable("no DISPLAY".into())),
        },
    );
    let clip_headless = headless_bridge.clipboard_to_chat(None, None).unwrap();
    assert!(!clip_headless.ok);
    assert!(clip_headless.headless_fallback);
    let screen_headless = headless_bridge.screen_to_chat(None, None).unwrap();
    assert!(!screen_headless.ok);
    assert!(screen_headless.headless_fallback);

    // Non-loopback URL without token fails closed (default-deny authz).
    let remote_cfg = CompanionServerConfig {
        server_url: "https://tofu.example.com".into(),
        api_token: None,
        ..cfg
    };
    let remote_bridge = QuickAskBridge::with_deps(
        remote_cfg,
        MockHttp {
            handler: Box::new(|_, _, _, _| panic!("must refuse unauthenticated remote send")),
        },
        MockCapture {
            clipboard: Ok("x".into()),
            screen: Ok(vec![1]),
        },
    );
    assert!(remote_bridge.send_prompt("hi", None, None, None).is_err());
}

#[test]
fn hotkey_parser_and_base64_encoder_behave_deterministically() {
    let parsed = HotkeySpec::parse("cmd+shift+space").expect("valid hotkey");
    assert_eq!(parsed.canonical_string(), "Shift+Super+Space");
    assert!(HotkeySpec::parse("Space").is_err());
    assert!(HotkeySpec::parse("Ctrl+Alt").is_err());
    assert!(HotkeySpec::parse("").is_err());

    assert_eq!(encode_base64(b""), "");
    assert_eq!(encode_base64(b"f"), "Zg==");
    assert_eq!(encode_base64(b"fo"), "Zm8=");
    assert_eq!(encode_base64(b"foo"), "Zm9v");
    assert_eq!(encode_base64(b"tofu"), "dG9mdQ==");
}

#[test]
fn read_bounded_file_nofollow_rejects_symlink_and_oversize() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file_path = dir.path().join("shot.png");
    fs::write(&file_path, b"abcdef").expect("write");

    let exact = read_bounded_file_nofollow(&file_path, 6).expect("exact limit reads");
    assert_eq!(exact, b"abcdef");

    let over = read_bounded_file_nofollow(&file_path, 5).unwrap_err();
    assert!(over.contains("exceeds"), "{over}");

    #[cfg(unix)]
    {
        let link_path = dir.path().join("link.png");
        std::os::unix::fs::symlink(&file_path, &link_path).expect("symlink");
        let sym_err = read_bounded_file_nofollow(&link_path, 64).unwrap_err();
        assert!(sym_err.contains("symlink"), "{sym_err}");

        let dir_err = read_bounded_file_nofollow(dir.path(), 64).unwrap_err();
        assert!(
            dir_err.contains("non-regular") || dir_err.contains("open"),
            "{dir_err}"
        );
    }
}

#[cfg(unix)]
#[test]
fn w28_open_regular_nofollow_rejects_symlink_dir_and_fifo() {
    use std::sync::mpsc;

    let dir = tempfile::tempdir().expect("tempdir");
    let regular = dir.path().join("ok.log");
    fs::write(&regular, b"hello").expect("write");
    let mut content = String::new();
    open_regular_nofollow(&regular)
        .expect("regular file opens")
        .read_to_string(&mut content)
        .expect("read");
    assert_eq!(content, "hello");

    let link = dir.path().join("link.log");
    std::os::unix::fs::symlink(&regular, &link).expect("symlink");
    let sym_err = open_regular_nofollow(&link).unwrap_err();
    assert!(sym_err.to_string().contains("symlink"), "{sym_err}");

    let dir_err = open_regular_nofollow(dir.path()).unwrap_err();
    assert!(dir_err.to_string().contains("non-regular"), "{dir_err}");

    let fifo = dir.path().join("pipe.log");
    let status = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");
    let fifo_clone = fifo.clone();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(open_regular_nofollow(&fifo_clone).map_err(|e| e.to_string()));
    });
    let res = match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(val) => val,
        Err(_) => {
            let _ = fs::OpenOptions::new().write(true).open(&fifo);
            let _ = handle.join();
            panic!("open_regular_nofollow blocked on FIFO");
        }
    };
    handle.join().unwrap();
    let fifo_err = res.unwrap_err();
    assert!(fifo_err.contains("non-regular"), "{fifo_err}");

    let bounded_err = read_bounded_file_nofollow(&fifo, 64).unwrap_err();
    assert!(bounded_err.contains("non-regular"), "{bounded_err}");
}
