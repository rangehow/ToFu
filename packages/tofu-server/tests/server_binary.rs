//! Black-box integration tests for the Rust-only composition binary.
//!
//! The test starts `tofu-server serve` on an ephemeral loopback port with no
//! storage authority and no Python origin, then proves:
//! - a native route (`/api/health`) answers;
//! - an unknown path is a local `404` with no proxy hop;
//! - a resident-execution start is a typed `503 execution_host_unavailable`;
//! - the process has no child process (no Python fallback);
//! - `tofu-server check` reports the same truthful gaps;
//! - a named `TOFU_FRONT_UPSTREAM` cannot start.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct RunningServer {
    child: Child,
    address: SocketAddr,
    stderr: Arc<Mutex<String>>,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_tofu-server")
}

#[test]
fn storage_probe_checks_authenticated_readiness_and_local_liveness() {
    use serde_json::json;
    use tofu_sql_authority::backend::{Backend, Config};
    use tofu_sql_authority::server::Server;

    let root = tempfile::tempdir().expect("private storage-probe fixture");
    let connection = root.path().join("connection.json");
    let probe = |args: &[&str]| {
        base_command()
            .arg("probe-storage")
            .args(args)
            .env("TOFU_STORAGE_CONNECTION_FILE", &connection)
            .env("TOFU_DATA_DIR", root.path().join("unused-project-data"))
            .output()
            .expect("invoke storage probe")
    };
    assert_eq!(probe(&[]).status.code(), Some(2));
    assert_eq!(probe(&["--liveness"]).status.code(), Some(2));

    let backend = Arc::new(Backend::start(Config::for_data_dir(root.path().join("sql"))).unwrap());
    let token = "a-private-probe-fixture-token-for-native-sql";
    let sidecar = Server::new(backend.clone(), token.to_owned(), false);
    let socket = Server::bind().unwrap();
    let address = socket.local_addr().unwrap();
    let accept = {
        let sidecar = sidecar.clone();
        std::thread::spawn(move || sidecar.serve(socket))
    };
    let write_document = |token: &str| {
        std::fs::write(
            &connection,
            json!({
                "backend": "sqlite",
                "protocol": "storage.v1",
                "host": "127.0.0.1",
                "port": address.port(),
                "ownerId": 1,
                "token": token,
            })
            .to_string(),
        )
        .unwrap();
    };
    write_document(token);
    let ready = probe(&[]);
    write_document("an-invalid-probe-token-for-authenticated-sql");
    let denied = probe(&[]);
    write_document(token);

    sidecar.stop();
    let _ = TcpStream::connect(address).unwrap();
    accept.join().unwrap();
    backend.close();

    assert!(ready.status.success(), "{ready:?}");
    assert_eq!(denied.status.code(), Some(2));
    assert_eq!(probe(&[]).status.code(), Some(2));
    assert!(probe(&["--liveness"]).status.success());
    assert!(!root.path().join("unused-project-data").exists());
}

fn scratch(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("tofu-server-test-{}-{name}", std::process::id()));
    let data = path.join("data");
    std::fs::create_dir_all(&data).expect("create scratch data dir");
    std::fs::write(path.join("index.html"), "<!doctype html><title>t</title>")
        .expect("write scratch index");
    path
}

fn base_command() -> Command {
    let mut command = Command::new(binary());
    command
        .env_remove("TOFU_FRONT_UPSTREAM")
        .env_remove("TOFU_PUSH_SECRET")
        .env_remove("TOFU_PUSH_BRIDGE")
        .env_remove("TOFU_FRONT_PROXY_SECRET")
        .env_remove("TOFU_STORAGE_CONNECTION_FILE")
        .env_remove("TOFUDB_OWNER_ID")
        .env_remove("TOFU_AUTH_MODE")
        .env_remove("TOFU_NATIVE_PROVIDER_BASE_URL")
        .env_remove("TOFU_NATIVE_PROVIDER_API_KEY")
        .env_remove("TOFU_NATIVE_PROVIDER_PROTOCOL");
    command
}

fn start_server(name: &str) -> RunningServer {
    start_server_with_provider(name, "http://127.0.0.1:9/v1")
}

fn start_server_with_provider(name: &str, provider_base_url: &str) -> RunningServer {
    let root = scratch(name);
    let mut child = base_command()
        .arg("serve")
        .current_dir(&root)
        .env("TOFU_PROJECT_PATH", &root)
        .env("TOFU_FRONT_LISTEN", "127.0.0.1:0")
        .env("TOFU_FRONT_STATIC", root.join("static"))
        .env("TOFU_FRONT_INDEX", root.join("index.html"))
        .env("TOFU_DATA_DIR", root.join("data"))
        .env("TOFU_NATIVE_PROVIDER_BASE_URL", provider_base_url)
        .env("TOFU_NATIVE_PROVIDER_PROTOCOL", "openai")
        .env("HOME", &root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tofu-server");

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_text = Arc::new(Mutex::new(String::new()));
    {
        let stderr_text = Arc::clone(&stderr_text);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(mut sink) = stderr_text.lock() {
                    sink.push_str(&line);
                }
                line.clear();
            }
        });
    }

    let (sender, receiver) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let address = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining) {
            Ok(line) => {
                if let Some(raw) = line.strip_prefix("tofu-server listening on http://") {
                    break raw.parse::<SocketAddr>().expect("listener address");
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                let diagnostics = stderr_text
                    .lock()
                    .map(|text| text.clone())
                    .unwrap_or_default();
                panic!("server did not report a listener; stderr:\n{diagnostics}");
            }
            Err(RecvTimeoutError::Disconnected) => {
                let diagnostics = stderr_text
                    .lock()
                    .map(|text| text.clone())
                    .unwrap_or_default();
                panic!("server exited before listening; stderr:\n{diagnostics}");
            }
        }
    };

    RunningServer {
        child,
        address,
        stderr: stderr_text,
    }
}

fn request(address: SocketAddr, raw: &str) -> String {
    let mut stream =
        TcpStream::connect_timeout(&address, Duration::from_secs(5)).expect("connect server");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(raw.as_bytes()).expect("write request");
    stream.flush().unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read response");
    String::from_utf8_lossy(&response).into_owned()
}

fn get(address: SocketAddr, path: &str) -> String {
    request(
        address,
        &format!("GET {path} HTTP/1.1\r\nHost: tofu-server-test\r\nConnection: close\r\n\r\n"),
    )
}

fn process_children(pid: u32) -> Vec<(u32, String)> {
    let mut children = Vec::new();
    let task_dir = format!("/proc/{pid}/task");
    let Ok(entries) = std::fs::read_dir(&task_dir) else {
        return children;
    };
    for entry in entries.flatten() {
        let children_path = entry.path().join("children");
        let Ok(text) = std::fs::read_to_string(children_path) else {
            continue;
        };
        for raw in text.split_whitespace() {
            let Ok(child_pid) = raw.parse::<u32>() else {
                continue;
            };
            let cmdline = std::fs::read_to_string(format!("/proc/{child_pid}/cmdline"))
                .unwrap_or_default()
                .replace('\0', " ");
            children.push((child_pid, cmdline.trim().to_owned()));
        }
    }
    children.sort();
    children.dedup();
    children
}

#[test]
fn serves_native_routes_and_never_proxies_or_spawns_python() {
    let server = start_server("serve");
    let address = server.address;

    let health = get(address, "/api/health");
    assert!(
        health.starts_with("HTTP/1.1 200"),
        "native health route failed:\n{health}"
    );
    assert!(
        health.contains("\"ok\":true"),
        "native health body missing ok:\n{health}"
    );
    assert!(
        health.contains("\"service\":\"tofu-front-host\""),
        "health is served by the native front:\n{health}"
    );

    let unknown = get(address, "/definitely-not-a-route");
    assert!(
        unknown.starts_with("HTTP/1.1 404"),
        "unknown path must be local 404:\n{unknown}"
    );
    assert!(
        !unknown.to_ascii_lowercase().contains("x-upstream"),
        "no proxy response header may appear:\n{unknown}"
    );

    let unknown_v4 = get(address, "/api/v4/not-a-route");
    assert!(
        unknown_v4.starts_with("HTTP/1.1 404"),
        "unknown v4 path must be local 404:\n{unknown_v4}"
    );
    assert!(
        unknown_v4.contains("application/problem+json"),
        "unknown v4 path keeps the RFC 7807 envelope:\n{unknown_v4}"
    );
    assert!(
        unknown_v4.contains("\"code\":\"not_found\""),
        "unknown v4 path carries the native code:\n{unknown_v4}"
    );

    let native_body = serde_json::json!({
        "kind": "native-turn",
        "taskId": "native-task-1",
        "conversationId": "conv-native-1",
        "turnId": "turn-native-1",
        "attemptId": "attempt-native-1",
        "model": "native-model",
        "messages": [{"role": "user", "content": "native start"}]
    });
    let native_body = native_body.to_string();
    let started = request(
        address,
        &format!(
            "POST /api/v4/tasks/start HTTP/1.1\r\nHost: tofu-server-test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            native_body.len(),
            native_body
        ),
    );
    assert!(
        started.starts_with("HTTP/1.1 200"),
        "the native start must be admitted by the route:\n{started}"
    );
    assert!(
        started.contains("\"kind\":\"native-turn\""),
        "the native start receipt is rendered:\n{started}"
    );
    assert!(
        started.contains("\"deduped\":false"),
        "the first native start is not a duplicate:\n{started}"
    );

    let aborted = request(
        address,
        "POST /api/v4/chat/abort/native-task-1 HTTP/1.1\r\nHost: tofu-server-test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    assert!(
        aborted.starts_with("HTTP/1.1 200"),
        "the native chat-abort route is admitted:\n{aborted}"
    );

    let missing_kind = request(
        address,
        "POST /api/v4/tasks/start HTTP/1.1\r\nHost: tofu-server-test\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
    assert!(
        missing_kind.starts_with("HTTP/1.1 400"),
        "missing task kind must be rejected with 400 bad request:\n{missing_kind}"
    );
    assert!(
        missing_kind.contains("invalid_request"),
        "typed invalid_request code is rendered:\n{missing_kind}"
    );

    let retired_body = r#"{"kind":"retired-python-starter"}"#;
    let refused = request(
        address,
        &format!(
            "POST /api/v4/tasks/start HTTP/1.1\r\nHost: tofu-server-test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            retired_body.len(),
            retired_body
        ),
    );
    assert!(
        refused.starts_with("HTTP/1.1 501"),
        "an unknown/retired task kind must be a typed unsupported operation:\n{refused}"
    );
    assert!(
        refused.contains("execution_operation_unsupported"),
        "typed execution code is rendered:\n{refused}"
    );

    // Deterministically observe that `native-task-1` has reached a terminal
    // state after abort instead of sleeping a fixed wall-clock interval.
    let settle_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let tasks_raw = get(address, "/api/v4/tasks");
        assert!(
            tasks_raw.starts_with("HTTP/1.1 200"),
            "task snapshot route failed:\n{tasks_raw}"
        );
        let body = tasks_raw
            .split_once("\r\n\r\n")
            .expect("HTTP body separator")
            .1;
        let doc: serde_json::Value = serde_json::from_str(body).expect("tasks snapshot JSON");
        let settled = doc["data"]["tasks"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["task_id"] == "native-task-1"))
            .and_then(|row| row["status"].as_str())
            .is_some_and(|status| !matches!(status, "running" | "cancelling"));
        if settled {
            break;
        }
        assert!(
            Instant::now() < settle_deadline,
            "aborted native-task-1 did not settle before deadline; tasks={doc}"
        );
        std::thread::yield_now();
    }
    let children = process_children(server.child.id());
    assert!(
        children.is_empty(),
        "tofu-server spawned child processes (possible Python fallback): {children:?}"
    );
    let maps = std::fs::read_to_string(format!("/proc/{}/maps", server.child.id()))
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        !maps.contains("libpython"),
        "tofu-server must not embed a Python runtime"
    );

    let stderr = server
        .stderr
        .lock()
        .map(|text| text.clone())
        .unwrap_or_default();
    assert!(
        stderr.contains("event=server.listening"),
        "startup is logged:\n{stderr}"
    );
    assert!(
        stderr.contains("native-core"),
        "boot report names the native execution owner:\n{stderr}"
    );
}

#[test]
fn check_reports_the_truthful_composition_without_binding() {
    let root = scratch("check");
    let output = base_command()
        .arg("check")
        .env("TOFU_FRONT_STATIC", root.join("static"))
        .env("TOFU_FRONT_INDEX", root.join("index.html"))
        .env("TOFU_DATA_DIR", root.join("data"))
        .env("HOME", &root)
        .output()
        .expect("run tofu-server check");
    assert!(
        output.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("check prints JSON");
    assert_eq!(report["mode"], "rust-only");
    assert_eq!(report["pythonProxy"], "disabled");
    assert_eq!(report["nativeRoutes"]["mounted"], true);
    assert_eq!(report["storage"]["mode"], "unconfigured");
    assert_eq!(report["conversationSse"]["mounted"], false);
    assert_eq!(report["push"]["socketDoor"], true);
    assert_eq!(report["execution"]["available"], true);
    assert_eq!(report["execution"]["owner"], "native-core");
    assert_eq!(report["engine"]["available"], false);
    assert_eq!(report["engine"]["owner"], "tofu-core-rs");
    assert_eq!(report["manager"]["kind"], "external-supervisor");
    assert_eq!(report["manager"]["restartSupported"], false);
}

#[test]
fn storage_connection_file_composes_client_auth_sse_and_routes() {
    let root = scratch("storage");
    let connection = root.join("storage-connection.json");
    std::fs::write(
        &connection,
        r#"{"host":"127.0.0.1","port":1,"token":"0123456789abcdef0123456789abcdef","tenantId":1}"#,
    )
    .expect("write storage connection document");
    let output = base_command()
        .arg("check")
        .env("TOFU_FRONT_STATIC", root.join("static"))
        .env("TOFU_FRONT_INDEX", root.join("index.html"))
        .env("TOFU_DATA_DIR", root.join("data"))
        .env("TOFU_STORAGE_CONNECTION_FILE", &connection)
        .env("TOFUDB_OWNER_ID", "7")
        .env("HOME", &root)
        .output()
        .expect("run tofu-server check");
    assert!(
        output.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("check prints JSON");
    assert_eq!(report["storage"]["mode"], "native-client");
    assert_eq!(report["storage"]["ownerId"], 7);
    assert_eq!(report["conversationSse"]["mounted"], true);
    assert_eq!(report["nativeRoutes"]["mounted"], true);
}

#[test]
fn named_python_upstream_is_refused() {
    let output = base_command()
        .arg("check")
        .env("TOFU_FRONT_UPSTREAM", "http://127.0.0.1:15000")
        .output()
        .expect("run tofu-server check");
    assert_eq!(output.status.code(), Some(2), "config refusal exit code");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("never proxies"),
        "refusal explains the no-proxy contract:\n{stderr}"
    );
}

#[cfg(unix)]
fn provider_round(
    listener: &std::net::TcpListener,
    delta: serde_json::Value,
    finish: &str,
) -> String {
    let (mut stream, _) = listener.accept().expect("provider connection");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut request = BufReader::new(&mut stream);
    let mut length = None;
    loop {
        let mut line = String::new();
        assert!(
            request.read_line(&mut line).unwrap() > 0,
            "provider request headers"
        );
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
    }
    let mut request_body = vec![0; length.expect("provider content length")];
    request.read_exact(&mut request_body).unwrap();
    let body = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}),
    );
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body,
    )
    .unwrap();
    String::from_utf8(request_body).unwrap()
}

#[test]
#[cfg(unix)]
fn interrupt_stops_the_current_command_and_the_turn_requests_another_round() {
    use std::net::TcpListener;

    let workspace = scratch("interrupt-workspace");
    let readiness = workspace.join("command-is-ready");
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let provider_addr = provider.local_addr().unwrap();
    let (sender, next_request) = mpsc::channel();
    std::thread::spawn(move || {
        let arguments = serde_json::json!({
            "command": "printf 'partial-before-interrupt\n'; touch command-is-ready; sleep 15"
        });
        provider_round(
            &provider,
            serde_json::json!({"tool_calls": [{
                "index": 0, "id": "command-1", "type": "function",
                "function": {"name": "run_command", "arguments": arguments.to_string()},
            }]}),
            "tool_calls",
        );
        let followup = provider_round(
            &provider,
            serde_json::json!({"content": "Turn continued after the interruption"}),
            "stop",
        );
        sender.send(followup).unwrap();
    });

    let server =
        start_server_with_provider("interrupt-server", &format!("http://{provider_addr}/v1"));
    let missing = request(
        server.address,
        "POST /api/v4/chat/interrupt-command/missing HTTP/1.1\r\nHost: tofu-server-test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    let start = serde_json::json!({
        "kind": "native-turn",
        "taskId": "interrupt-task",
        "conversationId": "interrupt-conversation",
        "turnId": "interrupt-turn",
        "attemptId": "interrupt-attempt",
        "model": "native-model",
        "prompt": "Run the command",
        "workspace": workspace,
        "provider": {"protocol": "openai"}
    })
    .to_string();
    let started = request(
        server.address,
        &format!(
            "POST /api/v4/tasks/start HTTP/1.1\r\nHost: tofu-server-test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            start.len(), start,
        ),
    );
    assert!(started.starts_with("HTTP/1.1 200"), "{started}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !readiness.is_file() {
        assert!(
            Instant::now() < deadline,
            "foreground command did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let interrupted = request(
        server.address,
        "POST /api/v4/chat/interrupt-command/interrupt-task HTTP/1.1\r\nHost: tofu-server-test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    assert!(interrupted.starts_with("HTTP/1.1 200"), "{interrupted}");
    assert!(
        interrupted.contains("\"interrupted\":true"),
        "{interrupted}"
    );
    let followup = next_request
        .recv_timeout(Duration::from_secs(10))
        .expect("the Turn requests another round after the command stops");
    let document: serde_json::Value = serde_json::from_str(&followup).unwrap();
    let response = document["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let output = response["content"].as_str().unwrap();
    assert!(output.contains("partial-before-interrupt"), "{output}");
    assert!(output.contains("[Command interrupted by user]"), "{output}");
    let idle = request(
        server.address,
        "POST /api/v4/chat/interrupt-command/interrupt-task HTTP/1.1\r\nHost: tofu-server-test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    assert!(idle.starts_with("HTTP/1.1 200"), "{idle}");
    assert!(idle.contains("\"interrupted\":false"), "{idle}");
}

#[test]
#[cfg(unix)]
fn background_moves_only_the_matching_live_round_and_reports_activity() {
    let workspace = scratch("handoff-workspace");
    let ready = workspace.join("command-is-ready");
    let release = workspace.join("finish-command");
    let finished = workspace.join("command-finished");
    let _ = std::fs::remove_file(&ready);
    let _ = std::fs::remove_file(&release);
    let _ = std::fs::remove_file(&finished);
    let provider = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let provider_addr = provider.local_addr().unwrap();
    let (sender, next_request) = mpsc::channel();
    std::thread::spawn(move || {
        let arguments = serde_json::json!({
            "command": "touch command-is-ready; for tick in $(seq 1 100); do if test -f finish-command; then touch command-finished; exit 0; fi; sleep 0.1; done; exit 1"
        });
        provider_round(
            &provider,
            serde_json::json!({"tool_calls": [{
                "index": 0, "id": "handoff-call", "type": "function",
                "function": {"name": "run_command", "arguments": arguments.to_string()},
            }]}),
            "tool_calls",
        );
        let followup = provider_round(
            &provider,
            serde_json::json!({"content": "Turn continued after handing off the command"}),
            "stop",
        );
        sender.send(followup).unwrap();
    });

    let server =
        start_server_with_provider("handoff-server", &format!("http://{provider_addr}/v1"));
    let start = serde_json::json!({
        "kind": "native-turn",
        "taskId": "handoff-task",
        "conversationId": "handoff-conversation",
        "turnId": "handoff-turn",
        "attemptId": "handoff-attempt",
        "model": "native-model",
        "prompt": "Run the command",
        "workspace": workspace,
        "provider": {"protocol": "openai"}
    })
    .to_string();
    let post = |path: &str, data: &str| {
        request(server.address, &format!(
            "POST {path} HTTP/1.1\r\nHost: tofu-server-test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
            data.len(),
        ))
    };
    let started = post("/api/v4/tasks/start", &start);
    assert!(started.starts_with("HTTP/1.1 200"), "{started}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.is_file() {
        assert!(
            Instant::now() < deadline,
            "foreground command did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let path = "/api/v4/chat/background-command/handoff-task";
    let wrong_round = post(path, r#"{"roundNum":2,"toolCallId":"handoff-call"}"#);
    assert!(wrong_round.starts_with("HTTP/1.1 200"), "{wrong_round}");
    assert!(
        wrong_round.contains("\"backgrounded\":false"),
        "{wrong_round}"
    );
    assert!(wrong_round.contains("no_active_command"), "{wrong_round}");
    let handed_off = post(path, r#"{"roundNum":1,"toolCallId":"handoff-call"}"#);
    assert!(handed_off.starts_with("HTTP/1.1 200"), "{handed_off}");
    assert!(handed_off.contains("\"backgrounded\":true"), "{handed_off}");

    let followup = next_request.recv_timeout(Duration::from_secs(5)).unwrap();
    let request: serde_json::Value = serde_json::from_str(&followup).unwrap();
    let result = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let output = result["content"].as_str().unwrap();
    let command_id = output
        .split_once("[backgrounded: command_id=")
        .and_then(|(_, value)| value.split_whitespace().next())
        .expect("tool result carries the handoff handle");
    assert!(
        !finished.is_file(),
        "the Turn continued while the command was still running"
    );
    let activity = get(server.address, "/api/v4/activity/background");
    assert!(activity.starts_with("HTTP/1.1 200"), "{activity}");
    let activity: serde_json::Value =
        serde_json::from_str(activity.split_once("\r\n\r\n").unwrap().1).expect("activity JSON");
    let commands = activity["data"]["backgroundCommands"].as_array().unwrap();
    let command = commands
        .iter()
        .find(|item| item["command_id"] == command_id)
        .unwrap();
    assert_eq!(command["conv_id"], "handoff-conversation");
    assert_eq!(command["status"], "running");
    assert!(command["elapsed_s"].is_u64());
    std::fs::write(&release, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !finished.is_file() {
        assert!(
            Instant::now() < deadline,
            "the detached command did not finish"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn push_socket_does_not_require_an_upstream_bridge() {
    let output = base_command()
        .arg("check")
        .env("TOFU_PUSH_SECRET", "secret")
        .output()
        .expect("run tofu-server check");
    assert!(output.status.success(), "{:?}", output.stderr);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("boot report");
    assert_eq!(report["push"]["socketDoor"], true);
    assert_eq!(report["push"]["controlRpc"], true);
}

#[test]
fn composition_runs_without_python_or_server_py_on_path_and_refuses_legacy_upstream() {
    let root = scratch("pure-rust-composition");
    let isolated_bin = root.join("empty-bin");
    std::fs::create_dir_all(&isolated_bin).expect("create empty PATH dir");

    // 1. Direct library composition succeeds with zero storage, zero server.py,
    // and reports standalone rust-only mode with native-core execution.
    let config = tofu_server::ServerConfig {
        listen: "127.0.0.1:0".parse().expect("loopback socket addr"),
        static_root: root.join("static"),
        index_file: root.join("index.html"),
        data_dir: root.join("data"),
        storage: None,
        log_level: tofu_server::LogLevel::Info,
    };
    let composition = tofu_server::composition::compose_with_resident(config, None)
        .expect("standalone compose succeeds");
    let report = composition.boot_report().to_json();
    assert_eq!(report["mode"], "rust-only");
    assert_eq!(report["pythonProxy"], "disabled");
    assert_eq!(report["nativeRoutes"]["mounted"], true);
    assert_eq!(report["execution"]["available"], true);
    assert_eq!(report["execution"]["owner"], "native-core");
    assert_eq!(report["push"]["socketDoor"], true);
    drop(composition);

    // 2. CLI `check` succeeds with an empty PATH (no python / python3 / server.py).
    let check = base_command()
        .arg("check")
        .env("PATH", &isolated_bin)
        .env("TOFU_PROJECT_PATH", &root)
        .env("TOFU_FRONT_STATIC", root.join("static"))
        .env("TOFU_FRONT_INDEX", root.join("index.html"))
        .env("TOFU_DATA_DIR", root.join("data"))
        .env("HOME", &root)
        .output()
        .expect("run tofu-server check with empty PATH");
    assert!(
        check.status.success(),
        "check must succeed without Python on PATH: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    let cli_report: serde_json::Value =
        serde_json::from_slice(&check.stdout).expect("check JSON report");
    assert_eq!(cli_report["mode"], "rust-only");
    assert_eq!(cli_report["pythonProxy"], "disabled");

    // 3. Pointing TOFU_FRONT_UPSTREAM at a legacy Python origin is refused with
    // exit code 2 even when PATH is empty.
    let refused = base_command()
        .arg("check")
        .env("PATH", &isolated_bin)
        .env("TOFU_PROJECT_PATH", &root)
        .env("TOFU_FRONT_UPSTREAM", "http://127.0.0.1:15000")
        .output()
        .expect("run tofu-server check with legacy upstream");
    assert_eq!(refused.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("never proxies") && stderr.contains("Python"),
        "refusal must explain the no-Python-proxy contract:\n{stderr}"
    );
}

#[test]
fn sigterm_exits_within_the_runtime_join_deadline() {
    let mut server = start_server("sigterm-exit");
    let pid = server.child.id().to_string();
    let signal = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("send SIGTERM");
    assert!(signal.success(), "kill -TERM {pid} failed: {signal:?}");

    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(status) = server.child.try_wait().expect("poll server exit") {
            assert!(
                status.success(),
                "server exited after SIGTERM with {status:?}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "server did not exit within the runtime join deadline after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn local_kernel_enforces_stdin_secret_loopback_host_fence_and_listening_json() {
    let valid_secret = format!("tofu_admin_{}", "0123456789abcdef".repeat(4));

    // 1. Missing or malformed stdin secret fails closed with exit code 2 and never echoes secret.
    for (label, stdin_payload, leaked_fragment) in [
        ("empty_stdin", "", ""),
        (
            "wrong_prefix",
            "tofu_live_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n",
            "tofu_live_0123456789abcdef",
        ),
        ("short_secret", "tofu_admin_deadbeef\n", "deadbeef"),
    ] {
        let root = scratch(&format!("lk-bad-{label}"));
        let mut child = base_command()
            .args(["serve", "--listen", "127.0.0.1:0"])
            .current_dir(&root)
            .env("TOFU_LOCAL_KERNEL", "1")
            .env("TOFU_AUTH_MODE", "private")
            .env("PORT", "0")
            .env("TOFU_PROJECT_PATH", &root)
            .env("TOFU_FRONT_STATIC", root.join("static"))
            .env("TOFU_FRONT_INDEX", root.join("index.html"))
            .env("TOFU_DATA_DIR", root.join("data"))
            .env("HOME", &root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn local kernel bad secret");
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(stdin_payload.as_bytes());
        }
        let output = child.wait_with_output().expect("wait bad secret");
        assert_eq!(
            output.status.code(),
            Some(2),
            "{label}: expected exit code 2, got {:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stdout.is_empty(),
            "{label}: stdout must remain empty on failed boot"
        );
        if !leaked_fragment.is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !stderr.contains(leaked_fragment),
                "{label}: stderr must never echo secret: {stderr}"
            );
        }
    }

    // 2. Valid stdin secret + PORT=0 + --listen 127.0.0.1:0 boots cleanly,
    // emits ONLY the LaunchProtocol.parseListening JSON line on stdout,
    // enforces the 127.0.0.1:<port> Host fence, admits Bearer & cookie auth,
    // and never creates .first_run_token.
    let root = scratch("lk-valid");
    let mut child = base_command()
        .args(["serve", "--listen", "127.0.0.1:0"])
        .current_dir(&root)
        .env("TOFU_LOCAL_KERNEL", "1")
        .env("TOFU_AUTH_MODE", "private")
        .env("BIND_HOST", "127.0.0.1")
        .env("PORT", "0")
        .env("TOFU_PROJECT_PATH", &root)
        .env("TOFU_FRONT_STATIC", root.join("static"))
        .env("TOFU_FRONT_INDEX", root.join("index.html"))
        .env("TOFU_DATA_DIR", root.join("data"))
        .env("HOME", &root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn local kernel valid");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        writeln!(stdin, "{valid_secret}").expect("write stdin secret");
        stdin.flush().expect("flush stdin");
    }

    let stdout = child.stdout.take().expect("stdout");
    let stderr = child.stderr.take().expect("stderr");
    let stderr_text = Arc::new(Mutex::new(String::new()));
    {
        let stderr_text = Arc::clone(&stderr_text);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(mut sink) = stderr_text.lock() {
                    sink.push_str(&line);
                }
                line.clear();
            }
        });
    }

    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let first_line = rx
        .recv_timeout(Duration::from_secs(20))
        .unwrap_or_else(|e| {
            let _ = child.kill();
            panic!(
                "local kernel did not emit listening JSON line ({e:?}); stderr:\n{}",
                stderr_text.lock().unwrap()
            );
        });
    let parsed: serde_json::Value = serde_json::from_str(&first_line)
        .unwrap_or_else(|e| panic!("first stdout line must be JSON ({e}): {first_line:?}"));
    assert_eq!(parsed["event"], "listening", "line={first_line}");
    assert_eq!(parsed["host"], "127.0.0.1", "line={first_line}");
    let port = parsed["port"].as_u64().expect("port u64") as u16;
    assert!(port > 0, "port must be positive");
    assert_eq!(parsed["pid"].as_u64(), Some(u64::from(child.id())));
    let address: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let expected_host = format!("127.0.0.1:{port}");
    let server = RunningServer {
        child,
        address,
        stderr: stderr_text,
    };

    // Foreign Host header is refused with 403 even on /api/health.
    let foreign_host = request(
        server.address,
        "GET /api/health HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
    );
    assert!(
        foreign_host.starts_with("HTTP/1.1 403"),
        "foreign Host must return 403:\n{foreign_host}"
    );

    // Matching Host on /api/health succeeds.
    let health = request(
        server.address,
        &format!("GET /api/health HTTP/1.1\r\nHost: {expected_host}\r\nConnection: close\r\n\r\n"),
    );
    assert!(
        health.starts_with("HTTP/1.1 200"),
        "loopback Host /api/health must return 200:\n{health}"
    );

    // Protected route without credential or with wrong credential returns 401.
    let unauth = request(
        server.address,
        &format!(
            "GET /api/v4/server-config HTTP/1.1\r\nHost: {expected_host}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(
        unauth.starts_with("HTTP/1.1 401"),
        "missing credential must be 401 in private local kernel:\n{unauth}"
    );
    let wrong_bearer = request(
        server.address,
        &format!(
            "GET /api/v4/server-config HTTP/1.1\r\nHost: {expected_host}\r\nAuthorization: Bearer tofu_admin_{}\r\nConnection: close\r\n\r\n",
            "f".repeat(64)
        ),
    );
    assert!(
        wrong_bearer.starts_with("HTTP/1.1 401"),
        "wrong credential must be 401 in private local kernel:\n{wrong_bearer}"
    );

    // Bearer credential matching stdin secret is admitted immediately.
    let bearer_ok = request(
        server.address,
        &format!(
            "GET /api/v4/server-config HTTP/1.1\r\nHost: {expected_host}\r\nAuthorization: Bearer {valid_secret}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(
        bearer_ok.starts_with("HTTP/1.1 200"),
        "stdin Bearer secret must be admitted immediately:\n{bearer_ok}"
    );

    // Cookie: tofu_session=<secret> is also admitted immediately.
    let cookie_ok = request(
        server.address,
        &format!(
            "GET /api/v4/server-config HTTP/1.1\r\nHost: {expected_host}\r\nCookie: tofu_session={valid_secret}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(
        cookie_ok.starts_with("HTTP/1.1 200"),
        "stdin cookie secret must be admitted immediately:\n{cookie_ok}"
    );

    // No random .first_run_token file is ever created under TOFU_LOCAL_KERNEL=1.
    assert!(
        !root.join("data/config/.first_run_token").exists(),
        ".first_run_token must not be minted under TOFU_LOCAL_KERNEL=1"
    );
    // No extra stdout lines were printed after the single JSON listening record.
    assert!(
        rx.try_recv().is_err(),
        "stdout must contain ONLY the single listening JSON line"
    );
    let stderr_dump = server.stderr.lock().unwrap().clone();
    assert!(
        !stderr_dump.contains(&valid_secret),
        "stderr must never log the stdin secret"
    );
}
