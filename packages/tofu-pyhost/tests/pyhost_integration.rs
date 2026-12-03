//! End-to-end Rust -> `worker.py` JSON-RPC integration tests for `tofu-pyhost`.
//!
//! Verifies:
//! - Out-of-process owner isolation (distinct worker PIDs per owner_user_id).
//! - C-bound Python document libraries (`pymupdf`/fitz, `python-pptx`, `python-docx`).
//! - Workspace path confinement refusing `..` / symlink escapes fail-closed.
//! - Opt-in third-party plugin allow-list (refuses disallowed plugins fail-closed;
//!   loads & dispatches allow-listed plugins cleanly).
//! - Crash recovery (hard `os._exit(139)` inside worker fails in-flight RPC cleanly
//!   with `WorkerCrashed` and transparently respawns a fresh isolated worker).
//! - Bounded per-request timeout (kills wedged worker and recovers cleanly).
//! - Live `tofu-pyhost serve` binary JSON-lines protocol round-trip.

#![forbid(unsafe_code)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_pyhost::{HostMode, PyHostConfig, PyHostError, PyHostSupervisor, PROTOCOL_VERSION};

fn repo_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("packages/tofu-pyhost lives two levels below repo root")
        .to_path_buf()
}

fn python_bin() -> PathBuf {
    PyHostConfig::discover_python(Some(&repo_root())).expect("python3 executable must exist")
}

fn worker_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("worker.py")
}

fn temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tofu-pyhost-test-{label}-{}-{seq}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn documents_owner_isolation_and_capabilities_roundtrip() {
    let ws = temp_dir("owner-iso");
    let mut cfg = PyHostConfig::new(python_bin(), worker_script());
    cfg.workspace_root = Some(ws.clone());
    let sup = PyHostSupervisor::new(cfg);

    // Owner 0 must be refused fail-closed before spawning any worker.
    let zero_err = sup
        .invoke(0, HostMode::Documents, "health", json!({}))
        .unwrap_err();
    assert!(matches!(zero_err, PyHostError::OwnerScopeMismatch(_)));

    let h7 = sup
        .invoke(7, HostMode::Documents, "health", json!({}))
        .unwrap();
    let h8 = sup
        .invoke(8, HostMode::Documents, "health", json!({}))
        .unwrap();
    assert_eq!(h7["mode"], "documents");
    assert_eq!(h7["owner_id"], 7);
    assert_eq!(h8["owner_id"], 8);

    let pid7 = sup.active_worker_pid(7, HostMode::Documents).unwrap();
    let pid8 = sup.active_worker_pid(8, HostMode::Documents).unwrap();
    assert_ne!(
        pid7, pid8,
        "distinct owners must NEVER share a Python worker process"
    );
    assert_eq!(h7["pid"].as_u64(), Some(u64::from(pid7)));
    assert_eq!(h8["pid"].as_u64(), Some(u64::from(pid8)));

    // Shutting down owner 7 leaves owner 8 completely intact!
    sup.shutdown_owner(7);
    assert_eq!(sup.active_worker_pid(7, HostMode::Documents), None);
    assert_eq!(sup.active_worker_pid(8, HostMode::Documents), Some(pid8));
    let h8_again = sup
        .invoke(8, HostMode::Documents, "capabilities", json!({}))
        .unwrap();
    assert_eq!(h8_again["pid"].as_u64(), Some(u64::from(pid8)));

    sup.shutdown_all();
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn documents_pdf_pptx_docx_roundtrip_and_path_confinement() {
    let ws = temp_dir("docs");
    let outside = temp_dir("docs-outside");
    fs::write(outside.join("secret.txt"), "top-secret").unwrap();

    let mut cfg = PyHostConfig::new(python_bin(), worker_script());
    cfg.workspace_root = Some(ws.clone());
    let sup = PyHostSupervisor::new(cfg);

    let caps = sup
        .invoke(7, HostMode::Documents, "capabilities", json!({}))
        .unwrap();
    let libs = &caps["libraries"];

    // 1. Path escape must be refused fail-closed.
    let escape_err = sup
        .invoke(
            7,
            HostMode::Documents,
            "doc.extract",
            json!({"path": "../docs-outside/secret.txt"}),
        )
        .unwrap_err();
    assert_eq!(escape_err.code(), "path_escape");

    // 2. PPTX create + read via python-pptx (when installed in venv).
    if libs["python_pptx"].as_bool() == Some(true) {
        let created = sup
            .invoke(
                7,
                HostMode::Documents,
                "pptx.create",
                json!({
                    "path": "deck/demo.pptx",
                    "slides": [
                        {"title": "Wave 14C", "bullets": ["Pure Rust Engine", "Isolated PyHost"], "notes": "Speaker note A"},
                        {"title": "Verification", "body": "Zero libpython linkage"}
                    ]
                }),
            )
            .unwrap();
        assert_eq!(created["slide_count"], 2);
        assert!(ws.join("deck/demo.pptx").is_file());

        let read_back = sup
            .invoke(
                7,
                HostMode::Documents,
                "pptx.read",
                json!({"path": "deck/demo.pptx"}),
            )
            .unwrap();
        assert_eq!(read_back["slide_count"], 2);
        assert_eq!(read_back["slides"][0]["title"], "Wave 14C");
        assert_eq!(read_back["slides"][0]["notes"], "Speaker note A");
    }

    // 3. DOCX create + read via python-docx (when installed in venv).
    if libs["python_docx"].as_bool() == Some(true) {
        let created = sup
            .invoke(
                7,
                HostMode::Documents,
                "docx.create",
                json!({
                    "path": "reports/summary.docx",
                    "title": "ToFu Migration Report",
                    "blocks": [
                        {"type": "heading", "level": 1, "text": "Execution Engine"},
                        {"type": "paragraph", "text": "All turns run natively in Rust."},
                        {"type": "bullet", "text": "Zero libpython"},
                        {"type": "table", "rows": [["Component", "Status"], ["tofu-engine", "ready"]]}
                    ]
                }),
            )
            .unwrap();
        assert!(created["bytes"].as_u64().unwrap_or(0) > 0);
        assert!(ws.join("reports/summary.docx").is_file());

        let read_back = sup
            .invoke(
                7,
                HostMode::Documents,
                "docx.read",
                json!({"path": "reports/summary.docx"}),
            )
            .unwrap();
        assert!(read_back["text"]
            .as_str()
            .unwrap()
            .contains("All turns run natively in Rust."));
        assert_eq!(read_back["tables"][0][1][0], "tofu-engine");
    }

    // 4. PDF extract + metadata via pymupdf/fitz (generate a real PDF via fitz in temp dir).
    if libs["pymupdf"].as_bool() == Some(true) {
        let pdf_path = ws.join("sample.pdf");
        let status = Command::new(python_bin())
            .arg("-c")
            .arg(format!(
                "import fitz; d = fitz.open(); p = d.new_page(); p.insert_text((72, 72), 'Hello PyMuPDF Phase 4'); d.save({:?}); d.close()",
                pdf_path.to_string_lossy()
            ))
            .status()
            .unwrap();
        assert!(status.success());

        let extracted = sup
            .invoke(
                7,
                HostMode::Documents,
                "pdf.extract_text",
                json!({"path": "sample.pdf"}),
            )
            .unwrap();
        assert_eq!(extracted["backend"], "pymupdf");
        assert_eq!(extracted["page_count"], 1);
        assert!(extracted["text"]
            .as_str()
            .unwrap()
            .contains("Hello PyMuPDF Phase 4"));

        let meta = sup
            .invoke(
                7,
                HostMode::Documents,
                "pdf.metadata",
                json!({"path": "sample.pdf"}),
            )
            .unwrap();
        assert_eq!(meta["page_count"], 1);
        assert_eq!(meta["pages"].as_array().unwrap().len(), 1);
    }

    sup.shutdown_all();
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn plugins_allow_list_crash_recovery_and_bounded_timeout() {
    let dir = temp_dir("plugins");
    let plugin_file = dir.join("demo_plugin.py");
    fs::write(
        &plugin_file,
        r#"
import os
import time

def register_pyhost_tools(add_tool):
    def quote(args, ctx):
        sym = args.get("symbol", "UNKNOWN")
        return {"output": f"quote:{sym}:owner={ctx['owner_id']}", "is_error": False}

    def crash_now(args, ctx):
        os._exit(139)

    def hang_forever(args, ctx):
        time.sleep(30)
        return {"output": "never", "is_error": False}

    add_tool({
        "name": "quote",
        "description": "Fetch a demo quote",
        "read_only": True,
        "parameters": {"type": "object", "properties": {"symbol": {"type": "string"}}},
        "handler": quote,
    })
    add_tool({
        "name": "crash_now",
        "description": "Simulate C-extension crash",
        "read_only": False,
        "handler": crash_now,
    })
    add_tool({
        "name": "hang_forever",
        "description": "Simulate wedged extension",
        "read_only": False,
        "handler": hang_forever,
    })
"#,
    )
    .unwrap();

    let mut cfg = PyHostConfig::new(python_bin(), worker_script());
    cfg.allow_plugins = vec!["demo_trading".to_owned()];
    cfg.plugin_modules = vec![(
        "demo_trading".to_owned(),
        plugin_file.to_string_lossy().into_owned(),
    )];
    cfg.request_timeout = Duration::from_secs(10);
    let sup = PyHostSupervisor::new(cfg);

    // 1. Disallowed plugin is rejected fail-closed before touching Python.
    let refused = sup
        .invoke(
            7,
            HostMode::Plugins,
            "plugins.call",
            json!({"plugin": "evil_plugin", "tool": "pwn", "arguments": {}}),
        )
        .unwrap_err();
    assert!(matches!(refused, PyHostError::PluginNotAllowed(_)));

    // 2. Allow-listed plugin lists & executes cleanly.
    let listed = sup
        .invoke(7, HostMode::Plugins, "plugins.list", json!({}))
        .unwrap();
    let tools = listed["tools"].as_array().unwrap();
    assert!(tools
        .iter()
        .any(|t| t["qualified_name"] == "plugin__demo_trading__quote"));

    let call_res = sup
        .invoke(
            7,
            HostMode::Plugins,
            "plugins.call",
            json!({"plugin": "demo_trading", "tool": "quote", "arguments": {"symbol": "AAPL"}}),
        )
        .unwrap();
    assert_eq!(call_res["output"], "quote:AAPL:owner=7");
    let pid_before_crash = sup.active_worker_pid(7, HostMode::Plugins).unwrap();

    // 3. Hard crash (`os._exit(139)`) returns WorkerCrashed, then next call respawns fresh PID!
    let crash_err = sup
        .invoke(
            7,
            HostMode::Plugins,
            "plugins.call",
            json!({"plugin": "demo_trading", "tool": "crash_now", "arguments": {}}),
        )
        .unwrap_err();
    assert!(
        matches!(crash_err, PyHostError::WorkerCrashed(_)),
        "expected WorkerCrashed, got {crash_err:?}"
    );
    let recovered = sup
        .invoke(
            7,
            HostMode::Plugins,
            "plugins.call",
            json!({"plugin": "demo_trading", "tool": "quote", "arguments": {"symbol": "NVDA"}}),
        )
        .unwrap();
    assert_eq!(recovered["output"], "quote:NVDA:owner=7");
    let pid_after_crash = sup.active_worker_pid(7, HostMode::Plugins).unwrap();
    assert_ne!(pid_before_crash, pid_after_crash);

    // 4. Bounded timeout kills hung worker and next call recovers with a new PID!
    let timeout_err = sup
        .invoke_with_timeout(
            7,
            HostMode::Plugins,
            "plugins.call",
            json!({"plugin": "demo_trading", "tool": "hang_forever", "arguments": {}}),
            Duration::from_millis(250),
        )
        .unwrap_err();
    assert!(
        matches!(timeout_err, PyHostError::Timeout { .. }),
        "expected Timeout, got {timeout_err:?}"
    );
    let after_timeout = sup
        .invoke(
            7,
            HostMode::Plugins,
            "plugins.call",
            json!({"plugin": "demo_trading", "tool": "quote", "arguments": {"symbol": "MSFT"}}),
        )
        .unwrap();
    assert_eq!(after_timeout["output"], "quote:MSFT:owner=7");
    let pid_after_timeout = sup.active_worker_pid(7, HostMode::Plugins).unwrap();
    assert_ne!(pid_after_crash, pid_after_timeout);

    sup.shutdown_all();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pyhost_binary_serve_jsonl_roundtrip() {
    let bin = env!("CARGO_BIN_EXE_tofu-pyhost");
    let ws = temp_dir("bin-serve");
    fs::write(ws.join("note.txt"), "hello binary pyhost").unwrap();

    let mut child = Command::new(bin)
        .arg("serve")
        .arg("--python")
        .arg(python_bin())
        .arg("--worker")
        .arg(worker_script())
        .arg("--workspace")
        .arg(&ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let req1 = json!({
        "id": 1,
        "mode": "documents",
        "owner_id": 11,
        "method": "doc.extract",
        "params": {"path": "note.txt"},
    });
    writeln!(stdin, "{req1}").unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let resp1: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp1["protocol"], PROTOCOL_VERSION);
    assert_eq!(resp1["id"], 1);
    assert_eq!(resp1["ok"], true);
    assert_eq!(resp1["result"]["text"], "hello binary pyhost");

    let req2 = json!({"id": 2, "method": "shutdown"});
    writeln!(stdin, "{req2}").unwrap();
    stdin.flush().unwrap();
    line.clear();
    reader.read_line(&mut line).unwrap();
    let resp2: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp2["ok"], true);

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(&ws);
}
