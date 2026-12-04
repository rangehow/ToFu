use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn headless_checkpoint_rolls_back_on_conflicting_event_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(dir.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let command = |operation: &str, id: &str, payload: Value| {
        let spec = &registry()[operation];
        let digest = hex::encode(Sha256::digest(payload.to_string()));
        backend.command(
            operation,
            &digest,
            Some(id),
            &|session| (spec.handler)(session, payload.as_object().unwrap()),
            deadline(),
            spec.receipt_required,
            spec.transaction_timeout_s,
        )
    };
    let task = "headless-journal";
    let checkpoint = |status, kind, seq, version, id| {
        command(
            "task_results.checkpoint",
            id,
            json!({
                "key":task, "user_id":11, "expected_version":version,
                "guard_contract":"tofu.task-results.checkpoint.guard/v1",
                "value":{"task_id":task, "user_id":11, "status":status},
                "headless_event":{"taskId":task, "seq":seq, "type":kind}
            }),
        )
    };
    assert_eq!(checkpoint("running", "start", 1, 0, "headless-start").unwrap()["owned"], true);
    command(
        "event.append",
        "delta",
        json!({
            "task_id":task, "user_id":11, "sequence":2,
            "event":{"taskId":task, "seq":2, "type":"delta", "content":"body"}
        }),
    )
    .unwrap();
    assert!(checkpoint("done", "done", 2, 1, "headless-conflict").is_err());

    let payload = json!({"key":task, "user_id":11});
    let get = || {
        backend
            .query(
                |session| (registry()["task_results.replay_get"].handler)(session, payload.as_object().unwrap()),
                deadline(),
            )
            .unwrap()
    };
    assert_eq!(get()["status"], "running");
    assert_eq!(get()["version"], 1);
    assert_eq!(checkpoint("done", "done", 3, 1, "headless-done").unwrap()["version"], 2);
    assert_eq!(get()["status"], "done");
    backend.close();
}
