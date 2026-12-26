use super::*;
use std::{fs, thread, time::Instant};

#[test]
fn w3a_batch_steps_reject_upload_and_project_only_declared_fields() {
    let err_upload = sanitize_batch_steps(&[json!({
        "action": "upload",
        "selector": "#file",
        "filePaths": ["/etc/passwd"]
    })])
    .unwrap_err();
    assert!(matches!(err_upload, CommandError::Refused(ref r) if r.contains("upload")));

    let err_op = sanitize_batch_steps(&[json!({
        "op": "UPLOAD",
        "filePath": "/etc/shadow"
    })])
    .unwrap_err();
    assert!(matches!(err_op, CommandError::Refused(_)));

    let err_non_obj = sanitize_batch_steps(&[json!("click")]).unwrap_err();
    assert!(matches!(err_non_obj, CommandError::Refused(_)));

    let sanitized = sanitize_batch_steps(&[
        json!({
            "action": "fill",
            "selector": "#email",
            "value": "user@example.test",
            "clear_first": true,
            "press_enter": true,
            "filePath": "/etc/passwd",
            "filePaths": ["/etc/shadow"],
            "files": [{"data": "AA=="}],
            "data": "AA==",
            "workspaceRoot": "/",
            "workspace_root": "/",
            "tabId": 999,
            "frameId": 7,
            "expectedDomain": "evil.example",
            "expectedDocumentId": "doc-evil",
            "unknownExtra": "drop-me"
        }),
        json!({
            "selector": "#name",
            "text": "Ada",
            "search_text": "Ada",
            "url_contains": "/done",
            "timeout": 5
        }),
    ])
    .unwrap();

    assert_eq!(sanitized.len(), 2);
    let s0 = sanitized[0].as_object().unwrap();
    assert_eq!(s0.get("action"), Some(&json!("fill")));
    assert_eq!(s0.get("selector"), Some(&json!("#email")));
    assert_eq!(s0.get("value"), Some(&json!("user@example.test")));
    assert_eq!(s0.get("clearFirst"), Some(&json!(true)));
    assert_eq!(s0.get("pressEnter"), Some(&json!(true)));
    for forbidden in [
        "filePath",
        "filePaths",
        "files",
        "data",
        "workspaceRoot",
        "workspace_root",
        "tabId",
        "frameId",
        "expectedDomain",
        "expectedDocumentId",
        "unknownExtra",
    ] {
        assert!(
            !s0.contains_key(forbidden),
            "expected '{forbidden}' to be stripped from sanitized batch step: {s0:?}"
        );
    }

    let s1 = sanitized[1].as_object().unwrap();
    assert_eq!(s1.get("action"), Some(&json!("fill")));
    assert_eq!(s1.get("searchText"), Some(&json!("Ada")));
    assert_eq!(s1.get("urlContains"), Some(&json!("/done")));
    assert_eq!(s1.get("timeout"), Some(&json!(5000)));
}

#[test]
fn w3a_browser_check_requires_write_grant_and_cookies_filter_denied_domains() {
    const PAGE: &str = "https://app.example/settings";
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    fs::create_dir(&ws).unwrap();
    fs::write(
        ws.join("browser_access.json"),
        json!({
            "users": {
                "7": {
                    "read_denied_domains": ["bank.example", "secret.app.example"],
                    "write_grants": []
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let bridge = BrowserBridge::new(ws.clone());
    let b_bg = Arc::clone(&bridge);
    let ext = thread::spawn(move || {
        let mut poll = json!({
            "clientId": "laptop",
            "profile": "work",
            "protocolVersion": 2,
            "capabilities": ["click", "batch", "cookie_match", "frame_authority"],
            "results": []
        });
        // 1. page_state for browser_check (then page_check is refused before enqueue!)
        let s1 = b_bg.poll(7, &poll).unwrap();
        let cmd1 = &s1["commands"][0];
        assert_eq!(cmd1["type"], "page_state");
        poll["results"] = json!([{
            "id": cmd1["id"],
            "error": null,
            "result": {
                "url": PAGE,
                "frame": {"frameId": 0, "url": PAGE, "documentId": "doc-chk-1"}
            }
        }]);
        // 2. get_cookies returns allowed + read-denied + subdomain-denied + empty-domain cookies
        let s2 = b_bg.poll(7, &poll).unwrap();
        let cmd2 = &s2["commands"][0];
        assert_eq!(cmd2["type"], "get_cookies");
        poll["results"] = json!([{
            "id": cmd2["id"],
            "error": null,
            "result": [
                {"name": "ok_cookie", "value": "secret-val", "domain": ".app.example", "path": "/"},
                {"name": "bank_cookie", "value": "bank-val", "domain": ".bank.example", "path": "/"},
                {"name": "sub_denied", "value": "sub-val", "domain": "secret.app.example", "path": "/"},
                {"name": "malformed", "value": "bad-val", "domain": "", "path": "/"}
            ]
        }]);
        let _ = b_bg.poll(7, &poll);
    });

    let ready = Instant::now() + Duration::from_secs(5);
    while bridge.select_device(7, Some("laptop")).is_err() {
        assert!(Instant::now() < ready, "fixture browser did not register");
        thread::yield_now();
    }
    let browser = BrowserTools::for_turn(&bridge, &json!({})).unwrap();
    let cancel = CancelToken::new();

    // 1. browser_check without write grant MUST be refused before entry.
    let chk = browser.run(
        7,
        "browser_check",
        &json!({"tab_id": 11, "selector": "#agree", "checked": true}),
        &cancel,
    );
    assert!(
        matches!(chk, ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("write")),
        "expected write refusal for browser_check without grant, got {chk:?}"
    );

    // 2. browser_batch with upload action MUST be refused before entry (never touches bridge).
    let batch_upload = browser.run(
        7,
        "browser_batch",
        &json!({
            "tab_id": 11,
            "steps": [{"action": "upload", "selector": "#f", "filePaths": ["/etc/passwd"]}]
        }),
        &cancel,
    );
    assert!(
        matches!(batch_upload, ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("upload")),
        "expected refusal for browser_batch upload step, got {batch_upload:?}"
    );

    // 3. browser_get_cookies strips denied/malformed domain cookies and redacts values.
    let cookies = browser_json(browser.run(7, "browser_get_cookies", &json!({}), &cancel)).unwrap();
    assert_eq!(cookies["values_redacted"], true);
    let rows = cookies["cookies"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "denied cookies leaked: {rows:?}");
    assert_eq!(rows[0]["name"], "ok_cookie");
    assert!(rows[0].get("value").is_none());
    assert!(!cookies.to_string().contains("secret-val"));
    assert!(!cookies.to_string().contains("bank_cookie"));
    assert!(!cookies.to_string().contains("sub_denied"));

    bridge.close();
    ext.join().unwrap();
}

#[cfg(unix)]
fn w32_run_nonblocking<T: Send + 'static>(
    fifo: &Path,
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    use std::os::unix::fs::OpenOptionsExt;
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(v) => v,
        Err(_) => {
            let _ = fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(fifo);
            panic!("{label} blocked on FIFO");
        }
    }
}

#[cfg(unix)]
#[test]
fn w32_browser_preview_and_settings_reject_symlink_fifo_and_oversize() {
    use std::os::unix::fs::symlink;
    use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let cancel = CancelToken::new();
    let cfg = WebToolConfig::default();

    match run_browser_preview_page(
        &ws,
        &cfg,
        &json!({"path": "missing.html"}),
        &cancel,
        |_, _| {},
    ) {
        ToolRun::Finished {
            is_error: true,
            output,
        } => {
            assert!(
                output.contains("browser_preview_page file not found"),
                "{output}"
            );
        }
        other => panic!("expected not found, got {other:?}"),
    }

    let pipe_html = ws.join("pipe.html");
    assert!(std::process::Command::new("mkfifo")
        .arg(&pipe_html)
        .status()
        .unwrap()
        .success());
    let ws_bg = ws.clone();
    let pipe_res = w32_run_nonblocking(&pipe_html, "browser_preview_page fifo", move || {
        run_browser_preview_page(
            &ws_bg,
            &WebToolConfig::default(),
            &json!({"path": "pipe.html"}),
            &CancelToken::new(),
            |_, _| {},
        )
    });
    match pipe_res {
        ToolRun::Finished {
            is_error: true,
            output,
        } => {
            assert!(output.contains("failed reading"), "{output}");
        }
        other => panic!("expected read error for FIFO html, got {other:?}"),
    }

    let big_html = ws.join("big.html");
    fs::File::create(&big_html)
        .unwrap()
        .set_len((MAX_FRAME_BODY_BYTES + 1) as u64)
        .unwrap();
    match run_browser_preview_page(&ws, &cfg, &json!({"path": "big.html"}), &cancel, |_, _| {}) {
        ToolRun::Finished {
            is_error: true,
            output,
        } => {
            assert!(output.contains("exceeds maximum size"), "{output}");
        }
        other => panic!("expected oversize html error, got {other:?}"),
    }

    let settings_real = dir.path().join("settings-real.json");
    fs::write(
        &settings_real,
        r#"{"search":{"fetch_skip_domains":["blocked.example"]}}"#,
    )
    .unwrap();
    let settings_link = dir.path().join("settings-link.json");
    symlink(&settings_real, &settings_link).unwrap();
    let settings_fifo = dir.path().join("settings.fifo");
    assert!(std::process::Command::new("mkfifo")
        .arg(&settings_fifo)
        .status()
        .unwrap()
        .success());
    let settings_big = dir.path().join("settings-big.json");
    let prefix = br#"{"search":{"fetch_skip_domains":["blocked.example"]}"#;
    let mut big_json = Vec::with_capacity(MAX_FRAME_BODY_BYTES + 1);
    big_json.extend_from_slice(prefix);
    big_json.resize(MAX_FRAME_BODY_BYTES, b' ');
    big_json.push(b'}');
    fs::write(&settings_big, &big_json).unwrap();

    let cancelled = CancelToken::new();
    cancelled.cancel("test");
    let url_args = json!({"url": "https://blocked.example/file.bin"});
    let real_cfg = WebToolConfig {
        fetch_quality_settings: Some(settings_real),
        ..WebToolConfig::default()
    };
    assert!(matches!(
        run_browser_preview_page(&ws, &real_cfg, &url_args, &cancelled, |_, _| {}),
        ToolRun::RefusedBeforeEntry { .. }
    ));
    assert!(matches!(
        run_browser_download_url_to_server(&ws, 7, &real_cfg, None, &url_args, &cancelled),
        ToolRun::RefusedBeforeEntry { .. }
    ));

    for (label, path) in [("symlink", settings_link), ("oversize", settings_big)] {
        let c = WebToolConfig {
            fetch_quality_settings: Some(path),
            ..WebToolConfig::default()
        };
        assert!(
            matches!(
                run_browser_preview_page(&ws, &c, &url_args, &cancelled, |_, _| {}),
                ToolRun::Cancelled { entered: true }
            ),
            "preview must ignore {label} settings"
        );
        assert!(
            matches!(
                run_browser_download_url_to_server(&ws, 7, &c, None, &url_args, &cancelled),
                ToolRun::Cancelled { entered: true }
            ),
            "download must ignore {label} settings"
        );
    }

    for mode in ["preview", "download"] {
        let ws_bg = ws.clone();
        let fifo_bg = settings_fifo.clone();
        let args_bg = url_args.clone();
        let res = w32_run_nonblocking(&settings_fifo, mode, move || {
            let c = WebToolConfig {
                fetch_quality_settings: Some(fifo_bg),
                ..WebToolConfig::default()
            };
            let tok = CancelToken::new();
            tok.cancel("test");
            if mode == "preview" {
                run_browser_preview_page(&ws_bg, &c, &args_bg, &tok, |_, _| {})
            } else {
                run_browser_download_url_to_server(&ws_bg, 7, &c, None, &args_bg, &tok)
            }
        });
        assert!(
            matches!(res, ToolRun::Cancelled { entered: true }),
            "{mode}: {res:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn w32_browser_download_stages_atomically_hashes_and_refuses_symlinks() {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let payload = b"hello browser download";
    let expected_sha = hex::encode(Sha256::digest(payload));

    let spawn_once = || {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 2048];
                let _ = s.read(&mut req);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(payload);
                let _ = s.flush();
            }
        });
        (addr, handle)
    };

    let cancel = CancelToken::new();
    let cfg = WebToolConfig {
        allow_private_ips: true,
        ..WebToolConfig::default()
    };

    let (addr1, srv1) = spawn_once();
    let ok_url = format!("http://{addr1}/ok.bin");
    let res =
        run_browser_download_url_to_server(&ws, 7, &cfg, None, &json!({"url": ok_url}), &cancel);
    let _ = srv1.join();
    let ToolRun::Finished {
        is_error: false,
        output,
    } = res
    else {
        panic!("expected successful download, got {res:?}");
    };
    let doc: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(doc["bytes"], payload.len());
    assert_eq!(doc["sha256"], expected_sha);
    let staged_ok = std::path::PathBuf::from(doc["path"].as_str().unwrap());
    assert_eq!(fs::read(&staged_ok).unwrap(), payload);
    assert_eq!(
        fs::metadata(&staged_ok).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let (addr2, srv2) = spawn_once();
    let link_url = format!("http://{addr2}/link.bin");
    let link_hash = hex::encode(Sha256::digest(link_url.as_bytes()));
    let staging_dir = ws.join(".tofu-staging");
    let victim = dir.path().join("victim.bin");
    fs::write(&victim, b"keep").unwrap();
    let staged_link = staging_dir.join(format!("{}-link.bin", &link_hash[..12]));
    symlink(&victim, &staged_link).unwrap();
    let res =
        run_browser_download_url_to_server(&ws, 7, &cfg, None, &json!({"url": link_url}), &cancel);
    let _ = TcpStream::connect(addr2);
    let _ = srv2.join();
    assert!(
        matches!(res, ToolRun::Finished { is_error: true, .. }),
        "{res:?}"
    );
    assert!(fs::symlink_metadata(&staged_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&victim).unwrap(), b"keep");

    // Fallback path uses write_private_bytes_atomic (refuses symlink, sets 0o600).
    let fb_link_url = "http://127.0.0.1:1/fb-link.bin";
    let fb_hash = hex::encode(Sha256::digest(fb_link_url.as_bytes()));
    let victim2 = dir.path().join("victim2.bin");
    fs::write(&victim2, b"keep2").unwrap();
    let fb_staged_link = staging_dir.join(format!("{}-fb-link.bin", &fb_hash[..12]));
    symlink(&victim2, &fb_staged_link).unwrap();

    let bridge = BrowserBridge::new(ws.clone());
    let b_bg = Arc::clone(&bridge);
    let ext = thread::spawn(move || {
        let mut poll = json!({"clientId":"dl","profile":"work","protocolVersion":2,
            "capabilities":["read","downloads"],"results":[]});
        for _ in 0..2 {
            let Ok(resp) = b_bg.poll(7, &poll) else {
                break;
            };
            let Some(cmd) = resp["commands"].as_array().and_then(|a| a.first()) else {
                break;
            };
            poll["results"] =
                json!([{"id": cmd["id"], "error": null, "result": {"dataBase64": "YWJj"}}]);
        }
        let _ = b_bg.poll(7, &poll);
    });
    let ready = Instant::now() + Duration::from_secs(5);
    while bridge.select_device(7, Some("dl")).is_err() {
        assert!(Instant::now() < ready, "fixture browser did not register");
        thread::yield_now();
    }
    let bt = BrowserTools::for_turn(&bridge, &json!({})).unwrap();
    let deny_cfg = WebToolConfig {
        allow_private_ips: false,
        ..WebToolConfig::default()
    };

    let fb_err = run_browser_download_url_to_server(
        &ws,
        7,
        &deny_cfg,
        Some(&bt),
        &json!({"url": fb_link_url}),
        &cancel,
    );
    let fb_ok = run_browser_download_url_to_server(
        &ws,
        7,
        &deny_cfg,
        Some(&bt),
        &json!({"url": "http://127.0.0.1:1/fb-ok.bin"}),
        &cancel,
    );
    bridge.close();
    let _ = ext.join();

    assert!(
        matches!(fb_err, ToolRun::Finished { is_error: true, .. }),
        "{fb_err:?}"
    );
    assert!(fs::symlink_metadata(&fb_staged_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&victim2).unwrap(), b"keep2");
    let ToolRun::Finished {
        is_error: false,
        output,
    } = fb_ok
    else {
        panic!("expected fallback download ok, got {fb_ok:?}");
    };
    let doc: Value = serde_json::from_str(&output).unwrap();
    let fb_ok_path = std::path::PathBuf::from(doc["path"].as_str().unwrap());
    assert_eq!(fs::read(&fb_ok_path).unwrap(), b"abc");
    assert_eq!(
        fs::metadata(&fb_ok_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let tmps: Vec<_> = fs::read_dir(&staging_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(tmps.is_empty(), "leftover temps: {tmps:?}");
}
