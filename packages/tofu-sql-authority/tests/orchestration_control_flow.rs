use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn completed_control_flow_rolls_back_when_last_event_fails() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let payload = json!({
        "run_id":"control-run","user_id":11,"tenant_id":"default",
        "completed_control_flow":{
            "definition":{"nodes":[]},
            "final":"result",
            "events":[
                {"type":"execution_journal_start"},
                {"type":"execution_journal_ready"},
                {"type":"flow_start"},
                {"type":"flow_complete","lifecycle_status":"done","ok":true}
            ]
        }
    });
    let spec = &registry()["orchestration.run.create"];
    let digest = hex::encode(Sha256::digest(payload.to_string()));
    let create = || {
        backend.command(
            "orchestration.run.create",
            &digest,
            Some("control-run-command"),
            &|session| (spec.handler)(session, payload.as_object().unwrap()),
            deadline(),
            spec.receipt_required,
            spec.transaction_timeout_s,
        )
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
    let counts = || {
        backend.query(
        |session| {
            let row = session.fetch_one(
                "SELECT (SELECT COUNT(*) FROM orchestration_runs) AS runs, (SELECT COUNT(*) FROM orchestration_run_events) AS events",
                &[],
            )?.unwrap();
            Ok(json!([row.get("runs").to_json()?, row.get("events").to_json()?]))
        }, deadline(),
    ).unwrap()
    };
    execute("CREATE TRIGGER fail_terminal_event BEFORE INSERT ON orchestration_run_events WHEN NEW.type='flow_complete' BEGIN SELECT RAISE(ABORT, 'injected terminal event failure'); END");
    assert!(create().is_err());
    assert_eq!(counts(), json!([0, 0]));
    execute("DROP TRIGGER fail_terminal_event");
    assert_eq!(create().unwrap()["completed_control_flow"], true);
    assert_eq!(create().unwrap()["completed_control_flow"], true);
    assert_eq!(counts(), json!([1, 4]));
    let header = backend
        .query(
            |session| {
                (registry()["orchestration.run.get"].handler)(
                    session,
                    json!({
                        "run_id":"control-run","user_id":11,"tenant_id":"default"
                    })
                    .as_object()
                    .unwrap(),
                )
            },
            deadline(),
        )
        .unwrap();
    assert_eq!(header["status"], "done");
    assert_eq!(header["final"], "result");
    backend.close();
}
