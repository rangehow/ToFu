use super::*;

#[test]
fn bilingual_splash_html_embeds_brand_icon_and_escapes_version() {
    let zh = render_splash_html(DesktopLang::Zh, "0.19.4<script>", "tok123");
    assert!(zh.contains("lang=\"zh-CN\""));
    assert!(zh.contains("<title>Tofu</title>"));
    assert!(zh.contains("name=\"theme-color\" content=\"#F1EADC\""));
    assert!(zh.contains("name=\"theme-color\" content=\"#1C1B18\""));
    assert!(zh.contains("正在准备本地工作台"));
    assert!(zh.contains("自动切换空闲端口启动"));
    assert!(zh.contains("<svg "));
    assert!(zh.contains("id=\"detail-elapsed\""));
    assert!(zh.contains("已等待"));
    assert!(zh.contains("v0.19.4&lt;script&gt;"));
    assert!(!zh.contains("0.19.4<script>"));
    assert!(!zh.contains("<h1>Tofu</h1>"));

    let en = render_splash_html(DesktopLang::En, "0.19.4", "tok456");
    assert!(en.contains("lang=\"en\""));
    assert!(en.contains("<title>Tofu</title>"));
    assert!(en.contains("Preparing local workspace"));
    assert!(en.contains("Auto-Switch Free Port & Start"));

    assert_eq!(
        decorate_desktop_app_url("http://127.0.0.1:15001"),
        "http://127.0.0.1:15001?desktop=1"
    );
    assert_eq!(
        decorate_desktop_app_url("http://127.0.0.1:15001/#/world"),
        "http://127.0.0.1:15001/?desktop=1#/world"
    );
    assert_eq!(
        decorate_desktop_app_url("http://127.0.0.1:15001/?desktop=1#/world"),
        "http://127.0.0.1:15001/?desktop=1#/world"
    );

    // A single persistent app window may start on the splash page at the
    // workspace geometry; the explicit geometry override must win.
    let workspace_geometry = compute_surface_geometry(
        SurfaceKind::Workspace,
        Some(tofu_manager::win32::WorkArea {
            x: 0,
            y: 0,
            width: 1280,
            height: 672,
        }),
    );
    let options = DesktopSurfaceOptions {
        geometry: Some(workspace_geometry),
        ..DesktopSurfaceOptions::default()
    };
    assert_eq!(
        resolved_surface_geometry(SurfaceKind::Splash, &options),
        workspace_geometry
    );
}

#[test]
fn startup_diagnosis_classifies_port_conflict_and_permission_errors() {
    assert!(is_port_conflict_message(
        "port 15000 owned by pid(s) [4242]"
    ));
    assert!(is_port_conflict_message("Address already in use"));
    assert!(!is_port_conflict_message("storage initialization failed"));

    let zh = diagnose_startup_error("port 15000 owned by pid(s) [99]", DesktopLang::Zh);
    assert!(zh.is_port_conflict);
    assert!(zh.title.contains("端口"));

    let en = diagnose_startup_error("permission denied creating alias", DesktopLang::En);
    assert!(!en.is_port_conflict);
    assert!(en.title.contains("permission"));
}

#[test]
fn splash_server_serves_status_enforces_csrf_and_delivers_recovery_action() {
    let server =
        DesktopSplashServer::start(DesktopLang::En, "0.19.4".into()).expect("start splash");
    server.set_step(SplashStep::Server);
    server.set_port_switched(15000, 15001);

    let status = crate::http_client::get_json("127.0.0.1", server.port(), "/status.json", 2.0)
        .expect("GET /status.json");
    assert_eq!(status.status, 200);
    assert_eq!(status.json["phase"], "starting");
    assert_eq!(status.json["step"], 2);
    assert_eq!(status.json["version"], "0.19.4");
    assert!(status.json["portNotice"]
        .as_str()
        .unwrap_or("")
        .contains("15001"));

    // Ready handoff targets the same window in place (ready -> navigate).
    server.mark_ready("http://127.0.0.1:15000/?desktop=1");
    let ready = crate::http_client::get_json("127.0.0.1", server.port(), "/status.json", 2.0)
        .expect("GET /status.json ready");
    assert_eq!(ready.json["phase"], "ready");
    assert_eq!(ready.json["targetUrl"], "http://127.0.0.1:15000/?desktop=1");

    // POST without CSRF token must be rejected with 403.
    let unauth = crate::http_client::post_json(
        "127.0.0.1",
        server.port(),
        "/api/action",
        &json!({"action": "retry"}),
        2.0,
    )
    .expect("POST unauth");
    assert_eq!(unauth.status, 403);

    // Authorized POST wakes recovery waiter with the exact action.
    let token = server.csrf_token().to_owned();
    let port = server.port();
    let sender = std::thread::spawn(move || {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let body = r#"{"action":"auto-port"}"#;
        let req = format!(
            "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nX-Tofu-Splash-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).expect("write");
        let mut resp = String::new();
        let _ = stream.read_to_string(&mut resp);
        assert!(resp.starts_with("HTTP/1.1 200"), "unexpected reply: {resp}");
    });
    let stop = AtomicBool::new(false);
    let action = server.wait_for_recovery_action(&stop);
    assert_eq!(action, SplashAction::RetryAutoPort);
    sender.join().expect("sender joined");
    server.shutdown_now();
}

#[test]
fn surface_geometry_fits_common_windows_dpi_monitors_and_centers_cleanly() {
    // 1920x1080 @ 150% DPI excluding taskbar = 1280x672 DIP.
    let laptop_150 = tofu_manager::win32::WorkArea {
        x: 0,
        y: 0,
        width: 1280,
        height: 672,
    };
    let ws = compute_surface_geometry(SurfaceKind::Workspace, Some(laptop_150));
    assert!(ws.width <= laptop_150.width - 32, "width overflow: {ws:?}");
    assert!(
        ws.height <= laptop_150.height - 28,
        "height overflow: {ws:?}"
    );
    assert!(ws.x > 0 && ws.y > 0, "must center inside monitor: {ws:?}");

    // 1920x1080 @ 125% DPI excluding taskbar = 1536x816 DIP.
    let laptop_125 = tofu_manager::win32::WorkArea {
        x: 0,
        y: 0,
        width: 1536,
        height: 816,
    };
    let ws125 = compute_surface_geometry(SurfaceKind::Workspace, Some(laptop_125));
    assert!(ws125.width <= laptop_125.width - 32);
    assert!(ws125.height <= laptop_125.height - 28);
    assert!(ws125.width >= 1040 && ws125.height >= 660);

    let splash = compute_surface_geometry(SurfaceKind::Splash, Some(laptop_150));
    assert_eq!((splash.width, splash.height), (440, 380));
    assert_eq!(splash.x, (1280 - 440) / 2);

    let dialog = compute_surface_geometry(SurfaceKind::Dialog, Some(laptop_150));
    assert_eq!(dialog.width, 480);
    assert!(dialog.height <= laptop_150.height - 40);

    // Isolated profile prep writes First Run + Preferences once without clobbering existing prefs.
    let dir = tempfile::tempdir().expect("tempdir");
    prepare_isolated_shell_profile(dir.path()).expect("seed profile");
    assert!(dir.path().join("First Run").is_file());
    let prefs_path = dir.path().join("Default/Preferences");
    assert!(prefs_path.is_file());
    std::fs::write(&prefs_path, r#"{"custom":true}"#).expect("customize prefs");
    prepare_isolated_shell_profile(dir.path()).expect("idempotent re-seed");
    assert_eq!(
        std::fs::read_to_string(&prefs_path).unwrap(),
        r#"{"custom":true}"#
    );

    let args = build_chromium_app_args("http://127.0.0.1:15000?desktop=1", ws125, Some(dir.path()));
    assert!(args.iter().any(|a| a == "--disable-extensions"));
    assert!(args.iter().any(|a| a.starts_with("--window-position=")));
    assert!(args.iter().any(|a| a.starts_with("--user-data-dir=")));
}
