use super::helpers::parse_key_chord;
use super::*;
use crate::bridge::ExtensionErrorPhase;
use crate::cdp_backend::{HeadlessCdpBackend, ProfileMode};
use crate::pdf_print::managed_chromium;

#[test]
fn page_batch_step_cannot_override_outer_authority_or_upload_fields() {
    let mut base = serde_json::Map::new();
    base.insert("tabId".into(), json!(42));
    base.insert("expectedDomain".into(), json!("allowed.example"));
    base.insert("expectedDocumentId".into(), json!("doc-1"));

    let step = json!({
        "action": "click",
        "selector": "#submit",
        "tabId": 999,
        "frameId": 7,
        "expectedDomain": "evil.example",
        "expectedDocumentId": "doc-evil",
        "filePath": "/etc/passwd",
        "filePaths": ["/etc/shadow"],
        "files": [{"data": "AA=="}],
        "data": "AA==",
        "workspaceRoot": "/",
        "workspace_root": "/"
    });
    let merged = merge_batch_step_params(&base, &step);
    assert_eq!(merged["tabId"], json!(42));
    assert_eq!(merged["expectedDomain"], json!("allowed.example"));
    assert_eq!(merged["expectedDocumentId"], json!("doc-1"));
    assert!(merged.get("frameId").is_none());
    for stripped in [
        "filePath",
        "filePaths",
        "files",
        "data",
        "workspaceRoot",
        "workspace_root",
    ] {
        assert!(
            merged.get(stripped).is_none(),
            "expected {stripped} to be stripped from batch step"
        );
    }
    assert_eq!(merged["selector"], json!("#submit"));

    // When outer sets frameId, inner cannot overwrite it either.
    base.insert("frameId".into(), json!(3));
    let merged_frame = merge_batch_step_params(&base, &step);
    assert_eq!(merged_frame["frameId"], json!(3));
}

#[test]
fn parse_key_chord_handles_literal_plus_and_modifiers() {
    assert_eq!(parse_key_chord("+"), Some((0, "+")));
    assert_eq!(parse_key_chord("Ctrl++"), Some((2, "+")));
    assert_eq!(parse_key_chord("Ctrl+Shift++"), Some((10, "+")));
    assert_eq!(parse_key_chord("Ctrl + +"), Some((2, "+")));
    assert_eq!(parse_key_chord("Ctrl+a"), Some((2, "a")));
    assert_eq!(parse_key_chord("Alt+Meta+Enter"), Some((5, "Enter")));
    assert_eq!(parse_key_chord(" "), Some((0, " ")));
    assert_eq!(parse_key_chord(""), None);
    assert_eq!(parse_key_chord("   "), None);
}

#[test]
fn checked_history_target_index_avoids_overflow() {
    assert_eq!(checked_history_target_index(1, -1, 3), Some(0));
    assert_eq!(checked_history_target_index(0, -1, 3), None);
    assert_eq!(checked_history_target_index(2, 1, 3), None);
    assert_eq!(checked_history_target_index(i64::MAX, 1, 10), None);
    assert_eq!(checked_history_target_index(i64::MIN, -1, 10), None);
}

#[test]
fn resolve_eval_context_id_fails_closed_for_subframe_without_context() {
    assert_eq!(resolve_eval_context_id(0, None).unwrap(), None);
    assert_eq!(resolve_eval_context_id(0, Some(9)).unwrap(), None);
    assert_eq!(resolve_eval_context_id(1, Some(42)).unwrap(), Some(42));
    let err = resolve_eval_context_id(1, None).unwrap_err();
    assert!(
        matches!(err, CdpError::Protocol(ref msg) if msg.contains("Subframe 1")),
        "expected fail-closed protocol error, got {err:?}"
    );
}

#[test]
fn redact_cdp_cookie_omits_raw_value_and_preserves_metadata() {
    let raw = json!({
        "name": "session_id",
        "value": "super-secret-cookie-value",
        "domain": ".example.test",
        "path": "/app",
        "secure": true,
        "httpOnly": true,
        "sameSite": "Lax",
        "session": false,
        "expires": 1_900_000_000.0,
        "size": 35
    });
    let redacted = redact_cdp_cookie(&raw);
    assert!(redacted.get("value").is_none());
    assert!(!redacted.to_string().contains("super-secret-cookie-value"));
    assert_eq!(redacted["name"], "session_id");
    assert_eq!(redacted["domain"], ".example.test");
    assert_eq!(redacted["path"], "/app");
    assert_eq!(redacted["secure"], true);
    assert_eq!(redacted["httpOnly"], true);
    assert_eq!(redacted["sameSite"], "Lax");
    assert_eq!(redacted["expirationDate"], 1_900_000_000.0);
    assert_eq!(redacted["size"], 35);
    assert_eq!(redacted["valuePresent"], true);
    assert_eq!(redacted["value_redacted"], true);

    let empty = redact_cdp_cookie(&json!({"name": "empty", "value": ""}));
    assert_eq!(empty["valuePresent"], false);
    assert!(empty.get("value").is_none());
}

#[test]
fn confine_local_upload_paths_fails_closed_when_root_missing_or_path_escapes() {
    let base = std::env::temp_dir().join(format!("tofu-upload-confine-{}", uuid::Uuid::new_v4()));
    let ws = base.join("ws");
    let outside = base.join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let inside_file = ws.join("resume.pdf");
    let outside_file = outside.join("secret.key");
    std::fs::write(&inside_file, b"%PDF-1.4").unwrap();
    std::fs::write(&outside_file, b"TOP-SECRET").unwrap();

    let summary = json!({"tabId": 1});

    // Missing workspaceRoot -> fails closed!
    let err_missing = confine_local_upload_paths(
        &json!({}),
        &[inside_file.to_string_lossy().into_owned()],
        &summary,
    )
    .unwrap_err();
    assert!(
        matches!(
            err_missing,
            CommandError::Extension(ref e) if e.code.as_deref() == Some("upload_confinement_required")
        ),
        "expected upload_confinement_required, got {err_missing:?}"
    );

    // Empty workspaceRoot -> fails closed!
    let err_empty = confine_local_upload_paths(
        &json!({"workspaceRoot": "   "}),
        &[inside_file.to_string_lossy().into_owned()],
        &summary,
    )
    .unwrap_err();
    assert!(matches!(
        err_empty,
        CommandError::Extension(ref e) if e.code.as_deref() == Some("upload_confinement_required")
    ));

    // Path outside workspaceRoot -> fails closed!
    let err_outside = confine_local_upload_paths(
        &json!({"workspaceRoot": ws.to_string_lossy()}),
        &[outside_file.to_string_lossy().into_owned()],
        &summary,
    )
    .unwrap_err();
    assert!(
        matches!(
            err_outside,
            CommandError::Extension(ref e) if e.code.as_deref() == Some("upload_outside_workspace")
        ),
        "expected upload_outside_workspace, got {err_outside:?}"
    );

    // Symlink inside workspace pointing outside -> canonicalized and rejected!
    #[cfg(unix)]
    {
        let link_escape = ws.join("escape.pdf");
        std::os::unix::fs::symlink(&outside_file, &link_escape).unwrap();
        let err_symlink = confine_local_upload_paths(
            &json!({"workspace_root": ws.to_string_lossy()}),
            &[link_escape.to_string_lossy().into_owned()],
            &summary,
        )
        .unwrap_err();
        assert!(matches!(
            err_symlink,
            CommandError::Extension(ref e) if e.code.as_deref() == Some("upload_outside_workspace")
        ));
    }

    // Valid file inside workspaceRoot -> accepted with canonical path & metadata.
    let (paths, meta) = confine_local_upload_paths(
        &json!({"workspaceRoot": ws.to_string_lossy()}),
        &[inside_file.to_string_lossy().into_owned()],
        &summary,
    )
    .unwrap();
    assert_eq!(paths.len(), 1);
    assert_eq!(meta[0]["filename"], "resume.pdf");
    assert_eq!(meta[0]["size"], 8);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn live_cdp_security_and_fidelity_regressions() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    let Some(_chromium) = managed_chromium(Path::new(".")) else {
        eprintln!("SKIPPING live_cdp_security_and_fidelity_regressions: no managed Chromium");
        return;
    };

    let main_html = r#"<!doctype html>
<html>
<head><title>W3A CDP Regressions</title></head>
<body style="margin:0;padding:0;">
  <div role="combobox" id="toggle-combo" tabindex="0" style="width:160px;height:30px;">Pick</div>
  <div id="toggle-list" role="listbox" style="display:none;">
    <div role="option" id="opt-alpha">Alpha Choice</div>
  </div>
  <input id="file-in" type="file" />
  <iframe id="sub" src="/frame" style="position:fixed;left:140px;top:95px;width:260px;height:180px;border:6px solid #000;padding:4px;box-sizing:content-box;"></iframe>
  <script>
    window.__sideEffects = 0;
    window.__comboOpens = 0;
    window.__optClicks = 0;
    let isOpen = false;
    const combo = document.getElementById('toggle-combo');
    const list = document.getElementById('toggle-list');
    combo.addEventListener('click', () => {
      window.__comboOpens += 1;
      isOpen = !isOpen;
      list.style.display = isOpen ? 'block' : 'none';
    });
    document.getElementById('opt-alpha').addEventListener('click', () => {
      window.__optClicks += 1;
      combo.textContent = 'Alpha Choice';
      isOpen = false;
      list.style.display = 'none';
    });
  </script>
</body>
</html>"#;

    let frame_html = r#"<!doctype html>
<html>
<head><title>Subframe</title></head>
<body style="margin:0;padding:0;">
  <button id="sub-btn" style="position:fixed;left:25px;top:30px;width:90px;height:32px;">Sub Click</button>
  <script>
    window.__subClicks = 0;
    window.__subHovers = 0;
    const btn = document.getElementById('sub-btn');
    btn.addEventListener('click', () => { window.__subClicks += 1; });
    btn.addEventListener('mousemove', () => { window.__subHovers += 1; });
  </script>
</body>
</html>"#;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let server = thread::spawn(move || {
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut req = [0u8; 4096];
                    let n = stream.read(&mut req).unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&req[..n]);
                    let path = req_str
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (body, extra) = if path == "/frame" {
                        (frame_html, "")
                    } else {
                        (
                            main_html,
                            "Set-Cookie: w3a_secret=do_not_leak_value; Path=/\r\n",
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let tmp = std::env::temp_dir().join(format!("tofu-w3a-live-{}", uuid::Uuid::new_v4()));
    let ws = tmp.join("ws");
    let outside = tmp.join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let outside_secret = outside.join("secret.txt");
    std::fs::write(&outside_secret, b"secret").unwrap();

    let backend = HeadlessCdpBackend::with_profile_mode(
        std::path::PathBuf::from("."),
        ProfileMode::Ephemeral,
    );
    let cancel = CancelSignal::new();
    let dl = || Instant::now() + Duration::from_secs(30);

    let tab = backend
        .execute(
            7,
            "create_tab",
            &json!({"url": format!("http://{addr}/"), "waitForLoad": true}),
            dl(),
            &cancel,
        )
        .unwrap();
    let tab_id = tab["id"].as_u64().unwrap();

    // 1. cmd_get_cookies redacts raw cookie value!
    let cookies = backend
        .execute(
            7,
            "get_cookies",
            &json!({"domain": "127.0.0.1"}),
            dl(),
            &cancel,
        )
        .unwrap();
    let arr = cookies.as_array().unwrap();
    let secret_cookie = arr.iter().find(|c| c["name"] == "w3a_secret").unwrap();
    assert!(secret_cookie.get("value").is_none());
    assert!(!cookies.to_string().contains("do_not_leak_value"));
    assert_eq!(secret_cookie["valuePresent"], true);
    assert_eq!(secret_cookie["value_redacted"], true);

    // 2. cmd_page_batch refuses "upload" step explicitly!
    let batch_upload_err = backend
        .execute(
            7,
            "page_batch",
            &json!({
                "tabId": tab_id,
                "steps": [{
                    "action": "upload",
                    "selector": "#file-in",
                    "filePaths": [outside_secret.to_string_lossy()]
                }]
            }),
            dl(),
            &cancel,
        )
        .unwrap_err();
    assert!(
        matches!(
            batch_upload_err,
            CommandError::Extension(ref e) if e.code.as_deref() == Some("upload_not_allowed_in_batch")
        ),
        "expected upload_not_allowed_in_batch, got {batch_upload_err:?}"
    );

    // 3. cmd_page_upload refuses missing workspaceRoot and outside paths!
    let upload_no_root = backend
        .execute(
            7,
            "page_upload",
            &json!({
                "tabId": tab_id,
                "selector": "#file-in",
                "filePaths": [outside_secret.to_string_lossy()]
            }),
            dl(),
            &cancel,
        )
        .unwrap_err();
    assert!(matches!(
        upload_no_root,
        CommandError::Extension(ref e) if e.code.as_deref() == Some("upload_confinement_required")
    ));

    let upload_escape = backend
        .execute(
            7,
            "page_upload",
            &json!({
                "tabId": tab_id,
                "selector": "#file-in",
                "workspaceRoot": ws.to_string_lossy(),
                "filePaths": [outside_secret.to_string_lossy()]
            }),
            dl(),
            &cancel,
        )
        .unwrap_err();
    assert!(matches!(
        upload_escape,
        CommandError::Extension(ref e) if e.code.as_deref() == Some("upload_outside_workspace")
    ));

    // 4. cmd_page_execute with Runtime.compileScript NEVER double-executes on runtime SyntaxError!
    let runtime_syntax_err = backend
        .execute(
            7,
            "page_execute",
            &json!({
                "tabId": tab_id,
                "code": "(() => { window.__sideEffects += 1; return JSON.parse('{bad'); })()"
            }),
            dl(),
            &cancel,
        )
        .unwrap_err();
    assert!(
        matches!(
            runtime_syntax_err,
            CommandError::Extension(ref e)
                if e.phase == ExtensionErrorPhase::Runtime
                    && e.code.as_deref() == Some("SyntaxError")
        ),
        "expected Runtime SyntaxError, got {runtime_syntax_err:?}"
    );
    let side_effects = backend
        .execute(
            7,
            "page_execute",
            &json!({"tabId": tab_id, "code": "window.__sideEffects"}),
            dl(),
            &cancel,
        )
        .unwrap();
    assert_eq!(
        side_effects["value"], 1,
        "script throwing runtime SyntaxError must execute exactly ONCE"
    );

    // Multi-statement body still falls back via compileScript cleanly!
    let body_res = backend
        .execute(
            7,
            "page_execute",
            &json!({"tabId": tab_id, "code": "const a = 19; return a + 23;"}),
            dl(),
            &cancel,
        )
        .unwrap();
    assert_eq!(body_res["value"], 42);

    // Genuine parse error returns Compile phase with zero execution!
    let compile_err = backend
        .execute(
            7,
            "page_execute",
            &json!({"tabId": tab_id, "code": "const broken = ;"}),
            dl(),
            &cancel,
        )
        .unwrap_err();
    assert!(
        matches!(
            compile_err,
            CommandError::Extension(ref e) if e.phase == ExtensionErrorPhase::Compile
        ),
        "expected Compile error, got {compile_err:?}"
    );

    // 5. cmd_page_select on a toggle combobox does NOT double-click (opens once & selects once)!
    let sel = backend
        .execute(
            7,
            "page_select",
            &json!({"tabId": tab_id, "selector": "#toggle-combo", "value": "Alpha Choice"}),
            dl(),
            &cancel,
        )
        .unwrap();
    assert_eq!(sel["value"]["text"], "Alpha Choice", "select failed: {sel}");
    let counts = backend
        .execute(
            7,
            "page_execute",
            &json!({"tabId": tab_id, "code": "({opens: window.__comboOpens, clicks: window.__optClicks})"}),
            dl(),
            &cancel,
        )
        .unwrap();
    assert_eq!(counts["value"]["opens"], 1);
    assert_eq!(counts["value"]["clicks"], 1);

    // 6. Subframe pointer coordinates are offset by enclosing iframe rect + border + padding!
    let _ = backend
        .execute(
            7,
            "page_state",
            &json!({"tabId": tab_id, "frameId": 1}),
            dl(),
            &cancel,
        )
        .unwrap();
    let sub_hover = backend
        .execute(
            7,
            "hover_element",
            &json!({"tabId": tab_id, "frameId": 1, "selector": "#sub-btn"}),
            dl(),
            &cancel,
        )
        .unwrap();
    assert_eq!(
        sub_hover["value"]["hovered"], true,
        "subframe hover: {sub_hover}"
    );
    let sub_click = backend
        .execute(
            7,
            "page_click",
            &json!({"tabId": tab_id, "frameId": 1, "selector": "#sub-btn"}),
            dl(),
            &cancel,
        )
        .unwrap();
    assert_eq!(
        sub_click["value"]["clicked"], true,
        "subframe click: {sub_click}"
    );
    // Expected top-level x = 140 + 6 + 4 + 25 + 45 = 220, y = 95 + 6 + 4 + 30 + 16 = 151.
    assert_eq!(sub_click["value"]["x"], 220.0);
    assert_eq!(sub_click["value"]["y"], 151.0);
    let sub_counts = backend
        .execute(
            7,
            "page_execute",
            &json!({
                "tabId": tab_id,
                "frameId": 1,
                "code": "({clicks: window.__subClicks, hovers: window.__subHovers})"
            }),
            dl(),
            &cancel,
        )
        .unwrap();
    assert_eq!(sub_counts["value"]["clicks"], 1);
    assert!(sub_counts["value"]["hovers"].as_u64().unwrap_or(0) >= 1);

    // 7. cmd_page_batch propagates Cancelled (both pre-cancelled and mid-step!)
    //    instead of swallowing into results[]!
    let pre_cancel = CancelSignal::new();
    pre_cancel.cancel();
    let cancelled = backend
        .execute(
            7,
            "page_batch",
            &json!({
                "tabId": tab_id,
                "steps": [{"action": "wait", "selector": "#does-not-exist", "timeout": 5000}]
            }),
            dl(),
            &pre_cancel,
        )
        .unwrap_err();
    assert!(
        matches!(cancelled, CommandError::Cancelled { .. }),
        "expected Cancelled propagated from page_batch, got {cancelled:?}"
    );

    let mid_cancel = Arc::new(CancelSignal::new());
    let mid_cancel_trigger = Arc::clone(&mid_cancel);
    let cancel_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        mid_cancel_trigger.cancel();
    });
    let mid_cancelled = backend
        .execute(
            7,
            "page_batch",
            &json!({
                "tabId": tab_id,
                "stopOnError": false,
                "steps": [
                    {"action": "wait", "selector": "#never-appears-w3a", "timeout": 10000},
                    {"action": "click", "selector": "#toggle-combo"}
                ]
            }),
            dl(),
            &mid_cancel,
        )
        .unwrap_err();
    let _ = cancel_thread.join();
    assert!(
        matches!(mid_cancelled, CommandError::Cancelled { .. }),
        "expected mid-step Cancelled propagated out of page_batch, got {mid_cancelled:?}"
    );

    backend.close_all();
    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
    let _ = std::fs::remove_dir_all(&tmp);
}
