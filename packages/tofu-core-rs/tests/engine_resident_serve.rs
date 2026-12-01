//! End-to-end integration tests for the resident `tofu-engine serve` daemon:
//! - Real isolated `tofu-db` authority (`tofu_db::daemon::serve_supervised`)
//! - Real mock HTTP/1.1 chunked SSE streaming provider server
//! - Real `tofu-engine serve` child binary (`env!("CARGO_BIN_EXE_tofu-engine")`)
//! - Atomic `0600` `--control-file` publication + `command_control_v1` RPCs
//!   (`health`, `active_turns`, `steer`, `abort`) with strict owner isolation
//! - Clean `SIGTERM` drain, control file removal, and exit code 0
//! - Real `SIGKILL` mid-turn + restart crash recovery via `engine::recovery`
//!   without re-entering already-settled mutating tools
//! - Concurrent demand-driven job execution proving zero pool/hardware caps

#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_core_rs::engine::resident::{CommandControlClient, ControlEndpoint, FORMAT};
use tofu_core_rs::engine::storage_v2::{
    dispatch_attempt_worker, read_all_task_events, read_attempt, read_checkpoint_archive,
    read_turn_record,
};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const AUTH_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const OWNER_ID: u64 = 7;
const TENANT_ID: u64 = 1;
const WATCHDOG: Duration = Duration::from_secs(20);

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn unique_test_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tofu-resident-{prefix}-{}-{seq}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct IsolatedTofuDb {
    db_dir: PathBuf,
    lease: Option<UnixStream>,
    worker: Option<JoinHandle<()>>,
    port: u16,
}

impl IsolatedTofuDb {
    fn open_or_init(db_dir: PathBuf) -> Self {
        if !db_dir.exists() {
            drop(Engine::initialize(&db_dir).unwrap());
        }
        let config = DaemonConfig::new(
            &db_dir,
            OWNER_ID,
            Some(TENANT_ID),
            &mut AUTH_SECRET.to_vec(),
        )
        .unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        Self {
            db_dir,
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
        }
    }

    fn write_storage_config(&self, path: &Path) {
        let cfg = json!({
            "backend": "tofudb",
            "host": "127.0.0.1",
            "port": self.port,
            "owner_user_id": OWNER_ID,
            "tenant_id": TENANT_ID,
            "token": std::str::from_utf8(AUTH_SECRET).unwrap(),
            "authority_id": format!("tofudb:127.0.0.1:{}", self.port),
        });
        fs::write(path, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                AUTH_SECRET,
                OWNER_ID,
                Some(TENANT_ID),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }

    fn shutdown(mut self) -> PathBuf {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
        self.db_dir.clone()
    }
}

impl Drop for IsolatedTofuDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct ResidentChild {
    child: Child,
    readiness: Value,
    stderr_path: PathBuf,
}

impl ResidentChild {
    fn spawn(
        storage_config: &Path,
        data_root: &Path,
        control_file: &Path,
        provider_base_url: &str,
        worker_id: &str,
        stderr_path: PathBuf,
    ) -> Self {
        let stderr_file = File::create(&stderr_path).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-engine"))
            .args([
                "serve",
                "--storage-config",
                storage_config.to_str().unwrap(),
                "--data-root",
                data_root.to_str().unwrap(),
                "--control-file",
                control_file.to_str().unwrap(),
                "--provider-base-url",
                provider_base_url,
                "--worker-id",
                worker_id,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) > 0 {
                let _ = tx.send(line);
            }
        });
        let raw_line = rx.recv_timeout(WATCHDOG).unwrap_or_else(|_| {
            let err = fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!("tofu-engine serve did not emit execution.ready; stderr:\n{err}");
        });
        let readiness: Value = serde_json::from_str(&raw_line).unwrap();
        Self {
            child,
            readiness,
            stderr_path,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn terminate_and_expect_clean_exit(mut self) {
        let pid = self.child.id() as libc::pid_t;
        // SAFETY: sending SIGTERM to our owned child process.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let deadline = Instant::now() + WATCHDOG;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                if !status.success() {
                    let err = fs::read_to_string(&self.stderr_path).unwrap_or_default();
                    panic!("tofu-engine serve exited with {status} after SIGTERM; stderr:\n{err}");
                }
                return;
            }
            assert!(
                Instant::now() < deadline,
                "tofu-engine serve did not exit cleanly after SIGTERM; stderr:\n{}",
                fs::read_to_string(&self.stderr_path).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn sigkill_and_reap(mut self) -> u32 {
        let pid = self.child.id();
        self.child.kill().unwrap();
        let status = self.child.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        pid
    }
}

impl Drop for ResidentChild {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn enqueue_turn(
    client: &StorageV2Client,
    conversation_id: &str,
    prompt: &str,
    config: Value,
    cmd_suffix: &str,
) -> (String, String, String) {
    let now = now_unix_ms();
    let pair_cmd = format!("pair-{cmd_suffix}");
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conversation_id,
                "user_id": OWNER_ID,
                "command_id": pair_cmd,
                "input_projection": {"content": prompt},
                "config": config,
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": format!("resident test {cmd_suffix}"),
                    "createdAt": now,
                    "settings": {},
                },
            })
            .as_object(),
            Some(&pair_cmd),
            None,
        )
        .unwrap();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = format!("conversation-attempt:{attempt_id}");
    dispatch_attempt_worker(
        client,
        OWNER_ID,
        &attempt_id,
        now,
        &format!("dispatch-{cmd_suffix}"),
    )
    .unwrap();
    (turn_id, attempt_id, task_id)
}

fn wait_until<T>(label: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WATCHDOG;
    loop {
        if let Some(val) = f() {
            return val;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        thread::sleep(Duration::from_millis(25));
    }
}

fn read_http_post_json(socket: &mut TcpStream) -> Value {
    let mut reader = BufReader::new(socket.try_clone().unwrap());
    let mut line = String::new();
    let mut length = 0usize;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).unwrap();
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = val.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn sse_chunk(socket: &mut TcpStream, payload: &str) -> std::io::Result<()> {
    write!(socket, "{:x}\r\n{}\r\n", payload.len(), payload)?;
    socket.flush()
}

fn sse_text(text: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices": [{"delta": {"content": text}}]})
    )
}

fn sse_tool_call(id: &str, name: &str, arguments: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": arguments}
                    }]
                }
            }]
        })
    )
}

fn sse_finish(reason: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices": [{"delta": {}, "finish_reason": reason}]})
    )
}

struct MockHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(handler: impl Fn(TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            for incoming in listener.incoming() {
                if stop_clone.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = incoming else {
                    continue;
                };
                if stop_clone.load(Ordering::SeqCst) {
                    break;
                }
                let h = Arc::clone(&handler);
                workers.push(thread::spawn(move || h(stream)));
            }
            for w in workers {
                let _ = w.join();
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_worker_job(client: &StorageV2Client, task_id: &str) -> Value {
    client
        .query(
            "worker_job.get",
            json!({"task_id": task_id, "user_id": OWNER_ID}).as_object(),
            None,
            None,
        )
        .unwrap()
}

#[test]
fn resident_serve_end_to_end_turn_live_controls_steer_abort_and_sigterm_drain() {
    let root = unique_test_dir("e2e");
    let db_dir = root.join("db");
    let data_root = root.join("data");
    let storage_cfg = root.join("storage.json");
    let control_file = root.join("control.json");
    let stderr_path = root.join("engine.stderr");

    let db = IsolatedTofuDb::open_or_init(db_dir);
    db.write_storage_config(&storage_cfg);
    let client = db.client();

    let (r1_entered_tx, r1_entered_rx) = mpsc::channel::<()>();
    let (r1_release_tx, r1_release_rx) = mpsc::channel::<()>();
    let r1_entered_tx = Mutex::new(Some(r1_entered_tx));
    let r1_release_rx = Mutex::new(r1_release_rx);

    let (abort_entered_tx, abort_entered_rx) = mpsc::channel::<()>();
    let (abort_release_tx, abort_release_rx) = mpsc::channel::<()>();
    let abort_entered_tx = Mutex::new(Some(abort_entered_tx));
    let abort_release_rx = Mutex::new(abort_release_rx);

    let recorded_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded_requests);

    let provider = MockHttpServer::start(move |mut socket| {
        let body = read_http_post_json(&mut socket);
        recorded_clone.lock().unwrap().push(body.clone());
        let messages = body["messages"].as_array().unwrap();
        let first_user = messages[0]["content"].as_str().unwrap_or("");
        let has_tool_result = messages.iter().any(|m| m["role"] == "tool");

        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();

        if first_user.contains("ABORT_ME") {
            let _ = sse_chunk(&mut socket, &sse_text("Partial before abort"));
            if let Some(tx) = abort_entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            // Hold stream open until client aborts or test exits.
            let _ = abort_release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            return;
        }

        if !has_tool_result {
            // Round 1: emit partial text, wait while test inspects `active_turns` + sends `steer`,
            // then emit a write_file tool call so Round 2 observes the live steer!
            let _ = sse_chunk(&mut socket, &sse_text("Planning "));
            if let Some(tx) = r1_entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = r1_release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            let call = sse_tool_call(
                "call-write-1",
                "write_file",
                r#"{"path":"note.txt","content":"hello from tool"}"#,
            );
            let _ = sse_chunk(
                &mut socket,
                &(call + &sse_finish("tool_calls") + "data: [DONE]\n\n"),
            );
            let _ = socket.write_all(b"0\r\n\r\n");
            let _ = socket.flush();
        } else {
            // Round 2: stream final answer in two incremental chunks.
            let _ = sse_chunk(&mut socket, &sse_text("Steered "));
            let _ = sse_chunk(
                &mut socket,
                &(sse_text("answer.") + &sse_finish("stop") + "data: [DONE]\n\n"),
            );
            let _ = socket.write_all(b"0\r\n\r\n");
            let _ = socket.flush();
        }
    });

    let child = ResidentChild::spawn(
        &storage_cfg,
        &data_root,
        &control_file,
        &provider.base_url(),
        "worker-e2e-1",
        stderr_path,
    );

    // 1. Verify structured readiness line + atomic 0600 control file + `health` RPC.
    assert_eq!(child.readiness["event"], "execution.ready");
    assert_eq!(child.readiness["pid"], child.pid());
    assert_eq!(
        child.readiness["controlFile"],
        control_file.to_string_lossy().as_ref()
    );

    let meta = fs::metadata(&control_file).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let raw_ctrl: Value =
        serde_json::from_str(&fs::read_to_string(&control_file).unwrap()).unwrap();
    assert_eq!(raw_ctrl["protocol"], FORMAT);
    assert_eq!(raw_ctrl["format"], FORMAT);
    assert_eq!(raw_ctrl["host"], "127.0.0.1");
    assert_eq!(raw_ctrl["pid"], child.pid());
    assert_eq!(raw_ctrl["token"].as_str().unwrap().len(), 64);

    let endpoint = ControlEndpoint::from_file(&control_file).unwrap();
    let health =
        CommandControlClient::call(&endpoint, "health", "", OWNER_ID, json!({}), None).unwrap();
    assert_eq!(health["state"], "ready");
    assert_eq!(health["pid"], child.pid());
    assert_eq!(health["activeTurns"], 0);

    // 2. Enqueue Turn 1, inspect live `active_turns`, inject live `steer`, verify durable completion.
    let (turn1_id, _att1_id, task1_id) = enqueue_turn(
        &client,
        "conv-e2e-1",
        "Write a note and finish.",
        json!({"model": "gpt-4.1"}),
        "turn1",
    );
    r1_entered_rx
        .recv_timeout(WATCHDOG)
        .expect("Turn 1 must enter streaming provider");

    let active_owner =
        CommandControlClient::call(&endpoint, "active_turns", "", OWNER_ID, json!({}), None)
            .unwrap();
    let turns = active_owner["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["id"], task1_id);
    assert_eq!(turns[0]["turnId"], turn1_id);

    // Foreign owner sees zero active turns (strict owner isolation).
    let active_foreign =
        CommandControlClient::call(&endpoint, "active_turns", "", OWNER_ID + 1, json!({}), None)
            .unwrap();
    assert!(active_foreign["turns"].as_array().unwrap().is_empty());

    // Send live steer over command_control_v1 while Round 1 is in progress.
    let steer_ack = CommandControlClient::call(
        &endpoint,
        "steer",
        &task1_id,
        OWNER_ID,
        json!({"text": "include marker STEER-OK", "commandId": "steer-live-1"}),
        None,
    )
    .unwrap();
    assert_eq!(steer_ack["steered"], true);
    assert_eq!(steer_ack["pending"], 1);

    // Release Round 1 so tool executes and Round 2 picks up the live steer.
    r1_release_tx.send(()).unwrap();

    let settled_turn1 = wait_until("Turn 1 completion", || {
        let turn = read_turn_record(&client, OWNER_ID, "conv-e2e-1", &turn1_id).ok()?;
        (turn["status"] == "completed").then_some(turn)
    });
    assert_eq!(settled_turn1["projection"]["content"], "Steered answer.");
    assert_eq!(
        fs::read_to_string(data_root.join("note.txt")).unwrap(),
        "hello from tool"
    );

    let job1 = wait_until("Turn 1 worker_job succeeded", || {
        let job = read_worker_job(&client, &task1_id);
        (job["status"] == "succeeded").then_some(job)
    });
    assert_eq!(job1["status"], "succeeded");

    // Verify Round 2's provider request actually carried the steered message!
    {
        let reqs = recorded_requests.lock().unwrap();
        assert!(reqs.len() >= 2);
        let round2_msgs = reqs[1]["messages"].as_array().unwrap();
        assert!(
            round2_msgs.iter().any(|m| {
                m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|c| c.contains("include marker STEER-OK"))
            }),
            "Round 2 request must include live steered message: {round2_msgs:?}"
        );
    }

    let events1 = read_all_task_events(&client, &task1_id).unwrap();
    let event_types: Vec<&str> = events1
        .iter()
        .filter_map(|row| row["event"]["type"].as_str())
        .collect();
    assert!(event_types.contains(&"delta"));
    assert!(event_types.contains(&"tool_effect"));
    assert!(event_types.contains(&"tool_complete"));
    assert_eq!(event_types.last().copied(), Some("done"));

    // 3. Enqueue Turn 2, stall mid-stream, and abort via live `command_control_v1` `abort` RPC.
    let (turn2_id, _att2_id, task2_id) = enqueue_turn(
        &client,
        "conv-e2e-2",
        "ABORT_ME please stall",
        json!({"model": "gpt-4.1"}),
        "turn2",
    );
    abort_entered_rx
        .recv_timeout(WATCHDOG)
        .expect("Turn 2 must enter streaming provider");

    let abort_ack = CommandControlClient::call(
        &endpoint,
        "abort",
        &task2_id,
        OWNER_ID,
        json!({"reason": "user_abort"}),
        None,
    )
    .unwrap();
    assert_eq!(abort_ack["aborting"], true);

    let settled_turn2 = wait_until("Turn 2 interruption", || {
        let turn = read_turn_record(&client, OWNER_ID, "conv-e2e-2", &turn2_id).ok()?;
        (turn["status"] == "interrupted").then_some(turn)
    });
    assert_eq!(settled_turn2["status"], "interrupted");

    let job2 = wait_until("Turn 2 worker_job cancelled", || {
        let job = read_worker_job(&client, &task2_id);
        (job["status"] == "cancelled").then_some(job)
    });
    assert_eq!(job2["status"], "cancelled");
    let _ = abort_release_tx.send(());

    // 4. Send SIGTERM -> verify clean exit 0 and removal of control file.
    child.terminate_and_expect_clean_exit();
    assert!(
        !control_file.exists(),
        "control file must be removed on graceful SIGTERM shutdown"
    );

    drop(provider);
    let _ = db.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resident_serve_sigkill_mid_turn_recovers_via_engine_recovery_on_restart() {
    let root = unique_test_dir("sigkill-recovery");
    let db_dir = root.join("db");
    let data_root = root.join("data");
    let storage_cfg = root.join("storage.json");
    let control_file = root.join("control.json");

    let db1 = IsolatedTofuDb::open_or_init(db_dir);
    db1.write_storage_config(&storage_cfg);
    let client1 = db1.client();

    let (r2_entered_tx, r2_entered_rx) = mpsc::channel::<()>();
    let r2_entered_tx = Mutex::new(Some(r2_entered_tx));
    let crash_phase = Arc::new(AtomicBool::new(true));
    let crash_phase_srv = Arc::clone(&crash_phase);
    let provider_round2_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let provider_round2_clone = Arc::clone(&provider_round2_requests);

    let provider = MockHttpServer::start(move |mut socket| {
        let body = read_http_post_json(&mut socket);
        let messages = body["messages"].as_array().unwrap();
        let has_tool_result = messages.iter().any(|m| m["role"] == "tool");
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();

        if !has_tool_result {
            let call = sse_tool_call(
                "call-effect-1",
                "write_file",
                r#"{"path":"effect.log","content":"RUN\n","append":true}"#,
            );
            let _ = sse_chunk(
                &mut socket,
                &(call + &sse_finish("tool_calls") + "data: [DONE]\n\n"),
            );
            let _ = socket.write_all(b"0\r\n\r\n");
            let _ = socket.flush();
            return;
        }

        provider_round2_clone.lock().unwrap().push(body);
        if crash_phase_srv.load(Ordering::SeqCst) {
            // Crash phase: Round 1's tool effect and checkpoint are already committed;
            // signal the test driver and block alive until SIGKILL hits tofu-engine #1.
            if let Some(tx) = r2_entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            thread::sleep(Duration::from_secs(15));
        } else {
            // Recovery phase: complete cleanly from the adopted checkpoint.
            let _ = sse_chunk(
                &mut socket,
                &(sse_text("Recovered cleanly!") + &sse_finish("stop") + "data: [DONE]\n\n"),
            );
            let _ = socket.write_all(b"0\r\n\r\n");
            let _ = socket.flush();
        }
    });

    let child1 = ResidentChild::spawn(
        &storage_cfg,
        &data_root,
        &control_file,
        &provider.base_url(),
        "worker-crash-1",
        root.join("engine1.stderr"),
    );

    let (turn_id, attempt1_id, _task1_id) = enqueue_turn(
        &client1,
        "conv-sigkill-1",
        "Run mutating effect once and finish.",
        json!({"model": "gpt-4.1"}),
        "sigkill1",
    );

    // Wait until Round 1 tool ran, checkpoint committed, and Round 2 entered.
    r2_entered_rx
        .recv_timeout(WATCHDOG)
        .expect("Round 2 must enter before SIGKILL");

    assert_eq!(
        fs::read_to_string(data_root.join("effect.log")).unwrap(),
        "RUN\n"
    );
    let ckpt = read_checkpoint_archive(
        &client1,
        OWNER_ID,
        "conv-sigkill-1",
        &format!("ckpt-{attempt1_id}"),
    )
    .unwrap();
    assert_eq!(ckpt["archive"]["resultStatus"], "completed");
    assert_eq!(
        read_attempt(&client1, OWNER_ID, &attempt1_id, true).unwrap()["status"],
        "running"
    );

    // Hard SIGKILL child #1 mid-turn!
    let dead_pid = child1.sigkill_and_reap();
    client1.close();

    // Reopen TofuDB on the same persistent directory (rotates lease authority epoch so
    // the crashed worker's lease is immediately reclaimable without a 60s timeout).
    let db_dir = db1.shutdown();
    crash_phase.store(false, Ordering::SeqCst);
    let db2 = IsolatedTofuDb::open_or_init(db_dir);
    db2.write_storage_config(&storage_cfg);
    let client2 = db2.client();

    // Start fresh tofu-engine serve #2 and verify automatic fail-closed recovery.
    let child2 = ResidentChild::spawn(
        &storage_cfg,
        &data_root,
        &control_file,
        &provider.base_url(),
        "worker-crash-2",
        root.join("engine2.stderr"),
    );
    assert_ne!(child2.pid(), dead_pid);

    let recovered_turn = wait_until("recovered Turn completion", || {
        let turn = read_turn_record(&client2, OWNER_ID, "conv-sigkill-1", &turn_id).ok()?;
        (turn["status"] == "completed").then_some(turn)
    });
    let successor_attempt_id = recovered_turn["currentAttemptId"].as_str().unwrap();
    assert_ne!(successor_attempt_id, attempt1_id);
    assert_eq!(
        recovered_turn["projection"]["content"],
        "Recovered cleanly!"
    );

    let src_attempt = read_attempt(&client2, OWNER_ID, &attempt1_id, true).unwrap();
    assert_eq!(src_attempt["status"], "interrupted");

    let succ_attempt = read_attempt(&client2, OWNER_ID, successor_attempt_id, true).unwrap();
    assert_eq!(succ_attempt["status"], "completed");
    assert_eq!(
        succ_attempt["config"]["_resumeSource"]["attemptId"],
        attempt1_id
    );
    assert_eq!(
        succ_attempt["config"]["_resumeSource"]["status"],
        "interrupted"
    );

    // Mutating side effect happened EXACTLY ONCE (never re-entered after SIGKILL).
    assert_eq!(
        fs::read_to_string(data_root.join("effect.log")).unwrap(),
        "RUN\n"
    );
    assert_eq!(provider_round2_requests.lock().unwrap().len(), 2);

    child2.terminate_and_expect_clean_exit();
    drop(provider);
    let _ = db2.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resident_serve_concurrent_jobs_run_without_pool_cap() {
    const CONCURRENT_JOBS: usize = 3;
    let root = unique_test_dir("concurrent");
    let db_dir = root.join("db");
    let data_root = root.join("data");
    let storage_cfg = root.join("storage.json");
    let control_file = root.join("control.json");

    let db = IsolatedTofuDb::open_or_init(db_dir);
    db.write_storage_config(&storage_cfg);
    let client = db.client();

    let barrier = Arc::new(Barrier::new(CONCURRENT_JOBS));
    let entered = Arc::new(AtomicUsize::new(0));
    let barrier_srv = Arc::clone(&barrier);
    let entered_srv = Arc::clone(&entered);

    let provider = MockHttpServer::start(move |mut socket| {
        let body = read_http_post_json(&mut socket);
        let prompt = body["messages"][0]["content"].as_str().unwrap_or("");
        entered_srv.fetch_add(1, Ordering::SeqCst);
        // Only proceeds once ALL 3 jobs are simultaneously executing in parallel threads.
        barrier_srv.wait();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();
        let _ = sse_chunk(
            &mut socket,
            &(sse_text(&format!("done:{prompt}")) + &sse_finish("stop") + "data: [DONE]\n\n"),
        );
        let _ = socket.write_all(b"0\r\n\r\n");
        let _ = socket.flush();
    });

    let child = ResidentChild::spawn(
        &storage_cfg,
        &data_root,
        &control_file,
        &provider.base_url(),
        "worker-concurrent",
        root.join("engine.stderr"),
    );

    let mut turns = Vec::new();
    for idx in 0..CONCURRENT_JOBS {
        let conv = format!("conv-conc-{idx}");
        let prompt = format!("job-{idx}");
        let (turn_id, _, _) = enqueue_turn(
            &client,
            &conv,
            &prompt,
            json!({"model": "gpt-4.1"}),
            &format!("conc-{idx}"),
        );
        turns.push((conv, turn_id, prompt));
    }

    for (conv, turn_id, prompt) in &turns {
        let settled = wait_until(&format!("completion of {conv}"), || {
            let turn = read_turn_record(&client, OWNER_ID, conv, turn_id).ok()?;
            (turn["status"] == "completed").then_some(turn)
        });
        assert_eq!(settled["projection"]["content"], format!("done:{prompt}"));
    }
    assert_eq!(entered.load(Ordering::SeqCst), CONCURRENT_JOBS);

    child.terminate_and_expect_clean_exit();
    drop(provider);
    let _ = db.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resident_serve_sigterm_drains_live_turn_saves_checkpoint_and_exits_zero() {
    let root = unique_test_dir("sigterm-drain");
    let db_dir = root.join("db");
    let data_root = root.join("data");
    let storage_cfg = root.join("storage.json");
    let control_file = root.join("control.json");

    let db = IsolatedTofuDb::open_or_init(db_dir);
    db.write_storage_config(&storage_cfg);
    let client = db.client();

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(release_rx);

    let provider = MockHttpServer::start(move |mut socket| {
        let _ = read_http_post_json(&mut socket);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();
        let _ = sse_chunk(&mut socket, &sse_text("Streaming before SIGTERM"));
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let _ = release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10));
    });

    let child = ResidentChild::spawn(
        &storage_cfg,
        &data_root,
        &control_file,
        &provider.base_url(),
        "worker-sigterm-drain",
        root.join("engine.stderr"),
    );

    let (turn_id, attempt_id, task_id) = enqueue_turn(
        &client,
        "conv-sigterm-drain",
        "Stream until SIGTERM drains me.",
        json!({"model": "gpt-4.1"}),
        "drain1",
    );

    entered_rx
        .recv_timeout(WATCHDOG)
        .expect("Turn must be actively streaming before SIGTERM");

    // Wait briefly until the first delta is durably committed in TofuDB.
    wait_until("partial delta committed before SIGTERM", || {
        let turn = read_turn_record(&client, OWNER_ID, "conv-sigterm-drain", &turn_id).ok()?;
        (turn["projection"]["content"] == "Streaming before SIGTERM").then_some(())
    });

    // Send SIGTERM while Turn is actively executing!
    child.terminate_and_expect_clean_exit();
    let _ = release_tx.send(());

    assert!(
        !control_file.exists(),
        "control file must be removed after SIGTERM drain"
    );

    // Verify Turn was gracefully paused (`interrupted`), checkpoint saved, and job closed.
    let turn = read_turn_record(&client, OWNER_ID, "conv-sigterm-drain", &turn_id).unwrap();
    assert_eq!(turn["status"], "interrupted");
    let ckpt = read_checkpoint_archive(
        &client,
        OWNER_ID,
        "conv-sigterm-drain",
        &format!("ckpt-{attempt_id}"),
    )
    .unwrap();
    assert_eq!(ckpt["archive"]["resultStatus"], "completed");
    let job = read_worker_job(&client, &task_id);
    assert_eq!(job["status"], "cancelled");

    drop(provider);
    let _ = db.shutdown();
    let _ = fs::remove_dir_all(&root);
}
