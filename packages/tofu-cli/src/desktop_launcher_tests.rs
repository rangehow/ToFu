use super::*;

#[test]
fn desktop_names_are_detected_without_capturing_the_cli() {
    assert!(invoked_as_desktop("/opt/Tofu/Tofu"));
    assert!(invoked_as_desktop("tofu-desktop"));
    assert!(invoked_as_desktop(r"C:\Program Files\Tofu\Tofu.exe"));
    assert!(invoked_as_desktop(r"C:\Tofu\Tofu.EXE"));
    assert!(invoked_as_desktop(r"C:\Tofu\TOFU-DESKTOP.EXE"));
    assert!(!invoked_as_desktop("/usr/local/bin/tofu"));
    assert!(!invoked_as_desktop("tofu.exe"));
    assert!(!invoked_as_desktop(r"C:\Tofu\bin\tofu.exe"));
}

#[test]
fn single_instance_lock_publishes_url_and_blocks_second_launcher() {
    let root = std::env::temp_dir().join(format!(
        "tofu-desktop-instance-lock-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create root");

    let first = match try_acquire_desktop_instance(&root).expect("first acquire") {
        DesktopInstanceState::Acquired(lock) => lock,
        DesktopInstanceState::AlreadyRunning { .. } => panic!("expected first acquire"),
    };
    first.publish_url("http://127.0.0.1:15000");

    match try_acquire_desktop_instance(&root).expect("second acquire") {
        DesktopInstanceState::AlreadyRunning { url } => {
            assert_eq!(url.as_deref(), Some("http://127.0.0.1:15000"));
        }
        DesktopInstanceState::Acquired(_) => panic!("second acquire should see lock busy"),
    }

    assert_eq!(
        parse_loopback_url_addr("http://127.0.0.1:15000"),
        Some(SocketAddr::from(([127, 0, 0, 1], 15000)))
    );
    assert_eq!(
        parse_loopback_url_addr("http://localhost:15000/chat"),
        Some(SocketAddr::from(([127, 0, 0, 1], 15000)))
    );
    assert_eq!(parse_loopback_url_addr("https://example.com:443"), None);

    drop(first);
    assert!(!root.join("data/.desktop-launcher.url").exists());
    match try_acquire_desktop_instance(&root).expect("re-acquire after drop") {
        DesktopInstanceState::Acquired(_) => {}
        DesktopInstanceState::AlreadyRunning { .. } => {
            panic!("lock should be released after drop")
        }
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn executable_suffix_is_discovered_explicitly() {
    let directory = std::env::temp_dir().join(format!(
        "tofu-desktop-suffix-test-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("clean prior dir");
    }
    fs::create_dir_all(&directory).expect("create dir");
    let base = directory.join("tool");
    fs::write(directory.join("tool.exe"), b"fixture").expect("write exe fixture");
    assert_eq!(
        existing_binary_with_suffix(base.clone(), ".exe"),
        Some(directory.join("tool.exe"))
    );
    assert_eq!(existing_binary_with_suffix(base, ""), None);
    fs::remove_dir_all(&directory).expect("remove dir");
}

#[test]
fn parse_args_validates_flags_values_and_reports_exact_diagnostics() {
    let s = |items: &[&str]| -> Vec<String> { items.iter().map(|v| (*v).to_owned()).collect() };

    assert_eq!(
        parse_args(&s(&["--port", "0"])).unwrap_err(),
        "--port must be between 1 and 65535"
    );
    assert_eq!(
        parse_args(&s(&["--port", "70000"])).unwrap_err(),
        "invalid --port `70000`"
    );
    assert_eq!(
        parse_args(&s(&["--port", "abc"])).unwrap_err(),
        "invalid --port `abc`"
    );
    for flag in ["--port", "--project", "--manager", "--node"] {
        assert_eq!(
            parse_args(&s(&[flag])).unwrap_err(),
            format!("{flag} requires a value")
        );
    }
    assert_eq!(
        parse_args(&s(&["--bogus"])).unwrap_err(),
        "unknown argument `--bogus`"
    );
    assert!(parse_args(&s(&["--help"])).unwrap().is_none());
    assert!(parse_args(&s(&["-h"])).unwrap().is_none());

    let parsed = parse_args(&s(&[
        "--project",
        "/tmp/app-root",
        "--port",
        "18420",
        "--browser-tab",
        "--no-browser",
        "--no-tray",
        "--stop",
        "--manager",
        "/opt/tofu-manager",
        "--node",
        "/opt/tofu-node",
    ]))
    .expect("valid flags parse")
    .expect("non-help returns options");
    assert_eq!(parsed.project, PathBuf::from("/tmp/app-root"));
    assert_eq!(parsed.port, Some(18420));
    assert!(parsed.browser_tab);
    assert!(!parsed.open_browser);
    assert!(!parsed.tray);
    assert!(parsed.stop);
    assert_eq!(parsed.manager, Some(PathBuf::from("/opt/tofu-manager")));
    assert_eq!(parsed.node, Some(PathBuf::from("/opt/tofu-node")));

    let joined_flag = parse_args(&s(&[
        "--join",
        "tofu://pair?link=https%3A%2F%2Fh%2F%23tofu-pair%3Dabcdef12",
    ]))
    .expect("--join parses")
    .expect("options");
    assert_eq!(
        joined_flag.join.as_deref(),
        Some("tofu://pair?link=https%3A%2F%2Fh%2F%23tofu-pair%3Dabcdef12")
    );
    let joined_pos = parse_args(&s(&[
        "tofu://pair?link=https%3A%2F%2Fh%2F%23tofu-pair%3Dabcdef12",
    ]))
    .expect("positional tofu:// URI parses")
    .expect("options");
    assert_eq!(joined_pos.join, joined_flag.join);
}

#[test]
fn app_root_and_binary_discovery_follow_precedence_and_fail_closed() {
    let root = std::env::temp_dir().join(format!(
        "tofu-desktop-root-test-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    if root.exists() {
        fs::remove_dir_all(&root).expect("clean prior root");
    }
    fs::create_dir_all(root.join("nested/sub")).expect("create nested");
    assert!(!looks_like_app_root(&root));
    // Scratch can itself live inside a checkout. Exercise both a finite miss
    // and the real walk through the fixture to its enclosing ancestors.
    let nested = root.join("nested/sub");
    assert_eq!(
        checkout_in(nested.ancestors().take_while(|p| p.starts_with(&root))),
        None
    );
    assert_eq!(
        find_checkout_upward(&nested),
        find_checkout_upward(root.parent().unwrap())
    );

    // Source checkout requires both Cargo.toml and packages/tofu-server/Cargo.toml.
    fs::write(root.join("Cargo.toml"), "[workspace]\n").expect("write root Cargo.toml");
    assert!(!looks_like_app_root(&root));
    fs::create_dir_all(root.join("packages/tofu-server")).expect("create server crate dir");
    fs::write(
        root.join("packages/tofu-server/Cargo.toml"),
        "[package]\nname = \"tofu-server\"\n",
    )
    .expect("write server Cargo.toml");
    assert!(looks_like_app_root(&root));
    assert_eq!(
        find_checkout_upward(&root.join("nested/sub")),
        Some(fs::canonicalize(&root).expect("canonical root"))
    );

    // Packaged release marker recognition.
    let packaged = root.join("packaged");
    fs::create_dir_all(packaged.join("static/vite")).expect("create vite dir");
    fs::write(packaged.join("VERSION"), "1.0.0\n").expect("write VERSION");
    assert!(!looks_like_app_root(&packaged));
    fs::write(packaged.join("static/vite/manifest.json"), "{}").expect("write manifest");
    assert!(looks_like_app_root(&packaged));

    // Explicit missing binary fails closed instead of falling back to project paths.
    let debug_bin = root.join("target/debug/tofu-manager");
    fs::create_dir_all(debug_bin.parent().unwrap()).expect("create debug dir");
    fs::write(&debug_bin, b"debug").expect("write debug bin");
    assert_eq!(
        sibling_binary("tofu-manager", Some(root.join("does-not-exist"))),
        None
    );

    // Discovery prefers current/bin > bin > target/release > target/debug.
    let release_bin = root.join("target/release/tofu-manager");
    fs::create_dir_all(release_bin.parent().unwrap()).expect("create release dir");
    fs::write(&release_bin, b"release").expect("write release bin");
    let current_bin = root.join("current/bin/tofu-manager");
    fs::create_dir_all(current_bin.parent().unwrap()).expect("create current/bin dir");
    fs::write(&current_bin, b"current").expect("write current bin");
    assert_eq!(
        discover_from_project(&root, "tofu-manager", Some(release_bin.clone())),
        Some(release_bin.clone())
    );

    fs::remove_dir_all(&root).expect("remove root");
}

#[test]
fn free_loopback_port_skips_occupied_and_excluded_ports_and_auto_switches_app_port() {
    let occupied = TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
    let busy_port = occupied.local_addr().expect("busy addr").port();
    assert!(!port_is_available(busy_port));

    let chosen = free_loopback_port(busy_port);
    assert_ne!(chosen, busy_port, "must skip already-occupied port");

    // Default (non-explicit) resolution auto-switches cleanly instead of failing.
    let auto = resolve_app_port(None, busy_port, &[]).expect("auto-switch succeeds");
    match auto {
        PortResolution::AutoSwitched {
            requested,
            selected,
        } => {
            assert_eq!(requested, busy_port);
            assert_ne!(selected, busy_port);
            assert!(port_is_available(selected));
        }
        other => panic!("expected AutoSwitched, got {other:?}"),
    }

    // Manager port selection must exclude the chosen app port.
    let app_port = auto.port();
    let manager_port = free_loopback_port_excluding(app_port, &[app_port]);
    assert_ne!(
        manager_port, app_port,
        "manager_port must not collide with app_port"
    );

    // Explicit `--port` still fails closed with actionable conflict detail.
    let explicit_err = resolve_app_port(Some(busy_port), busy_port, &[]).unwrap_err();
    assert!(
        desktop_shell::is_port_conflict_message(&explicit_err),
        "unexpected explicit error: {explicit_err}"
    );
    drop(occupied);
}

#[test]
fn manager_and_application_probes_resolve_url_and_surface_errors() {
    use std::io::{Read, Write};

    let project = std::env::temp_dir().join(format!(
        "tofu-desktop-http-test-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    if project.exists() {
        fs::remove_dir_all(&project).expect("clean prior dir");
    }
    fs::create_dir_all(&project).expect("create project dir");
    let project_str = project.to_string_lossy().into_owned();

    // Loopback fake manager serving /health, /start, and /status.
    let worker_log = project.join("server-console.log");
    fs::write(
        &worker_log,
        "booting...\ntofu-server: bind failed: permission denied\n",
    )
    .expect("write worker log");
    let worker_log_str = worker_log.to_string_lossy().into_owned();
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake manager");
    let port = listener.local_addr().expect("fake manager addr").port();
    let project_for_srv = project_str.clone();
    let handle = std::thread::spawn(move || {
        for response_body in [
            (200u16, json!({"ok": true, "projects": [project_for_srv]})),
            (
                200u16,
                json!({"ok": true, "alreadyRunning": true, "port": 19555}),
            ),
            (409u16, json!({"ok": false, "message": "worker port busy"})),
            (
                200u16,
                json!({
                    "ok": true,
                    "running": true,
                    "observed": "running",
                    "ready": true,
                    "applicationUrl": "http://127.0.0.1:19444"
                }),
            ),
            (
                200u16,
                json!({
                    "ok": true,
                    "running": true,
                    "observed": "running",
                    "ready": true,
                    "applicationUrl": ""
                }),
            ),
            (
                200u16,
                json!({
                    "ok": true,
                    "running": false,
                    "observed": "crashloop",
                    "ready": false,
                    "lastError": "worker crashed on startup"
                }),
            ),
            (
                200u16,
                json!({
                    "ok": true,
                    "running": false,
                    "observed": "degraded",
                    "ready": false,
                    "worker": {"pid": 777},
                    "lastWorkerProcessExit": {"pid": 777, "exitCode": 2, "source": "status_try_wait"},
                    "lastError": "worker process exited during startup (exit code 2)",
                    "workerLog": worker_log_str
                }),
            ),
            (
                403u16,
                json!({"ok": false, "error": "projectPath not in allow-list"}),
            ),
        ] {
            use std::io::{BufRead, BufReader};
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(&mut stream);
            let mut req_line = String::new();
            assert!(reader.read_line(&mut req_line).expect("read request line") > 0);
            let mut content_length: usize = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("read header line");
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, value)) = trimmed.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().expect("valid content-length");
                    }
                }
            }
            if content_length > 0 {
                let mut body_buf = vec![0u8; content_length];
                reader.read_exact(&mut body_buf).expect("read request body");
            }
            let body = response_body.1.to_string();
            let reply = format!(
                "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                response_body.0,
                body.len()
            );
            stream.write_all(reply.as_bytes()).expect("write reply");
            stream.flush().expect("flush reply");
        }
    });

    let mut live_child = Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn live child");
    wait_for_manager(&mut live_child, "127.0.0.1", port, &project)
        .expect("manager health check succeeds");
    let adopted = start_worker("127.0.0.1", port, &project, 18000).expect("start_worker succeeds");
    assert!(adopted.already_running);
    assert_eq!(adopted.port, Some(19555));
    let err = start_worker("127.0.0.1", port, &project, 18000).unwrap_err();
    assert_eq!(err, "worker port busy");

    // Explicit applicationUrl wins over app_port fallback.
    let explicit_url =
        wait_for_application(&mut live_child, "127.0.0.1", port, 18000, &project, None)
            .expect("explicit applicationUrl resolves");
    assert_eq!(explicit_url, "http://127.0.0.1:19444");

    // Empty applicationUrl falls back to http://{host}:{app_port}.
    let fallback_url =
        wait_for_application(&mut live_child, "127.0.0.1", port, 18000, &project, None)
            .expect("fallback applicationUrl resolves");
    assert_eq!(fallback_url, "http://127.0.0.1:18000");

    // Terminal crashloop state fails fast with exact lastError instead of waiting 120s.
    let crash_err = wait_for_application(&mut live_child, "127.0.0.1", port, 18000, &project, None)
        .unwrap_err();
    assert_eq!(crash_err, "worker crashed on startup");

    // Non-zero worker exit attaches the exact stderr tail from workerLog and fails fast.
    let exit_err = wait_for_application(&mut live_child, "127.0.0.1", port, 18000, &project, None)
        .unwrap_err();
    assert!(
        exit_err.contains("exit code 2")
            && exit_err.contains("tofu-server: bind failed: permission denied"),
        "expected exit code and log tail, got: {exit_err}"
    );

    // HTTP 403 / ok=false from /status fails fast instead of hanging 120s.
    let status_err =
        wait_for_application(&mut live_child, "127.0.0.1", port, 18000, &project, None)
            .unwrap_err();
    assert_eq!(status_err, "projectPath not in allow-list");

    terminate(&mut live_child);
    handle.join().expect("server thread exits cleanly");

    // An already-exited manager child causes immediate failure instead of waiting.
    let mut dead_child = Command::new("true").spawn().expect("spawn exiting child");
    let _status = dead_child.wait().expect("reap exiting child");
    assert_eq!(
        wait_for_manager(&mut dead_child, "127.0.0.1", port, &project).unwrap_err(),
        "lifecycle manager exited during startup"
    );
    assert_eq!(
        wait_for_application(&mut dead_child, "127.0.0.1", port, 18000, &project, None)
            .unwrap_err(),
        "lifecycle manager exited while starting the worker"
    );

    fs::remove_dir_all(&project).expect("remove project dir");
}

#[test]
fn tray_command_propagates_supervisor_port_and_logs_dir() {
    let project = PathBuf::from("/opt/tofu-workspace");
    let binary = PathBuf::from("/opt/tofu-workspace/bin/tofu-node");
    let logs = PathBuf::from("/opt/tofu-workspace/logs");
    let cmd = build_tray_command(
        &project,
        &binary,
        "http://127.0.0.1:15000",
        Some("secret-tok"),
        15042,
        &logs,
        WindowMode::App,
    );
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec!["--tray", "--local-server", "http://127.0.0.1:15000"]
    );
    let envs: std::collections::BTreeMap<String, Option<String>> = cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert_eq!(
        envs.get("TOFU_PROJECT_PATH").and_then(|v| v.as_deref()),
        Some("/opt/tofu-workspace")
    );
    assert_eq!(
        envs.get("TOFU_DESKTOP_AGENT_TOKEN")
            .and_then(|v| v.as_deref()),
        Some("secret-tok")
    );
    assert_eq!(
        envs.get("TOFU_SUPERVISOR_PORT").and_then(|v| v.as_deref()),
        Some("15042")
    );
    assert_eq!(
        envs.get("TOFU_LOGS_DIR").and_then(|v| v.as_deref()),
        Some("/opt/tofu-workspace/logs")
    );
    assert_eq!(
        envs.get("TOFU_DESKTOP_WINDOW_MODE")
            .and_then(|v| v.as_deref()),
        Some("app")
    );
    assert_eq!(
        envs.get("TOFU_DESKTOP_SHELL_PROFILE")
            .and_then(|v| v.as_deref()),
        Some("/opt/tofu-workspace/data/app-shell")
    );
    assert!(envs.contains_key("TOFU_DESKTOP_LAUNCHER_BIN"));

    // Adopted worker without inherited token must omit --local-server and clear token env.
    let adopted_cmd = build_tray_command(
        &project,
        &binary,
        "http://127.0.0.1:15000",
        None,
        15042,
        &logs,
        WindowMode::App,
    );
    let adopted_args: Vec<String> = adopted_cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(adopted_args, vec!["--tray"]);
    let adopted_envs: std::collections::BTreeMap<String, Option<String>> = adopted_cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert_eq!(
        adopted_envs.get("TOFU_DESKTOP_AGENT_TOKEN"),
        Some(&None),
        "adopted worker without shared token must explicitly remove TOFU_DESKTOP_AGENT_TOKEN"
    );
}

#[test]
fn desktop_stop_calls_recorded_manager_port_and_cleans_meta_on_drop() {
    use std::io::{BufRead, BufReader, Read, Write};
    let dir = tempfile::tempdir().expect("tempdir");
    let project = dir.path().to_path_buf();
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake supervisor");
    let mgr_port = listener.local_addr().expect("addr").port();
    let seen_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lock = match try_acquire_desktop_instance(&project).expect("acquire") {
        DesktopInstanceState::Acquired(l) => l,
        DesktopInstanceState::AlreadyRunning { .. } => panic!("expected fresh lock"),
    };
    lock.publish_url("http://127.0.0.1:15000");
    lock.publish_meta(
        &project,
        "http://127.0.0.1:15000",
        15000,
        mgr_port,
        Some(4321),
        None,
    );
    assert!(project.join("data/.desktop-launcher.meta.json").is_file());
    let seen_clone = std::sync::Arc::clone(&seen_stop);
    let srv = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            if line.starts_with("POST /stop") {
                assert!(lock.stop_requested());
                seen_clone.store(true, Ordering::SeqCst);
            }
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if len > 0 {
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
            );
        }
    });

    let rc = stop_desktop_at(&project, &project, [], Duration::from_secs(2));
    // If no request arrived, unblock accept so a regression fails instead of hanging.
    if !seen_stop.load(Ordering::SeqCst) {
        let _ = std::net::TcpStream::connect(("127.0.0.1", mgr_port));
    }
    srv.join().expect("server thread");
    assert_eq!(rc, 0);
    assert!(
        seen_stop.load(Ordering::SeqCst),
        "expected POST /stop on recorded managerPort"
    );
    assert!(!project.join("data/.desktop-launcher.meta.json").exists());
}

#[test]
fn desktop_stop_signals_sentinel_to_release_lock_and_fails_nonzero_if_stuck() {
    let dir = tempfile::tempdir().expect("tempdir");
    let project = dir.path().to_path_buf();

    // Case 1: active launcher polls stop_requested(), tears down, and releases lock.
    let lock = match try_acquire_desktop_instance(&project).expect("acquire") {
        DesktopInstanceState::Acquired(l) => l,
        DesktopInstanceState::AlreadyRunning { .. } => panic!("expected fresh lock"),
    };
    let watcher = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if lock.stop_requested() {
                drop(lock);
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    });
    let rc = stop_desktop_at(&project, &project, [], Duration::from_secs(2));
    assert_eq!(
        rc, 0,
        "stop should succeed once launcher observes sentinel and releases lock"
    );
    assert!(
        watcher.join().expect("watcher"),
        "launcher must observe stop sentinel"
    );
    assert!(
        !project.join("data/.desktop-launcher.stop").exists(),
        "stop sentinel must be cleaned up once lock is released"
    );

    // Case 2: wedged launcher keeps holding the lock -> stop must return non-zero (1).
    let held_lock = match try_acquire_desktop_instance(&project).expect("re-acquire") {
        DesktopInstanceState::Acquired(l) => l,
        DesktopInstanceState::AlreadyRunning { .. } => panic!("expected re-acquire"),
    };
    let stuck_rc = stop_desktop_at(&project, &project, [], Duration::from_millis(250));
    assert_eq!(
        stuck_rc, 1,
        "must return non-zero when launcher lock stays held"
    );
    assert!(held_lock.stop_requested(), "stop sentinel must be written");
    drop(held_lock);
}

#[test]
fn resolve_desktop_entry_executable_prefers_tofu_entry_and_never_returns_bare_cli() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    fs::create_dir_all(root.join("bin")).expect("mkdir bin");
    let cli_name = format!("tofu{}", std::env::consts::EXE_SUFFIX);
    let desktop_name = format!("Tofu{}", std::env::consts::EXE_SUFFIX);
    let cli_path = root.join("bin").join(&cli_name);
    fs::write(&cli_path, b"cli").expect("write bin/tofu");

    // Without a Tofu/tofu-desktop binary, never return bare bin/tofu.
    assert_eq!(
        resolve_desktop_entry_executable_with_current(root, Some(&cli_path)),
        None
    );

    // With <root>/Tofu present, resolve it even when invoked via <root>/bin/tofu.
    let desktop_path = root.join(&desktop_name);
    fs::write(&desktop_path, b"desktop").expect("write Tofu");
    assert_eq!(
        resolve_desktop_entry_executable_with_current(root, Some(&cli_path)),
        Some(desktop_path.clone())
    );

    // macOS bundle layout: Contents/Resources project resolves Contents/MacOS/Tofu.
    let app_contents = root.join("Tofu.app").join("Contents");
    let resources = app_contents.join("Resources");
    let macos_bin = app_contents.join("MacOS").join(&desktop_name);
    fs::create_dir_all(&resources).expect("mkdir Resources");
    fs::create_dir_all(macos_bin.parent().unwrap()).expect("mkdir MacOS");
    fs::write(&macos_bin, b"macos-desktop").expect("write MacOS/Tofu");
    assert_eq!(
        resolve_desktop_entry_executable_with_current(&resources, None),
        Some(macos_bin)
    );
}

#[test]
fn materialize_bundle_hardlinks_is_idempotent_updates_stale_and_rejects_unsafe_paths() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let root = dir.path();
    fs::create_dir_all(root.join("bin")).expect("create bin");
    fs::write(root.join(".tofu-prebuilt"), b"").expect("write marker");

    // Absent manifest is a no-op.
    assert_eq!(materialize_bundle_hardlinks(root).expect("no manifest"), 0);

    fs::write(root.join("Tofu.exe"), b"tofu-v1").expect("write Tofu.exe");
    fs::write(root.join("bin/tofu-server.exe"), b"server-v1").expect("write tofu-server.exe");
    fs::write(
        root.join("bin/hardlinks.tsv"),
        "# alias\ttarget\n\
         bin/tofu.exe\tTofu.exe\n\
         bin/tofu-engine.exe\tbin/tofu-server.exe\n\
         bin/tofu-mcp-host.exe\tbin/tofu-server.exe\n\
         bin/tofu-project-cli.exe\tbin/tofu-server.exe\n",
    )
    .expect("write manifest");

    assert_eq!(materialize_bundle_hardlinks(root).expect("first pass"), 4);
    assert_eq!(
        fs::read(root.join("bin/tofu.exe")).expect("read tofu alias"),
        b"tofu-v1"
    );
    for alias in [
        "bin/tofu-engine.exe",
        "bin/tofu-mcp-host.exe",
        "bin/tofu-project-cli.exe",
    ] {
        assert_eq!(
            fs::read(root.join(alias)).expect("read server alias"),
            b"server-v1"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let server_meta = fs::symlink_metadata(root.join("bin/tofu-server.exe")).unwrap();
        let engine_meta = fs::symlink_metadata(root.join("bin/tofu-engine.exe")).unwrap();
        assert_eq!(
            (server_meta.dev(), server_meta.ino()),
            (engine_meta.dev(), engine_meta.ino())
        );
    }

    // Second pass is an exact no-op.
    assert_eq!(materialize_bundle_hardlinks(root).expect("second pass"), 0);

    // Replacing target with a new same-length file (in-place upgrade) refreshes only its aliases.
    let updated = root.join("bin/tofu-server.exe.new");
    fs::write(&updated, b"server-v2").expect("write updated server");
    fs::rename(&updated, root.join("bin/tofu-server.exe")).expect("replace server");
    assert_eq!(materialize_bundle_hardlinks(root).expect("upgrade pass"), 3);
    assert_eq!(
        fs::read(root.join("bin/tofu-engine.exe")).expect("read updated engine"),
        b"server-v2"
    );

    // Unsafe traversal, absolute, backslash, drive-letter, self-link, and malformed rows fail.
    for bad in [
        "../escape.exe\tTofu.exe\n",
        "/abs.exe\tTofu.exe\n",
        "bin\\slash.exe\tTofu.exe\n",
        "C:drive.exe\tTofu.exe\n",
        "Tofu.exe\tTofu.exe\n",
        "only-one-column\n",
        "bin/missing-target.exe\tbin/does-not-exist.exe\n",
    ] {
        fs::write(root.join("bin/hardlinks.tsv"), bad).expect("write bad manifest");
        assert!(
            materialize_bundle_hardlinks(root).is_err(),
            "expected rejection for manifest: {bad:?}"
        );
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("Tofu.exe"), root.join("bin/sym.exe"))
            .expect("create symlink");
        fs::write(
            root.join("bin/hardlinks.tsv"),
            "bin/from-sym.exe\tbin/sym.exe\n",
        )
        .expect("write symlink manifest");
        assert!(materialize_bundle_hardlinks(root).is_err());
    }
}

#[test]
fn startup_error_dialog_respects_headless_flags_and_formats_log_context() {
    assert!(should_show_error_dialog(true, true, None));
    assert!(should_show_error_dialog(true, false, None));
    assert!(should_show_error_dialog(false, true, None));
    assert!(!should_show_error_dialog(false, false, None));
    assert!(!should_show_error_dialog(true, true, Some("1")));
    assert!(!should_show_error_dialog(true, true, Some("true")));
    assert!(should_show_error_dialog(true, true, Some("0")));

    let dir = tempfile::tempdir().expect("create tempdir");
    let logs = dir.path().join("logs");
    fs::create_dir_all(&logs).expect("create logs dir");
    fs::write(
        logs.join("server-manager.log"),
        "line 1\nline 2\nERROR failed binding port\nERROR manager exiting\n",
    )
    .expect("write manager log");

    let text = format_startup_error_dialog(
        "lifecycle manager exited during startup",
        Some(&logs),
        DesktopLang::En,
    );
    assert!(text.contains("Tofu could not finish starting"));
    assert!(text.contains("lifecycle manager exited during startup"));
    assert!(text.contains("ERROR failed binding port"));
    assert!(text.contains("ERROR manager exiting"));
    assert!(text.contains("desktop.log"));
    assert!(text.contains("server-manager.log"));

    let zh_text = format_startup_error_dialog(
        "port 15000 owned by pid(s) [42]",
        Some(&logs),
        DesktopLang::Zh,
    );
    assert!(zh_text.contains("指定端口已被占用"));
    assert!(zh_text.contains("日志位置"));
}
