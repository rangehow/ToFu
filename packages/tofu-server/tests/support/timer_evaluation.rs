//! The timer authority accepts only one evaluation under the exact live Worker lease.

use super::*;
use tofu_storage_client::StorageV2Client;

fn open_fixture(root: &Path, connection: Value) -> Arc<StorageV2Client> {
    let connection_path = root.join("evaluation-storage.json");
    std::fs::write(&connection_path, connection.to_string()).unwrap();
    tofu_front_host::storage_auth::open_storage_client(&connection_path, 1).unwrap()
}

fn exercise_admission(storage: &StorageV2Client, seed: impl Fn(&str, Value, &str)) {
    let timer = "evaluation";
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let now = "2026-12-04T09:00:00";
    for id in [timer, "ready", "inactive", "exhausted"] {
        seed(
            "timer.create",
            json!({
                "timer_id":id,"user_id":1,"conv_id":"timer-conversation",
                "check_instruction":"Evaluate once","continuation_message":"Fixture continuation",
                "created_at":now,"updated_at":now,"max_polls":if id == timer { 0 } else { 1 },
            }),
            id,
        );
    }
    for (id, decision) in [("ready", "ready"), ("exhausted", "wait")] {
        seed(
            "timer.poll.commit",
            json!({
                "timer_id":id,"user_id":1,"poll_id":format!("{id}.p1"),
                "poll_time":now,"decision":decision,
            }),
            &format!("{id}-poll"),
        );
    }
    seed(
        "timer.cancel",
        json!({"timer_id":"inactive","user_id":1,"now":now}),
        "cancel-evaluation",
    );
    let job_id = "timer-poll:1:0:evaluation";
    let call = |op: &str, request: Value, id: &str| {
        storage.command(op, request.as_object(), Some(id), None)
    };
    let update = |timer: &str, owner, count, worker: &str, fence| {
        json!({
            "timer_id":timer,"user_id":owner,
            "evaluation":{"poll_count":count,"worker_claim":{"worker_id":worker,"fencing_token":fence}},
        })
    };
    call(
        "worker_job.enqueue",
        json!({
            "task_id":job_id,"task_kind":"timer-poll","user_id":1,"now_ms":now_ms,
            "idempotency_key":job_id,"payload":{"timerId":timer,"pollCount":0},
        }),
        "evaluation-job",
    )
    .unwrap();
    assert!(call(
        "timer.update",
        update(timer, 1, 0, "evaluation-worker", 1),
        "before-lease"
    )
    .is_err());

    let lease = call("worker_job.claim_next", json!({
            "user_id":1,"worker_id":"evaluation-worker","now_ms":now_ms,"task_kinds":["timer-poll"],
    }), "evaluation-lease").unwrap();
    assert_eq!(lease["taskId"], job_id);
    let fence = lease["fencingToken"].as_u64().unwrap();
    assert!(call(
        "timer.update",
        update(timer, 1, 0, "wrong-worker", fence),
        "wrong-worker"
    )
    .is_err());
    assert!(call(
        "timer.update",
        update(timer, 1, 0, "evaluation-worker", fence + 1),
        "wrong-fence"
    )
    .is_err());
    assert!(call(
        "timer.update",
        update(timer, 2, 0, "evaluation-worker", fence),
        "wrong-owner"
    )
    .is_err());
    for (id, count, outcome) in [
        ("other", 0, "missing"),
        ("inactive", 0, "inactive"),
        ("ready", 1, "ready"),
        ("exhausted", 1, "exhausted"),
        (timer, 1, "stale_poll"),
    ] {
        let request = update(id, 1, count, "evaluation-worker", fence);
        let result = call("timer.update", request, &format!("refused:{id}")).unwrap();
        assert_eq!(result["outcome"], outcome);
    }

    let exact = update(timer, 1, 0, "evaluation-worker", fence);
    let outcomes = thread::scope(|scope| {
        let manual = scope.spawn(|| call("timer.update", exact.clone(), "evaluation-manual"));
        let due = scope.spawn(|| call("timer.update", exact.clone(), "evaluation-due"));
        [
            manual.join().unwrap().unwrap(),
            due.join().unwrap().unwrap(),
        ]
    });
    assert!(
        outcomes.iter().any(|value| value["outcome"] == "admitted"),
        "{outcomes:?}"
    );
    assert!(
        outcomes
            .iter()
            .any(|value| value["outcome"] == "already_admitted"),
        "{outcomes:?}"
    );
    let replay = call("timer.update", exact.clone(), "evaluation-manual").unwrap();
    assert_eq!(replay, outcomes[0]);
    let suspended = call(
        "worker_job.defer",
        json!({
            "task_id":job_id,"worker_id":"evaluation-worker","fencing_token":fence,
            "now_ms":now_ms,"available_at_ms":now_ms,"replay_cursor":0,"observed_cancel_sequence":0,
        }),
        "evaluation-handoff",
    )
    .unwrap();
    assert_eq!(suspended["ok"], true);
    let successor = call("worker_job.claim_next", json!({
        "user_id":1,"worker_id":"replacement-worker","now_ms":now_ms,"task_kinds":["timer-poll"],
    }), "replacement-lease").unwrap();
    let successor_fence = successor["fencingToken"].as_u64().unwrap();
    assert!(successor_fence > fence);
    assert!(call("timer.update", exact, "expired-owner").is_err());
    let already = call(
        "timer.update",
        update(timer, 1, 0, "replacement-worker", successor_fence),
        "replacement-admission",
    )
    .unwrap();
    assert_eq!(already["outcome"], "already_admitted");

    let query = |op, request: Value| storage.query(op, request.as_object(), None, None).unwrap();
    let result = |id: &str, worker: &str, fence, owner| {
        json!({
            "timer_id":id,"user_id":owner,"poll_id":format!("{id}.p1"),
            "poll_time":now,"decision":"ready","reason":"Fixture observed readiness",
            "evaluation":{"poll_count":0,"worker_claim":{"worker_id":worker,"fencing_token":fence}},
        })
    };
    assert!(call(
        "timer.poll.commit",
        result(timer, "replacement-worker", successor_fence, 1),
        "replacement-result",
    )
    .is_err());
    let timer = query("timer.get", json!({"timer_id":timer,"user_id":1}));
    assert_eq!(timer["poll_count"], 0);
    assert_eq!(timer["status"], "active");
    assert_eq!(
        query(
            "timer.poll.log",
            json!({"timer_id":"evaluation","user_id":1})
        ),
        json!([])
    );
    assert_eq!(
        query("worker_job.get", json!({"user_id":1,"task_id":job_id}))["replayCursor"],
        1
    );

    let timer = "result";
    seed(
        "timer.create",
        json!({
            "timer_id":timer,"user_id":1,"conv_id":"timer-conversation",
            "check_instruction":"Evaluate once","continuation_message":"Fixture continuation",
            "created_at":now,"updated_at":now,"max_polls":1,
        }),
        "result-timer",
    );
    let job_id = "timer-poll:1:0:result";
    call(
        "worker_job.enqueue",
        json!({
            "task_id":job_id,"task_kind":"timer-poll","user_id":1,"now_ms":now_ms,
            "idempotency_key":job_id,"payload":{"timerId":timer,"pollCount":0},
        }),
        "result-job",
    )
    .unwrap();
    let lease = call(
        "worker_job.claim_next",
        json!({
            "user_id":1,"worker_id":"before-result-worker","now_ms":now_ms,"task_kinds":["timer-poll"],
        }),
        "unadmitted-result-lease",
    )
    .unwrap();
    let prior_fence = lease["fencingToken"].as_u64().unwrap();
    let released = call(
        "worker_job.defer",
        json!({
            "task_id":job_id,"worker_id":"before-result-worker","fencing_token":prior_fence,
            "now_ms":now_ms,"available_at_ms":now_ms,"replay_cursor":0,"observed_cancel_sequence":0,
        }),
        "unadmitted-result-handoff",
    )
    .unwrap();
    assert_eq!(released["ok"], true);
    let lease = call(
        "worker_job.claim_next",
        json!({
            "user_id":1,"worker_id":"result-worker","now_ms":now_ms,"task_kinds":["timer-poll"],
        }),
        "result-lease",
    )
    .unwrap();
    let fence = lease["fencingToken"].as_u64().unwrap();
    assert!(fence > prior_fence);
    assert!(call(
        "worker_job.heartbeat",
        json!({
            "task_id":job_id,"worker_id":"result-worker","fencing_token":fence,
            "now_ms":now_ms,"replay_cursor":fence,
        }),
        "fabricated-admission"
    )
    .is_err());
    assert!(call(
        "worker_job.complete",
        json!({
            "task_id":job_id,"worker_id":"result-worker","fencing_token":fence,
            "now_ms":now_ms,"terminal_status":"succeeded",
        }),
        "unfenced-completion"
    )
    .is_err());
    let output = result(timer, "result-worker", fence, 1);
    assert!(call("timer.poll.commit", output.clone(), "before-admission").is_err());
    assert_eq!(
        query("timer.get", json!({"timer_id":timer,"user_id":1}))["poll_count"],
        0
    );
    assert_eq!(
        query("timer.poll.log", json!({"timer_id":timer,"user_id":1})),
        json!([])
    );
    let admitted = call(
        "timer.update",
        update(timer, 1, 0, "result-worker", fence),
        "result-admit",
    )
    .unwrap();
    assert_eq!(admitted["outcome"], "admitted");
    assert!(call(
        "timer.poll.commit",
        result(timer, "result-worker", fence, 2),
        "foreign-result"
    )
    .is_err());
    let mut legacy = output.clone();
    legacy.as_object_mut().unwrap().remove("evaluation");
    assert!(call("timer.poll.commit", legacy, "unfenced-poll").is_err());
    let ids = ["result-primary", "result-concurrent"];
    let results = thread::scope(|scope| {
        let first = scope.spawn(|| call("timer.poll.commit", output.clone(), ids[0]));
        let second = scope.spawn(|| call("timer.poll.commit", output.clone(), ids[1]));
        [first.join().unwrap(), second.join().unwrap()]
    });
    assert_eq!(
        results.iter().filter(|result| result.is_ok()).count(),
        1,
        "{results:?}"
    );
    let (winner, transcript) = results
        .into_iter()
        .enumerate()
        .find_map(|(index, result)| result.ok().map(|value| (ids[index], value)))
        .unwrap();
    assert_eq!(transcript["advanced"], true);
    assert_eq!(
        call("timer.poll.commit", output.clone(), winner).unwrap(),
        transcript
    );
    assert!(call("timer.poll.commit", output, "duplicate-result").is_err());
    let job = query("worker_job.get", json!({"task_id":job_id,"user_id":1}));
    assert_eq!(job["status"], "succeeded");
    assert_eq!(job["resultRef"], "result.p1");
    assert_eq!(job["replayCursor"], fence);
    let timer_state = query("timer.get", json!({"timer_id":timer,"user_id":1}));
    assert_eq!(timer_state["poll_count"], 1);
    assert_eq!(timer_state["last_poll_decision"], "ready");
    let polls = query("timer.poll.log", json!({"timer_id":timer,"user_id":1}));
    assert_eq!(polls.as_array().unwrap().len(), 1);
    assert_eq!(polls[0]["id"], transcript["id"]);
    assert_eq!(
        call(
            "timer.cancel",
            json!({"timer_id":timer,"user_id":1}),
            "cancel-settled"
        )
        .unwrap()["changed"],
        true
    );
    let retired = call(
        "worker_job.complete",
        json!({
            "task_id":job_id,"user_id":1,"worker_id":"result-worker","fencing_token":fence,
            "now_ms":now_ms,"terminal_status":"cancelled",
        }),
        "rewrite-retired",
    );
    assert!(!retired.is_ok_and(|body| body["ok"] == true));
    assert_eq!(
        query("worker_job.get", json!({"task_id":job_id,"user_id":1})),
        job
    );
    assert_eq!(
        query("timer.poll.log", json!({"timer_id":timer,"user_id":1})),
        polls
    );
}

fn exercise_cancellation(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str)) {
    let storage = open_fixture(&root, connection.clone());
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let now = "2026-12-04T09:00:00";
    let command = |operation: &str, body: Value, id: &str| {
        storage.command(operation, body.as_object(), Some(id), None)
    };
    let query = |operation, body: Value| {
        storage
            .query(operation, body.as_object(), None, None)
            .unwrap()
    };
    let create = |timer_id: &str| {
        seed(
            "timer.create",
            json!({
                "timer_id":timer_id,"user_id":1,"conv_id":"timer-cancel-conversation",
                "check_instruction":"Fixture evaluator","continuation_message":"Continue",
                "created_at":now,
            }),
            timer_id,
        );
    };
    let enqueue = |task: &str, timer: &str, count| {
        command(
            "worker_job.enqueue",
            json!({
                "task_id":task,"task_kind":"timer-poll","user_id":1,"now_ms":now_ms,
                "idempotency_key":task,"payload":{"timerId":timer,"pollCount":count},
            }),
            task,
        )
        .unwrap()
    };
    let job = |task: &str| query("worker_job.get", json!({"user_id":1,"task_id":task}));
    let cancel = |timer: &str, status| {
        super::knowledge_batch_upload::json_response(
            &request_with_body(
                server.address,
                "POST",
                &format!("/api/v4/timer/{timer}/cancel"),
                None,
                "{}",
            ),
            status,
        )
    };
    for timer in ["live", "queued", "neighbor"] {
        create(timer);
    }
    let live = "timer-poll:1:0:live";
    enqueue(live, "live", 0);
    let lease = command(
        "worker_job.claim_next",
        json!({
            "user_id":1,"worker_id":"live-worker","now_ms":now_ms,"task_kinds":["timer-poll"],
        }),
        "claim-live",
    )
    .unwrap();
    assert_eq!(lease["taskId"], live);
    let fence = lease["fencingToken"].as_u64().unwrap();
    let claim = json!({"worker_id":"live-worker","fencing_token":fence});
    let evaluation = json!({"poll_count":0,"worker_claim":claim});
    let admitted = command(
        "timer.update",
        json!({
            "timer_id":"live","user_id":1,"evaluation":evaluation,
        }),
        "admit-live",
    )
    .unwrap();
    assert_eq!(admitted["outcome"], "admitted");
    let finish = json!({
        "task_id":live,"user_id":1,"worker_id":"live-worker","fencing_token":fence,
        "now_ms":now_ms,"terminal_status":"cancelled",
    });
    assert!(
        !command("worker_job.complete", finish.clone(), "before-cancel")
            .is_ok_and(|body| body["ok"] == true)
    );
    let queued = "timer-poll:1:0:queued";
    enqueue(queued, "queued", 0);
    let next = "timer-poll:1:1:live";
    enqueue(next, "live", 1);
    // A job at the expected key with a different payload is not this evaluator.
    let neighbor = "timer-poll:1:0:neighbor";
    enqueue(neighbor, "unrelated-timer", 0);
    cancel("live", 200);
    cancel("queued", 200);
    cancel("neighbor", 200);
    cancel("live", 404);
    assert_eq!(job(queued)["status"], "cancelled");
    assert_eq!(job(queued)["cancelSequence"], 1);
    assert_eq!(job(next)["status"], "queued");
    assert_eq!(job(neighbor)["status"], "queued");
    let observed = query(
        "worker_job.claim_state",
        json!({
            "task_id":live,"user_id":1,"worker_id":"live-worker","fencing_token":fence,"now_ms":now_ms,
        }),
    );
    assert_eq!(observed["ok"], true);
    assert_eq!(observed["cancelSequence"], 1);
    assert!(observed["cancelRequestedAtMs"].as_u64().unwrap() > 0);
    assert!(command(
        "timer.poll.commit",
        json!({
            "timer_id":"live","user_id":1,"poll_id":"live.p1","poll_time":now,
            "decision":"ready","evaluation":evaluation,
        }),
        "late-poll"
    )
    .is_err());
    for (field, value) in [
        ("fencing_token", json!(fence + 1)),
        ("worker_id", json!("neighbor-worker")),
        ("result_ref", json!("invented")),
        ("replay_cursor", json!(fence + 1)),
        ("terminal_status", json!("succeeded")),
    ] {
        let mut invalid = finish.clone();
        invalid[field] = value;
        let attempt = command("worker_job.complete", invalid, &format!("forged-{field}"));
        assert!(!attempt.is_ok_and(|body| body["ok"] == true), "{field}");
    }
    let accepted = command("worker_job.complete", finish.clone(), "cancel-ack").unwrap();
    assert_eq!(accepted["ok"], true);
    assert_eq!(
        command("worker_job.complete", finish.clone(), "cancel-ack").unwrap(),
        accepted
    );
    let repeated = command("worker_job.complete", finish, "cancel-repeat");
    assert!(!repeated.is_ok_and(|body| body["ok"] == true));
    let cancelled = job(live);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["cancelSequence"], 1);
    assert_eq!(cancelled["replayCursor"], fence);
    assert_eq!(cancelled["resultRef"], "");
    let timer = query("timer.get", json!({"timer_id":"live","user_id":1}));
    assert_eq!(timer["status"], "cancelled");
    assert_eq!(timer["poll_count"], 0);
    assert_eq!(
        query("timer.poll.log", json!({"timer_id":"live","user_id":1})),
        json!([])
    );
}

#[test]
fn sqlite_timer_evaluation_cancels_the_exact_queued_and_live_worker() {
    let root = scratch("sqlite-timer-evaluation-cancel");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    exercise_cancellation(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |operation, body, id| {
            sidecar.seed(operation, body, id);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_timer_evaluation_cancels_the_exact_queued_and_live_worker() {
    let root = scratch("tofudb-timer-evaluation-cancel");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let storage = open_fixture(&root, connection.clone());
    exercise_cancellation(root, connection, |operation, body, id| {
        storage
            .command(operation, body.as_object(), Some(id), None)
            .unwrap();
    });
}

#[test]
fn sqlite_timer_evaluation_requires_one_live_owned_worker_lease() {
    let root = scratch("sqlite-timer-evaluation");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let storage = open_fixture(
        &root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
    );
    exercise_admission(&storage, |op, payload, id| {
        sidecar.seed(op, payload, id);
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_timer_evaluation_requires_one_live_owned_worker_lease() {
    let root = scratch("tofudb-timer-evaluation");
    let authority = start_native_authority(&root, false);
    let storage = open_fixture(
        &root,
        json!({
            "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
            "ownerId":1,"tenantId":1,
        }),
    );
    exercise_admission(&storage, |op, payload, id| {
        storage
            .command(op, payload.as_object(), Some(id), None)
            .unwrap();
    });
}
