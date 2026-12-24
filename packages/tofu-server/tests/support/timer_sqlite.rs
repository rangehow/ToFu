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
    let check = post("/api/v4/timer/checked-ready/check");
    let ready = json_response(
        &get(server.address, "/api/v4/timer/checked-ready/status"),
        200,
    );
    let data = &ready["data"];
    assert_eq!(data["timer"]["status"], "triggered");
    assert_eq!(data["timer"]["last_poll_decision"], "started");
    assert_eq!(data["poll_log"][0]["decision"], "ready");
    assert_eq!(data["poll_log"][0]["reason"], "Committed readiness");
    // The service may already have delivered before this request read the timer.
    if check.starts_with("HTTP/1.1 409") {
        assert_eq!(json_response(&check, 409)["code"], "timer_inactive");
    } else {
        let delivered = json_response(&check, 200);
        assert_eq!(delivered["data"]["ready"], true);
        assert_eq!(delivered["data"]["decision"], "ready");
        assert_eq!(delivered["data"]["delivery"], "started");
        assert_eq!(delivered["data"]["reason"], "Committed readiness");
        assert_eq!(
            delivered["data"]["execution_task_id"],
            data["timer"]["execution_task_id"]
        );
    }
    let job = sidecar.query_fixture(
        "worker_job.get",
        json!({
            "user_id":1, "task_id":data["timer"]["execution_task_id"],
        }),
    );
    assert_eq!(
        job["payload"]["conversationId"],
        "checked-timer-conversation"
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

#[test]
fn sqlite_scheduler_reads_owned_tasks_and_poll_history() {
    let root = scratch("sqlite-scheduler-reads");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = root.join("storage-connection.json");
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    for (id, owner, enabled) in [
        ("owned-active", 1, true),
        ("owned-paused", 1, false),
        ("foreign-active", 2, true),
    ] {
        sidecar.seed(
            "scheduler.task.create",
            json!({
                "task_id":id, "user_id":owner, "name":id, "enabled":enabled,
                "task_type":"agent", "command":"Check the configured fixture",
                "schedule":"0 9 * * *", "created_at":"2026-12-04T09:00:00Z",
                "updated_at":"2026-12-04T09:00:00Z",
            }),
            id,
        );
    }
    for (id, owner, reason) in [
        ("owned-active", 1, "Owned readiness evidence"),
        ("foreign-active", 2, "Foreign readiness evidence"),
    ] {
        sidecar.seed(
            "scheduler.poll.append",
            json!({
                "task_id":id, "user_id":owner, "poll_time":"2026-12-04T09:00:00Z",
                "decision":"wait", "reason":reason,
            }),
            &format!("poll-{id}"),
        );
    }
    let list = |suffix: &str| {
        let response = json_response(
            &get(server.address, &format!("/api/v4/scheduler/tasks{suffix}")),
            200,
        );
        response["data"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(list(""), ["owned-active".to_owned()].into_iter().collect());
    assert_eq!(
        list("?include_disabled=true"),
        ["owned-active".to_owned(), "owned-paused".to_owned()]
            .into_iter()
            .collect()
    );
    let owned = json_response(
        &get(server.address, "/api/v4/scheduler/tasks/owned-active"),
        200,
    );
    assert_eq!(owned["data"]["task"]["id"], "owned-active");
    json_response(
        &get(server.address, "/api/v4/scheduler/tasks/foreign-active"),
        404,
    );

    let poll = json_response(
        &get(
            server.address,
            "/api/v4/scheduler/tasks/owned-active/poll-log",
        ),
        200,
    );
    assert_eq!(
        poll["data"]["poll_log"][0]["reason"],
        "Owned readiness evidence"
    );
    let foreign_poll = json_response(
        &get(
            server.address,
            "/api/v4/scheduler/tasks/foreign-active/poll-log",
        ),
        200,
    );
    assert_eq!(foreign_poll["data"]["poll_log"], json!([]));

    let summary = json_response(
        &get(server.address, "/api/v4/scheduler/proactive/status"),
        200,
    );
    assert_eq!(summary["data"]["proactive"]["active"], 1);
    assert_eq!(summary["data"]["proactive"]["total"], 2);

    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    for payload in [
        json!({"user_id":2, "task_id":"foreign-active"}),
        json!({"user_id":1, "tenant_id":"other-tenant", "task_id":"owned-active"}),
    ] {
        let error = storage
            .query("scheduler.task.get", payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
    }
}

#[test]
fn sqlite_scheduled_agent_manually_delivers_one_owned_turn() {
    let root = scratch("sqlite-scheduled-agent-trigger");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = root.join("storage-connection.json");
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    let now = "2026-12-04T09:00:00Z";
    sidecar.seed(
        "conversation.create",
        json!({
            "conv_id":"scheduled-target","user_id":1,"title":"Scheduled target",
            "settings":{"model":"gpt-4.1"},
        }),
        "owned-scheduled-target",
    );
    for (id, owner) in [("owned-agent", 1), ("foreign-agent", 2)] {
        sidecar.seed(
            "scheduler.task.create",
            json!({
                "task_id":id,"user_id":owner,"name":id,"task_type":"agent",
                "command":"Inspect the scheduled fixture","schedule":"0 9 * * *",
                "target_conv_id":"scheduled-target","created_at":now,"updated_at":now,
            }),
            id,
        );
    }
    let target = |task| format!("/api/v4/scheduler/tasks/{task}/trigger");
    let trigger = |task| request_with_body(server.address, "POST", &target(task), None, "{}");
    json_response(&trigger("foreign-agent"), 404);
    let conversation = || {
        sidecar.query_fixture(
            "conversation.get",
            json!({
                "conv_id":"scheduled-target","user_id":1,"derive_messages":false,
            }),
        )
    };
    let task = || {
        sidecar.query_fixture(
            "scheduler.task.get",
            json!({
                "task_id":"owned-agent","user_id":1,
            }),
        )
    };
    let jobs = || {
        sidecar.query_fixture(
            "worker_job.active.list",
            json!({
                "user_id":1, "task_kinds":["conversation-attempt"],
            }),
        )
    };
    let before_jobs = jobs();
    let before = conversation();
    let scheduled = task();
    sidecar.execute_fixture_sql(
        "CREATE TRIGGER abort_fixture_scheduled_delivery BEFORE UPDATE OF execution_count ON storage_scheduled_tasks
         WHEN NEW.id='owned-agent' AND NEW.execution_count>0
         BEGIN SELECT RAISE(ABORT, 'scheduled delivery fixture fault'); END",
    );
    let failure = trigger("owned-agent");
    assert!(
        failure.starts_with("HTTP/1.1 4") || failure.starts_with("HTTP/1.1 5"),
        "{failure}"
    );
    assert_eq!(conversation(), before);
    assert_eq!(jobs(), before_jobs);
    assert_eq!(task(), scheduled);
    sidecar.execute_fixture_sql("DROP TRIGGER abort_fixture_scheduled_delivery");

    let delivered = json_response(&trigger("owned-agent"), 200);
    let execution = delivered["data"]["execution_task_id"].as_str().unwrap();
    let job = sidecar.query_fixture("worker_job.get", json!({"task_id":execution,"user_id":1}));
    assert_eq!(job["payload"]["conversationId"], "scheduled-target");
    assert_eq!(job["status"], "queued");
    let running = task();
    assert_eq!(running["last_execution_task_id"], execution);
    assert_eq!(running["last_execution_status"], "running");
    assert_eq!(running["execution_count"], 1);
    assert_eq!(running["poll_count"], 0);
    let history = json_response(
        &request(
            server.address,
            "GET",
            "/api/v4/scheduler/tasks/owned-agent/history",
        ),
        200,
    );
    assert_eq!(
        history["data"]["history"],
        json!([{
            "task_id":"owned-agent","user_id":1,"task_name":"owned-agent",
            "time":running["last_execution_at"],"status":"running",
            "execution_task_id":execution,
        }])
    );
    let duplicate = json_response(&trigger("owned-agent"), 409);
    assert_eq!(duplicate["code"], "scheduled_delivery_busy");
    assert_eq!(task(), running);

    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    let generic = storage
        .command(
            "scheduler.task.update",
            json!({"user_id":1,"task_id":"owned-agent","enabled":false}).as_object(),
            Some("unscoped-scheduler-edit"),
            None,
        )
        .unwrap_err();
    assert_eq!(generic.code, "database_unsupported");
}
