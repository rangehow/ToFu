//! The native server advances saved literal timers without an HTTP check.

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::StorageV2Client;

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
