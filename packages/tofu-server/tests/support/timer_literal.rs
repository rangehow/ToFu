//! Exact native code predicates through the real timer HTTP and storage ingress.

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::StorageV2Client;

fn check(server: &RunningServer, timer: &str) -> String {
    request_with_body(
        server.address,
        "POST",
        &format!("/api/v4/timer/{timer}/check"),
        None,
        "{}",
    )
}

fn query(storage: &StorageV2Client, op: &str, request: Value) -> Value {
    storage.query(op, request.as_object(), None, None).unwrap()
}

fn exercise_checks(
    root: PathBuf,
    connection: Value,
    seed: impl Fn(&str, Value, &str),
) -> (RunningServer, Arc<StorageV2Client>) {
    let fixture_connection = root.join("literal-fixture-connection.json");
    std::fs::write(&fixture_connection, connection.to_string()).unwrap();
    let storage =
        tofu_front_host::storage_auth::open_storage_client(&fixture_connection, 1).unwrap();
    seed(
        "conversation.create",
        json!({
            "conv_id":"literal-timer-conversation", "user_id":1, "settings":{"model":"gpt-4.1"},
        }),
        "literal-conversation",
    );
    let now = "2099-12-04T09:00:00Z";
    for (id, code, regex) in [
        ("literal-ready", "true", ""),
        ("literal-wait", "false", ""),
        ("shell-syntax", "true\nfalse", ""),
        ("regex", "true", "a"),
        ("rollback", "false", ""),
        ("duplicate", "false", ""),
    ] {
        seed(
            "timer.create",
            json!({
                "timer_id":id,"user_id":1,"conv_id":"literal-timer-conversation",
                "condition_kind":"code","condition_command":code,"condition_regex":regex,
                "continuation_message":"Literal continuation","max_polls":1,
                "created_at":now,"updated_at":now,
            }),
            id,
        );
    }
    seed(
        "timer.poll.append",
        json!({
            "timer_id":"duplicate","user_id":1,"poll_time":now,
            "poll_id":"duplicate.p1","decision":"wait","reason":"Existing unadvanced poll ID",
        }),
        "duplicate-poll",
    );
    let foreign = json!({
        "timer_id":"literal-ready", "user_id":2,
        "literal_check":{"poll_count":0,"now":now,"worker_id":"timer-check:foreign"},
    });
    assert!(storage
        .command(
            "timer.update",
            foreign.as_object(),
            Some("foreign-check"),
            None
        )
        .is_err());
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_NATIVE_PROVIDER_BASE_URL")
            .env_remove("TOFU_NATIVE_PROVIDER_API_KEY");
    });
    super::timer_recovery::wait_for_timer_recovery(&server);

    let duplicate_failure = check(&server, "duplicate");
    assert!(
        duplicate_failure.starts_with("HTTP/1.1 4") || duplicate_failure.starts_with("HTTP/1.1 5"),
        "{duplicate_failure}"
    );
    assert_eq!(
        query(
            &storage,
            "timer.get",
            json!({"timer_id":"duplicate","user_id":1})
        )["poll_count"],
        0
    );
    assert_eq!(
        query(
            &storage,
            "timer.poll.log",
            json!({
                "timer_id":"duplicate","user_id":1,
            })
        )
        .as_array()
        .unwrap()
        .len(),
        1
    );
    assert_eq!(
        query(
            &storage,
            "worker_job.get",
            json!({
                "task_id":"timer-poll:1:0:duplicate","user_id":1,
            })
        ),
        Value::Null
    );

    for id in ["shell-syntax", "regex"] {
        assert_eq!(
            json_response(&check(&server, id), 503)["code"],
            "timer_readiness_unavailable"
        );
        assert_eq!(
            query(
                &storage,
                "timer.poll.log",
                json!({"timer_id":id,"user_id":1})
            ),
            json!([])
        );
        assert_eq!(
            query(
                &storage,
                "worker_job.get",
                json!({
                    "task_id":format!("timer-poll:1:0:{id}"),"user_id":1,
                })
            ),
            Value::Null
        );
    }
    let waiting = json_response(&check(&server, "literal-wait"), 200);
    assert_eq!(waiting["data"]["ready"], false);
    assert_eq!(waiting["data"]["decision"], "wait");
    let waiting_timer = query(
        &storage,
        "timer.get",
        json!({"timer_id":"literal-wait","user_id":1}),
    );
    assert_eq!(waiting_timer["status"], "active");
    assert_eq!(waiting_timer["poll_count"], 1);
    assert_eq!(waiting_timer["execution_task_id"], "");
    assert_eq!(
        json_response(&check(&server, "literal-wait"), 409)["code"],
        "timer_exhausted"
    );

    let ready = json_response(&check(&server, "literal-ready"), 200);
    assert_eq!(ready["data"]["ready"], true);
    assert_eq!(ready["data"]["delivery"], "started");
    let continuation = query(
        &storage,
        "worker_job.get",
        json!({
            "task_id":ready["data"]["execution_task_id"],"user_id":1,
        }),
    );
    assert_eq!(
        continuation["payload"]["conversationId"],
        "literal-timer-conversation"
    );
    assert_eq!(
        json_response(&check(&server, "literal-ready"), 409)["code"],
        "timer_inactive"
    );

    for (id, decision) in [("literal-ready", "ready"), ("literal-wait", "wait")] {
        let log = query(
            &storage,
            "timer.poll.log",
            json!({"timer_id":id,"user_id":1}),
        );
        assert_eq!(log.as_array().unwrap().len(), 1);
        assert_eq!(log[0]["decision"], decision);
        assert_eq!(log[0]["tier"], "code");
        let job = query(
            &storage,
            "worker_job.get",
            json!({
                "task_id":format!("timer-poll:1:0:{id}"),"user_id":1,
            }),
        );
        assert_eq!(job["status"], "succeeded");
        assert_eq!(job["replayCursor"], job["fencingToken"]);
        assert_eq!(job["resultRef"], log[0]["poll_id"]);
    }
    (server, storage)
}

#[test]
fn sqlite_timer_literal_check_runs_and_rolls_back_on_failed_worker_settlement() {
    let root = scratch("sqlite-timer-literal");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed(
        "timer.create",
        json!({
            "timer_id":"foreign-literal","user_id":2,"conv_id":"literal-timer-conversation",
            "condition_kind":"code","condition_command":"true","continuation_message":"Foreign",
        }),
        "foreign-literal",
    );
    let (server, storage) = exercise_checks(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |op, value, id| {
            sidecar.seed(op, value, id);
        },
    );
    json_response(&check(&server, "foreign-literal"), 404);
    assert!(sidecar
        .query_fixture(
            "timer.poll.log",
            json!({
                "timer_id":"foreign-literal","user_id":2,
            })
        )
        .as_array()
        .unwrap()
        .is_empty());

    sidecar.execute_fixture_sql(
        "CREATE TRIGGER break_literal_completion BEFORE UPDATE OF status ON storage_worker_jobs
        WHEN NEW.task_id='timer-poll:1:0:rollback' AND NEW.status='succeeded'
        BEGIN SELECT RAISE(ABORT, 'fixture prevents evaluation settlement'); END",
    );
    let failed = check(&server, "rollback");
    assert!(
        failed.starts_with("HTTP/1.1 4") || failed.starts_with("HTTP/1.1 5"),
        "{failed}"
    );
    assert_eq!(
        query(
            &storage,
            "timer.get",
            json!({"timer_id":"rollback","user_id":1})
        )["poll_count"],
        0
    );
    assert_eq!(
        query(
            &storage,
            "timer.poll.log",
            json!({"timer_id":"rollback","user_id":1})
        ),
        json!([])
    );
    assert_eq!(
        query(
            &storage,
            "worker_job.get",
            json!({
                "task_id":"timer-poll:1:0:rollback","user_id":1,
            })
        ),
        Value::Null
    );
    sidecar.execute_fixture_sql("DROP TRIGGER break_literal_completion");
    assert_eq!(
        json_response(&check(&server, "rollback"), 200)["data"]["ready"],
        false
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_timer_literal_check_uses_the_exact_owned_worker() {
    let root = scratch("tofudb-timer-literal");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let file = root.join("seed-connection.json");
    std::fs::write(&file, connection.to_string()).unwrap();
    let seed = tofu_front_host::storage_auth::open_storage_client(&file, 1).unwrap();
    exercise_checks(root, connection, |op, payload, id| {
        seed.command(op, payload.as_object(), Some(id), None)
            .unwrap();
    });
}
