//! `integration.workspace.submit` must tolerate legacy origin documents that
//! never carried a project dispatch admission (`_projectDispatchAdmission`).
//! The checkpoint path is exercised through the registered op handlers so an
//! unguarded JSON index fails this test instead of a serving thread.

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

fn run(backend: &Backend, operation: &str, command: &str, payload: Value) -> Value {
    let spec = &registry()[operation];
    let payload_digest = hex::encode(Sha256::digest(payload.to_string()));
    let payload = payload.as_object().unwrap();
    backend
        .command(
            operation,
            &payload_digest,
            Some(command),
            &|session| {
                let value = (spec.handler)(session, payload)?;
                if let Some(after) = spec.after {
                    after(session, operation, payload, value)
                } else {
                    Ok(value)
                }
            },
            Instant::now() + Duration::from_secs(10),
            spec.receipt_required,
            spec.transaction_timeout_s,
        )
        .map(|value| {
            if value["_storageCommitContract"].is_string() {
                value["value"].clone()
            } else {
                value
            }
        })
        .unwrap()
}

#[test]
fn submit_checkpoint_accepts_origin_without_project_dispatch_admission() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let now = 1_800_000_000.0;
    run(
        &backend,
        "integration.workspace.register",
        "register-legacy-origin",
        json!({
            "user_id":1,"project_root":"/project","task_id":"legacy-task","title":"Legacy task",
            "workspace_path":"/worktrees/legacy-task","base_sha":"base-sha",
            "origin_json":"{\"note\":\"no dispatch admission\"}","managed":false,"now":now,
        }),
    );
    run(
        &backend,
        "integration.workspace.save_checkpoint",
        "checkpoint-legacy-origin",
        json!({
            "user_id":1,"project_root":"/project","task_id":"legacy-task",
            "checkpoint_sha":"checkpoint-sha","now":now,
        }),
    );
    let receipt = run(
        &backend,
        "integration.workspace.submit",
        "submit-legacy-origin",
        json!({
            "user_id":1,"project_root":"/project","task_id":"legacy-task","now":now,
        }),
    );
    assert_eq!(receipt, json!({"ok":true}));
    let row = run(
        &backend,
        "integration.workspace.get",
        "read-legacy-origin",
        json!({
            "user_id":1,"project_root":"/project","task_id":"legacy-task",
        }),
    );
    assert_eq!(row["state"], "ready", "{row}");
    assert_eq!(row["origin"]["note"], "no dispatch admission", "{row}");
}
