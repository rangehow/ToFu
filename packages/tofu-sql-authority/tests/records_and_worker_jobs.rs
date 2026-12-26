#![forbid(unsafe_code)]
//! Behavioral tests for `ops/core/records.rs` and `ops/worker_jobs.rs` against
//! the real SQLite authority.

mod common;

use std::sync::{Arc, Barrier};
use std::thread;

use serde_json::{json, Value};

use common::{Harness, RpcHarness};

#[test]
fn records_cas_conflicts_witness_delete_and_idempotent_replay() {
    let harness = Harness::new();

    // Missing record reads as null.
    assert_eq!(harness.query("record.get", json!({"namespace": "app.spec.v1", "key": "k1"})), Value::Null);

    // Creating with non-zero expected_version fails with database_conflict.
    let err = harness.command_err(
        "record.put",
        json!({"namespace": "app.spec.v1", "key": "k1", "value": {"step": 1}, "expected_version": 1}),
    );
    assert_eq!(err.code, "database_conflict");
    assert!(!err.retryable);

    // Create with expected_version = 0 using an explicit command_id.
    let first = harness.command_with_id(
        "record.put",
        "put-k1-v1",
        json!({"namespace": "app.spec.v1", "key": "k1", "value": {"step": 1}, "expected_version": 0}),
    );
    assert_eq!(first["version"], 1);
    assert_eq!(first["key"], "k1");

    // Replaying the exact same command_id + payload returns the cached receipt
    // instead of hitting a CAS conflict against version 1.
    let replayed = harness.command_with_id(
        "record.put",
        "put-k1-v1",
        json!({"namespace": "app.spec.v1", "key": "k1", "value": {"step": 1}, "expected_version": 0}),
    );
    assert_eq!(replayed, first);

    // Reusing the same command_id with a different payload is rejected as a
    // conflict/receipt mismatch and leaves stored data untouched.
    let mismatch = harness.command_err_with_id(
        "record.put",
        Some("put-k1-v1"),
        json!({"namespace": "app.spec.v1", "key": "k1", "value": {"step": 999}, "expected_version": 0}),
    );
    assert_eq!(mismatch.code, "database_conflict");

    // Receipt-required command without command_id is refused at the protocol layer.
    let missing_id = harness.command_err_with_id(
        "record.put",
        None,
        json!({"namespace": "app.spec.v1", "key": "k2", "value": {"step": 1}, "expected_version": 0}),
    );
    assert_eq!(missing_id.code, "database_protocol_error");

    // Advancing version with matching expected_version succeeds; stale fails.
    let second = harness.command(
        "record.put",
        json!({"namespace": "app.spec.v1", "key": "k1", "value": {"step": 2}, "expected_version": 1}),
    );
    assert_eq!(second["version"], 2);
    let stale = harness.command_err(
        "record.put",
        json!({"namespace": "app.spec.v1", "key": "k1", "value": {"step": 3}, "expected_version": 1}),
    );
    assert_eq!(stale.code, "database_conflict");
    assert_eq!(
        harness.query("record.get", json!({"namespace": "app.spec.v1", "key": "k1"}))["value"],
        json!({"step": 2})
    );

    // Conditional delete with wrong expected_value witness fails with conflict;
    // version 0 with expected_value is a protocol error; exact witness deletes.
    let bad_witness_ver = harness.command_err(
        "record.delete",
        json!({"namespace": "app.spec.v1", "key": "k1", "expected_version": 0, "expected_value": {"step": 2}}),
    );
    assert_eq!(bad_witness_ver.code, "database_protocol_error");

    let wrong_witness = harness.command_err(
        "record.delete",
        json!({"namespace": "app.spec.v1", "key": "k1", "expected_version": 2, "expected_value": {"step": 1}}),
    );
    assert_eq!(wrong_witness.code, "database_conflict");

    let deleted = harness.command(
        "record.delete",
        json!({"namespace": "app.spec.v1", "key": "k1", "expected_version": 2, "expected_value": {"step": 2}}),
    );
    assert_eq!(deleted["deleted"], true);
    assert_eq!(harness.query("record.get", json!({"namespace": "app.spec.v1", "key": "k1"})), Value::Null);

    harness.close();
}

#[test]
fn records_cursor_pagination_wildcard_escaping_and_reserved_namespace_refusal() {
    let harness = Harness::new();

    // Seed keys containing SQL LIKE metacharacters (`%`, `_`, `\`) alongside
    // ordinary keys to prove prefix filtering escapes them literally.
    for key in ["p_1/a", "p_1/b", "p_1/c", "p_1/d", "pX1/z", "p%1/only", "other/x"] {
        let put = harness.command(
            "record.put",
            json!({"namespace": "app.page.v1", "key": key, "value": {"k": key}, "expected_version": 0}),
        );
        assert_eq!(put["version"], 1);
    }

    // Prefix `p_1/` must NOT match `pX1/z` (`_` must be escaped).
    let page1 = harness.query(
        "record.list",
        json!({"namespace": "app.page.v1", "prefix": "p_1/", "limit": 2, "include_value": false}),
    );
    let keys1: Vec<&str> = page1.as_array().unwrap().iter().map(|r| r["key"].as_str().unwrap()).collect();
    assert_eq!(keys1, vec!["p_1/a", "p_1/b"]);
    assert!(page1[0].get("value").is_none());

    // Forward cursor (`after_key`) continues strictly without duplicates/skips.
    let page2 = harness
        .query("record.list", json!({"namespace": "app.page.v1", "prefix": "p_1/", "after_key": "p_1/b", "limit": 2}));
    let keys2: Vec<&str> = page2.as_array().unwrap().iter().map(|r| r["key"].as_str().unwrap()).collect();
    assert_eq!(keys2, vec!["p_1/c", "p_1/d"]);
    assert_eq!(page2[0]["value"], json!({"k": "p_1/c"}));

    // Backward cursor (`before_key`) orders strictly DESC.
    let rev = harness
        .query("record.list", json!({"namespace": "app.page.v1", "prefix": "p_1/", "before_key": "p_1/d", "limit": 2}));
    let rev_keys: Vec<&str> = rev.as_array().unwrap().iter().map(|r| r["key"].as_str().unwrap()).collect();
    assert_eq!(rev_keys, vec!["p_1/c", "p_1/b"]);

    // `%` in prefix matches literally only `p%1/only`.
    let pct = harness.query("record.list", json!({"namespace": "app.page.v1", "prefix": "p%1/", "limit": 10}));
    let pct_keys: Vec<&str> = pct.as_array().unwrap().iter().map(|r| r["key"].as_str().unwrap()).collect();
    assert_eq!(pct_keys, vec!["p%1/only"]);

    // Invalid cursors (both after_key & before_key, or cursor outside prefix) are refused.
    let both = harness.query_err(
        "record.list",
        json!({"namespace": "app.page.v1", "prefix": "p_1/", "after_key": "p_1/a", "before_key": "p_1/d"}),
    );
    assert_eq!(both.code, "database_protocol_error");
    let escaped =
        harness.query_err("record.list", json!({"namespace": "app.page.v1", "prefix": "p_1/", "after_key": "other/x"}));
    assert_eq!(escaped.code, "database_protocol_error");

    // Reserved namespaces (native checkpoints, dispatch, atomic automations)
    // and empty/oversized keys are rejected at the protocol boundary.
    for reserved_ns in ["native_sql_checkpoint_headers_v1", "project.dispatch.documents.v2", "automation.runs.v1"] {
        let err = harness.command_err(
            "record.put",
            json!({"namespace": reserved_ns, "key": "k", "value": {}, "expected_version": 0}),
        );
        assert_eq!(err.code, "database_protocol_error", "reserved namespace {reserved_ns}");
    }
    let empty_key = harness
        .command_err("record.put", json!({"namespace": "app.page.v1", "key": "", "value": {}, "expected_version": 0}));
    assert_eq!(empty_key.code, "database_protocol_error");
    let long_key = harness.command_err(
        "record.put",
        json!({"namespace": "app.page.v1", "key": "x".repeat(513), "value": {}, "expected_version": 0}),
    );
    assert_eq!(long_key.code, "database_protocol_error");

    harness.close();
}

#[test]
fn records_record_list_updated_at_bounds_filter_rows() {
    let harness = Harness::new();
    for index in 0..4 {
        let put = harness.command(
            "record.put",
            json!({"namespace": "app.window.v1", "key": format!("k-{index}"), "value": {"index": index}, "expected_version": 0}),
        );
        assert_eq!(put["version"], 1);
    }
    let rows = harness.query("record.list", json!({"namespace": "app.window.v1", "limit": 10}));
    let rows = rows.as_array().unwrap().clone();
    assert_eq!(rows.len(), 4);
    let first_ts = rows[0]["updated_at_ms"].as_i64().unwrap();
    let last_ts = rows[3]["updated_at_ms"].as_i64().unwrap();
    let in_range = |row: &Value, gte: Option<i64>, lt: Option<i64>| {
        let ts = row["updated_at_ms"].as_i64().unwrap();
        gte.is_none_or(|bound| ts >= bound) && lt.is_none_or(|bound| ts < bound)
    };
    let keys = |rows: &Value| -> Vec<Value> { rows.as_array().unwrap().iter().map(|row| row["key"].clone()).collect() };
    let expected_keys = |gte: Option<i64>, lt: Option<i64>| -> Vec<Value> {
        rows.iter().filter(|row| in_range(row, gte, lt)).map(|row| row["key"].clone()).collect()
    };
    let lower =
        harness.query("record.list", json!({"namespace": "app.window.v1", "updated_at_gte": first_ts, "limit": 10}));
    assert_eq!(keys(&lower), expected_keys(Some(first_ts), None));
    let upper =
        harness.query("record.list", json!({"namespace": "app.window.v1", "updated_at_lt": last_ts, "limit": 10}));
    assert_eq!(keys(&upper), expected_keys(None, Some(last_ts)));
    let bounded = harness.query(
        "record.list",
        json!({"namespace": "app.window.v1", "updated_at_gte": first_ts, "updated_at_lt": last_ts, "limit": 1}),
    );
    let mut expected_bounded = expected_keys(Some(first_ts), Some(last_ts));
    expected_bounded.truncate(1);
    assert_eq!(keys(&bounded), expected_bounded);
    let future =
        harness.query("record.list", json!({"namespace": "app.window.v1", "updated_at_gte": i64::MAX, "limit": 10}));
    assert_eq!(future, json!([]));
    let past = harness.query("record.list", json!({"namespace": "app.window.v1", "updated_at_lt": 1, "limit": 10}));
    assert_eq!(past, json!([]));
    for invalid in [json!(-1), json!("100"), json!(1.5), json!(true), json!([])] {
        for field in ["updated_at_gte", "updated_at_lt"] {
            let err = harness.query_err("record.list", json!({"namespace": "app.window.v1", (field): invalid}));
            assert_eq!(err.code, "database_protocol_error");
        }
    }
    harness.close();
}

#[test]
fn records_owner_isolation_and_segmented_task_result_integrity() {
    let rpc = RpcHarness::new();
    let now = Harness::now_ms();

    // Seed conversations for owner 11 and owner 12 so owner-fenced working_facts
    // records enforce strict tenant/owner boundaries through the real server
    // authorization middleware (`authorize_working_facts`).
    let c11 = rpc
        .call(
            "command",
            "conversation.create",
            Some("create-c11"),
            json!({"conv_id": "conv-owner-11", "user_id": 11, "title": "Owner 11", "created_at": now, "settings": {}}),
        )
        .expect("create owner-11 conversation");
    assert_eq!(c11["applied"], true);
    let c12 = rpc
        .call(
            "command",
            "conversation.create",
            Some("create-c12"),
            json!({"conv_id": "conv-owner-12", "user_id": 12, "title": "Owner 12", "created_at": now, "settings": {}}),
        )
        .expect("create owner-12 conversation");
    assert_eq!(c12["applied"], true);

    let digest = |bytes: &[u8]| {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes))
    };
    let scoped = tofu_contracts::working_facts_records::ScopedRecord::new(11, None, "conv-owner-11", digest);
    let mut doc = serde_json::Map::new();
    doc.insert("facts".into(), json!([{"id": "f1", "text": "owner-11-secret"}]));
    let prepared = scoped.prepare_write(doc, 0, digest).expect("prepare scoped working_facts write");

    let put_own = rpc
        .call("command", "record.put", Some(&prepared.command_id), Value::Object(prepared.request.clone()))
        .expect("owner 11 writes own working facts");
    assert_eq!(put_own["version"], 1);

    // Owner 12 cannot read, overwrite, or delete owner 11's working-fact record!
    let mut foreign_read = scoped.request();
    foreign_read.insert("user_id".into(), json!(12));
    let cross_read = rpc
        .call("query", "record.get", None, Value::Object(foreign_read))
        .expect_err("owner 12 must not read owner 11 working facts");
    assert_eq!(cross_read["code"], "database_forbidden");

    let mut foreign_put = prepared.request.clone();
    foreign_put.insert("user_id".into(), json!(12));
    foreign_put.insert("expected_version".into(), json!(1));
    let cross_put = rpc
        .call("command", "record.put", Some("foreign-wf-put"), Value::Object(foreign_put))
        .expect_err("owner 12 must not overwrite owner 11 working facts");
    assert_eq!(cross_put["code"], "database_forbidden");

    let mut foreign_delete = scoped.request();
    foreign_delete.insert("user_id".into(), json!(12));
    foreign_delete.insert("expected_version".into(), json!(1));
    let cross_delete = rpc
        .call("command", "record.delete", Some("foreign-wf-del"), Value::Object(foreign_delete))
        .expect_err("owner 12 must not delete owner 11 working facts");
    assert_eq!(cross_delete["code"], "database_forbidden");

    // Verify owner 11's value is completely untouched.
    let own_read = rpc
        .call("query", "record.get", None, Value::Object(scoped.request()))
        .expect("owner 11 reads own working facts");
    assert_eq!(own_read["value"]["facts"][0]["text"], "owner-11-secret");
    rpc.close();

    // Verify segmented `task_results` assembly & fail-closed corruption detection.
    let harness = Harness::new();
    let put_seg1 = harness.command(
        "record.put",
        json!({
            "namespace": "task_results_segments",
            "key": "task-seg-1:000001",
            "expected_version": 0,
            "value": {"from": [0, 0, 0], "rounds": [{"r": 1}], "segments": [{"s": 1}], "messages": [{"m": 1}]},
        }),
    );
    assert_eq!(put_seg1["version"], 1);
    let put_seg2 = harness.command(
        "record.put",
        json!({
            "namespace": "task_results_segments",
            "key": "task-seg-1:000002",
            "expected_version": 0,
            "value": {"from": [1, 1, 1], "rounds": [{"r": 2}], "segments": [{"s": 2}], "messages": [{"m": 2}]},
        }),
    );
    assert_eq!(put_seg2["version"], 1);
    let put_head = harness.command(
        "record.put",
        json!({
            "namespace": "task_results",
            "key": "task-seg-1",
            "expected_version": 0,
            "value": {"status": "running", "_segmented": {"upto": 2, "lens": [2, 2, 2]}},
        }),
    );
    assert_eq!(put_head["version"], 1);

    let assembled = harness.query("record.get", json!({"namespace": "task_results", "key": "task-seg-1"}));
    assert_eq!(assembled["value"]["toolRounds"], json!([{"r": 1}, {"r": 2}]));
    assert_eq!(assembled["value"]["segments"], json!([{"s": 1}, {"s": 2}]));
    assert_eq!(assembled["value"]["messages_snapshot"], json!([{"m": 1}, {"m": 2}]));
    assert!(assembled["value"].get("_segmented").is_none());

    // Delete tail segment -> read MUST fail closed with database_integrity, never returning partial data.
    let del_seg = harness.command(
        "record.delete",
        json!({"namespace": "task_results_segments", "key": "task-seg-1:000002", "expected_version": 1}),
    );
    assert_eq!(del_seg["deleted"], true);
    let corrupt = harness.query_err("record.get", json!({"namespace": "task_results", "key": "task-seg-1"}));
    assert_eq!(corrupt.code, "database_integrity");

    harness.close();
}

#[test]
fn worker_jobs_concurrent_claim_mutual_exclusion() {
    let harness = Arc::new(Harness::new());
    let now = Harness::now_ms();

    // Enqueue 3 jobs; spawn 6 threads behind a barrier racing on claim_next.
    for i in 0..3 {
        let enq = harness.command(
            "worker_job.enqueue",
            json!({
                "user_id": 11,
                "tenant_id": "",
                "task_id": format!("race-job-{i}"),
                "task_kind": "concurrent-proof",
                "idempotency_key": format!("race-idem-{i}"),
                "priority": 100,
                "now_ms": now,
                "available_at_ms": now,
                "payload": {"index": i},
            }),
        );
        assert_eq!(enq["created"], true);
    }

    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for worker_idx in 0..6 {
        let h = Arc::clone(&harness);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            h.command(
                "worker_job.claim_next",
                json!({
                    "worker_id": format!("worker-{worker_idx}"),
                    "user_id": 11,
                    "task_kinds": ["concurrent-proof"],
                    "now_ms": now,
                    "lease_ms": 60_000,
                }),
            )
        }));
    }

    let mut claimed_tasks = Vec::new();
    let mut null_claims = 0usize;
    for handle in handles {
        let result = handle.join().expect("worker claim thread joined");
        if result.is_null() {
            null_claims += 1;
        } else {
            assert_eq!(result["status"], "running");
            assert_eq!(result["fencingToken"], 1);
            assert_eq!(result["attempt"], 1);
            claimed_tasks.push(result["taskId"].as_str().unwrap().to_owned());
        }
    }
    claimed_tasks.sort();
    assert_eq!(claimed_tasks, vec!["race-job-0", "race-job-1", "race-job-2"]);
    assert_eq!(null_claims, 3);

    Arc::try_unwrap(harness).ok().expect("unique harness ownership").close();
}

#[test]
fn worker_jobs_fencing_lease_reclaim_defer_cancel_and_terminal_immutability() {
    let dir = tempfile::tempdir().expect("tempdir for worker job lifecycle");
    let data_dir = dir.path().to_path_buf();
    let now = Harness::now_ms();

    let first_token = {
        let harness = Harness::at_dir(data_dir.clone());

        // Reserved task kinds are refused on generic worker_job.enqueue.
        let reserved = harness.command_err(
            "worker_job.enqueue",
            json!({
                "user_id": 11,
                "task_id": "forged-auto",
                "task_kind": "automation-run",
                "idempotency_key": "forged-auto",
                "now_ms": now,
                "payload": {},
            }),
        );
        assert_eq!(reserved.code, "database_protocol_error");

        // Clock skew beyond 24h is refused.
        let skewed = harness.command_err(
            "worker_job.enqueue",
            json!({
                "user_id": 11,
                "task_id": "skewed-job",
                "task_kind": "lifecycle-proof",
                "idempotency_key": "skewed-job",
                "now_ms": now + 30 * 60 * 60 * 1000,
                "payload": {},
            }),
        );
        assert_eq!(skewed.code, "database_protocol_error");

        // Enqueue + idempotent enqueue replay + idempotency payload conflict.
        let enq1 = harness.command(
            "worker_job.enqueue",
            json!({
                "user_id": 11,
                "task_id": "job-life-1",
                "task_kind": "lifecycle-proof",
                "idempotency_key": "idem-life-1",
                "priority": 50,
                "now_ms": now,
                "available_at_ms": now,
                "payload": {"step": "initial"},
            }),
        );
        assert_eq!(enq1["created"], true);
        let enq_replay = harness.command(
            "worker_job.enqueue",
            json!({
                "user_id": 11,
                "task_id": "job-life-other-id",
                "task_kind": "lifecycle-proof",
                "idempotency_key": "idem-life-1",
                "priority": 50,
                "now_ms": now,
                "available_at_ms": now,
                "payload": {"step": "initial"},
            }),
        );
        assert_eq!(enq_replay["created"], false);
        assert_eq!(enq_replay["job"]["taskId"], "job-life-1");

        let enq_conflict = harness.command_err(
            "worker_job.enqueue",
            json!({
                "user_id": 11,
                "task_id": "job-life-conflict",
                "task_kind": "lifecycle-proof",
                "idempotency_key": "idem-life-1",
                "priority": 50,
                "now_ms": now,
                "available_at_ms": now,
                "payload": {"step": "mutated"},
            }),
        );
        assert_eq!(enq_conflict.code, "database_conflict");

        // Claim by worker-A and test wrong-holder / wrong-owner / wrong-token fences.
        let claim1 = harness.command(
            "worker_job.claim_next",
            json!({
                "worker_id": "worker-A",
                "user_id": 11,
                "task_kinds": ["lifecycle-proof"],
                "now_ms": now,
                "lease_ms": 60_000,
            }),
        );
        assert_eq!(claim1["taskId"], "job-life-1");
        let token1 = claim1["fencingToken"].as_i64().unwrap();
        assert_eq!(token1, 1);

        // Wrong worker_id, wrong fencing_token, and wrong user_id all get stale_fence.
        for bad in [
            json!({"task_id": "job-life-1", "user_id": 11, "worker_id": "worker-B", "fencing_token": token1, "now_ms": now}),
            json!({"task_id": "job-life-1", "user_id": 11, "worker_id": "worker-A", "fencing_token": token1 + 1, "now_ms": now}),
            json!({"task_id": "job-life-1", "user_id": 12, "worker_id": "worker-A", "fencing_token": token1, "now_ms": now}),
        ] {
            let hb = harness.command("worker_job.heartbeat", bad.clone());
            assert_eq!(hb["ok"], false);
            assert_eq!(hb["error"], "stale_fence");
            let state = harness.query("worker_job.claim_state", bad);
            assert_eq!(state["ok"], false);
            assert_eq!(state["error"], "stale_fence");
        }

        // Valid heartbeat advances replay_cursor monotonically.
        let hb_ok = harness.command(
            "worker_job.heartbeat",
            json!({
                "task_id": "job-life-1",
                "user_id": 11,
                "worker_id": "worker-A",
                "fencing_token": token1,
                "now_ms": now,
                "lease_ms": 60_000,
                "replay_cursor": 7,
            }),
        );
        assert_eq!(hb_ok["ok"], true);
        assert_eq!(hb_ok["job"]["replayCursor"], 7);

        // Defer and verify exact lost-ACK replay returns replayed: true without mutating state.
        let defer_req = json!({
            "task_id": "job-life-1",
            "user_id": 11,
            "worker_id": "worker-A",
            "fencing_token": token1,
            "now_ms": now,
            "available_at_ms": now,
            "replay_cursor": 9,
            "observed_cancel_sequence": 0,
        });
        let deferred = harness.command("worker_job.defer", defer_req.clone());
        assert_eq!(deferred["ok"], true);
        assert_eq!(deferred["replayed"], false);
        assert_eq!(deferred["job"]["status"], "suspended");
        let deferred_replay = harness.command("worker_job.defer", defer_req);
        assert_eq!(deferred_replay["ok"], true);
        assert_eq!(deferred_replay["replayed"], true);

        // Re-claim suspended job -> fencing_token increments to 2.
        let claim2 = harness.command(
            "worker_job.claim_next",
            json!({
                "worker_id": "worker-A",
                "user_id": 11,
                "task_kinds": ["lifecycle-proof"],
                "now_ms": now,
                "lease_ms": 60_000,
            }),
        );
        assert_eq!(claim2["taskId"], "job-life-1");
        assert_eq!(claim2["fencingToken"], 2);
        assert_eq!(claim2["attempt"], 2);

        // Close authority while job is running -> simulates crash/restart epoch turnover.
        harness.close();
        claim2["fencingToken"].as_i64().unwrap()
    };

    // Reopen authority on the same directory: new lease_authority_epoch deterministically
    // expires the orphaned running lease without any wall-clock sleep!
    let harness = Harness::at_dir(data_dir);
    let horizon = harness.query("worker_job.claim_horizon", json!({"user_id": 11, "task_kinds": ["lifecycle-proof"]}));
    assert_eq!(horizon["claimableInMs"], 0);

    // Worker-B reclaims the stale-epoch lease -> fencing_token increments to 3.
    let reclaimed = harness.command(
        "worker_job.claim_next",
        json!({
            "worker_id": "worker-B",
            "user_id": 11,
            "task_kinds": ["lifecycle-proof"],
            "now_ms": now,
            "lease_ms": 60_000,
        }),
    );
    assert_eq!(reclaimed["taskId"], "job-life-1");
    assert_eq!(reclaimed["claimOwner"], "worker-B");
    let token3 = reclaimed["fencingToken"].as_i64().unwrap();
    assert_eq!(token3, first_token + 1);
    assert_eq!(reclaimed["attempt"], 3);

    // Stale worker-A (with old token 2) cannot heartbeat or complete!
    let stale_complete = harness.command(
        "worker_job.complete",
        json!({
            "task_id": "job-life-1",
            "user_id": 11,
            "worker_id": "worker-A",
            "fencing_token": first_token,
            "now_ms": now,
            "terminal_status": "succeeded",
        }),
    );
    assert_eq!(stale_complete["ok"], false);
    assert_eq!(stale_complete["error"], "stale_fence_or_cancelled");

    // Request cancellation while running: wrong owner is refused; right owner
    // increments cancelSequence and blocks "succeeded" completion so the worker
    // MUST settle as "cancelled".
    let foreign_cancel = harness.command(
        "worker_job.request_cancel",
        json!({"task_id": "job-life-1", "user_id": 12, "now_ms": now, "reason": "cross-owner"}),
    );
    assert_eq!(foreign_cancel, Value::Null);

    let cancel = harness.command(
        "worker_job.request_cancel",
        json!({"task_id": "job-life-1", "user_id": 11, "now_ms": now, "reason": "user_stop"}),
    );
    assert_eq!(cancel["accepted"], true);
    assert_eq!(cancel["job"]["cancelSequence"], 1);

    let blocked_succeed = harness.command(
        "worker_job.complete",
        json!({
            "task_id": "job-life-1",
            "user_id": 11,
            "worker_id": "worker-B",
            "fencing_token": token3,
            "now_ms": now,
            "terminal_status": "succeeded",
        }),
    );
    assert_eq!(blocked_succeed["ok"], false);
    assert_eq!(blocked_succeed["error"], "stale_fence_or_cancelled");

    // Settling as "cancelled" succeeds.
    let settled = harness.command(
        "worker_job.complete",
        json!({
            "task_id": "job-life-1",
            "user_id": 11,
            "worker_id": "worker-B",
            "fencing_token": token3,
            "now_ms": now,
            "terminal_status": "cancelled",
            "replay_cursor": 12,
        }),
    );
    assert_eq!(settled["ok"], true);
    assert_eq!(settled["job"]["status"], "cancelled");

    // Terminal state immutability: no heartbeat, re-claim, or second completion is accepted.
    assert_eq!(
        harness.command(
            "worker_job.heartbeat",
            json!({"task_id": "job-life-1", "user_id": 11, "worker_id": "worker-B", "fencing_token": token3, "now_ms": now}),
        )["ok"],
        false
    );
    assert_eq!(
        harness.command(
            "worker_job.complete",
            json!({"task_id": "job-life-1", "user_id": 11, "worker_id": "worker-B", "fencing_token": token3, "now_ms": now, "terminal_status": "failed"}),
        )["ok"],
        false
    );
    assert_eq!(
        harness.command(
            "worker_job.claim_next",
            json!({"worker_id": "worker-C", "user_id": 11, "task_kinds": ["lifecycle-proof"], "now_ms": now, "lease_ms": 60_000}),
        ),
        Value::Null
    );
    assert_eq!(harness.query("worker_job.get", json!({"task_id": "job-life-1", "user_id": 11}))["status"], "cancelled");

    harness.close();
}

#[test]
fn worker_job_active_list_projects_attempt_id_when_present() {
    let harness = Harness::new();
    let now = Harness::now_ms();

    harness.command(
        "worker_job.enqueue",
        json!({
            "user_id": 11,
            "task_id": "conversation-attempt:att-42",
            "task_kind": "conversation-attempt",
            "idempotency_key": "active-idem-1",
            "now_ms": now,
            "available_at_ms": now,
            "payload": {"conversationId": "conv-active-1", "attemptId": "att-42", "note": "with-attempt"},
        }),
    );
    harness.command(
        "worker_job.enqueue",
        json!({
            "user_id": 11,
            "task_id": "conversation-plan:plan-9",
            "task_kind": "conversation-plan",
            "idempotency_key": "active-idem-2",
            "now_ms": now + 1,
            "available_at_ms": now + 1,
            "payload": {"conversationId": "conv-active-2", "note": "without-attempt"},
        }),
    );

    let active = harness.query(
        "worker_job.active.list",
        json!({"user_id": 11, "task_kinds": ["conversation-attempt", "conversation-plan"]}),
    );
    let rows = active.as_array().expect("active list array");
    assert_eq!(rows.len(), 2);

    let with_attempt = rows.iter().find(|r| r["taskId"] == "conversation-attempt:att-42").expect("attempt job");
    assert_eq!(with_attempt["userId"], 11);
    assert_eq!(with_attempt["taskKind"], "conversation-attempt");
    assert_eq!(with_attempt["conversationId"], "conv-active-1");
    assert_eq!(with_attempt["attemptId"], "att-42");

    let without_attempt = rows.iter().find(|r| r["taskId"] == "conversation-plan:plan-9").expect("plan job");
    assert_eq!(without_attempt["taskKind"], "conversation-plan");
    assert_eq!(without_attempt["conversationId"], "conv-active-2");
    assert!(without_attempt.get("attemptId").is_none(), "attemptId must be omitted when absent: {without_attempt}");

    harness.close();
}

#[test]
fn record_list_forbids_segmented_namespaces_uses_byte_order_and_sorts_segments_numerically() {
    let harness = Harness::new();

    // Generic `record.list` MUST fail closed on segmented/owner-sensitive namespaces.
    for forbidden_ns in ["task_results", "swarm.run_results.v1"] {
        let err = harness.query_err("record.list", json!({"namespace": forbidden_ns, "limit": 10}));
        assert_eq!(
            err.code, "database_unsupported",
            "expected database_unsupported for generic record.list on {forbidden_ns}, got {err:?}"
        );
    }

    // Byte-order collation (`COLLATE BINARY`): uppercase `'Z'` (0x5A) sorts before lowercase `'a'` (0x61).
    for key in ["case/a", "case/Z", "case/b", "case/A"] {
        harness.command(
            "record.put",
            json!({"namespace": "app.byteorder.v1", "key": key, "value": {"k": key}, "expected_version": 0}),
        );
    }
    let page = harness.query("record.list", json!({"namespace": "app.byteorder.v1", "prefix": "case/", "limit": 10}));
    let keys: Vec<&str> = page.as_array().unwrap().iter().map(|r| r["key"].as_str().unwrap()).collect();
    assert_eq!(keys, vec!["case/A", "case/Z", "case/a", "case/b"]);

    // Multibyte UTF-8 `task_id` and non-zero-padded numeric segment versions (`2` vs `10`)
    // must assemble via indexed range scan and numeric version order (NOT lexicographic `"10" < "2"`).
    let task_id = "任务-utf8";
    harness.command(
        "record.put",
        json!({
            "namespace": "task_results_segments",
            "key": format!("{task_id}:2"),
            "expected_version": 0,
            "value": {"from": [0, 0, 0], "rounds": [{"r": 2}], "segments": [{"s": 2}], "messages": [{"m": 2}]},
        }),
    );
    harness.command(
        "record.put",
        json!({
            "namespace": "task_results_segments",
            "key": format!("{task_id}:10"),
            "expected_version": 0,
            "value": {"from": [1, 1, 1], "rounds": [{"r": 10}], "segments": [{"s": 10}], "messages": [{"m": 10}]},
        }),
    );
    // Unrelated key with a shared prefix + different separator must NOT leak into assembly.
    harness.command(
        "record.put",
        json!({
            "namespace": "task_results_segments",
            "key": format!("{task_id}-other:1"),
            "expected_version": 0,
            "value": {"from": [0, 0, 0], "rounds": [{"r": 999}], "segments": [], "messages": []},
        }),
    );
    harness.command(
        "record.put",
        json!({
            "namespace": "task_results",
            "key": task_id,
            "expected_version": 0,
            "value": {"status": "completed", "_segmented": {"upto": 10, "lens": [2, 2, 2]}},
        }),
    );
    let assembled = harness.query("record.get", json!({"namespace": "task_results", "key": task_id}));
    assert_eq!(assembled["value"]["toolRounds"], json!([{"r": 2}, {"r": 10}]));
    assert_eq!(assembled["value"]["segments"], json!([{"s": 2}, {"s": 10}]));
    assert_eq!(assembled["value"]["messages_snapshot"], json!([{"m": 2}, {"m": 10}]));

    harness.close();
}

#[test]
fn queue_autopilot_arm_returns_user_id_and_lease_ops_enforce_row_instance_id() {
    let harness = Harness::new();
    let now = Harness::now_ms();

    harness.command(
        "conversation.create",
        json!({"conv_id": "conv-q-1", "user_id": 11, "title": "Queue Test", "created_at": now, "settings": {}}),
    );

    // `queue.autopilot.arm` returns `"userId"` both when newly armed (`armed: true`) and when already armed.
    let armed = harness.command(
        "queue.autopilot.arm",
        json!({"conv_id": "conv-q-1", "user_id": 11, "queue_id": "auto-q-1", "config": {"mode": "test"}}),
    );
    assert_eq!(armed["armed"], true);
    assert_eq!(armed["userId"], 11);
    assert_eq!(armed["queueId"], "auto-q-1");

    let already =
        harness.command("queue.autopilot.arm", json!({"conv_id": "conv-q-1", "user_id": 11, "queue_id": "auto-q-2"}));
    assert_eq!(already["armed"], false);
    assert_eq!(already["userId"], 11);

    // Enqueue and dequeue a row to observe its `rowInstanceId`.
    let enq = harness.command(
        "queue.enqueue",
        json!({
            "conv_id": "conv-q-1",
            "user_id": 11,
            "queue_id": "q-row-1",
            "payload": {"text": "hello"},
            "kind": "real",
            "created_at_ms": now,
        }),
    );
    let row_instance_id = enq["rowInstanceId"].as_str().expect("rowInstanceId on enqueue").to_owned();
    assert!(!row_instance_id.is_empty());

    let deq = harness
        .command("queue.dequeue", json!({"conv_id": "conv-q-1", "user_id": 11, "now_ms": now, "lease_ms": 60_000}));
    assert_eq!(deq["rowInstanceId"], row_instance_id);

    // Mismatched `expected_row_instance_id` MUST refuse binding and releasing.
    let stale_bind = harness.command(
        "queue.lease.bind",
        json!({
            "queue_id": "q-row-1",
            "user_id": 11,
            "task_id": "task-1",
            "now_ms": now,
            "lease_ms": 60_000,
            "expected_row_instance_id": "wrong-instance-id",
        }),
    );
    assert_eq!(stale_bind["bound"], false);

    let ok_bind = harness.command(
        "queue.lease.bind",
        json!({
            "queue_id": "q-row-1",
            "user_id": 11,
            "task_id": "task-1",
            "now_ms": now,
            "lease_ms": 60_000,
            "expected_row_instance_id": row_instance_id,
        }),
    );
    assert_eq!(ok_bind["bound"], true);

    let stale_release = harness.command(
        "queue.lease.release",
        json!({
            "queue_id": "q-row-1",
            "user_id": 11,
            "expected_row_instance_id": "wrong-instance-id",
        }),
    );
    assert_eq!(stale_release["released"], false);

    let ok_release = harness.command(
        "queue.lease.release",
        json!({
            "queue_id": "q-row-1",
            "user_id": 11,
            "expected_row_instance_id": row_instance_id,
        }),
    );
    assert_eq!(ok_release["released"], true);

    harness.close();
}
