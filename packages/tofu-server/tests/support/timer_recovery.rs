//! Startup recovery through the real timer storage authorities.

use super::knowledge_batch_upload::json_response;
use super::*;

pub(super) fn wait_for_timer_recovery(server: &RunningServer) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let stderr = server.stderr.lock().unwrap().clone();
        if stderr.contains("server.timer_recovery.completed") {
            return;
        }
        assert!(Instant::now() < deadline, "{stderr}");
        thread::sleep(Duration::from_millis(25));
    }
}

fn seed_saved_ready_timers(seed: impl Fn(&str, Value, &str)) {
    let now = "2026-12-04T09:00:00";
    seed(
        "conversation.create",
        json!({
            "conv_id":"saved-ready-conversation", "user_id":1,
            "settings":{"model":"gpt-4.1"},
        }),
        "saved-ready-conversation",
    );
    for (id, verdict) in [("ready-2", "ready"), ("ready-1", "ready"), ("wait", "wait")] {
        seed(
            "timer.create",
            json!({
                "timer_id":id,"user_id":1,"conv_id":"saved-ready-conversation",
                "check_instruction":"Test readiness","continuation_message":"Saved continuation",
                "created_at":now,"updated_at":now,
            }),
            id,
        );
        seed(
            "timer.poll.commit",
            json!({
                "timer_id":id,"user_id":1,"poll_id":format!("{id}.p1"),"poll_time":now,
                "decision":verdict,"reason":"Saved fixture verdict",
            }),
            &format!("{id}-poll"),
        );
    }
    // Equal timestamps force keyset traversal to use the exact ID tie-breaker.
    // All these entries sort before the stored-ready timers on the first page.
    for number in 0..50 {
        let id = format!("wait-{number:02}");
        seed(
            "timer.create",
            json!({
                "timer_id":id,"user_id":1,"conv_id":"saved-ready-conversation",
                "check_instruction":"Do not evaluate during startup",
                "continuation_message":"Unverified continuation",
                "created_at":now,"updated_at":now,
            }),
            &id,
        );
    }
}

fn assert_saved_ready_recovery(
    root: PathBuf,
    connection: Value,
    query: impl Fn(&str, Value) -> Value,
) {
    let start = || {
        start_server_at_connection(root.clone(), connection.clone(), |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env_remove("TOFU_NATIVE_PROVIDER_BASE_URL")
                .env_remove("TOFU_NATIVE_PROVIDER_API_KEY");
        })
    };
    let server = start();
    wait_for_timer_recovery(&server);
    let status = |server: &RunningServer, id| {
        json_response(
            &get(server.address, &format!("/api/v4/timer/{id}/status")),
            200,
        )
    };
    let ready = status(&server, "ready-2");
    assert_eq!(ready["data"]["timer"]["status"], "triggered", "{ready}");
    let task = ready["data"]["timer"]["execution_task_id"]
        .as_str()
        .unwrap();
    let job = query("worker_job.get", json!({"task_id":task,"user_id":1}));
    assert_eq!(job["payload"]["conversationId"], "saved-ready-conversation");
    assert_eq!(ready["data"]["timer"]["poll_count"], 1);
    assert_eq!(ready["data"]["poll_log"].as_array().unwrap().len(), 1);
    assert_eq!(
        status(&server, "ready-1")["data"]["timer"]["status"],
        "active"
    );
    assert_eq!(status(&server, "wait")["data"]["timer"]["poll_count"], 1);
    assert_eq!(status(&server, "wait-49")["data"]["timer"]["poll_count"], 0);
    drop(server);

    let restarted = start();
    wait_for_timer_recovery(&restarted);
    assert_eq!(status(&restarted, "ready-2")["data"], ready["data"]);
    assert_eq!(
        status(&restarted, "ready-1")["data"]["timer"]["status"],
        "active"
    );
    let repeated = request_with_body(
        restarted.address,
        "POST",
        "/api/v4/timer/ready-2/check",
        None,
        "{}",
    );
    assert_eq!(json_response(&repeated, 409)["code"], "timer_inactive");
}

#[test]
fn sqlite_timer_startup_recovers_saved_readiness() {
    let root = scratch("sqlite-saved-ready-timer");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_saved_ready_timers(|op, payload, id| {
        sidecar.seed(op, payload, id);
    });
    sidecar.seed(
        "timer.create",
        json!({
            "timer_id":"foreign-ready","user_id":2,"conv_id":"saved-ready-conversation",
            "check_instruction":"Foreign fixture","continuation_message":"Foreign continuation",
            "created_at":"2026-12-04T09:00:00","updated_at":"2026-12-04T09:00:00",
        }),
        "foreign-ready",
    );
    sidecar.seed(
        "timer.poll.commit",
        json!({
            "timer_id":"foreign-ready","user_id":2,"poll_id":"foreign-ready.p1",
            "poll_time":"2026-12-04T09:00:00","decision":"ready",
        }),
        "foreign-ready-poll",
    );
    assert_saved_ready_recovery(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |op, payload| sidecar.query_fixture(op, payload),
    );
    let seen = sidecar.authority.seen.lock().unwrap();
    assert!(seen.iter().any(|(op, payload)| {
        op == "timer.update"
            && payload["timer_id"] == "ready-1"
            && payload["delivery"]["only_if_ready"] == true
    }));
    assert!(seen
        .iter()
        .all(|(op, payload)| { op != "timer.update" || payload["timer_id"] != "foreign-ready" }));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_timer_startup_recovers_saved_readiness() {
    let root = scratch("tofudb-saved-ready-timer");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let fixture_connection = root.join("fixture-connection.json");
    std::fs::write(&fixture_connection, connection.to_string()).unwrap();
    let storage =
        tofu_front_host::storage_auth::open_storage_client(&fixture_connection, 1).unwrap();
    seed_saved_ready_timers(|op, payload, id| {
        storage
            .command(op, payload.as_object(), Some(id), None)
            .unwrap();
    });
    let foreign = json!({"user_id":2,"recovery_page":true});
    assert!(storage
        .query("timer.list", foreign.as_object(), None, None)
        .is_err());
    assert_saved_ready_recovery(root, connection, |op, payload| {
        storage.query(op, payload.as_object(), None, None).unwrap()
    });
}
