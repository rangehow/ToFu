//! A saved absolute deadline stops active ordinary Attempts in both authorities.
use super::checkpoint_continue::wait_for_resident_ready;
use super::swarm_dispatch::connect_authority;
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_core_rs::engine::storage_v2::{read_attempt, read_turn_record};
use tofu_storage_client::StorageV2Client;

#[test]
fn sqlite_attended_deadline_stops_before_and_during_model_transport() {
    verify_sqlite(None);
}

#[test]
fn sqlite_attended_combined_deadline_stops_before_and_during_model_transport() {
    verify_sqlite(Some(1));
}

fn verify_sqlite(max_tool_calls: Option<u64>) {
    let root = scratch("sqlite-attended-deadline");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    verify(
        root,
        connection,
        None,
        max_tool_calls,
        |operation, body, command| sidecar.seed(operation, body, command),
    );
}

#[test]
fn tofudb_attended_deadline_stops_before_and_during_model_transport() {
    verify_tofudb(None);
}

#[test]
fn tofudb_attended_combined_deadline_stops_before_and_during_model_transport() {
    verify_tofudb(Some(1));
}

fn verify_tofudb(max_tool_calls: Option<u64>) {
    let root = scratch("tofudb-attended-deadline");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    let client = connect_authority(&root, &connection);
    verify(
        root,
        connection,
        Some("1"),
        max_tool_calls,
        |operation, body, command| {
            client
                .command(operation, body.as_object(), Some(command), None)
                .unwrap()
        },
    );
}

fn verify(
    root: PathBuf,
    connection: Value,
    tenant: Option<&str>,
    max_tool_calls: Option<u64>,
    seed: impl Fn(&str, Value, &str) -> Value,
) {
    let client = connect_authority(&root, &connection);
    let principal = json!({"kind":"user","subject_id":"deadline-fixture-owner",
        "owner_user_id":1,"tenant_id":tenant,"scopes":[]});
    let enqueue = |name: &str, deadline: Option<f64>| {
        seed(
            "conversation.create",
            json!({"conv_id":name,"user_id":1}),
            &format!("{name}-conversation"),
        );
        let command = format!("{name}-pair");
        let mut config = json!({"model":"fixture","autoTurnRetryMax":0,
            "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}});
        if let Some(deadline) = deadline {
            config["executionLimits"] =
                json!({"max_tokens":null,"max_tool_calls":max_tool_calls,"deadline":deadline});
        }
        let pair = seed(
            "turn.create_pair",
            json!({
                "conversation_id":name,"user_id":1,"command_id":command,"expected_conversation_revision":0,
                "input_projection":{"content":format!("Case {name}. Keep the objective.")},
                "dispatch_mode":"conversation_executor","dispatch_worker":true,
                "dispatch_principal":principal,"config":config,
            }),
            &command,
        );
        let attempt = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let stored = read_attempt(&client, 1, &attempt, true).unwrap();
        assert_eq!(stored["operation"], "generate", "{stored}");
        assert_eq!(
            stored["config"]["executionLimits"], config["executionLimits"],
            "{stored}"
        );
        (pair["turn"]["turnId"].as_str().unwrap().to_owned(), attempt)
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (seen, observed) = mpsc::channel();
    let finished = Arc::new(AtomicBool::new(false));
    let provider = {
        let finished = Arc::clone(&finished);
        thread::spawn(move || provider_fixture(listener, seen, finished))
    };
    let state = root.join("data/execution-service.json");
    let log = root.join("resident.stderr");
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_CHECKPOINT_MOCK", format!("http://{address}"))
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root,
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log);
    let (expired_turn, expired_attempt) = enqueue("expired", Some(1.0));
    let expired = wait_settled(
        &client,
        "expired",
        &expired_turn,
        &expired_attempt,
        &log,
        &mut resident,
    );
    assert_eq!(expired["status"], "failed", "{expired}");
    assert_eq!(
        expired["settlement"]["error"]["detail"], "execution_deadline_exceeded",
        "{expired}"
    );
    let start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let (active_turn, active_attempt) = enqueue(
        "in-flight",
        Some(start + HTTP_RESPONSE_TIMEOUT.as_secs_f64()),
    );
    let active = wait_settled(
        &client,
        "in-flight",
        &active_turn,
        &active_attempt,
        &log,
        &mut resident,
    );
    let (control_turn, control_attempt) = enqueue("unbounded", None);
    let control = wait_settled(
        &client,
        "unbounded",
        &control_turn,
        &control_attempt,
        &log,
        &mut resident,
    );
    finished.store(true, Ordering::Release);
    provider.join().unwrap();
    let seen = observed.try_iter().collect::<Vec<_>>();
    assert_eq!(
        seen,
        [("in-flight", true), ("unbounded", false)],
        "{seen:?}; expired={expired}; active={active}; control={control}"
    );
    for row in [&expired, &active] {
        assert_eq!(row["status"], "failed", "{row}");
        assert_eq!(
            row["settlement"]["error"]["detail"], "execution_deadline_exceeded",
            "{row}"
        );
    }
    assert_eq!(
        expired["settlement"]["resumeOptions"],
        json!([]),
        "{expired}"
    );
    assert_eq!(
        active["settlement"]["resumeOptions"],
        json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}]),
        "{active}"
    );
    assert_eq!(
        active["projection"]["content"], "Before expiry. ",
        "{active}"
    );
    assert_eq!(active["projection"]["usageComplete"], false, "{active}");
    assert!(active["projection"].get("usage").is_none(), "{active}");
    assert!(active["settlement"].get("usage").is_none(), "{active}");
    assert_eq!(control["status"], "completed", "{control}");
    assert_eq!(
        control["projection"]["usage"]["totalTokens"], 20,
        "{control}"
    );
}

fn wait_settled(
    client: &StorageV2Client,
    conversation: &str,
    turn: &str,
    attempt: &str,
    log: &Path,
    resident: &mut RunningServer,
) -> Value {
    let task = format!("conversation-attempt:{attempt}");
    let job = json!({"user_id":1,"task_id":task});
    let settle = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let state = read_attempt(client, 1, attempt, false).unwrap();
        if matches!(
            state["status"].as_str(),
            Some("completed" | "failed" | "interrupted")
        ) {
            let receipt = client
                .query("worker_job.get", job.as_object(), None, None)
                .unwrap();
            if matches!(
                receipt["status"].as_str(),
                Some("succeeded" | "failed" | "cancelled")
            ) {
                assert!(
                    receipt
                        .get("leaseDeadlineMs")
                        .is_none_or(|lease| lease.is_null() || lease == 0),
                    "{receipt}"
                );
                return read_turn_record(client, 1, conversation, turn).unwrap();
            }
        }
        assert!(
            Instant::now() < settle && resident.child.try_wait().unwrap().is_none(),
            "worker did not release {conversation}: {state}\n{}",
            std::fs::read_to_string(log).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn provider_fixture(
    listener: TcpListener,
    seen: mpsc::Sender<(&'static str, bool)>,
    finished: Arc<AtomicBool>,
) {
    listener.set_nonblocking(true).unwrap();
    while !finished.load(Ordering::Acquire) {
        let (stream, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => panic!("fixture accept failed: {error}"),
        };
        stream
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(stream);
        let mut size = 0;
        loop {
            let mut line = String::new();
            assert!(wire.read_line(&mut line).unwrap() > 0);
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = value.trim().parse().unwrap();
            }
            if line == "\r\n" {
                break;
            }
        }
        let mut bytes = vec![0; size];
        wire.read_exact(&mut bytes).unwrap();
        let request: Value = serde_json::from_slice(&bytes).unwrap();
        let messages = request["messages"].to_string();
        if messages.contains("Case in-flight.") {
            let partial = json!({"choices":[{"index":0,"delta":{"content":"Before expiry. "},
                "finish_reason":null}]});
            write!(wire.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {partial}\n\n").unwrap();
            let mut probe = [0];
            let closed = match wire.read(&mut probe) {
                Ok(0) => true,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => true,
                other => {
                    assert!(
                        matches!(other, Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock || error.kind() == std::io::ErrorKind::TimedOut),
                        "{other:?}"
                    );
                    false
                }
            };
            seen.send(("in-flight", closed)).unwrap();
            continue;
        }
        let name = if messages.contains("Case expired.") {
            "expired"
        } else {
            assert!(messages.contains("Case unbounded."), "{request}");
            "unbounded"
        };
        seen.send((name, false)).unwrap();
        let finish = json!({"choices":[{"index":0,"delta":{"content":"Full provider answer"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":16,"completion_tokens":4}});
        write!(wire.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {finish}\n\ndata: [DONE]\n\n").unwrap();
    }
}
