use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn role_admission_rolls_back_with_final_enqueue_and_replays_after_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let config = || Config::for_data_dir(directory.path().to_path_buf());
    let backend = Backend::start(config()).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let run_id = "sql-text-role";
    let task = "orchestration-role:sql-text-role";
    let payload = json!({
        "run_id":run_id,"user_id":11,"tenant_id":"","input":"Owner draft",
        "native_text_role":{
            "version":1,"node_id":"summarize","model":"gpt-4.1",
            "definition":{"name":"Summary","nodes":[
                {"id":"start","type":"control","kind":"start"},
                {"id":"summarize","type":"role","role":"general",
                 "params":{"tools":[],"model_override":"gpt-4.1"}},
                {"id":"stop","type":"control","kind":"stop"}
            ],"edges":[{"from":"start","to":"summarize"},{"from":"summarize","to":"stop"}]},
            "messages":[{"role":"system","content":"Role policy"},{"role":"user","content":"Owner draft"}],
            "events":[{"type":"execution_journal_start"},{"type":"execution_journal_ready"}],
        }
    });
    let command = |backend: &Backend, operation: &str, command_id, body: &Value| {
        let spec = &registry()[operation];
        let digest = hex::encode(Sha256::digest(body.to_string()));
        backend.command(
            operation,
            &digest,
            Some(command_id),
            &|session| (spec.handler)(session, body.as_object().unwrap()),
            deadline(),
            spec.receipt_required,
            spec.transaction_timeout_s,
        )
    };
    let query = |backend: &Backend, operation: &str, body: Value| {
        backend
            .query(|session| (registry()[operation].handler)(session, body.as_object().unwrap()), deadline())
            .unwrap()
    };
    let execute = |sql| {
        backend
            .command(
                "test.setup",
                "",
                None,
                &|session| {
                    session.execute(sql, &[])?;
                    Ok(Value::Null)
                },
                deadline(),
                false,
                None,
            )
            .unwrap();
    };
    let counts = |backend: &Backend| {
        backend
            .query(
                |session| {
                    let row = session
                        .fetch_one(
                            "SELECT (SELECT COUNT(*) FROM orchestration_runs) AS runs, \
                 (SELECT COUNT(*) FROM orchestration_run_events) AS graph_events, \
                 (SELECT COUNT(*) FROM storage_records WHERE namespace='task_results') AS checkpoints, \
                 (SELECT COUNT(*) FROM storage_worker_jobs) AS jobs",
                            &[],
                        )?
                        .unwrap();
                    Ok(json!([row.int("runs")?, row.int("graph_events")?, row.int("checkpoints")?, row.int("jobs")?]))
                },
                deadline(),
            )
            .unwrap()
    };
    let create = |backend: &Backend| command(backend, "orchestration.run.create", run_id, &payload);
    execute("CREATE TRIGGER fail_role_enqueue BEFORE INSERT ON storage_worker_jobs WHEN NEW.task_kind='orchestration-text-role' BEGIN SELECT RAISE(ABORT, 'injected role enqueue failure'); END");
    assert!(create(&backend).is_err());
    assert_eq!(counts(&backend), json!([0, 0, 0, 0]));
    assert_eq!(query(&backend, "event.list", json!({"task_id":task,"after_sequence":0,"limit":5})), json!([]));
    execute("DROP TRIGGER fail_role_enqueue");
    let mut invalid = payload.clone();
    invalid["native_text_role"]["definition"]["nodes"][1]["params"]["tools"] = json!(["write_file"]);
    assert!(command(&backend, "orchestration.run.create", "invalid-role", &invalid).is_err());
    let mut labeled = payload.clone();
    labeled["tenant_id"] = json!("other-tenant");
    assert!(command(&backend, "orchestration.run.create", "labeled-role", &labeled).is_err());
    assert_eq!(counts(&backend), json!([0, 0, 0, 0]));

    let receipt = create(&backend).unwrap();
    assert_eq!(
        receipt,
        json!({"created":true,"native_text_role":true,"runId":run_id,"taskId":task,"checkpointVersion":1})
    );
    assert_eq!(create(&backend).unwrap(), receipt);
    let mut different = payload.clone();
    different["input"] = json!("Different draft");
    assert!(command(&backend, "orchestration.run.create", run_id, &different).is_err());
    assert_eq!(counts(&backend), json!([1, 2, 1, 1]));
    backend.close();
    let backend = Backend::start(config()).unwrap();
    assert_eq!(create(&backend).unwrap(), receipt);
    assert_eq!(
        command(&backend, "orchestration.run.retire_interrupted", "boot-roles", &json!({"user_id":11})).unwrap()
            ["retired"],
        0
    );
    assert_eq!(
        command(&backend, "task_results.recover_running", "boot-results", &json!({})).unwrap()["recovered"],
        json!([])
    );
    let doc = query(&backend, "orchestration.run.get", json!({"run_id":run_id,"user_id":11}));
    assert_eq!(doc["status"], "pending");
    let replay = query(&backend, "event.list", json!({"task_id":task,"after_sequence":0,"limit":5}));
    assert_eq!(replay.as_array().unwrap().len(), 1);
    assert_eq!(replay[0]["event"]["type"], "start");
    let checkpoint =
        query(&backend, "task_results.replay_get", json!({"key":task,"user_id":11,"include_metadata":true}));
    assert_eq!(checkpoint["status"], "running");
    assert_eq!(checkpoint["metadata"]["orchestrationTextRole"]["runId"], run_id);
    let job = query(&backend, "worker_job.get", json!({"task_id":task,"user_id":11}));
    assert_eq!(job["status"], "queued");
    assert_eq!(job["payload"]["nodeId"], "summarize");
    assert!(query(&backend, "worker_job.get", json!({"task_id":task,"user_id":12})).is_null());
    assert!(query(&backend, "orchestration.run.get", json!({"run_id":run_id,"user_id":12})).is_null());
    assert!(command(
        &backend,
        "orchestration.run.update_status",
        "bypass",
        &json!({
            "run_id":run_id,"user_id":11,"status":"done",
        })
    )
    .is_err());
    assert!(command(
        &backend,
        "event.append",
        "unclaimed-role-event",
        &json!({
            "task_id":task,"user_id":11,"sequence":2,"event":{"type":"done"},
        })
    )
    .is_err());
    assert!(command(
        &backend,
        "record.delete",
        "unclaimed-role-delete",
        &json!({
            "namespace":"task_results","key":task,
        })
    )
    .is_err());
    assert_eq!(counts(&backend), json!([1, 2, 1, 1]));
    backend.close();
}
