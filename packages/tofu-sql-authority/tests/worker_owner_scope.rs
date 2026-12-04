//! Exercise owner-bound worker admission against the real SQLite authority.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;

#[test]
fn scoped_workers_claim_only_owned_jobs_and_cannot_touch_foreign_leases() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().into())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let call = |operation: &str, receipt: Option<&str>, payload: Value| {
        let spec = &registry()[operation];
        let digest = hex::encode(Sha256::digest(payload.to_string()));
        let payload = payload.as_object().unwrap();
        let apply = |session: &tofu_sql_authority::session::Session<'_>| (spec.handler)(session, payload);
        match receipt {
            Some(id) => backend.command(
                operation,
                &digest,
                Some(id),
                &apply,
                deadline(),
                spec.receipt_required,
                spec.transaction_timeout_s,
            ),
            None => backend.query(apply, deadline()),
        }
        .unwrap_or_else(|error| panic!("{operation}: {error:?}"))
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let enqueue = |task: &str, owner, priority| {
        call(
            "worker_job.enqueue",
            Some(task),
            json!({
                "user_id": owner, "task_id":task, "idempotency_key":task,"task_kind":"scope-proof",
                "tenant_id":"","payload":{},"now_ms":now,"available_at_ms":now,"priority":priority,
            }),
        )
    };
    enqueue("foreign", 12, 0);
    enqueue("owned", 11, 1);
    assert_eq!(
        call(
            "worker_job.claim_horizon",
            None,
            json!({
                "user_id":13,"task_kinds":["scope-proof"],
            })
        )["claimableInMs"],
        Value::Null
    );
    assert_eq!(
        call(
            "worker_job.claim_horizon",
            None,
            json!({
                "user_id":11,"task_kinds":["scope-proof"],
            })
        )["claimableInMs"],
        0
    );

    let claim = |key: &str, owner| {
        let mut request = json!({
            "worker_id":"owner-worker","task_kinds":["scope-proof"],"now_ms":now,"lease_ms":60_000,
        });
        if let Some(owner) = owner {
            request["user_id"] = json!(owner);
        }
        call("worker_job.claim_next", Some(key), request)
    };
    assert!(claim("absent-owner", Some(13)).is_null());
    let owned = claim("owned-claim", Some(11));
    assert_eq!(owned["taskId"], "owned");
    assert_eq!(owned["userId"], 11);

    let mut proof = json!({
        "user_id":12,"task_id":"owned","worker_id":"owner-worker","fencing_token":owned["fencingToken"],
        "now_ms":now,
    });
    assert_eq!(call("worker_job.claim_state", None, proof.clone())["ok"], false);
    assert_eq!(call("worker_job.heartbeat", Some("wrong-heartbeat"), proof.clone())["ok"], false);
    let mut defer = proof.clone();
    defer["available_at_ms"] = json!(now);
    defer["replay_cursor"] = json!(0);
    defer["observed_cancel_sequence"] = json!(0);
    assert_eq!(call("worker_job.defer", Some("wrong-defer"), defer)["ok"], false);
    proof["terminal_status"] = json!("succeeded");
    assert_eq!(call("worker_job.complete", Some("wrong-complete"), proof.clone())["ok"], false);
    proof["user_id"] = json!(11);
    assert_eq!(call("worker_job.complete", Some("owner-complete"), proof)["ok"], true);
    // Old internal callers without an explicitly supplied owner retain their
    // authority-wide queue behaviour.
    let old = claim("unscoped-legacy", None);
    assert_eq!(old["taskId"], "foreign");
    assert_eq!(old["userId"], 12);
    backend.command("test.expire-foreign-epoch", "", None, &|session| {
        session.execute("UPDATE storage_worker_jobs SET lease_authority_epoch='00000000000000000000000000000000' WHERE task_id='foreign'", &[])?;
        Ok(Value::Null)
    }, deadline(), false, None).unwrap();
    assert_eq!(
        call(
            "worker_job.claim_horizon",
            None,
            json!({
                "user_id":11,"task_kinds":["scope-proof"],
            })
        )["claimableInMs"],
        Value::Null
    );
    assert!(claim("owned-reclaim", Some(11)).is_null());
    let reclaimed = claim("foreign-reclaim", Some(12));
    assert_eq!(reclaimed["taskId"], "foreign");
    assert!(reclaimed["fencingToken"].as_u64() > old["fencingToken"].as_u64());
    backend.close();
}
