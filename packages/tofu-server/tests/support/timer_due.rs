//! The native server advances saved literal timers without an HTTP check.

use super::knowledge_batch_upload::json_response;
use super::*;
use serde_json::Map;
use std::sync::mpsc;
use tofu_front_host::auth_mode::AuthMode;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthGate, StorageAuth};
use tofu_front_host::{Config, FrontHost};
use tofu_storage_client::StorageV2Client;

type DeliveryPause = (mpsc::Sender<()>, mpsc::Receiver<()>);

struct PausedHttpDelivery {
    storage: Arc<StorageV2Client>,
    pause: Mutex<Option<DeliveryPause>>,
}

impl ApiStoragePort for PausedHttpDelivery {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        (self.storage.backend() == tofu_storage_client::StorageBackend::Sqlite)
            .then(|| self.storage.owner_id())
    }

    fn bound_tenant_id(&self) -> Option<u64> {
        self.storage.tenant_id()
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        self.storage
            .query(operation, Some(payload), None, None)
            .map_err(RouteStorageError::from_storage_error)
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "timer.update"
            && payload.get("timer_id") == Some(&json!("race-ready"))
            && payload.contains_key("delivery")
        {
            if let Some((observed, proceed)) = self.pause.lock().unwrap().take() {
                observed.send(()).unwrap();
                proceed.recv_timeout(Duration::from_secs(25)).unwrap();
            }
        }
        self.storage
            .command(operation, Some(payload), command_id, None)
            .map_err(RouteStorageError::from_storage_error)
    }
}

fn assert_check_receipt_after_background_delivery(
    root: &Path,
    storage: Arc<StorageV2Client>,
    await_background_delivery: impl FnOnce() -> Value,
) {
    let (observed, wait_for_observation) = mpsc::channel();
    let (proceed, wait_for_release) = mpsc::channel();
    let gate = PausedHttpDelivery {
        storage: storage.clone(),
        pause: Mutex::new(Some((observed, wait_for_release))),
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let host = FrontHost::new(Config {
        listen: address,
        upstream: "http://127.0.0.1:1".parse().unwrap(),
        static_root: root.join("static"),
        index_file: root.join("index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    })
    .unwrap()
    .with_standalone(true)
    .with_auth(Arc::new(AuthGate::with_policy(
        Arc::new(StorageAuth::from_client(storage.clone(), 1)),
        AuthMode::Open,
        false,
    )))
    .with_native_routes(NativeRoutes::with_store(Arc::new(gate)).with_data_dir(root));
    let (shutdown, shutdown_signal) = tokio::sync::oneshot::channel();
    let http = thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                tofu_front_host::serve(listener, host, shutdown_signal)
                    .await
                    .unwrap();
            });
    });
    let check_path = "/api/v4/timer/race-ready/check";
    let check = || request_with_body(address, "POST", check_path, None, "{}");
    let in_flight =
        thread::spawn(move || request_with_body(address, "POST", check_path, None, "{}"));
    wait_for_observation
        .recv_timeout(Duration::from_secs(5))
        .expect("HTTP check obtained readiness and is about to deliver");
    let committed = await_background_delivery();
    proceed.send(()).unwrap();
    let receipt = json_response(&in_flight.join().unwrap(), 200);
    assert_eq!(receipt["data"]["ready"], true);
    assert_eq!(receipt["data"]["decision"], "ready");
    assert_eq!(receipt["data"]["delivery"], "started");
    assert_eq!(
        receipt["data"]["reason"],
        committed["timer"]["last_poll_reason"]
    );
    assert_eq!(
        receipt["data"]["execution_task_id"],
        committed["timer"]["execution_task_id"]
    );
    assert_eq!(committed["timer"]["poll_count"], 1);
    assert_eq!(committed["poll_log"].as_array().unwrap().len(), 1);
    assert_eq!(json_response(&check(), 409)["code"], "timer_inactive");
    let conversation = json!({"conv_id":"due-race-ready","user_id":1});
    let stored = storage
        .query("conversation.get", conversation.as_object(), None, None)
        .unwrap();
    let messages = stored["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert!(messages[0]["content"]
        .as_str()
        .unwrap()
        .ends_with("Timer auto-delivery fixture"));
    assert_eq!(messages[1]["_turnKind"], "timer_reply");
    assert_eq!(
        messages[1]["_attemptId"].as_str(),
        committed["timer"]["execution_task_id"]
            .as_str()
            .unwrap()
            .strip_prefix("conversation-attempt:"),
    );
    shutdown.send(()).unwrap();
    http.join().unwrap();
}

fn owned_client(root: &Path, connection: &Value) -> Arc<StorageV2Client> {
    let file = root.join("timer-due-fixture-connection.json");
    std::fs::write(&file, connection.to_string()).unwrap();
    tofu_front_host::storage_auth::open_storage_client(&file, 1).unwrap()
}

fn exercise_due(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str)) {
    let storage = owned_client(&root, &connection);
    let older = "2000-12-04T09:00:00";
    let future = "2099-12-04T09:00:00Z";
    let conversation = |id: &str| {
        let conv = format!("due-{id}");
        seed(
            "conversation.create",
            json!({
                "conv_id":conv,"user_id":1,"settings":{"model":"gpt-4.1"},
            }),
            &conv,
        );
    };
    let create = |id: &str, command: &str, created: &str, max_polls| {
        seed(
            "timer.create",
            json!({
                "timer_id":id,"user_id":1,"conv_id":format!("due-{id}"),
                "condition_kind":"code","condition_command":command,
                "continuation_message":"Timer auto-delivery fixture","max_polls":max_polls,
                "poll_interval":10,"created_at":created,"updated_at":created,
            }),
            id,
        );
    };
    for id in [
        "old-ready",
        "repeat-wait",
        "new-ready",
        "future",
        "compound",
        "race-ready",
    ] {
        conversation(id);
    }
    create("future", "true", future, 1);
    create("compound", "true;false", older, 1);

    let start = || {
        start_server_at_connection(root.clone(), connection.clone(), |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env_remove("TOFU_NATIVE_PROVIDER_BASE_URL")
                .env_remove("TOFU_NATIVE_PROVIDER_API_KEY");
        })
    };
    let status = |server: &RunningServer, id| {
        json_response(
            &get(server.address, &format!("/api/v4/timer/{id}/status")),
            200,
        )["data"]
            .clone()
    };
    let wait = |server: &RunningServer, id, ready: fn(&Value) -> bool| {
        // Below the storage worker's reanchor, so the new-row test needs a live commit wake.
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let current = status(server, id);
            if ready(&current) {
                return current;
            }
            assert!(
                Instant::now() < deadline,
                "{current}, {}",
                server.stderr.lock().unwrap()
            );
            thread::sleep(Duration::from_millis(50));
        }
    };
    let server = start();
    super::timer_recovery::wait_for_timer_recovery(&server);
    // No near-term deadline or other commit can wake this wait.
    create("new-ready", "true", older, 1);
    let awakened = wait(&server, "new-ready", |data| {
        data["timer"]["status"] == "triggered"
    });
    let job = storage
        .query(
            "worker_job.get",
            json!({
                "task_id":awakened["timer"]["execution_task_id"],"user_id":1,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(job["payload"]["conversationId"], "due-new-ready");
    assert_eq!(status(&server, "compound")["timer"]["poll_count"], 0);
    assert_eq!(status(&server, "future")["timer"]["poll_count"], 0);
    let early = json!({
        "timer_id":"future","user_id":1,
        "literal_check":{"poll_count":0,"now":future,"worker_id":"timer-check:early","due":true},
    });
    let reply = storage
        .command(
            "timer.update",
            early.as_object(),
            Some("timer-check-early"),
            None,
        )
        .unwrap();
    assert_eq!(reply["outcome"], "not_due");
    let cancel = request_with_body(
        server.address,
        "POST",
        "/api/v4/timer/future/cancel",
        None,
        "{}",
    );
    json_response(&cancel, 200);
    let reply = storage
        .command(
            "timer.update",
            early.as_object(),
            Some("timer-check-cancelled"),
            None,
        )
        .unwrap();
    assert_eq!(reply["outcome"], "inactive");

    // The future deadline rules out automatic evaluation. Only the paused
    // HTTP check can commit readiness, while the real server can deliver it.
    create("race-ready", "true", future, 1);
    assert_check_receipt_after_background_delivery(&root, storage, || {
        wait(&server, "race-ready", |data| {
            data["timer"]["status"] == "triggered"
        })
    });

    drop(server);

    create("old-ready", "true", older, 1);
    create("repeat-wait", "false", older, 2);
    let restarted = start();
    super::timer_recovery::wait_for_timer_recovery(&restarted);
    assert_eq!(status(&restarted, "new-ready"), awakened);
    let initial_ready = status(&restarted, "old-ready");
    assert_eq!(initial_ready["timer"]["status"], "triggered");
    assert_eq!(initial_ready["timer"]["poll_count"], 1);
    let initial_wait = status(&restarted, "repeat-wait");
    assert_eq!(initial_wait["timer"]["status"], "active");
    assert_eq!(initial_wait["timer"]["poll_count"], 1);
    let repeat = wait(&restarted, "repeat-wait", |data| {
        data["timer"]["poll_count"] == 2
    });
    assert_eq!(repeat["timer"]["status"], "active");
    assert_eq!(repeat["timer"]["last_poll_decision"], "wait");
    let ids = repeat["poll_log"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["poll_id"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        ids,
        ["repeat-wait.p1", "repeat-wait.p2"].into_iter().collect()
    );
    assert_eq!(status(&restarted, "future")["timer"]["poll_count"], 0);
    assert_eq!(status(&restarted, "compound")["timer"]["poll_count"], 0);
    assert_eq!(status(&restarted, "new-ready")["timer"]["poll_count"], 1);
}

#[test]
fn sqlite_timer_due_advances_on_startup_and_committed_wake() {
    let root = scratch("sqlite-timer-due");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed(
        "timer.create",
        json!({
            "timer_id":"foreign-due","user_id":2,"conv_id":"foreign-conversation",
            "condition_kind":"code","condition_command":"true",
            "continuation_message":"Unowned fixture","created_at":"2000-12-04T09:00:00Z",
        }),
        "foreign-due",
    );
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    exercise_due(root, connection, |op, payload, id| {
        sidecar.seed(op, payload, id);
    });
    assert_eq!(
        sidecar.query_fixture(
            "timer.get",
            json!({
                "timer_id":"foreign-due","user_id":2,
            })
        )["poll_count"],
        0
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_timer_due_advances_on_startup_and_committed_wake() {
    let root = scratch("tofudb-timer-due");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let storage = owned_client(&root, &connection);
    exercise_due(root, connection, |op, payload, id| {
        storage
            .command(op, payload.as_object(), Some(id), None)
            .unwrap();
    });
}
