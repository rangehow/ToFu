//! End-to-end Rust integration tests for the unified `tofu` binary:
//! loopback mock supervisor HTTP protocol parity, live health/doctor probes,
//! lock/storage-lease inspection, version inventory, log tailing, and
//! fail-closed standalone binary dispatch.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

fn tofu_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tofu")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("tofu-cli-int-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    body: Value,
}

type Handler = Arc<dyn Fn(&RecordedRequest) -> (u16, Value) + Send + Sync>;

struct MockHttpServer {
    port: u16,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                if let Ok(b) = u8::from_str_radix(&text[i + 1..i + 3], 16) {
                    out.push(b);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_http_request(stream: &TcpStream) -> Option<RecordedRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).ok()? == 0 {
        return None;
    }
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let raw_target = parts.next()?.to_owned();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes).ok()?;
    }
    let body = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
    };
    let (path, qs) = raw_target.split_once('?').unwrap_or((&raw_target, ""));
    let mut query = BTreeMap::new();
    for pair in qs.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(k), percent_decode(v));
    }
    Some(RecordedRequest {
        method,
        path: path.to_owned(),
        query,
        body,
    })
}

impl MockHttpServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> (u16, Value) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recorded_bg = recorded.clone();
        let stop_bg = stop.clone();
        let handler: Handler = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        if let Some(req) = read_http_request(&stream) {
                            let (status, payload) = handler(&req);
                            recorded_bg.lock().unwrap().push(req);
                            let body = payload.to_string();
                            let reply = format!(
                                "HTTP/1.0 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(reply.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            recorded,
            stop,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn free_closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn init_fake_project(dir: &Path) {
    fs::write(dir.join("server.py"), "# stub\n").unwrap();
    fs::write(dir.join("stop.sh"), "#!/bin/sh\n").unwrap();
    fs::write(dir.join("VERSION"), "0.19.4\n").unwrap();
    fs::create_dir_all(dir.join("data")).unwrap();
    fs::create_dir_all(dir.join("logs")).unwrap();
    fs::write(dir.join("data/.keep"), b"").unwrap();
}

#[test]
fn ctl_lifecycle_actions_match_supervisor_protocol() {
    let project_dir = TempDir::new("ctl-proto");
    init_fake_project(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let expected_fp = tofu_manager::fingerprint::supervisor_source_fingerprint(&canonical);
    let expected_fp_for_srv = expected_fp.clone();

    let server = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/status") => (
            200,
            json!({
                "ok": true,
                "desired": "running",
                "observed": "running",
                "running": true,
                "liveness": true,
                "health": true,
                "ready": true,
                "pid": 4242,
                "port": 15432,
                "scheme": "http",
                "managerPid": 1111,
                "supervisorVersion": "0.3.0",
                "supervisorProtocolVersion": 1,
                "supervisorSourceFingerprint": expected_fp_for_srv,
            }),
        ),
        ("POST", "/start") => (
            200,
            json!({
                "ok": true,
                "observed": "running",
                "running": true,
                "liveness": true,
                "ready": true,
                "pid": 4242,
                "port": 15999,
                "alreadyRunning": false,
            }),
        ),
        ("POST", "/stop") => (200, json!({"ok": true, "message": "stopped cleanly"})),
        ("POST", "/restart") => (
            200,
            json!({
                "ok": true,
                "observed": "running",
                "running": true,
                "liveness": true,
                "ready": true,
                "pid": 5353,
                "port": 15432,
            }),
        ),
        ("POST", "/restart-deferred") => (
            202,
            json!({"ok": true, "accepted": true, "waitsForQuiescence": true, "maxWaitS": 3600.0}),
        ),
        ("POST", "/reload") => {
            let sent = req
                .body
                .get("expectedFingerprint")
                .and_then(Value::as_str)
                .unwrap_or("");
            if sent == expected_fp_for_srv {
                (
                    202,
                    json!({"ok": true, "reloading": true, "sourceFingerprint": sent}),
                )
            } else {
                (
                    409,
                    json!({
                        "ok": false,
                        "message": "Supervisor reload fingerprint does not match disk.",
                        "expectedFingerprint": sent,
                        "diskFingerprint": expected_fp_for_srv,
                    }),
                )
            }
        }
        _ => (404, json!({"ok": false, "error": "not found"})),
    });

    let port_str = server.port.to_string();
    let project_str = canonical.to_string_lossy().into_owned();

    // 1. status --json
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "status",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["managerOnline"], json!(true));
    assert_eq!(payload["ready"], json!(true));
    assert_eq!(payload["pid"], json!(4242));
    assert_eq!(payload["applicationUrl"], json!("http://localhost:15432"));

    // 2. start --json -- --port 15999
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "start",
            "--json",
            "--",
            "--port",
            "15999",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let start_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(start_json["ok"], json!(true));

    // 3. stop --json
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "stop",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stop_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stop_json["ok"], json!(true));
    assert_eq!(stop_json["message"], json!("stopped cleanly"));

    // 4. restart --json
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "restart",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let restart_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(restart_json["ok"], json!(true));
    assert_eq!(restart_json["pid"], json!(5353));

    // 5. restart --deferred --json
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "restart",
            "--deferred",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let deferred_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(deferred_json["accepted"], json!(true));

    // 6. reload --json (matching computed disk fingerprint)
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "reload",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let reload_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reload_json["ok"], json!(true));
    assert_eq!(reload_json["reloading"], json!(true));
    assert_eq!(reload_json["sourceFingerprint"], json!(expected_fp));

    // 7. reload --json with mismatched fingerprint -> HTTP 409, exit 1
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "reload",
            "--expected-fingerprint",
            "deadbeef",
            "--project",
            &project_str,
            "--supervisor-port",
            &port_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let conflict_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(conflict_json["ok"], json!(false));
    assert_eq!(conflict_json["httpStatus"], json!(409));

    // Verify exact recorded wire protocol requests
    let reqs = server.requests();
    assert_eq!(reqs.len(), 7);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, "/status");
    assert_eq!(reqs[0].query.get("projectPath"), Some(&project_str));
    assert_eq!(reqs[0].query.get("probe").map(String::as_str), Some("1"));

    assert_eq!(reqs[1].method, "POST");
    assert_eq!(reqs[1].path, "/start");
    assert_eq!(reqs[1].body["projectPath"], json!(project_str));
    assert_eq!(reqs[1].body["source"], json!("tofu-ctl"));
    assert_eq!(reqs[1].body["serverArgs"], json!(["--port", "15999"]));
    assert!(reqs[1].body["serverEnv"].is_object());

    assert_eq!(reqs[2].method, "POST");
    assert_eq!(reqs[2].path, "/stop");
    assert_eq!(reqs[2].body["projectPath"], json!(project_str));

    assert_eq!(reqs[3].method, "POST");
    assert_eq!(reqs[3].path, "/restart");
    assert_eq!(reqs[3].body["projectPath"], json!(project_str));

    assert_eq!(reqs[4].method, "POST");
    assert_eq!(reqs[4].path, "/restart-deferred");
    assert!(reqs[4].body["requestedAt"].as_f64().is_some());

    assert_eq!(reqs[5].method, "POST");
    assert_eq!(reqs[5].path, "/reload");
    assert_eq!(reqs[5].body["expectedFingerprint"], json!(expected_fp));
}

#[test]
fn ctl_status_handles_offline_supervisor_and_403_allowlist_refusal() {
    let project_dir = TempDir::new("ctl-offline");
    init_fake_project(project_dir.path());
    let project_str = fs::canonicalize(project_dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let closed_port = free_closed_port();

    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "status",
            "--project",
            &project_str,
            "--supervisor-port",
            &closed_port.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .env("PORT", free_closed_port().to_string())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["managerOnline"], json!(false));
    assert_eq!(payload["observed"], json!("stopped"));
    assert_eq!(payload["lastError"], json!("manager is not running"));
    assert_eq!(payload["storageLease"]["held"], json!(false));

    let refusing = MockHttpServer::start(|_| {
        (
            403,
            json!({"ok": false, "error": "projectPath not in allow-list"}),
        )
    });
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "status",
            "--project",
            &project_str,
            "--supervisor-port",
            &refusing.port.to_string(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let refused: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(refused["ok"], json!(false));
    assert_eq!(refused["httpStatus"], json!(403));
}

#[test]
fn doctor_and_ctl_health_probe_live_endpoints_locks_and_binary_inventory() {
    let project_dir = TempDir::new("doctor");
    init_fake_project(project_dir.path());
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();
    let fp = tofu_manager::fingerprint::supervisor_source_fingerprint(&canonical);

    // Mock worker serving /api/health and /api/ready
    let worker = MockHttpServer::start(|req| match req.path.as_str() {
        "/api/health" => (
            200,
            json!({
                "ok": true,
                "version": "0.19.4",
                "bootId": "boot-abc12345",
                "pid": 9001,
                "storage": {"ready": true, "backend": "tofudb", "state": "ready", "pid": 9002},
            }),
        ),
        "/api/ready" => (
            200,
            json!({"ok": true, "ready": true, "pid": 9001, "state": "ready"}),
        ),
        _ => (404, json!({"ok": false})),
    });

    // Mock front-door serving /healthz
    let front_door = MockHttpServer::start(|req| match req.path.as_str() {
        "/healthz" => (200, json!({"ok": true, "service": "tofu-front-host"})),
        _ => (404, json!({"ok": false})),
    });

    let worker_port = worker.port;
    let fp_clone = fp.clone();
    let supervisor = MockHttpServer::start(move |req| match req.path.as_str() {
        "/health" => (
            200,
            json!({
                "ok": true,
                "version": "0.3.0",
                "protocolVersion": 1,
                "managerPid": 7777,
                "implementation": "rust",
                "sourceFingerprint": fp_clone,
            }),
        ),
        "/status" => (
            200,
            json!({
                "ok": true,
                "desired": "running",
                "observed": "running",
                "running": true,
                "liveness": true,
                "ready": true,
                "pid": 9001,
                "port": worker_port,
                "supervisorVersion": "0.3.0",
                "supervisorSourceFingerprint": fp_clone,
            }),
        ),
        _ => (404, json!({"ok": false})),
    });

    // Write a stale .server.lock (PID 999999999 is not alive) and an unheld storage lock
    fs::write(
        canonical.join("data/.server.lock"),
        format!("999999999@{}\n", tofu_manager::procfs::hostname()),
    )
    .unwrap();
    fs::write(canonical.join("data/.storage-sidecar.lock"), b"").unwrap();

    // 1. `tofu doctor --json`
    let out = Command::new(tofu_bin())
        .args([
            "doctor",
            "--project",
            &project_str,
            "--supervisor-port",
            &supervisor.port.to_string(),
            "--port",
            &worker.port.to_string(),
            "--front-port",
            &front_door.port.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "doctor failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["healthy"], json!(true));
    assert_eq!(report["managerOnline"], json!(true));
    assert_eq!(report["managerGeneration"]["current"], json!(true));
    assert_eq!(report["server"]["apiHealth"]["ok"], json!(true));
    assert_eq!(report["server"]["apiReady"]["ready"], json!(true));
    assert_eq!(report["server"]["healthz"]["ok"], json!(true));
    assert_eq!(
        report["server"]["healthz"]["service"],
        json!("tofu-front-host")
    );
    assert_eq!(report["lock"]["stale"], json!(true));
    assert_eq!(report["storageLease"]["held"], json!(false));

    let names: Vec<&str> = report["binaries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    for expected in [
        "tofu",
        "tofu-manager",
        "tofu-front-host",
        "tofu-sql-authority",
        "tofu-engine",
        "tofu-mcp-host",
        "tofu-channel-stdio-link",
        "tofu-node",
        "tofu-db",
        "tofu-xtask",
        "tofu-agent-runtime",
        "tofu-fabric",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    assert!(
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["code"] == json!("stale_server_lock")),
        "expected stale_server_lock warning in {:?}",
        report["findings"]
    );

    // 2. `tofu ctl health --json` against healthy server -> exit 0
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "health",
            "--project",
            &project_str,
            "--supervisor-port",
            &supervisor.port.to_string(),
            "--port",
            &worker.port.to_string(),
            "--front-port",
            &front_door.port.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert!(out.status.success());
    let health_report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(health_report["mode"], json!("health"));
    assert_eq!(health_report["healthy"], json!(true));
    assert_eq!(health_report["serverHealthy"], json!(true));

    // 3. `tofu ctl health --json` against degraded storage -> exit 1
    let degraded_worker = MockHttpServer::start(|_| {
        (
            200,
            json!({
                "ok": true,
                "storage": {"ready": false, "state": "fenced", "last_error": "lease held"}
            }),
        )
    });
    let closed = free_closed_port();
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "health",
            "--project",
            &project_str,
            "--supervisor-port",
            &closed.to_string(),
            "--port",
            &degraded_worker.port.to_string(),
            "--front-port",
            &closed.to_string(),
            "--json",
        ])
        .env("TOFU_DATA_LAYOUT", "intree")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let bad: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(bad["healthy"], json!(false));
    assert!(bad["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["code"] == json!("storage_not_ready")));
}

#[test]
fn version_json_reports_root_version_and_inventory() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let expected_version = fs::read_to_string(repo_root.join("VERSION"))
        .unwrap()
        .trim()
        .to_owned();

    let out = Command::new(tofu_bin())
        .args([
            "version",
            "--project",
            &repo_root.to_string_lossy(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["binary"], json!("tofu"));
    assert_eq!(payload["crate"], json!("tofu-cli"));
    assert_eq!(payload["version"], json!(expected_version));
    assert_eq!(payload["supervisorProtocolVersion"], json!(1));
    assert!(payload["binariesTotal"].as_u64().unwrap() >= 10);
    assert!(payload["binariesFound"].as_u64().unwrap() >= 1);
}

#[test]
fn dispatch_fails_closed_when_missing_and_execs_when_present() {
    let scratch = TempDir::new("dispatch");
    init_fake_project(scratch.path());

    // Missing `tofu-xtask` in isolated PATH and temp project -> fail closed (exit 127).
    let missing = Command::new(tofu_bin())
        .args(["xtask", "--help"])
        .current_dir(scratch.path())
        .env("TOFU_PROJECT_PATH", scratch.path())
        .env("PATH", "")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(127));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("tofu xtask"), "{stderr}");
    assert!(stderr.contains("tofu-xtask"), "{stderr}");
    assert!(stderr.contains("packages/tofu-xtask"), "{stderr}");

    // Place a mock `tofu-xtask` executable under `<project>/target/release/tofu-xtask`.
    let release_dir = scratch.path().join("target/release");
    fs::create_dir_all(&release_dir).unwrap();
    let fake_bin = release_dir.join("tofu-xtask");
    fs::write(&fake_bin, "#!/bin/sh\nprintf 'exec-ok:%s\\n' \"$*\"\n").unwrap();
    fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let dispatched = Command::new(tofu_bin())
        .args(["xtask", "alpha", "--beta"])
        .current_dir(scratch.path())
        .env("TOFU_PROJECT_PATH", scratch.path())
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(
        dispatched.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dispatched.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&dispatched.stdout),
        "exec-ok:alpha --beta\n"
    );
}

#[test]
fn ctl_logs_reads_bounded_tail_and_fails_closed_when_missing() {
    let project_dir = TempDir::new("logs");
    init_fake_project(project_dir.path());
    let mut text = String::new();
    for idx in 1..=25 {
        text.push_str(&format!("line-{idx}\n"));
    }
    fs::write(project_dir.path().join("logs/server-console.log"), text).unwrap();

    let closed_port = free_closed_port();
    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "logs",
            "-n",
            "4",
            "--project",
            &project_dir.path().to_string_lossy(),
            "--supervisor-port",
            &closed_port.to_string(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "line-22\nline-23\nline-24\nline-25\n"
    );

    let missing_mgr = Command::new(tofu_bin())
        .args([
            "ctl",
            "logs",
            "--manager",
            "--project",
            &project_dir.path().to_string_lossy(),
            "--supervisor-port",
            &closed_port.to_string(),
        ])
        .output()
        .unwrap();
    assert_eq!(missing_mgr.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing_mgr.stderr).contains("No manager log exists yet"));
}

#[test]
fn ctl_start_wait_polls_until_ready_and_filters_forwarded_env() {
    let project_dir = TempDir::new("start-wait");
    init_fake_project(project_dir.path());
    fs::write(
        project_dir.path().join(".env"),
        "PORT=15888\nBIND_HOST=127.0.0.1\nDATABASE_URL=secret-do-not-forward\n",
    )
    .unwrap();
    let canonical = fs::canonicalize(project_dir.path()).unwrap();
    let project_str = canonical.to_string_lossy().into_owned();

    let poll_count = Arc::new(AtomicU64::new(0));
    let poll_count_srv = poll_count.clone();
    let server = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/start") => (
            200,
            json!({
                "ok": true,
                "observed": "starting",
                "running": true,
                "liveness": false,
                "ready": false,
                "pid": 8080,
                "port": 15888,
            }),
        ),
        ("GET", "/status") => {
            let n = poll_count_srv.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                (
                    200,
                    json!({
                        "ok": true,
                        "desired": "running",
                        "observed": "starting",
                        "running": true,
                        "liveness": false,
                        "ready": false,
                        "pid": 8080,
                        "port": 15888,
                    }),
                )
            } else {
                (
                    200,
                    json!({
                        "ok": true,
                        "desired": "running",
                        "observed": "running",
                        "running": true,
                        "liveness": true,
                        "ready": true,
                        "pid": 8080,
                        "port": 15888,
                        "scheme": "http",
                    }),
                )
            }
        }
        _ => (404, json!({"ok": false})),
    });

    let out = Command::new(tofu_bin())
        .args([
            "ctl",
            "start",
            "--wait",
            "5",
            "--project",
            &project_str,
            "--supervisor-port",
            &server.port.to_string(),
            "--json",
        ])
        .env_remove("PORT")
        .env_remove("BIND_HOST")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["ready"], json!(true));
    assert_eq!(payload["observed"], json!("running"));
    assert!(poll_count.load(Ordering::SeqCst) >= 2);

    let reqs = server.requests();
    let start_req = reqs.iter().find(|r| r.path == "/start").unwrap();
    assert_eq!(start_req.body["serverEnv"]["PORT"], json!("15888"));
    assert_eq!(start_req.body["serverEnv"]["BIND_HOST"], json!("127.0.0.1"));
    assert!(start_req.body["serverEnv"].get("DATABASE_URL").is_none());
}

#[test]
fn help_and_human_output_and_invalid_cli_arguments() {
    let help = Command::new(tofu_bin()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("tofu"));
    assert!(help_text.contains("manager"));
    assert!(help_text.contains("ctl"));
    assert!(help_text.contains("doctor"));
    assert!(help_text.contains("sql-authority"));

    let ctl_help = Command::new(tofu_bin())
        .args(["ctl", "--help"])
        .output()
        .unwrap();
    assert!(ctl_help.status.success());
    assert!(String::from_utf8_lossy(&ctl_help.stdout).contains("reload"));

    let mgr_help = Command::new(tofu_bin())
        .args(["manager", "--help"])
        .output()
        .unwrap();
    assert!(mgr_help.status.success());

    let human_ver = Command::new(tofu_bin()).arg("version").output().unwrap();
    assert!(human_ver.status.success());
    assert!(String::from_utf8_lossy(&human_ver.stdout).contains("tofu "));

    let unknown = Command::new(tofu_bin())
        .arg("nonexistent-command")
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(2));

    let bad_port = Command::new(tofu_bin())
        .args(["ctl", "status", "--supervisor-port", "99999"])
        .output()
        .unwrap();
    assert_eq!(bad_port.status.code(), Some(2));
}
