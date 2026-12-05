//! Scheduled task controls through the real owner-scoped authorities.

use super::knowledge_batch_upload::json_response;
use super::*;

fn exercise(
    root: PathBuf,
    connection: Value,
    seed: impl Fn(&str, Value, &str),
    query: impl Fn(&str, Value) -> Value,
    sqlite: Option<&manual_compaction_sql::Sidecar>,
) {
    let foreign = sqlite.is_some();
    let grant = json!({
        "version":1, "scope":"project", "projectPath":"/project",
        "coordinatorId":"coordinator", "reason":"Plan review",
        "creator":{"role":"worker","assignmentId":"assignment"},
    });
    let tools = json!({"creatorGrant":grant,"providerHint":"retained"});
    let now = "2026-12-05T00:00:00Z";
    for (id, owner, kind, config) in [
        ("ordinary", 1, "agent", json!({"providerHint":"retained"})),
        ("project", 1, "prompt", tools.clone()),
        ("foreign", 2, "agent", json!({})),
    ] {
        if owner == 2 && !foreign {
            continue;
        }
        seed(
            "scheduler.task.create",
            json!({
                "task_id":id,"user_id":owner,"name":id,"schedule":"0 9 * * *",
                "task_type":kind,"command":"Review the plan","enabled":true,
                "tools_config":config,"created_at":now,"updated_at":now,
            }),
            id,
        );
    }
    let server = start_server_at_connection(root, connection, |_, _| {});
    let control = |id, action, status| {
        let response = request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/scheduler/tasks/{id}/{action}"),
            None,
            "{}",
        );
        json_response(&response, status);
    };
    let task = |id, user_id| {
        query(
            "scheduler.task.get",
            json!({"task_id":id,"user_id":user_id}),
        )
    };
    let config = |row: &Value| {
        let value = &row["tools_config"];
        value
            .as_str()
            .map(|raw| serde_json::from_str(raw).unwrap())
            .unwrap_or_else(|| value.clone())
    };

    control("ordinary", "pause", 200);
    assert_eq!(task("ordinary", 1)["enabled"], 0);
    assert_eq!(
        config(&task("ordinary", 1)),
        json!({"providerHint":"retained"})
    );
    control("ordinary", "resume", 200);
    assert_eq!(task("ordinary", 1)["enabled"], 1);

    control("project", "pause", 200);
    let mut paused = tools.clone();
    paused["ownerPaused"] = json!(true);
    assert_eq!(task("project", 1)["enabled"], 0);
    assert_eq!(config(&task("project", 1)), paused);
    let mut current = paused;
    current["providerHint"] = json!("newer value");
    seed(
        "scheduler.task.update",
        json!({"task_id":"project","user_id":1,"tools_config":current,"updated_at":now}),
        "project-config-refresh",
    );
    let mut tools = tools;
    tools["providerHint"] = json!("newer value");
    let connection_file = server
        .data_dir
        .parent()
        .unwrap()
        .join("storage-connection.json");
    let storage = tofu_front_host::storage_auth::open_storage_client(&connection_file, 1).unwrap();
    let forged = json!({
        "task_id":"project","user_id":1,
        "owner_control":{"enabled":true,"updated_at":now},
        "tools_config":{"providerHint":"replacement without a grant"},
    });
    assert!(storage
        .command(
            "scheduler.task.update",
            forged.as_object(),
            Some("mixed-control"),
            None
        )
        .is_err());
    assert_eq!(task("project", 1)["enabled"], 0);
    assert_eq!(
        config(&task("project", 1))["creatorGrant"],
        tools["creatorGrant"]
    );
    control("project", "resume", 200);
    assert_eq!(task("project", 1)["enabled"], 1);
    assert_eq!(config(&task("project", 1)), tools);

    seed(
        "scheduler.poll.append",
        json!({"task_id":"ordinary","user_id":1,"poll_time":now,"decision":"wait","reason":"Owned poll"}),
        "owned-poll",
    );
    let logs = || {
        query(
            "scheduler.poll.log",
            json!({"task_id":"ordinary","user_id":1}),
        )
    };
    let before = logs();
    assert_eq!(before[0]["reason"], "Owned poll");
    let delete = |id| {
        request(
            server.address,
            "DELETE",
            &format!("/api/v4/scheduler/tasks/{id}"),
        )
    };
    json_response(&delete("foreign"), 404);
    if let Some(sidecar) = sqlite {
        let unmarked = json!({"task_id":"ordinary","user_id":1});
        let error = storage
            .command(
                "scheduler.task.delete",
                unmarked.as_object(),
                Some("raw-schedule-delete"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_unsupported");
        sidecar.execute_fixture_sql(
            "CREATE TRIGGER abort_fixture_scheduler_delete BEFORE DELETE ON storage_scheduled_tasks
             WHEN OLD.id='ordinary'
             BEGIN SELECT RAISE(ABORT, 'scheduled deletion fixture fault'); END",
        );
        let failure = delete("ordinary");
        assert!(
            failure.starts_with("HTTP/1.1 4") || failure.starts_with("HTTP/1.1 5"),
            "{failure}"
        );
        assert_eq!(task("ordinary", 1)["enabled"], 1);
        assert_eq!(logs(), before);
        sidecar.execute_fixture_sql("DROP TRIGGER abort_fixture_scheduler_delete");
    }
    json_response(&delete("ordinary"), 200);
    assert!(task("ordinary", 1).is_null());
    assert_eq!(logs(), json!([]));
    json_response(&delete("ordinary"), 404);
    assert_eq!(config(&task("project", 1)), tools);

    control("foreign", "pause", 404);
    if foreign {
        assert_eq!(task("foreign", 2)["enabled"], 1);
    }
}

#[test]
fn sqlite_scheduler_owner_controls_preserve_project_grant_and_poll_history() {
    let root = scratch("sqlite-scheduler-owner-control");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    exercise(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |op, payload, id| {
            sidecar.seed(op, payload, id);
        },
        |op, payload| sidecar.query_fixture(op, payload),
        Some(&sidecar),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_scheduler_owner_controls_preserve_project_grant_and_poll_history() {
    let root = scratch("tofudb-scheduler-owner-control");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let fixture = root.join("fixture-connection.json");
    std::fs::write(&fixture, connection.to_string()).unwrap();
    let storage = tofu_front_host::storage_auth::open_storage_client(&fixture, 1).unwrap();
    exercise(
        root,
        connection,
        |op, payload, id| {
            storage
                .command(op, payload.as_object(), Some(id), None)
                .unwrap();
        },
        |op, payload| storage.query(op, payload.as_object(), None, None).unwrap(),
        None,
    );
}
