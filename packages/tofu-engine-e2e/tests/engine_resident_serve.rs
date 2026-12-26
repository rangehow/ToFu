//! End-to-end integration tests for the resident `tofu-engine serve` daemon:
//! - Real isolated `tofu-db` authority (`tofu_db::daemon::serve_supervised`)
//! - Real mock HTTP/1.1 chunked SSE streaming provider server
//! - Real `tofu-engine serve` child binary (`env!("CARGO_BIN_EXE_tofu-engine-e2e-host")`)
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

#[path = "support/assignment_publication.rs"]
mod assignment_publication;
#[path = "support/automation_agent.rs"]
mod automation_agent;
#[cfg(target_os = "linux")]
#[path = "support/automation_skills.rs"]
mod automation_skills;
#[path = "support/project_checker.rs"]
mod project_checker;
#[path = "support/project_file_worker.rs"]
mod project_file_worker;
#[path = "support/project_integration_status.rs"]
mod project_integration_status;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::Digest;
use tofu_core_rs::engine::provider_routing::{seal_secret, MODEL_ROUTING_CONTRACT_VERSION};
use tofu_core_rs::engine::resident::{CommandControlClient, ControlEndpoint, FORMAT};
use tofu_core_rs::engine::serve::EXECUTION_SERVICE_FORMAT;
use tofu_core_rs::engine::storage_v2::{
    claim_next_worker_job, dispatch_attempt_worker, read_all_task_events, read_attempt,
    read_checkpoint_archive, read_turn_record, start_attempt, WorkerClaim,
};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{
    ClientConfig, KnownCredentialRedactor, ModelRoutingKnownSecrets, OwnerCredentialSource,
    StorageError, StorageV2Client,
};

#[cfg(target_os = "linux")]
#[path = "support/live_resource_placement.rs"]
mod live_resource_placement_tests;

#[path = "support/paired_workspace_selection.rs"]
mod paired_workspace_selection_tests;

#[path = "support/named_service_selection.rs"]
mod named_service_selection_tests;

#[path = "support/workspace_move_selection.rs"]
mod workspace_move_selection_tests;

#[path = "support/colab_execution.rs"]
mod colab_execution_tests;

#[path = "support/desktop_replacement_revoke.rs"]
mod desktop_replacement_revoke_tests;

#[path = "support/desktop_device_waits.rs"]
mod desktop_device_wait_tests;

#[path = "support/scheduled_agent_history.rs"]
mod scheduled_agent_history;
#[path = "support/timer_creation.rs"]
mod timer_creation_tests;
#[path = "support/working_facts.rs"]
mod working_facts;

#[path = "support/current_task_read.rs"]
mod current_task_read_tests;

#[path = "support/headless_owner_config.rs"]
mod headless_owner_config_tests;

const AUTH_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const OWNER_ID: u64 = 7;
const TENANT_ID: u64 = 1;
// Resident fixtures may configure an automation run's own `maxRuntimeSeconds`
// (120s in `support/automation_agent.rs`). A 60s deadline expired before the
// product contract the fixture declares, so leave startup and teardown margin
// above it. This bounds a hung fixture; it is not a product latency budget.
const WATCHDOG: Duration = Duration::from_secs(180);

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
    owner_id: u64,
}

impl IsolatedTofuDb {
    fn open_or_init(db_dir: PathBuf) -> Self {
        Self::open_or_init_for_owner(db_dir, OWNER_ID)
    }

    fn open_or_init_for_owner(db_dir: PathBuf, owner_id: u64) -> Self {
        if !db_dir.exists() {
            drop(Engine::initialize(&db_dir).unwrap());
        }
        let config = DaemonConfig::new(
            &db_dir,
            owner_id,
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
            owner_id,
        }
    }

    fn write_storage_config(&self, path: &Path) {
        let cfg = json!({
            "backend": "tofudb",
            "host": "127.0.0.1",
            "port": self.port,
            "owner_user_id": self.owner_id,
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
                self.owner_id,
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
        Self::spawn_with_state(
            storage_config,
            data_root,
            control_file,
            provider_base_url,
            worker_id,
            stderr_path,
            None,
        )
    }

    fn spawn_with_state(
        storage_config: &Path,
        data_root: &Path,
        control_file: &Path,
        provider_base_url: &str,
        worker_id: &str,
        stderr_path: PathBuf,
        state: Option<&Path>,
    ) -> Self {
        let stderr_file = File::create(&stderr_path).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_tofu-engine-e2e-host"));
        command.args([
            "serve",
            "--storage-config",
            storage_config.to_str().unwrap(),
            "--data-root",
            data_root.to_str().unwrap(),
            "--control-file",
            control_file.to_str().unwrap(),
            "--worker-id",
            worker_id,
        ]);
        if let Some(state) = state {
            command.arg("--state-file").arg(state);
        }
        if !provider_base_url.is_empty() {
            command.args(["--provider-base-url", provider_base_url]);
        }
        let mut child = command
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
    // A proactive background wake admitted at the same moment occupies the
    // main lane briefly; a real client waits for it to settle and retries.
    let deadline = Instant::now() + Duration::from_secs(30);
    let pair = loop {
        match create_turn_pair_result(client, conversation_id, prompt, config.clone(), cmd_suffix) {
            Ok(pair) => break pair,
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "turn_in_progress" | "turn_lane_advanced"
                ) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => panic!("turn admission failed: {error:?}"),
        }
    };
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = format!("conversation-attempt:{attempt_id}");
    dispatch_attempt_worker(
        client,
        OWNER_ID,
        &attempt_id,
        now_unix_ms(),
        &format!("dispatch-{cmd_suffix}"),
    )
    .unwrap();
    (turn_id, attempt_id, task_id)
}

fn create_turn_pair(
    client: &StorageV2Client,
    conversation_id: &str,
    prompt: &str,
    config: Value,
    cmd_suffix: &str,
) -> Value {
    create_turn_pair_result(client, conversation_id, prompt, config, cmd_suffix).unwrap()
}

fn create_turn_pair_result(
    client: &StorageV2Client,
    conversation_id: &str,
    prompt: &str,
    config: Value,
    cmd_suffix: &str,
) -> Result<Value, StorageError> {
    let now = now_unix_ms();
    let pair_cmd = format!("pair-{cmd_suffix}");
    client.command(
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
}

/// The resident's TofuDB context ledger carries prior Turns (prompts and tool
/// results) into the next Attempt. A mock provider must therefore read "this
/// Turn" from the trailing segment after the last user message instead of the
/// whole request, which may contain earlier Turns' spans.
fn current_user_prompt(messages: &[Value]) -> Option<&str> {
    let content = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")?["content"]
        .as_str()?;
    // Canonical context merges consecutive user messages with "\n\n".
    Some(content.rsplit("\n\n").next().unwrap_or(content))
}

/// The engine asks a model that answered a failed tool call with prose to
/// finish explicitly; a real model answers with the taught end marker.
fn trailing_unresolved_tool_failure(messages: &[Value]) -> bool {
    messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .is_some_and(|text| text.contains("[SYSTEM: UNRESOLVED TOOL FAILURE]"))
}

/// The tool name of the current Attempt's latest tool round. Wire repair may
/// mint call ids, so the fixture matches on the tool name instead.
fn current_tool_name(messages: &[Value]) -> Option<&str> {
    messages
        .iter()
        .rev()
        .find(|message| message["role"] == "assistant" && message["tool_calls"].is_array())?
        ["tool_calls"]
        .as_array()?
        .last()?["function"]["name"]
        .as_str()
}

/// The current Attempt's tool result is the one in the trailing segment after
/// the last user message; earlier Turns' tool results are history.
fn current_tool_result(messages: &[Value]) -> Option<&Value> {
    messages
        .iter()
        .rev()
        .take_while(|message| message["role"] != "user")
        .find(|message| message["role"] == "tool")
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
    read_http_post_json_with_target(socket, None)
}

fn read_http_post_json_with_target(socket: &mut TcpStream, expected: Option<&str>) -> Value {
    let mut reader = BufReader::new(socket.try_clone().unwrap());
    let mut line = String::new();
    if let Some(target) = expected {
        reader.read_line(&mut line).unwrap();
        let mut fields = line.split_whitespace();
        assert_eq!(
            (fields.next(), fields.next()),
            (Some("POST"), Some(target)),
            "{line:?}"
        );
    }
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

// MockHttpServer hands each socket to one request handler. Its peer must
// know the connection ends with this reply even if FIN is still in flight.
const ONE_SHOT_SSE_HEAD: &[u8] = b"HTTP/1.1 200 OK\r\n\
    Content-Type: text/event-stream\r\n\
    Transfer-Encoding: chunked\r\n\
    Connection: close\r\n\r\n";

fn sse_chunk(socket: &mut TcpStream, payload: &str) -> std::io::Result<()> {
    write!(socket, "{:x}\r\n{}\r\n", payload.len(), payload)?;
    socket.flush()
}

fn send_sse_response(socket: &mut TcpStream, payload: String) {
    socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
    sse_chunk(socket, &(payload + "data: [DONE]\n\n")).unwrap();
    socket.write_all(b"0\r\n\r\n").unwrap();
    socket.flush().unwrap();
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
                let _ = stream.set_nodelay(true);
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
fn resident_records_provider_summary_usage_before_reply_or_compaction_failure() {
    use tofu_core_rs::engine::storage_v2::list_compaction_archives;

    let root = unique_test_dir("summary-usage");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let client = db.client();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&requests);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let is_summary = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["content"].as_str().is_some_and(|text| {
                    text.starts_with("Summarize the following conversation segment:")
                })
            });
        let incomplete = request.to_string().contains("INCOMPLETE-SOURCE");
        observed.lock().unwrap().push((is_summary, request));
        let (text, reason, input, output) = match (is_summary, incomplete) {
            (true, false) => ("Stored fixture summary.", "stop", 200, 30),
            (true, true) => ("Truncated fixture summary.", "length", 210, 31),
            (false, _) => ("Reply after compaction.", "stop", 90, 10),
        };
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        let end = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({
                "choices": [{"delta": {}, "finish_reason": reason}],
                "usage": {"prompt_tokens": input, "completion_tokens": output}
            }),
        );
        sse_chunk(&mut socket, &(sse_text(text) + &end)).unwrap();
        write!(socket, "0\r\n\r\n").unwrap();
    });
    let child = ResidentChild::spawn(
        &storage,
        &root.join("data"),
        &root.join("control.json"),
        &provider.base_url(),
        "summary-usage-worker",
        root.join("engine.stderr"),
    );

    // The ordinary resident adds its own tool schemas. Leave enough space
    // for those schemas while the long message still requires compaction.
    let cases = [
        ("summary-schema-floor", "SCHEMA-FLOOR", 1800, "failed", 0, 0),
        (
            "summary-accepted",
            "COMPLETE-SOURCE",
            32_000,
            "completed",
            330,
            2,
        ),
        (
            "summary-declined",
            "INCOMPLETE-SOURCE",
            32_000,
            "failed",
            241,
            1,
        ),
    ];
    for (conversation, input_marker, window, expected_status, expected_tokens, expected_requests) in
        cases
    {
        let (turn_id, _, task_id) = enqueue_turn(
            &client,
            conversation,
            "Latest question.",
            json!({
                "model": "gpt-4.1",
                "contextWindow": window,
                "maxTokens": 200,
                "messages": [
                    {"role": "system", "content": "Task system prompt."},
                    {"role": "user", "content": "Opening owner question."},
                    {"role": "assistant", "content": format!("{input_marker}: {}", "archived assistant context ".repeat(3000))},
                    {"role": "user", "content": "Latest question."}
                ]
            }),
            conversation,
        );
        let turn = wait_until(conversation, || {
            let turn = read_turn_record(&client, OWNER_ID, conversation, &turn_id).ok()?;
            matches!(turn["status"].as_str(), Some("completed" | "failed")).then_some(turn)
        });
        assert_eq!(turn["status"], expected_status, "{turn}");
        assert_eq!(turn["settlement"]["usage"]["totalTokens"], expected_tokens);
        assert_eq!(turn["projection"]["usage"]["rounds"], expected_requests);
        if expected_requests == 0 {
            assert_eq!(turn["settlement"]["finishReason"], "context_limit");
            let events = read_all_task_events(&client, &task_id).unwrap();
            assert!(
                events.iter().any(|record| {
                    let event = &record["event"];
                    event["type"] == "done"
                        && event["error"]["detail"]
                            .as_str()
                            .is_some_and(|detail| detail.starts_with("ToolSchemaFloor"))
                }),
                "{events:?}"
            );
        }

        let archives = list_compaction_archives(&client, OWNER_ID, conversation).unwrap();
        let rows = archives
            .as_array()
            .or_else(|| archives["archives"].as_array())
            .unwrap();
        let window_archives = rows
            .iter()
            .filter(|archive| archive["trigger"] == "window")
            .count();
        assert_eq!(window_archives, usize::from(expected_status == "completed"));
    }
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|(summary, _)| *summary)
            .collect::<Vec<_>>(),
        [true, false, true]
    );
    assert!(requests[0].1.get("tools").is_none());
    assert!(requests[2].1.get("tools").is_none());
    assert!(requests[1].1["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty()));
    assert!(requests[1]
        .1
        .to_string()
        .contains("Stored fixture summary."));
    assert!(requests[1]
        .1
        .to_string()
        .contains("Opening owner question."));
    drop(requests);
    child.terminate_and_expect_clean_exit();
    drop(provider);
    db.shutdown();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn conversation_stop_fences_admission_and_worker_entry_without_stopping_the_next_send() {
    use sha2::{Digest, Sha256};

    let root = unique_test_dir("conversation-stop");
    let storage_cfg = root.join("storage.json");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    db.write_storage_config(&storage_cfg);
    let client = db.client();
    let conversation = "startup-stop";
    let now = now_unix_ms() as f64;
    let config = |started_at_ms| {
        json!({
            "model": "gpt-4.1", "_dispatchRequestStartedAtMs": started_at_ms,
        })
    };
    let old_config = config(now - 1.0);
    let (old_turn, old_attempt, old_task) = enqueue_turn(
        &client,
        conversation,
        "Old pending request",
        old_config.clone(),
        "stop-worker-entry",
    );
    // Keep Stop between two requests less than a millisecond apart.
    let stopped_at = (now + 0.25) / 1000.0;
    let key = format!("{OWNER_ID}:{:x}", Sha256::digest(conversation.as_bytes()));
    client.command(
        "record.put",
        json!({
            "namespace": "conversation.pending_abort.v1", "key": key, "expected_version": 0,
            "value": {"owner": OWNER_ID, "conversationId": conversation, "occurredAt": stopped_at},
        }).as_object(),
        Some("conversation-stop-fence"),
        None,
    ).unwrap();
    let replay = create_turn_pair(
        &client,
        conversation,
        "Old pending request",
        old_config.clone(),
        "stop-worker-entry",
    );
    assert_eq!(replay["attempt"]["attemptId"], old_attempt);
    assert_eq!(replay["idempotentReplay"], true);
    let dropped = create_turn_pair(
        &client,
        conversation,
        "Still preparing",
        old_config,
        "stop-before-admission",
    );
    assert_eq!(dropped, json!({"aborted": true}));

    let provider_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&provider_calls);
    let provider = MockHttpServer::start(move |mut socket| {
        calls.fetch_add(1, Ordering::Relaxed);
        let request = read_http_post_json(&mut socket);
        assert_eq!(
            current_user_prompt(request["messages"].as_array().unwrap()),
            Some("Next send")
        );
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(
            &mut socket,
            &(sse_text("Next reply") + &sse_finish("stop") + "data: [DONE]\n\n"),
        )
        .unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let child = ResidentChild::spawn(
        &storage_cfg,
        &root.join("data"),
        &root.join("control.json"),
        &provider.base_url(),
        "worker-conversation-stop",
        root.join("engine.stderr"),
    );
    let job = wait_until("startup stopped worker job", || {
        let job = read_worker_job(&client, &old_task);
        (job["status"] == "cancelled").then_some(job)
    });
    assert_eq!(job["cancelSequence"], 1);
    let attempt = read_attempt(&client, OWNER_ID, &old_attempt, false).unwrap();
    assert_eq!(attempt["status"], "interrupted");
    assert!(attempt["startedAt"].is_null());
    let turn = read_turn_record(&client, OWNER_ID, conversation, &old_turn).unwrap();
    assert_eq!(turn["settlement"]["cause"], "user_abort");
    assert_eq!(provider_calls.load(Ordering::Relaxed), 0);

    let (new_turn, _, new_task) = enqueue_turn(
        &client,
        conversation,
        "Next send",
        config(now + 0.75),
        "after-stop",
    );
    wait_until("later send completes", || {
        let job = read_worker_job(&client, &new_task);
        (job["status"] == "succeeded").then_some(job)
    });
    let turn = read_turn_record(&client, OWNER_ID, conversation, &new_turn).unwrap();
    assert_eq!(turn["projection"]["content"], "Next reply");
    assert_eq!(provider_calls.load(Ordering::Relaxed), 1);
    child.terminate_and_expect_clean_exit();
    drop(provider);
    db.shutdown();
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn resident_serve_settles_durable_cancellation_before_entry_and_mid_stream() {
    let root = unique_test_dir("cancel-before-entry");
    let storage_cfg = root.join("storage.json");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    db.write_storage_config(&storage_cfg);
    let client = db.client();
    let conversation_id = "conv-cancel-before-entry";
    let (turn_id, attempt_id, task_id) = enqueue_turn(
        &client,
        conversation_id,
        "This prompt must never reach the provider.",
        json!({"model": "gpt-4.1"}),
        "cancel-before-entry",
    );
    let request_stop = |task_id: &str, command_id: &str| {
        client
            .command(
                "worker_job.request_cancel",
                json!({
                    "task_id": task_id, "user_id": OWNER_ID, "now_ms": now_unix_ms(),
                    "reason": "attempt_stopped_by_user",
                })
                .as_object(),
                Some(command_id),
                None,
            )
            .unwrap()
    };
    let cancelled = request_stop(&task_id, "cancel-before-entry");
    assert_eq!(cancelled["accepted"], true);
    assert_eq!(cancelled["job"]["status"], "queued");

    let provider_calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = Arc::clone(&provider_calls);
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let partial = "Keep this partial response.";
    let provider = MockHttpServer::start(move |mut socket| {
        observed_calls.fetch_add(1, Ordering::Relaxed);
        let request = read_http_post_json(&mut socket);
        assert_eq!(
            request["messages"][0]["content"],
            "Stop after the first delta."
        );
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(&mut socket, &sse_text(partial)).unwrap();
        let _ = release_rx.lock().unwrap().recv_timeout(WATCHDOG);
    });
    let child = ResidentChild::spawn(
        &storage_cfg,
        &root.join("data"),
        &root.join("control.json"),
        &provider.base_url(),
        "worker-cancel-before-entry",
        root.join("engine.stderr"),
    );

    wait_until("cancelled worker job", || {
        let job = read_worker_job(&client, &task_id);
        (job["status"] == "cancelled").then_some(job)
    });
    let turn = read_turn_record(&client, OWNER_ID, conversation_id, &turn_id).unwrap();
    let attempt = read_attempt(&client, OWNER_ID, &attempt_id, false).unwrap();
    assert_eq!(turn["status"], "interrupted");
    assert_eq!(turn["settlement"]["cause"], "user_abort");
    assert_eq!(attempt["status"], "interrupted");
    let events = read_all_task_events(&client, &task_id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"]["type"], "aborted");
    assert_eq!(provider_calls.load(Ordering::Relaxed), 0);

    let live_conversation = "conv-cancel-mid-stream";
    let (live_turn_id, live_attempt_id, live_task_id) = enqueue_turn(
        &client,
        live_conversation,
        "Stop after the first delta.",
        json!({"model": "gpt-4.1"}),
        "cancel-mid-stream",
    );
    let load_live_turn = || read_turn_record(&client, OWNER_ID, live_conversation, &live_turn_id);
    wait_until("durable partial response", || {
        let turn = load_live_turn().ok()?;
        (turn["projection"]["content"] == partial).then_some(turn)
    });
    let stopped = request_stop(&live_task_id, "cancel-mid-stream");
    assert_eq!(stopped["accepted"], true);
    assert_eq!(stopped["job"]["status"], "running");
    let job = wait_until("cancelled live worker job", || {
        let job = read_worker_job(&client, &live_task_id);
        (job["status"] == "cancelled").then_some(job)
    });
    assert_eq!(job["cancelSequence"], 1);
    assert_eq!(
        request_stop(&live_task_id, "repeat-mid-stream-stop")["alreadyTerminal"],
        true
    );
    let turn = load_live_turn().unwrap();
    assert_eq!(turn["status"], "interrupted");
    assert_eq!(turn["settlement"]["cause"], "user_abort");
    assert_eq!(turn["projection"]["content"], partial);
    let attempt = read_attempt(&client, OWNER_ID, &live_attempt_id, false).unwrap();
    assert_eq!(attempt["status"], "interrupted");
    assert_eq!(provider_calls.load(Ordering::Relaxed), 1);

    let _ = release_tx.send(());
    child.terminate_and_expect_clean_exit();
    drop(provider);
    db.shutdown();
    let _ = fs::remove_dir_all(&root);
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

    let finish_with_usage = |reason: &str, input: u64, output: u64| {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({
                "choices": [{"delta": {}, "finish_reason": reason}],
                "usage": {"prompt_tokens": input, "completion_tokens": output}
            }),
        )
    };

    let provider = MockHttpServer::start(move |mut socket| {
        let body = read_http_post_json(&mut socket);
        recorded_clone.lock().unwrap().push(body.clone());
        let messages = body["messages"].as_array().unwrap();
        let first_user = messages[0]["content"].as_str().unwrap_or("");
        let has_tool_result = |call_id: &str| {
            messages
                .iter()
                .any(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
        };

        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();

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

        if !has_tool_result("call-write-1") {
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
                &(call + &finish_with_usage("tool_calls", 120, 45)),
            );
            let _ = socket.write_all(b"0\r\n\r\n");
            let _ = socket.flush();
        } else if !has_tool_result("call-read-1") {
            let call = sse_tool_call("call-read-1", "read_file", r#"{"path":"note.txt"}"#);
            let _ = sse_chunk(
                &mut socket,
                &(call + &finish_with_usage("tool_calls", 220, 35)),
            );
            let _ = socket.write_all(b"0\r\n\r\n");
            let _ = socket.flush();
        } else {
            let _ = sse_chunk(&mut socket, &sse_text("Steered "));
            let _ = sse_chunk(
                &mut socket,
                &(sse_text("answer.") + &finish_with_usage("stop", 310, 25)),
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
    assert_eq!(settled_turn1["projection"]["usage"]["rounds"], 3);
    assert_eq!(settled_turn1["projection"]["usage"]["inputTokens"], 650);
    assert_eq!(settled_turn1["projection"]["usage"]["outputTokens"], 105);
    assert_eq!(settled_turn1["settlement"]["usage"]["totalTokens"], 755);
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
        assert_eq!(reqs.len(), 3);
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
        let round3_msgs = reqs[2]["messages"].as_array().unwrap();
        assert!(round3_msgs.iter().any(|m| {
            m["role"] == "tool"
                && m["tool_call_id"] == "call-read-1"
                && m["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("hello from tool"))
        }));
    }

    let events1 = read_all_task_events(&client, &task1_id).unwrap();
    let event_types: Vec<&str> = events1
        .iter()
        .filter_map(|row| row["event"]["type"].as_str())
        .collect();
    assert!(event_types.contains(&"delta"));
    assert!(event_types.contains(&"tool_effect"));
    assert!(event_types.contains(&"tool_complete"));
    assert!(event_types.contains(&"round_usage"));
    assert_eq!(event_types.last().copied(), Some("done"));

    wait_until("terminal turn settlement visible in storage", || {
        let turn = read_turn_record(&client, OWNER_ID, "conv-e2e-1", &turn1_id).ok()?;
        (turn["status"] == "completed").then_some(())
    });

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
    let (crash_release_tx, crash_release_rx) = mpsc::channel::<()>();
    let crash_release_rx = Mutex::new(crash_release_rx);
    let crash_phase = Arc::new(AtomicBool::new(true));
    let crash_phase_srv = Arc::clone(&crash_phase);
    let provider_round2_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let provider_round2_clone = Arc::clone(&provider_round2_requests);

    let provider = MockHttpServer::start(move |mut socket| {
        let body = read_http_post_json(&mut socket);
        let messages = body["messages"].as_array().unwrap();
        let has_tool_result = messages.iter().any(|m| m["role"] == "tool");
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();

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
            let _ = crash_release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(15));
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
    let _ = crash_release_tx.send(());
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
fn resident_serve_does_not_resume_a_stopped_attempt_after_worker_sigkill() {
    let root = unique_test_dir("stopped-before-takeover");
    let db_dir = root.join("db");
    let data_root = root.join("data");
    let storage_cfg = root.join("storage.json");
    let control_file = root.join("control.json");
    let db = IsolatedTofuDb::open_or_init(db_dir);
    db.write_storage_config(&storage_cfg);
    let client = db.client();

    let requests = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&requests);
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(Some(release_rx));
    let partial = "Durable partial answer";
    let provider = MockHttpServer::start(move |mut socket| {
        read_http_post_json(&mut socket);
        let request = observed.fetch_add(1, Ordering::Relaxed);
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(&mut socket, &sse_text(partial)).unwrap();
        if request == 0 {
            let release = release_rx.lock().unwrap().take().unwrap();
            let _ = release.recv_timeout(WATCHDOG);
        } else {
            sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n")).unwrap();
            socket.write_all(b"0\r\n\r\n").unwrap();
        }
    });
    let child = ResidentChild::spawn(
        &storage_cfg,
        &data_root,
        &control_file,
        &provider.base_url(),
        "worker-stopped-old",
        root.join("old.stderr"),
    );
    let conversation = "stopped-before-takeover";
    let (turn_id, attempt_id, task_id) = enqueue_turn(
        &client,
        conversation,
        "Wait for Stop",
        json!({"model": "gpt-4.1"}),
        conversation,
    );
    wait_until("running attempt with a durable partial answer", || {
        let turn = read_turn_record(&client, OWNER_ID, conversation, &turn_id).ok()?;
        (turn["status"] == "running" && turn["projection"]["content"] == partial).then_some(turn)
    });
    let dead = child.sigkill_and_reap();
    release_tx.send(()).unwrap();

    // The owner commits Stop while no worker can observe it in memory.
    let receipt = client
        .command(
            "worker_job.request_cancel",
            json!({"task_id": task_id, "user_id": OWNER_ID, "now_ms": now_unix_ms(),
            "reason": "attempt_stopped_by_user"})
            .as_object(),
            Some("stop-dead-worker"),
            None,
        )
        .unwrap();
    assert_eq!(receipt["accepted"], true);
    assert_eq!(receipt["job"]["status"], "running");
    client.close();
    let db = IsolatedTofuDb::open_or_init(db.shutdown());
    db.write_storage_config(&storage_cfg);
    let client = db.client();
    let child = ResidentChild::spawn(
        &storage_cfg,
        &data_root,
        &control_file,
        &provider.base_url(),
        "worker-stopped-takeover",
        root.join("takeover.stderr"),
    );
    assert_ne!(child.pid(), dead);
    let job = wait_until("stopped attempt's job closes across takeover", || {
        let job = read_worker_job(&client, &task_id);
        (job["status"] == "cancelled").then_some(job)
    });
    assert_eq!(job["cancelSequence"], 1);
    child.terminate_and_expect_clean_exit();

    let turn = read_turn_record(&client, OWNER_ID, conversation, &turn_id).unwrap();
    assert_eq!(turn["status"], "interrupted");
    assert_eq!(turn["settlement"]["cause"], "user_abort");
    assert_eq!(turn["projection"]["content"], partial);
    assert_eq!(turn["currentAttemptId"], attempt_id);
    assert_eq!(requests.load(Ordering::Relaxed), 1);

    drop(provider);
    db.shutdown();
    fs::remove_dir_all(&root).unwrap();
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
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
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
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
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

fn read_http_post_with_headers(socket: &mut TcpStream) -> (Vec<(String, String)>, Value) {
    let mut reader = BufReader::new(socket.try_clone().unwrap());
    let mut line = String::new();
    let mut headers = Vec::new();
    let mut length = 0usize;
    let mut first = true;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).unwrap();
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if first {
            first = false;
            continue;
        }
        if let Some((name, val)) = line.split_once(':') {
            let k = name.trim().to_owned();
            let v = val.trim().to_owned();
            if k.eq_ignore_ascii_case("content-length") {
                length = v.parse().unwrap();
            }
            headers.push((k, v));
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).unwrap();
    (headers, serde_json::from_slice(&body).unwrap())
}

fn sse_tool_call_at(index: usize, id: &str, name: &str, arguments: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": index,
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": arguments}
                    }]
                }
            }]
        })
    )
}

/// `sha256` of a file on disk, so a test can name the bytes a child executes.
fn sha256_file_hex(path: &Path) -> String {
    let mut file = File::open(path).unwrap();
    let mut digest = sha2::Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn read_self_start_ticks() -> Option<u64> {
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    let close_paren = stat.rfind(')')?;
    stat[close_paren + 1..]
        .split_whitespace()
        .nth(19)?
        .parse::<u64>()
        .ok()
}

fn wait_for_ready_line(child: &mut Child, stderr_path: &Path) -> Value {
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
        let err = fs::read_to_string(stderr_path).unwrap_or_default();
        panic!("tofu-engine serve did not emit execution.ready; stderr:\n{err}");
    });
    serde_json::from_str(&raw_line).unwrap()
}

#[test]
fn resident_serve_manager_supervision_state_file_lease_and_pipe_eof_drain() {
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;

    let root = unique_test_dir("supervision");
    let db_dir = root.join("db");
    let data_root = root.join("data");
    let storage_cfg = root.join("storage.json");
    let state_file = root.join("service-state.json");
    let lease_path = root.join("service.lock");
    let stderr_path = root.join("engine.stderr");

    let db = IsolatedTofuDb::open_or_init(db_dir);
    db.write_storage_config(&storage_cfg);
    let client = db.client();

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(release_rx);

    let provider = MockHttpServer::start(move |mut socket| {
        let _ = read_http_post_json(&mut socket);
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        let _ = sse_chunk(&mut socket, &sse_text("Streaming until manager EOF"));
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let _ = release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10));
    });

    // 1. Create real manager pipe (`--manager-fd`) + singleton flock lease (`--lease-fd`).
    let mut pipe_fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    let (mgr_read_fd, mgr_write_fd) = (pipe_fds[0], pipe_fds[1]);
    // Ensure write end is CLOEXEC so ONLY the parent holds it open!
    unsafe {
        let wflags = libc::fcntl(mgr_write_fd, libc::F_GETFD);
        assert!(wflags >= 0);
        assert_eq!(
            libc::fcntl(mgr_write_fd, libc::F_SETFD, wflags | libc::FD_CLOEXEC),
            0
        );
    }

    let lease_file = File::create(&lease_path).unwrap();
    let lease_fd = lease_file.as_raw_fd();
    assert_eq!(
        unsafe { libc::flock(lease_fd, libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let service_id = "svc-mgr-supervision-1";
    let manager_pid = std::process::id();
    let manager_start = read_self_start_ticks();

    let stderr_file = File::create(&stderr_path).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tofu-engine-e2e-host"));
    cmd.args([
        "serve",
        "--storage-config",
        storage_cfg.to_str().unwrap(),
        "--data-root",
        data_root.to_str().unwrap(),
        "--state-file",
        state_file.to_str().unwrap(),
        "--service-id",
        service_id,
        "--manager-pid",
        &manager_pid.to_string(),
        "--manager-fd",
        &mgr_read_fd.to_string(),
        "--lease-fd",
        &lease_fd.to_string(),
        "--provider-base-url",
        &provider.base_url(),
        "--worker-id",
        "worker-supervised-1",
    ]);
    if let Some(ticks) = manager_start {
        cmd.args(["--manager-start", &ticks.to_string()]);
    }
    // An independent lifecycle supervisor still uses the connection-file owner.
    cmd.env_remove("TOFU_MANAGED_BY")
        .env("TOFUDB_OWNER_ID", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_file));

    // Clear FD_CLOEXEC on the two descriptors intentionally inherited by the child.
    unsafe {
        cmd.pre_exec(move || {
            for fd in [mgr_read_fd, lease_fd] {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().unwrap();
    // Close parent's copies of read_fd and lease_file so the child is the SOLE holder
    // of the read end and the singleton flock!
    unsafe { libc::close(mgr_read_fd) };
    drop(lease_file);

    let readiness = wait_for_ready_line(&mut child, &stderr_path);
    assert_eq!(readiness["event"], "execution.ready");
    assert_eq!(readiness["serviceId"], service_id);
    assert_eq!(readiness["implementation"], "rust");
    assert_eq!(
        readiness["stateFile"],
        state_file.to_string_lossy().as_ref()
    );

    // 2. Verify `--state-file` permissions (`0600`) and exact `tofu.execution-service/v1` schema.
    let meta = fs::metadata(&state_file).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(state["format"], EXECUTION_SERVICE_FORMAT);
    assert_eq!(state["serviceId"], service_id);
    assert_eq!(state["pid"], child.id());
    assert!(state["startedAt"].as_u64().unwrap_or(0) > 0);
    assert_eq!(state["state"], "ready");
    assert_eq!(state["readiness"]["state"], "ready");
    assert_eq!(state["implementation"], "rust");
    assert_eq!(state["managerPid"], manager_pid);
    // The executing image, measured by the engine from its OWN inode — never
    // copied from the manager's pre-exec `plan.binarySha256`.
    assert_eq!(
        state["executableSha256"],
        json!(sha256_file_hex(Path::new(env!(
            "CARGO_BIN_EXE_tofu-engine-e2e-host"
        )))),
        "the state file must carry sha256 of the engine binary this child executes"
    );
    assert_eq!(state["executableMeasuredBy"], "proc-self-exe");
    assert_eq!(state["commandControl"]["format"], FORMAT);
    assert_eq!(state["commandControl"]["serviceId"], service_id);
    assert_eq!(state["commandControl"]["host"], "127.0.0.1");
    assert!(state["commandControl"]["port"].as_u64().unwrap_or(0) > 0);
    assert_eq!(state["commandControl"]["token"].as_str().unwrap().len(), 64);

    let endpoint = ControlEndpoint::from_service_state_file(&state_file).unwrap();

    // 3. Prove `--lease-fd` is held locked by `tofu-engine serve`.
    let probe_lock = File::open(&lease_path).unwrap();
    let lock_rc = unsafe { libc::flock(probe_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(
        lock_rc, -1,
        "singleton lease fd must remain locked while engine runs"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EWOULDBLOCK)
    );
    drop(probe_lock);

    // 4. Exercise live `command_control_v1` RPCs over the state-file endpoint.
    let health =
        CommandControlClient::call(&endpoint, "health", "", OWNER_ID, json!({}), None).unwrap();
    assert_eq!(health["state"], "ready");
    assert_eq!(health["serviceId"], service_id);
    assert_eq!(health["implementation"], "rust");

    let fp = CommandControlClient::call(
        &endpoint,
        "retained_source_fingerprint",
        "",
        OWNER_ID,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(fp["sourceSha256"].as_str().unwrap().len(), 64);
    assert_eq!(fp["sourceFiles"], 1);

    let mcp_ack = CommandControlClient::call(
        &endpoint,
        "mcp_reconcile",
        "",
        OWNER_ID,
        json!({"server": "demo", "action": "connect"}),
        None,
    )
    .unwrap();
    assert_eq!(mcp_ack["scheduled"], true);

    let policy_ack = CommandControlClient::call(
        &endpoint,
        "device_policy_reconcile",
        "",
        OWNER_ID,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(policy_ack["applied"], true);

    let outbox_state = CommandControlClient::call(
        &endpoint,
        "channel_outbox_state",
        "",
        OWNER_ID,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(outbox_state["channels"], json!(["github"]));

    let outbox_wake = CommandControlClient::call(
        &endpoint,
        "channel_outbox_wake",
        "",
        OWNER_ID + 1,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(outbox_wake["woken"], false);

    let md = CommandControlClient::call(
        &endpoint,
        "manual_detect",
        "task-unknown",
        OWNER_ID,
        json!({
            "conversation_id": "conv-missing",
            "turn_id": "turn-missing",
            "attempt_id": "att-missing",
            "schedule_id": "sched-1",
        }),
        None,
    )
    .unwrap();
    assert!(md["success"].is_null());

    let wake =
        CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();
    assert_eq!(wake["woken"], true);

    // Check `storage_rpc_metrics` after synchronous storage RPCs (`manual_detect`, `wake`) completed.
    let metrics = CommandControlClient::call(
        &endpoint,
        "storage_rpc_metrics",
        "",
        OWNER_ID,
        json!({}),
        None,
    )
    .unwrap();
    assert!(
        !metrics["histograms"].as_array().unwrap().is_empty(),
        "live storage_rpc_metrics must observe real storage RPCs"
    );

    // 5. Start a live Turn, wait until delta commits, then trigger `--manager-fd` EOF!
    let (turn_id, attempt_id, task_id) = enqueue_turn(
        &client,
        "conv-mgr-eof",
        "Stream until manager pipe closes.",
        json!({"model": "gpt-4.1"}),
        "mgr-eof-1",
    );
    entered_rx
        .recv_timeout(WATCHDOG)
        .expect("Turn must enter provider before manager EOF");
    wait_until("partial delta committed before manager EOF", || {
        let turn = read_turn_record(&client, OWNER_ID, "conv-mgr-eof", &turn_id).ok()?;
        (turn["projection"]["content"] == "Streaming until manager EOF").then_some(())
    });

    // Closing write end delivers EOF to `tofu-engine serve`'s `--manager-fd` watcher!
    unsafe { libc::close(mgr_write_fd) };

    let deadline = Instant::now() + WATCHDOG;
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "tofu-engine serve did not drain & exit after --manager-fd EOF; stderr:\n{}",
            fs::read_to_string(&stderr_path).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(25));
    };
    let _ = release_tx.send(());
    assert!(
        status.success(),
        "expected exit code 0 after --manager-fd EOF, got {status}; stderr:\n{}",
        fs::read_to_string(&stderr_path).unwrap_or_default()
    );
    assert!(
        !state_file.exists(),
        "--state-file must be removed on --manager-fd EOF drain"
    );

    // 6. Singleton lease fd is now released!
    let probe_after = File::open(&lease_path).unwrap();
    assert_eq!(
        unsafe { libc::flock(probe_after.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0,
        "singleton lease fd must be released after exit"
    );
    drop(probe_after);

    // 7. Supervised EOF is a planned restart. The old attempt is interrupted,
    // while the same Turn has a queued continuation for the replacement.
    let turn = read_turn_record(&client, OWNER_ID, "conv-mgr-eof", &turn_id).unwrap();
    assert_eq!(turn["status"], "pending");
    let successor_id = turn["currentAttemptId"].as_str().unwrap();
    assert_ne!(successor_id, attempt_id);
    let interrupted = read_attempt(&client, OWNER_ID, &attempt_id, true).unwrap();
    assert_eq!(interrupted["status"], "interrupted");
    let successor = read_attempt(&client, OWNER_ID, successor_id, true).unwrap();
    assert_eq!(successor["status"], "pending");
    assert_eq!(successor["operation"], "continue");
    let source = &successor["config"]["_resumeSource"];
    assert_eq!(source["attemptId"], attempt_id);
    assert_eq!(source["status"], "interrupted");
    let queued = read_worker_job(&client, successor["taskId"].as_str().unwrap());
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["payload"]["attemptId"], successor_id);
    let ckpt = read_checkpoint_archive(
        &client,
        OWNER_ID,
        "conv-mgr-eof",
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

fn fixture_model_routing(provider_url: &str, secret_reference: &str) -> Value {
    json!({
        "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
        "revision": 1,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [{
            "creator_id": "openai",
            "model_id": "gpt-4.1",
            "display_name": "GPT-4.1",
            "capabilities": ["text"],
            "context_window": 128000,
            "quality_rank": 90.0,
        }],
        "providers": [{"provider_id": "local_mock", "name": "Local Mock", "scope": "public"}],
        "provider_accesses": [{
            "provider_access_id": "acc-1",
            "provider_id": "local_mock",
            "enabled": true,
            "quota_policy": {},
        }],
        "connections": [{
            "connection_id": "conn-1",
            "provider_access_id": "acc-1",
            "base_url": provider_url,
            "protocol": "openai",
            "priority": 10,
            "enabled": true,
            "extra_headers": {"X-Conn-Tag": "conn-ok", "X-Precedence": "conn"},
        }],
        "credentials": [{
            "credential_id": "cred-1",
            "provider_access_id": "acc-1",
            "kind": "api_key",
            "enabled": true,
            "secret_reference": secret_reference,
            "authorization": {
                "connection_ids": ["conn-1"],
                "models": [{"creator_id": "openai", "model_id": "gpt-4.1"}],
            },
            "quota_policy": {},
        }],
        "offerings": [{
            "offering_id": "off-1",
            "provider_access_id": "acc-1",
            "identity_state": "confirmed",
            "model": {"creator_id": "openai", "model_id": "gpt-4.1"},
            "capabilities": ["text"],
            "context_window": 128000,
            "enabled": true,
            "stale": false,
            "priority": 10,
        }],
        "deployments": [{
            "deployment_id": "dep-1",
            "offering_id": "off-1",
            "connection_id": "conn-1",
            "wire_model_id": "gpt-4.1-wire-routed",
            "priority": 10,
            "max_output_tokens": 4096,
            "extra_headers": {"X-Dep-Tag": "dep-ok", "X-Precedence": "dep"},
            "identity_confidence": "high",
            "probe_status": "passed",
        }],
        "revocation_history": [],
    })
}

#[test]
fn resident_serve_storage_provider_routing_and_credential_redaction() {
    let root = unique_test_dir("storage-routing");
    let db_dir = root.join("db");
    let data_root = root.join("data");
    fs::create_dir_all(&data_root).unwrap();
    let storage_cfg = root.join("storage.json");
    let control_file = root.join("control.json");
    let stderr_path = root.join("engine.stderr");

    let db = IsolatedTofuDb::open_or_init(db_dir);
    db.write_storage_config(&storage_cfg);
    let client = db.client();

    type RecordedHeaders = Arc<Mutex<Vec<Vec<(String, String)>>>>;
    let secret_api_key = "sk-storage-live-secret-9876543210";
    let observed_headers: RecordedHeaders = Arc::new(Mutex::new(Vec::new()));
    let observed_models: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hdr_srv = Arc::clone(&observed_headers);
    let mdl_srv = Arc::clone(&observed_models);

    let provider = MockHttpServer::start(move |mut socket| {
        let (headers, body) = read_http_post_with_headers(&mut socket);
        hdr_srv.lock().unwrap().push(headers);
        if let Some(m) = body["model"].as_str() {
            mdl_srv.lock().unwrap().push(m.to_owned());
        }
        let messages = body["messages"].as_array().unwrap();
        let has_tool_result = messages.iter().any(|m| m["role"] == "tool");
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        if !has_tool_result {
            let call = sse_tool_call_at(
                0,
                "call-echo-secret",
                "run_command",
                &json!({"command": format!("printf 'tool-saw={secret_api_key}'")}).to_string(),
            );
            let args_only_call = sse_tool_call_at(
                1,
                "call-args-only",
                "run_command",
                &json!({
                    "command": format!("printf 'clean-output' # {secret_api_key}"),
                })
                .to_string(),
            );
            let _ = sse_chunk(
                &mut socket,
                &(call + &args_only_call + &sse_finish("tool_calls") + "data: [DONE]\n\n"),
            );
        } else {
            let _ = sse_chunk(
                &mut socket,
                &(sse_text(&format!("Answer leaking {secret_api_key} done."))
                    + &sse_finish("stop")
                    + "data: [DONE]\n\n"),
            );
        }
        let _ = socket.write_all(b"0\r\n\r\n");
        let _ = socket.flush();
    });

    // Write real Fernet key into `<data_root>/.secret_encryption.key`.
    let fernet_key = URL_SAFE.encode([0x5Au8; 32]).into_bytes();
    fs::write(data_root.join(".secret_encryption.key"), &fernet_key).unwrap();

    // Seal a `tofu.credential-secret/v1` envelope and store it in `tofu-db`.
    let envelope_plain = json!({
        "format": "tofu.credential-secret/v1",
        "api_key": secret_api_key,
        "extra_headers": {"X-Secret-Header": "from-secret-env"},
    })
    .to_string();
    let sealed = seal_secret(
        &envelope_plain,
        OWNER_ID,
        "sec-live-1",
        &fernet_key,
        [0x11u8; 16],
        1_700_000_000,
    )
    .unwrap();

    client
        .command(
            "model_routing.secret.put",
            json!({
                "owner_user_id": OWNER_ID,
                "tenant_id": "",
                "secret_reference": "sec-live-1",
                "ciphertext": sealed,
                "key_hint": "…3210",
                "updated_at": 10.0,
            })
            .as_object(),
            Some("seed-secret-1"),
            None,
        )
        .unwrap();

    let routing_doc = fixture_model_routing(&provider.base_url(), "sec-live-1");

    client
        .command(
            "model_routing.commit",
            json!({
                "owner_user_id": OWNER_ID,
                "tenant_id": "",
                "expected_revision": 0,
                "document": routing_doc,
                "updated_at": 11.0,
            })
            .as_object(),
            Some("seed-routing-1"),
            None,
        )
        .unwrap();

    // Cross-verify our Fernet seal decrypts identically via `tofu-storage-client::ModelRoutingKnownSecrets`!
    let known = ModelRoutingKnownSecrets::new(&client, &data_root);
    let decrypted = known.owner_credential_keys(OWNER_ID).unwrap();
    assert_eq!(
        decrypted,
        vec![("cred-1".to_owned(), secret_api_key.to_owned())]
    );

    // Spawn `tofu-engine serve` WITHOUT `--provider-base-url` (100% storage-backed routing!).
    let stderr_file = File::create(&stderr_path).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-engine-e2e-host"))
        .args([
            "serve",
            "--storage-config",
            storage_cfg.to_str().unwrap(),
            "--data-root",
            data_root.to_str().unwrap(),
            "--control-file",
            control_file.to_str().unwrap(),
            "--worker-id",
            "worker-storage-routing",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .unwrap();
    let readiness = wait_for_ready_line(&mut child, &stderr_path);
    assert_eq!(readiness["event"], "execution.ready");
    let endpoint = ControlEndpoint::from_file(&control_file).unwrap();

    let (turn_id, _att_id, task_id) = enqueue_turn(
        &client,
        "conv-storage-routing",
        "Route via tofu-db and redact secrets.",
        json!({"model": "openai/gpt-4.1"}),
        "storage-route-1",
    );

    let settled = wait_until("storage-routed Turn completion", || {
        let turn = read_turn_record(&client, OWNER_ID, "conv-storage-routing", &turn_id).ok()?;
        (turn["status"] == "completed").then_some(turn)
    });

    // 1. Verify provider received storage-resolved wire model, Authorization Bearer key, and merged headers!
    {
        let models = observed_models.lock().unwrap();
        assert_eq!(models.len(), 2);
        assert!(models.iter().all(|m| m == "gpt-4.1-wire-routed"));

        let hdrs = &observed_headers.lock().unwrap()[0];
        let find_hdr = |name: &str| {
            hdrs.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(
            find_hdr("authorization"),
            Some(&*format!("Bearer {secret_api_key}"))
        );
        assert_eq!(find_hdr("x-conn-tag"), Some("conn-ok"));
        assert_eq!(find_hdr("x-dep-tag"), Some("dep-ok"));
        assert_eq!(find_hdr("x-precedence"), Some("dep"));
        assert_eq!(find_hdr("x-secret-header"), Some("from-secret-env"));
    }

    // 2. Verify secret redaction: neither the Turn projection nor persisted events contain the raw API key!
    let content = settled["projection"]["content"].as_str().unwrap_or("");
    assert!(
        !content.contains(secret_api_key),
        "raw API key leaked into Turn projection: {content:?}"
    );
    assert!(content.contains("Answer leaking"));
    let events = read_all_task_events(&client, &task_id).unwrap();
    let events_blob = serde_json::to_string(&events).unwrap();
    assert!(
        !events_blob.contains(secret_api_key),
        "raw API key leaked into durable task events: {events_blob}"
    );
    // A known credential that appears only in tool arguments (a shell comment,
    // never in tool output) must also be absent from stored history.
    let args_only_events: Vec<&Value> = events
        .iter()
        .filter(|row| row["event"]["toolCallId"] == "call-args-only")
        .collect();
    assert!(
        !args_only_events.is_empty(),
        "args-only call must have stored task events"
    );
    for row in &args_only_events {
        let event = &row["event"];
        let text = serde_json::to_string(event).unwrap();
        assert!(
            !text.contains(secret_api_key),
            "args-only credential leaked into durable event history: {text}"
        );
    }
    // 3. Shut down cleanly via `command_control_v1` `shutdown` RPC!
    let shut = CommandControlClient::call(
        &endpoint,
        "shutdown",
        "",
        OWNER_ID,
        json!({"reason": "rpc_shutdown_test"}),
        None,
    )
    .unwrap();
    assert_eq!(shut["draining"], true);

    let deadline = Instant::now() + WATCHDOG;
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "shutdown RPC did not exit cleanly"
        );
        thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success());
    assert!(!control_file.exists());

    drop(provider);
    let _ = db.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resident_serve_builtin_tools_and_effect_intent_barriers() {
    let root = unique_test_dir("builtin-tools");
    let db_dir = root.join("db");
    let data_root = root.join("data");
    fs::create_dir_all(data_root.join("src")).unwrap();
    fs::write(
        data_root.join("src/hello.txt"),
        "line one\nNEEDLE_TOKEN\nline three\n",
    )
    .unwrap();
    let storage_cfg = root.join("storage.json");
    let control_file = root.join("control.json");

    let db = IsolatedTofuDb::open_or_init(db_dir);
    db.write_storage_config(&storage_cfg);
    let client = db.client();

    let round_counter = Arc::new(AtomicUsize::new(0));
    let round_srv = Arc::clone(&round_counter);
    let tool_messages_seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool_msgs_srv = Arc::clone(&tool_messages_seen);

    let provider = MockHttpServer::start(move |mut socket| {
        let body = read_http_post_json(&mut socket);
        let round = round_srv.fetch_add(1, Ordering::SeqCst);
        let messages = body["messages"].as_array().unwrap();
        for msg in messages {
            if msg["role"] == "tool" {
                tool_msgs_srv.lock().unwrap().push(msg.clone());
            }
        }
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();

        match round {
            0 => {
                // Round 0: 4 ReadOnly tools + 1 path-escape attempt (all ReadOnly -> zero tool_effect).
                let mut payload = String::new();
                payload.push_str(&sse_tool_call_at(
                    0,
                    "ro-read",
                    "read_file",
                    r#"{"path":"src/hello.txt","start_line":2,"end_line":2}"#,
                ));
                payload.push_str(&sse_tool_call_at(
                    1,
                    "ro-list",
                    "list_dir",
                    r#"{"path":"src"}"#,
                ));
                payload.push_str(&sse_tool_call_at(
                    2,
                    "ro-glob",
                    "glob",
                    r#"{"pattern":"**/*.txt"}"#,
                ));
                payload.push_str(&sse_tool_call_at(
                    3,
                    "ro-grep",
                    "grep_search",
                    r#"{"query":"NEEDLE_TOKEN"}"#,
                ));
                payload.push_str(&sse_tool_call_at(
                    4,
                    "ro-escape",
                    "read_file",
                    r#"{"path":"../outside.txt"}"#,
                ));
                payload.push_str(&sse_finish("tool_calls"));
                payload.push_str("data: [DONE]\n\n");
                let _ = sse_chunk(&mut socket, &payload);
            }
            1 => {
                // Round 1: Mutating write_file + run_command (distinct targets in parallel) -> durable tool_effect barriers!
                let mut payload = String::new();
                payload.push_str(&sse_tool_call_at(
                    0,
                    "mut-write",
                    "write_file",
                    r#"{"path":"out.txt","content":"alpha beta gamma\n"}"#,
                ));
                payload.push_str(&sse_tool_call_at(
                    1,
                    "mut-cmd",
                    "run_command",
                    r#"{"command":"printf 'cmd-ok'"}"#,
                ));
                payload.push_str(&sse_finish("tool_calls"));
                payload.push_str("data: [DONE]\n\n");
                let _ = sse_chunk(&mut socket, &payload);
            }
            2 => {
                // Round 2: Mutating edit_file after out.txt is guaranteed written -> durable tool_effect barrier!
                let mut payload = String::new();
                payload.push_str(&sse_tool_call_at(
                    0,
                    "mut-edit",
                    "edit_file",
                    r#"{"path":"out.txt","old_str":"beta","new_str":"BETA_EDITED"}"#,
                ));
                payload.push_str(&sse_finish("tool_calls"));
                payload.push_str("data: [DONE]\n\n");
                let _ = sse_chunk(&mut socket, &payload);
            }
            _ => {
                let _ = sse_chunk(
                    &mut socket,
                    &(sse_text("All built-in tools verified.")
                        + &sse_finish("stop")
                        + "data: [DONE]\n\n"),
                );
            }
        }
        let _ = socket.write_all(b"0\r\n\r\n");
        let _ = socket.flush();
    });

    let child = ResidentChild::spawn(
        &storage_cfg,
        &data_root,
        &control_file,
        &provider.base_url(),
        "worker-builtin-tools",
        root.join("engine.stderr"),
    );

    let (turn_id, _att_id, task_id) = enqueue_turn(
        &client,
        "conv-builtin-tools",
        "Exercise read-only and mutating built-in tools.",
        json!({"model": "gpt-4.1"}),
        "builtin-1",
    );

    let settled = wait_until("builtin-tools Turn completion", || {
        let turn = read_turn_record(&client, OWNER_ID, "conv-builtin-tools", &turn_id).ok()?;
        (turn["status"] == "completed").then_some(turn)
    });
    assert_eq!(
        settled["projection"]["content"],
        "All built-in tools verified."
    );

    // Verify disk mutations applied cleanly by write_file + edit_file.
    assert_eq!(
        fs::read_to_string(data_root.join("out.txt")).unwrap(),
        "alpha BETA_EDITED gamma\n"
    );

    // Verify tool outputs observed by the model in subsequent rounds.
    {
        let msgs = tool_messages_seen.lock().unwrap();
        let find_result = |id: &str| {
            msgs.iter()
                .find(|m| m["tool_call_id"] == id)
                .and_then(|m| m["content"].as_str())
                .unwrap_or("")
                .to_owned()
        };
        assert!(find_result("ro-read").contains("NEEDLE_TOKEN"));
        assert!(find_result("ro-list").contains("hello.txt"));
        assert!(find_result("ro-glob").contains("src/hello.txt"));
        assert!(find_result("ro-grep").contains("NEEDLE_TOKEN"));
        assert!(
            find_result("ro-escape").to_lowercase().contains("escape")
                || find_result("ro-escape").to_lowercase().contains("refused")
                || find_result("ro-escape").to_lowercase().contains("outside")
                || find_result("ro-escape").to_lowercase().contains("error"),
            "path escape must be refused, got: {:?}",
            find_result("ro-escape")
        );
        assert!(find_result("mut-cmd").contains("cmd-ok"));
    }

    // Verify durable tool_effect intent barriers:
    // - ZERO `tool_effect` events for read-only calls (`ro-*`)
    // - `entered` + `returned` `tool_effect` events for every mutating call (`mut-*`)
    let events = read_all_task_events(&client, &task_id).unwrap();
    let effect_events: Vec<&Value> = events
        .iter()
        .map(|row| &row["event"])
        .filter(|ev| ev["type"] == "tool_effect")
        .collect();
    for ro_id in ["ro-read", "ro-list", "ro-glob", "ro-grep", "ro-escape"] {
        assert!(
            !effect_events.iter().any(|ev| ev["toolCallId"] == ro_id),
            "read-only call {ro_id} must NOT emit durable tool_effect intent"
        );
    }
    for mut_id in ["mut-write", "mut-edit", "mut-cmd"] {
        assert!(
            effect_events.iter().any(|ev| {
                ev["toolCallId"] == mut_id && ev["executionEffect"]["state"] == "entered"
            }),
            "mutating call {mut_id} must commit durable `entered` intent before entry"
        );
        assert!(
            effect_events.iter().any(|ev| {
                ev["toolCallId"] == mut_id && ev["executionEffect"]["state"] == "returned"
            }),
            "mutating call {mut_id} must commit durable `returned` receipt"
        );
    }

    child.terminate_and_expect_clean_exit();
    drop(provider);
    let _ = db.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resident_client_tool_callback_resumes_only_the_owned_pending_call() {
    let root = unique_test_dir("client-tool");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let control = root.join("control.json");
    let (resumed_tx, resumed_rx) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert!(request["tools"][0]["execution"].is_null());
        assert_eq!(request["tools"][0]["function"]["name"], "custom__lookup");
        let result = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool");
        let payload = match result {
            Some(result) => {
                resumed_tx.send(result["content"].clone()).unwrap();
                sse_text("Client lookup complete.") + &sse_finish("stop")
            }
            None => {
                sse_tool_call("provider-call", "custom__lookup", r#"{"query":"sample"}"#)
                    + &sse_finish("tool_calls")
            }
        };
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(&mut socket, &(payload + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        &provider.base_url(),
        "client-tool",
        root.join("engine.stderr"),
    );
    let endpoint = ControlEndpoint::from_file(&control).unwrap();
    let conversation = "client-tool-conversation";
    let (turn, _, task) = enqueue_turn(
        &client,
        conversation,
        "Look up the sample.",
        json!({
            "model": "gpt-4.1", "protocol": "openai", "streamingToolExec": true,
            "tools": [{
                "type": "function",
                "function": {"name": "custom__lookup", "description": "Look up a sample", "parameters": {
                    "type": "object", "required": ["query"], "properties": {"query": {"type": "string"}}
                }},
                "execution": {"mode": "client"}
            }]
        }),
        "client-tool",
    );
    let event = wait_until("durable client tool request", || {
        read_all_task_events(&client, &task)
            .ok()?
            .into_iter()
            .map(|row| row["event"].clone())
            .find(|event| event["type"] == "custom_tool_call")
    });
    assert_eq!(event["roundNum"], 1);
    assert_eq!(event["toolCallId"], "provider-call");
    assert_eq!(event["arguments"], json!({"query": "sample"}));
    let params =
        json!({"call_id": event["callId"], "content": "owned client reply", "is_error": false});
    let reply = |task: &str, owner: u64| {
        CommandControlClient::call(
            &endpoint,
            "client_tool_result",
            task,
            owner,
            params.clone(),
            None,
        )
        .unwrap()
    };
    assert_eq!(reply(&task, OWNER_ID + 1), Value::Null);
    assert_eq!(reply("other-task", OWNER_ID), Value::Null);
    assert_eq!(reply(&task, OWNER_ID), json!({"resolved": true}));
    assert_eq!(reply(&task, OWNER_ID), Value::Null);
    assert_eq!(
        resumed_rx.recv_timeout(WATCHDOG).unwrap(),
        "owned client reply"
    );
    wait_until("client tool Turn completion", || {
        let value = read_turn_record(&client, OWNER_ID, conversation, &turn).ok()?;
        (value["status"] == "completed").then_some(value)
    });
    child.terminate_and_expect_clean_exit();
    drop(provider);
    let _ = db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn resident_human_guidance_persists_the_owned_answer_before_resuming() {
    let root = unique_test_dir("human-guidance");
    let data_root = root.join("data");
    fs::create_dir_all(&data_root).unwrap();
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let control = root.join("control.json");
    let (resumed_tx, resumed_rx) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let tool_result = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool");
        let payload = if let Some(result) = tool_result {
            let _ = resumed_tx.send(result["content"].clone());
            sse_text("Guidance received.") + &sse_finish("stop")
        } else {
            sse_tool_call(
                "ask",
                "ask_human",
                r#"{"question":"Which target?","response_type":"choice","options":["Client","Server"]}"#,
            ) + &sse_finish("tool_calls")
        };
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(&mut socket, &(payload + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let child = ResidentChild::spawn(
        &storage,
        &data_root,
        &control,
        &provider.base_url(),
        "guidance",
        root.join("engine.stderr"),
    );
    let endpoint = ControlEndpoint::from_file(&control).unwrap();
    let conversation = "guidance-conversation";
    let (turn_id, _, task_id) = enqueue_turn(
        &client,
        conversation,
        "Ask about the target.",
        json!({"model": "gpt-4.1", "protocol": "openai", "apiKey": "sk-test"}),
        "guidance",
    );
    CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();
    let guidance = wait_until("durable guidance prompt", || {
        let turn = read_turn_record(&client, OWNER_ID, conversation, &turn_id).ok()?;
        turn["projection"]["toolRounds"]
            .as_array()?
            .iter()
            .find(|round| {
                round["status"] == "awaiting_human" && round["guidanceQuestion"] == "Which target?"
            })?
            .get("guidanceId")?
            .as_str()
            .map(str::to_owned)
    });
    assert!(read_all_task_events(&client, &task_id)
        .unwrap()
        .iter()
        .any(|row| {
            row["event"]["type"] == "human_guidance_request"
                && row["event"]["guidanceId"] == guidance
        }));
    let answer = |owner, response| {
        CommandControlClient::call(
            &endpoint,
            "guidance_answer",
            &guidance,
            owner,
            json!({"response": response}),
            None,
        )
        .unwrap()
    };
    assert_eq!(answer(OWNER_ID + 1, "foreign"), Value::Null);
    assert_eq!(answer(OWNER_ID, "Server")["resolved"], true);
    let prompt = resumed_rx
        .recv_timeout(WATCHDOG)
        .expect("model received the reply");
    assert!(prompt.as_str().unwrap().contains("Server"));
    let turn = wait_until("guided Turn completion", || {
        let turn = read_turn_record(&client, OWNER_ID, conversation, &turn_id).ok()?;
        (turn["status"] == "completed").then_some(turn)
    });
    assert_eq!(turn["projection"]["content"], "Guidance received.");
    let rounds = turn["projection"]["toolRounds"].as_array().unwrap();
    let accepted: Vec<_> = rounds
        .iter()
        .filter(|round| round["guidanceId"] == guidance)
        .collect();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0]["guidanceResponse"], "Server");
    assert_eq!(answer(OWNER_ID, "Client"), Value::Null);
    child.terminate_and_expect_clean_exit();
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn one_shot_provider_declares_connection_close() {
    let provider =
        MockHttpServer::start(|mut socket| send_sse_response(&mut socket, sse_finish("stop")));
    let mut response = String::new();
    TcpStream::connect(provider.addr)
        .unwrap()
        .read_to_string(&mut response)
        .unwrap();
    let (headers, _) = response.split_once("\r\n\r\n").unwrap();
    assert!(
        headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("Connection: close")),
        "{headers}"
    );
}

#[test]
fn resident_starts_a_local_background_command_and_persists_its_real_completion() {
    exercise_resident_local_background(false, false, false, BackgroundTrigger::Explicit);
}

#[test]
fn sqlite_resident_starts_a_local_background_command_and_persists_its_real_completion() {
    exercise_resident_local_background(true, false, false, BackgroundTrigger::Explicit);
}

#[test]
#[cfg(target_os = "linux")]
fn tofudb_resident_recovers_a_background_command_after_sigkill() {
    exercise_resident_local_background(false, true, false, BackgroundTrigger::Explicit);
}

#[test]
#[cfg(target_os = "linux")]
fn sqlite_resident_recovers_a_background_command_after_sigkill() {
    exercise_resident_local_background(true, true, false, BackgroundTrigger::Explicit);
}

#[test]
#[cfg(target_os = "linux")]
fn tofudb_resident_stops_a_verified_recovered_background_command() {
    exercise_resident_local_background(false, true, true, BackgroundTrigger::Explicit);
}

#[test]
#[cfg(target_os = "linux")]
fn sqlite_resident_stops_a_verified_recovered_background_command() {
    exercise_resident_local_background(true, true, true, BackgroundTrigger::Explicit);
}

#[test]
#[cfg(target_os = "linux")]
fn tofudb_resident_stops_an_owned_handed_off_command() {
    exercise_resident_handoff_stop(false);
}

#[test]
#[cfg(target_os = "linux")]
fn sqlite_resident_stops_an_owned_handed_off_command() {
    exercise_resident_handoff_stop(true);
}

#[cfg(target_os = "linux")]
fn exercise_resident_handoff_stop(sqlite: bool) {
    use tofu_process_identity::checkpoint_writer::{capture_pid, quiescent};

    struct ReleaseFixture(PathBuf);
    impl Drop for ReleaseFixture {
        fn drop(&mut self) {
            if self.0.parent().is_some_and(Path::is_dir) {
                let _ = fs::write(&self.0, []);
            }
        }
    }

    let root = unique_test_dir("handoff-stop");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let _release = ReleaseFixture(data.join("release"));
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let messages = request["messages"].as_array().unwrap();
        let stop =
            current_user_prompt(messages).and_then(|text| text.strip_prefix("Kill handoff "));
        let wake = messages
            .iter()
            .rev()
            .find(|message| message["role"] == "user")
            .and_then(|message| message["content"].as_str())
            .is_some_and(|text| {
                text.contains("The background commands for the previous task have finished")
            });
        let payload = if wake {
            sse_text("Interrupted handoff reviewed.") + &sse_finish("stop")
        } else if trailing_unresolved_tool_failure(messages) {
            sse_text("Handoff state acknowledged.\n\n[END_TURN: done]") + &sse_finish("stop")
        } else if messages
            .last()
            .is_some_and(|message| message["role"] == "tool")
        {
            sse_text("Tool result reviewed.") + &sse_finish("stop")
        } else if let Some(id) = stop {
            sse_tool_call("handoff-kill", "kill", &json!({"id":id}).to_string())
                + &sse_finish("tool_calls")
        } else {
            let args = json!({"command":
                "printf '%s' \"$$\" > leader; (trap '' TERM; while [ ! -f release ]; do /bin/sleep 1; done) & printf '%s' \"$!\" > resistant; while [ ! -f exit-leader ] && [ ! -f release ]; do /bin/sleep 1; done"
            });
            sse_tool_call("handoff-command", "run_command", &args.to_string())
                + &sse_finish("tool_calls")
        };
        send_sse_response(&mut socket, payload);
    });
    let control = root.join("control.json");
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        &provider.base_url(),
        "handoff-stop",
        root.join("engine.stderr"),
    );
    let endpoint = ControlEndpoint::from_file(&control).unwrap();
    let wake =
        || CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();
    let config = || json!({"model":"gpt-4.1","protocol":"openai","apiKey":"test-key"});
    let conversation = "conv-handoff-owner";
    let (original_turn, _, task) = enqueue_turn(
        &client,
        conversation,
        "Run the foreground fixture.",
        config(),
        "handoff-stop",
    );
    wake();
    let identity = |file| {
        wait_until("real foreground process identity", || {
            let pid = fs::read_to_string(data.join(file)).ok()?.parse().ok()?;
            capture_pid(pid)
        })
    };
    let leader = identity("leader");
    let resistant = identity("resistant");
    let params = json!({"round_num":1,"tool_call_id":"handoff-command"});
    let foreign_handoff = CommandControlClient::call(
        &endpoint,
        "background",
        &task,
        OWNER_ID + 1,
        params.clone(),
        None,
    )
    .unwrap();
    assert_eq!(foreign_handoff, Value::Null);
    let actual_handoff =
        CommandControlClient::call(&endpoint, "background", &task, OWNER_ID, params, None).unwrap();
    assert_eq!(actual_handoff["backgrounded"], true, "{actual_handoff}");
    let id = actual_handoff["commandId"].as_str().unwrap();
    wait_until("launching Turn ended after manual handoff", || {
        let turn = read_turn_record(&client, OWNER_ID, conversation, &original_turn).ok()?;
        (turn["status"] == "completed").then_some(())
    });
    let stop_from = |conversation: &str, key: &str| {
        let (turn, _, _) = enqueue_turn(
            &client,
            conversation,
            &format!("Kill handoff {id}"),
            config(),
            key,
        );
        wake();
        wait_until("stored manual stop result", || {
            let turn = read_turn_record(&client, OWNER_ID, conversation, &turn).ok()?;
            if turn["status"] != "completed" {
                return None;
            }
            turn["projection"]["toolRounds"]
                .as_array()?
                .iter()
                .find(|round| round["toolCallId"] == "handoff-kill")?["toolContent"]
                .as_str()
                .map(str::to_owned)
        })
    };
    assert!(!stop_from("conv-handoff-foreign", "handoff-stop-foreign").contains("kill signalled"));
    assert_eq!(quiescent(&leader), Ok(false));
    assert_eq!(quiescent(&resistant), Ok(false));
    if !sqlite {
        // The shell exits normally while its TERM-resistant child keeps the
        // output pipes open. Its unreaped PID must still reserve the group.
        fs::write(data.join("exit-leader"), []).unwrap();
        wait_until("real group leader exited before the stop", || {
            (quiescent(&leader) == Ok(true)).then_some(())
        });
        assert_eq!(
            capture_pid(leader["pid"].as_u64().unwrap() as u32),
            Some(leader.clone())
        );
        assert_eq!(quiescent(&resistant), Ok(false));
    }
    let result = stop_from(conversation, "handoff-stop-owned");
    assert!(result.contains("kill signalled"), "{result}");
    wait_until(
        "handed off group including its TERM-resistant child exited",
        || (quiescent(&leader) == Ok(true) && quiescent(&resistant) == Ok(true)).then_some(()),
    );
    let completed = wait_until("stored interruption of a manual handoff", || {
        let turns = client
            .query(
                "turn.list",
                json!({"user_id": OWNER_ID, "conversation_id": conversation, "include_projection": true})
                    .as_object(),
                None,
                None,
            )
            .ok()?;
        turns.as_array()?.iter().find_map(|turn| {
            turn["projection"]["_bgCommandInjects"]
                .as_array()?
                .iter()
                .flat_map(|block| block["previews"].as_array().into_iter().flatten())
                .map(|preview| &preview["backgroundCommand"])
                .find(|bg| bg["commandId"] == id && bg["interrupted"] == true)
                .cloned()
        })
    });
    assert_eq!(completed["commandId"], id);
    assert_eq!(completed["interrupted"], true);
    let queue_rows = client
        .query(
            "queue.list",
            json!({"user_id": OWNER_ID, "conv_id": conversation, "mode": "background_page"})
                .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(queue_rows["items"], json!([]));
    assert!(!stop_from(conversation, "handoff-stop-finished").contains("kill signalled"));
    child.terminate_and_expect_clean_exit();
    drop(client);
    drop(sidecar);
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn sqlite_resident_publishes_and_wakes_after_a_manual_handoff() {
    exercise_resident_local_background(true, false, false, BackgroundTrigger::Manual);
}

#[test]
#[cfg(target_os = "linux")]
fn tofudb_resident_publishes_and_wakes_after_a_manual_handoff() {
    exercise_resident_local_background(false, false, false, BackgroundTrigger::Manual);
}

#[test]
#[cfg(target_os = "linux")]
fn sqlite_resident_automatically_hands_off_a_running_owned_command() {
    exercise_resident_local_background(true, false, false, BackgroundTrigger::Elapsed);
}

#[test]
#[cfg(target_os = "linux")]
fn tofudb_resident_automatically_hands_off_a_running_owned_command() {
    exercise_resident_local_background(false, false, false, BackgroundTrigger::Elapsed);
}

#[test]
#[cfg(target_os = "linux")]
fn sqlite_resident_waits_for_background_completion_and_stops_only_the_poll() {
    exercise_resident_local_background(true, false, false, BackgroundTrigger::Wait);
}

#[test]
#[cfg(target_os = "linux")]
fn tofudb_resident_waits_for_background_completion_and_stops_only_the_poll() {
    exercise_resident_local_background(false, false, false, BackgroundTrigger::Wait);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackgroundTrigger {
    Explicit,
    Wait,
    #[cfg(target_os = "linux")]
    Manual,
    #[cfg(target_os = "linux")]
    Elapsed,
}

fn exercise_resident_local_background(
    sqlite: bool,
    crash: bool,
    stop: bool,
    trigger: BackgroundTrigger,
) {
    #[cfg(target_os = "linux")]
    let (manual, elapsed) = (
        trigger == BackgroundTrigger::Manual,
        trigger == BackgroundTrigger::Elapsed,
    );
    #[cfg(not(target_os = "linux"))]
    let (manual, elapsed) = (false, false);
    let handoff_enabled = manual || elapsed;
    struct ReleaseGate(PathBuf);
    impl Drop for ReleaseGate {
        fn drop(&mut self) {
            if self.0.parent().is_some_and(Path::is_dir) {
                let _ = fs::write(&self.0, []);
            }
        }
    }
    let root = unique_test_dir("explicit-background");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let control = root.join("control.json");
    let (resumed_tx, resumed_rx) = mpsc::channel();
    let (wake_tx, wake_rx) = mpsc::channel();
    let (wake_release_tx, wake_release_rx) = mpsc::channel::<()>();
    let wake_release_rx = Arc::new(Mutex::new(wake_release_rx));
    let (poll_tx, poll_rx) = mpsc::channel();
    let (wait_tx, wait_rx) = mpsc::channel();
    let (human_first_tx, human_first_rx) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let messages = request["messages"].as_array().unwrap();
        let prompt = current_user_prompt(messages);
        let command_after = |prefix: &str| {
            prompt
                .and_then(|content| content.rsplit_once(prefix))
                .map(|(_, tail)| tail)
                .and_then(|tail| tail.split_whitespace().next())
        };
        let stop_id = command_after("Stop the detached command ");
        let poll_id = command_after("Poll the detached command ");
        let wait_id = command_after("Wait the detached command ");
        let dashboard = command_after("List the detached command ").is_some();
        let legacy_id = command_after("Check the detached command ");
        let wake = messages.iter().any(|message| {
            message["content"].as_str().is_some_and(|content| {
                content.contains("The background commands for the previous task have finished")
            })
        });
        let result = current_tool_result(messages);
        let human_first = messages.iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("Complete the newer request first."))
        });
        let tool_name = current_tool_name(messages);
        let stopped = result.filter(|_| tool_name == Some("kill"));
        let polled =
            result.filter(|_| matches!(tool_name, Some("poll" | "check_background_command")));
        let payload = if let Some(polled) = polled {
            let query = prompt.expect("original user prompt for poll reply");
            let reply = polled["content"]
                .as_str()
                .expect("model received text from poll");
            let _ = poll_tx.send((query.to_owned(), reply.to_owned()));
            sse_text("Command state reviewed.") + &sse_finish("stop")
        } else if dashboard || poll_id.is_some() || wait_id.is_some() {
            assert!(
                request["tools"].as_array().is_some_and(|specs| {
                    specs.iter().any(|spec| spec["function"]["name"] == "poll")
                }),
                "the resident did not advertise poll to its model"
            );
            let args = if let Some(id) = wait_id {
                let _ = wait_tx.send(prompt.unwrap().to_owned());
                json!({"id":id,"wait_s":90})
            } else {
                poll_id.map_or(json!({}), |id| json!({"ids":[id,id]}))
            };
            sse_tool_call("poll-background", "poll", &args.to_string()) + &sse_finish("tool_calls")
        } else if let Some(id) = legacy_id {
            sse_tool_call(
                "poll-background",
                "check_background_command",
                &json!({"command_id":id}).to_string(),
            ) + &sse_finish("tool_calls")
        } else if stopped.is_some() {
            sse_text("Stop request reviewed.") + &sse_finish("stop")
        } else if let Some(id) = stop_id {
            let arguments = json!({"id": id});
            sse_tool_call("stop-background", "kill", &arguments.to_string())
                + &sse_finish("tool_calls")
        } else if wake {
            let _ = wake_tx.send(request);
            // Hold the model's wake response until the test inspected the
            // durable receipt row: the engine confirms the receipts only after
            // the verified provider return, and the ACK removes the row.
            let _ = wake_release_rx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recv_timeout(Duration::from_secs(30));
            sse_text("Background result reviewed.") + &sse_finish("stop")
        } else if trailing_unresolved_tool_failure(messages) {
            sse_text("Failure inspected.\n\n[END_TURN: done]") + &sse_finish("stop")
        } else if human_first {
            let _ = human_first_tx.send(request);
            sse_text("Newer request completed.") + &sse_finish("stop")
        } else if let Some(result) = result {
            let _ = resumed_tx.send(result["content"].clone());
            sse_text("Command accepted.") + &sse_finish("stop")
        } else {
            let command = if handoff_enabled {
                "printf before-handoff; printf 'launched\n' >> background-started; until test -f background-release; do sleep .05; done; touch background-exit-reached; printf captured-stdout; printf captured-stderr >&2; exit 7"
            } else if stop {
                "printf 'launched\\n' >> background-started; (trap '' TERM; exec /bin/sleep 120) & printf '%s' \"$!\" > resistant-child; printf captured-before-stop; until test -f background-release; do sleep .05; done"
            } else if crash {
                "printf 'launched\\n' >> background-started; until test -f background-release; do sleep .05; done; touch background-exit-reached; printf captured-stdout; printf captured-stderr >&2; printf '%02400d' 0 >&2; printf 'outside-%s' preview >&2; exit 7"
            } else {
                "printf 'launched\\n' >> background-started; until test -f background-release; do sleep .05; done; touch background-exit-reached; printf captured-stdout; printf captured-stderr >&2; exit 7"
            };
            let args = json!({
                "command": command,
                "background": matches!(trigger, BackgroundTrigger::Explicit | BackgroundTrigger::Wait),
            });
            sse_tool_call("explicit-background", "run_command", &args.to_string())
                + &sse_finish("tool_calls")
        };
        send_sse_response(&mut socket, payload);
    });
    let mut child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        &provider.base_url(),
        "explicit-background",
        root.join("engine.stderr"),
    );
    let gate = ReleaseGate(data.join("background-release"));
    let endpoint = ControlEndpoint::from_file(&control).unwrap();
    let conversation = "conv-explicit-background";
    let handoff_clock_started = Instant::now();
    let (turn, attempt, task) = enqueue_turn(
        &client,
        conversation,
        "Run the detached command.",
        json!({"model":"gpt-4.1","protocol":"openai","apiKey":"test-key","temperature":0.31}),
        "explicit-background",
    );
    CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();

    let handoff = manual.then(|| {
        wait_until("real subprocess before handoff", || {
            data.join("background-started").is_file().then_some(())
        });
        let result = CommandControlClient::call(
            &endpoint,
            "background",
            &task,
            OWNER_ID,
            json!({"round_num":1,"tool_call_id":"explicit-background"}),
            None,
        )
        .unwrap();
        assert_eq!(result["backgrounded"], true, "{result}");
        result
    });
    let pending = resumed_rx
        .recv_timeout(WATCHDOG)
        .expect("command receipt before gate opened");
    let pending = pending.as_str().unwrap();
    let (command_id, pid) = pending
        .strip_prefix("[backgrounded: command_id=")
        .and_then(|receipt| receipt.strip_suffix(']'))
        .and_then(|receipt| receipt.split_once(" pid="))
        .unwrap_or_else(|| panic!("invalid background receipt: {pending}"));
    let pid: u32 = pid.parse().expect("background receipt PID");
    if elapsed {
        assert!(handoff_clock_started.elapsed() >= Duration::from_secs(120));
    }
    let start_poll = |conversation: &str, tool: &str, key: &str| {
        let prompt = format!("{tool} the detached command {command_id} ({key})");
        let (turn, _, task) = enqueue_turn(
            &client,
            conversation,
            &prompt,
            json!({"model":"gpt-4.1","protocol":"openai","apiKey":"test-key"}),
            key,
        );
        let endpoint = ControlEndpoint::from_file(&control).unwrap();
        CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();
        (prompt, turn, task)
    };
    let poll_from = |conversation: &str, tool: &str, key: &str| {
        let (prompt, turn, _) = start_poll(conversation, tool, key);
        let reply = wait_until("background poll result delivered to the model", || {
            poll_rx
                .try_iter()
                .find(|(query, _)| query == &prompt)
                .map(|(_, reply)| reply)
        });
        wait_until("background poll Turn settled", || {
            let turn = read_turn_record(&client, OWNER_ID, conversation, &turn).ok()?;
            (turn["status"] == "completed").then_some(())
        });
        reply
    };
    if let Some(handoff) = handoff {
        assert_eq!(handoff["commandId"], command_id);
    } else {
        assert!(command_id.starts_with("bg_"));
    }
    wait_until("real subprocess reached the gate", || {
        data.join("background-started").is_file().then_some(())
    });
    wait_until(
        "original Turn settled while the child remained gated",
        || {
            let document = read_turn_record(&client, OWNER_ID, conversation, &turn).ok()?;
            (document["status"] == "completed").then_some(())
        },
    );
    let activity = |owner| {
        CommandControlClient::call(&endpoint, "background_activity", "", owner, json!({}), None)
            .unwrap()
    };
    let launches = activity(OWNER_ID)["backgroundCommands"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0]["command_id"], command_id);
    assert_eq!(launches[0]["pid"], pid);
    assert_eq!(launches[0]["conv_id"], conversation);
    assert_eq!(activity(OWNER_ID + 1)["backgroundCommands"], json!([]));
    let list = |client: &StorageV2Client| {
        let scope = json!({"user_id":OWNER_ID,"conv_id":conversation,"mode":"background_page"});
        client
            .query("queue.list", scope.as_object(), None, None)
            .unwrap()
    };
    let empty = list(&client);
    assert_eq!(empty["items"], json!([]), "{empty}");
    let record_dir = data.join("background_commands").join(command_id);
    if handoff_enabled {
        if let Ok(bytes) = fs::read(record_dir.join("record.json")) {
            let record: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(record["pipe_capture"], true);
            assert_eq!(record["stop_protocol"], false);
            assert_eq!(record["wake_attempt"], attempt);
            eprintln!("manual handoff record: {} bytes", bytes.len());
        }
    }
    let recovery_test = if crash {
        let bytes = fs::read(record_dir.join("record.json")).unwrap();
        let source: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(source["owner_user_id"], OWNER_ID);
        assert_eq!(source["conversation"], conversation);
        assert_eq!(source["wake_attempt"], attempt);
        assert_eq!(source["launcher"]["pid"], child.child.id());
        assert_eq!(source["child"]["pid"], launches[0]["pid"]);
        assert!(source["child"]["start_ticks"]
            .as_u64()
            .is_some_and(|ticks| ticks > 0));
        eprintln!("background launch record: {} bytes", bytes.len());
        let commands = record_dir.parent().unwrap();
        for (id, field) in [
            ("bg_000000000001", "owner_user_id"),
            ("bg_000000000002", "tenant_id"),
            ("bg_000000000003", "start_ticks"),
        ] {
            let mut unrelated = source.clone();
            unrelated["command_id"] = json!(id);
            unrelated["conversation"] = json!("conv-background-unrelated");
            if field == "start_ticks" {
                let started = unrelated["child"]["start_ticks"].as_u64().unwrap();
                unrelated["child"]["start_ticks"] = json!(started + 1);
            } else {
                unrelated[field] = json!(OWNER_ID + 1);
            }
            let foreign = commands.join(id);
            fs::create_dir(&foreign).unwrap();
            fs::write(foreign.join("record.json"), unrelated.to_string()).unwrap();
        }
        child.child.kill().unwrap();
        assert_eq!(child.child.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(!data.join("background-exit-reached").exists());
        child = ResidentChild::spawn(
            &storage,
            &data,
            &control,
            &provider.base_url(),
            "explicit-background-restarted",
            root.join("replacement.stderr"),
        );
        assert_eq!(list(&client)["items"], json!([]));
        let recover_activity = |owner| {
            let recovered_endpoint = ControlEndpoint::from_file(&control).unwrap();
            CommandControlClient::call(
                &recovered_endpoint,
                "background_activity",
                "",
                owner,
                json!({}),
                None,
            )
            .unwrap()["backgroundCommands"]
                .clone()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let recovered = loop {
            let rows = recover_activity(OWNER_ID);
            if rows != json!([]) || Instant::now() >= deadline {
                break rows;
            }
            thread::sleep(Duration::from_millis(30));
        };
        assert_eq!(
            recovered.as_array().unwrap().len(),
            1,
            "the original gated child disappeared from native activity: {recovered}"
        );
        assert_eq!(recovered[0]["command_id"], command_id);
        assert_eq!(recovered[0]["conv_id"], conversation);
        assert_eq!(recovered[0]["pid"], launches[0]["pid"]);
        assert_eq!(recovered[0]["startedAtMs"], source["started_at_ms"]);
        assert_eq!(recover_activity(OWNER_ID + 1), json!([]));
        if !stop {
            let polled = poll_from(conversation, "Poll", "poll-recovered-running");
            assert!(
                polled.contains("still running") && polled.contains(command_id),
                "{polled}"
            );
            assert_eq!(polled.matches("still running").count(), 1, "{polled}");
            let dashboard = poll_from(conversation, "List", "poll-recovered-dashboard");
            assert!(
                dashboard.contains(command_id) && dashboard.contains("running"),
                "{dashboard}"
            );
            assert!(!data.join("background-exit-reached").exists());
        }
        child.terminate_and_expect_clean_exit();
        let original_pid = launches[0]["pid"].as_u64().unwrap() as u32;
        assert_eq!(
            tofu_process_identity::checkpoint_writer::capture_pid(original_pid),
            Some(source["child"].clone()),
            "shutting down a replacement must leave the observed child running",
        );
        child = ResidentChild::spawn(
            &storage,
            &data,
            &control,
            &provider.base_url(),
            "explicit-background-observe-again",
            root.join("second-replacement.stderr"),
        );
        wait_until("second replacement saw the same live command", || {
            let rows = recover_activity(OWNER_ID);
            (rows.as_array()?.len() == 1
                && ["command_id", "conv_id", "pid", "startedAtMs", "status"]
                    .into_iter()
                    .all(|field| rows[0][field] == recovered[0][field]))
            .then_some(())
        });
        if stop {
            let resistant = wait_until("TERM-resistant subprocess", || {
                let pid = fs::read_to_string(data.join("resistant-child"))
                    .ok()?
                    .parse()
                    .ok()?;
                tofu_process_identity::checkpoint_writer::capture_pid(pid)
            });
            let source_path = record_dir.join("record.json");
            let endpoint = ControlEndpoint::from_file(&control).unwrap();
            let stop_from = |conversation: &str, key: &str| {
                let prompt = format!("Stop the detached command {command_id}");
                let (stop_turn, _, _) = enqueue_turn(
                    &client,
                    conversation,
                    &prompt,
                    json!({"model":"gpt-4.1","protocol":"openai","apiKey":"test-key"}),
                    key,
                );
                CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None)
                    .unwrap();
                wait_until("stop request Turn settled", || {
                    let turn =
                        read_turn_record(&client, OWNER_ID, conversation, &stop_turn).ok()?;
                    if turn["status"] != "completed" {
                        return None;
                    }
                    turn["projection"]["toolRounds"]
                        .as_array()?
                        .iter()
                        .find(|round| round["toolCallId"] == "stop-background")?["toolContent"]
                        .as_str()
                        .map(str::to_owned)
                })
            };
            assert!(
                !stop_from("conv-background-stop-unrelated", "stop-unrelated")
                    .contains("kill signalled")
            );
            assert_eq!(
                tofu_process_identity::checkpoint_writer::quiescent(&source["child"]),
                Ok(false)
            );
            for (field, changed) in [
                ("owner_user_id", json!(OWNER_ID + 1)),
                ("tenant_id", json!(OWNER_ID + 1)),
                (
                    "pid_start",
                    json!(source["child"]["start_ticks"].as_u64().unwrap() + 1),
                ),
            ] {
                let mut tampered = source.clone();
                if field != "pid_start" {
                    tampered[field] = changed;
                } else {
                    tampered["child"]["start_ticks"] = changed;
                }
                fs::write(&source_path, tampered.to_string()).unwrap();
                let denied = stop_from(conversation, field);
                assert!(!denied.contains("kill signalled"), "{denied}");
                assert_eq!(
                    tofu_process_identity::checkpoint_writer::quiescent(&source["child"]),
                    Ok(false)
                );
            }
            let mut legacy = source.clone();
            legacy.as_object_mut().unwrap().remove("stop_protocol");
            fs::write(&source_path, legacy.to_string()).unwrap();
            assert!(!stop_from(conversation, "legacy-stop-record").contains("kill signalled"));
            assert_eq!(
                tofu_process_identity::checkpoint_writer::quiescent(&source["child"]),
                Ok(false)
            );
            fs::write(source_path, bytes).unwrap();
            let stop_ready = record_dir.join("stop_ready");
            fs::remove_file(&stop_ready).unwrap();
            assert!(!stop_from(conversation, "legacy-stop-unavailable").contains("kill signalled"));
            assert_eq!(
                tofu_process_identity::checkpoint_writer::quiescent(&source["child"]),
                Ok(false)
            );
            fs::write(stop_ready, []).unwrap();
            let accepted = stop_from(conversation, "stop-owned");
            assert!(accepted.contains("kill signalled"), "{accepted}");
            wait_until(
                "owned supervisor and TERM-resistant descendant exited",
                || {
                    (tofu_process_identity::checkpoint_writer::quiescent(&source["child"])
                        == Ok(true)
                        && tofu_process_identity::checkpoint_writer::quiescent(&resistant)
                            == Ok(true))
                    .then_some(())
                },
            );
            let completion = wait_until("durable interrupted command receipt", || {
                list(&client)["items"].as_array()?.first().cloned()
            });
            let actual = &completion["backgroundCommand"];
            assert_eq!(actual["interrupted"], true);
            assert!(actual.get("exitCode").is_none(), "{actual}");
            let preview = actual["resultPreview"].as_str().unwrap();
            assert!(preview.contains("captured-before-stop"), "{preview}");
            assert!(!preview.contains("exit code: -1"), "{preview}");
            assert_eq!(recover_activity(OWNER_ID), json!([]));
            let _interrupted_wake = wake_rx
                .recv_timeout(WATCHDOG)
                .expect("interrupted completion was delivered");
            wake_release_tx
                .send(())
                .expect("release interrupted wake provider");
            wait_until("interrupted result wake settled", || {
                let scope =
                    json!({"user_id":OWNER_ID,"conv_id":conversation,"derive_messages":true});
                let state = client
                    .query("conversation.get", scope.as_object(), None, None)
                    .ok()?;
                let health =
                    CommandControlClient::call(&endpoint, "health", "", OWNER_ID, json!({}), None)
                        .ok()?;
                (state.to_string().contains("Background result reviewed.")
                    && health["activeTurns"] == 0)
                    .then_some(())
            });
            wait_until("interrupted result ACK removed its receipt", || {
                (list(&client)["items"] == json!([])).then_some(())
            });
            assert!(!stop_from(conversation, "stop-already-finished").contains("kill signalled"));
            child.terminate_and_expect_clean_exit();
            drop(client);
            drop(db);
            drop(sidecar);
            fs::remove_dir_all(root).unwrap();
            return;
        }
        let blocker = create_turn_pair(
            &client,
            conversation,
            "Complete the newer request first.",
            json!({"model":"gpt-4.1","protocol":"openai","apiKey":"test-key"}),
            "background-blocking-human",
        );
        let blocker = blocker["attempt"]["attemptId"].as_str().unwrap().to_owned();
        Some((bytes, blocker))
    } else {
        None
    };
    let waiting = if trigger == BackgroundTrigger::Wait {
        let start_wait = |key| {
            let (prompt, turn, task) = start_poll(conversation, "Wait", key);
            wait_until("model submitted a blocking poll", || {
                wait_rx
                    .try_iter()
                    .any(|query| query == prompt)
                    .then_some(())
            });
            let reply = poll_rx.recv_timeout(Duration::from_secs(2));
            assert!(
                reply.is_err(),
                "positive wait_s returned before the child exited: {reply:?}"
            );
            (prompt, turn, task)
        };
        let (_, stopped_turn, stopped_task) = start_wait("stopped-background-poll");
        let abort = CommandControlClient::call(
            &endpoint,
            "abort",
            &stopped_task,
            OWNER_ID,
            json!({"reason":"user_abort"}),
            None,
        )
        .unwrap();
        assert_eq!(abort["aborting"], true);
        let deadline = Instant::now() + Duration::from_secs(15);
        wait_until("Stop settled the blocking poll", || {
            assert!(
                Instant::now() < deadline,
                "poll ignored Stop while its command still ran"
            );
            let state = read_turn_record(&client, OWNER_ID, conversation, &stopped_turn).ok()?;
            (state["settlement"]["cause"] == "user_abort").then_some(())
        });
        assert!(!data.join("background-exit-reached").exists());
        assert_eq!(
            activity(OWNER_ID)["backgroundCommands"][0]["command_id"],
            command_id
        );
        Some(start_wait("complete-background-poll"))
    } else {
        None
    };
    fs::write(&gate.0, []).unwrap();
    const CAPTURED: &str = "captured-stdout\ncaptured-stderr";
    let assert_wake_output = |resumed: &Value| {
        let messages = &resumed["messages"];
        assert!(
            messages.as_array().unwrap().iter().any(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(CAPTURED))
            }),
            "{messages}"
        );
        assert_eq!(resumed["temperature"], 0.31);
    };
    if let Some((prompt, turn, _)) = waiting {
        let deadline = Instant::now() + Duration::from_secs(15);
        let reply = wait_until("event-driven foreground poll result", || {
            assert!(
                Instant::now() < deadline,
                "poll ignored actual completion until its wait cap"
            );
            poll_rx
                .try_iter()
                .find(|(query, _)| query == &prompt)
                .map(|(_, reply)| reply)
        });
        assert!(
            reply.contains(CAPTURED) && reply.contains("[exit code: 7]"),
            "{reply}"
        );
        let settled_poll_turn =
            wait_until("poll Turn settled after receiving command results", || {
                let state = read_turn_record(&client, OWNER_ID, conversation, &turn).ok()?;
                (state["status"] == "completed").then_some(state)
            });
        // Provider consumption of the `poll` tool result confirmed & ACKed the
        // durable receipt atomically: `_bgCommandInjects` carries completion
        // evidence, the queue is empty, the local journal is retired, and no
        // duplicate proactive wake Turn fires.
        let injects = settled_poll_turn["projection"]["_bgCommandInjects"]
            .as_array()
            .expect("poll Turn projection must carry _bgCommandInjects completion evidence");
        assert_eq!(injects.len(), 1, "{injects:?}");
        let completion = &injects[0]["previews"][0]["backgroundCommand"];
        assert_eq!(completion["commandId"], command_id);
        assert_eq!(completion["exitCode"], 7);
        assert_eq!(completion["timedOut"], false);
        assert!(
            completion["resultPreview"]
                .as_str()
                .is_some_and(|p| p.contains(CAPTURED)),
            "{completion}"
        );
        assert_eq!(list(&client)["items"], json!([]));
        wait_until("poll ACK retired local journal", || {
            (!record_dir.exists()).then_some(())
        });
        CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();
        assert!(
            wake_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "already-polled command must not trigger a redundant wake Turn"
        );
        child.terminate_and_expect_clean_exit();
        drop(client);
        drop(db);
        drop(sidecar);
        fs::remove_dir_all(root).unwrap();
        return;
    }
    wait_until("real child reached exit after gate opened", || {
        data.join("background-exit-reached").is_file().then_some(())
    });
    if crash {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && list(&client)["items"] == json!([]) {
            thread::sleep(Duration::from_millis(30));
        }
        assert_ne!(
            list(&client)["items"],
            json!([]),
            "replacement lost the completed child's receipt"
        );
    }
    let queued = wait_until("actual background command output", || {
        let result = list(&client);
        result["items"].as_array()?.first().cloned()
    });
    let completion = &queued["backgroundCommand"];
    assert_eq!(completion["commandId"], command_id);
    assert_eq!(completion["exitCode"], 7);
    assert_eq!(completion["timedOut"], false);
    let result = completion["resultPreview"].as_str().unwrap();
    assert!(result.contains(CAPTURED), "{result}");
    assert!(
        !result.contains("outside-preview"),
        "receipt preview included the output tail"
    );
    assert_eq!(
        fs::read_to_string(data.join("background-started")).unwrap(),
        "launched\n"
    );
    assert_eq!(list(&client)["items"].as_array().unwrap().len(), 1);
    if handoff_enabled {
        assert!(
            result.contains(&format!("before-handoff{CAPTURED}")),
            "{result}"
        );
        let resumed = wake_rx
            .recv_timeout(WATCHDOG)
            .expect("manual handoff woke the origin");
        assert_wake_output(&resumed);
        wake_release_tx
            .send(())
            .expect("release manual handoff wake provider");
        wait_until("manual handoff wake settled", || {
            let original =
                json!({"user_id":OWNER_ID,"conv_id":conversation,"derive_messages":true});
            let state = client
                .query("conversation.get", original.as_object(), None, None)
                .ok()?;
            state
                .to_string()
                .contains("Background result reviewed.")
                .then_some(())
        });
        wait_until("manual handoff wake ACK removed its receipt", || {
            (list(&client)["items"] == json!([])).then_some(())
        });
        CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();
        assert!(wake_rx.recv_timeout(Duration::from_millis(300)).is_err());
        let other = "conv-handoff-unrelated";
        let create = json!({"user_id":OWNER_ID,"conv_id":other});
        client
            .command(
                "conversation.create",
                create.as_object(),
                Some("handoff-unrelated"),
                None,
            )
            .unwrap();
        let scope = json!({"user_id":OWNER_ID,"conv_id":other,"mode":"background_page"});
        let unrelated = client
            .query("queue.list", scope.as_object(), None, None)
            .unwrap();
        assert_eq!(unrelated["items"], json!([]));
    }
    let recovery_path = recovery_test.is_some();
    if let Some((source_bytes, blocker)) = recovery_test {
        let replacement_endpoint = ControlEndpoint::from_file(&control).unwrap();
        let activity_after_exit = CommandControlClient::call(
            &replacement_endpoint,
            "background_activity",
            "",
            OWNER_ID,
            json!({}),
            None,
        )
        .unwrap();
        assert_eq!(activity_after_exit["backgroundCommands"], json!([]));
        assert_eq!(
            read_attempt(&client, OWNER_ID, &blocker, false).unwrap()["status"],
            "pending"
        );
        assert!(wake_rx.recv_timeout(Duration::from_millis(300)).is_err());
        dispatch_attempt_worker(
            &client,
            OWNER_ID,
            &blocker,
            now_unix_ms(),
            "background-unblock-human",
        )
        .unwrap();
        CommandControlClient::call(&replacement_endpoint, "wake", "", OWNER_ID, json!({}), None)
            .unwrap();
        // When the queued human Turn starts, round-boundary background-receipt
        // delivery injects the finished command directly into that Turn and
        // ACKs it atomically — no separate redundant wake Turn needed.
        let human_req = human_first_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("queued human Turn ran after dispatch");
        assert!(
            human_req["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"].as_str().is_some_and(|c| c.contains(CAPTURED))),
            "queued human Turn must receive pending background receipt at Round 1: {human_req}"
        );
        wait_until("human Turn settled with delivered receipt", || {
            let scope = json!({"user_id":OWNER_ID,"conv_id":conversation,"derive_messages":true});
            let state = client
                .query("conversation.get", scope.as_object(), None, None)
                .ok()?;
            state
                .to_string()
                .contains("Newer request completed.")
                .then_some(())
        });
        wait_until("human Turn ACK removed the delivered receipt", || {
            (list(&client)["items"] == json!([])).then_some(())
        });
        wait_until("committed ACK retired the local journal", || {
            (!record_dir.exists()).then_some(())
        });
        assert!(
            wake_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "already-delivered receipt must not fire a redundant proactive wake Turn"
        );
        child.terminate_and_expect_clean_exit();
        // Recreate just the witnessed local journal to model a crash between
        // durable Turn admission and journal cleanup. The real receipt stays in storage.
        fs::create_dir(&record_dir).unwrap();
        fs::write(record_dir.join("record.json"), source_bytes).unwrap();
        fs::write(record_dir.join("wake_ready.json"), b"true").unwrap();
        child = ResidentChild::spawn(
            &storage,
            &data,
            &control,
            &provider.base_url(),
            "explicit-background-replay",
            root.join("replay.stderr"),
        );
        wait_until("replayed admittance retires the local journal", || {
            (!record_dir.exists()).then_some(())
        });
        assert!(wake_rx.recv_timeout(Duration::from_millis(300)).is_err());
        assert_eq!(
            fs::read_to_string(data.join("background-started")).unwrap(),
            "launched\n"
        );
        // The model-consumed receipt was ACKed above, so the queue no longer
        // offers a cold poll handle; its captured result must not leak back.
        let polled = poll_from(conversation, "Check", "poll-cold-completion");
        assert!(
            polled.contains("unavailable in this conversation"),
            "{polled}"
        );
        assert!(
            !polled.contains(CAPTURED) && !polled.contains("outside-preview"),
            "{polled}"
        );
        let other = "conv-background-unrelated";
        let denied = poll_from(other, "Poll", "poll-foreign-conversation");
        assert!(
            denied.contains("unavailable in this conversation"),
            "{denied}"
        );
        assert!(
            !denied.contains("captured-stdout") && !denied.contains("captured-stderr"),
            "{denied}"
        );
        let scope = json!({"user_id":OWNER_ID,"conv_id":other,"mode":"background_page"});
        let unrelated = client
            .query("queue.list", scope.as_object(), None, None)
            .unwrap();
        assert_eq!(unrelated["items"], json!([]));
    }
    if !handoff_enabled && !recovery_path {
        let resumed = wake_rx
            .recv_timeout(WATCHDOG)
            .expect("background completion woke the origin conversation");
        assert_wake_output(&resumed);
        wake_release_tx
            .send(())
            .expect("release background completion wake provider");
        wait_until("background completion wake ACK removed its receipt", || {
            let scope = json!({"user_id":OWNER_ID,"conv_id":conversation,"derive_messages":true});
            let state = client
                .query("conversation.get", scope.as_object(), None, None)
                .ok()?;
            (state.to_string().contains("Background result reviewed.")
                && list(&client)["items"] == json!([]))
            .then_some(())
        });
    }
    if sqlite {
        let foreign =
            json!({"user_id":OWNER_ID + 1,"conv_id":conversation,"mode":"background_page"});
        assert_eq!(
            client
                .query("queue.list", foreign.as_object(), None, None)
                .unwrap_err()
                .code,
            "database_forbidden",
        );
        let mismatched = json!({
            "user_id":OWNER_ID,"conv_id":conversation,"kind":"background_receipt",
            "queue_id":format!("background:{command_id}"),
            "message":{"_backgroundCommand":"bg_000000000000","_backgroundCommandCompletion":completion},
            "config":{},
        });
        assert_eq!(
            client
                .command(
                    "queue.enqueue",
                    mismatched.as_object(),
                    mismatched["queue_id"].as_str(),
                    None
                )
                .unwrap_err()
                .code,
            "database_forbidden",
        );
    }

    child.terminate_and_expect_clean_exit();
    drop(client);
    if let Some(db) = db {
        let db = IsolatedTofuDb::open_or_init(db.shutdown());
        assert_eq!(list(&db.client())["items"], json!([]));
    } else {
        drop(sidecar);
        let reopened = SqlSidecar::start(&root, &storage);
        assert_eq!(list(&reopened.client(&storage))["items"], json!([]));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn split_resident_delivers_multiple_background_commands_mid_turn_and_via_poll() {
    let root = unique_test_dir("midturn-bg-multi");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let storage = root.join("storage.json");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    db.write_storage_config(&storage);
    let client = db.client();
    let control = root.join("control.json");

    let gate_a = data.join("gate-a");
    let gate_b = data.join("gate-b");
    let gate_a_str = gate_a.display().to_string();
    let gate_b_str = gate_b.display().to_string();
    let (round_tx, round_rx) = mpsc::channel::<(usize, Value)>();
    let (gate_b_tx, gate_b_rx) = mpsc::channel::<()>();
    let gate_b_rx = Arc::new(Mutex::new(gate_b_rx));
    let bg_ids = Arc::new(Mutex::new((String::new(), String::new())));
    let bg_ids_provider = Arc::clone(&bg_ids);
    let call_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter_provider = Arc::clone(&call_counter);
    let data_provider = data.clone();

    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let step = counter_provider.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = round_tx.send((step, request.clone()));
        let messages = request["messages"].as_array().unwrap();
        let payload = match step {
            // Round 1: launch two background commands (`bg_a` and `bg_b`) in one turn.
            0 => {
                let cmd_a = format!(
                    "until test -f '{gate_a_str}'; do sleep .02; done; printf 'ALPHA_DONE_OK'"
                );
                let cmd_b = format!(
                    "until test -f '{gate_b_str}'; do sleep .02; done; printf 'BETA_DONE_OK'"
                );
                sse_tool_call(
                    "launch-a",
                    "run_command",
                    &json!({"command": cmd_a, "background": true}).to_string(),
                ) + &sse_tool_call(
                    "launch-b",
                    "run_command",
                    &json!({"command": cmd_b, "background": true}).to_string(),
                ) + &sse_finish("tool_calls")
            }
            // Round 2: record both bg ids, release gate_a and wait inside a quick command
            // until bg_a finishes and publishes its receipt while this Turn stays active!
            1 => {
                let mut id_a = String::new();
                let mut id_b = String::new();
                for msg in messages.iter().filter(|m| m["role"] == "tool") {
                    let content = msg["content"].as_str().unwrap_or("");
                    if let Some(bg_id) = content
                        .strip_prefix("[backgrounded: command_id=")
                        .and_then(|s| s.split_whitespace().next())
                    {
                        if msg["tool_call_id"] == "launch-a" {
                            id_a = bg_id.to_owned();
                        } else if msg["tool_call_id"] == "launch-b" {
                            id_b = bg_id.to_owned();
                        }
                    }
                }
                assert!(id_a.starts_with("bg_") && id_b.starts_with("bg_"));
                *bg_ids_provider.lock().unwrap() = (id_a.clone(), id_b.clone());
                let wake_ready_a = data_provider
                    .join("background_commands")
                    .join(&id_a)
                    .join("wake_ready.json");
                let wait_cmd = format!(
                    ": > '{gate_a_str}'; until test -f '{}'; do sleep .02; done; echo A_PUBLISHED",
                    wake_ready_a.display()
                );
                sse_tool_call(
                    "wait-a-publish",
                    "run_command",
                    &json!({"command": wait_cmd}).to_string(),
                ) + &sse_finish("tool_calls")
            }
            // Round 3: `bg_a` MUST have been injected mid-turn right here!
            // Now invoke `poll(id=bg_b, wait_s=30)` while the test verifies bg_a's ACK
            // committed IMMEDIATELY before poll even completes, then releases gate_b.
            2 => {
                let (_, id_b) = bg_ids_provider.lock().unwrap().clone();
                let _ = gate_b_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(15));
                sse_tool_call(
                    "poll-b",
                    "poll",
                    &json!({"id": id_b, "wait_s": 30}).to_string(),
                ) + &sse_finish("tool_calls")
            }
            // Round 4: `poll` delivered `bg_b`; finish the Turn.
            3 => sse_text("Both bg_a and bg_b handled cleanly.") + &sse_finish("stop"),
            _ => {
                panic!("unexpected extra round/wake step={step} messages={messages:?}");
            }
        };
        send_sse_response(&mut socket, payload);
    });

    let child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        &provider.base_url(),
        "midturn-bg-multi",
        root.join("engine.stderr"),
    );
    let endpoint = ControlEndpoint::from_file(&control).unwrap();
    let conversation = "conv-midturn-bg-multi";
    let (turn, _, _) = enqueue_turn(
        &client,
        conversation,
        "Run two background commands and handle both in this turn.",
        json!({"model":"gpt-4.1","protocol":"openai","apiKey":"test-key"}),
        "midturn-bg-multi",
    );
    CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();

    let list_bg = |client: &StorageV2Client| {
        let scope = json!({"user_id":OWNER_ID,"conv_id":conversation,"mode":"background_page"});
        client
            .query("queue.list", scope.as_object(), None, None)
            .unwrap()["items"]
            .clone()
    };

    // Wait for Round 3 request to arrive at provider: must already contain ALPHA_DONE_OK!
    let mut r3_req = Value::Null;
    for _ in 0..3 {
        let (step, req) = round_rx.recv_timeout(WATCHDOG).expect("provider round");
        if step == 2 {
            r3_req = req;
        }
    }
    let (id_a, id_b) = bg_ids.lock().unwrap().clone();
    assert!(
        r3_req["messages"].as_array().unwrap().iter().any(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("ALPHA_DONE_OK"))
        }),
        "Round 3 must receive bg_a mid-turn without waiting for Turn end: {r3_req}"
    );
    // Let Round 3 return `poll(bg_b)` so Round 3's `background_command_inject`
    // + `background_command_ack` commits IMMEDIATELY while `poll(bg_b)` is still waiting!
    gate_b_tx.send(()).unwrap();
    let rec_a = data.join("background_commands").join(&id_a);
    let rec_b = data.join("background_commands").join(&id_b);
    wait_until(
        "bg_a ACKed and journal removed immediately while Turn is still running",
        || (list_bg(&client) == json!([]) && !rec_a.exists()).then_some(()),
    );
    // Now release bg_b so `poll(id=bg_b, wait_s=30)` finishes and delivers BETA_DONE_OK.
    fs::write(&gate_b, []).unwrap();
    let (step4, r4_req) = round_rx.recv_timeout(WATCHDOG).expect("Round 4 request");
    assert_eq!(step4, 3);
    // Round 4 must carry BETA_DONE_OK in the `poll` tool result and MUST NOT
    // duplicate-inject BETA_DONE_OK as a user message!
    let r4_msgs = r4_req["messages"].as_array().unwrap();
    assert!(
        r4_msgs.iter().any(|m| {
            m["role"] == "tool"
                && m["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("BETA_DONE_OK"))
        }),
        "Round 4 must carry poll tool result for bg_b: {r4_msgs:?}"
    );
    assert!(
        !r4_msgs.iter().any(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("BETA_DONE_OK"))
        }),
        "poll-delivered bg_b must NOT be duplicate-injected as a User message: {r4_msgs:?}"
    );

    let settled = wait_until("multi-bg Turn settled", || {
        let doc = read_turn_record(&client, OWNER_ID, conversation, &turn).ok()?;
        (doc["status"] == "completed").then_some(doc)
    });
    assert_eq!(
        settled["projection"]["content"],
        "Both bg_a and bg_b handled cleanly."
    );
    let injects = settled["projection"]["_bgCommandInjects"]
        .as_array()
        .expect("Turn projection must carry both _bgCommandInjects blocks");
    assert_eq!(injects.len(), 2, "{injects:?}");
    assert_eq!(injects[0]["round"], 3);
    assert_eq!(injects[0]["previews"][0]["commandId"], id_a);
    assert_eq!(injects[1]["round"], 4);
    assert_eq!(injects[1]["previews"][0]["commandId"], id_b);
    assert_eq!(list_bg(&client), json!([]));
    wait_until("bg_b local journal removed after poll ACK", || {
        (!rec_b.exists()).then_some(())
    });
    // Confirm ZERO spurious follow-up wake Turns fire after Turn settles.
    CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();
    assert!(
        round_rx.recv_timeout(Duration::from_millis(400)).is_err(),
        "no redundant follow-up wake Turn may fire after mid-turn + poll ACKs"
    );

    child.terminate_and_expect_clean_exit();
    drop(client);
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn split_resident_stdin_reaches_the_command_and_model() {
    let root = unique_test_dir("split-stdin");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let control = root.join("control.json");
    let (resumed_tx, resumed_rx) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let tool_result = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool");
        let payload = if let Some(result) = tool_result {
            let _ = resumed_tx.send(result["content"].clone());
            sse_text("Input delivered.") + &sse_finish("stop")
        } else {
            let args = json!({
                "command":"printf 'First: '; IFS= read -r line; printf '[%s]\n' \"$line\"; printf 'Second: '; if ! IFS= read -r rest; then printf 'EOF\n'; fi",
                "timeout_secs": 10,
            });
            sse_tool_call("read-remote", "run_command", &args.to_string())
                + &sse_finish("tool_calls")
        };
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(&mut socket, &(payload + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        &provider.base_url(),
        "split-stdin",
        root.join("engine.stderr"),
    );
    let endpoint = ControlEndpoint::from_file(&control).unwrap();
    let conversation = "conv-stdin";
    let (turn, _, _) = enqueue_turn(
        &client,
        conversation,
        "Run the interactive command.",
        json!({"model":"gpt-4.1","protocol":"openai","apiKey":"test-key"}),
        "split-stdin",
    );
    CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None).unwrap();

    let prompt_after = |previous: &str| {
        wait_until("split stdin Turn projection", || {
            let doc = read_turn_record(&client, OWNER_ID, conversation, &turn).ok()?;
            doc["projection"]["toolRounds"]
                .as_array()?
                .iter()
                .filter(|round| round["status"] == "awaiting_stdin")
                .filter_map(|round| round["stdinId"].as_str())
                .find(|id| *id != previous)
                .map(str::to_owned)
        })
    };
    let first = prompt_after("");
    let send = |owner, id: &str, input: Value| {
        CommandControlClient::call(
            &endpoint,
            "stdin_response",
            id,
            owner,
            json!({"input": input}),
            None,
        )
        .unwrap()
    };
    assert_eq!(send(OWNER_ID + 1, &first, json!("foreign")), Value::Null);
    assert_eq!(send(OWNER_ID, &first, json!("  本机  "))["resolved"], true);
    assert_eq!(send(OWNER_ID, &first, json!("late")), Value::Null);
    let second = prompt_after(&first);
    assert_eq!(send(OWNER_ID, &second, Value::Null)["resolved"], true);
    let output = resumed_rx.recv_timeout(WATCHDOG).unwrap();
    let text = output.as_str().unwrap();
    assert!(text.contains("[  本机  ]"), "{text:?}");
    assert!(text.contains("EOF"), "{text:?}");
    let settled = wait_until("split stdin Turn completion", || {
        let doc = read_turn_record(&client, OWNER_ID, conversation, &turn).ok()?;
        (doc["status"] == "completed").then_some(doc)
    });
    assert_eq!(settled["projection"]["content"], "Input delivered.");
    assert!(settled["projection"]["toolRounds"]
        .as_array()
        .unwrap()
        .iter()
        .all(|round| round["status"] != "awaiting_stdin"));
    child.terminate_and_expect_clean_exit();
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

fn timer_tool_provider(
    name: &'static str,
    call: impl Fn() -> Option<(String, Value)> + Send + Sync + 'static,
) -> (MockHttpServer, mpsc::Receiver<Result<usize, String>>) {
    let (reported, advertised) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        let body = read_http_post_json(&mut socket);
        let messages = body["messages"].as_array().unwrap();
        let result = current_tool_result(messages);
        // The disabled and invalid cases deliberately provoke a refusal. Acknowledge
        // it explicitly so the model never treats a failure nudge as a new request.
        let finish =
            || sse_text("Timer result reviewed.\n\n[END_TURN: done]") + &sse_finish("stop");
        let Some((id, args)) = call() else {
            return send_sse_response(&mut socket, finish());
        };
        if trailing_unresolved_tool_failure(messages)
            || (result.is_some() && current_tool_name(messages) != Some("search_tools"))
        {
            return send_sse_response(&mut socket, finish());
        }

        let count = if let Some(result) = result {
            let search =
                serde_json::from_str::<Value>(result["content"].as_str().unwrap_or_default());
            match search
                .as_ref()
                .ok()
                .and_then(|page| page["items"].as_array())
            {
                Some(items) => Ok(items.iter().filter(|item| item["name"] == name).count()),
                None => Err(format!("invalid search_tools response: {result}")),
            }
        } else {
            let visible = |tool: &str| {
                body["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|spec| spec["function"]["name"] == tool)
                    .count()
            };
            if visible("search_tools") > 0 {
                if visible(name) != 0 {
                    reported
                        .send(Err(format!("{name} must be deferred behind search_tools")))
                        .unwrap();
                }
                let search = sse_tool_call(
                    &format!("discover-{id}"),
                    "search_tools",
                    &json!({"query":name}).to_string(),
                ) + &sse_finish("tool_calls");
                return send_sse_response(&mut socket, search);
            }
            Ok(visible(name))
        };
        // Even when hidden, attempt the call to exercise the execution gate.
        reported.send(count).unwrap();
        send_sse_response(
            &mut socket,
            sse_tool_call(&id, name, &args.to_string()) + &sse_finish("tool_calls"),
        );
    });
    (provider, advertised)
}

fn expect_timer_tool_turn(
    client: &StorageV2Client,
    conversation: &str,
    turn: &str,
    phase: &str,
    advertised: &mpsc::Receiver<Result<usize, String>>,
    enabled: bool,
) -> Value {
    let label = format!("timer {conversation}/{phase} Turn {turn}");
    let mut observed = None;
    let row = wait_until(&label, || {
        let row = read_turn_record(client, OWNER_ID, conversation, turn)
            .unwrap_or_else(|error| panic!("{label} read failed: {error:?}"));
        for count in advertised.try_iter() {
            let count = count.unwrap_or_else(|error| panic!("{label}: {error}"));
            assert!(
                observed.replace(count).is_none(),
                "{label} repeated a timer call: {}",
                row["projection"]["toolRounds"]
            );
        }
        match row["status"].as_str() {
            Some("pending" | "running") => None,
            Some("completed") => Some(row),
            _ => panic!(
                "{label} ended with {}: {}",
                row["status"], row["settlement"]
            ),
        }
    });
    assert_eq!(
        observed,
        Some(usize::from(enabled)),
        "{label} tool visibility"
    );
    row["projection"]["toolRounds"]
        .as_array()
        .and_then(|rounds| rounds.last())
        .unwrap_or_else(|| panic!("{label} missing timer tool result"))
        .clone()
}

#[test]
fn resident_advertises_timer_management_only_for_enabled_owner_turns() {
    let root = unique_test_dir("timer-manage-tool");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage_cfg = root.join("storage.json");
    db.write_storage_config(&storage_cfg);
    let data_root = root.join("data");
    fs::create_dir_all(&data_root).unwrap();

    let timer = json!({"timer_id":"managed-timer","user_id":OWNER_ID});
    let mut creation = timer.clone();
    creation["conv_id"] = json!("timer-manage");
    creation["check_instruction"] = json!("Inspect the fixture");
    creation["continuation_message"] = json!("Report timer readiness");
    creation["created_at"] = json!("2026-12-04T09:00:00Z");
    creation["updated_at"] = creation["created_at"].clone();
    client
        .command(
            "timer.create",
            creation.as_object(),
            Some("managed-timer"),
            None,
        )
        .unwrap();

    let (provider, advertised) = timer_tool_provider("timer_manage", || {
        Some((
            "timer-cancel".into(),
            json!({"action":"cancel","timer_id":"managed-timer"}),
        ))
    });
    let child = ResidentChild::spawn(
        &storage_cfg,
        &data_root,
        &root.join("control.json"),
        &provider.base_url(),
        "worker-timer-management",
        root.join("engine.stderr"),
    );

    for (suffix, enabled, expected) in [
        ("disabled", false, "active"),
        ("enabled", true, "cancelled"),
    ] {
        let mut config = json!({"model":"gpt-4.1", "schedulerEnabled":enabled});
        if !enabled {
            config["tools"] = json!([tofu_contracts::timer_management::specification()]);
        }
        let (turn, _, _) = enqueue_turn(
            &client,
            "timer-manage",
            "Check the timer management tool.",
            config,
            suffix,
        );
        let result =
            expect_timer_tool_turn(&client, "timer-manage", &turn, suffix, &advertised, enabled);
        assert_eq!(result["toolName"], "timer_manage", "{result}");
        assert_eq!(
            result["status"],
            if enabled { "done" } else { "rejected" },
            "{result}"
        );
        let row = client
            .query("timer.get", timer.as_object(), None, None)
            .unwrap();
        assert_eq!(row["status"], expected);
    }
    child.terminate_and_expect_clean_exit();
    drop(provider);
    let _ = db.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn timer_delivery_commits_one_worker_and_keeps_busy_timers_active() {
    let root = unique_test_dir("timer-delivery");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let conversation = "timer-delivery";
    let now = "2026-12-04T09:00:00";
    let command = |operation: &str, id: &str, payload: Value| {
        client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap()
    };
    command(
        "conversation.create",
        "timer-conversation",
        json!({
            "conv_id": conversation, "user_id": OWNER_ID, "title": "Timer delivery"
        }),
    );
    for id in ["start", "waiting"] {
        command(
            "timer.create",
            id,
            json!({
                "timer_id": id, "user_id": OWNER_ID, "conv_id": conversation,
                "check_instruction": "Check status", "continuation_message": format!("Run {id} timer"),
                "created_at": now, "updated_at": now
            }),
        );
    }
    let fire = |timer: &str, request: &str, plan: bool| {
        command(
            "timer.update",
            request,
            json!({
                "timer_id": timer, "user_id": OWNER_ID,
                "delivery": {"now": now, "config": {"model": "gpt-4.1", "planMode": plan}}
            }),
        )
    };
    let checked = |request: &str| {
        command(
            "timer.update",
            request,
            json!({
                "timer_id":"waiting","user_id":OWNER_ID,
                "delivery":{"now":now,"config":{"model":"gpt-4.1"},"only_if_ready":true}
            }),
        )
    };
    assert_eq!(checked("without-readiness")["outcome"], "not_ready");
    assert_eq!(fire("start", "plan-busy", true)["outcome"], "busy");
    let first = fire("start", "fire-first", false);
    assert_eq!(first["outcome"], "started");
    assert_eq!(fire("start", "fire-first", false), first);
    assert_eq!(fire("start", "duplicate", false)["outcome"], "inactive");
    let job = read_worker_job(&client, first["execution_task_id"].as_str().unwrap());
    assert_eq!(job["status"], "queued");
    assert_eq!(fire("waiting", "busy-lane", false)["outcome"], "busy");
    let timer = client
        .query(
            "timer.get",
            json!({
                "timer_id": "waiting", "user_id": OWNER_ID
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(timer["status"], "active");

    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let control = root.join("control.json");
    let (calls, inputs) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let _ = calls.send(request);
        send_sse_response(&mut socket, sse_text("Timer ran.") + &sse_finish("stop"));
    });
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        &provider.base_url(),
        "timer-delivery",
        root.join("engine.stderr"),
    );
    let turn_id = job["payload"]["turnId"].as_str().unwrap();
    wait_until("scheduled timer settlement", || {
        let turn = read_turn_record(&client, OWNER_ID, conversation, turn_id).ok()?;
        (turn["status"] == "completed").then_some(turn)
    });
    let request = inputs.recv_timeout(WATCHDOG).unwrap();
    assert!(request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|text| text.contains("Run start timer"))
        }));
    command(
        "timer.poll.commit",
        "waiting-ready",
        json!({
            "timer_id":"waiting","user_id":OWNER_ID,"poll_id":"waiting.p1",
            "poll_time":now,"decision":"ready","reason":"Saved readiness verdict"
        }),
    );
    let ready = checked("now-ready");
    assert_eq!(ready["outcome"], "started");
    assert_eq!(ready["reason"], "Saved readiness verdict");
    assert_eq!(checked("now-ready"), ready);
    assert_eq!(checked("already-delivered")["outcome"], "inactive");
    drop(child);
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn headless_task_checkpoint_and_replay_commit_or_roll_back_together() {
    let root = unique_test_dir("headless-journal");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let task = "headless-journal";
    let checkpoint =
        |status: &str, kind: &str, sequence: u64, version: u64, id: &str| {
            client.command("task_results.checkpoint", json!({
            "key": task, "user_id": OWNER_ID, "expected_version": version,
            "guard_contract":"tofu.task-results.checkpoint.guard/v1",
            "value": {"task_id": task, "user_id": OWNER_ID, "status": status, "content":"body"},
            "headless_event": {"taskId": task, "seq": sequence, "type": kind}
        }).as_object(), Some(id), None)
        };
    let replay = || {
        client
            .query(
                "task_results.replay_get",
                json!({
                    "key":task, "user_id":OWNER_ID, "include_terminal_payload":true
                })
                .as_object(),
                None,
                None,
            )
            .unwrap()
    };

    assert_eq!(
        checkpoint("running", "start", 1, 0, "headless-start").unwrap()["version"],
        1
    );
    assert_eq!(replay()["status"], "running");
    let events = read_all_task_events(&client, task).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"]["type"], "start");
    client
        .command(
            "event.append",
            json!({
                "task_id": task, "user_id": OWNER_ID, "sequence": 2,
                "event": {"taskId": task, "seq": 2, "type":"delta", "content":"body"}
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(checkpoint("done", "done", 2, 1, "headless-conflict").is_err());
    assert_eq!(replay()["status"], "running");
    let done = checkpoint("done", "done", 3, 1, "headless-done").unwrap();
    assert_eq!(done["version"], 2);
    assert_eq!(
        checkpoint("done", "done", 3, 1, "headless-done").unwrap(),
        done
    );
    assert_eq!(replay()["status"], "done");
    assert_eq!(read_all_task_events(&client, task).unwrap().len(), 3);
    let _ = db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn orchestration_role_admission_survives_reopen_and_replays_one_queued_job() {
    let root = unique_test_dir("durable-orchestration-role-admission");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let run_id = "durable-role-run";
    let task_id = "orchestration-role:durable-role-run";
    let begin = json!({
        "run_id":run_id,"user_id":OWNER_ID,"tenant_id":"","name":"Summarize","input":"Owner draft",
        "native_text_role":{
            "version":1,
            "definition":{"name":"Summarize","nodes":[
                {"id":"start","type":"control","kind":"start"},
                {"id":"role","type":"role","role":"general","params":{"tools":[],"model_override":"gpt-4.1"}},
                {"id":"stop","type":"control","kind":"stop"}],
                "edges":[{"from":"start","to":"role"},{"from":"role","to":"stop"}]},
            "node_id":"role","model":"gpt-4.1",
            "messages":[{"role":"system","content":"Role policy."},{"role":"user","content":"Summarize Owner draft."}],
            "events":[{"type":"execution_journal_start"},{"type":"execution_journal_ready"}],
        }
    });
    let accept = |storage: &StorageV2Client, input: &Value| {
        storage.command(
            "orchestration.run.create",
            input.as_object(),
            Some(run_id),
            None,
        )
    };
    // Drop the admitting session without starting a worker or sending a wake.
    accept(&client, &begin).unwrap();
    client.close();
    drop(client);
    let db = IsolatedTofuDb::open_or_init(db.shutdown());
    let client = db.client();
    client
        .command(
            "orchestration.run.create",
            json!({"user_id":OWNER_ID,"run_id":"legacy","definition":{"name":"Legacy"}})
                .as_object(),
            Some("legacy-run"),
            None,
        )
        .unwrap();
    let retired = client
        .command(
            "orchestration.run.retire_interrupted",
            json!({"user_id":OWNER_ID}).as_object(),
            Some("boot-role-retire"),
            None,
        )
        .unwrap();
    assert_eq!(retired["retired"], 1);
    assert_eq!(retired["candidates"][0]["run_id"], "legacy");
    let retired_all = client
        .command(
            "orchestration.run.retire_interrupted_all",
            json!({"user_id":OWNER_ID}).as_object(),
            Some("boot-role-retire-all"),
            None,
        )
        .unwrap();
    assert_eq!(retired_all["retired"], 0);
    let recovered = client
        .command(
            "task_results.recover_running",
            json!({"user_id":OWNER_ID}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(recovered["recovered"], json!([]));
    let receipt = accept(&client, &begin).unwrap();
    assert_eq!(
        receipt,
        json!({
            "created":true,"native_text_role":true,"runId":run_id,"taskId":task_id,"checkpointVersion":1,
        })
    );
    let mut changed = begin.clone();
    changed["input"] = json!("Different draft");
    assert!(accept(&client, &changed).is_err());

    let query = |operation, payload: Value| {
        client
            .query(operation, payload.as_object(), None, None)
            .unwrap()
    };
    let run = query(
        "orchestration.run.get",
        json!({"run_id":run_id,"user_id":OWNER_ID}),
    );
    assert_eq!(run["status"], "pending");
    assert_eq!(run["input"], "Owner draft");
    assert_eq!(run["definition"], begin["native_text_role"]["definition"]);
    let events = query(
        "orchestration.event.page",
        json!({"run_id":run_id,"user_id":OWNER_ID,"cursor":0}),
    );
    assert_eq!(
        events["events"],
        json!([
            {"seq":1,"type":"execution_journal_start"},{"seq":2,"type":"execution_journal_ready"}
        ])
    );
    let result = query(
        "record.get",
        json!({"namespace":"task_results","key":task_id,"user_id":OWNER_ID}),
    );
    assert_eq!(
        result["value"]["messages_snapshot"],
        begin["native_text_role"]["messages"]
    );
    assert_eq!(result["value"]["status"], "running");
    assert_eq!(
        result["value"]["metadata"]["orchestrationTextRole"]["runId"],
        run_id
    );
    let replay = query(
        "event.list",
        json!({"task_id":task_id,"after_sequence":0,"limit":2}),
    );
    assert_eq!(replay.as_array().unwrap().len(), 1);
    assert_eq!(replay[0]["event"]["type"], "start");

    let append = |storage: &StorageV2Client,
                  sequence: u64,
                  event_type: &str,
                  claim: Option<&Value>| {
        let mut body = json!({
            "task_id":task_id,"sequence":sequence,"event":{"type":event_type,"detail":"Fixture"},
        });
        if let Some(claim) = claim {
            body["worker_claim"] = claim.clone();
        }
        storage
            .command("event.append", body.as_object(), None, None)
            .unwrap()
    };
    assert_eq!(
        append(&client, 2, "phase", None)["rejected"],
        "worker_claim_stale"
    );
    let unclaimed_batch = client
        .command(
            "event.append_batch",
            json!({
                "events":[{"task_id":task_id,"sequence":2,"event":{"type":"phase"}}],
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        unclaimed_batch["results"][0]["rejected"],
        "worker_claim_stale"
    );
    let kind = &["orchestration-text-role"];
    assert_eq!(read_worker_job(&client, task_id)["status"], "queued");
    let claimed = claim_next_worker_job(
        &client,
        "role-worker",
        kind,
        now_unix_ms(),
        60_000,
        "claim-role",
    )
    .unwrap();
    assert_eq!(claimed["taskId"], task_id);
    assert_eq!(claimed["payload"]["runId"], run_id);
    assert_eq!(claimed["payload"]["checkpointVersion"], 1);
    assert_eq!(accept(&client, &begin).unwrap(), receipt);
    let next = claim_next_worker_job(
        &client,
        "other-worker",
        kind,
        now_unix_ms(),
        60_000,
        "claim-other",
    )
    .unwrap();
    assert!(next.is_null(), "{next}");
    let stale = json!({"worker_id":"role-worker","fencing_token":claimed["fencingToken"]});
    let enter = |client: &StorageV2Client, command: &str, claim: &Value| {
        client.command("orchestration.run.update_status", json!({
            "user_id":OWNER_ID,"run_id":run_id,"status":"running",
            "native_text_role_entry":{"task_id":task_id,"worker_claim":claim,"events":[
                {"type":"flow_start","name":"Summarize","nodes":3},
                {"type":"step_start","node_id":"role","role":"general","emits":"assistant","isolation":"fresh"},
            ]},
        }).as_object(), Some(command), None)
    };
    let entry = enter(&client, "role-enter", &stale).unwrap();
    assert_eq!(entry["entered"], true);
    assert_eq!(enter(&client, "role-enter", &stale).unwrap(), entry);
    assert_eq!(
        enter(&client, "role-reenter", &stale).unwrap()["entered"],
        false
    );
    assert!(client
        .command(
            "orchestration.run.update_status",
            json!({
                "user_id":OWNER_ID,"run_id":run_id,"status":"pending",
            })
            .as_object(),
            Some("cannot-rewind-running-role"),
            None
        )
        .is_err());
    client.close();
    drop(client);
    let db = IsolatedTofuDb::open_or_init(db.shutdown());
    let client = db.client();
    let taken_over = claim_next_worker_job(
        &client,
        "replacement-worker",
        kind,
        now_unix_ms(),
        60_000,
        "claim-replacement",
    )
    .unwrap();
    assert_eq!(taken_over["taskId"], task_id);
    assert!(taken_over["fencingToken"].as_u64() > stale["fencing_token"].as_u64());
    let active =
        json!({"worker_id":"replacement-worker","fencing_token":taken_over["fencingToken"]});
    assert!(enter(&client, "retired-role-enter", &stale).is_err());
    let resumed = enter(&client, "replacement-enter", &active).unwrap();
    assert_eq!(resumed["entered"], false);
    assert_eq!(resumed["status"], "running");
    let journal = client
        .query(
            "orchestration.event.page",
            json!({
                "user_id":OWNER_ID,"run_id":run_id,"cursor":0,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let events = journal["events"].as_array().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[2]["type"], "flow_start");
    assert_eq!(events[3]["type"], "step_start");
    assert_eq!(
        append(&client, 2, "phase", Some(&stale))["rejected"],
        "worker_claim_stale"
    );
    use tofu_core_rs::engine::ports::DurableStore;
    use tofu_core_rs::engine::storage_v2::HeadlessTaskStore;

    let store = HeadlessTaskStore::new(
        client.clone(),
        OWNER_ID,
        task_id,
        result["value"].clone(),
        1,
    )
    .unwrap()
    .with_worker_claim(
        WorkerClaim::from_job_document(&taken_over, "replacement-worker").unwrap(),
        2,
    )
    .unwrap();
    store
        .record_events(&[json!({"type":"phase","detail":"Fixture"})])
        .unwrap();
    assert_eq!(
        append(&client, 3, "done", Some(&active))["rejected"],
        "orchestration_role_checkpoint_required"
    );

    let raw_delta = json!({"type":"delta","taskId":task_id,"seq":3,"content":"Durable part"});
    let graph_delta = json!({
        "type":"step_delta","node_id":"role","kind":"content","chunk":"Durable part",
    });
    let frame = json!({"sequence":3,"event":raw_delta,"projected":[graph_delta]});
    let project = |proof: &Value, events: Value| {
        client.command("orchestration.event.project", json!({
            "user_id":OWNER_ID,"run_id":run_id,
            "native_text_role_progress":{"task_id":task_id,"worker_claim":proof,"events":events},
        }).as_object(), None, None)
    };
    let mut invalid = frame.clone();
    invalid["sequence"] = json!(4);
    invalid["event"]["seq"] = json!(4);
    invalid["projected"][0]["chunk"] = json!("A different chunk");
    let mut skipped = frame.clone();
    skipped["sequence"] = json!(5);
    skipped["event"]["seq"] = json!(5);
    assert!(project(&active, json!([skipped])).is_err());
    assert!(project(&stale, json!([frame])).is_err());
    assert!(project(&active, json!([frame, invalid])).is_err());
    let bounds = client
        .query(
            "event.bounds",
            json!({"task_id":task_id}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(bounds["next_cursor"], 3);
    assert_eq!(
        project(&active, json!([frame])).unwrap()["results"][0]["inserted"],
        true
    );
    assert_eq!(
        project(&active, json!([frame])).unwrap()["results"][0]["inserted"],
        false
    );

    let mut checkpoint = result["value"].clone();
    checkpoint["status"] = json!("done");
    checkpoint["content"] = json!("Settled role");
    checkpoint["completed_at"] = json!(now_unix_ms());
    let settle = |id, sequence, proof: &Value| {
        client.command("task_results.checkpoint", json!({
            "key":task_id,"user_id":OWNER_ID,"expected_version":1,
            "guard_contract":"tofu.task-results.checkpoint.guard/v1",
            "worker_claim":proof,"value":checkpoint,
            "headless_event":{"seq":sequence,"type":"done","taskId":task_id,"content":"Settled role"}
        }).as_object(), Some(id), None)
    };
    assert!(settle("stale-settlement", 3, &stale).is_err());
    // Sequence 2 already contains a phase event, so the result update and
    // failed terminal append must roll back together.
    assert!(settle("collision-settlement", 2, &active).is_err());
    let read_checkpoint = || {
        client.query("task_results.replay_get", json!({
        "key":task_id,"user_id":OWNER_ID,"include_terminal_payload":true,"include_metadata":true,
    }).as_object(), None, None).unwrap()
    };
    let rolled_back = read_checkpoint();
    assert_eq!(rolled_back["version"], 1);
    assert_eq!(rolled_back["status"], "running");
    let finish = |id, proof: &Value, version, output| {
        client.command(
            "orchestration.run.update_status",
            json!({
                "user_id":OWNER_ID,"run_id":run_id,"status":"done","final":output,
                "native_text_role_finish":{
                    "task_id":task_id,"worker_claim":proof,"checkpoint_version":version,
                    "events":[
                        {"type":"step_complete","node_id":"role","output":output},
                        {"type":"flow_complete","lifecycle_status":"done","ok":true},
                    ],
                },
            })
            .as_object(),
            Some(id),
            None,
        )
    };
    assert!(finish("unsettled-role-flow", &active, 1, "Not saved").is_err());
    let terminal = settle("terminal-settlement", 4, &active).unwrap();
    assert_eq!(terminal["version"], 2);
    assert_eq!(settle("terminal-settlement", 4, &active).unwrap(), terminal);
    assert!(settle("terminal-settlement", 5, &active).is_err());
    assert_eq!(read_checkpoint()["status"], "done");
    assert_eq!(read_checkpoint()["content"], "Settled role");
    let stop = client
        .command(
            "worker_job.request_cancel",
            json!({
                "task_id":task_id,"user_id":OWNER_ID,"reason":"too_late","now_ms":now_unix_ms(),
            })
            .as_object(),
            Some("stop-between-role-and-flow"),
            None,
        )
        .unwrap();
    assert_eq!(stop["accepted"], false);
    assert_eq!(stop["alreadyTerminal"], true);
    assert_eq!(stop["taskStatus"], "done");
    assert_eq!(stop["job"]["status"], "running");
    let retired = client
        .command(
            "orchestration.run.retire_interrupted",
            json!({"user_id":OWNER_ID}).as_object(),
            Some("boot-between-role-and-flow"),
            None,
        )
        .unwrap();
    assert_eq!(retired["retired"], 0);
    assert!(finish("retired-role-finish", &stale, 2, "Settled role").is_err());
    assert!(finish("wrong-terminal-version", &active, 1, "Settled role").is_err());
    assert!(finish("wrong-terminal-output", &active, 2, "Unverified output").is_err());
    let flow = finish("role-flow-finish", &active, 2, "Settled role").unwrap();
    assert_eq!(flow["settled"], true);
    assert_eq!(flow["changed"], true);
    assert_eq!(
        finish("role-flow-finish", &active, 2, "Settled role").unwrap(),
        flow
    );
    assert_eq!(
        finish("repeat-role-flow-finish", &active, 2, "Settled role").unwrap()["changed"],
        false
    );
    let run = client
        .query(
            "orchestration.run.get",
            json!({
                "user_id":OWNER_ID,"run_id":run_id,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(run["status"], "done");
    assert_eq!(run["final"], "Settled role");
    let graph = client
        .query(
            "orchestration.event.page",
            json!({
                "user_id":OWNER_ID,"run_id":run_id,"cursor":0,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let graph = graph["events"].as_array().unwrap();
    assert_eq!(graph.len(), 7);
    assert_eq!(graph[4]["type"], "step_delta");
    assert_eq!(graph[4]["chunk"], "Durable part");
    assert_eq!(graph[5]["type"], "step_complete");
    assert_eq!(graph[6]["type"], "flow_complete");
    let replay = client
        .query(
            "event.list",
            json!({
                "task_id":task_id,"after_sequence":0,"limit":5,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(replay.as_array().unwrap().len(), 4);
    assert_eq!(replay[2]["event"], raw_delta);
    assert_eq!(replay[3]["event"]["type"], "done");
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

fn seed_orchestration_role_model_route(
    client: &StorageV2Client,
    config: &Path,
    provider_url: &str,
) {
    fs::create_dir_all(config).unwrap();
    let fernet_key = URL_SAFE.encode([0x67u8; 32]).into_bytes();
    fs::write(config.join(".secret_encryption.key"), &fernet_key).unwrap();
    let secret_reference = "sec-orch-route";
    let envelope =
        json!({"format":"tofu.credential-secret/v1","api_key":"orchestration-loopback-test-key"})
            .to_string();
    let encrypted = seal_secret(
        &envelope,
        OWNER_ID,
        secret_reference,
        &fernet_key,
        [0x12; 16],
        1_700_000_000,
    )
    .unwrap();
    client.command("model_routing.secret.put", json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","secret_reference":secret_reference,"ciphertext":encrypted,"updated_at":10.0,
    }).as_object(), Some("test-orch-route-key"), None).unwrap();
    client
        .command(
            "model_routing.commit",
            json!({
                "owner_user_id":OWNER_ID,"tenant_id":"","expected_revision":0,
                "document":fixture_model_routing(provider_url, secret_reference),"updated_at":11.0,
            })
            .as_object(),
            Some("test-orch-route"),
            None,
        )
        .unwrap();
}

#[test]
fn orchestration_role_resident_uses_owner_model_and_recovers_without_reissuing() {
    let root = unique_test_dir("durable-orchestration-role-worker");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let control = root.join("control.json");

    let (calls, observed) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let interrupted = request["messages"][1]["content"]
            .as_str()
            .unwrap()
            .ends_with("Interrupted draft");
        let _ = calls.send(request);
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        if interrupted {
            let _ = released.lock().unwrap().recv_timeout(WATCHDOG);
            return;
        }
        sse_chunk(&mut socket, &sse_text("Durable summary.")).unwrap();
        sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n").unwrap();
        sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    seed_orchestration_role_model_route(&client, &data, &provider.base_url());
    let definition = json!({
        "name":"Summarize a draft",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"summarize","type":"role","role":"general",
             "params":{"objective":"Summarize the draft","model_override":"gpt-4.1","tools":[]}},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"summarize"},{"from":"summarize","to":"stop"}]
    });
    let admit = |client: &StorageV2Client, id: &str, input: &str| {
        let plan =
            tofu_orchestration::engine_runtime::plan_text_role_flow(&definition, input).unwrap();
        let messages = plan.messages();
        let sut = json!({
            "run_id":id,"user_id":OWNER_ID,"tenant_id":"","name":"Summarize","input":input,
            "native_text_role":{
                "version":1,"definition":plan.definition,"node_id":plan.node["id"],
                "model":plan.model_route["resolved_model"],"messages":messages,
                "events":[{"type":"execution_journal_start"},{"type":"execution_journal_ready"}],
            },
        });
        assert_eq!(
            client
                .command("orchestration.run.create", sut.as_object(), Some(id), None)
                .unwrap()["created"],
            true
        );
    };
    let cancel = |client: &StorageV2Client, id: &str| {
        client.command("worker_job.request_cancel",json!({
            "task_id":format!("orchestration-role:{id}"),"user_id":OWNER_ID,"reason":"test_stop","now_ms":now_unix_ms(),
        }).as_object(),Some(&format!("stop:{id}")),None).unwrap()
    };
    let read_run = |client: &StorageV2Client, id: &str| {
        client
            .query(
                "orchestration.run.get",
                json!({
                    "run_id":id,"user_id":OWNER_ID,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap()
    };
    let done = "finished-role";
    let stopped = "queued-abort";
    let interrupted = "interrupted-role";
    admit(&client, done, "Owner draft");
    admit(&client, stopped, "Cancelled draft");
    assert_eq!(cancel(&client, stopped)["job"]["status"], "queued");
    client.close();
    drop(client);
    let db = IsolatedTofuDb::open_or_init(db.shutdown());
    db.write_storage_config(&storage);
    let client = db.client();
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        "",
        "orchestration-first",
        root.join("engine.stderr"),
    );

    let wire = observed.recv_timeout(WATCHDOG).unwrap();
    assert_eq!(wire["model"], "gpt-4.1-wire-routed");
    assert!(wire["tools"].is_null() || wire["tools"] == json!([]));
    assert_eq!(
        wire["messages"][1]["content"],
        "Summarize the draft\n\n## Context\nOwner draft"
    );
    let wait_job = |client: &StorageV2Client, id: &str, status: &str| {
        wait_until(&format!("role {id} -> {status}"), || {
            let job = read_worker_job(client, &format!("orchestration-role:{id}"));
            (job["status"] == status).then_some(job)
        })
    };
    wait_job(&client, done, "succeeded");
    assert_eq!(read_run(&client, done)["status"], "done");
    assert!(read_run(&client, done)["final"]
        .as_str()
        .unwrap()
        .contains("Durable summary."));
    assert_eq!(cancel(&client, done)["alreadyTerminal"], true);
    let events = client
        .query(
            "orchestration.event.page",
            json!({
                "run_id":done,"user_id":OWNER_ID,"cursor":0,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let graph = events["events"].as_array().unwrap();
    let step = graph
        .iter()
        .find(|event| event["type"] == "step_complete")
        .unwrap();
    assert_eq!(step["outputProjection"]["usage"]["total_tokens"], 16);
    assert_eq!(graph.last().unwrap()["type"], "flow_complete");
    wait_job(&client, stopped, "cancelled");
    assert_eq!(read_run(&client, stopped)["status"], "aborted");
    assert!(observed.try_recv().is_err());

    admit(&client, interrupted, "Interrupted draft");
    let crash_wire = observed.recv_timeout(WATCHDOG).unwrap();
    assert!(crash_wire["messages"][1]["content"]
        .as_str()
        .unwrap()
        .ends_with("Interrupted draft"));
    assert_eq!(read_run(&client, interrupted)["status"], "running");
    child.sigkill_and_reap();
    release.send(()).unwrap();
    client.close();
    drop(client);
    let db = IsolatedTofuDb::open_or_init(db.shutdown());
    db.write_storage_config(&storage);
    let client = db.client();
    let replacement = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        "",
        "orchestration-replacement",
        root.join("replacement.stderr"),
    );
    wait_job(&client, interrupted, "failed");
    assert_eq!(read_run(&client, interrupted)["status"], "error");
    assert_eq!(
        read_run(&client, interrupted)["error"],
        "The worker stopped after entering the model invocation."
    );
    replacement.terminate_and_expect_clean_exit();
    assert!(observed.try_recv().is_err());
    drop(provider);
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_browser_references_reach_the_model_from_owner_storage() {
    let root = unique_test_dir("browser-conversation-references");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let token = "tofu_live_reference_reader";
    let chat_only = "tofu_live_reference_chat_only";
    for (id, key, scopes) in [
        ("reference-owner", token, json!(["chat", "conversations"])),
        ("reference-chat-only", chat_only, json!(["chat"])),
    ] {
        client
            .command(
                "credential.create",
                json!({
                    "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":id,"name":id,
                    "prefix":"tofu_live_","scopes":scopes,"rate_limit_rpm":0,"rate_limit_tpd":0,
                    "created_at":now_unix_ms() as f64 / 1000.0,
                    "secret_hash":format!("{:x}", sha2::Sha256::digest(key)),
                })
                .as_object(),
                Some(id),
                None,
            )
            .unwrap();
    }
    let command = |operation, id, body: Value| {
        client
            .command(operation, body.as_object(), Some(id), None)
            .unwrap()
    };
    command(
        "conversation.create",
        "reference-source",
        json!({
            "conv_id":"reference-source","user_id":OWNER_ID,"title":"Owned source",
        }),
    );
    command(
        "turn.append_settled",
        "reference-content",
        json!({
            "conversation_id":"reference-source","user_id":OWNER_ID,"command_id":"reference-content",
            "turn_id":"reference-content","actor":"human","kind":"input","projection":{"content":"Stored source bytes"},
        }),
    );
    let (sent, requests) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        sent.send(read_http_post_json(&mut socket)).unwrap();
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        let events = sse_text("Read the reference.") + &sse_finish("stop") + "data: [DONE]\n\n";
        sse_chunk(&mut socket, &events).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    seed_orchestration_role_model_route(&client, &data, &provider.base_url());
    let api = ComposedHttp::start(&root, &storage);
    let path = "/api/v4/conversations/browser-reference-target/turns";
    let body = json!({
        "commandId":"reference-send","message":{"text":"","convRefs":[{
            "id":"reference-source","title":"Forged title","text":"Forged transcript",
        }]},
        "config":{"model":"gpt-4.1"},"conversation":{"allowCreate":true},
    });
    api.request("POST", path, chat_only, Some(body.clone()), 403);
    let mut missing = body.clone();
    missing["message"]["convRefs"][0]["id"] = json!("not-owned-or-absent");
    api.request("POST", path, token, Some(missing), 404);
    let accepted = api.request("POST", path, token, Some(body), 200)["data"].clone();
    let original = &accepted["submittedTurn"];
    assert_eq!(original["projection"]["content"], "");
    assert_eq!(
        original["projection"]["convRefs"],
        json!([{"id":"reference-source","title":"Owned source"}])
    );
    assert!(original["projection"].get("convRefTexts").is_none());
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &root.join("control.json"),
        "",
        "browser-references",
        root.join("engine.stderr"),
    );
    let request = requests.recv_timeout(WATCHDOG).unwrap().to_string();
    for expected in [
        "[REFERENCED_CONVERSATION",
        "Owned source",
        "Stored source bytes",
    ] {
        assert!(request.contains(expected), "{request}");
    }
    assert!(!request.contains("Forged"), "{request}");
    let turn_id = accepted["turn"]["turnId"].as_str().unwrap();
    let completed = wait_until("referenced Turn completion", || {
        let turn = read_turn_record(&client, OWNER_ID, "browser-reference-target", turn_id).ok()?;
        (turn["status"] == "completed").then_some(turn)
    });
    let input_id = original["turnId"].as_str().unwrap();
    let latest_input =
        read_turn_record(&client, OWNER_ID, "browser-reference-target", input_id).unwrap();
    let updated = api.request(
        "POST",
        &format!("{path}/{turn_id}/attempts"),
        token,
        Some(json!({
            "commandId":"reference-remove","operation":"regenerate",
            "expectedProjectionRevision":completed["projectionRevision"],
            "expectedInputProjectionRevision":latest_input["projectionRevision"],
            "config":{"model":"gpt-4.1"},
            "inputUpdate":{"content":"Use only the new prompt", "convRefs":[]},
        })),
        200,
    );
    assert_eq!(
        updated["data"]["submittedTurn"]["projection"]["convRefs"],
        json!([])
    );
    let corrected = requests.recv_timeout(WATCHDOG).unwrap().to_string();
    assert!(corrected.contains("Use only the new prompt"));
    assert!(!corrected.contains("Stored source bytes"), "{corrected}");
    let task = updated["data"]["attempt"]["taskId"].as_str().unwrap();
    wait_until("regenerated reference Turn completion", || {
        (read_worker_job(&client, task)["status"] == "succeeded").then_some(())
    });
    assert!(requests.try_recv().is_err());
    child.terminate_and_expect_clean_exit();
    drop(api);
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_browser_reply_quotes_reach_the_resident_model_and_regenerate() {
    let root = unique_test_dir("browser-reply-quotes");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let token = "tofu_live_browser_quote_owner";
    client
        .command(
            "credential.create",
            json!({
                "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"quote-owner",
                "name":"Quote owner","prefix":"tofu_live_","scopes":["chat","conversations"],
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
                "secret_hash":format!("{:x}",sha2::Sha256::digest(token)),
            })
            .as_object(),
            Some("quote-owner"),
            None,
        )
        .unwrap();
    let (sent, requests) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        sent.send(read_http_post_json(&mut socket)).unwrap();
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        let events = sse_text("Quote received.") + &sse_finish("stop") + "data: [DONE]\n\n";
        sse_chunk(&mut socket, &events).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    seed_orchestration_role_model_route(&client, &data, &provider.base_url());
    let api = ComposedHttp::start(&root, &storage);
    let path = "/api/v4/conversations/browser-quotes/turns";
    let mut body = json!({
        "commandId":"quote-send","message":{"text":"Discuss these excerpts","replyQuotes":["First","Second"]},
        "config":{"model":"gpt-4.1"},"conversation":{"allowCreate":true}
    });
    let mut malformed = body.clone();
    malformed["message"]["replyQuotes"] = json!(["valid", {"text":"invalid"}]);
    assert_eq!(
        api.request("POST", path, token, Some(malformed), 400)["status"],
        400
    );
    let accepted = api.request("POST", path, token, Some(body.clone()), 200)["data"].clone();
    let original = &accepted["submittedTurn"];
    assert_eq!(original["projection"]["content"], "Discuss these excerpts");
    assert_eq!(
        original["projection"]["replyQuotes"],
        json!(["First", "Second"])
    );
    let duplicate = api.request("POST", path, token, Some(body.clone()), 200);
    assert_eq!(
        duplicate["data"]["attempt"]["taskId"],
        accepted["attempt"]["taskId"]
    );
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &root.join("control.json"),
        "",
        "reply-quotes",
        root.join("engine.stderr"),
    );
    let turn_id = accepted["turn"]["turnId"].as_str().unwrap();
    let input_id = original["turnId"].as_str().unwrap();
    let check_prompt = |text: &str| {
        let request = requests.recv_timeout(WATCHDOG).unwrap();
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|content| content == text || content.ends_with(text))
                }),
            "{request}"
        );
    };
    check_prompt("[引用1]\nFirst\n[/引用1]\n\n[引用2]\nSecond\n[/引用2]\n\nDiscuss these excerpts");
    let completed = wait_until("quoted send completion", || {
        let turn = read_turn_record(&client, OWNER_ID, "browser-quotes", turn_id).ok()?;
        (turn["status"] == "completed").then_some(turn)
    });
    let latest_input = read_turn_record(&client, OWNER_ID, "browser-quotes", input_id).unwrap();
    body = json!({
        "commandId":"quote-regenerate","operation":"regenerate",
        "expectedProjectionRevision":completed["projectionRevision"],
        "expectedInputProjectionRevision":latest_input["projectionRevision"],
        "config":{"model":"gpt-4.1"},
        "inputUpdate":{"content":"Discuss the corrected excerpt","replyQuotes":["Corrected"]},
    });
    let response = api.request(
        "POST",
        &format!("{path}/{turn_id}/attempts"),
        token,
        Some(body),
        200,
    );
    let corrected = &response["data"];
    assert_eq!(
        corrected["submittedTurn"]["projection"]["replyQuotes"],
        json!(["Corrected"])
    );
    check_prompt("[引用]\nCorrected\n[/引用]\n\nDiscuss the corrected excerpt");
    let task = corrected["attempt"]["taskId"].as_str().unwrap();
    wait_until("quoted regenerate completion", || {
        (read_worker_job(&client, task)["status"] == "succeeded").then_some(())
    });
    assert!(requests.try_recv().is_err());
    child.terminate_and_expect_clean_exit();
    drop(api);
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn resident_regenerates_an_owned_reply_from_its_original_input_without_a_checkpoint() {
    let root = unique_test_dir("owned-regenerate");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let control = root.join("control.json");
    let conversation = "native-regenerate-conversation";
    let command = |operation, id, body: Value| {
        client
            .command(operation, body.as_object(), Some(id), None)
            .unwrap()
    };
    command(
        "conversation.create",
        "conversation",
        json!({
            "conv_id":conversation,"user_id":OWNER_ID,"title":"Regenerate",
        }),
    );
    let original = command(
        "turn.append_settled",
        "input",
        json!({
            "conversation_id":conversation,"user_id":OWNER_ID,"command_id":"input","turn_id":"input",
            "actor":"human","kind":"input","projection":{"content":"Original user prompt"},
        }),
    );
    let previous = command(
        "turn.append_settled",
        "previous",
        json!({
            "conversation_id":conversation,"user_id":OWNER_ID,"command_id":"previous","turn_id":"reply",
            "actor":"assistant","kind":"reply","projection":{"content":"Discarded answer"},
        }),
    );
    let principal = json!({"kind":"user","subject_id":"account:browser",
        "owner_user_id":OWNER_ID,"tenant_id":TENANT_ID.to_string(),"scopes":[]});
    let result = command(
        "turn.attempt.create",
        "regenerate",
        json!({
            "conversation_id":conversation,"user_id":OWNER_ID,"command_id":"regenerate","turn_id":"reply",
            "operation":"regenerate","dispatch_mode":"conversation_executor",
            "expected_conversation_revision":previous["conversationRevision"],
            "expected_projection_revision":previous["turn"]["projectionRevision"],
            "target_actor":"assistant","target_kind":"reply","dispatch_principal":principal,
            "config":{"model":"gpt-4.1","protocol":"openai","apiKey":"test-key",
                "_dispatchRequestStartedAtMs":now_unix_ms(),
                "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}},
        }),
    );
    let task = result["attempt"]["taskId"].as_str().unwrap();
    assert_eq!(read_worker_job(&client, task)["status"], "queued");
    let (calls, requests) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        calls.send(read_http_post_json(&mut socket)).unwrap();
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        let events =
            sse_text("Fresh regenerated reply.") + &sse_finish("stop") + "data: [DONE]\n\n";
        sse_chunk(&mut socket, &events).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        &provider.base_url(),
        "owned-regenerate",
        root.join("engine.stderr"),
    );
    let settled = wait_until("regenerated Turn", || {
        let turn = read_turn_record(&client, OWNER_ID, conversation, "reply").ok()?;
        matches!(turn["status"].as_str(), Some("completed" | "failed")).then_some(turn)
    });
    assert_eq!(settled["status"], "completed", "{settled}");
    assert_eq!(settled["projection"]["content"], "Fresh regenerated reply.");
    let request = requests.recv_timeout(WATCHDOG).unwrap();
    let messages = request["messages"].as_array().unwrap();
    assert!(messages
        .iter()
        .any(|msg| msg["content"] == "Original user prompt"));
    assert!(messages
        .iter()
        .all(|msg| msg["content"] != "Discarded answer"));
    wait_until("regenerate worker success", || {
        (read_worker_job(&client, task)["status"] == "succeeded").then_some(())
    });
    assert!(requests.try_recv().is_err());
    let snapshot = client
        .query(
            "conversation.get",
            json!({
                "user_id":OWNER_ID,"conv_id":conversation,"derive_messages":false,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let edited = command(
        "turn.attempt.create",
        "edited-regenerate",
        json!({
            "conversation_id":conversation,"user_id":OWNER_ID,"command_id":"edited-regenerate","turn_id":"reply",
            "operation":"regenerate","dispatch_mode":"conversation_executor",
            "expected_conversation_revision":snapshot["metadata"]["rev"],
            "expected_projection_revision":settled["projectionRevision"],
            "expected_input_projection_revision":original["turn"]["projectionRevision"],
            "input_update":{"content":"Edited user prompt","contextSnapshot":{"snapshot":{"model":"gpt-4.1"}}},
            "target_actor":"assistant","target_kind":"reply","dispatch_principal":principal,
            "config":{"model":"gpt-4.1","protocol":"openai","apiKey":"test-key",
                "_dispatchRequestStartedAtMs":now_unix_ms(),
                "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}},
        }),
    );
    assert_eq!(edited["submittedTurn"]["turnId"], "input");
    assert_eq!(
        edited["submittedTurn"]["projection"]["content"],
        "Edited user prompt"
    );
    let edited_task = edited["attempt"]["taskId"].as_str().unwrap();
    let edited_request = requests.recv_timeout(WATCHDOG).unwrap();
    let edited_messages = edited_request["messages"].as_array().unwrap();
    assert!(edited_messages
        .iter()
        .any(|msg| msg["content"] == "Edited user prompt"));
    assert!(edited_messages
        .iter()
        .all(|msg| msg["content"] != "Original user prompt"));
    wait_until("edited regenerate worker success", || {
        (read_worker_job(&client, edited_task)["status"] == "succeeded").then_some(())
    });
    child.terminate_and_expect_clean_exit();
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn follow_up_turn_after_edited_regenerate_never_replays_replaced_ledger_spans() {
    let root = unique_test_dir("ledger-rewind-follow-up");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let conversation = "native-ledger-rewind";
    // `transient` makes the resident skip the published working-view
    // continuation, so these ordinary Turns bind the TofuDB ledger.
    let config = json!({"model": "gpt-4.1", "transient": true});

    let (calls, requests) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let wire = request.to_string();
        let reply = if wire.contains("Ordinary follow-up after rewind") {
            "Follow-up ledger reply."
        } else if wire.contains("Edited ledger prompt") {
            "Fresh regenerated ledger reply."
        } else {
            "Discarded ledger reply."
        };
        calls.send(request).unwrap();
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        let events = sse_text(reply) + &sse_finish("stop") + "data: [DONE]\n\n";
        sse_chunk(&mut socket, &events).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &root.join("control.json"),
        &provider.base_url(),
        "ledger-rewind",
        root.join("engine.stderr"),
    );

    // The first ordinary Turn binds the ledger, so the regenerate below has
    // real pre-rewrite spans to retire.
    let (turn_id, _attempt, _task) = enqueue_turn(
        &client,
        conversation,
        "Original ledger prompt",
        config.clone(),
        "ledger-original",
    );
    let original_request = requests.recv_timeout(WATCHDOG).unwrap().to_string();
    assert!(original_request.contains("Original ledger prompt"));
    let settled = wait_until("initial ledger Turn completion", || {
        let turn = read_turn_record(&client, OWNER_ID, conversation, &turn_id).ok()?;
        (turn["status"] == "completed").then_some(turn)
    });
    let ledger_view = || {
        client
            .query(
                "turn.ledger.compile_view",
                json!({"user_id":OWNER_ID,"conversation_id":conversation,
                    "frame_id":0,"system_prompt":"SYS"})
                .as_object(),
                None,
                None,
            )
            .unwrap()
    };
    let after_first = ledger_view();
    let after_first_text = after_first["messages"].to_string();
    assert!(after_first_text.contains("Original ledger prompt"));
    assert!(after_first_text.contains("Discarded ledger reply"));
    let input_id = settled["parentTurnId"].as_str().unwrap();
    let input = read_turn_record(&client, OWNER_ID, conversation, input_id).unwrap();
    let snapshot = client
        .query(
            "conversation.get",
            json!({"user_id":OWNER_ID,"conv_id":conversation,"derive_messages":false}).as_object(),
            None,
            None,
        )
        .unwrap();
    let principal = json!({"kind":"user","subject_id":"account:browser",
        "owner_user_id":OWNER_ID,"tenant_id":TENANT_ID.to_string(),"scopes":[]});
    let edited = client
        .command(
            "turn.attempt.create",
            json!({
                "conversation_id":conversation,"user_id":OWNER_ID,
                "command_id":"ledger-regenerate","turn_id":turn_id,
                "operation":"regenerate","dispatch_mode":"conversation_executor",
                "expected_conversation_revision":snapshot["metadata"]["rev"],
                "expected_projection_revision":settled["projectionRevision"],
                "expected_input_projection_revision":input["projectionRevision"],
                "input_update":{"content":"Edited ledger prompt",
                    "contextSnapshot":{"snapshot":{"model":"gpt-4.1"}}},
                "target_actor":"assistant","target_kind":"reply","dispatch_principal":principal,
                "config":{"model":"gpt-4.1","protocol":"openai","apiKey":"test-key",
                    "_dispatchRequestStartedAtMs":now_unix_ms(),
                    "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}},
            })
            .as_object(),
            Some("ledger-regenerate"),
            None,
        )
        .unwrap();
    let regenerate_task = edited["attempt"]["taskId"].as_str().unwrap();
    let regenerate_request = requests.recv_timeout(WATCHDOG).unwrap().to_string();
    assert!(regenerate_request.contains("Edited ledger prompt"));
    assert!(!regenerate_request.contains("Original ledger prompt"));
    assert!(!regenerate_request.contains("Discarded ledger reply"));
    wait_until("edited regenerate completion", || {
        let turn = read_turn_record(&client, OWNER_ID, conversation, &turn_id).ok()?;
        (turn["status"] == "completed").then_some(())
    });
    wait_until("edited regenerate worker success", || {
        (read_worker_job(&client, regenerate_task)["status"] == "succeeded").then_some(())
    });
    let after_regenerate = ledger_view();
    assert_eq!(
        after_regenerate["messages"].as_array().unwrap().len(),
        1,
        "the rewrite boundary must leave the frame logically empty: {after_regenerate}"
    );
    let after_regenerate_text = after_regenerate["messages"].to_string();
    assert!(!after_regenerate_text.contains("Original ledger prompt"));
    assert!(!after_regenerate_text.contains("Discarded ledger reply"));

    // A later ordinary Turn is append-only and therefore binds the ledger
    // again. It must compile the rewritten canonical history, never the
    // retired spans retained before the regenerate. A real composer parents
    // the new input onto the lane tail, which is what makes the canonical
    // context loader walk the rewritten Turn chain.
    let follow_up_command = "pair-ledger-follow-up";
    let follow_up_now = now_unix_ms();
    let follow_up = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id":conversation,"user_id":OWNER_ID,
                "command_id":follow_up_command,
                "input_projection":{"content":"Ordinary follow-up after rewind"},
                "parent_turn_id":turn_id,"config":config,"now":follow_up_now,
                "conversation_defaults":{"allowCreate":true,"title":"ledger follow-up",
                    "createdAt":follow_up_now,"settings":{}},
            })
            .as_object(),
            Some(follow_up_command),
            None,
        )
        .unwrap();
    let follow_up_id = follow_up["attempt"]["turnId"].as_str().unwrap().to_owned();
    let follow_up_attempt = follow_up["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let follow_up_task = format!("conversation-attempt:{follow_up_attempt}");
    dispatch_attempt_worker(
        &client,
        OWNER_ID,
        &follow_up_attempt,
        now_unix_ms(),
        "dispatch-ledger-follow-up",
    )
    .unwrap();
    let follow_up_request = requests.recv_timeout(WATCHDOG).unwrap().to_string();
    assert!(
        follow_up_request.contains("Edited ledger prompt"),
        "{follow_up_request}"
    );
    assert!(
        follow_up_request.contains("Ordinary follow-up after rewind"),
        "{follow_up_request}"
    );
    assert!(
        follow_up_request.contains("Fresh regenerated ledger reply."),
        "{follow_up_request}"
    );
    assert!(
        !follow_up_request.contains("Original ledger prompt"),
        "{follow_up_request}"
    );
    assert!(
        !follow_up_request.contains("Discarded ledger reply"),
        "{follow_up_request}"
    );
    wait_until("follow-up Turn completion", || {
        let turn = read_turn_record(&client, OWNER_ID, conversation, &follow_up_id).ok()?;
        (turn["status"] == "completed").then_some(())
    });
    wait_until("follow-up worker success", || {
        (read_worker_job(&client, &follow_up_task)["status"] == "succeeded").then_some(())
    });
    assert!(requests.try_recv().is_err());
    child.terminate_and_expect_clean_exit();
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn atomic_turn_admission_survives_caller_loss_and_replay() {
    let root = unique_test_dir("atomic-turn-admission");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let control = root.join("control.json");
    let conversation = "scheduled-atomic";
    let payload = json!({
        "conversation_id": conversation,
        "user_id": OWNER_ID,
        "command_id": "scheduled:stable",
        "input_projection": {"content": "Process the scheduled continuation."},
        "conversation_defaults": {"allowCreate": true},
        "dispatch_mode": "conversation_executor",
        "dispatch_worker": true,
        "kind": "timer_reply",
        "config": {"model": "gpt-4.1", "protocol": "openai", "apiKey": "test-key"}
    });
    // Simulate losing the API process immediately after admission. There is
    // no executor start or wake call between committing and starting the host.
    let admitted = client
        .command(
            "turn.create_pair",
            payload.as_object(),
            Some("scheduled:stable"),
            None,
        )
        .unwrap();
    let attempt = admitted["attempt"]["attemptId"].as_str().unwrap();
    let task = format!("conversation-attempt:{attempt}");
    assert_eq!(admitted["attempt"]["taskId"], task);
    assert_eq!(admitted["_needsStart"], false);
    let turn_id = admitted["turn"]["turnId"].as_str().unwrap();
    let pending = read_worker_job(&client, &task);
    assert_eq!(pending["status"], "queued");
    assert_eq!(pending["payload"]["attemptId"], attempt);
    assert_eq!(
        read_turn_record(&client, OWNER_ID, conversation, turn_id).unwrap()["projectionRevision"],
        admitted["turn"]["projectionRevision"]
    );

    let (calls, inputs) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let _ = calls.send(request);
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        let payload = sse_text("Schedule ran.") + &sse_finish("stop") + "data: [DONE]\n\n";
        sse_chunk(&mut socket, &payload).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let child = ResidentChild::spawn(
        &storage,
        &data,
        &control,
        &provider.base_url(),
        "scheduled-atomic",
        root.join("engine.stderr"),
    );
    let endpoint = ControlEndpoint::from_file(&control).unwrap();
    let missing = CommandControlClient::call(
        &endpoint,
        "wake",
        "",
        OWNER_ID,
        json!({"attemptId": "missing-attempt"}),
        None,
    )
    .unwrap_err();
    assert_eq!(missing.code, "control_failed");
    let settled = wait_until("atomically admitted Turn", || {
        let value = read_turn_record(&client, OWNER_ID, conversation, turn_id).ok()?;
        (value["status"] == "completed").then_some(value)
    });
    assert_eq!(settled["projection"]["content"], "Schedule ran.");
    let request = inputs.recv_timeout(WATCHDOG).unwrap();
    assert!(request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["content"].as_str() == Some("Process the scheduled continuation.")
        }));

    // A replay may arrive after the worker already consumed the handoff.
    let replay = client
        .command("turn.create_pair", payload.as_object(), None, None)
        .unwrap();
    assert_eq!(replay["idempotentReplay"], true);
    assert_eq!(replay["attempt"]["attemptId"], attempt);
    assert_eq!(replay["attempt"]["taskId"], task);
    assert_eq!(replay["_needsStart"], false);
    let wake = CommandControlClient::call(
        &endpoint,
        "wake",
        "",
        OWNER_ID,
        json!({"attemptId": attempt}),
        None,
    )
    .unwrap();
    assert_eq!(wake["dispatchedAttemptId"], attempt);
    wait_until("worker completion", || {
        let job = read_worker_job(&client, &task);
        (job["status"] == "succeeded").then_some(())
    });
    assert_eq!(
        read_worker_job(&client, &task)["payload"]["attemptId"],
        attempt
    );
    assert!(inputs.try_recv().is_err());

    child.terminate_and_expect_clean_exit();
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn resident_serve_executes_only_one_fenced_project_consultation_request() {
    let root = unique_test_dir("project-consultation-execution");
    let storage_cfg = root.join("storage.json");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    db.write_storage_config(&storage_cfg);
    let client = db.client();

    let _ = exercise_fenced_project_consultation(
        &root,
        &storage_cfg,
        client.clone(),
        None,
        |binding| {
            client
                .command(
                    "record.put",
                    binding.as_object(),
                    Some("project-binding"),
                    None,
                )
                .unwrap();
        },
    );
    db.shutdown();
    let _ = fs::remove_dir_all(&root);
}

struct SqlSidecar {
    server: Arc<tofu_sql_authority::server::Server>,
    backend: Arc<tofu_sql_authority::backend::Backend>,
    accept: Option<JoinHandle<()>>,
    port: u16,
}

impl SqlSidecar {
    fn start(root: &Path, storage: &Path) -> Self {
        use tofu_sql_authority::backend::{Backend, Config};
        use tofu_sql_authority::server::Server;

        let backend = Arc::new(Backend::start(Config::for_data_dir(root.join("db"))).unwrap());
        let secret = std::str::from_utf8(AUTH_SECRET).unwrap();
        let server = Server::new(Arc::clone(&backend), secret.to_owned(), false);
        let listener = Server::bind().unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = {
            let owner = Arc::clone(&server);
            thread::spawn(move || owner.serve(listener))
        };
        let config = json!({
            "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1","port":port,
            "ownerId":OWNER_ID,"token":secret,
        });
        fs::write(storage, config.to_string()).unwrap();
        Self {
            server,
            backend,
            accept: Some(accept),
            port,
        }
    }

    fn client(&self, storage: &Path) -> Arc<StorageV2Client> {
        let config = tofu_storage_client::read_connection_file(storage).unwrap();
        let client = Arc::new(StorageV2Client::new(config).unwrap());
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for SqlSidecar {
    fn drop(&mut self) {
        self.server.stop();
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(accept) = self.accept.take() {
            accept.join().unwrap();
        }
        self.backend.close();
    }
}

#[test]
fn sql_orchestration_role_executes_once_and_recovers_publicly_after_worker_death() {
    let root = unique_test_dir("sql-orchestration-role-wire");
    let storage = root.join("storage.json");
    let data = root.join("data");
    let state = root.join("execution-state.json");
    let control = root.join("control.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    let client = sidecar.client(&storage);
    let sql = client.health(None);
    assert_eq!(sql["ownerScopedOrchestrationRoleAdmission"], 1);
    assert_eq!(sql["ownerScopedOrchestrationRoleExecution"], 1);
    let token = "tofu_live_sql_orchestration_role_scope";
    sqlite_fixture_command(
        &sidecar.backend,
        "credential.create",
        "orch-role-wire-key",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"orch-role-wire-key","name":"scope",
            "prefix":"tofu_live_","scopes":["chat","tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
        }),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let (started, wait) = mpsc::channel();
    let (release, finish) = mpsc::channel();
    let finish = Mutex::new(finish);
    let provider = MockHttpServer::start(move |mut socket| {
        let (headers, request) = read_http_post_with_headers(&mut socket);
        observed.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert!(request["tools"].is_null() || request["tools"] == json!([]));
        assert!(headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("authorization")
                && value == &format!("Bearer {SQL_MOCK_API_KEY}")));
        let prompt = request["messages"][1]["content"].as_str().unwrap();
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        started.send(prompt.to_owned()).unwrap();
        if prompt.ends_with("Interrupted SQL draft") {
            let _ = finish.lock().unwrap().recv_timeout(WATCHDOG);
            return;
        } else if prompt.ends_with("Stopped SQL draft") {
            let _ = finish.lock().unwrap().recv_timeout(WATCHDOG);
        } else {
            sse_chunk(&mut socket, &sse_text("Durable SQL model output")).unwrap();
            sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n").unwrap();
        }
        let _ = sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n"));
        let _ = socket.write_all(b"0\r\n\r\n");
    });
    let release = release;
    seed_sql_fixture_model_route(&sidecar.backend, &data, &provider.base_url());
    let definition = json!({
        "name":"Summary","nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"role","type":"role","role":"general",
             "params":{"objective":"Summarize the draft","tools":[],"model_override":"gpt-4.1"}},
            {"id":"stop","type":"control","kind":"stop"}
        ],"edges":[{"from":"start","to":"role"},{"from":"role","to":"stop"}],
    });
    let wrong = json!({
        "user_id":OWNER_ID + 1,"run_id":"foreign-sql-role",
        "native_text_role":{"definition":definition},
    });
    assert_eq!(
        client
            .command(
                "orchestration.run.create",
                wrong.as_object(),
                Some("wrong-owner-role"),
                None
            )
            .unwrap_err()
            .code,
        "database_forbidden",
    );
    let start_path = "/api/v4/orchestrations/tasks";
    let model_request = |input: &str| json!({"definition":definition,"input":input});
    let without_resident = ComposedHttp::start(&root, &storage);
    let refusal = without_resident.request(
        "POST",
        start_path,
        token,
        Some(model_request("No resident")),
        501,
    );
    assert_eq!(refusal["code"], "execution_operation_unsupported");
    drop(without_resident);

    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    let unavailable = app.request(
        "POST",
        start_path,
        token,
        Some(model_request("Configured resident has not started")),
        503,
    );
    assert_eq!(unavailable["code"], "execution_host_unavailable");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let launch = |worker, stderr| {
        ResidentChild::spawn_with_state(
            &storage,
            &data,
            &control,
            "",
            worker,
            root.join(stderr),
            Some(&state),
        )
    };
    let child = launch("sqlite-orchestration-first", "engine.stderr");
    let endpoint = ControlEndpoint::from_current_service_state(&state).unwrap();
    let health =
        CommandControlClient::call(&endpoint, "health", "", OWNER_ID, json!({}), None).unwrap();
    assert!(health["durableJobs"]["kinds"]
        .as_array()
        .unwrap()
        .contains(&json!("orchestration-text-role")));
    let start = |app: &ComposedHttp, input| {
        let response = app.request("POST", start_path, token, Some(model_request(input)), 201);
        response["data"]["start"]["id"].as_str().unwrap().to_owned()
    };
    let events = |app: &ComposedHttp, id: &str| {
        app.request(
            "GET",
            &format!("{start_path}/{id}/events"),
            token,
            None,
            200,
        )["data"]
            .clone()
    };
    let done = start(&app, "Settled SQL draft");
    assert!(wait
        .recv_timeout(WATCHDOG)
        .unwrap()
        .ends_with("Settled SQL draft"));
    let replay = wait_until("SQLite public role success", || {
        let view = events(&app, &done);
        (view["status"] == "done").then_some(view)
    });
    let steps = replay["events"].as_array().unwrap();
    assert!(
        steps
            .iter()
            .any(|event| event["type"] == "step_delta"
                && event["chunk"] == "Durable SQL model output")
    );
    let completion = steps
        .iter()
        .find(|event| event["type"] == "step_complete")
        .unwrap();
    assert_eq!(completion["output"], "Durable SQL model output");
    assert_eq!(completion["outputProjection"]["usage"]["total_tokens"], 16);
    let done_task = format!("orchestration-role:{done}");
    let rounds = &completion["outputProjection"]["apiRounds"];
    assert_eq!(rounds.as_array().unwrap().len(), 1);
    assert_eq!(rounds[0]["cost"]["pricingSource"], "estimated");
    let rows = read_all_task_events(&client, &done_task).unwrap();
    let mut usage = rows
        .iter()
        .filter(|row| row["event"]["type"] == "round_usage");
    let estimate = &usage.next().unwrap()["event"]["usage"]["estimated_cost_usd"];
    assert!(estimate.as_f64().is_some_and(|cost| cost > 0.0));
    assert_eq!(&rounds[0]["cost"]["costUsd"], estimate);
    assert!(usage.next().is_none());
    let cursor = replay["next_cursor"].as_u64().unwrap();
    let tail = app.request(
        "GET",
        &format!("{start_path}/{done}/events?cursor={cursor}"),
        token,
        None,
        200,
    );
    assert_eq!(tail["data"]["events"], json!([]));

    let stopped = start(&app, "Stopped SQL draft");
    assert!(wait
        .recv_timeout(WATCHDOG)
        .unwrap()
        .ends_with("Stopped SQL draft"));
    assert_eq!(
        app.request(
            "POST",
            &format!("{start_path}/{stopped}/abort"),
            token,
            None,
            200
        )["ok"],
        true
    );
    release.send(()).unwrap();
    wait_until("SQLite public role stop", || {
        let view = events(&app, &stopped);
        (view["status"] == "aborted").then_some(())
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let interrupted = start(&app, "Interrupted SQL draft");
    assert!(wait
        .recv_timeout(WATCHDOG)
        .unwrap()
        .ends_with("Interrupted SQL draft"));
    assert_eq!(events(&app, &interrupted)["status"], "running");
    child.sigkill_and_reap();
    release.send(()).unwrap();
    drop(app);
    client.close();
    drop(sidecar);
    let sidecar = SqlSidecar::start(&root, &storage);
    let child = launch("sqlite-orchestration-replacement", "replacement.stderr");
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    let recovered = wait_until(
        "SQLite public interrupted role settles after restart",
        || {
            let view = events(&app, &interrupted);
            (view["status"] == "error").then_some(view)
        },
    );
    assert_eq!(
        recovered["run"]["error"],
        "The worker stopped after entering the model invocation."
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    drop(app);
    child.terminate_and_expect_clean_exit();
    drop(sidecar);
    drop(provider);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_sql_project_dispatch_reaches_the_resident_worker_and_settles_once() {
    let root = unique_test_dir("sql-project-consultation-execution");
    let storage_cfg = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage_cfg);
    let client = sidecar.client(&storage_cfg);
    assert_eq!(client.health(None)["ownerScopedTurnEvents"], 1);
    let execution = exercise_fenced_project_consultation(
        &root,
        &storage_cfg,
        client.clone(),
        Some(&sidecar.backend),
        |binding| {
            sqlite_fixture_command(&sidecar.backend, "record.put", "project-binding", binding);
        },
    );
    // A successfully completed tool-free run needs no recovery checkpoint.
    // Exercise the existing archive lifecycle independently for this owned Turn.
    let attempt = execution["attemptId"].as_str().unwrap();
    let archive_id = format!("ckpt-{attempt}");
    let messages = json!([{"role":"user","content":"consult"},{"role":"assistant","content":"Bounded answer"}]);
    let created = client.command("compaction_archive.create", json!({
        "archive_id":archive_id,"conversation_id":"consult","archive_scope":"",
        "messages":[],"summary":"","trigger":"checkpoint","task_id":format!("conversation-attempt:{attempt}"),
        "receipt":{"status":"pending","implementation":"suspended_working_context","trigger":"checkpoint"},
    }).as_object(), Some("test-checkpoint-create"), None).unwrap();
    assert_eq!(created["archiveId"], archive_id);
    let finish = json!({
        "archive_id":archive_id,"archive_scope":"","summary":"","tokens_after":0,"msgs_after":2,
        "receipt":{"status":"completed","implementation":"suspended_working_context","trigger":"checkpoint",
                   "attemptId":attempt,"turnId":execution["turnId"]},
        "post_messages":messages,
    });
    let finalize = || {
        client
            .command(
                "compaction_archive.update_summary",
                finish.as_object(),
                Some("test-checkpoint-update"),
                None,
            )
            .unwrap()
    };
    assert_eq!(finalize()["updated"], true);
    assert_eq!(finalize()["updated"], true);
    let archives = client
        .query(
            "compaction_archive.list",
            json!({
                "conversation_id":"consult","archive_scope":"",
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(archives["archives"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == archive_id));
    let checkpoint = read_checkpoint_archive(&client, OWNER_ID, "consult", &archive_id).unwrap();
    assert_eq!(
        checkpoint["archive"]["receipt"]["status"], "completed",
        "{checkpoint}"
    );
    assert_eq!(checkpoint["archive"]["receipt"]["attemptId"], attempt);
    assert_eq!(checkpoint["postMessages"], messages);
    let mut other_config = tofu_storage_client::read_connection_file(&storage_cfg).unwrap();
    other_config.owner_id = OWNER_ID + 1;
    let other = StorageV2Client::new(other_config).unwrap();
    other.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let route = other
        .query("model_routing.get", json!({}).as_object(), None, None)
        .unwrap();
    assert!(route.is_null());
    let key = other
        .query(
            "model_routing.secret.get",
            json!({
                "secret_reference":"sec-sql-route",
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(key.is_null());
    let tenant = client
        .query(
            "model_routing.get",
            json!({
                "tenant_id":"other-tenant",
            })
            .as_object(),
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(tenant.code, "database_forbidden");
    let read = other
        .query(
            "compaction_archive.get",
            json!({
                "conversation_id":"consult","archive_id":archive_id,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(read.code, "database_not_found");
    let update = other
        .command(
            "compaction_archive.update_summary",
            json!({
                "archive_id":archive_id,"summary":"unrelated","tokens_after":0,"msgs_after":0,
            })
            .as_object(),
            Some("other-checkpoint"),
            None,
        )
        .unwrap();
    assert_eq!(update["updated"], false);
    drop(sidecar);
    let _ = fs::remove_dir_all(&root);
}

fn sqlite_fixture_command(
    backend: &tofu_sql_authority::backend::Backend,
    operation: &str,
    command: &str,
    payload: Value,
) {
    let spec = &tofu_sql_authority::ops::registry()[operation];
    backend
        .command(
            operation,
            &format!("{:x}", sha2::Sha256::digest(payload.to_string())),
            Some(command),
            &|session| (spec.handler)(session, payload.as_object().unwrap()),
            Instant::now() + WATCHDOG,
            spec.receipt_required,
            spec.transaction_timeout_s,
        )
        .unwrap();
}

const SQL_MOCK_API_KEY: &str = "sql-mock-catalog-fixture-key-only";

fn seed_sql_fixture_model_route(
    backend: &tofu_sql_authority::backend::Backend,
    data: &Path,
    provider_url: &str,
) {
    fs::create_dir_all(data).unwrap();
    let fernet_key = URL_SAFE.encode([0x44u8; 32]).into_bytes();
    fs::write(data.join(".secret_encryption.key"), &fernet_key).unwrap();
    let secret_reference = "sec-sql-route";
    let envelope =
        json!({"format":"tofu.credential-secret/v1","api_key":SQL_MOCK_API_KEY}).to_string();
    let secret = seal_secret(
        &envelope,
        OWNER_ID,
        secret_reference,
        &fernet_key,
        [0x12; 16],
        1_700_000_000,
    )
    .unwrap();
    sqlite_fixture_command(
        backend,
        "model_routing.secret.put",
        "test-sql-route-key",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","secret_reference":secret_reference,"ciphertext":secret,"updated_at":10.0,
        }),
    );
    sqlite_fixture_command(
        backend,
        "model_routing.commit",
        "test-sql-route",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","expected_revision":0,
            "document":fixture_model_routing(provider_url, secret_reference),"updated_at":11.0,
        }),
    );
}

const SQL_PROJECT_TOKEN: &str = "tofu_live_sql_project_owned_test_credential";
const SQL_FOREIGN_TOKEN: &str = "tofu_live_sql_project_foreign_test_credential";
const SQL_TENANT_TOKEN: &str = "tofu_live_sql_project_tenant_test_credential";
const SQL_PROJECT_BATCH_COMMAND: &str = "compare-approved-options";

struct ComposedHttp {
    address: std::net::SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    server: Option<JoinHandle<()>>,
}

impl ComposedHttp {
    fn start(root: &Path, storage: &Path) -> Self {
        Self::start_with_resident(root, storage, None)
    }

    fn start_with_resident(root: &Path, storage: &Path, state: Option<&Path>) -> Self {
        Self::start_for_owner(root, storage, state, OWNER_ID)
    }

    fn start_for_owner(root: &Path, storage: &Path, state: Option<&Path>, owner_id: u64) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let app = tofu_server::composition::compose_with_resident(
            tofu_server::ServerConfig {
                listen: address,
                static_root: root.join("static"),
                index_file: root.join("index.html"),
                data_dir: root.join("data"),
                storage: Some(tofu_server::StorageConfig {
                    connection_file: storage.into(),
                    owner_id,
                }),
                log_level: tofu_server::LogLevel::Error,
            },
            state.map(Path::to_path_buf),
        )
        .unwrap();
        // Select the production private policy explicitly so this fixture does
        // not inherit the test runner's runtime auth configuration.
        let host = app.host.with_auth(Arc::new(
            tofu_front_host::storage_auth::AuthGate::with_policy(
                Arc::new(
                    tofu_front_host::storage_auth::StorageAuth::from_connection_file(
                        storage, owner_id,
                    )
                    .unwrap(),
                ),
                tofu_front_host::auth_mode::AuthMode::Private,
                false,
            ),
        ));
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    tofu_front_host::serve(listener, host, stopped)
                        .await
                        .unwrap();
                });
        });
        Self {
            address,
            shutdown: Some(shutdown),
            server: Some(server),
        }
    }

    fn dispatch(&self, token: &str, project: &str, kind: &str, id: &str, status: u16) -> Value {
        let field = if kind == "assignments" {
            "assignmentId"
        } else {
            "batchId"
        };
        self.request(
            "POST",
            &format!("/api/v4/project/coordination/{kind}/dispatch"),
            token,
            Some(json!({"projectPath":project,field:id})),
            status,
        )
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Value>,
        status: u16,
    ) -> Value {
        self.request_one_of(method, path, token, body, &[status])
    }

    fn request_one_of(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Value>,
        statuses: &[u16],
    ) -> Value {
        self.request_with_auth(
            method,
            path,
            &format!("Authorization: Bearer {token}"),
            body,
            statuses,
        )
    }

    fn request_with_auth(
        &self,
        method: &str,
        path: &str,
        auth_header: &str,
        body: Option<Value>,
        statuses: &[u16],
    ) -> Value {
        self.request_receipt(method, path, auth_header, body, statuses)
            .1
    }

    fn request_receipt(
        &self,
        method: &str,
        path: &str,
        auth_header: &str,
        body: Option<Value>,
        statuses: &[u16],
    ) -> (u16, Value) {
        http_request(self.address, method, path, auth_header, body, statuses)
    }
}

/// One bounded HTTP request against a composed fixture server. Free-standing so
/// a real client heartbeat can run from another thread.
fn http_request(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    auth_header: &str,
    body: Option<Value>,
    statuses: &[u16],
) -> (u16, Value) {
    let body = body.map(|json| json.to_string()).unwrap_or_default();
    let header = if auth_header.is_empty() {
        String::new()
    } else {
        format!("{auth_header}\r\n")
    };
    let mut socket = TcpStream::connect(address).unwrap();
    socket.set_read_timeout(Some(WATCHDOG)).unwrap();
    write!(socket,
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ).unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    let status = statuses
        .iter()
        .copied()
        .find(|status| response.starts_with(&format!("HTTP/1.1 {status} ")))
        .unwrap_or_else(|| panic!("{method} {path}: expected {statuses:?}, received {response}"));
    let value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    (status, value)
}

impl Drop for ComposedHttp {
    fn drop(&mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        self.server.take().unwrap().join().unwrap();
    }
}

#[test]
fn public_tofudb_redeems_a_desktop_pairing_once() {
    public_redeems_a_desktop_pairing_once(false);
}

#[test]
fn public_sqlite_redeems_a_desktop_pairing_once() {
    public_redeems_a_desktop_pairing_once(true);
}

fn public_redeems_a_desktop_pairing_once(sqlite: bool) {
    let root = unique_test_dir("native-desktop-pair-redemption");
    let storage = root.join("storage.json");
    let mut db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let mut sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let issue = |operation: &str, id: &str, body: Value| {
        if let Some(sidecar) = &sidecar {
            sqlite_fixture_command(&sidecar.backend, operation, id, body);
        } else {
            client
                .command(operation, body.as_object(), Some(id), None)
                .unwrap();
        }
    };
    let owner = "tofu_live_desktop_pair_owner_fixture";
    issue(
        "credential.create",
        "pair-owner",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"pair-owner","name":"pair-owner",
            "prefix":"tofu_live_","scopes":["admin"],"rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(owner)),
        }),
    );
    let foreign_owner = "tofu_live_desktop_pair_foreign_fixture";
    if sqlite {
        issue(
            "credential.create",
            "pair-foreign-owner",
            json!({
                "owner_user_id":OWNER_ID + 1,"tenant_id":"","credential_id":"pair-foreign-owner",
                "name":"pair-foreign-owner","prefix":"tofu_live_","scopes":["admin"],"rate_limit_rpm":0,"rate_limit_tpd":0,
                "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(foreign_owner)),
            }),
        );
    }
    let app = ComposedHttp::start(&root, &storage);
    let mint = app.request(
        "POST",
        "/api/v4/desktop/pair-code",
        owner,
        Some(json!({})),
        201,
    );
    let code = mint["data"]["code"].as_str().unwrap();
    let link = mint["data"]["link"]
        .as_str()
        .unwrap()
        .split_once("#tofu-pair=")
        .unwrap()
        .1;
    let link = link.split('&').next().unwrap();
    let pair_body = |secret: &str| {
        json!({
            "code":secret,"node_id":"pairing-fixture-node","name":"Pairing fixture","platform":"linux","kind":"server",
        })
    };
    let redeem = |app: &ComposedHttp, secret: &str, statuses: &[u16]| {
        app.request_with_auth(
            "POST",
            "/api/desktop/pair",
            "",
            Some(pair_body(secret)),
            statuses,
        )
    };
    let write_schema = |sidecar: &SqlSidecar, sql: &str| {
        sidecar
            .backend
            .command(
                "test.desktop_pairing_schema",
                "",
                None,
                &|session| {
                    session.execute(sql, &[])?;
                    Ok(Value::Null)
                },
                Instant::now() + WATCHDOG,
                false,
                None,
            )
            .unwrap();
    };
    if let Some(sidecar) = &sidecar {
        write_schema(
            sidecar,
            concat!(
                "CREATE TRIGGER force_desktop_pairing_failure BEFORE INSERT ON storage_records ",
                "WHEN NEW.namespace = 'desktop.node.v1' BEGIN ",
                "SELECT RAISE(ABORT, 'test-only failure recording a pending desktop'); END",
            ),
        );
        redeem(&app, code, &[500]);
        sidecar
            .backend
            .query(
                |session| {
                    let leaked = session.fetch_one(
                        "SELECT id FROM auth_credentials WHERE name = 'Pairing fixture'",
                        &[],
                    )?;
                    assert!(leaked.is_none());
                    Ok(Value::Null)
                },
                Instant::now() + WATCHDOG,
            )
            .unwrap();
        write_schema(sidecar, "DROP TRIGGER force_desktop_pairing_failure");
    }
    // Separate ingress instances have separate failure budgets. Both hit the same
    // authority for aliases of one record and only one may receive a credential.
    let other_app = ComposedHttp::start(&root, &storage);
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| redeem(&app, code, &[201, 409]));
        let second = redeem(&other_app, link, &[201, 409]);
        (first.join().unwrap(), second)
    });
    assert_ne!(first.get("data").is_some(), second.get("data").is_some());
    let paired = first.get("data").or_else(|| second.get("data")).unwrap();
    assert_eq!(paired["node_id"], "pairing-fixture-node");
    assert_eq!(paired["node_state"], "pending_confirmation");
    assert_eq!(paired["owner_id"], OWNER_ID);
    assert_eq!(paired["scopes"], json!(["agents:bridge"]));
    let token = paired["token"].as_str().unwrap();
    drop(other_app);
    drop(app);
    drop(client);
    if let Some(authority) = db.take() {
        authority.shutdown();
        let reopened = IsolatedTofuDb::open_or_init(root.join("db"));
        reopened.write_storage_config(&storage);
        db = Some(reopened);
    }
    if let Some(authority) = sidecar.take() {
        drop(authority);
        sidecar = Some(SqlSidecar::start(&root, &storage));
    }
    let app = ComposedHttp::start(&root, &storage);
    let poll = app.request_with_auth("POST", "/api/desktop/poll", &format!("X-Bridge-Secret: {token}"), Some(json!({
        "agent":{"agent_id":"pairing-fixture-node","protocol_version":3,"execution_slots":1,"active_command_ids":[]},
    })), &[200]);
    assert_eq!(
        poll["node"],
        json!({"state":"pending_confirmation","fingerprint":paired["fingerprint"]})
    );
    assert_eq!(poll["commands"], json!([]));
    let confirm = "/api/v4/desktop/nodes/pairing-fixture-node/confirm";
    if let Some(sidecar) = &sidecar {
        app.request("POST", confirm, foreign_owner, Some(json!({})), 401);
        write_schema(
            sidecar,
            concat!(
            "CREATE TRIGGER force_desktop_confirmation_failure BEFORE INSERT ON storage_records ",
            "WHEN NEW.namespace = 'desktop.device_policy.v1' BEGIN ",
            "SELECT RAISE(ABORT, 'test-only failure storing the confirmed desktop policy'); END",
        ),
        );
        let confirmation = json!({"name": "Confirmed fixture"});
        app.request("POST", confirm, owner, Some(confirmation.clone()), 500);
        let pending_poll = app.request_with_auth("POST", "/api/desktop/poll", &format!("X-Bridge-Secret: {token}"), Some(json!({
            "agent":{"agent_id":"pairing-fixture-node","protocol_version":3,"execution_slots":1,"active_command_ids":[]},
        })), &[200]);
        assert_eq!(pending_poll["node"], poll["node"]);
        write_schema(sidecar, "DROP TRIGGER force_desktop_confirmation_failure");
        let activated = app.request("POST", confirm, owner, Some(confirmation), 200);
        assert_eq!(activated["data"]["state"], "active");
        assert!(activated["data"]["revoked_credentials"]
            .as_array()
            .unwrap()
            .is_empty());
        let active_poll = app.request_with_auth("POST", "/api/desktop/poll", &format!("X-Bridge-Secret: {token}"), Some(json!({
            "agent":{"agent_id":"pairing-fixture-node","protocol_version":3,"execution_slots":1,"active_command_ids":[]},
        })), &[200]);
        assert!(active_poll.get("node").is_none());
        app.request("POST", confirm, owner, Some(json!({})), 409);
        assert_eq!(active_poll["commands"], json!([]));
    } else {
        app.request("POST", confirm, owner, Some(json!({})), 200);
    }
    redeem(&app, code, &[409]);
    redeem(&app, link, &[409]);
    let replacement_mint = app.request(
        "POST",
        "/api/v4/desktop/pair-code",
        owner,
        Some(json!({})),
        201,
    );
    let replacement = redeem(
        &app,
        replacement_mint["data"]["code"].as_str().unwrap(),
        &[201],
    );
    let replacement = &replacement["data"];
    let replacement_token = replacement["token"].as_str().unwrap();
    let new_id = replacement["id"].as_str().unwrap();
    let old_id = paired["id"].as_str().unwrap();
    let poll_node = |app: &ComposedHttp, token: &str, expected: u16| {
        app.request_with_auth("POST", "/api/desktop/poll", &format!("X-Bridge-Secret: {token}"), Some(json!({
            "agent":{"agent_id":"pairing-fixture-node","protocol_version":3,"execution_slots":1,"active_command_ids":[]},
        })), &[expected])
    };
    assert!(poll_node(&app, token, 200).get("node").is_none());
    assert_eq!(
        poll_node(&app, replacement_token, 200)["node"]["fingerprint"],
        replacement["fingerprint"]
    );
    let binding =
        |id| json!({"namespace":"desktop.node.credential.v1","key":format!("{OWNER_ID}:{id}")});
    let new_binding = binding(new_id);
    let fixture = |operation, id: &str, payload: &Value| {
        if let Some(sidecar) = &sidecar {
            sqlite_fixture_command(&sidecar.backend, operation, id, payload.clone());
        } else {
            db.as_ref()
                .unwrap()
                .client()
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap();
        }
    };
    let policy_key = OWNER_ID.to_string();
    let policy_identity = json!({"namespace":"desktop.device_policy.v1","key":policy_key});
    let mut seeded_policy = policy_identity.clone();
    seeded_policy["expected_version"] = json!(1);
    let ceiling = json!({"write":true,"exec":false,"gui":false,"egress":false,"codex_login":false});
    seeded_policy["value"] = json!({
        "version":1,"owner":OWNER_ID,
        "ceilings":{"pairing-fixture-node":ceiling,"other-node":ceiling},
        "defaults":{"computer":"other-node","server":"pairing-fixture-node","browser":null},
    });
    fixture("record.put", "pair-replacement-policy", &seeded_policy);
    fixture(
        "record.delete",
        "pair-remove-replacement-binding",
        &new_binding,
    );
    app.request("POST", confirm, owner, Some(json!({})), 409);
    assert!(poll_node(&app, token, 200).get("node").is_none());
    assert_eq!(
        poll_node(&app, replacement_token, 200)["node"]["fingerprint"],
        replacement["fingerprint"]
    );
    let mut value = new_binding.clone();
    value["expected_version"] = json!(0);
    value["value"] =
        json!({"version":1,"owner":OWNER_ID,"credentialId":new_id,"nodeId":"pairing-fixture-node"});
    fixture("record.put", "pair-restore-replacement-binding", &value);
    if let Some(sidecar) = &sidecar {
        write_schema(
            sidecar,
            concat!(
            "CREATE TRIGGER force_replacement_binding_failure BEFORE DELETE ON storage_records ",
            "WHEN OLD.namespace = 'desktop.node.credential.v1' BEGIN ",
            "SELECT RAISE(ABORT, 'test-only failure retiring the old desktop binding'); END",
        ),
        );
        app.request("POST", confirm, owner, Some(json!({})), 500);
        assert!(poll_node(&app, token, 200).get("node").is_none());
        assert_eq!(
            poll_node(&app, replacement_token, 200)["node"]["fingerprint"],
            replacement["fingerprint"]
        );
        write_schema(sidecar, "DROP TRIGGER force_replacement_binding_failure");
    }
    let activated = app.request(
        "POST",
        confirm,
        owner,
        Some(json!({"name":"Replaced fixture"})),
        200,
    );
    assert_eq!(activated["data"]["revoked_credentials"], json!([old_id]));
    assert!(poll_node(&app, replacement_token, 200)
        .get("node")
        .is_none());
    poll_node(&app, token, 401);
    drop(app);
    if let Some(authority) = db.take() {
        authority.shutdown();
        let reopened = IsolatedTofuDb::open_or_init(root.join("db"));
        reopened.write_storage_config(&storage);
        db = Some(reopened);
    }
    if let Some(authority) = sidecar.take() {
        drop(authority);
        sidecar = Some(SqlSidecar::start(&root, &storage));
    }
    let app = ComposedHttp::start(&root, &storage);
    assert!(poll_node(&app, replacement_token, 200)
        .get("node")
        .is_none());
    poll_node(&app, token, 401);
    let read = |payload: Value| {
        if let Some(sidecar) = &sidecar {
            let spec = &tofu_sql_authority::ops::registry()["record.get"];
            sidecar
                .backend
                .query(
                    |session| (spec.handler)(session, payload.as_object().unwrap()),
                    Instant::now() + WATCHDOG,
                )
                .unwrap()
        } else {
            db.as_ref()
                .unwrap()
                .client()
                .query("record.get", payload.as_object(), None, None)
                .unwrap()
        }
    };
    assert!(read(binding(old_id)).is_null());
    assert_eq!(
        read(binding(new_id))["value"]["nodeId"],
        "pairing-fixture-node"
    );
    let policy = read(policy_identity.clone());
    assert!(policy["value"]["ceilings"]
        .get("pairing-fixture-node")
        .is_none());
    assert_eq!(policy["value"]["ceilings"]["other-node"], ceiling);
    assert_eq!(policy["value"]["defaults"]["computer"], "other-node");
    assert!(policy["value"]["defaults"]["server"].is_null());
    let twin_code = app.request(
        "POST",
        "/api/v4/desktop/pair-code",
        owner,
        Some(json!({})),
        201,
    );
    let twin = app.request_with_auth(
        "POST",
        "/api/desktop/pair",
        "",
        Some(json!({
            "code":twin_code["data"]["code"], "node_id":"pairing-twin",
            "previous_node_id":"pairing-fixture-node", "kind":"server",
        })),
        &[201],
    );
    let twin_token = twin["data"]["token"].as_str().unwrap();
    let poll_twin = |app: &ComposedHttp, expected: u16| {
        app.request_with_auth("POST", "/api/desktop/poll", &format!("X-Bridge-Secret: {twin_token}"), Some(json!({
            "agent":{"agent_id":"pairing-twin","protocol_version":3,"execution_slots":1,"active_command_ids":[]},
        })), &[expected])
    };
    assert_eq!(
        poll_twin(&app, 200)["node"]["fingerprint"],
        twin["data"]["fingerprint"]
    );
    let unobserving_ingress = ComposedHttp::start(&root, &storage);
    unobserving_ingress.request(
        "POST",
        "/api/v4/desktop/nodes/pairing-twin/confirm",
        owner,
        Some(json!({})),
        404,
    );
    drop(unobserving_ingress);
    assert_eq!(
        poll_twin(&app, 200)["node"]["fingerprint"],
        twin["data"]["fingerprint"]
    );

    // Losing every process-local observation also leaves the old incarnation and policy intact.
    drop(app);
    let app = ComposedHttp::start(&root, &storage);
    app.request(
        "POST",
        "/api/v4/desktop/nodes/pairing-twin/confirm",
        owner,
        Some(json!({})),
        404,
    );
    let old_registry = read(json!({
        "namespace":"desktop.node.v1", "key":format!("{OWNER_ID}:pairing-fixture-node"),
    }));
    assert_eq!(old_registry["value"]["state"], "active");
    assert_eq!(old_registry["value"]["credentialId"], new_id);
    assert_eq!(read(policy_identity), policy);
    assert_eq!(
        read(binding(new_id))["value"]["nodeId"],
        "pairing-fixture-node"
    );
    assert_eq!(
        poll_twin(&app, 200)["node"]["fingerprint"],
        twin["data"]["fingerprint"]
    );
    assert!(poll_node(&app, replacement_token, 200)
        .get("node")
        .is_none());
    let confirmed = app.request(
        "POST",
        "/api/v4/desktop/nodes/pairing-twin/confirm",
        owner,
        Some(json!({})),
        200,
    );
    assert_eq!(confirmed["data"]["state"], "active");
    assert_eq!(confirmed["data"]["revoked_credentials"], json!([]));
    assert!(poll_twin(&app, 200).get("node").is_none());
    assert!(poll_node(&app, replacement_token, 200)
        .get("node")
        .is_none());
    assert_eq!(
        read(binding(new_id))["value"]["nodeId"],
        "pairing-fixture-node"
    );

    let fresh = app.request(
        "POST",
        "/api/v4/desktop/pair-code",
        owner,
        Some(json!({})),
        201,
    );
    for _ in 0..10 {
        redeem(&app, "invalid-link", &[409]);
    }
    redeem(&app, fresh["data"]["code"].as_str().unwrap(), &[429]);
    drop(app);
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_desktop_poll_confirms_only_the_bound_pending_node() {
    let root = unique_test_dir("native-pending-desktop-poll");
    let storage = root.join("storage.json");
    let node_id = "pending-gpu-01";
    let credential = "matching-desktop-credential";
    let token = "tofu_live_pending_desktop_fixture";
    let stale = "tofu_live_stale_desktop_fixture";
    let foreign = "tofu_live_foreign_desktop_fixture";
    let admin = "tofu_live_desktop_owner_fixture";
    let db_dir = {
        let foreign_db = IsolatedTofuDb::open_or_init_for_owner(root.join("db"), OWNER_ID + 1);
        let foreign_client = foreign_db.client();
        foreign_client
            .command(
                "credential.create",
                json!({
                    "owner_user_id": OWNER_ID + 1, "tenant_id": "",
                    "credential_id": "foreign-desktop-credential", "name": "foreign-desktop-credential",
                    "prefix": "tofu_live_", "scopes": json!(["agents:bridge"]),
                    "rate_limit_rpm": 0, "rate_limit_tpd": 0,
                    "created_at": now_unix_ms() as f64 / 1000.0,
                    "secret_hash": format!("{:x}", sha2::Sha256::digest(foreign)),
                })
                .as_object(),
                Some("foreign-desktop-credential"),
                None,
            )
            .unwrap();
        drop(foreign_client);
        foreign_db.shutdown()
    };
    let db = IsolatedTofuDb::open_or_init(db_dir);
    db.write_storage_config(&storage);
    let client = db.client();
    for (owner, key, bearer, scopes) in [
        (OWNER_ID, credential, token, json!(["agents:bridge"])),
        (
            OWNER_ID,
            "old-desktop-credential",
            stale,
            json!(["agents:bridge"]),
        ),
        (OWNER_ID, "desktop-owner", admin, json!(["admin"])),
    ] {
        client.command("credential.create", json!({
            "owner_user_id":owner,"tenant_id":"","credential_id":key,"name":key,
            "prefix":"tofu_live_","scopes":scopes,"rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(bearer)),
        }).as_object(), Some(key), None).unwrap();
    }
    let foreign_credential = client
        .query(
            "credential.validate",
            json!({
                "secret_hash":format!("{:x}", sha2::Sha256::digest(foreign)),
                "now":now_unix_ms() as f64 / 1000.0
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(foreign_credential["owner_user_id"], OWNER_ID + 1);
    let fingerprint_for = |key| {
        let digest = format!(
            "{:X}",
            sha2::Sha256::digest(format!("tofu-node-fingerprint/v1\0{node_id}\0{key}"))
        );
        format!("{}-{}", &digest[..4], &digest[4..8])
    };
    let fingerprint = fingerprint_for(credential);
    client.command("record.put", json!({
        "namespace":"desktop.node.v1","key":format!("{OWNER_ID}:{node_id}"),"user_id":OWNER_ID,"expected_version":0,
        "value":{
            "version":1,"owner":OWNER_ID,"nodeId":node_id,"state":"pending","credentialId":credential,
            "fingerprint":fingerprint,"name":"Pending GPU","platform":"linux","kind":"server","origin":"pairing",
            "pairedAt":now_unix_ms() as f64 / 1000.0,"confirmedAt":null,"replacement":null,
            "conflict":null,"predecessor":null
        }
    }).as_object(), Some("pending-node-fixture"), None).unwrap();
    let app = ComposedHttp::start(&root, &storage);
    let poll = json!({"agent":{
        "agent_id":node_id,"protocol_version":3,"execution_slots":1,"active_command_ids":[],
        "protocol_features":{"resource_manifest":1}
    }});
    let poll_with = |node_token, frame, statuses: &[u16]| {
        app.request_with_auth(
            "POST",
            "/api/desktop/poll",
            &format!("X-Bridge-Secret: {node_token}"),
            Some(frame),
            statuses,
        )
    };
    let pending = poll_with(token, poll.clone(), &[200]);
    assert_eq!(pending["protocol_version"], 3);
    assert!(pending["server_time"].as_f64().unwrap() > 0.0);
    assert_eq!(pending["commands"], json!([]));
    assert_eq!(
        pending["node"],
        json!({"state":"pending_confirmation","fingerprint":fingerprint})
    );
    let mut bare = poll.clone();
    bare["agent"]
        .as_object_mut()
        .unwrap()
        .remove("protocol_features");
    assert_eq!(poll_with(token, bare, &[200])["node"], pending["node"]);
    for wrong in [stale, foreign, admin] {
        let response = poll_with(wrong, poll.clone(), &[200, 401, 403, 503]);
        assert!(response.get("node").is_none(), "{response}");
        assert!(!response.to_string().contains(&fingerprint));
    }
    app.request(
        "POST",
        &format!("/api/v4/desktop/nodes/{node_id}/confirm"),
        admin,
        Some(json!({"name":"Confirmed GPU"})),
        200,
    );
    let active = poll_with(token, poll.clone(), &[200]);
    assert!(active.get("node").is_none());
    assert_eq!(active["protocol_version"], 3);
    assert_eq!(active["commands"], json!([]));
    assert_eq!(active["manifest_resync_required"], true);
    let node_key = format!("{OWNER_ID}:{node_id}");
    let row = client
        .query(
            "record.get",
            json!({
                "namespace":"desktop.node.v1","key":node_key,"user_id":OWNER_ID,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let replacement_fingerprint = fingerprint_for("old-desktop-credential");
    let mut node = row["value"].clone();
    node["replacement"] = json!({
        "credentialId":"old-desktop-credential","fingerprint":replacement_fingerprint,
        "pairedAt":now_unix_ms() as f64 / 1000.0,"name":"Replacement GPU","platform":"linux","kind":"server"
    });
    client.command("record.put", json!({
        "namespace":"desktop.node.v1","key":node_key,"user_id":OWNER_ID,"expected_version":row["version"],
        "value":node
    }).as_object(), Some("pending-replacement-fixture"), None).unwrap();
    let replacement = poll_with(stale, poll.clone(), &[200]);
    assert_eq!(
        replacement["node"],
        json!({"state":"pending_confirmation","fingerprint":replacement_fingerprint})
    );
    assert_eq!(replacement["commands"], json!([]));
    let current = poll_with(token, poll, &[200]);
    assert!(current.get("node").is_none());
    assert!(!current.to_string().contains(&replacement_fingerprint));
    drop(app);
    drop(client);
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_durable_orchestration_negotiates_resident_and_replays_after_api_reopen() {
    let root = unique_test_dir("http-durable-orchestration-role");
    let storage = root.join("storage.json");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    db.write_storage_config(&storage);
    let client = db.client();
    let token = "tofu_live_durable_orchestration_test_owner";
    let tenant_token = "tofu_live_durable_orchestration_test_tenant";
    for (id, label, key) in [
        ("dur-owner", "", token),
        ("dur-tenant", "elsewhere", tenant_token),
    ] {
        client.command("credential.create", json!({
            "owner_user_id":OWNER_ID,"tenant_id":label,"credential_id":id,"name":id,
            "prefix":"tofu_live_","scopes":["chat","tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(key)),
        }).as_object(), Some(id), None).unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let (entered, wait) = mpsc::channel();
    let (release, finish) = mpsc::channel();
    let finish = Mutex::new(finish);
    let provider = MockHttpServer::start(move |mut socket| {
        observed.fetch_add(1, Ordering::SeqCst);
        let request = read_http_post_json(&mut socket);
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert!(request["tools"].is_null() || request["tools"] == json!([]));
        let prompt = request["messages"][1]["content"].as_str().unwrap();
        entered.send(prompt.to_owned()).unwrap();
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        if prompt.ends_with("Stopped draft") {
            let _ = finish.lock().unwrap().recv_timeout(WATCHDOG);
        } else {
            sse_chunk(&mut socket, &sse_text("From the resident model")).unwrap();
            let _ = finish.lock().unwrap().recv_timeout(WATCHDOG);
            sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n").unwrap();
        }
        let _ = sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n"));
        let _ = socket.write_all(b"0\r\n\r\n");
    });
    let release = release;
    seed_orchestration_role_model_route(&client, &data, &provider.base_url());
    let state = root.join("resident.json");
    let child = ResidentChild::spawn_with_state(
        &storage,
        &data,
        &root.join("control.json"),
        "",
        "http-durable-role",
        root.join("engine.stderr"),
        Some(&state),
    );
    let endpoint = ControlEndpoint::from_current_service_state(&state).unwrap();
    let foreign_health =
        CommandControlClient::call(&endpoint, "health", "", OWNER_ID + 1, json!({}), None).unwrap();
    assert!(foreign_health["durableJobs"].is_null());
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    let start_path = "/api/v4/orchestrations/tasks";
    let definition = json!({
        "name":"Summarize a draft",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"summarize","type":"role","role":"general",
             "params":{"objective":"Summarize the draft","model_override":"gpt-4.1","tools":[]}},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"summarize"},{"from":"summarize","to":"stop"}]
    });
    let start = |app: &ComposedHttp, input: &str| {
        let response = app.request(
            "POST",
            start_path,
            token,
            Some(json!({"definition":definition,"input":input})),
            201,
        );
        response["data"]["start"]["id"].as_str().unwrap().to_owned()
    };
    let mut unsupported = definition.clone();
    unsupported["nodes"][1]["params"]["tools"] = json!(["write_file"]);
    app.request(
        "POST",
        start_path,
        token,
        Some(json!({"definition":unsupported,"input":"No effect"})),
        501,
    );
    app.request(
        "POST",
        start_path,
        tenant_token,
        Some(json!({"definition":definition,"input":"Foreign tenant"})),
        501,
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let id = start(&app, "Durable draft");
    assert!(wait
        .recv_timeout(WATCHDOG)
        .unwrap()
        .ends_with("Durable draft"));
    drop(app);
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    let events_url = format!("{start_path}/{id}/events");
    let progress = wait_until("persisted live step delta after reopening the API", || {
        let response = app.request("GET", &events_url, token, None, 200);
        let events = response["data"]["events"].as_array()?;
        assert_eq!(response["data"]["status"], "running");
        events
            .iter()
            .any(|event| {
                event["type"] == "step_delta" && event["chunk"] == "From the resident model"
            })
            .then(|| response["data"]["next_cursor"].as_u64().unwrap())
    });
    release.send(()).unwrap();

    let data = wait_until("public durability and usage", || {
        let event_response = app.request("GET", &events_url, token, None, 200);
        let events = &event_response["data"];
        (events["done"] == true).then(|| events.clone())
    });
    assert_eq!(data["status"], "done");
    let events = data["events"].as_array().unwrap();
    let step = events
        .iter()
        .find(|event| event["type"] == "step_complete")
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "step_delta")
            .count(),
        1
    );
    let remainder = app.request(
        "GET",
        &format!("{events_url}?cursor={progress}"),
        token,
        None,
        200,
    );
    let tail = remainder["data"]["events"].as_array().unwrap();
    assert!(tail.iter().all(|event| event["type"] != "step_delta"));
    assert!(tail.iter().any(|event| event["type"] == "flow_complete"));
    assert_eq!(step["output"], "From the resident model");
    assert_eq!(step["outputProjection"]["usage"]["total_tokens"], 16);
    let cursor = data["next_cursor"].as_u64().unwrap();
    let next = app.request(
        "GET",
        &format!("{events_url}?cursor={cursor}"),
        token,
        None,
        200,
    );
    assert_eq!(next["data"]["events"], json!([]));
    app.request("GET", &events_url, tenant_token, None, 404);
    app.request(
        "GET",
        &format!("/api/v4/tasks/orchestration-role%3A{id}/events"),
        token,
        None,
        404,
    );
    app.request(
        "POST",
        &format!("{start_path}/{id}/abort"),
        token,
        None,
        409,
    );

    let stopped = start(&app, "Stopped draft");
    assert!(wait
        .recv_timeout(WATCHDOG)
        .unwrap()
        .ends_with("Stopped draft"));
    let stop = format!("{start_path}/{stopped}/abort");
    app.request("POST", &stop, tenant_token, None, 404);
    let abort = app.request("POST", &stop, token, None, 200);
    assert_eq!(abort["ok"], true);
    release.send(()).unwrap();
    wait_until("public abort settlement", || {
        let document = app.request(
            "GET",
            &format!("{start_path}/{stopped}/events"),
            token,
            None,
            200,
        );
        (document["data"]["status"] == "aborted").then_some(())
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    drop(app);
    child.terminate_and_expect_clean_exit();
    drop(provider);
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_tofudb_resume_recovers_one_interrupted_control_run() {
    public_resume_recovers_one_interrupted_control_run(false);
}

#[test]
fn public_tofudb_resolves_one_durable_human_gate() {
    public_resolves_one_durable_human_gate(false);
}

#[test]
fn public_sqlite_resolves_one_durable_human_gate() {
    public_resolves_one_durable_human_gate(true);
}

#[test]
fn public_tofudb_starts_and_closes_a_durable_human_gate() {
    public_starts_and_closes_a_durable_human_gate(false);
}

#[test]
fn public_sqlite_starts_and_closes_a_durable_human_gate() {
    public_starts_and_closes_a_durable_human_gate(true);
}

fn public_starts_and_closes_a_durable_human_gate(sqlite: bool) {
    let root = unique_test_dir("public-native-human-gate-start");
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let token = "tofu_live_native_human_start_fixture_owner";
    let credential = json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"native-human-start",
        "name":"human start","prefix":"tofu_live_","scopes":["chat","tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,
        "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
    });
    if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
            .command(
                "credential.create",
                credential.as_object(),
                Some("native-human-start"),
                None,
            )
            .unwrap();
    } else if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "native-human-start",
            credential,
        );
    }
    let app = ComposedHttp::start_with_resident(&root, &storage, None);
    let tasks = "/api/v4/orchestrations/tasks";
    let launch = json!({"definition":{
        "name":"Owner handoff","nodes":[
            {"id":"start","type":"control","kind":"start","params":{"seed":"Original seed"}},
            {"id":"gate","type":"control","kind":"human","name":"Review","params":{"mode":"input","prompt":"Your recommendation?"}},
            {"id":"end","type":"control","kind":"stop"}
        ],"edges":[{"from":"start","to":"gate"},{"from":"gate","to":"end"}]
    }});
    {
        use tofu_orchestration::engine_runtime::prepare_human_gate_continuation;

        let id = "redacted-human-start";
        let secret = "fixture_only_nonproduction_provider_token_47";
        let input = format!("Draft contains {secret}");
        let opening = prepare_human_gate_continuation(&launch["definition"], &input)
            .unwrap()
            .open(id, &input, now_unix_ms() as f64 / 1000.0)
            .unwrap();
        let client = if let Some(db) = &db {
            db.client()
        } else {
            sidecar.as_ref().unwrap().client(&storage)
        };
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::build([(
            "fixture provider",
            Some(secret),
        )])));
        let staged = json!({"run_id":id,"user_id":OWNER_ID,"input":input,
            "native_human_gate_open":{"definition":opening.definition,"events":opening.events}});
        let error = client
            .command(
                "orchestration.run.create",
                staged.as_object(),
                Some(id),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_protocol_error");
        app.request("GET", &format!("{tasks}/{id}"), token, None, 404);
    }
    if let Some(sidecar) = &sidecar {
        let write_schema = |sql| {
            sidecar
                .backend
                .command(
                    "test.human_gate_start_fault",
                    "fixture-only",
                    None,
                    &|session| {
                        session.execute(sql, &[])?;
                        Ok(Value::Null)
                    },
                    Instant::now() + WATCHDOG,
                    false,
                    None,
                )
                .unwrap();
        };
        write_schema(concat!(
            "CREATE TRIGGER force_human_gate_start_failure BEFORE INSERT ON orchestration_run_events ",
            "WHEN NEW.type = 'human_request' BEGIN ",
            "SELECT RAISE(ABORT, 'test-only failure opening a human gate'); END",
        ));
        app.request("POST", tasks, token, Some(launch.clone()), 500);
        assert_eq!(
            app.request("GET", tasks, token, None, 200)["data"]["runs"],
            json!([])
        );
        write_schema("DROP TRIGGER force_human_gate_start_failure");
    }
    let created = app.request("POST", tasks, token, Some(launch.clone()), 201);
    let id = created["data"]["start"]["id"].as_str().unwrap();
    let route = format!("{tasks}/{id}");
    assert_eq!(
        app.request("GET", &route, token, None, 200)["data"]["run"]["status"],
        "paused"
    );
    let listed = app.request("GET", tasks, token, None, 200);
    assert_eq!(listed["data"]["runs"][0]["id"], id);
    let event_route = format!("{route}/events");
    let initial = app.request("GET", &event_route, token, None, 200);
    let events = initial["data"]["events"].as_array().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "execution_journal_start",
            "execution_journal_ready",
            "flow_start",
            "execution_effect_started",
            "human_request"
        ]
    );
    let gate = events.last().unwrap();
    assert_eq!(gate["mode"], "input");
    assert_eq!(gate["prompt"], "Your recommendation?");
    let gate_id = gate["request_id"].as_str().unwrap();
    assert!(gate_id.starts_with(&format!("dg.{id}.")));

    let stoppable = app.request("POST", tasks, token, Some(launch.clone()), 201);
    let stop_id = stoppable["data"]["start"]["id"].as_str().unwrap();
    let stop_route = format!("{tasks}/{stop_id}");
    let stop = format!("{stop_route}/abort");
    let stop_events = format!("{stop_route}/events");
    let pending = app.request("GET", &stop_events, token, None, 200);
    let pending = pending["data"]["events"].as_array().unwrap();
    let stopped_gate = pending.last().unwrap()["request_id"].as_str().unwrap();
    if let Some(sidecar) = &sidecar {
        let write_schema = |sql| {
            sidecar
                .backend
                .command(
                    "test.human_gate_stop_fault",
                    "fixture-only",
                    None,
                    &|session| {
                        session.execute(sql, &[])?;
                        Ok(Value::Null)
                    },
                    Instant::now() + WATCHDOG,
                    false,
                    None,
                )
                .unwrap();
        };
        write_schema(concat!(
            "CREATE TRIGGER force_human_gate_stop_failure BEFORE INSERT ON orchestration_run_events ",
            "WHEN NEW.type = 'flow_complete' BEGIN ",
            "SELECT RAISE(ABORT, 'test-only failure completing human Stop'); END",
        ));
        app.request("POST", &stop, token, None, 500);
        let still_waiting = app.request("GET", &stop_events, token, None, 200);
        assert_eq!(still_waiting["data"]["status"], "paused");
        assert_eq!(still_waiting["data"]["events"].as_array().unwrap(), pending);
        write_schema("DROP TRIGGER force_human_gate_stop_failure");
    }
    let stopped = app.request("POST", &stop, token, None, 200);
    assert_eq!(stopped["data"]["mutation"]["reason"], "accepted");
    assert_eq!(stopped["data"]["mutation"]["resource_status"], "aborted");
    assert_eq!(stopped["data"]["mutation"]["resource_terminal"], true);
    app.request("POST", &stop, token, None, 409);
    app.request(
        "POST",
        "/api/v4/orchestrations/run/human-input",
        token,
        Some(json!({"requestId":stopped_gate,"response":"Cannot reopen"})),
        409,
    );
    let stopped = app.request("GET", &stop_events, token, None, 200);
    let stopped_log = stopped["data"]["events"].as_array().unwrap();
    assert_eq!(stopped["data"]["status"], "aborted");
    assert_eq!(stopped_log.len(), 8);
    assert_eq!(stopped_log[5]["decision_answer"], Value::Null);
    assert_eq!(stopped_log[6]["type"], "human_resolved");
    assert_eq!(stopped_log[6]["resolution"], "cancelled");
    assert_eq!(stopped_log[6]["cancelled_by_owner"], true);
    assert!(stopped_log[6].get("continuation_expired").is_none());
    assert_eq!(stopped_log[7]["lifecycle_status"], "aborted");

    let mut approval = launch.clone();
    approval["definition"]["nodes"][1]["params"]["mode"] = json!("approve");
    let approve_stop = app.request("POST", tasks, token, Some(approval.clone()), 201);
    let approve_stop = approve_stop["data"]["start"]["id"].as_str().unwrap();
    app.request(
        "POST",
        &format!("{tasks}/{approve_stop}/abort"),
        token,
        None,
        200,
    );
    let cancelled_approval = app.request(
        "GET",
        &format!("{tasks}/{approve_stop}/events"),
        token,
        None,
        200,
    );
    assert_eq!(
        cancelled_approval["data"]["events"][6]["cancelled_by_owner"],
        true
    );
    assert_eq!(cancelled_approval["data"]["events"][6]["mode"], "approve");
    let approval = app.request("POST", tasks, token, Some(approval), 201);
    let racing_id = approval["data"]["start"]["id"].as_str().unwrap();
    let racing_stop = format!("{tasks}/{racing_id}/abort");
    let racing_events = format!("{tasks}/{racing_id}/events");
    let wait = app.request("GET", &racing_events, token, None, 200);
    let race_gate = wait["data"]["events"].as_array().unwrap().last().unwrap()["request_id"]
        .as_str()
        .unwrap();
    let stop_won = thread::scope(|scope| {
        let answer = scope.spawn(|| {
            app.request_one_of(
                "POST",
                "/api/v4/orchestrations/run/human-approve",
                token,
                Some(json!({"requestId":race_gate,"approved":true})),
                &[200, 409],
            )
        });
        let stop = app.request_one_of("POST", &racing_stop, token, None, &[200, 409]);
        let accepted_stop = stop["data"]["mutation"]["ok"] == true;
        let accepted_answer = answer.join().unwrap()["data"]["mutation"]["ok"] == true;
        assert_ne!(accepted_stop, accepted_answer);
        accepted_stop
    });
    let settled = app.request("GET", &racing_events, token, None, 200);
    assert_eq!(
        settled["data"]["status"],
        if stop_won { "aborted" } else { "done" }
    );
    let log = settled["data"]["events"].as_array().unwrap();
    assert_eq!(log.len(), 8);
    assert_eq!(
        log[6]["resolution"],
        if stop_won { "cancelled" } else { "approved" }
    );

    let mut unsupported = launch;
    unsupported["definition"]["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"role","type":"role","role":"general"}));
    unsupported["definition"]["edges"][1] = json!({"from":"gate","to":"role"});
    unsupported["definition"]["edges"]
        .as_array_mut()
        .unwrap()
        .push(json!({"from":"role","to":"end"}));
    app.request("POST", tasks, token, Some(unsupported), 501);
    drop(app);
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    let reopened_db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let reopened_sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    if let Some(db) = &reopened_db {
        db.write_storage_config(&storage);
    }
    let app = ComposedHttp::start_with_resident(&root, &storage, None);
    let stopped_after_restart = app.request("GET", &stop_events, token, None, 200);
    assert_eq!(
        stopped_after_restart["data"]["events"],
        stopped["data"]["events"]
    );
    app.request("POST", &stop, token, None, 409);
    let after_restart = app.request("GET", &event_route, token, None, 200);
    assert_eq!(
        after_restart["data"]["events"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["request_id"],
        gate_id
    );
    let decision = json!({"requestId":gate_id,"response":"Proceed with the review"});
    for _ in 0..2 {
        let receipt = app.request(
            "POST",
            "/api/v4/orchestrations/run/human-input",
            token,
            Some(decision.clone()),
            200,
        );
        assert_eq!(receipt["data"]["mutation"]["resource_status"], "done");
    }
    let run = app.request("GET", &route, token, None, 200);
    assert_eq!(run["data"]["run"]["status"], "done");
    assert_eq!(
        run["data"]["run"]["final"],
        "Original seed\n\n[Human input — Review]\nProceed with the review"
    );
    drop(app);
    drop(reopened_sidecar);
    if let Some(db) = reopened_db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}

fn public_resolves_one_durable_human_gate(sqlite: bool) {
    use tofu_orchestration::journal::{fingerprint, format_identity};
    use tofu_orchestration::recovery_runtime::{build_begin_events, build_human_request};

    let root = unique_test_dir("public-durable-human-gate");
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let issue = |operation: &str, id: &str, payload: Value| {
        if let Some(sidecar) = &sidecar {
            sqlite_fixture_command(&sidecar.backend, operation, id, payload);
        } else {
            client
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap();
        }
    };
    let token = "tofu_live_durable_human_fixture_owner";
    issue(
        "credential.create",
        "durable-human-fixture",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"durable-human-fixture",
            "name":"durable human","prefix":"tofu_live_","scopes":["chat","tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
        }),
    );
    let seed_gate = |id: &str, mode: &str, extra_effect: bool, resident: bool, expired: bool| {
        let gate = json!({"id":"review","type":"control","kind":"human","name":"Reviewer",
            "params":{"mode":mode,"prompt":"Review this note","timeout_sec":300},"pos":{"x":1,"y":0}});
        let mut definition = json!({
            "name":"Review graph","nodes":[
                {"id":"start","type":"control","kind":"start","pos":{"x":0,"y":0}},
                gate,
                {"id":"stop","type":"control","kind":"stop","pos":{"x":2,"y":0}}
            ],"edges":[{"from":"start","to":"review"},{"from":"review","to":"stop"}]
        });
        if resident {
            definition["nodes"].as_array_mut().unwrap().push(json!({
                "id":"role","type":"role","role":"general","pos":{"x":3,"y":0}
            }));
            definition["edges"][1] = json!({"from":"review","to":"role"});
            definition["edges"]
                .as_array_mut()
                .unwrap()
                .push(json!({"from":"role","to":"stop"}));
        }
        let original = "Draft note";
        let key = format_identity("root", "human", "review", 0, 1);
        let digest = fingerprint(&json!([gate, original]));
        let deadline_base = if expired {
            1.0
        } else {
            now_unix_ms() as f64 / 1000.0
        };
        let request = build_human_request(id, &key, &gate, original, &digest, deadline_base);
        issue(
            "orchestration.run.create",
            &format!("create:{id}"),
            json!({
                "run_id":id,"user_id":OWNER_ID,"name":"Review graph","definition":definition,"input":original,"created_by":"tasks"
            }),
        );
        let opening = build_begin_events(
            &definition,
            original,
            &serde_json::Map::new(),
            "",
            false,
            None,
        );
        let mut events = opening.as_array().unwrap().clone();
        events.push(json!({"type":"flow_start","name":"Review graph","nodes":definition["nodes"].as_array().unwrap().len()}));
        if extra_effect {
            events.push(json!({"type":"execution_effect_started","kind":"agent","key":"unknown","input_hash":"unsettled"}));
        }
        events.push(
            json!({"type":"execution_effect_started","kind":"human","key":key,"input_hash":digest}),
        );
        let next = events.len() + 1;
        for (index, event) in events.into_iter().enumerate() {
            issue(
                "orchestration.event.append",
                &format!("event:{id}:{index}"),
                json!({
                    "run_id":id,"user_id":OWNER_ID,"sequence":index+1,"event":event
                }),
            );
        }
        issue(
            "orchestration.event.project",
            &format!("pause:{id}"),
            json!({
                "run_id":id,"user_id":OWNER_ID,"sequence":next,"status":"paused","event":request
            }),
        );
        request["request_id"].as_str().unwrap().to_owned()
    };
    let approve = seed_gate("approve-run", "approve", false, false, false);
    let input = seed_gate("input-run", "input", false, false, false);
    let reject = seed_gate("reject-run", "approve", false, false, false);
    let expired = seed_gate("expired-run", "approve", false, false, true);
    seed_gate("expire-with-stop", "approve", false, false, true);
    let detail_expiry = seed_gate("expire-on-detail", "approve", false, false, true);
    seed_gate("expire-on-events", "approve", false, false, true);
    seed_gate("expire-on-list", "approve", false, false, true);
    let racing = seed_gate("expire-race", "approve", false, false, true);
    seed_gate("expired-foreign-effect", "approve", true, false, true);
    seed_gate("unexpired-wait", "approve", false, false, false);
    let legacy_expiry = seed_gate("legacy-expiry", "approve", false, false, true);
    let premature = seed_gate("legacy-expiry-premature", "approve", false, false, false);
    seed_gate("legacy-expiry-mismatch", "approve", false, false, true);
    for (id, gate) in [
        ("legacy-expiry", legacy_expiry.as_str()),
        ("legacy-expiry-premature", premature.as_str()),
        ("legacy-expiry-mismatch", legacy_expiry.as_str()),
    ] {
        issue(
            "orchestration.event.project",
            &format!("legacy-marker:{id}"),
            json!({
                "run_id":id,"user_id":OWNER_ID,"sequence":6,"status":"paused","event":{
                    "type":"human_resolved","request_id":gate,"node_id":"review","mode":"approve",
                    "resolution":"cancelled","continuation_expired":true
                }
            }),
        );
    }
    let unresolved = seed_gate("foreign-effect-run", "approve", true, false, false);
    let model = seed_gate("model-after-gate", "approve", false, true, false);
    let app = ComposedHttp::start_with_resident(&root, &storage, None);
    let approval_path = "/api/v4/orchestrations/run/human-approve";
    let input_path = "/api/v4/orchestrations/run/human-input";
    let resolve = |path, id, field: &str, value, status| {
        let mut body = json!({"requestId":id});
        body[field] = value;
        app.request("POST", path, token, Some(body), status)
    };
    if let Some(sidecar) = &sidecar {
        let write_schema = |sql| {
            sidecar
                .backend
                .command(
                    "test.human_gate_fault",
                    "fixture-only",
                    None,
                    &|session| {
                        session.execute(sql, &[])?;
                        Ok(Value::Null)
                    },
                    Instant::now() + WATCHDOG,
                    false,
                    None,
                )
                .unwrap();
        };
        write_schema(concat!(
            "CREATE TRIGGER force_human_gate_failure BEFORE INSERT ON orchestration_run_events ",
            "WHEN NEW.type = 'human_resolved' BEGIN ",
            "SELECT RAISE(ABORT, 'test-only failure closing a human gate'); END",
        ));
        resolve(approval_path, &approve, "approved", json!(true), 500);
        app.request(
            "GET",
            "/api/v4/orchestrations/tasks/expire-on-detail",
            token,
            None,
            500,
        );
        let expiry_scope = json!({"run_id":"expire-on-detail","user_id":OWNER_ID,"tenant_id":""});
        let expiry_page = client
            .query(
                "orchestration.event.page",
                expiry_scope.as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            expiry_page["events"].as_array().unwrap().last().unwrap()["type"],
            "human_request"
        );
        let scope = json!({"run_id":"approve-run","user_id":OWNER_ID,"tenant_id":""});
        let run = client
            .query("orchestration.run.get", scope.as_object(), None, None)
            .unwrap();
        assert_eq!(run["status"], "paused");
        let page = client
            .query("orchestration.event.page", scope.as_object(), None, None)
            .unwrap();
        assert_eq!(
            page["events"].as_array().unwrap().last().unwrap()["type"],
            "human_request"
        );
        write_schema("DROP TRIGGER force_human_gate_failure");
        write_schema(concat!(
            "CREATE TRIGGER force_legacy_expiry_failure BEFORE INSERT ON orchestration_run_events ",
            "WHEN NEW.run_id = 'legacy-expiry' AND NEW.type = 'flow_complete' BEGIN ",
            "SELECT RAISE(ABORT, 'test-only failure finishing a legacy expiry'); END",
        ));
        app.request(
            "GET",
            "/api/v4/orchestrations/tasks/legacy-expiry",
            token,
            None,
            500,
        );
        let scope = json!({"run_id":"legacy-expiry","user_id":OWNER_ID,"tenant_id":""});
        let page = client
            .query("orchestration.event.page", scope.as_object(), None, None)
            .unwrap();
        assert_eq!(page["events"].as_array().unwrap().len(), 6);
        assert_eq!(page["events"][5]["continuation_expired"], true);
        write_schema("DROP TRIGGER force_legacy_expiry_failure");
    }
    thread::scope(|scope| {
        let second = scope.spawn(|| resolve(approval_path, &approve, "approved", json!(true), 200));
        assert_eq!(
            resolve(approval_path, &approve, "approved", json!(true), 200)["data"]["mutation"]
                ["ok"],
            true
        );
        assert_eq!(second.join().unwrap()["data"]["mutation"]["ok"], true);
    });
    resolve(approval_path, &approve, "approved", json!(false), 409);
    resolve(input_path, &input, "response", json!("Accepted note"), 200);
    resolve(approval_path, &reject, "approved", json!(false), 200);
    resolve(approval_path, &expired, "approved", json!(true), 200);
    let tasks = "/api/v4/orchestrations/tasks";
    app.request(
        "POST",
        &format!("{tasks}/expire-with-stop/abort"),
        token,
        None,
        409,
    );
    let expired_stop = app.request(
        "GET",
        &format!("{tasks}/expire-with-stop/events"),
        token,
        None,
        200,
    );
    assert_eq!(expired_stop["data"]["status"], "aborted");
    assert_eq!(
        expired_stop["data"]["events"][6]["continuation_expired"],
        true
    );
    assert!(expired_stop["data"]["events"][6]
        .get("cancelled_by_owner")
        .is_none());
    resolve(approval_path, &legacy_expiry, "approved", json!(true), 409);
    let legacy_path = format!("{tasks}/legacy-expiry");
    let legacy = thread::scope(|scope| {
        let read = scope.spawn(|| app.request("GET", &legacy_path, token, None, 200));
        let page = app.request("GET", &format!("{legacy_path}/events"), token, None, 200);
        let run = read.join().unwrap();
        assert_eq!(run["data"]["run"]["status"], "aborted");
        assert_eq!(run["data"]["run"]["final"], "");
        page
    });
    assert_eq!(legacy["data"]["status"], "aborted");
    let legacy_log = legacy["data"]["events"].as_array().unwrap();
    assert_eq!(legacy_log.len(), 8);
    assert_eq!(legacy_log[5]["continuation_expired"], true);
    assert_eq!(legacy_log[5]["request_id"], legacy_expiry);
    assert_eq!(legacy_log[6]["type"], "execution_effect_completed");
    assert_eq!(legacy_log[6]["decision_answer"], Value::Null);
    assert_eq!(legacy_log[7]["type"], "flow_complete");
    for id in ["legacy-expiry-mismatch", "legacy-expiry-premature"] {
        let page = app.request("GET", &format!("{tasks}/{id}/events"), token, None, 200);
        assert_eq!(page["data"]["status"], "paused");
        assert_eq!(page["data"]["events"].as_array().unwrap().len(), 6);
    }
    let detail = app.request(
        "GET",
        &format!("{tasks}/expire-on-detail"),
        token,
        None,
        200,
    );
    assert_eq!(detail["data"]["run"]["status"], "aborted");
    resolve(approval_path, &detail_expiry, "approved", json!(true), 409);
    let page = app.request(
        "GET",
        &format!("{tasks}/expire-on-events/events?cursor=6"),
        token,
        None,
        200,
    );
    assert_eq!(page["data"]["status"], "aborted");
    assert_eq!(page["data"]["events"][1]["continuation_expired"], true);
    thread::scope(|scope| {
        let answer = scope.spawn(|| {
            app.request_one_of(
                "POST",
                approval_path,
                token,
                Some(json!({"requestId":racing,"approved":true})),
                &[200, 409],
            )
        });
        let page = app.request(
            "GET",
            &format!("{tasks}/expire-race/events"),
            token,
            None,
            200,
        );
        assert_eq!(page["data"]["status"], "aborted");
        let settled: Vec<_> = page["data"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "human_resolved")
            .collect();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0]["resolution"], "cancelled");
        answer.join().unwrap();
    });
    let listing = app.request("GET", tasks, token, None, 200);
    let runs = listing["data"]["runs"].as_array().unwrap();
    for (id, status) in [
        ("expire-on-list", "aborted"),
        ("expired-foreign-effect", "paused"),
        ("unexpired-wait", "paused"),
    ] {
        let row = runs.iter().find(|run| run["id"] == id).unwrap();
        assert_eq!(row["status"], status);
        assert!(row.get("input").is_none());
        assert!(row.get("definition").is_none());
    }
    resolve(approval_path, &unresolved, "approved", json!(true), 409);
    resolve(approval_path, &model, "approved", json!(true), 409);
    for id in ["foreign-effect-run", "model-after-gate"] {
        let scope = json!({"run_id":id,"user_id":OWNER_ID,"tenant_id":""});
        let run = client
            .query("orchestration.run.get", scope.as_object(), None, None)
            .unwrap();
        assert_eq!(run["status"], "paused");
    }
    for (id, status, final_text, resolution) in [
        ("approve-run", "done", "Draft note", "approved"),
        (
            "input-run",
            "done",
            "Draft note\n\n[Human input — Reviewer]\nAccepted note",
            "answered",
        ),
        ("reject-run", "aborted", "Draft note", "rejected"),
        ("expired-run", "aborted", "Draft note", "cancelled"),
    ] {
        let path = format!("/api/v4/orchestrations/tasks/{id}");
        let result = app.request("GET", &path, token, None, 200);
        assert_eq!(result["data"]["run"]["status"], status);
        assert_eq!(result["data"]["run"]["final"], final_text);
        let log = app.request("GET", &format!("{path}/events"), token, None, 200);
        let events = log["data"]["events"].as_array().unwrap();
        let resolutions: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "human_resolved")
            .collect();
        assert_eq!(resolutions.len(), 1);
        assert_eq!(resolutions[0]["resolution"], resolution);
        assert_eq!(events.last().unwrap()["type"], "flow_complete");
    }
    drop(app);
    drop(client);
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    let reopened_db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let reopened_sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    if let Some(db) = &reopened_db {
        db.write_storage_config(&storage);
    }
    let reopened = ComposedHttp::start_with_resident(&root, &storage, None);
    let settled = reopened.request("GET", &format!("{legacy_path}/events"), token, None, 200);
    assert_eq!(settled["data"]["events"], legacy["data"]["events"]);
    let page = reopened.request(
        "GET",
        &format!("{tasks}/expire-on-detail/events"),
        token,
        None,
        200,
    );
    let events = page["data"]["events"].as_array().unwrap();
    assert_eq!(page["data"]["status"], "aborted");
    assert_eq!(
        events
            .iter()
            .filter(|event| event["continuation_expired"] == true)
            .count(),
        1
    );
    assert_eq!(events[5]["decision_answer"], Value::Null);
    let replay = reopened.request(
        "POST",
        approval_path,
        token,
        Some(json!({
            "requestId":approve,"approved":true
        })),
        200,
    );
    assert_eq!(replay["data"]["mutation"]["resource_status"], "done");
    drop(reopened);
    drop(reopened_sidecar);
    if let Some(db) = reopened_db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_sqlite_resume_recovers_one_interrupted_control_run() {
    public_resume_recovers_one_interrupted_control_run(true);
}

fn public_resume_recovers_one_interrupted_control_run(sqlite: bool) {
    use tofu_orchestration::recovery_runtime::{build_begin_events, recovery_run_id};

    let root = unique_test_dir("public-control-orchestration-recovery");
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let issue = |operation: &str, id: &str, body: Value| {
        if let Some(sidecar) = &sidecar {
            sqlite_fixture_command(&sidecar.backend, operation, id, body)
        } else {
            client
                .command(operation, body.as_object(), Some(id), None)
                .unwrap();
        }
    };
    let token = "tofu_live_public_control_recovery_owner";
    issue(
        "credential.create",
        "control-recovery-owner",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"control-recovery-owner","name":"control recovery",
            "prefix":"tofu_live_","scopes":["chat","tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
        }),
    );
    let source = "interrupted-control-run";
    let invalid = "interrupted-mismatched-journal";
    let unknown = "interrupted-with-unresolved-effect";
    let claimed = "interrupted-claimed-without-successor";
    let model = "interrupted-model-run";
    let human = "interrupted-human-request";
    let definition = json!({
        "name":"Interrupted deterministic graph",
        "nodes":[
            {"id":"start","type":"control","kind":"start","params":{"seed":"Recovered seed"}},
            {"id":"checkpoint","type":"control","kind":"barrier"},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"checkpoint"},{"from":"checkpoint","to":"stop"}]
    });
    for id in [source, invalid, unknown, claimed, model, human] {
        let mut shape = definition.clone();
        if id == model {
            shape["nodes"][1] = json!({"id":"checkpoint","type":"role","role":"general",
                "params":{"model_override":"gpt-4.1","tools":[]}});
        }
        for (index, node) in shape["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
        {
            node["pos"] = json!({"x":index,"y":0});
        }
        issue(
            "orchestration.run.create",
            &format!("create-{id}"),
            json!({
                "run_id":id,"user_id":OWNER_ID,"orch_id":"durable-control-flow",
                "name":"Interrupted deterministic graph","definition":shape,"input":"","created_by":"tasks",
            }),
        );
        let mut opening = build_begin_events(&shape, "", &serde_json::Map::new(), "", false, None);
        if id == invalid {
            opening[0]["input_hash"] = json!("mismatched history");
        }
        let mut events = opening.as_array().unwrap().clone();
        events
            .push(json!({"type":"flow_start","name":"Interrupted deterministic graph","nodes":3}));
        if id == unknown {
            events.push(json!({"type":"execution_effect_started","key":"unproved","kind":"agent","input_hash":"unproved"}));
        } else if id == claimed {
            events.push(
                json!({"type":"execution_recovery_claim","successor_run_id":recovery_run_id(id)}),
            );
        } else if id == human {
            events.push(json!({
                "type":"human_request","node_id":"checkpoint","mode":"approve","request_id":"dg.fixture"
            }));
        }
        for (offset, event) in events.into_iter().enumerate() {
            issue(
                "orchestration.event.append",
                &format!("event-{id}-{offset}"),
                json!({
                    "run_id":id,"user_id":OWNER_ID,"sequence":offset+1,"event":event,
                }),
            );
        }
    }
    issue(
        "orchestration.run.retire_interrupted",
        "retire-control-recovery",
        json!({
            "user_id":OWNER_ID,"error":{"kind":"worker_lost","source":"orchestration.startup_recovery",
                "message":"The worker exited before finishing."},
        }),
    );

    let path = "/api/v4/orchestrations/tasks";
    let launch = format!("{path}/{source}/resume");
    let app = ComposedHttp::start_with_resident(&root, &storage, None);
    let interrupted = app.request("GET", &format!("{path}/{source}"), token, None, 200);
    assert_eq!(interrupted["data"]["run"]["error"]["kind"], "worker_lost");
    let successor = recovery_run_id(source);
    if let Some(sidecar) = &sidecar {
        let write_schema = |sql| {
            sidecar
                .backend
                .command(
                    "test.recovery_claim_fault",
                    "fixture-only",
                    None,
                    &|session| {
                        session.execute(sql, &[])?;
                        Ok(Value::Null)
                    },
                    Instant::now() + WATCHDOG,
                    false,
                    None,
                )
                .unwrap();
        };
        write_schema(concat!(
            "CREATE TRIGGER force_recovery_claim_failure BEFORE INSERT ON orchestration_run_events ",
            "WHEN NEW.type = 'execution_recovery_claim' BEGIN ",
            "SELECT RAISE(ABORT, 'test-only failure writing recovery claim'); END",
        ));
        app.request("POST", &launch, token, None, 500);
        app.request("GET", &format!("{path}/{successor}"), token, None, 404);
        write_schema("DROP TRIGGER force_recovery_claim_failure");
    }
    let (first, repeat) = thread::scope(|scope| {
        let concurrent = scope.spawn(|| app.request("POST", &launch, token, None, 200));
        let first = app.request("POST", &launch, token, None, 200);
        (first, concurrent.join().unwrap())
    });
    for recovered in [first, repeat] {
        assert_eq!(recovered["data"]["run"]["id"], successor);
        assert_eq!(recovered["data"]["run"]["final"], "Recovered seed");
        assert_eq!(recovered["data"]["run"]["status"], "done");
        assert_eq!(
            recovered["data"]["run"]["definition"],
            interrupted["data"]["run"]["definition"]
        );
    }
    for (denied, code) in [
        (invalid, "conflict"),
        (unknown, "conflict"),
        (claimed, "conflict"),
        (human, "conflict"),
        (model, "orchestration_runtime_unavailable"),
    ] {
        let problem = app.request("POST", &format!("{path}/{denied}/resume"), token, None, 409);
        assert_eq!(problem["code"], code);
        app.request(
            "GET",
            &format!("{path}/{}", recovery_run_id(denied)),
            token,
            None,
            404,
        );
    }
    drop(app);
    drop(client);
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    let reopened_db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let reopened_sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    if let Some(db) = &reopened_db {
        db.write_storage_config(&storage);
    }
    let app = ComposedHttp::start_with_resident(&root, &storage, None);
    let reloaded = app.request("POST", &launch, token, None, 200);
    assert_eq!(reloaded["data"]["run"]["id"], successor);
    let source_log = app.request("GET", &format!("{path}/{source}/events"), token, None, 200);
    let source_events = source_log["data"]["events"].as_array().unwrap();
    let claims = source_events
        .iter()
        .filter(|event| event["type"] == "execution_recovery_claim")
        .collect::<Vec<_>>();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0]["successor_run_id"], successor);
    let replay = app.request(
        "GET",
        &format!("{path}/{successor}/events"),
        token,
        None,
        200,
    );
    let events = replay["data"]["events"].as_array().unwrap();
    assert_eq!(events[0]["parent_run_id"], source);
    assert_eq!(events.last().unwrap()["type"], "flow_complete");
    drop(app);
    drop(reopened_sidecar);
    if let Some(db) = reopened_db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_tofudb_checklist_tool_role_preserves_effects_after_stop_and_reopen() {
    public_checklist_tool_role_preserves_effects_after_stop_and_reopen(false, false);
}

#[test]
fn public_sqlite_checklist_tool_role_preserves_effects_after_stop_and_reopen() {
    public_checklist_tool_role_preserves_effects_after_stop_and_reopen(true, false);
}

#[test]
fn public_tofudb_first_edge_checklist_tool_role_resumes_without_reexecution() {
    public_checklist_tool_role_preserves_effects_after_stop_and_reopen(false, true);
}

#[test]
fn public_sqlite_first_edge_checklist_tool_role_resumes_without_reexecution() {
    public_checklist_tool_role_preserves_effects_after_stop_and_reopen(true, true);
}

fn public_checklist_tool_role_preserves_effects_after_stop_and_reopen(
    sqlite: bool,
    branched: bool,
) {
    let root = unique_test_dir("public-orchestration-checklist");
    let storage = root.join("storage.json");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let state = root.join("resident.json");
    let control = root.join("control.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let mut sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let mut client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let token = "tofu_live_orchestration_checklist_test_owner";
    let key = json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"checklist-owner","name":"checklist-owner",
        "prefix":"tofu_live_","scopes":["chat","tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,
        "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "checklist-owner",
            key,
        );
    } else {
        client
            .command(
                "credential.create",
                key.as_object(),
                Some("checklist-owner"),
                None,
            )
            .unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let (entered_second, wait_second) = mpsc::channel();
    let (release, finish) = mpsc::channel();
    let finish = Mutex::new(finish);
    let checklist =
        json!({"items":[{"content":"Verify the task-scoped effect","status":"pending"}]});
    let provider = MockHttpServer::start(move |mut socket| {
        observed.fetch_add(1, Ordering::SeqCst);
        let body = read_http_post_json(&mut socket);
        assert_eq!(body["model"], "gpt-4.1-wire-routed");
        let messages = body["messages"].as_array().unwrap();
        let user = messages
            .iter()
            .find(|message| message["role"] == "user")
            .unwrap();
        let scenario = user["content"].as_str().unwrap();
        let ungranted = scenario.ends_with("ungranted");
        let names = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(
            !scenario.contains("Do not take the alternate branch"),
            "{scenario}"
        );
        let finish_round = |reason| {
            sse_finish(reason)
                + "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n"
                + "data: [DONE]\n\n"
        };
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        if names.is_empty() {
            assert!(
                branched && scenario.contains("Prepare branch context"),
                "{scenario}"
            );
            sse_chunk(&mut socket, &sse_text("Durable predecessor output")).unwrap();
            sse_chunk(&mut socket, &finish_round("stop")).unwrap();
        } else if let Some(tool) = messages.iter().find(|message| message["role"] == "tool") {
            assert_eq!(names, ["todo_write"]);
            assert_eq!(tool["tool_call_id"], "checklist-call");
            let content = tool["content"].as_str().unwrap();
            if ungranted {
                assert!(
                    content.contains("outside the accepted role checklist scope"),
                    "{content}"
                );
            } else {
                let actual: Value = serde_json::from_str(content).unwrap();
                assert_eq!(
                    actual,
                    json!({"ok":true,"count":1,"items":checklist["items"]})
                );
            }
            entered_second.send(scenario.to_owned()).unwrap();
            if !scenario.ends_with("normal") && !ungranted {
                let _ = finish.lock().unwrap().recv_timeout(WATCHDOG);
                return;
            }
            sse_chunk(&mut socket, &sse_text("Checklist applied by the worker")).unwrap();
            sse_chunk(&mut socket, &finish_round("stop")).unwrap();
        } else {
            assert_eq!(names, ["todo_write"]);
            if branched {
                assert!(
                    scenario.contains("Durable predecessor output"),
                    "{scenario}"
                );
            }
            let sse = if ungranted {
                sse_tool_call("checklist-call", "todo_list", "{}")
            } else {
                sse_tool_call("checklist-call", "todo_write", &checklist.to_string())
            };
            sse_chunk(&mut socket, &(sse + &finish_round("tool_calls"))).unwrap();
        }
        let _ = socket.write_all(b"0\r\n\r\n");
    });
    if let Some(sidecar) = &sidecar {
        seed_sql_fixture_model_route(&sidecar.backend, &data, &provider.base_url());
    } else {
        seed_orchestration_role_model_route(&client, &data, &provider.base_url());
    }
    let spawn = |name: &str| {
        ResidentChild::spawn_with_state(
            &storage,
            &data,
            &control,
            "",
            name,
            root.join(format!("{name}.stderr")),
            Some(&state),
        )
    };
    let child = spawn("role-checklist-original");
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    let path = "/api/v4/orchestrations/tasks";
    let definition = |tools: Value| {
        let mut graph = json!({
        "name":"Apply role-local checklist",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"checklist","type":"role","role":"general","params":{
                "objective":"Update the task checklist.","model_override":"gpt-4.1","tools":tools
            }},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"checklist"},{"from":"checklist","to":"stop"}],
        });
        if branched {
            graph["nodes"][1]["params"]["io"] = json!({
                "inputs":[{"name":"predecessor","type":"text","from":"draft.text"},
                    {"name":"scenario","type":"text","from":"start"}],
            });
            graph["nodes"].as_array_mut().unwrap().extend([
                json!({"id":"branch","type":"control","kind":"branch","params":{"classifier":null}}),
                json!({"id":"draft","type":"role","role":"general","params":{
                    "objective":"Prepare branch context","model_override":"gpt-4.1","tools":[]
                }}),
                json!({"id":"alternate","type":"role","role":"general","params":{
                    "objective":"Do not take the alternate branch","model_override":"gpt-4.1","tools":["todo_write"]
                }}),
            ]);
            graph["edges"] = json!([
                {"from":"start","to":"draft"},{"from":"draft","to":"branch"},
                {"from":"branch","to":"checklist"},{"from":"branch","to":"alternate"},
                {"from":"checklist","to":"stop"},{"from":"alternate","to":"stop"},
            ]);
        }
        graph
    };
    app.request(
        "POST",
        path,
        token,
        Some(json!({"definition":definition(json!(["run_command"]))})),
        501,
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let start = |app: &ComposedHttp, scenario: &str| {
        let launch = app.request(
            "POST",
            path,
            token,
            Some(json!({
                "definition":definition(json!(["todo_write"])),"input":scenario,
            })),
            201,
        );
        let id = launch["data"]["start"]["id"].as_str().unwrap().to_owned();
        assert!(wait_second
            .recv_timeout(WATCHDOG)
            .unwrap()
            .ends_with(scenario));
        id
    };
    let settle = |app: &ComposedHttp, id: &str, status: &str| {
        wait_until(&format!("checklist role {id} reaches {status}"), || {
            let response = app.request("GET", &format!("{path}/{id}/events"), token, None, 200);
            (response["data"]["status"] == status).then(|| response["data"].clone())
        })
    };
    let assert_effect = |client: &StorageV2Client, id: &str, graph: &Value| {
        let task = tofu_contracts::orchestration_role_chain::task_id(id, usize::from(branched));
        let raw = client
            .query(
                "event.list",
                json!({"task_id":task,"after_sequence":0,"limit":64}).as_object(),
                None,
                None,
            )
            .unwrap();
        let rows = raw.as_array().unwrap();
        let effects = rows
            .iter()
            .filter_map(|row| {
                let event = &row["event"];
                (event["type"] == "tool_effect").then_some(event)
            })
            .collect::<Vec<_>>();
        assert_eq!(effects.len(), 2, "{effects:?}");
        assert_eq!(effects[0]["executionEffect"]["state"], "entered");
        assert_eq!(effects[1]["executionEffect"]["state"], "returned");
        assert_eq!(
            effects[0]["executionEffect"]["operationId"],
            effects[1]["executionEffect"]["operationId"]
        );
        assert_eq!(effects[1]["toolCallId"], "checklist-call");
        let events = graph["events"].as_array().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    event["type"] == "step_tool_event" && event["event"]["type"] == "tool_complete"
                })
                .count(),
            1
        );
        if branched {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event["type"] == "flow_start")
                    .count(),
                1
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event["type"] == "flow_complete")
                    .count(),
                1
            );
            let picks = events
                .iter()
                .enumerate()
                .filter(|(_, event)| event["type"] == "branch_pick")
                .collect::<Vec<_>>();
            assert_eq!(picks.len(), 1);
            let (index, pick) = picks[0];
            assert_eq!(pick["node_id"], "branch");
            assert_eq!(pick["chosen"], "checklist");
            assert_eq!(events[index - 1]["type"], "step_complete");
            assert_eq!(events[index - 1]["node_id"], "draft");
            assert_eq!(events[index - 1]["output"], "Durable predecessor output");
            assert_eq!(events[index + 1]["type"], "step_start");
            assert_eq!(events[index + 1]["node_id"], "checklist");
            assert!(events.iter().all(|event| event["node_id"] != "alternate"));
        }
    };
    let done = start(&app, "normal");
    let graph = settle(&app, &done, "done");
    let completion = graph["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["type"] == "step_complete" && event["node_id"] == "checklist")
        .unwrap();
    assert_eq!(completion["output"], "Checklist applied by the worker");
    assert_eq!(completion["outputProjection"]["usage"]["total_tokens"], 32);
    assert_effect(&client, &done, &graph);
    let stopped = start(&app, "stop");
    app.request("POST", &format!("{path}/{stopped}/abort"), token, None, 200);
    release.send(()).unwrap();
    assert_effect(&client, &stopped, &settle(&app, &stopped, "aborted"));
    if sqlite && branched {
        // Let the Sidecar retire the app's idle capability-probe socket.
        thread::sleep(tofu_sql_authority::server::FRAME_TIMEOUT);
    }
    let interrupted = start(&app, "restart");
    child.sigkill_and_reap();
    release.send(()).unwrap();
    drop(app);
    if sqlite {
        client.close();
        drop(sidecar.take());
        sidecar = Some(SqlSidecar::start(&root, &storage));
        client = sidecar.as_ref().unwrap().client(&storage);
    }
    let replacement = spawn("role-checklist-replacement");
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    let recovered = settle(&app, &interrupted, "error");
    assert_eq!(
        recovered["run"]["error"],
        "The worker stopped after entering the model invocation."
    );
    assert_effect(&client, &interrupted, &recovered);
    assert_eq!(calls.load(Ordering::SeqCst), if branched { 9 } else { 6 });

    // The ordinary Session can send an additional closing round after a
    // refused tool. Keep its provider observations out of the restart proof.
    let ungranted = start(&app, "ungranted");
    let graph = settle(&app, &ungranted, "done");
    assert!(graph["events"].as_array().unwrap().iter().any(|event| {
        event["type"] == "step_tool_event"
            && event["event"]["type"] == "tool_complete"
            && event["event"]["isError"] == true
    }));
    let denied_task =
        tofu_contracts::orchestration_role_chain::task_id(&ungranted, usize::from(branched));
    let denied_replay = client
        .query(
            "event.list",
            json!({
                "task_id":denied_task,"after_sequence":0,"limit":64,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(denied_replay
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["event"]["type"] != "tool_effect"));
    let runs = app.request("GET", path, token, None, 200);
    let runs = runs["data"]["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 4);
    let calls_before_stop = calls.load(Ordering::SeqCst);
    replacement.terminate_and_expect_clean_exit();
    let unavailable = app.request(
        "POST",
        path,
        token,
        Some(json!({
            "definition":definition(json!(["todo_write"])),"input":"no-resident",
        })),
        503,
    );
    assert_eq!(unavailable["code"], "execution_host_unavailable");
    let after = app.request("GET", path, token, None, 200);
    assert_eq!(after["data"]["runs"].as_array().unwrap(), runs);
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_stop);
    drop(app);
    drop(provider);
    drop(client);
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_tofudb_role_chain_preserves_one_run_across_stop_and_worker_recovery() {
    public_role_chain_preserves_one_run_across_stop_and_worker_recovery(false, false);
}

#[test]
fn public_sqlite_role_chain_preserves_one_run_across_stop_and_worker_recovery() {
    public_role_chain_preserves_one_run_across_stop_and_worker_recovery(true, false);
}

#[test]
fn public_tofudb_first_edge_branch_uses_the_selected_path_once() {
    public_role_chain_preserves_one_run_across_stop_and_worker_recovery(false, true);
}

#[test]
fn public_sqlite_first_edge_branch_uses_the_selected_path_once() {
    public_role_chain_preserves_one_run_across_stop_and_worker_recovery(true, true);
}

fn public_role_chain_preserves_one_run_across_stop_and_worker_recovery(sqlite: bool, branch: bool) {
    let root = unique_test_dir("public-durable-role-chain");
    let storage = root.join("storage.json");
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let state = root.join("resident.json");
    let control = root.join("control.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let mut sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        sidecar.as_ref().unwrap().client(&storage)
    };
    let token = "tofu_live_durable_role_chain_test_owner";
    let key = json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"chain-owner","name":"chain-owner",
        "prefix":"tofu_live_","scopes":["chat","tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,
        "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(&sidecar.backend, "credential.create", "chain-owner", key);
    } else {
        client
            .command(
                "credential.create",
                key.as_object(),
                Some("chain-owner"),
                None,
            )
            .unwrap();
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let (started, wait) = mpsc::channel();
    let (release, finish) = mpsc::channel();
    let finish = Mutex::new(finish);
    let provider = MockHttpServer::start(move |mut socket| {
        observed.fetch_add(1, Ordering::SeqCst);
        let request = read_http_post_json(&mut socket);
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert!(request["tools"].is_null() || request["tools"] == json!([]));
        let prompt = request["messages"][1]["content"].as_str().unwrap();
        let polish = prompt.contains("Polish the draft");
        started.send((polish, prompt.to_owned())).unwrap();
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        if polish && !prompt.contains("normal") {
            let _ = finish.lock().unwrap().recv_timeout(WATCHDOG);
        } else {
            let text = if polish {
                "published response"
            } else if prompt.contains("normal") {
                "settled draft normal"
            } else if prompt.contains("stop") {
                "settled draft stop"
            } else {
                "settled draft restart"
            };
            sse_chunk(&mut socket, &sse_text(text)).unwrap();
            sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n").unwrap();
        }
        let _ = sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n"));
        let _ = socket.write_all(b"0\r\n\r\n");
    });
    if let Some(sidecar) = &sidecar {
        seed_sql_fixture_model_route(&sidecar.backend, &data, &provider.base_url());
    } else {
        seed_orchestration_role_model_route(&client, &data, &provider.base_url());
    }
    assert_eq!(client.health(None)["ownerScopedOrchestrationRoleChain"], 1);
    let spawn = |name: &str| {
        ResidentChild::spawn_with_state(
            &storage,
            &data,
            &control,
            "",
            name,
            root.join(format!("{name}.stderr")),
            Some(&state),
        )
    };
    let path = "/api/v4/orchestrations/tasks";
    let mut definition = json!({
        "name":"Draft and polish",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"polish","type":"role","role":"general","params":{
                "objective":"Polish the draft","model_override":"gpt-4.1","tools":[],
                "io":{"inputs":[{"name":"draft","type":"text","from":"draft.text"}]}
            }},
            {"id":"draft","type":"role","role":"general","params":{
                "objective":"Write a draft","model_override":"gpt-4.1","tools":[]
            }},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"draft"},{"from":"draft","to":"polish"},{"from":"polish","to":"stop"}],
    });
    if branch {
        let nodes = definition["nodes"].as_array_mut().unwrap();
        nodes.push(json!({"id":"preflight","type":"control","kind":"branch"}));
        nodes.push(json!({"id":"finalize","type":"control","kind":"branch","params":{"classifier":"router"}}));
        nodes.insert(
            1,
            json!({"id":"gate","type":"control","kind":"branch","params":{"classifier":null}}),
        );
        nodes.insert(1, json!({"id":"discard","type":"role","role":"general",
            "params":{"objective":"Do not run this branch","model_override":"gpt-4.1","tools":[]}
        }));
        definition["edges"] = json!([
            {"from":"start","to":"preflight"},{"from":"preflight","to":"draft"},{"from":"draft","to":"gate"},
            {"from":"gate","to":"polish"},{"from":"gate","to":"discard"},
            {"from":"polish","to":"finalize"},{"from":"finalize","to":"stop"},{"from":"discard","to":"stop"}
        ]);
    }
    let app = ComposedHttp::start_with_resident(&root, &storage, None);
    app.request(
        "POST",
        path,
        token,
        Some(json!({"definition":definition,"input":"no resident"})),
        501,
    );
    drop(app);
    let child = spawn("multi-role-original");
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    if branch {
        let mut classifier = definition.clone();
        classifier["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| node["id"] == "gate")
            .unwrap()["params"]["classifier"] = json!("router");
        app.request(
            "POST",
            path,
            token,
            Some(json!({"definition":classifier,"input":"classifier"})),
            501,
        );
    }
    let start = |app: &ComposedHttp, scenario: &str| {
        let result = app.request(
            "POST",
            path,
            token,
            Some(json!({"definition":definition,"input":scenario})),
            201,
        );
        let id = result["data"]["start"]["id"].as_str().unwrap().to_owned();
        let (second, prompt) = wait.recv_timeout(WATCHDOG).unwrap();
        assert!(!second && prompt.contains(scenario), "{prompt}");
        let (second, prompt) = wait.recv_timeout(WATCHDOG).unwrap();
        assert!(
            second && prompt.contains(&format!("settled draft {scenario}")),
            "{prompt}"
        );
        id
    };
    let replay = |app: &ComposedHttp, id: &str, expected: &str| {
        wait_until(
            &format!("one settled multi-role graph ({id}, {expected})"),
            || {
                let response = app.request("GET", &format!("{path}/{id}/events"), token, None, 200);
                let graph = response["data"].clone();
                (graph["status"] == expected).then_some(graph)
            },
        )
    };
    let assert_graph = |graph: &Value, second_status: &str| {
        let events = graph["events"].as_array().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "flow_start")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "flow_complete")
                .count(),
            1
        );
        let steps = events
            .iter()
            .filter(|event| event["type"] == "step_complete")
            .collect::<Vec<_>>();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0]["node_id"], "draft");
        assert_eq!(steps[0]["status"], "completed");
        assert_eq!(steps[0]["outputProjection"]["usage"]["total_tokens"], 16);
        assert_eq!(
            steps[0]["outputProjection"]["apiRounds"][0]["cost"]["pricingSource"],
            "estimated"
        );
        assert_eq!(steps[1]["node_id"], "polish");
        assert_eq!(steps[1]["status"], second_status);
        if branch {
            let picks = events
                .iter()
                .enumerate()
                .filter(|(_, event)| event["type"] == "branch_pick")
                .collect::<Vec<_>>();
            assert_eq!(
                picks.len(),
                if second_status == "completed" { 3 } else { 2 }
            );
            let (opening, first_pick) = picks[0];
            assert_eq!(first_pick["node_id"], "preflight");
            assert_eq!(first_pick["chosen"], "draft");
            assert_eq!(events[opening - 1]["type"], "flow_start");
            assert_eq!(events[opening + 1]["type"], "step_start");
            let (index, pick) = picks[1];
            assert_eq!(pick["node_id"], "gate");
            assert_eq!(pick["chosen"], "polish");
            assert_eq!(pick["options"], 2);
            assert_eq!(pick["how"], "first-edge");
            assert_eq!(events[index - 1]["type"], "step_complete");
            assert_eq!(events[index - 1]["node_id"], "draft");
            assert_eq!(events[index + 1]["type"], "step_start");
            assert_eq!(events[index + 1]["node_id"], "polish");
            if second_status == "completed" {
                let (closing, last_pick) = picks[2];
                assert_eq!(last_pick["node_id"], "finalize");
                assert_eq!(last_pick["chosen"], "stop");
                assert_eq!(events[closing - 1]["type"], "step_complete");
                assert_eq!(events[closing + 1]["type"], "flow_complete");
            }
            assert!(events.iter().all(|event| event["node_id"] != "discard"));
        }
        if second_status == "completed" {
            assert_eq!(steps[1]["output"], "published response");
            assert_eq!(steps[1]["outputProjection"]["usage"]["total_tokens"], 16);
        }
    };
    let done = start(&app, "normal");
    assert_graph(&replay(&app, &done, "done"), "completed");
    app.request(
        "GET",
        &format!("/api/v4/tasks/orchestration-role-step%3A{done}%3A0/events"),
        token,
        None,
        404,
    );
    let stopped = start(&app, "stop");
    app.request("POST", &format!("{path}/{stopped}/abort"), token, None, 200);
    release.send(()).unwrap();
    assert_graph(&replay(&app, &stopped, "aborted"), "cancelled");
    let restarted = start(&app, "restart");
    child.sigkill_and_reap();
    release.send(()).unwrap();
    drop(app);
    if sqlite {
        client.close();
        drop(sidecar.take());
        sidecar = Some(SqlSidecar::start(&root, &storage));
    }
    let replacement = spawn("multi-role-replacement");
    let app = ComposedHttp::start_with_resident(&root, &storage, Some(&state));
    assert_graph(&replay(&app, &restarted, "error"), "failed");
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    drop(app);
    replacement.terminate_and_expect_clean_exit();
    drop(provider);
    drop(client);
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn project_responsibility_reads_preserve_owner_and_tenant() {
    use tofu_contracts::project_dispatch::RESPONSIBILITIES_NAMESPACE;
    use tofu_project::dispatch_repo_ext::resp_validate_create;

    for sqlite in [false, true] {
        let root = unique_test_dir("project-responsibility-reads");
        let storage = root.join("storage.json");
        let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
        let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
        let client = if let Some(db) = &db {
            db.write_storage_config(&storage);
            db.client()
        } else {
            sidecar.as_ref().unwrap().client(&storage)
        };
        let write = |operation: &str, command: &str, payload: Value| {
            if let Some(sidecar) = &sidecar {
                sqlite_fixture_command(&sidecar.backend, operation, command, payload);
            } else {
                client
                    .command(operation, payload.as_object(), Some(command), None)
                    .unwrap();
            }
        };
        let now = now_unix_ms() as f64 / 1000.0;
        let project = "/responsibility-fixture";
        let actors = [
            ("tofu_live_standing_owner_test", "standing-owner", None),
            (
                "tofu_live_standing_tenant_test",
                "standing-tenant",
                Some("tenant-a"),
            ),
        ];
        let mut envelopes = Vec::new();
        for (token, credential, tenant) in actors {
            write(
                "credential.create",
                credential,
                json!({
                    "owner_user_id":OWNER_ID,"tenant_id":tenant.unwrap_or_default(),
                    "credential_id":credential,"name":credential,"scopes":["chat"],"prefix":"tofu_live_",
                    "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now,
                    "secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
                }),
            );
            let request = json!({
                "projectPath":project,"name":credential,"trigger":{"kind":"manual"},
                "allowance":{"maxRuns":3,"maxTotalTokens":300,"deadline":now+300.0},"perRunSeconds":20,
                "assignment":{"projectPath":project,"coordinatorId":"lead","recipientId":"worker",
                    "authorizationSource":{"conversationId":"lead","turnId":"human","projectionRevision":1},
                    "brief":"Check this project","model":"gpt-4.1",
                    "profile":{"mode":"consult","tools":[],"readPaths":[],"writePaths":[]},
                    "budget":{"deadline":now+300.0,"maxTokens":100,"maxModelRequests":1}},
            });
            let id = resp_validate_create(
                &request,
                OWNER_ID as i64,
                &json!(tenant),
                project,
                &json!(credential),
            )
            .unwrap();
            envelopes.push(json!({
                "view":{"owner":OWNER_ID,"tenant":tenant,"projectPath":project,"responsibilityId":id,
                    "automationId":id,"state":"active","runsReserved":0,"tokensReserved":0,
                    "occurrences":[],"request":request,"revision":2},
                "principal":{"kind":"user","owner_user_id":OWNER_ID,"tenant_id":tenant,
                    "subject_id":credential,"scopes":["chat","automations:read","automations:manage","automations:execute"]},
                "createdAt":now,"commandId":credential,"bindingRevision":1,
            }));
        }
        let key = format!("{OWNER_ID}:{:x}", sha2::Sha256::digest(project));
        write(
            "record.put",
            "standing-record",
            json!({
                "namespace":RESPONSIBILITIES_NAMESPACE,"key":key,"expected_version":0,
                "value":{"owner":OWNER_ID,"projectPath":project,"responsibilities":envelopes},
            }),
        );
        let http = ComposedHttp::start(&root, &storage);
        let base = "/api/v4/project/coordination/responsibilities";
        let query = "path=%2Fresponsibility-fixture";
        for (index, (token, _, _)) in actors.iter().enumerate() {
            let own = &envelopes[index]["view"];
            let other = envelopes[1 - index]["view"]["responsibilityId"]
                .as_str()
                .unwrap();
            let id = own["responsibilityId"].as_str().unwrap();
            let listed = http.request("GET", &format!("{base}?{query}"), token, None, 200);
            assert_eq!(listed["data"]["responsibilities"], json!([own]));
            let detail = http.request(
                "GET",
                &format!("{base}/read?{query}&responsibilityId={id}"),
                token,
                None,
                200,
            );
            assert_eq!(detail["data"], *own);
            http.request(
                "GET",
                &format!("{base}/read?{query}&responsibilityId={other}"),
                token,
                None,
                403,
            );
        }
        drop(http);
        drop(client);
        drop(sidecar);
        drop(db);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn responsibility_publication_and_manual_run_use_the_same_durable_grant() {
    use tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE;

    for sqlite in [false, true] {
        let root = unique_test_dir("responsibility-publication");
        let storage = root.join("storage.json");
        let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
        let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
        let client = if let Some(db) = &db {
            db.write_storage_config(&storage);
            db.client()
        } else {
            sidecar.as_ref().unwrap().client(&storage)
        };
        let setup = |operation: &str, command: &str, payload: Value| {
            if let Some(sidecar) = &sidecar {
                sqlite_fixture_command(&sidecar.backend, operation, command, payload);
            } else {
                client
                    .command(operation, payload.as_object(), Some(command), None)
                    .unwrap();
            }
        };
        let now = now_unix_ms() as f64 / 1000.0;
        let project = "/responsibility-publication";
        let token = "tofu_live_responsibility_publication";
        setup(
            "credential.create",
            "publisher",
            json!({
                "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"publisher","name":"publisher",
                "scopes":["chat","automations:read","automations:manage","automations:execute"],
                "prefix":"tofu_live_","rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now,
                "secret_hash":format!("{:x}",sha2::Sha256::digest(token)),
            }),
        );
        for id in ["lead", "worker"] {
            client
                .command(
                    "conversation.create",
                    json!({
                        "conv_id":id,"user_id":OWNER_ID,"settings":{"projectPath":project},
                    })
                    .as_object(),
                    Some(id),
                    None,
                )
                .unwrap();
        }
        let source = client.command("turn.append_settled",json!({
            "conversation_id":"lead","user_id":OWNER_ID,"command_id":"human-source",
            "actor":"human","kind":"input","projection":{"content":"Check the project every time I ask"},
            "turn_id":"human-source",
        }).as_object(),Some("human-source"),None).unwrap();
        setup(
            "record.put",
            "binding",
            json!({
                "namespace":COORDINATION_BINDING_NAMESPACE,
                "key":format!("{OWNER_ID}:{:x}",sha2::Sha256::digest(project)),"expected_version":0,
                "value":{"user_id":OWNER_ID,"projectPath":project,"conversationId":"lead"},
            }),
        );
        let deadline = now + 300.0;
        let request = json!({
            "projectPath":project,"name":"Check the project","trigger":{"kind":"manual"},
            "allowance":{"maxRuns":3,"maxTotalTokens":300,"deadline":deadline},"perRunSeconds":60,
            "assignment":{"projectPath":project,"coordinatorId":"lead","recipientId":"worker",
                "authorizationSource":{"conversationId":"lead","turnId":"human-source",
                    "projectionRevision":source["turn"]["projectionRevision"]},
                "brief":"Check the project","model":"gpt-4.1",
                "profile":{"mode":"consult","tools":[],"readPaths":[],"writePaths":[]},
                "budget":{"deadline":deadline,"maxTokens":100,"maxModelRequests":1}},
        });
        let http = ComposedHttp::start(&root, &storage);
        let base = "/api/v4/project/coordination/responsibilities";
        let publication = |command: &str, request: Value, status| {
            http.request_with_auth(
                "POST",
                base,
                &format!("Authorization: Bearer {token}\r\nIdempotency-Key: {command}"),
                Some(request),
                &[status],
            )
        };
        let mut stale = request.clone();
        stale["assignment"]["authorizationSource"]["turnId"] = json!("missing-source");
        publication("stale-source", stale, 409);
        let listed = || {
            http.request(
                "GET",
                &format!("{base}?path=%2Fresponsibility-publication"),
                token,
                None,
                200,
            )
        };
        assert_eq!(listed()["data"]["responsibilities"], json!([]));
        let published = publication("owned-grant", request.clone(), 200);
        let view = &published["data"];
        assert_eq!(view["state"], "active");
        assert_eq!(view["runsReserved"], 0);
        let id = view["automationId"].as_str().unwrap();
        let automation = http.request(
            "GET",
            &format!("/api/v4/automations/definitions/{id}"),
            token,
            None,
            200,
        );
        assert_eq!(
            automation["data"]["definition"]["steps"][0]["action"],
            "project.responsibility.run"
        );
        assert_eq!(
            publication("owned-grant", request.clone(), 200)["data"],
            *view
        );
        let mut changed = request;
        changed["assignment"]["brief"] = json!("Change the frozen grant");
        publication("owned-grant", changed, 409);
        assert_eq!(listed()["data"]["responsibilities"], json!([view]));

        let provider_calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&provider_calls);
        let provider = MockHttpServer::start(move |mut socket| {
            let request = read_http_post_json(&mut socket);
            assert_eq!(
                request["messages"],
                json!([{"role":"user","content":"Check the project"}])
            );
            assert!(request["tools"].is_null() || request["tools"] == json!([]));
            observed.fetch_add(1, Ordering::SeqCst);
            socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
            sse_chunk(&mut socket, &sse_text("The project is ready")).unwrap();
            sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n").unwrap();
            sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n")).unwrap();
            socket.write_all(b"0\r\n\r\n").unwrap();
        });
        let provider_url = provider.base_url();
        let override_url = if let Some(sidecar) = &sidecar {
            seed_sql_fixture_model_route(&sidecar.backend, &root.join("data"), &provider_url);
            ""
        } else {
            &provider_url
        };
        let start = format!("/api/v4/automations/definitions/{id}/runs");
        let trigger = json!({"requestId":"responsibility-manual-run","expectedRevision":automation["data"]["revision"]});
        let accepted = http.request("POST", &start, token, Some(trigger.clone()), 200);
        let engine_log = root.join("engine.stderr");
        let child = ResidentChild::spawn(
            &storage,
            &root.join("data"),
            &root.join("control.json"),
            override_url,
            "responsibility-resident",
            engine_log.clone(),
        );
        let run = wait_until("responsibility settles through the resident", || {
            let runs = http.request("GET", &start, token, None, 200);
            let run = runs["data"]["items"].as_array()?.first()?;
            if run["status"] == "failed" {
                panic!(
                    "responsibility execution failed: {runs}\n{}\n{}",
                    listed(),
                    fs::read_to_string(&engine_log).unwrap_or_default()
                );
            }
            (run["status"] == "succeeded").then(|| run.clone())
        });
        assert_eq!(run["id"], accepted["data"]["id"]);
        assert_eq!(
            http.request("POST", &start, token, Some(trigger), 200)["data"]["id"],
            run["id"]
        );
        let view = &listed()["data"]["responsibilities"][0];
        assert_eq!(view["runsReserved"], 1);
        assert_eq!(view["tokensReserved"], 100);
        assert!(view["occurrences"][0]["assignmentId"].is_string());
        assert_eq!(view["occurrences"][0]["status"], "completed");
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        let change = |action: &str, command: &str, revision: &Value, status| {
            http.request_with_auth("POST", &format!("{base}/{action}"),
                &format!("Authorization: Bearer {token}\r\nIdempotency-Key: {command}"),
                Some(json!({"projectPath":project,"responsibilityId":id,"expectedRevision":revision})), &[status])
        };
        let paused = change("pause", "pause-owned", &view["revision"], 200);
        assert_eq!(paused["data"]["state"], "paused");
        assert_eq!(
            change("pause", "pause-owned", &view["revision"], 200)["data"],
            paused["data"]
        );
        let auto = http.request(
            "GET",
            &format!("/api/v4/automations/definitions/{id}"),
            token,
            None,
            200,
        );
        assert_eq!(auto["data"]["definition"]["enabled"], false);
        http.request(
            "POST",
            &start,
            token,
            Some(json!({
                "requestId":"after-pause","expectedRevision":auto["data"]["revision"],
            })),
            409,
        );
        let cancelled = change("cancel", "cancel-owned", &paused["data"]["revision"], 200);
        assert_eq!(cancelled["data"]["state"], "cancelled");
        assert_eq!(cancelled["data"]["tokensReserved"], 100);
        assert_eq!(cancelled["data"]["occurrences"], view["occurrences"]);
        child.terminate_and_expect_clean_exit();
        drop(http);
        drop(client);
        drop(sidecar);
        drop(db);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn automation_clock_on_tofudb() {
    exercise_automation_clock(false);
}

#[test]
fn automation_clock_on_sqlite() {
    exercise_automation_clock(true);
}

fn exercise_automation_clock(sqlite: bool) {
    let root = unique_test_dir("native-automation-clock-publication");
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        let sidecar = sidecar.as_ref().unwrap();
        let client = sidecar.client(&storage);
        assert_eq!(client.health(None)["ownerScopedAutomationExecution"], 1);
        client
    };
    let token = "tofu_live_owned_automation_clock_fixture";
    let credential = json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"clock-owner","name":"clock-owner",
        "prefix":"tofu_live_","scopes":["automations:read","automations:manage","automations:execute","skills:read"],
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
        "secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "clock-owner",
            credential,
        );
    } else {
        client
            .command(
                "credential.create",
                credential.as_object(),
                Some("clock-owner"),
                None,
            )
            .unwrap();
    }

    let app = ComposedHttp::start(&root, &storage);
    let endpoint = "/api/v4/automations/definitions/iana-clock";
    let request = json!({
        "requestId":"publish-iana-clock","expectedRevision":0,"definition":{
            "schemaVersion":1,"id":"iana-clock","name":"Scheduled skill inventory","enabled":true,
            "trigger":{"kind":"schedule","schedule":"30 1 * * *","timezone":"America/New_York","catchUp":"skip"},
            "steps":[{"id":"inventory","action":"skills.check","after":[],
                "arguments":{"provider":"mtskills","names":["fixture"],"initialize":"baseline"}}],
            "policy":{"maxRuntimeSeconds":120,"maxModelTokens":0,"overlap":"serialize",
                "permissionMode":"auto","maxStepAttempts":1},
        }
    });
    let first = app.request("PUT", endpoint, token, Some(request.clone()), 200);
    assert_eq!(first["data"]["revision"], 1);
    assert_eq!(
        first["data"]["definition"]["trigger"]["timezone"],
        "America/New_York"
    );
    assert_eq!(
        app.request("PUT", endpoint, token, Some(request.clone()), 200)["data"],
        first["data"]
    );
    if let Some(sidecar) = &sidecar {
        let tenant_token = "tofu_live_other_automation_tenant_fixture";
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "clock-other-tenant",
            json!({
                "owner_user_id":OWNER_ID,"tenant_id":"other-tenant","credential_id":"clock-other-tenant",
                "name":"clock-other-tenant","prefix":"tofu_live_","scopes":["automations:read","automations:manage","automations:execute","skills:read"],
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64/1000.0,
                "secret_hash":format!("{:x}",sha2::Sha256::digest(tenant_token)),
            }),
        );
        app.request("GET", endpoint, tenant_token, None, 404);
        let mut tenant_request = request;
        tenant_request["definition"]["name"] = json!("Other tenant inventory");
        let own = app.request("PUT", endpoint, tenant_token, Some(tenant_request), 200);
        assert_eq!(
            app.request("GET", endpoint, tenant_token, None, 200)["data"],
            own["data"]
        );
        assert_eq!(
            app.request("GET", endpoint, token, None, 200)["data"],
            first["data"]
        );
    }
    let prefix = format!(
        "{OWNER_ID}:{}:",
        &format!("{:x}", sha2::Sha256::digest(b""))[..32]
    );
    let record = client.query("record.get", json!({
        "user_id":OWNER_ID,"namespace":"automation.definitions.v1","key":format!("{prefix}iana-clock"),"automation_tenant":"",
    }).as_object(), None, None).unwrap();
    let clock_id = record["value"]["triggerState"]["clockJobId"]
        .as_str()
        .unwrap();
    let job = read_worker_job(&client, clock_id);
    assert_eq!(job["taskKind"], "automation-clock");
    assert_eq!(job["payload"]["definitionRevision"], 1);
    assert_eq!(job["availableAtMs"], job["payload"]["firstDueMs"]);
    assert!(
        job["availableAtMs"].as_u64().unwrap() > job["payload"]["publishedAtMs"].as_u64().unwrap()
    );
    assert_eq!(
        job["payload"]["definitionDigest"],
        record["value"]["compiled"]["digest"]
    );

    // A past publication exercises catch-up with a real worker lease without
    // waiting for a wall-clock boundary.
    let now = now_unix_ms() as i64;
    let cron = "0 9 * * 1";
    let zone = tofu_scheduler::calendar::parse_zone("America/New_York").unwrap();
    let fields =
        tofu_scheduler::calendar::validate_calendar_schedule(cron, "America/New_York").unwrap();
    let due = fields
        .due_slot_ms(zone, now - 8 * 86_400_000, now, "latest")
        .unwrap()
        .unwrap();
    let mut definition = record["value"]["definition"].clone();
    definition["id"] = json!("overdue-clock");
    definition["trigger"]["schedule"] = json!(cron);
    definition["trigger"]["catchUp"] = json!("latest");
    let actions = record["value"]["compiled"]["actions"].clone();
    let definition_json = serde_json::to_string(&definition).unwrap();
    let actions_json = serde_json::to_string(&actions).unwrap();
    let digest = format!(
        "{:x}",
        sha2::Sha256::digest(format!("{definition_json}\n{actions_json}"))
    );
    let mut principal = record["value"]["grant"]["principal"].clone();
    principal["subject_id"] = json!(format!("automation:{OWNER_ID}:overdue-clock"));
    let promoted = client.command("automation.definition.update", json!({
        "user_id":OWNER_ID,"tenant_id":"","definition_key":format!("{prefix}overdue-clock"),
        "expected_version":0,"request_id":"publish-overdue-clock","actor_subject_id":"clock-owner",
        "mode":"publish","definition_json":definition_json,"actions_json":actions_json,
        "record":{"definition":definition,"grant":{"principal":principal,"approvedBy":"clock-owner"},
            "compiled":{"digest":digest,"actions":actions,"stepOrder":["inventory"]}},
        "first_due_ms":due,"now_ms":due-1,
    }).as_object(), None, None).unwrap();
    let overdue = promoted["value"]["triggerState"]["clockJobId"]
        .as_str()
        .unwrap();
    let child = ResidentChild::spawn(
        &storage,
        &root.join("data"),
        &root.join("control.json"),
        "",
        "native-calendar-worker",
        root.join("engine.stderr"),
    );
    let deferred = wait_until(
        "clock settles a missed slot and schedules the next one",
        || {
            let job = read_worker_job(&client, overdue);
            (job["status"] == "suspended" && job["replayCursor"] == due).then_some(job)
        },
    );
    assert_eq!(
        deferred["availableAtMs"].as_i64(),
        fields.next_after_ms(zone, now).unwrap()
    );
    let runs = app.request(
        "GET",
        "/api/v4/automations/definitions/overdue-clock/runs",
        token,
        None,
        200,
    );
    let runs = runs["data"]["items"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0]["trigger"]["occurredAt"].as_f64(),
        Some(due as f64 / 1000.0)
    );
    assert_eq!(runs[0]["trigger"]["kind"], "schedule");

    drop(app);
    child.terminate_and_expect_clean_exit();
    client.close();
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn automation_task_start_on_tofudb() {
    exercise_automation_task_start(false);
}

#[test]
fn automation_task_start_on_sqlite() {
    exercise_automation_task_start(true);
}

fn exercise_automation_task_start(sqlite: bool) {
    let root = unique_test_dir("native-automation-task-start");
    let storage = root.join("storage.json");
    let db = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let sidecar = sqlite.then(|| SqlSidecar::start(&root, &storage));
    let client = if let Some(db) = &db {
        db.write_storage_config(&storage);
        db.client()
    } else {
        let sidecar = sidecar.as_ref().unwrap();
        let client = sidecar.client(&storage);
        assert_eq!(client.health(None)["ownerScopedAutomationExecution"], 1);
        client
    };
    let token = "tofu_live_owned_automation_presentation_fixture";
    let credential = json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"event-owner","name":"event-owner",
        "prefix":"tofu_live_","scopes":["chat","tasks","automations:read","automations:manage","automations:execute","skills:read"],
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
        "secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
    });
    if let Some(sidecar) = &sidecar {
        sqlite_fixture_command(
            &sidecar.backend,
            "credential.create",
            "event-owner",
            credential,
        );
    } else {
        client
            .command(
                "credential.create",
                credential.as_object(),
                Some("event-owner"),
                None,
            )
            .unwrap();
    }
    let app = ComposedHttp::start(&root, &storage);
    let definition = "/api/v4/automations/definitions/show-start";
    let publication = json!({
        "requestId":"publish-show-start","expectedRevision":0,"definition":{
            "schemaVersion":1,"id":"show-start","name":"Show actual start time","enabled":true,
            "trigger":{"kind":"event","event":"task.started","scope":"human"},
            "steps":[
                {"id":"show","action":"task.show_time","after":[],"arguments":{"timezone":"UTC"}},
                {"id":"verifyZone","action":"condition.evaluate","after":["show"],"arguments":{
                    "input":{"$source":{"from":"steps/show","pointer":"/timezone"}},
                    "condition":{"source":{"from":"event","pointer":""},"operator":"eq","value":"UTC"}
                }}
            ],
            "policy":{"maxRuntimeSeconds":120,"maxModelTokens":0,"overlap":"serialize",
                "permissionMode":"auto","maxStepAttempts":1},
        }
    });
    let published = app.request("PUT", definition, token, Some(publication.clone()), 200);
    assert_eq!(published["data"]["revision"], 1);
    assert_eq!(
        app.request("PUT", definition, token, Some(publication.clone()), 200)["data"],
        published["data"]
    );
    let pending_definition = "/api/v4/automations/definitions/waiting-check";
    app.request("PUT", pending_definition, token, Some(json!({
        "requestId":"publish-waiting-check","expectedRevision":0,"definition":{
            "schemaVersion":1,"id":"waiting-check","name":"Existing non-presentation rule","enabled":true,
            "trigger":{"kind":"event","event":"task.started","scope":"human"},
            "steps":[{"id":"check","action":"skills.check","after":[],
                "arguments":{"provider":"mtskills","names":["fixture"],"initialize":"baseline"}}],
            "policy":{"maxRuntimeSeconds":120,"maxModelTokens":0,"overlap":"serialize",
                "permissionMode":"auto","maxStepAttempts":1},
        }
    })), 200);
    let conversation = "automation-presentation";
    let (turn, attempt, task) = enqueue_turn(
        &client,
        conversation,
        "Display this start",
        json!({}),
        "automation-source",
    );
    let worker = "task-start-fixture";
    let job = claim_next_worker_job(
        &client,
        worker,
        &["conversation-attempt"],
        now_unix_ms(),
        60_000,
        "claim-automation-source",
    )
    .unwrap();
    assert_eq!(job["taskId"], task);
    let claim = WorkerClaim::from_job_document(&job, worker).unwrap();
    let start = json!({
        "user_id":OWNER_ID,"attempt_id":attempt,"task_id":task,"worker_claim":claim.to_json(),
        "automation_context":{"tenantId":"","origin":"human","automationChain":[]},
    });
    let started = client
        .command(
            "turn.attempt.start",
            start.as_object(),
            Some("automation-source-start"),
            None,
        )
        .unwrap();
    assert_eq!(started["status"], "running");
    assert_eq!(
        client
            .command(
                "turn.attempt.start",
                start.as_object(),
                Some("automation-source-start"),
                None
            )
            .unwrap(),
        started
    );

    wait_until("publication time follows the frozen first event", || {
        (now_unix_ms() > started["startedAt"].as_u64().unwrap()).then_some(())
    });
    let late_definition = "/api/v4/automations/definitions/late-observer";
    let mut late = publication;
    late["definition"]["id"] = json!("late-observer");
    late["requestId"] = json!("late-observer");
    app.request("PUT", late_definition, token, Some(late), 200);

    let child = ResidentChild::spawn(
        &storage,
        &root.join("data"),
        &root.join("control.json"),
        "",
        "native-automation-worker",
        root.join("engine.stderr"),
    );
    let url = format!(
        "/api/v4/automations/conversations/{conversation}/attempts/{attempt}/presentations"
    );
    let projection = wait_until(
        "owned presentation committed through the worker fence",
        || {
            let response = app.request("GET", &url, token, None, 200);
            response["data"]["items"]
                .as_array()
                .filter(|rows| !rows.is_empty())
                .cloned()
        },
    );
    assert_eq!(projection.len(), 1);
    assert_eq!(
        projection[0]["output"]["startedAt"].as_f64(),
        Some(started["startedAt"].as_f64().unwrap() / 1000.0)
    );
    assert!(projection[0]["output"]["text"]
        .as_str()
        .is_some_and(|text| text.contains("UTC")));
    let run = wait_until("automation terminal settlement", || {
        let runs = app.request("GET", &format!("{definition}/runs"), token, None, 200);
        let runs = runs["data"]["items"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        (runs[0]["status"] == "succeeded").then(|| runs[0].clone())
    });
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["trigger"]["evidence"]["turnId"], turn);
    assert_eq!(run["steps"]["verifyZone"]["output"], json!({"passed":true}));
    assert_eq!(run["steps"]["verifyZone"]["attempts"], 1);
    assert_eq!(
        app.request("GET", &format!("{late_definition}/runs"), token, None, 200)["data"]["items"],
        json!([])
    );

    let unavailable = wait_until(
        "missing source fails without hiding the presentation",
        || {
            let runs = app.request(
                "GET",
                &format!("{pending_definition}/runs"),
                token,
                None,
                200,
            );
            let run = runs["data"]["items"].as_array()?.first()?;
            (run["status"] == "failed").then(|| run.clone())
        },
    );
    let check = &unavailable["steps"]["check"];
    assert_eq!(check["attempts"], 1);
    assert_eq!(
        check["error"]["message"],
        "No managed skill source has been configured"
    );

    let ordinary = "ordinary-automation-start";
    let (_, next_attempt, next_task) = enqueue_turn(
        &client,
        ordinary,
        "Start through the resident",
        json!({}),
        ordinary,
    );
    let url = format!(
        "/api/v4/automations/conversations/{ordinary}/attempts/{next_attempt}/presentations"
    );
    let projection = wait_until("ordinary resident start emits a canonical event", || {
        let response = app.request("GET", &url, token, None, 200);
        response["data"]["items"]
            .as_array()
            .filter(|rows| rows.len() == 2)
            .cloned()
    });
    assert!(projection
        .iter()
        .all(|item| item["attemptId"] == next_attempt));
    assert_eq!(read_worker_job(&client, &next_task)["taskId"], next_task);

    drop(app);
    child.terminate_and_expect_clean_exit();
    client.close();
    drop(sidecar);
    if let Some(db) = db {
        db.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_ephemeral_orchestration_uses_owned_headless_execution_and_replays_usage() {
    let root = unique_test_dir("http-orchestration-role");
    let storage = root.join("storage.json");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    db.write_storage_config(&storage);
    let client = db.client();
    let token = "tofu_live_owned_orchestration_fixture_token";
    let tenant_token = "tofu_live_tenant_orchestration_fixture_token";
    for (name, tenant, token) in [
        ("orch-owner", "", token),
        ("orch-tenant", "tenant-fixture", tenant_token),
    ] {
        client.command("credential.create", json!({
            "owner_user_id":OWNER_ID,"tenant_id":tenant,"credential_id":name,"name":name,
            "prefix":"tofu_live_","scopes":["chat","tasks"],"rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,"secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
        }).as_object(), Some(name), None).unwrap();
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let (cancel_entered, entered) = mpsc::channel();
    let (release, cancel_released) = mpsc::channel();
    let cancel_released = Mutex::new(cancel_released);
    let provider = MockHttpServer::start(move |mut socket| {
        count.fetch_add(1, Ordering::Relaxed);
        let (headers, request) = read_http_post_with_headers(&mut socket);
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert!(headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("authorization")
                && value == "Bearer orchestration-loopback-test-key"));
        assert!(request["tools"].is_null() || request["tools"] == json!([]));
        assert!(request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("You are a versatile assistant"));
        if request["messages"][1]["content"]
            .as_str()
            .unwrap()
            .ends_with("Cancel this draft")
        {
            socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
            cancel_entered.send(()).unwrap();
            cancel_released
                .lock()
                .unwrap()
                .recv_timeout(WATCHDOG)
                .unwrap();
            let _ = sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n"));
            let _ = socket.write_all(b"0\r\n\r\n");
            return;
        }
        assert_eq!(
            request["messages"][1]["content"],
            "Summarize the draft\n\n## Context\nOwner's draft"
        );
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(&mut socket, &sse_text("A concise summary")).unwrap();
        sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n").unwrap();
        sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let server = ComposedHttp::start(&root, &storage);
    // The composed HTTP server resolves secret-key material from the
    // configured `data_dir/config` directory; seed the route there too.
    seed_orchestration_role_model_route(
        &client,
        &root.join("data").join("config"),
        &provider.base_url(),
    );
    let definition = json!({
        "name":"Summarize a draft",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"summarize","type":"role","role":"general",
             "params":{"objective":"Summarize the draft","model_override":"gpt-4.1","tools":[]}},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"summarize"},{"from":"summarize","to":"stop"}]
    });
    let run = "/api/v4/orchestrations/run";
    let request = json!({"definition":definition,"input":"Owner's draft"});
    let mut unsupported = request.clone();
    unsupported["definition"]["nodes"][1]["params"]["tools"] = json!(["write_file"]);
    let denied = server.request("POST", run, token, Some(unsupported), 501);
    assert_eq!(denied["code"], "execution_operation_unsupported");
    server.request(
        "POST",
        "/api/v4/orchestrations/tasks",
        token,
        Some(request.clone()),
        501,
    );
    server.request("POST", run, tenant_token, Some(request.clone()), 501);
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let reply = server.request("POST", run, token, Some(request.clone()), 200);
    let id = reply["data"]["start"]["id"]
        .as_str()
        .expect("runtime start ID");
    let poll = format!("{run}/poll/{id}");
    let abort = format!("{run}/abort/{id}");
    server.request("GET", &poll, tenant_token, None, 404);
    server.request("POST", &abort, tenant_token, None, 404);
    server.request(
        "GET",
        &format!("/api/v4/tasks/{id}/events"),
        tenant_token,
        None,
        404,
    );
    server.request(
        "POST",
        &format!("/api/v4/chat/abort/{id}"),
        tenant_token,
        None,
        404,
    );
    let terminal = wait_until("owned workflow result", || {
        let data = server.request("GET", &poll, token, None, 200)["data"].clone();
        (data["done"] == true).then_some(data)
    });
    assert_eq!(terminal["status"], "done", "{terminal}");
    assert_eq!(terminal["result"]["agents_run"], 1);
    assert_eq!(
        terminal["result"]["trace"][0]["output"],
        "A concise summary"
    );
    assert_eq!(
        terminal["result"]["final"],
        "Owner's draft\n\n[general]\nA concise summary"
    );
    let replay = terminal["events"].as_array().unwrap();
    assert_eq!(replay[0]["type"], "flow_start");
    assert_eq!(replay[1]["type"], "step_start");
    let step = replay
        .iter()
        .find(|event| event["type"] == "step_complete")
        .unwrap();
    assert_eq!(step["output"], "A concise summary");
    assert_eq!(step["outputProjection"]["usage"]["total_tokens"], 16);
    assert_eq!(
        terminal["result"]["usageAccounting"]["recordedApiRoundCount"],
        1
    );
    assert_eq!(replay.last().unwrap()["type"], "done");
    let next = terminal["next_cursor"].as_i64().unwrap();
    let repeated = server.request("GET", &format!("{poll}?cursor={next}"), token, None, 200);
    assert_eq!(repeated["data"]["events"], json!([]));
    assert_eq!(repeated["data"]["result"], terminal["result"]);
    server.request("POST", &abort, token, None, 409);
    let checkpoint = client
        .query(
            "task_results.replay_get",
            json!({
                "key":id,"user_id":OWNER_ID,"include_terminal_payload":true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(checkpoint["status"], "done");
    assert_eq!(checkpoint["content"], "A concise summary");
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let mut cancellation = request;
    cancellation["input"] = json!("Cancel this draft");
    let reply = server.request("POST", run, token, Some(cancellation), 200);
    let id = reply["data"]["start"]["id"].as_str().unwrap();
    let poll = format!("{run}/poll/{id}");
    let abort = format!("{run}/abort/{id}");
    entered.recv_timeout(WATCHDOG).unwrap();
    let active = server.request("GET", &poll, token, None, 200);
    assert_eq!(active["data"]["workerActive"], true);
    let accepted = server.request("POST", &abort, token, None, 200);
    assert_eq!(accepted["mutation"]["resource_status"], "aborting");
    release.send(()).unwrap();
    let stopped = wait_until("cancelled workflow result", || {
        let data = server.request("GET", &poll, token, None, 200)["data"].clone();
        (data["done"] == true).then_some(data)
    });
    assert_eq!(stopped["status"], "aborted", "{stopped}");
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    drop(server);
    let reopened = ComposedHttp::start(&root, &storage);
    reopened.request("GET", &poll, token, None, 404);
    drop(reopened);
    drop(provider);
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

fn exercise_fenced_project_consultation(
    root: &Path,
    storage_cfg: &Path,
    client: Arc<StorageV2Client>,
    sql_backend: Option<&tofu_sql_authority::backend::Backend>,
    put_binding: impl FnOnce(Value),
) -> Value {
    use tofu_project::dispatch_repo_core::{
        repo_batch_assignment_id, repo_batch_identity, repo_command_identity,
    };
    use tofu_project::dispatch_repo_ext::seg_key;

    let project = "/project";
    let mut conversations = vec![
        "lead",
        "consult",
        "rejected",
        "revoked",
        "dependent",
        "after-review-changed",
        "after-withdrawal",
        "queued-before-withdrawal",
        "linked-rework",
    ];
    if sql_backend.is_some() {
        conversations.extend([
            "busy",
            "unsupported",
            "undersized",
            "browser-grant",
            "browser-batch-one",
            "browser-batch-two",
            "browser-rework",
        ]);
    }
    for id in conversations {
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id":id,"user_id":OWNER_ID,"settings":{"projectPath":project}
                })
                .as_object(),
                Some(&format!("conversation:{id}")),
                None,
            )
            .unwrap();
    }
    let source = client
        .command(
            "turn.append_settled",
            json!({
                "conversation_id":"lead","user_id":OWNER_ID,"command_id":"human-source",
                "actor":"human","kind":"input","projection":{"content":"human"},
                "turn_id":"source"
            })
            .as_object(),
            Some("human-source"),
            None,
        )
        .unwrap();
    let key = format!("{OWNER_ID}:{:x}", sha2::Sha256::digest(project.as_bytes()));
    let batch_id =
        repo_batch_identity("project.dispatch.v1", &key, SQL_PROJECT_BATCH_COMMAND).unwrap();
    let browser_grant =
        repo_command_identity("project.dispatch.v1", &key, "browser-grant").unwrap();
    let browser_rework =
        repo_command_identity("project.dispatch.v1", &key, "browser-rework").unwrap();
    let browser_batch = repo_batch_identity("project.dispatch.v1", &key, "browser-batch").unwrap();
    let browser_workers: Vec<_> = (0..2)
        .map(|ordinal| repo_batch_assignment_id(&browser_batch, ordinal).unwrap())
        .collect();
    put_binding(json!({
        "namespace":"project.coordination.binding.v1","key":key,"expected_version":0,
        "value":{"projectPath":project,"conversationId":"lead","revision":1,"availability":"available"}
    }));
    let now = now_unix_ms() as f64 / 1000.0;
    let source_witness = json!({"conversationId":"lead","turnId":"source","projectionRevision":source["turn"]["projectionRevision"]});
    let request = |id: &str| {
        json!({
            "projectPath":project,"coordinatorId":"lead","recipientId":id,
            "authorizationSource":source_witness,"brief":id,"model":"gpt-4.1",
            "budget":{"deadline":now_unix_ms() as f64 / 1000.0 + 60.0,"maxTokens":64,"maxModelRequests":1},
        })
    };
    let assignment = |id: &str, request: Value| {
        json!({
            "collection":"assignments","id":id,"expected_version":0,"value":{
                "id":id,"execution":null,"modelAttempts":[],
                "grant":{"owner":OWNER_ID,"tenant":null,"subject":format!("user:{OWNER_ID}"),
                    "createdAt":now - 1.0,"revoked":false,"revision":2,"bindingRevision":1,"lifecycleVersion":1},
                "request":request,
            }
        })
    };
    let explicit_consult = json!({"mode":"consult","tools":[],"readPaths":[],"writePaths":[],"maxToolCalls":0,"mcpServers":[]});
    let mut consult = request("consult");
    if sql_backend.is_none() {
        consult["profile"] = explicit_consult.clone();
    }
    let mut changes = vec![
        assignment("consult", consult),
        assignment("revoked", request("revoked")),
    ];
    let (rejected_assignment, busy_assignment, rejected_brief) = if let Some(backend) = sql_backend
    {
        use tofu_project::dispatch_repo_core::repo_batch_requests_derive;

        for (token, id, owner, tenant) in [
            (SQL_PROJECT_TOKEN, "owned-project", OWNER_ID, ""),
            (SQL_FOREIGN_TOKEN, "foreign-project", OWNER_ID + 1, ""),
            (
                SQL_TENANT_TOKEN,
                "tenant-project",
                OWNER_ID,
                "tenant-fixture",
            ),
        ] {
            sqlite_fixture_command(
                backend,
                "credential.create",
                id,
                json!({
                    "owner_user_id":owner,"tenant_id":tenant,"credential_id":id,"name":id,
                    "prefix":"tofu_live_","scopes":["chat"],"rate_limit_rpm":0,"rate_limit_tpd":0,
                    "created_at":now,"secret_hash":format!("{:x}", sha2::Sha256::digest(token)),
                }),
            );
        }
        let mut unsupported = request("unsupported");
        unsupported["budget"]["maxModelRequests"] = json!(2);
        changes.push(assignment("unsupported", unsupported));
        let mut undersized = request("undersized");
        undersized["budget"]["maxTokens"] = json!(1);
        changes.push(assignment("undersized", undersized));
        let mut foreign = assignment("foreign", request("consult"));
        foreign["value"]["grant"]["owner"] = json!(OWNER_ID + 1);
        sqlite_fixture_command(
            backend,
            "project.dispatch.commit",
            "foreign-grant",
            json!({
                "user_id":OWNER_ID + 1,"project_path":project,"head":{},"expected_revision":0,"changes":[foreign],
            }),
        );
        let batch_worker_budget =
            json!({"deadline":now + 60.0,"maxTokens":192,"maxModelRequests":1});
        let batch = json!({
            "projectPath":project,"coordinatorId":"lead","authorizationSource":source_witness,
            "objective":"Compare narrow options","budget":{"deadline":now + 60.0,"maxTokens":384,"maxModelRequests":2},
            "workers":[
                {"recipientId":"rejected","brief":"Compare the first option","model":"gpt-4.1","budget":batch_worker_budget},
                {"recipientId":"busy","brief":"Compare the second option","model":"gpt-4.1","budget":batch_worker_budget},
            ],
        });
        let ids: Vec<_> = (0..2)
            .map(|index| repo_batch_assignment_id(&batch_id, index).unwrap())
            .collect();
        let children = repo_batch_requests_derive(&batch).unwrap();
        let brief = children[0]["brief"].as_str().unwrap().to_owned();
        changes.extend(
            ids.iter()
                .zip(children)
                .map(|(id, request)| assignment(id, request)),
        );
        changes.push(json!({
            "collection":"batches","id":batch_id,"expected_version":0,
            "value":{"id":batch_id,"request":batch,"assignmentIds":ids},
        }));
        (ids[0].clone(), ids[1].clone(), brief)
    } else {
        changes.push(assignment("rejected", request("rejected")));
        ("rejected".to_owned(), String::new(), "rejected".to_owned())
    };
    let mut assignment_count = 0;
    let mut batch_count = 0;
    let mut append_grants = |revision, phase, mut changes: Vec<Value>, command_id| {
        let mut indexes = Vec::new();
        for grant in changes
            .iter_mut()
            .filter(|change| change["collection"] == "assignments")
        {
            assignment_count += 1;
            let sequence = assignment_count + batch_count;
            indexes.push(json!({
                "collection":"indexes","id":format!("assignments:order:{sequence:020}"),
                "expected_version":0,"value":{"sequence":sequence,"id":grant["id"]},
            }));
            if grant["id"] == "consult" {
                grant["id"] = json!(seg_key("consult"));
                grant["value"] = json!({
                    "record":grant["value"],"sequence":sequence,
                    "legacyMetadata":{"preserved":true},
                });
            } else {
                grant["value"]["sequence"] = json!(sequence);
            }
        }
        for batch in changes
            .iter_mut()
            .filter(|change| change["collection"] == "batches")
        {
            batch_count += 1;
            batch["id"] = json!(seg_key(batch["id"].as_str().unwrap()));
            batch["value"] =
                json!({"record":batch["value"],"sequence":assignment_count + batch_count});
        }
        changes.extend(indexes);
        client.command("project.dispatch.commit", json!({
            "user_id":OWNER_ID,"project_path":project,"expected_revision":revision,"changes":changes,
            "head":{"format":"tofu.project-dispatch-cutover/v2","phase":phase,"nextSequence":assignment_count + batch_count,
                "counts":{"assignments":assignment_count,"batches":batch_count,
                    "coordinatorSettlements":0,"requestBudgets":0,"scopeChanges":0}}
        }).as_object(), Some(command_id), None).unwrap();
    };
    append_grants(0, "copied", changes, "project-grants");
    let new_documents: std::collections::HashSet<_> =
        [browser_grant.clone(), browser_rework.clone()]
            .into_iter()
            .chain(browser_workers.iter().cloned())
            .collect();
    let read_assignment = move |storage: &StorageV2Client, id: &str| {
        let wrapped = id == "consult" || new_documents.contains(id);
        let storage_id = if wrapped { seg_key(id) } else { id.to_owned() };
        let mut envelope = storage.query("project.dispatch.get", json!({
            "user_id":OWNER_ID,"project_path":project,"collection":"assignments","id":storage_id
        }).as_object(), None, None).unwrap();
        if wrapped && !envelope.is_null() {
            envelope["segmented"] = envelope["value"].take();
            envelope["value"] = envelope["segmented"]["record"].clone();
            envelope["storageId"] = json!(storage_id);
        }
        envelope
    };
    assert!(client.command("turn.create_pair", json!({
        "user_id":OWNER_ID,"conversation_id":"consult","dispatch_mode":"project_dispatch_birth_v1",
        "command_id":"unpublished-consult","expected_conversation_revision":0,
        "project_birth":{"project_path":project,"assignment_id":"consult","assignment_version":1,"tenant":null}
    }).as_object(), Some("unpublished-consult"), None).is_err());
    assert!(read_assignment(&client, "consult")["value"]["execution"].is_null());
    append_grants(1, "ready", vec![], "publish-project-grants");
    let mut staged = std::collections::HashMap::new();
    let pre_staged = if sql_backend.is_some() {
        vec!["revoked"]
    } else {
        vec!["consult", "rejected", "revoked"]
    };
    for id in pre_staged {
        let command = format!("project-dispatch:{id}");
        let birth = client.command("turn.create_pair", json!({
            "user_id":OWNER_ID,"conversation_id":id,"dispatch_mode":"project_dispatch_birth_v1",
            "command_id":command,"expected_conversation_revision":0,
            "project_birth":{"project_path":project,"assignment_id":id,"assignment_version":1,"tenant":null}
        }).as_object(), Some(&command), None).unwrap();
        let attempt = birth["projectExecution"]["attemptId"]
            .as_str()
            .unwrap()
            .to_owned();
        let task = format!("conversation-attempt:{attempt}");
        dispatch_attempt_worker(
            &client,
            OWNER_ID,
            &attempt,
            now_unix_ms(),
            &format!("enqueue:{id}"),
        )
        .unwrap();
        staged.insert(id, task);
    }
    let revoked = read_assignment(&client, "revoked");
    let mut row = revoked["value"].clone();
    row["grant"]["revoked"] = json!(true);
    client.command("project.dispatch.commit", json!({
        "user_id":OWNER_ID,"project_path":project,"changes":[{"collection":"assignments","id":"revoked",
        "expected_version":revoked["version"],"value":row}]
    }).as_object(), Some("revoke-before-entry"), None).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let authority = Arc::clone(&client);
    let stored_provider_route = sql_backend.is_some();
    let provider_rejected_brief = rejected_brief.clone();
    let provider_rejected_assignment = rejected_assignment.clone();
    let browser_grant_id = browser_grant.clone();
    let browser_rework_id = browser_rework.clone();
    let browser_worker_ids = browser_workers.clone();
    let read_intent = read_assignment.clone();
    let provider = MockHttpServer::start(move |mut socket| {
        let (headers, request) = read_http_post_with_headers(&mut socket);
        if stored_provider_route {
            assert_eq!(request["model"], "gpt-4.1-wire-routed");
            assert!(headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("authorization")
                    && value == &format!("Bearer {SQL_MOCK_API_KEY}")));
        }
        let brief = request["messages"][0]["content"].as_str().unwrap();
        let id = if brief == provider_rejected_brief {
            provider_rejected_assignment.as_str()
        } else if brief == "browser-grant" {
            &browser_grant_id
        } else if brief == "browser-rework" {
            &browser_rework_id
        } else if brief.ends_with("\nbrowser-batch-one") {
            &browser_worker_ids[0]
        } else if brief.ends_with("\nbrowser-batch-two") {
            &browser_worker_ids[1]
        } else {
            brief
        };
        seen.lock().unwrap().push(brief.to_owned());
        assert_eq!(request["messages"].as_array().unwrap().len(), 1);
        assert!(request["tools"].is_null() || request["tools"] == json!([]));
        let reserved = if stored_provider_route
            && (id == provider_rejected_assignment
                || browser_worker_ids.iter().any(|child| child == id))
        {
            192
        } else {
            64
        };
        assert!(request["max_tokens"]
            .as_u64()
            .is_some_and(|tokens| tokens > 0 && tokens < reserved));
        let intent = read_intent(&authority, id);
        assert_eq!(
            intent["value"]["modelAttempts"][0]["phase"],
            "dispatch_intent"
        );
        assert_eq!(
            intent["value"]["modelAttempts"][0]["reserved_tokens"],
            reserved
        );
        if id == "consult" || id == browser_grant_id {
            let row = &intent["value"];
            let reservation = &row["modelAttempts"][0];
            let refusal = authority.command("project.dispatch.commit", json!({
                "user_id":OWNER_ID,"project_path":project,"project_model_settlement":{
                    "assignment_id":id,"conversation_id":row["request"]["recipientId"],
                    "turn_id":row["execution"]["turnId"],"attempt_id":row["execution"]["attemptId"],
                    "task_id":reservation["root_task_id"],"worker_claim":{
                        "worker_id":"fixture-stale-worker","fencing_token":1,
                    },"intent":reservation,"used_tokens":0,
                },
            }).as_object(), Some(&format!("fixture-refused-settlement:{id}")), None).unwrap_err();
            assert_eq!(refusal.code, "database_conflict");
            assert_eq!(read_intent(&authority, id), intent);
        }
        if id == provider_rejected_assignment {
            socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            return;
        }
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(&mut socket, &sse_text("Bounded answer")).unwrap();
        sse_chunk(&mut socket, "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n").unwrap();
        sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let provider_base_url = provider.base_url();
    let provider_override = if let Some(backend) = sql_backend {
        seed_sql_fixture_model_route(backend, &root.join("data"), &provider_base_url);
        ""
    } else {
        &provider_base_url
    };
    let child = ResidentChild::spawn(
        storage_cfg,
        &root.join("data"),
        &root.join("control.json"),
        provider_override,
        "worker-bounded-project",
        root.join("engine.stderr"),
    );
    let http = sql_backend.map(|_| ComposedHttp::start(root, storage_cfg));
    let receipt_url = format!("/api/v4/project/coordination/batches?path=%2Fproject&commandId={SQL_PROJECT_BATCH_COMMAND}");
    if let Some(http) = &http {
        let receipt = http.request("GET", &receipt_url, SQL_PROJECT_TOKEN, None, 200);
        let receipt = &receipt["data"]["batch"];
        assert_eq!(receipt["batchId"], batch_id);
        assert_eq!(
            receipt["assignments"][0]["assignmentId"],
            rejected_assignment
        );
        assert!(receipt["assignments"][0]["execution"].is_null());
        assert!(receipt["assignments"][1]["execution"].is_null());
        let hidden = http.request("GET", &receipt_url, SQL_TENANT_TOKEN, None, 200);
        assert!(hidden["data"]["batch"].is_null());
        let empty = "/api/v4/project/coordination/assignments?path=%2Fempty-documented-project";
        assert_eq!(
            http.request("GET", empty, SQL_PROJECT_TOKEN, None, 200)["data"]["assignments"],
            json!([])
        );
        client.command("project.dispatch.commit", json!({
            "user_id":OWNER_ID,"project_path":"/empty-documented-project","expected_revision":0,
            "head":{"dagPump":{}},"changes":[],
        }).as_object(), Some("another-project-owner-starts-the-head"), None).unwrap();
        assert_eq!(
            http.request("GET", empty, SQL_PROJECT_TOKEN, None, 200)["data"]["assignments"],
            json!([])
        );
        let dispatch =
            |kind, id, status| http.dispatch(SQL_PROJECT_TOKEN, project, kind, id, status);
        let response = dispatch("assignments", "unsupported", 501);
        assert_eq!(response["code"], "project_dispatch_scope_unavailable");
        assert!(read_assignment(&client, "unsupported")["value"]["execution"].is_null());
        http.dispatch(SQL_FOREIGN_TOKEN, project, "assignments", "consult", 401);
        let tenant = http.dispatch(SQL_TENANT_TOKEN, project, "assignments", "consult", 501);
        assert_eq!(tenant["code"], "project_dispatch_scope_unavailable");
        dispatch("assignments", "foreign", 404);
        assert!(read_assignment(&client, "consult")["value"]["execution"].is_null());

        let accepted = dispatch("assignments", "consult", 200);
        assert_eq!(accepted["data"]["dispatch"], "accepted");
        let execution = &accepted["data"]["execution"];
        let task = execution["taskId"].as_str().unwrap();
        assert_eq!(
            task,
            format!(
                "conversation-attempt:{}",
                execution["attemptId"].as_str().unwrap()
            )
        );
        assert_eq!(
            dispatch("assignments", "consult", 200)["data"]["execution"]["taskId"],
            task
        );
        staged.insert("consult", task.to_owned());
        let undersized = dispatch("assignments", "undersized", 200);
        assert_eq!(undersized["data"]["dispatch"], "accepted");
        let task = undersized["data"]["execution"]["taskId"].as_str().unwrap();
        staged.insert("undersized", task.to_owned());

        // Create the occupying turn on "busy" after boot so startup orphan recovery
        // does not retire it before the batch dispatch inspects live occupancy.
        client
            .command(
                "turn.create_pair",
                json!({
                    "user_id":OWNER_ID,"conversation_id":"busy","command_id":"busy",
                    "expected_conversation_revision":0,"input_actor":"human","input_kind":"input",
                    "input_projection":{"content":"Occupied recipient"},"config":{},
                })
                .as_object(),
                Some("busy"),
                None,
            )
            .unwrap();

        let batch = dispatch("batches", &batch_id, 200);
        assert_eq!(batch["data"]["dispatches"][0]["status"], "accepted");
        assert_eq!(batch["data"]["dispatches"][1]["status"], "deferred");
        let task = batch["data"]["assignments"][0]["execution"]["taskId"]
            .as_str()
            .unwrap();
        assert_eq!(
            dispatch("batches", &batch_id, 200)["data"]["assignments"][0]["execution"]["taskId"],
            task
        );
        assert!(read_assignment(&client, &busy_assignment)["value"]["execution"].is_null());
        staged.insert("rejected", task.to_owned());
    }
    let mut terminal = vec![
        ("consult", "succeeded"),
        ("rejected", "failed"),
        ("revoked", "cancelled"),
    ];
    if sql_backend.is_some() {
        terminal.push(("undersized", "failed"));
    }
    for (id, expected) in terminal {
        let job = wait_until(id, || {
            let job = read_worker_job(&client, &staged[id]);
            matches!(
                job["status"].as_str(),
                Some("cancelled" | "failed" | "succeeded")
            )
            .then_some(job)
        });
        assert_eq!(
            job["status"],
            expected,
            "{job}; worker stderr: {}",
            fs::read_to_string(root.join("engine.stderr")).unwrap_or_default()
        );
    }
    let mut observed = calls.lock().unwrap().clone();
    observed.sort();
    let mut expected = vec!["consult".to_owned(), rejected_brief];
    expected.sort();
    assert_eq!(
        observed,
        expected,
        "batch job: {}; grant: {}",
        read_worker_job(&client, &staged["rejected"]),
        read_assignment(&client, &rejected_assignment)
    );
    let settled = read_assignment(&client, "consult");
    assert_eq!(settled["segmented"]["legacyMetadata"]["preserved"], true);
    assert_eq!(settled["segmented"]["sequence"], 1);
    assert_eq!(settled["value"]["modelAttempts"][0]["phase"], "settled");
    assert_eq!(settled["value"]["modelAttempts"][0]["reported_tokens"], 16);
    assert_eq!(settled["value"]["modelAttempts"][0]["usage_complete"], true);
    let rejected = read_assignment(&client, &rejected_assignment);
    let receipt = &rejected["value"]["modelAttempts"].as_array().unwrap();
    assert_eq!(receipt.len(), 1);
    assert_eq!(receipt[0]["phase"], "settled");
    assert_eq!(receipt[0]["usage_complete"], false);
    assert_eq!(receipt[0]["reported_tokens"], 0);
    if let Some(http) = &http {
        let undersized = read_assignment(&client, "undersized");
        assert_eq!(
            undersized["value"]["modelAttempts"][0]["phase"], "settled",
            "{undersized}"
        );
        assert_eq!(
            undersized["value"]["modelAttempts"][0]["usage_complete"],
            true
        );
        assert_eq!(
            undersized["value"]["modelAttempts"][0]["reported_tokens"],
            0
        );
        let terminal = http.dispatch(SQL_PROJECT_TOKEN, project, "assignments", "consult", 200);
        assert_eq!(terminal["data"]["execution"]["taskId"], staged["consult"]);
        let terminal = http.dispatch(SQL_PROJECT_TOKEN, project, "batches", &batch_id, 200);
        assert_eq!(
            terminal["data"]["assignments"][0]["execution"]["taskId"],
            staged["rejected"]
        );
        assert_eq!(terminal["data"]["dispatches"][1]["status"], "deferred");
        let receipt = http.request("GET", &receipt_url, SQL_PROJECT_TOKEN, None, 200);
        assert_eq!(
            receipt["data"]["batch"]["assignments"][0]["execution"]["taskId"],
            staged["rejected"]
        );
        assert_eq!(
            read_assignment(&client, &rejected_assignment)["value"]["modelAttempts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    assert_eq!(
        read_assignment(&client, "revoked")["value"]["modelAttempts"],
        json!([])
    );
    let stored_turn = client.query("turn.get", json!({
        "conversation_id":"consult","turn_id":settled["value"]["execution"]["turnId"],"user_id":OWNER_ID,
    }).as_object(), None, None).unwrap();
    assert_eq!(stored_turn["projection"]["content"], "Bounded answer");
    let revision = tofu_contracts::project_dispatch::result_revision(&stored_turn).unwrap();
    let dependency = json!({"assignmentId":"consult","grantRevision":2,"resultRevision":revision});
    let dependency_grant = |id| {
        let mut request = request(id);
        request["dependencies"] = json!([dependency]);
        assignment(id, request)
    };
    let mut rework = request("linked-rework");
    rework["reworkOf"] = dependency.clone();
    append_grants(
        2,
        "ready",
        vec![
            dependency_grant("dependent"),
            dependency_grant("after-review-changed"),
            assignment("linked-rework", rework),
        ],
        "dependent-grants",
    );
    let birth = |id: &str, nonce: &str| {
        client.command("turn.create_pair", json!({
            "user_id":OWNER_ID,"conversation_id":id,"dispatch_mode":"project_dispatch_birth_v1",
            "command_id":format!("project-dispatch:{id}"),"expected_conversation_revision":0,
            "project_birth":{"project_path":project,"assignment_id":id,"assignment_version":1,"tenant":null}
        }).as_object(), Some(nonce), None)
    };
    let enqueue = |id: &str, attempt: &Value, nonce: &str| {
        client.command("turn.attempt.dispatch_worker", json!({
            "user_id":OWNER_ID,"attempt_id":attempt,"project_assignment":id,
            "principal":{"kind":"user","subject_id":OWNER_ID.to_string(),"owner_user_id":OWNER_ID,
                "tenant_id":null,"scopes":[]}
        }).as_object(), Some(nonce), None)
    };
    if let Some(http) = &http {
        let pending = http.dispatch(SQL_PROJECT_TOKEN, project, "assignments", "dependent", 200);
        assert_eq!(pending["data"]["dispatch"], "deferred", "{pending}");
        assert_eq!(
            pending["data"]["dependencyStates"][0]["status"],
            "waiting_review"
        );
    }
    assert!(birth("dependent", "dependent-before-review").is_err());
    assert!(read_assignment(&client, "dependent")["value"]["execution"].is_null());

    let review = |id, decision, revision, nonce| {
        let current = read_assignment(&client, id);
        let mut row = current["value"].clone();
        row["review"] = json!({"decision":decision,"note":"","resultRevision":revision});
        let (storage_id, updated) = if let Some(storage_id) = current["storageId"].as_str() {
            let mut stored = current["segmented"].clone();
            stored["record"] = row;
            (storage_id, stored)
        } else {
            (id, row)
        };
        client.command("project.dispatch.commit", json!({
            "user_id":OWNER_ID,"project_path":project,"changes":[{
                "collection":"assignments","id":storage_id,"expected_version":current["version"],"value":updated
            }]
        }).as_object(), Some(nonce), None).unwrap();
    };
    if let Some(http) = &http {
        let review_request = json!({
            "projectPath":project,"assignmentId":"consult","expectedRevision":2,
            "decision":"accept","note":"","resultRevision":revision,
        });
        let endpoint = "/api/v4/project/coordination/assignments/review";
        let mut stale = review_request.clone();
        stale["resultRevision"] = json!(revision + 1);
        http.request("POST", endpoint, SQL_PROJECT_TOKEN, Some(stale), 409);
        let accepted = http.request(
            "POST",
            endpoint,
            SQL_PROJECT_TOKEN,
            Some(review_request.clone()),
            200,
        );
        assert_eq!(accepted["data"]["review"]["decision"], "accept");
        let version = read_assignment(&client, "consult")["version"].clone();
        http.request(
            "POST",
            endpoint,
            SQL_PROJECT_TOKEN,
            Some(review_request),
            200,
        );
        assert_eq!(read_assignment(&client, "consult")["version"], version);
        let list = "/api/v4/project/coordination/assignments?path=%2Fproject";
        let page = http.request("GET", list, SQL_PROJECT_TOKEN, None, 200);
        let visible = page["data"]["assignments"].as_array().unwrap();
        let consult = visible
            .iter()
            .find(|row| row["assignmentId"] == "consult")
            .unwrap();
        assert_eq!(consult["review"]["decision"], "accept");
        assert_eq!(consult["execution"]["result"]["content"], "Bounded answer");
        assert!(consult["request"]["authorizationSource"].is_null());
        let exact = format!("{list}&assignmentId=consult");
        let lookup = http.request("GET", &exact, SQL_PROJECT_TOKEN, None, 200);
        let row = &lookup["data"]["assignments"][0];
        assert_eq!(row["review"]["decision"], "accept");
        assert_eq!(row["request"]["authorizationSource"], source_witness);
        http.request("GET", &exact, SQL_TENANT_TOKEN, None, 404);
    } else {
        review("consult", "accept", revision, "review-prerequisite");
    }
    let dependent_attempt = if let Some(http) = &http {
        let accepted = http.dispatch(SQL_PROJECT_TOKEN, project, "assignments", "dependent", 200);
        assert_eq!(accepted["data"]["dispatch"], "accepted", "{accepted}");
        assert_eq!(accepted["data"]["dependencyStates"][0]["status"], "ready");
        accepted["data"]["execution"]["attemptId"].clone()
    } else {
        let accepted = birth("dependent", "birth-reviewed-dependent").unwrap();
        let attempt = accepted["projectExecution"]["attemptId"].clone();
        enqueue("dependent", &attempt, "enqueue-reviewed-dependent").unwrap();
        attempt
    };
    let dependent_task = format!(
        "conversation-attempt:{}",
        dependent_attempt.as_str().unwrap()
    );
    let completed = wait_until("reviewed dependency enters the resident", || {
        let job = read_worker_job(&client, &dependent_task);
        matches!(
            job["status"].as_str(),
            Some("cancelled" | "failed" | "succeeded")
        )
        .then_some(job)
    });
    assert_eq!(completed["status"], "succeeded", "{completed}");
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|prompt| *prompt == "dependent")
            .count(),
        1
    );

    let staged = birth("after-review-changed", "birth-before-review-changes").unwrap();
    let attempt = &staged["projectExecution"]["attemptId"];
    let head_identity =
        json!({"user_id":OWNER_ID,"project_path":project,"collection":"head","id":"root"});
    let before_link = client
        .query(
            "project.dispatch.get",
            head_identity.as_object(),
            None,
            None,
        )
        .unwrap();
    let mut next_head = before_link["value"]["state"].clone();
    let sequence = next_head["nextSequence"].as_u64().unwrap() + 1;
    next_head["nextSequence"] = json!(sequence);
    next_head["counts"]["assignments"] =
        json!(next_head["counts"]["assignments"].as_u64().unwrap() + 1);
    let mut denied = request("linked-rework");
    denied["reworkOf"] = dependency.clone();
    let denied = assignment("unreviewed-linked-grant", denied);
    let changes = tofu_project::dispatch_repo_ext::seg_build_changes(
        "assignments",
        &denied["value"],
        sequence as i64,
        0,
        true,
        &json!({}),
    );
    assert!(client.command("project.dispatch.commit", json!({
        "user_id":OWNER_ID,"project_path":project,"expected_revision":before_link["version"],
        "head":next_head,"changes":changes,"verify_linked_rework":true,
    }).as_object(), Some("unreviewed-linked-grant"), None).is_err());
    assert_eq!(
        client
            .query(
                "project.dispatch.get",
                head_identity.as_object(),
                None,
                None
            )
            .unwrap(),
        before_link
    );
    assert!(client
        .query(
            "project.dispatch.get",
            json!({
                "user_id":OWNER_ID,"project_path":project,"collection":"assignments",
                "id":seg_key("unreviewed-linked-grant"),
            })
            .as_object(),
            None,
            None
        )
        .unwrap()
        .is_null());

    assert!(birth("linked-rework", "linked-rework-before-review").is_err());
    assert!(read_assignment(&client, "linked-rework")["value"]["execution"].is_null());
    review("consult", "rework", revision, "request-prerequisite-rework");
    let rework = birth("linked-rework", "linked-rework-after-review").unwrap();
    let rework_attempt = &rework["projectExecution"]["attemptId"];
    enqueue("linked-rework", rework_attempt, "enqueue-linked-rework").unwrap();
    let linked_task = format!("conversation-attempt:{}", rework_attempt.as_str().unwrap());
    let linked = wait_until("exact reviewed rework reaches the resident", || {
        let job = read_worker_job(&client, &linked_task);
        matches!(
            job["status"].as_str(),
            Some("failed" | "cancelled" | "succeeded")
        )
        .then_some(job)
    });
    assert_eq!(linked["status"], "succeeded", "{linked}");
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|prompt| *prompt == "linked-rework")
            .count(),
        1
    );
    enqueue("after-review-changed", attempt, "enqueue-after-rework").unwrap();
    let task = format!("conversation-attempt:{}", attempt.as_str().unwrap());
    let completed = wait_until("born worker retains its prerequisite", || {
        let job = read_worker_job(&client, &task);
        matches!(
            job["status"].as_str(),
            Some("failed" | "cancelled" | "succeeded")
        )
        .then_some(job)
    });
    assert_eq!(completed["status"], "succeeded", "{completed}");
    child.terminate_and_expect_clean_exit();

    let dependent = read_assignment(&client, "dependent");
    let dependent_turn = client.query("turn.get", json!({
        "user_id":OWNER_ID,"conversation_id":"dependent","turn_id":dependent["value"]["execution"]["turnId"],
    }).as_object(), None, None).unwrap();
    let dependent_revision =
        tofu_contracts::project_dispatch::result_revision(&dependent_turn).unwrap();
    review(
        "dependent",
        "accept",
        dependent_revision,
        "review-dependent",
    );
    let child_grant = |id| {
        let mut request = request(id);
        request["dependencies"] = json!([{
            "assignmentId":"dependent","grantRevision":2,"resultRevision":dependent_revision,
        }]);
        assignment(id, request)
    };
    append_grants(
        3,
        "ready",
        vec![
            child_grant("after-withdrawal"),
            child_grant("queued-before-withdrawal"),
        ],
        "transitive-dependency-grants",
    );
    assert!(birth("after-withdrawal", "transitive-review-still-pending").is_err());
    review("consult", "accept", revision, "restore-prerequisite-review");
    let to_queue = birth("after-withdrawal", "birth-before-withdrawal").unwrap();
    let queued = birth("queued-before-withdrawal", "birth-queued-before-withdrawal").unwrap();
    let queued_attempt = &queued["projectExecution"]["attemptId"];
    enqueue(
        "queued-before-withdrawal",
        queued_attempt,
        "enqueue-before-withdrawal",
    )
    .unwrap();
    if let Some(http) = &http {
        let endpoint = "/api/v4/project/coordination/assignments/revoke";
        let request = json!({"projectPath":project,"assignmentId":"consult","expectedRevision":2});
        http.request(
            "POST",
            endpoint,
            SQL_PROJECT_TOKEN,
            Some(request.clone()),
            200,
        );
        let revoked = read_assignment(&client, "consult");
        assert_eq!(revoked["value"]["grant"]["revoked"], true);
        assert_eq!(revoked["value"]["grant"]["revision"], 3);
        http.request("POST", endpoint, SQL_PROJECT_TOKEN, Some(request), 200);
        assert_eq!(
            revoked["version"],
            read_assignment(&client, "consult")["version"]
        );
    } else {
        let current = read_assignment(&client, "consult");
        let mut withdrawn = current["segmented"].clone();
        withdrawn["record"]["grant"]["revoked"] = json!(true);
        client.command("project.dispatch.commit", json!({
            "user_id":OWNER_ID,"project_path":project,"changes":[{
                "collection":"assignments","id":current["storageId"],"expected_version":current["version"],"value":withdrawn
            }]
        }).as_object(), Some("withdraw-review-prerequisite"), None).unwrap();
    }
    if let Some(http) = &http {
        let exact = "/api/v4/project/coordination/assignments?path=%2Fproject&assignmentId=consult";
        let lookup = http.request("GET", exact, SQL_PROJECT_TOKEN, None, 200);
        assert_eq!(lookup["data"]["assignments"][0]["revoked"], true);
        assert_eq!(lookup["data"]["assignments"][0]["grantRevision"], 3);
    }
    assert!(enqueue(
        "after-withdrawal",
        &to_queue["projectExecution"]["attemptId"],
        "enqueue-after-withdrawal"
    )
    .is_err());
    let child = ResidentChild::spawn(
        storage_cfg,
        &root.join("data"),
        &root.join("control.json"),
        provider_override,
        "worker-review-withdrawn",
        root.join("withdrawn-engine.stderr"),
    );
    let task = format!("conversation-attempt:{}", queued_attempt.as_str().unwrap());
    let terminal = wait_until(
        "withdrawn transitive prerequisite fences paid entry",
        || {
            let job = read_worker_job(&client, &task);
            matches!(
                job["status"].as_str(),
                Some("failed" | "cancelled" | "succeeded")
            )
            .then_some(job)
        },
    );
    assert_ne!(terminal["status"], "succeeded", "{terminal}");
    assert!(
        read_assignment(&client, "queued-before-withdrawal")["value"]["modelAttempts"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(!calls
        .lock()
        .unwrap()
        .iter()
        .any(|prompt| prompt == "queued-before-withdrawal"));
    if let Some(http) = &http {
        let single = "/api/v4/project/coordination/assignments";
        let batch = "/api/v4/project/coordination/batches";
        let post = |endpoint, command, body, status| {
            http.request_with_auth(
                "POST",
                endpoint,
                &format!("Authorization: Bearer {SQL_PROJECT_TOKEN}\r\nIdempotency-Key: {command}"),
                Some(body),
                &[status],
            )
        };
        let mut requested = request("browser-grant");
        requested["profile"] = explicit_consult;
        requested["budget"]["deadline"] = json!(now_unix_ms() as f64 / 1000.0 + 60.0);
        http.request(
            "POST",
            single,
            SQL_PROJECT_TOKEN,
            Some(requested.clone()),
            400,
        );
        let mut stale = requested.clone();
        stale["authorizationSource"]["projectionRevision"] =
            json!(source_witness["projectionRevision"].as_u64().unwrap() + 1);
        post(single, "stale-browser", stale, 409);
        let first = post(single, "browser-grant", requested.clone(), 200);
        assert_eq!(first["data"]["dispatch"], "accepted");
        assert_eq!(first["data"]["assignmentId"], browser_grant);
        let retry = post(single, "browser-grant", requested.clone(), 200);
        assert_eq!(
            retry["data"]["execution"]["attemptId"],
            first["data"]["execution"]["attemptId"]
        );
        let lookup = format!("{single}?path=%2Fproject&commandId=browser-grant");
        let receipt = http.request("GET", &lookup, SQL_PROJECT_TOKEN, None, 200);
        assert_eq!(receipt["data"]["assignments"][0]["request"], requested);
        let mut changed = requested.clone();
        changed["brief"] = json!("A conflicting retry");
        post(single, "browser-grant", changed, 409);

        let child_budget = json!({"deadline":requested["budget"]["deadline"],"maxTokens":192,"maxModelRequests":1});
        let batch_request = json!({
            "projectPath":project,"coordinatorId":"lead","authorizationSource":source_witness,
            "objective":"Compare browser choices",
            "budget":{"deadline":requested["budget"]["deadline"],"maxTokens":384,"maxModelRequests":2},
            "workers":[
                {"recipientId":"browser-batch-one","brief":"browser-batch-one","model":"gpt-4.1","budget":child_budget},
                {"recipientId":"browser-batch-two","brief":"browser-batch-two","model":"gpt-4.1","budget":child_budget},
            ]
        });
        let mut invalid = batch_request.clone();
        invalid["workers"][1]["recipientId"] = json!("not-an-owned-conversation");
        post(batch, "invalid-browser-batch", invalid, 409);
        let invalid_lookup = format!("{batch}?path=%2Fproject&commandId=invalid-browser-batch");
        assert!(
            http.request("GET", &invalid_lookup, SQL_PROJECT_TOKEN, None, 200)["data"]["batch"]
                .is_null()
        );
        let invalid_id =
            repo_batch_identity("project.dispatch.v1", &key, "invalid-browser-batch").unwrap();
        let invalid_child = repo_batch_assignment_id(&invalid_id, 0).unwrap();
        for id in [invalid_child.clone(), seg_key(&invalid_child)] {
            assert!(read_assignment(&client, &id).is_null());
        }
        let admitted = post(batch, "browser-batch", batch_request.clone(), 200);
        assert_eq!(admitted["data"]["batchId"], browser_batch);
        let reread = post(batch, "browser-batch", batch_request, 200);
        for (ordinal, id) in browser_workers.iter().enumerate() {
            assert_eq!(
                admitted["data"]["dispatches"][ordinal]["status"],
                "accepted"
            );
            assert_eq!(
                admitted["data"]["assignments"][ordinal]["assignmentId"],
                *id
            );
            assert_eq!(
                reread["data"]["assignments"][ordinal]["execution"]["attemptId"],
                admitted["data"]["assignments"][ordinal]["execution"]["attemptId"]
            );
        }
        for id in std::iter::once(&browser_grant).chain(&browser_workers) {
            let done = wait_until("HTTP-authorized consultation settles once", || {
                let row = read_assignment(&client, id);
                (row["value"]["modelAttempts"][0]["phase"] == "settled").then_some(row)
            });
            assert_eq!(done["value"]["modelAttempts"].as_array().unwrap().len(), 1);
            assert_eq!(done["value"]["modelAttempts"][0]["reported_tokens"], 16);
            assert_eq!(done["segmented"]["record"]["id"], *id);
        }

        let predecessor = read_assignment(&client, &browser_grant);
        let predecessor_task = format!(
            "conversation-attempt:{}",
            predecessor["value"]["execution"]["attemptId"]
                .as_str()
                .unwrap()
        );
        let finished = wait_until("browser rework predecessor has a completed Turn", || {
            let job = read_worker_job(&client, &predecessor_task);
            matches!(
                job["status"].as_str(),
                Some("failed" | "cancelled" | "succeeded")
            )
            .then_some(job)
        });
        assert_eq!(finished["status"], "succeeded", "{finished}");
        let predecessor_turn = client
            .query(
                "turn.get",
                json!({
                    "user_id":OWNER_ID,"conversation_id":"browser-grant",
                    "turn_id":predecessor["value"]["execution"]["turnId"],
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let result_revision =
            tofu_contracts::project_dispatch::result_revision(&predecessor_turn).unwrap();
        let mut rework = request("browser-rework");
        rework["reworkOf"] = json!({"assignmentId":browser_grant,"grantRevision":1,"resultRevision":result_revision});
        post(single, "browser-rework", rework.clone(), 409);
        assert!(read_assignment(&client, &browser_rework).is_null());
        let review_path = "/api/v4/project/coordination/assignments/review";
        http.request(
            "POST",
            review_path,
            SQL_PROJECT_TOKEN,
            Some(json!({
                "projectPath":project,"assignmentId":browser_grant,"expectedRevision":1,
                "decision":"rework","note":"","resultRevision":result_revision,
            })),
            200,
        );
        let admitted = post(single, "browser-rework", rework.clone(), 200);
        let replay = post(single, "browser-rework", rework, 200);
        assert_eq!(admitted["data"]["assignmentId"], browser_rework);
        assert_eq!(
            admitted["data"]["execution"]["attemptId"],
            replay["data"]["execution"]["attemptId"]
        );
        let done = wait_until("HTTP-authenticated linked rework settles", || {
            let row = read_assignment(&client, &browser_rework);
            (row["value"]["modelAttempts"][0]["phase"] == "settled").then_some(row)
        });
        assert_eq!(done["value"]["modelAttempts"].as_array().unwrap().len(), 1);
        assert_eq!(done["value"]["modelAttempts"][0]["reported_tokens"], 16);

        let scope = "/api/v4/project/coordination/scope-changes";
        let command = "browser-withdraw-completed-and-unstarted";
        let request = json!({
            "projectPath":project,"coordinatorId":"lead","authorizationSource":source_witness,
            "kind":"shrink","note":"Close the comparison and cancel the unstarted consultation",
            "targets":[{"assignmentId":browser_grant,"grantRevision":1},{"assignmentId":"after-withdrawal","grantRevision":2}],
        });
        http.request("POST", scope, SQL_TENANT_TOKEN, Some(request.clone()), 501);
        let attempt_id = &to_queue["projectExecution"]["attemptId"];
        let task_id = format!("conversation-attempt:{}", attempt_id.as_str().unwrap());
        assert!(read_worker_job(&client, &task_id).is_null());
        let unauthorized = client.command("turn.attempt.dispatch_worker", json!({
            "user_id":OWNER_ID,"attempt_id":attempt_id,"project_scope_change_id":"uncommitted-scope",
            "principal":{"kind":"user","subject_id":OWNER_ID.to_string(),"owner_user_id":OWNER_ID,"tenant_id":null,"scopes":[]},
        }).as_object(), Some("no-scope-no-cancellation-job"), None).unwrap_err();
        assert_eq!(unauthorized.code, "database_conflict");
        assert!(read_worker_job(&client, &task_id).is_null());
        let response = post(scope, command, request.clone(), 200);
        assert_eq!(
            response["data"]["revocations"][0]["cancellation"]["state"], "terminal",
            "{response}"
        );
        assert!(
            matches!(
                response["data"]["revocations"][1]["cancellation"]["state"].as_str(),
                Some("signaled" | "terminal")
            ),
            "{response}"
        );
        let queued = read_worker_job(&client, &task_id);
        assert!(
            queued["cancelRequestedAtMs"]
                .as_u64()
                .is_some_and(|at| at > 0),
            "{queued}"
        );
        let retry = format!("{scope}/retry");
        let view = wait_until("scope cancellation settles the unstarted Attempt", || {
            let response = http.request(
                "POST",
                &retry,
                SQL_PROJECT_TOKEN,
                Some(json!({
                    "projectPath":project,"changeId":response["data"]["changeId"],
                })),
                200,
            );
            (response["data"]["stopConfirmed"] == true).then(|| response["data"].clone())
        });
        assert_eq!(
            view["revocations"][1]["cancellation"]["state"], "terminal",
            "{view}"
        );
        assert_eq!(view["notifications"].as_array().unwrap().len(), 2);
        for notice in view["notifications"].as_array().unwrap() {
            assert_eq!(notice["state"], "submitted", "{view}");
            assert_eq!(
                notice["messageEvidence"]["id"], notice["messageId"],
                "{view}"
            );
            assert_eq!(notice["messageEvidence"]["state"], "submitted");
        }
        assert_eq!(post(scope, command, request, 200)["data"], view);
        let history = format!("{scope}?path=%2Fproject&commandId={command}");
        assert_eq!(
            http.request("GET", &history, SQL_PROJECT_TOKEN, None, 200)["data"]["scopeChanges"],
            json!([view])
        );
        assert_eq!(
            http.request("GET", &history, SQL_TENANT_TOKEN, None, 200)["data"]["scopeChanges"],
            json!([])
        );
        assert!(
            read_assignment(&client, "after-withdrawal")["value"]["modelAttempts"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(!calls
            .lock()
            .unwrap()
            .iter()
            .any(|prompt| prompt == "after-withdrawal"));
    }
    child.terminate_and_expect_clean_exit();
    drop(provider);
    settled["value"]["execution"].clone()
}

#[test]
fn resident_serve_preserves_the_bound_attempt_on_legacy_project_takeover() {
    let root = unique_test_dir("project-dispatch-takeover");
    let storage_cfg = root.join("storage.json");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let conversation = "project-dispatch-takeover";
    let (turn_id, attempt_id, task_id) = enqueue_turn(
        &client,
        conversation,
        "Preserve the original project association",
        json!({
            "model":"gpt-4.1",
            "_projectDispatchAdmission":{"assignmentId":"old-grant","revision":1},
        }),
        conversation,
    );
    let legacy_worker = "legacy-project-worker";
    let job = claim_next_worker_job(
        &client,
        legacy_worker,
        &["conversation-attempt"],
        now_unix_ms(),
        60_000,
        "claim-legacy-project-worker",
    )
    .unwrap();
    assert_eq!(job["taskId"], task_id);
    let claim = WorkerClaim::from_job_document(&job, legacy_worker).unwrap();
    let started = start_attempt(
        &client,
        OWNER_ID,
        &attempt_id,
        &task_id,
        &claim,
        None,
        "start-legacy-project-worker",
    )
    .unwrap();
    assert_eq!(started["status"], "running");
    client.close();
    let db = IsolatedTofuDb::open_or_init(db.shutdown());
    db.write_storage_config(&storage_cfg);
    let client = db.client();
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&provider_calls);
    let provider = MockHttpServer::start(move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
    });
    let child = ResidentChild::spawn(
        &storage_cfg,
        &root.join("data"),
        &root.join("control.json"),
        &provider.base_url(),
        "worker-project-dispatch-takeover",
        root.join("engine.stderr"),
    );
    let closed = wait_until("legacy project job retirement", || {
        let job = read_worker_job(&client, &task_id);
        matches!(
            job["status"].as_str(),
            Some("cancelled" | "failed" | "succeeded")
        )
        .then_some(job)
    });
    child.terminate_and_expect_clean_exit();
    let turn = read_turn_record(&client, OWNER_ID, conversation, &turn_id).unwrap();
    assert_eq!(turn["currentAttemptId"], attempt_id);
    assert_eq!(turn["status"], "interrupted");
    assert_eq!(turn["settlement"]["cause"], "server_restart");
    assert_eq!(
        read_attempt(&client, OWNER_ID, &attempt_id, false).unwrap()["status"],
        "interrupted"
    );
    assert_eq!(closed["status"], "cancelled");
    assert_eq!(
        closed["error"]["code"],
        "project_dispatch_runtime_unavailable"
    );
    assert_eq!(provider_calls.load(Ordering::Relaxed), 0);
    drop(provider);
    db.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resident_serve_interrupts_a_previously_queued_project_dispatch_before_provider_entry() {
    let root = unique_test_dir("project-dispatch-fence");
    let storage_cfg = root.join("storage.json");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    db.write_storage_config(&storage_cfg);
    let client = db.client();
    let (guarded_turn, guarded_attempt, guarded_task) = enqueue_turn(
        &client,
        "project-consultation",
        "A bounded project grant must not enter the generic runner.",
        json!({
            "model":"gpt-4.1",
            "_projectDispatchAdmission":{"assignmentId":"old-grant","revision":1},
            "executionLimits":{"max_tokens":128,"max_model_requests":1,"max_tool_calls":0},
        }),
        "queued-project-dispatch",
    );
    let (_, _, ordinary_task) = enqueue_turn(
        &client,
        "ordinary-chat",
        "This ordinary request may continue.",
        json!({"model":"gpt-4.1"}),
        "ordinary-after-refusal",
    );

    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let prompt = request["messages"][0]["content"].clone();
        observed.lock().unwrap().push(prompt);
        socket.write_all(ONE_SHOT_SSE_HEAD).unwrap();
        sse_chunk(&mut socket, &sse_text("ordinary answer")).unwrap();
        sse_chunk(&mut socket, &sse_finish("stop")).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let child = ResidentChild::spawn(
        &storage_cfg,
        &root.join("data"),
        &root.join("control.json"),
        &provider.base_url(),
        "worker-project-dispatch-fence",
        root.join("engine.stderr"),
    );

    let guarded = wait_until("project dispatch interruption receipt", || {
        let job = read_worker_job(&client, &guarded_task);
        matches!(
            job["status"].as_str(),
            Some("cancelled" | "failed" | "succeeded")
        )
        .then_some(job)
    });
    assert_eq!(guarded["status"], "cancelled");
    assert_eq!(
        guarded["error"]["code"],
        "project_dispatch_runtime_unavailable"
    );
    let attempt = read_attempt(&client, OWNER_ID, &guarded_attempt, false).unwrap();
    assert_eq!(attempt["status"], "interrupted");
    let turn = read_turn_record(&client, OWNER_ID, "project-consultation", &guarded_turn).unwrap();
    assert_eq!(
        turn["settlement"]["cause"],
        "project_dispatch_runtime_unavailable"
    );
    let events = read_all_task_events(&client, &guarded_task).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"]["type"], "aborted");
    wait_until("ordinary Turn completion", || {
        let job = read_worker_job(&client, &ordinary_task);
        (job["status"] == "succeeded").then_some(())
    });
    assert_eq!(
        *calls.lock().unwrap(),
        vec![json!("This ordinary request may continue.")]
    );

    child.terminate_and_expect_clean_exit();
    drop(provider);
    db.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resident_github_wake_and_probe_route_only_the_authenticated_owner_to_its_child() {
    use std::os::unix::fs::PermissionsExt;

    let root = unique_test_dir("github-outbox-wake");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let storage_config = root.join("storage.json");
    db.write_storage_config(&storage_config);
    let data = root.join("data");
    fs::create_dir(&data).unwrap();
    let control = root.join("control.json");
    let stderr_path = root.join("engine.log");
    let mcp_host = root.join("mcp-host.sh");
    fs::write(
        &mcp_host,
        r#"#!/bin/sh
test "$1" = "--native-network-owner" && test "$2" = "7" || exit 2
test "$3" = "--native-network-config" && test -d "$4" || exit 3
test "$5" = "--channel-storage-config" && test -r "$6" || exit 4
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
      *'"method":"channel_outbox_wake"'*'"owner_user_id":7'*)
        printf x >> "$4/wake-requests"
        printf '{"id":%s,"result":{"woken":true}}\n' "$id"
        ;;
      *'"method":"channel_github_account_probe"'*)
        case "$line" in *'"owner_user_id":7'*) ;; *) exit 6 ;; esac
        case "$line" in *'"token":"fixture-account-token"'*) ;; *) exit 7 ;; esac
        printf x >> "$4/account-probe-requests"
        printf '{"id":%s,"result":{"account":{"identity":{"uid":"19"}}}}\n' "$id"
        ;;
      *) exit 5 ;;
    esac
done
"#,
    )
    .unwrap();
    fs::set_permissions(&mcp_host, fs::Permissions::from_mode(0o755)).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-engine-e2e-host"))
        .args(["serve", "--storage-config"])
        .arg(&storage_config)
        .arg("--data-root")
        .arg(&data)
        .arg("--control-file")
        .arg(&control)
        .arg("--mcp-host-bin")
        .arg(&mcp_host)
        .args(["--provider-base-url", "http://127.0.0.1:9"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::create(&stderr_path).unwrap()))
        .spawn()
        .unwrap();
    let readiness = wait_for_ready_line(&mut child, &stderr_path);
    let child = ResidentChild {
        child,
        readiness,
        stderr_path,
    };
    let endpoint = ControlEndpoint::from_file(&control).unwrap();
    let log = data.join("wake-requests");
    wait_until("resident startup GitHub wake", || {
        (fs::read(&log).ok()?.len() == 1).then_some(())
    });
    let foreign = CommandControlClient::call(
        &endpoint,
        "channel_outbox_wake",
        "",
        OWNER_ID + 1,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(foreign["woken"], false);
    let channels = CommandControlClient::call(
        &endpoint,
        "channel_outbox_state",
        "",
        OWNER_ID,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(channels["channels"], json!(["github"]));
    let owner = CommandControlClient::call(
        &endpoint,
        "channel_outbox_wake",
        "",
        OWNER_ID,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(owner["woken"], true);
    wait_until("resident owner GitHub wake", || {
        (fs::read(&log).ok()?.len() == 2).then_some(())
    });
    let probe = |owner| {
        CommandControlClient::call(
            &endpoint,
            "channel_github_account_probe",
            "",
            owner,
            json!({"token":"fixture-account-token","plan":{}}),
            None,
        )
    };
    let path = data.join("account-probe-requests");
    assert_eq!(probe(OWNER_ID + 1).unwrap_err().code, "control_refused");
    assert!(!path.exists());
    assert_eq!(probe(OWNER_ID).unwrap()["account"]["identity"]["uid"], "19");
    assert_eq!(fs::read(&path).unwrap(), b"x");
    child.terminate_and_expect_clean_exit();
    db.shutdown();
    let _ = fs::remove_dir_all(root);
}
