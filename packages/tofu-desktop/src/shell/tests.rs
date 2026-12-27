use super::*;
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::AtomicBool;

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

    // Handoff resilience: bfcache restores and missed cross-origin redirects must
    // never leave a splash page polling a retired server forever.
    assert!(zh.contains("window.addEventListener(\"pageshow\""));
    assert!(zh.contains("failCount >= 30"));
    assert!(zh.contains("本地服务连接已断开"));
    assert!(zh.contains("window.close()"));

    let workspace_geometry = compute_surface_geometry(
        SurfaceKind::Workspace,
        Some(WorkArea {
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

    let status = crate::loopback_http::get_json("127.0.0.1", server.port(), "/status.json", 2.0)
        .expect("GET /status.json");
    assert_eq!(status.status, 200);
    assert_eq!(status.json["phase"], "starting");
    assert_eq!(status.json["step"], 2);
    assert_eq!(status.json["version"], "0.19.4");
    assert!(status.json["portNotice"]
        .as_str()
        .unwrap_or("")
        .contains("15001"));

    server.mark_ready("http://127.0.0.1:15000/?desktop=1");
    let ready = crate::loopback_http::get_json("127.0.0.1", server.port(), "/status.json", 2.0)
        .expect("GET /status.json ready");
    assert_eq!(ready.json["phase"], "ready");
    assert_eq!(ready.json["targetUrl"], "http://127.0.0.1:15000/?desktop=1");

    let unauth = crate::loopback_http::post_json(
        "127.0.0.1",
        server.port(),
        "/api/action",
        &json!({"action": "retry"}),
        2.0,
    )
    .expect("POST unauth");
    assert_eq!(unauth.status, 403);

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
fn splash_server_serves_ready_status_through_retire_handoff_window() {
    let server =
        DesktopSplashServer::start(DesktopLang::Zh, "0.20.0".into()).expect("start splash");
    let port = server.port();
    server.set_step(SplashStep::Server);
    server.mark_ready("http://127.0.0.1:15003/?desktop=1");
    // `retire_after_handoff` consumes `self`; dropping it must not trigger an
    // immediate shutdown before the splash page has polled `phase: "ready"`.
    server.retire_after_handoff();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut observed_ready = false;
    while std::time::Instant::now() < deadline {
        if let Ok(resp) = crate::loopback_http::get_json("127.0.0.1", port, "/status.json", 1.0) {
            assert_eq!(resp.status, 200);
            if resp.json["phase"] == "ready" {
                assert_eq!(resp.json["targetUrl"], "http://127.0.0.1:15003/?desktop=1");
                observed_ready = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    assert!(
        observed_ready,
        "splash server retired before serving ready state"
    );

    // Grace window (900ms) after first ready observation keeps serving.
    std::thread::sleep(std::time::Duration::from_millis(150));
    let second = crate::loopback_http::get_json("127.0.0.1", port, "/status.json", 1.0)
        .expect("second poll within handoff grace window");
    assert_eq!(second.json["phase"], "ready");
}
