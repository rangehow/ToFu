use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;
use tofu_sql_authority::payload::Payload;

#[test]
fn worker_dispatch_and_turn_birth_commit_or_roll_back_together() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let create = registry().get("turn.create_pair").unwrap();
    let payload: Payload = json!({
        "conversation_id": "scheduled-conversation",
        "command_id": "timer:stable",
        "user_id": 11,
        "input_projection": {"content": "Timer fired"},
        "conversation_defaults": {"allowCreate": true},
        "dispatch_mode": "conversation_executor",
        "dispatch_worker": true,
        "kind": "timer_reply"
    })
    .as_object()
    .unwrap()
    .clone();
    let admit = || {
        backend
            .command(
                "turn.create_pair",
                "timer-test-admission",
                None,
                &|session| {
                    let result = (create.handler)(session, &payload)?;
                    create.after.unwrap()(session, "turn.create_pair", &payload, result)
                },
                deadline(),
                create.receipt_required,
                create.transaction_timeout_s,
            )
            .map(|result| if result["_storageCommitContract"].is_string() { result["value"].clone() } else { result })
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

    execute(
        "CREATE TRIGGER reject_worker_enqueue BEFORE INSERT ON storage_worker_jobs          BEGIN SELECT RAISE(ABORT, 'forced enqueue failure'); END",
    );
    assert!(admit().is_err());
    let remaining = backend
        .query(
            |session| {
                let turn = session.fetch_one(
                    "SELECT turn_id FROM storage_conversation_turns WHERE conversation_id=?",
                    &tofu_sql_authority::params!["scheduled-conversation"],
                )?;
                Ok(json!(turn.is_some()))
            },
            deadline(),
        )
        .unwrap();
    assert_eq!(remaining, false);

    execute("DROP TRIGGER reject_worker_enqueue");
    let accepted = admit().unwrap();
    let task = accepted["attempt"]["taskId"].as_str().unwrap();
    assert_eq!(task, format!("conversation-attempt:{}", accepted["attempt"]["attemptId"].as_str().unwrap()));
    assert_eq!(accepted["_needsStart"], false);
    assert_eq!(accepted["turn"]["projectionRevision"], 2);

    let replay = admit().unwrap();
    assert_eq!(replay["idempotentReplay"], true);
    assert_eq!(replay["turn"]["turnId"], accepted["turn"]["turnId"]);
    assert_eq!(replay["attempt"]["taskId"], task);
    assert_eq!(replay["_needsStart"], false);
    let jobs = backend
        .query(
            |session| {
                let jobs = session.fetch_all(
                    "SELECT task_id, status FROM storage_worker_jobs WHERE user_id=?",
                    &tofu_sql_authority::params![11i64],
                )?;
                assert_eq!(jobs.len(), 1);
                Ok(json!([jobs[0].text("task_id"), jobs[0].text("status")]))
            },
            deadline(),
        )
        .unwrap();
    assert_eq!(jobs, json!([task, "queued"]));
    backend.close();
}

#[test]
fn timer_delivery_is_atomic_and_preserves_the_live_turn() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let command = |operation: &str, id: &str, value: Value| {
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(value.to_string()));
        let spec = &registry()[operation];
        let payload = value.as_object().unwrap();
        backend.command(
            operation, &digest, Some(id),
            &|session| {
                let result = (spec.handler)(session, payload)?;
                match spec.after {
                    Some(after) => after(session, operation, payload, result),
                    None => Ok(result),
                }
            },
            deadline(), spec.receipt_required, spec.transaction_timeout_s,
        ).map(|result| {
            if result["_storageCommitContract"].is_string() {
                result["value"].clone()
            } else {
                result
            }
        }).unwrap()
    };
    let now = "2026-12-04T09:00:00";
    command("conversation.create", "conversation", json!({"conv_id": "delivery", "user_id": 11}));
    for id in ["start", "waiting"] {
        command("timer.create", id, json!({
            "timer_id": id, "user_id": 11, "conv_id": "delivery",
            "check_instruction": "Check", "continuation_message": format!("Run {id} timer"),
            "created_at": now, "updated_at": now
        }));
    }
    let fire = |timer: &str, command_id: &str, plan: bool| {
        command("timer.update", command_id, json!({
            "timer_id": timer, "user_id": 11,
            "delivery": {"now": now, "config": {"planMode": plan, "model": "gpt-4.1"}}
        }))
    };
    assert_eq!(fire("start", "plan", true)["outcome"], "busy");
    let started = fire("start", "first", false);
    assert_eq!(started["outcome"], "started");
    assert_eq!(fire("start", "first", false), started);
    assert_eq!(fire("start", "repeated", false)["outcome"], "inactive");
    assert_eq!(fire("waiting", "busy-lane", false)["outcome"], "busy");
    let tasks = backend.query(|session| {
        let jobs = session.fetch_all(
            "SELECT task_id FROM storage_worker_jobs WHERE user_id=?",
            &tofu_sql_authority::params![11i64],
        )?;
        Ok(json!(jobs.iter().map(|job| job.text("task_id")).collect::<Vec<_>>()))
    }, deadline()).unwrap();
    assert_eq!(tasks, json!([started["execution_task_id"]]));
    backend.close();
}
