//! Native timer controls over the configured SQLite storage session.

use super::knowledge_batch_upload::json_response;
use super::*;

#[test]
fn sqlite_timer_controls_use_the_owned_authority() {
    let root = scratch("sqlite-native-timer");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    let fixture_time = "2026-12-04T09:00:00";
    sidecar.seed(
        "conversation.create",
        json!({
            "conv_id":"timer-owned-conversation", "user_id":1, "title":"Owned timer",
            "settings":{"model":"gpt-4.1"},
        }),
        "timer-owned-conversation",
    );
    for (id, owner) in [("trigger-me", 1), ("cancel-me", 1), ("foreign", 2)] {
        sidecar.seed("timer.create", json!({
            "timer_id":id, "user_id":owner, "conv_id":"timer-owned-conversation",
            "check_instruction":"Check this fixture", "continuation_message":"Run the owned timer",
            "created_at":fixture_time, "updated_at":fixture_time,
        }), id);
    }
    sidecar.seed(
        "timer.poll.commit",
        json!({
            "timer_id":"trigger-me", "user_id":1, "poll_id":"poll-1", "poll_time":fixture_time,
            "decision":"wait", "reason":"Fixture is still waiting",
        }),
        "timer-poll-fixture",
    );

    let address = server.address;
    let summary = json_response(&get(address, "/api/v4/timer/list?summary=1"), 200);
    assert_eq!(summary["data"], json!({"active_count":2,"has_timers":true}));
    let list = json_response(&get(address, "/api/v4/timer/list"), 200);
    let ids: std::collections::BTreeSet<_> = list["data"]["timers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|timer| timer["id"].as_str())
        .collect();
    assert_eq!(ids, ["cancel-me", "trigger-me"].into_iter().collect());
    let status = json_response(&get(address, "/api/v4/timer/trigger-me/status"), 200);
    assert_eq!(status["data"]["timer"]["poll_count"], 1);
    assert_eq!(
        status["data"]["poll_log"][0]["reason"],
        "Fixture is still waiting"
    );
    json_response(&get(address, "/api/v4/timer/foreign/status"), 404);
    let post = |path| request_with_body(address, "POST", path, None, "{}");
    json_response(&post("/api/v4/timer/foreign/cancel"), 404);
    json_response(&post("/api/v4/timer/foreign/trigger"), 404);

    let conversation = || {
        sidecar.query_fixture(
            "conversation.get",
            json!({"conv_id":"timer-owned-conversation","user_id":1,"derive_messages":false}),
        )
    };
    let before = conversation();
    sidecar.execute_fixture_sql(
        "CREATE TRIGGER abort_fixture_timer_delivery BEFORE UPDATE OF status ON storage_timers
         WHEN NEW.id='trigger-me' AND NEW.status='triggered'
         BEGIN SELECT RAISE(ABORT, 'timer delivery fixture fault'); END",
    );
    let failure = post("/api/v4/timer/trigger-me/trigger");
    assert!(
        failure.starts_with("HTTP/1.1 4") || failure.starts_with("HTTP/1.1 5"),
        "{failure}"
    );
    let status = json_response(&get(address, "/api/v4/timer/trigger-me/status"), 200);
    assert_eq!(status["data"]["timer"]["status"], "active");
    assert_eq!(status["data"]["timer"]["poll_count"], 1);
    assert_eq!(conversation(), before);
    sidecar.execute_fixture_sql("DROP TRIGGER abort_fixture_timer_delivery");

    let delivered = json_response(&post("/api/v4/timer/trigger-me/trigger"), 200);
    let task = delivered["data"]["execution_task_id"].as_str().unwrap();
    let job = sidecar.query_fixture("worker_job.get", json!({"task_id":task,"user_id":1}));
    assert_eq!(job["payload"]["conversationId"], "timer-owned-conversation");
    let status = json_response(&get(address, "/api/v4/timer/trigger-me/status"), 200);
    assert_eq!(status["data"]["timer"]["execution_task_id"], task);
    assert_eq!(status["data"]["timer"]["status"], "triggered");
    assert_eq!(status["data"]["timer"]["poll_count"], 1);
    let repeat = json_response(&post("/api/v4/timer/trigger-me/trigger"), 409);
    assert_eq!(repeat["code"], "timer_inactive");

    json_response(&post("/api/v4/timer/cancel-me/cancel"), 200);
    json_response(&post("/api/v4/timer/cancel-me/cancel"), 404);
    let status = json_response(&get(address, "/api/v4/timer/cancel-me/status"), 200);
    assert_eq!(status["data"]["timer"]["status"], "cancelled");
    let summary = json_response(&get(address, "/api/v4/timer/list?summary=1"), 200);
    assert_eq!(summary["data"], json!({"active_count":0,"has_timers":true}));

    let connection = server
        .data_dir
        .parent()
        .unwrap()
        .join("storage-connection.json");
    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    for payload in [
        json!({"user_id":2,"timer_id":"foreign"}),
        json!({"user_id":1,"tenant_id":"another","timer_id":"trigger-me"}),
    ] {
        let error = storage
            .query("timer.get", payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
    }
    let bound_read = |id| {
        let payload = json!({"timer_id":id});
        storage
            .query("timer.get", payload.as_object(), None, None)
            .unwrap()
    };
    assert_eq!(bound_read("trigger-me")["user_id"], 1);
    assert!(bound_read("foreign").is_null());
    sidecar.seed(
        "timer.create",
        json!({
            "timer_id":"tool-cancel", "user_id":1, "conv_id":"timer-owned-conversation",
            "check_instruction":"Check owned timer", "continuation_message":"Run the timer",
            "created_at":fixture_time, "updated_at":fixture_time,
        }),
        "tool-cancel-fixture",
    );
    let cancel = json!({"timer_id":"tool-cancel","user_id":1});
    let cancel_tool_replay = || {
        storage
            .command(
                "timer.cancel",
                cancel.as_object(),
                Some("tool-cancel-stable"),
                None,
            )
            .unwrap()
    };
    let first = cancel_tool_replay();
    assert_eq!(first["changed"], true);
    let cancelled = bound_read("tool-cancel");
    assert!(cancelled["cancelled_at"]
        .as_str()
        .is_some_and(|time| time.ends_with('Z')));
    assert_eq!(cancel_tool_replay(), first);
    assert_eq!(bound_read("tool-cancel"), cancelled);
    let other_update = json!({"user_id":1,"timer_id":"cancel-me","status":"active"});
    let error = storage
        .command(
            "timer.update",
            other_update.as_object(),
            Some("timer-forged"),
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, "database_forbidden");
}

#[test]
fn sqlite_timer_check_delivers_recorded_readiness_without_an_extra_poll() {
    let root = scratch("sqlite-native-timer-check");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    super::timer_recovery::wait_for_timer_recovery(&server);
    let now = "2026-12-04T09:00:00";
    sidecar.seed(
        "conversation.create",
        json!({
            "conv_id":"checked-timer-conversation","user_id":1,
            "settings":{"model":"gpt-4.1"},
        }),
        "checked-timer-conversation",
    );
    for (id, verdict, reason) in [
        ("checked-ready", "ready", "Committed readiness"),
        ("checked-wait", "wait", "Condition has not passed"),
    ] {
        sidecar.seed(
            "timer.create",
            json!({
                "timer_id":id,"user_id":1,"conv_id":"checked-timer-conversation",
                "check_instruction":"Test readiness","continuation_message":"Checked continuation",
                "created_at":now,"updated_at":now,
            }),
            id,
        );
        sidecar.seed(
            "timer.poll.commit",
            json!({
                "timer_id":id,"user_id":1,"poll_id":format!("{id}.p1"),"poll_time":now,
                "decision":verdict,"reason":reason,
            }),
            &format!("{id}-poll"),
        );
    }
    let post = |path| request_with_body(server.address, "POST", path, None, "{}");
    let ready = json_response(&post("/api/v4/timer/checked-ready/check"), 200);
    let data = &ready["data"];
    assert_eq!(data["ready"], true);
    assert_eq!(data["decision"], "ready");
    assert_eq!(data["reason"], "Committed readiness");
    assert_eq!(data["delivery"], "started");
    let job = sidecar.query_fixture(
        "worker_job.get",
        json!({
            "user_id":1, "task_id":data["execution_task_id"],
        }),
    );
    assert_eq!(
        job["payload"]["conversationId"],
        "checked-timer-conversation"
    );
    let ready = json_response(
        &get(server.address, "/api/v4/timer/checked-ready/status"),
        200,
    );
    assert_eq!(ready["data"]["timer"]["poll_count"], 1);
    assert_eq!(ready["data"]["poll_log"].as_array().unwrap().len(), 1);
    json_response(&post("/api/v4/timer/checked-ready/check"), 409);

    let wait = json_response(&post("/api/v4/timer/checked-wait/check"), 503);
    assert_eq!(wait["code"], "timer_readiness_unavailable");
    let still_waiting = sidecar.query_fixture(
        "timer.get",
        json!({
            "timer_id":"checked-wait", "user_id":1,
        }),
    );
    assert_eq!(still_waiting["status"], "active");
    assert_eq!(still_waiting["poll_count"], 1);
    assert_eq!(still_waiting["last_poll_decision"], "wait");
}
