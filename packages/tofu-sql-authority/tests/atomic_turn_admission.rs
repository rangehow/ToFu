use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::ops::registry;
use tofu_sql_authority::payload::Payload;

fn invoke(
    backend: &Backend,
    operation: &str,
    command_id: &str,
    value: Value,
) -> Result<Value, tofu_sql_authority::error::StorageError> {
    use sha2::{Digest, Sha256};

    let digest = hex::encode(Sha256::digest(value.to_string()));
    let spec = &registry()[operation];
    let payload = value.as_object().unwrap();
    backend
        .command(
            operation,
            &digest,
            Some(command_id),
            &|session| {
                let result = (spec.handler)(session, payload)?;
                match spec.after {
                    Some(after) => after(session, operation, payload, result),
                    None => Ok(result),
                }
            },
            Instant::now() + Duration::from_secs(10),
            spec.receipt_required,
            spec.transaction_timeout_s,
        )
        .map(|mut result| if result["_storageCommitContract"].is_string() { result["value"].take() } else { result })
}

#[test]
fn stopped_sql_turn_birth_returns_the_abort_receipt_without_sync_or_worker_writes() {
    use sha2::{Digest, Sha256};
    use std::time::{SystemTime, UNIX_EPOCH};

    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let conversation = "stop-before-sql-birth";
    let cutoff = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let key = format!("11:{:x}", Sha256::digest(conversation));
    let fence = invoke(
        &backend,
        "record.put",
        "stop-fence",
        json!({
            "user_id":11,"namespace":"conversation.pending_abort.v1","key":key,
            "expected_version":0,
            "value":{"owner":11,"conversationId":conversation,"occurredAt":cutoff as f64 / 1000.0},
        }),
    )
    .unwrap();
    assert_eq!(fence["version"], 1);
    let send = |command: &str, ingress_ms| {
        invoke(
            &backend,
            "turn.create_pair",
            command,
            json!({
                "conversation_id":conversation,"user_id":11,"command_id":command,
                "input_projection":{"content":"Test a stopped send"},
                "conversation_defaults":{"allowCreate":true},
                "dispatch_mode":"conversation_executor","dispatch_worker":true,
                "config":{"_dispatchRequestStartedAtMs":ingress_ms,"model":"fixture"},
            }),
        )
    };
    assert_eq!(send("old", cutoff - 1).unwrap(), json!({"aborted":true}));
    let absent =
        backend
            .query(
                |session| {
                    assert!(session.fetch_one("SELECT task_id FROM storage_worker_jobs", &[])?.is_none());
                    assert!(session.fetch_one(
                "SELECT sync_sequence FROM storage_conversation_changes WHERE conversation_id=? AND user_id=?",
                &tofu_sql_authority::params![conversation, 11i64],
            )?.is_none());
                    (registry()["conversation.get"].handler)(
                        session,
                        json!({"conv_id":conversation,"user_id":11}).as_object().unwrap(),
                    )
                },
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap();
    assert!(absent.is_null(), "{absent}");
    let new = send("new", cutoff + 1).unwrap();
    assert_eq!(new["attempt"]["commandId"], "new");
    assert!(new["attempt"]["taskId"].is_string());
    backend.close();
}

/// Worker admission already names the direct conversation-executor path, so a
/// producer that omits the optional `dispatch_mode` declaration must still birth
/// a worker Turn. A queued binding on worker admission stays a protocol error.
#[test]
fn worker_admission_without_a_dispatch_mode_declaration_births_a_worker_turn() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let pair = invoke(
        &backend,
        "turn.create_pair",
        "delegate-turn",
        json!({
            "conversation_id":"delegated-worker","user_id":11,"command_id":"delegate-turn",
            "input_actor":"virtual_user",
            "input_projection":{"content":"Add parser tests"},
            "conversation_defaults":{"allowCreate":true},
            "dispatch_worker":true,
            "config":{"model":"fixture"},
        }),
    )
    .unwrap();
    assert_eq!(pair["attempt"]["status"], "pending");
    assert!(pair["attempt"]["taskId"].as_str().is_some_and(|task| !task.is_empty()), "{pair}");

    let queued_worker = invoke(
        &backend,
        "turn.create_pair",
        "queued-worker",
        json!({
            "conversation_id":"queued-worker-lane","user_id":11,"command_id":"queued-worker",
            "input_actor":"human",
            "input_projection":{"content":"Queued worker dispatch"},
            "conversation_defaults":{"allowCreate":true},
            "queue_binding":{"queueId":"queued-worker-queue"},
            "dispatch_worker":true,
            "config":{"model":"fixture"},
        }),
    )
    .unwrap_err();
    assert_eq!(queued_worker.code, "database_protocol_error");
    assert!(
        queued_worker.message.contains("Worker admission requires a non-queued executor Turn"),
        "{queued_worker:?}"
    );
    let absent = backend
        .query(
            |session| {
                (registry()["conversation.get"].handler)(
                    session,
                    json!({"conv_id":"queued-worker-lane","user_id":11}).as_object().unwrap(),
                )
            },
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
    assert!(absent.is_null(), "{absent}");
    backend.close();
}

#[test]
fn attended_sql_regenerate_rolls_back_the_attempt_if_worker_queueing_fails() {
    use sha2::{Digest, Sha256};
    use std::time::{SystemTime, UNIX_EPOCH};

    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let conversation = "browser-regenerate";
    invoke(
        &backend,
        "conversation.create",
        "new-conversation",
        json!({
            "conv_id":conversation,"user_id":11,"title":"Regenerate fixture",
        }),
    )
    .unwrap();
    let original = invoke(&backend, "turn.append_settled", "input", json!({
        "conversation_id":conversation,"user_id":11,"command_id":"input","turn_id":"input",
        "actor":"human","kind":"input","projection":{"content":"Original text","replyQuotes":["Original quote"],"convRefs":[{"id":"example-source","title":"Example"}],"timestamp":123,
            "originalContent":"old translated source","translatedContent":"old translation"},
    })).unwrap();
    let source = invoke(
        &backend,
        "turn.append_settled",
        "reply",
        json!({
            "conversation_id":conversation,"user_id":11,"command_id":"reply","turn_id":"reply",
            "actor":"assistant","kind":"reply","projection":{"content":"Original answer"},
        }),
    )
    .unwrap();
    let principal = json!({"kind":"user","subject_id":"account:browser",
        "owner_user_id":11,"tenant_id":"7","scopes":[]});
    let cutoff = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let key = format!("11:{:x}", Sha256::digest(conversation));
    invoke(
        &backend,
        "record.put",
        "regenerate-stop-fence",
        json!({
            "user_id":11,"namespace":"conversation.pending_abort.v1","key":key,
            "expected_version":0,
            "value":{"owner":11,"conversationId":conversation,"occurredAt":cutoff as f64 / 1000.0},
        }),
    )
    .unwrap();
    let payload = json!({
        "conversation_id":conversation,"user_id":11,"command_id":"retry","turn_id":"reply",
        "expected_conversation_revision":source["conversationRevision"],
        "expected_projection_revision":source["turn"]["projectionRevision"],
        "expected_input_projection_revision":original["turn"]["projectionRevision"],
        "input_update":{"content":"Edited text","replyQuotes":["Corrected quote"],"convRefs":[],"contextSnapshot":{"snapshot":{"model":"fixture"}}},
        "operation":"regenerate","dispatch_mode":"conversation_executor",
        "target_actor":"assistant","target_kind":"reply","dispatch_principal":principal,
        "config":{"model":"fixture","_dispatchRequestStartedAtMs":cutoff + 1,
            "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}},
    });
    let mut stopped = payload.clone();
    stopped["config"]["_dispatchRequestStartedAtMs"] = json!(cutoff - 1);
    assert_eq!(invoke(&backend, "turn.attempt.create", "stopped-retry", stopped).unwrap(), json!({"aborted":true}));
    let fixture_sql = |statement: &str| {
        backend
            .command(
                "test.setup",
                "",
                None,
                &|session| {
                    session.execute(statement, &[])?;
                    Ok(Value::Null)
                },
                Instant::now() + Duration::from_secs(10),
                false,
                None,
            )
            .unwrap();
    };
    fixture_sql("CREATE TRIGGER reject_regenerate_enqueue BEFORE INSERT ON storage_worker_jobs BEGIN SELECT RAISE(ABORT, 'forced regenerate queue failure'); END");
    assert!(invoke(&backend, "turn.attempt.create", "retry", payload.clone()).is_err());
    let deadline = || Instant::now() + Duration::from_secs(10);
    let old = backend
        .query(
            |session| {
                assert!(session
                    .fetch_one("SELECT attempt_id FROM storage_generation_attempts WHERE command_id='retry'", &[],)?
                    .is_none());
                let parent = (registry()["turn.get"].handler)(
                    session,
                    json!({
                        "conversation_id":conversation,"turn_id":"input","user_id":11,
                    })
                    .as_object()
                    .unwrap(),
                )?;
                assert_eq!(parent, original["turn"]);
                (registry()["turn.get"].handler)(
                    session,
                    json!({
                        "conversation_id":conversation,"turn_id":"reply","user_id":11,
                    })
                    .as_object()
                    .unwrap(),
                )
            },
            deadline(),
        )
        .unwrap();
    assert_eq!(old, source["turn"]);
    fixture_sql("DROP TRIGGER reject_regenerate_enqueue");
    let mut stale = payload.clone();
    stale["expected_input_projection_revision"] = json!(0);
    let error = invoke(&backend, "turn.attempt.create", "stale", stale).unwrap_err();
    assert_eq!(error.code, "turn_projection_stale");
    let accepted = invoke(&backend, "turn.attempt.create", "retry", payload.clone()).unwrap();
    let edited = &accepted["submittedTurn"];
    assert_eq!(edited["turnId"], "input");
    assert_eq!(edited["projection"]["content"], "Edited text");
    assert_eq!(edited["projection"]["replyQuotes"], json!(["Corrected quote"]));
    assert_eq!(edited["projection"]["convRefs"], json!([]));
    assert_eq!(edited["projection"]["segments"][0]["text"], "Edited text");
    assert_eq!(edited["projection"]["timestamp"], 123);
    assert_eq!(edited["projection"]["contextSnapshot"]["snapshot"]["model"], "fixture");
    assert!(edited["projection"].get("translatedContent").is_none());
    assert_eq!(accepted["turn"]["turnId"], "reply");
    assert_eq!(accepted["turn"]["status"], "pending");
    assert_eq!(accepted["_needsStart"], false);
    assert_eq!(accepted["turn"]["projection"]["content"], "");
    let replay = invoke(&backend, "turn.attempt.create", "retry-replay", payload).unwrap();
    assert_eq!(replay["idempotentReplay"], true);
    assert_eq!(replay["attempt"], accepted["attempt"]);
    assert_eq!(replay["submittedTurn"], accepted["submittedTurn"]);
    let job = backend
        .query(
            |session| {
                (registry()["worker_job.get"].handler)(
                    session,
                    json!({
                        "user_id":11,"task_id":accepted["attempt"]["taskId"],
                    })
                    .as_object()
                    .unwrap(),
                )
            },
            deadline(),
        )
        .unwrap();
    assert_eq!(job["status"], "queued");
    assert_eq!(job["payload"]["principal"], principal);
    assert_eq!(job["payload"]["operation"], "regenerate");
    let execution = backend
        .query(
            |session| {
                (registry()["turn.attempt.get"].handler)(
                    session,
                    json!({
                        "user_id":11,"attempt_id":accepted["attempt"]["attemptId"],"include_execution_config":true,
                    })
                    .as_object()
                    .unwrap(),
                )
            },
            deadline(),
        )
        .unwrap();
    assert_eq!(execution["config"]["model"], "fixture");
    assert!(execution["config"].get("_resumeSource").is_none());
    backend.close();
}

#[test]
fn attended_sql_discard_rechecks_the_review_and_rolls_back_the_exact_suffix() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let conversation = "browser-regenerate-discard";
    invoke(
        &backend,
        "conversation.create",
        "new-conversation",
        json!({
            "conv_id":conversation,"user_id":11,
        }),
    )
    .unwrap();
    let append = |id, actor, kind, text| {
        invoke(
            &backend,
            "turn.append_settled",
            id,
            json!({
                "conversation_id":conversation,"user_id":11,"command_id":id,"turn_id":id,
                "actor":actor,"kind":kind,"projection":{"content":text},
            }),
        )
        .unwrap()
    };
    let input = append("input", "human", "input", "Original question");
    let reply = append("reply", "assistant", "reply", "Original answer");
    let later = append("later", "human", "input", "Old preview");
    let principal = json!({"kind":"user","subject_id":"account:browser",
        "owner_user_id":11,"tenant_id":"7","scopes":[]});
    let mut payload = json!({
        "conversation_id":conversation,"user_id":11,"command_id":"regenerate-discard","turn_id":"reply",
        "expected_conversation_revision":later["conversationRevision"],
        "expected_projection_revision":reply["turn"]["projectionRevision"],
        "expected_input_projection_revision":input["turn"]["projectionRevision"],
        "input_update":{"content":"Edited question"},
        "operation":"regenerate","dispatch_mode":"conversation_executor",
        "target_actor":"assistant","target_kind":"reply","dispatch_principal":principal,
        "config":{"model":"fixture","_dispatchRequestStartedAtMs":1000,
            "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}},
    });
    let retry = |id, body: &Value| invoke(&backend, "turn.attempt.create", id, body.clone());
    let review = retry("review", &payload).unwrap();
    assert_eq!(review["error"]["kind"], "later_turns_unacknowledged");
    assert_eq!(review["laterTurns"]["turnIds"], json!(["later"]));
    assert_eq!(review["laterTurns"]["turns"][0]["preview"], "Old preview");
    let rewritten = invoke(
        &backend,
        "turn.projection.update",
        "rewritten",
        json!({
            "conversation_id":conversation,"user_id":11,"turn_id":"later",
            "expected_projection_revision":later["turn"]["projectionRevision"],
            "projection":{"content":"Changed under the same Turn ID"},
        }),
    )
    .unwrap();
    payload["expected_conversation_revision"] = rewritten["conversationRevision"].clone();
    payload["discard_later_turn_ids"] = review["laterTurns"]["turnIds"].clone();
    payload["reviewed_conversation_revision"] = review["laterTurnsReviewRevision"].clone();
    let renewed = retry("outdated-confirmation", &payload).unwrap();
    assert_eq!(renewed["error"]["kind"], "later_turns_changed");
    assert_eq!(renewed["laterTurns"]["turnIds"], json!(["later"]));
    assert_eq!(renewed["laterTurns"]["turns"][0]["preview"], "Changed under the same Turn ID");
    payload["reviewed_conversation_revision"] = renewed["laterTurnsReviewRevision"].clone();
    let fixture = |sql: &str| {
        backend
            .command(
                "test.fixture",
                "",
                None,
                &|session| {
                    session.execute(sql, &[])?;
                    Ok(Value::Null)
                },
                Instant::now() + Duration::from_secs(10),
                false,
                None,
            )
            .unwrap()
    };
    fixture("UPDATE storage_conversation_turns SET status='running' WHERE turn_id='later'");
    assert_eq!(retry("live-tail", &payload).unwrap_err().code, "database_conflict");
    fixture("UPDATE storage_conversation_turns SET status='completed' WHERE turn_id='later'");
    let branch = invoke(
        &backend,
        "turn.branch.create",
        "saved-branch",
        json!({
            "conversation_id":conversation,"user_id":11,"parent_turn_id":"later",
            "expected_projection_revision":rewritten["turn"]["projectionRevision"],
        }),
    )
    .unwrap();
    payload["expected_conversation_revision"] = branch["conversationRevision"].clone();
    payload["reviewed_conversation_revision"] = branch["conversationRevision"].clone();
    assert_eq!(retry("saved-branch", &payload).unwrap_err().code, "turn_lane_advanced");
    let removed_branch = invoke(
        &backend,
        "turn.branch.delete",
        "delete-saved-branch",
        json!({
            "conversation_id":conversation,"user_id":11,"parent_turn_id":"later",
            "lane_id":branch["lane"]["laneId"],
        }),
    )
    .unwrap();
    assert_eq!(removed_branch["deletedTurnIds"], json!([]));
    payload["expected_conversation_revision"] = removed_branch["conversationRevision"].clone();
    let unbranched_review = retry("review-unbranched-tail", &payload).unwrap();
    assert_eq!(unbranched_review["error"]["kind"], "later_turns_changed");
    payload["reviewed_conversation_revision"] = unbranched_review["laterTurnsReviewRevision"].clone();
    fixture("CREATE TRIGGER reject_discard_enqueue BEFORE INSERT ON storage_worker_jobs BEGIN SELECT RAISE(ABORT, 'forced queue failure'); END");
    assert!(retry("failed-confirmation", &payload).is_err());
    let read = |id| {
        backend
            .query(
                |session| {
                    (registry()["turn.get"].handler)(
                        session,
                        json!({
                            "conversation_id":conversation,"turn_id":id,"user_id":11,
                        })
                        .as_object()
                        .unwrap(),
                    )
                },
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
    };
    assert_eq!(read("later")["projection"]["content"], "Changed under the same Turn ID");
    assert_eq!(read("input"), input["turn"]);
    assert_eq!(read("reply"), reply["turn"]);
    fixture("DROP TRIGGER reject_discard_enqueue");
    let accepted = retry("approved", &payload).unwrap();
    assert_eq!(accepted["deletedTurnIds"], json!(["later"]));
    assert_eq!(accepted["submittedTurn"]["projection"]["content"], "Edited question");
    assert!(accepted["attempt"]["taskId"].is_string());
    assert!(read("later").is_null());
    assert_eq!(retry("replay", &payload).unwrap()["attempt"], accepted["attempt"]);
    backend.close();
}

#[test]
fn worker_dispatch_and_turn_birth_commit_or_roll_back_together() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(10);
    let create = registry().get("turn.create_pair").unwrap();
    let principal = json!({"kind":"user","subject_id":"account:browser","owner_user_id":11,
        "tenant_id":"7","scopes":[]});
    let payload: Payload = json!({
        "conversation_id": "scheduled-conversation",
        "command_id": "timer:stable",
        "user_id": 11,
        "input_projection": {"content": "Timer fired"},
        "conversation_defaults": {"allowCreate": true},
        "dispatch_mode": "conversation_executor",
        "dispatch_worker": true,
        "require_new_conversation": true,
        "dispatch_principal": principal,
        "config":{"_conversationExecutionIdentity":{"version":1,"principal":principal,"attended":true}},
        "kind": "timer_reply"
    })
    .as_object()
    .unwrap()
    .clone();
    let admit_payload = |payload: &Payload| {
        let command_id = payload.get("command_id").and_then(Value::as_str);
        backend
            .command(
                "turn.create_pair",
                "timer-test-admission",
                command_id,
                &|session| {
                    let result = (create.handler)(session, payload)?;
                    create.after.unwrap()(session, "turn.create_pair", payload, result)
                },
                deadline(),
                create.receipt_required,
                create.transaction_timeout_s,
            )
            .map(|result| if result["_storageCommitContract"].is_string() { result["value"].clone() } else { result })
    };
    let admit = || admit_payload(&payload);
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
    let mut raced = payload.clone();
    raced.insert("command_id".into(), json!("competing-browser-send"));
    let rejection = admit_payload(&raced).unwrap_err();
    assert!(rejection.to_string().contains("turn_lane_advanced"), "{rejection}");
    let jobs = backend
        .query(
            |session| {
                let jobs = session.fetch_all(
                    "SELECT task_id, status, tenant_id FROM storage_worker_jobs WHERE user_id=?",
                    &tofu_sql_authority::params![11i64],
                )?;
                assert_eq!(jobs.len(), 1);
                assert_eq!(jobs[0].text("tenant_id"), "7");
                Ok(json!([jobs[0].text("task_id"), jobs[0].text("status")]))
            },
            deadline(),
        )
        .unwrap();
    assert_eq!(jobs, json!([task, "queued"]));
    let query = json!({"task_id":task,"user_id":11});
    let job = backend
        .query(|session| (registry()["worker_job.get"].handler)(session, query.as_object().unwrap()), deadline())
        .unwrap();
    assert_eq!(job["payload"]["principal"], principal);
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
        backend
            .command(
                operation,
                &digest,
                Some(id),
                &|session| {
                    let result = (spec.handler)(session, payload)?;
                    match spec.after {
                        Some(after) => after(session, operation, payload, result),
                        None => Ok(result),
                    }
                },
                deadline(),
                spec.receipt_required,
                spec.transaction_timeout_s,
            )
            .map(|result| if result["_storageCommitContract"].is_string() { result["value"].clone() } else { result })
            .unwrap()
    };
    let now = "2026-12-04T09:00:00";
    command("conversation.create", "conversation", json!({"conv_id": "delivery", "user_id": 11}));
    for id in ["start", "waiting"] {
        command(
            "timer.create",
            id,
            json!({
                "timer_id": id, "user_id": 11, "conv_id": "delivery",
                "check_instruction": "Check", "continuation_message": format!("Run {id} timer"),
                "created_at": now, "updated_at": now
            }),
        );
    }
    let fire = |timer: &str, command_id: &str, plan: bool| {
        command(
            "timer.update",
            command_id,
            json!({
                "timer_id": timer, "user_id": 11,
                "delivery": {"now": now, "config": {"planMode": plan, "model": "gpt-4.1"}}
            }),
        )
    };
    assert_eq!(fire("start", "plan", true)["outcome"], "busy");
    let started = fire("start", "first", false);
    assert_eq!(started["outcome"], "started");
    assert_eq!(fire("start", "first", false), started);
    assert_eq!(fire("start", "repeated", false)["outcome"], "inactive");
    assert_eq!(fire("waiting", "busy-lane", false)["outcome"], "busy");
    let tasks = backend
        .query(
            |session| {
                let jobs = session.fetch_all(
                    "SELECT task_id FROM storage_worker_jobs WHERE user_id=?",
                    &tofu_sql_authority::params![11i64],
                )?;
                Ok(json!(jobs.iter().map(|job| job.text("task_id")).collect::<Vec<_>>()))
            },
            deadline(),
        )
        .unwrap();
    assert_eq!(tasks, json!([started["execution_task_id"]]));

    command("conversation.create", "agent-conversation", json!({"conv_id":"agent-target","user_id":11}));
    let query = |operation: &str, value: Value| {
        let spec = &registry()[operation];
        backend.query(|session| (spec.handler)(session, value.as_object().unwrap()), deadline()).unwrap()
    };
    let revision = query(
        "conversation.get",
        json!({
            "conv_id":"agent-target","user_id":11,"derive_messages":false,
        }),
    )["metadata"]["rev"]
        .as_u64()
        .unwrap();
    command(
        "scheduler.task.create",
        "create-agent",
        json!({
            "user_id":11,"task_id":"agent","name":"Watch changes","schedule":"* * * * *",
            "command":"Review changes","task_type":"agent","target_conv_id":"agent-target",
            "created_at":now,"updated_at":now,
        }),
    );
    let task_query = json!({"task_id":"agent","user_id":11});
    let old = query("scheduler.task.get", task_query.clone());
    let launch = |user_id, tools: Value, config: Value, id: &str| {
        command(
            "scheduler.task.update",
            id,
            json!({
                "task_id":"agent","user_id":user_id,"manual_delivery":{
                    "target":"agent-target","tools_config":tools,"config":config,
                    "command_id":"manual:agent","now":now,"expected_revision":revision,
                },
            }),
        )
    };
    let tools = old["tools_config"].clone();
    let model = json!({"model":"gpt-4.1"});
    assert_eq!(launch(12, tools.clone(), model.clone(), "agent-foreign")["outcome"], "missing");
    assert_eq!(launch(11, json!({"search":false}), model.clone(), "agent-changed")["outcome"], "changed");
    assert_eq!(launch(11, tools.clone(), json!({"model":"gpt-4.1","planMode":true}), "agent-plan")["outcome"], "busy");
    let accepted = launch(11, tools.clone(), model.clone(), "agent-start");
    assert_eq!(accepted["outcome"], "started", "{accepted}");
    assert_eq!(launch(11, tools.clone(), model.clone(), "agent-start"), accepted);
    assert_eq!(launch(11, tools, model, "agent-busy")["outcome"], "busy");
    let execution = &accepted["execution_task_id"];
    let row = query("scheduler.task.get", task_query.clone());
    assert_eq!(row["last_execution_task_id"], *execution);
    assert_eq!(row["last_execution_status"], "running");
    assert_eq!(row["execution_count"].as_i64().unwrap(), old["execution_count"].as_i64().unwrap() + 1);
    assert_eq!(query("worker_job.get", json!({"task_id":execution,"user_id":11}))["status"], "queued");
    let claim = |id| {
        command(
            "worker_job.claim_next",
            id,
            json!({
                "worker_id":"scheduler-test/worker","task_kinds":["conversation-attempt"],
                "now_ms":2000,"lease_ms":60000,
            }),
        )
    };
    let mut job = claim("claim-neighbor");
    if job["taskId"] == started["execution_task_id"] {
        job = claim("claim-scheduled");
    }
    assert_eq!(job["taskId"], *execution);
    let settlement = command(
        "worker_job.complete",
        "complete-scheduled",
        json!({
            "task_id":execution,"worker_id":"scheduler-test/worker","fencing_token":job["fencingToken"],
            "terminal_status":"failed","now_ms":2100,
        }),
    );
    assert_eq!(settlement["ok"], true, "{settlement}");
    assert_eq!(query("scheduler.task.get", task_query)["last_execution_status"], "error");
    backend.close();
}

#[test]
fn attended_sql_continue_pins_the_source_checkpoint_and_rolls_back_dispatch_failure() {
    verify_attended_sql_resume("continue");
}

#[test]
fn attended_sql_checkpoint_resume_rewinds_atomically_with_worker_dispatch() {
    verify_attended_sql_resume("checkpoint_resume");
}

#[test]
fn attended_sql_late_guidance_commits_the_answer_and_job_together() {
    verify_attended_sql_resume("answer_guidance");
}

fn verify_attended_sql_resume(operation: &str) {
    use tofu_contracts::pending_guidance::PendingGuidanceWitness;
    let rewind = operation == "checkpoint_resume";
    let late = operation == "answer_guidance";
    let draft = "Abandoned draft";
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let conversation = "browser-checkpoint-continue";
    let principal = json!({"kind":"user","subject_id":"account:browser",
        "owner_user_id":11,"tenant_id":"7","scopes":[]});
    let config = json!({"model":"fixture","_dispatchRequestStartedAtMs":now,
        "_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}});
    let source = invoke(
        &backend,
        "turn.create_pair",
        "birth-source",
        json!({
            "conversation_id":conversation,"user_id":11,"command_id":"birth-source",
            "input_projection":{"content":"Keep the original question"},
            "conversation_defaults":{"allowCreate":true},"dispatch_mode":"conversation_executor",
            "dispatch_worker":true,"dispatch_principal":principal,"config":config,
        }),
    )
    .unwrap();
    let attempt = &source["attempt"]["attemptId"];
    let turn = &source["turn"]["turnId"];
    let task = &source["attempt"]["taskId"];
    let job = invoke(
        &backend,
        "worker_job.claim_next",
        "claim-source",
        json!({
            "worker_id":"checkpoint-writer","task_kinds":["conversation-attempt"],"now_ms":now,
            "lease_ms":60000,
        }),
    )
    .unwrap();
    let claim = json!({"worker_id":"checkpoint-writer","fencing_token":job["fencingToken"]});
    let started = invoke(
        &backend,
        "turn.attempt.start",
        "start-source",
        json!({
            "user_id":11,"attempt_id":attempt,"task_id":task,"worker_claim":claim,
        }),
    )
    .unwrap();
    assert_eq!(started["status"], "running");
    let witness = PendingGuidanceWitness {
        guidance_id: "hg_operation".into(),
        tool_call_id: "question-call".into(),
        operation_id: "operation".into(),
        arguments: r#"{"question":"Which target?"}"#.into(),
        assistant_content: String::new(),
        question: "Which target?".into(),
    };
    let question = json!({"roundNum":1,"toolCallId":witness.tool_call_id,"toolName":"ask_human",
        "status":"awaiting_human","guidanceId":witness.guidance_id,"guidanceType":"free_text",
        "guidanceQuestion":witness.question});
    let projection = json!({"content":if rewind { draft } else { "" },
        "toolRounds":if late {json!([question])} else {json!([{"toolCallId":"retained","toolName":"read_file",
            "toolContent":"saved","status":"completed"}])},"usage":{"rounds":1,"inputTokens":90}});
    let anchor = if late { witness.anchor(&projection).unwrap() } else { json!({}) };
    let append_fact = |sequence, event| {
        let result = invoke(
            &backend,
            "event.append",
            &format!("proof-{sequence}"),
            json!({
                "user_id":11, "task_id":task, "worker_claim":claim, "sequence":sequence,"event":event,
            }),
        )
        .unwrap();
        assert_eq!(result["inserted"], true, "{result}");
    };
    if late {
        append_fact(1, json!({"type":"round_start","roundNum":1}));
        append_fact(2, json!({"type":"tool_start","roundNum":1,"toolName":"ask_human","query":witness.arguments}));
        append_fact(
            3,
            json!({"type":"round_usage","roundNum":1,"tag":"R1","model":"fixture",
            "tokensIn":90,"tokensOut":4,"usage":{"prompt_tokens":90,"completion_tokens":4,"estimated_cost_usd":0.001}}),
        );
        append_fact(
            4,
            json!({"type":"tool_effect","roundNum":1,"toolCallId":witness.tool_call_id,
            "toolName":"ask_human","executionEffect":{"state":"entered","operationId":witness.operation_id}}),
        );
        append_fact(
            5,
            json!({"type":"human_guidance_request","roundNum":1,"toolCallId":witness.tool_call_id,
            "guidanceId":witness.guidance_id,"question":witness.question,"responseType":"free_text","options":[]}),
        );
    }
    invoke(
        &backend,
        "turn.event.record",
        "retire-source",
        json!({
            "user_id":11,"attempt_id":attempt,"task_id":task,"worker_claim":claim,
            "event_type":"terminal_settlement","terminal":true,"status":"interrupted",
            "projection":projection,
            "settlement":{"outcome":"interrupted","cause":"server_restart",
                "resumeOptions":[{"operation":operation,"anchor":anchor}]},
        }),
    )
    .unwrap();
    let tail = invoke(
        &backend,
        "turn.append_settled",
        "preserved-tail",
        json!({
            "user_id":11,"conversation_id":conversation,"command_id":"tail","turn_id":"tail",
            "actor":"assistant","kind":"reply","projection":{"content":"Keep this note"},
        }),
    )
    .unwrap();
    let read = |id: &str| {
        backend
            .query(
                |session| {
                    (registry()["turn.get"].handler)(
                        session,
                        json!({
                            "user_id":11,"conversation_id":conversation,"turn_id":id,
                        })
                        .as_object()
                        .unwrap(),
                    )
                },
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
    };
    let before = read(turn.as_str().unwrap());
    let mut payload = json!({
        "user_id":11,"conversation_id":conversation,"turn_id":turn,"command_id":"browser-continue",
        "expected_conversation_revision":tail["conversationRevision"],
        "expected_projection_revision":before["projectionRevision"],"operation":operation,
        "dispatch_mode":"conversation_executor","dispatch_principal":principal,"config":config,
        "resume_anchor":anchor,
    });
    if late {
        payload["config"]["_humanGuidanceAnswer"] = json!({"response":" Keep my exact response "});
    }
    let resume = |id| invoke(&backend, "turn.attempt.create", id, payload.clone());
    assert_eq!(resume("missing-checkpoint").unwrap_err().code, "database_conflict");
    let archive = format!("ckpt-{}", attempt.as_str().unwrap());
    invoke(
        &backend,
        "compaction_archive.create",
        "archive",
        json!({
            "user_id":11,"conversation_id":conversation,"archive_id":archive,"archive_scope":"",
            "messages":[],"summary":"","trigger":"checkpoint","task_id":task,
        }),
    )
    .unwrap();
    assert_eq!(resume("pending-checkpoint").unwrap_err().code, "database_conflict");
    let mut resume_witness = json!({"version":1,"turnId":turn,"toolRoundCount":if late {0} else {1}});
    if late {
        resume_witness["pendingHumanGuidance"] = json!(witness);
    }
    invoke(
        &backend,
        "compaction_archive.update_summary",
        "archive-complete",
        json!({
            "user_id":11,"archive_id":archive,"archive_scope":"","summary":"","tokens_after":0,"msgs_after":1,
            "receipt":{"status":"completed","implementation":"suspended_working_context","trigger":"checkpoint",
                "attemptId":attempt,"turnId":turn,"resumeWitness":resume_witness},
            "post_messages":[{"role":"user","content":"Keep the original question"}],
        }),
    )
    .unwrap();
    let mut foreign = payload.clone();
    foreign["dispatch_principal"]["tenant_id"] = json!("8");
    foreign["config"]["_conversationExecutionIdentity"]["principal"] = foreign["dispatch_principal"].clone();
    assert_eq!(
        invoke(&backend, "turn.attempt.create", "foreign-source", foreign).unwrap_err().code,
        "database_conflict"
    );
    let fixture = |sql: &str| {
        backend
            .command(
                "test.fixture",
                "",
                None,
                &|session| {
                    session.execute(sql, &[])?;
                    Ok(Value::Null)
                },
                Instant::now() + Duration::from_secs(10),
                false,
                None,
            )
            .unwrap()
    };
    fixture("CREATE TRIGGER reject_continue_enqueue BEFORE INSERT ON storage_worker_jobs BEGIN SELECT RAISE(ABORT, 'forced queue failure'); END");
    assert!(resume("failed-enqueue").is_err());
    assert_eq!(read(turn.as_str().unwrap()), before);
    assert_eq!(read("tail"), tail["turn"]);
    fixture("DROP TRIGGER reject_continue_enqueue");
    let accepted = resume("accepted").unwrap();
    assert_eq!(accepted["attempt"]["operation"], operation);
    assert_eq!(accepted["deletedTurnIds"], json!([]));
    if rewind {
        assert_eq!(accepted["attempt"]["resumeAnchor"]["keptToolRounds"], 1);
        assert_eq!(accepted["turn"]["projection"]["content"], "");
        assert_eq!(accepted["turn"]["projection"]["rolledBack"][0]["content"], draft);
        assert_eq!(accepted["turn"]["projection"]["usage"]["inputTokens"], 90);
        assert_eq!(accepted["turn"]["projection"]["toolRounds"][0]["toolCallId"], "retained");
    }
    if late {
        let round = &accepted["turn"]["projection"]["toolRounds"][0];
        assert_eq!(round["toolCallId"], witness.tool_call_id);
        assert_eq!(round["guidanceAnswerAttemptId"], accepted["attempt"]["attemptId"]);
        assert_eq!(round["guidanceResponse"], " Keep my exact response ");
        assert_eq!(accepted["turn"]["projection"]["usage"]["inputTokens"], 90);
        let mut changed = payload.clone();
        changed["config"]["_humanGuidanceAnswer"]["response"] = json!("different");
        assert_eq!(
            invoke(&backend, "turn.attempt.create", "changed-guidance", changed).unwrap_err().code,
            "database_conflict"
        );
    }
    assert_eq!(resume("replay").unwrap()["attempt"], accepted["attempt"]);
    let execution = backend
        .query(
            |session| {
                (registry()["turn.attempt.get"].handler)(
                    session,
                    json!({
                        "user_id":11,"attempt_id":accepted["attempt"]["attemptId"],"include_execution_config":true,
                    })
                    .as_object()
                    .unwrap(),
                )
            },
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(execution["config"]["_resumeSource"]["attemptId"], *attempt);
    assert_eq!(execution["config"]["_checkpointArchiveId"], archive);
    assert_eq!(read("tail"), tail["turn"]);
    backend.close();
}

#[test]
fn scoped_sql_live_guidance_checks_the_attempt_and_projection_before_accepting() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
    let conversation = "scoped-live-guidance";
    let created = invoke(
        &backend,
        "turn.create_pair",
        "guidance-birth",
        json!({
            "conversation_id":conversation,"user_id":11,"command_id":"guidance-birth",
            "input_projection":{"content":"Ask one question"},"conversation_defaults":{"allowCreate":true},
        }),
    )
    .unwrap();
    let turn = &created["turn"]["turnId"];
    let attempt = &created["attempt"]["attemptId"];
    let task = "guidance-sql-task";
    invoke(
        &backend,
        "turn.attempt.bind",
        "guidance-bind",
        json!({
            "user_id":11,"attempt_id":attempt,"task_id":task,
        }),
    )
    .unwrap();
    let projection = json!({"content":"","toolRounds":[{
        "toolCallId":"question-1","toolName":"ask_human","status":"awaiting_human",
        "guidanceId":"fixture-guidance","guidanceQuestion":"Which target?","guidanceType":"free_text",
    }]});
    let publish = |id| {
        invoke(
            &backend,
            "turn.event.record",
            id,
            json!({
                "user_id":11,"attempt_id":attempt,"task_id":task,"status":"running",
                "event_type":"tool_result","projection":projection,
            }),
        )
    };
    publish("guidance-question").unwrap();
    let read = || {
        backend
            .query(
                |session| {
                    (registry()["turn.get"].handler)(
                        session,
                        json!({
                            "user_id":11,"conversation_id":conversation,"turn_id":turn,
                        })
                        .as_object()
                        .unwrap(),
                    )
                },
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
    };
    let before = read();
    let revision = before["projectionRevision"].as_u64().unwrap();
    let request = |attempt: Value, revision: u64, text: &str| {
        json!({
            "user_id":11,"conversation_id":conversation,"turn_id":turn,"expected_projection_revision":revision,
            "human_guidance_answer":{"guidanceId":"fixture-guidance","response":text,
                "commandId":"answer-live","expectedAttemptId":attempt,"expectedProjectionRevision":revision},
        })
    };
    let submit = |id, payload| invoke(&backend, "turn.projection.update", id, payload);
    assert_eq!(
        submit("foreign-attempt", request(json!("different"), revision, "first")).unwrap_err().code,
        "turn_projection_stale"
    );
    assert_eq!(
        submit("stale-revision", request(attempt.clone(), revision - 1, "first")).unwrap_err().code,
        "turn_projection_stale"
    );
    assert_eq!(read(), before);
    let accepted = submit("accepted", request(attempt.clone(), revision, " Keep the exact answer ")).unwrap();
    assert_eq!(accepted["turn"]["currentAttemptId"], *attempt);
    assert_eq!(accepted["turn"]["projection"]["toolRounds"][0]["guidanceAnswerAttemptId"], *attempt);
    assert_eq!(
        submit("retry", request(attempt.clone(), revision, " Keep the exact answer ")).unwrap()["idempotentReplay"],
        true
    );
    assert_eq!(
        submit("changed-answer", request(attempt.clone(), revision, "different")).unwrap_err().code,
        "database_conflict"
    );
    publish("delayed-worker-projection").unwrap();
    assert_eq!(read()["projection"]["toolRounds"][0]["guidanceAnswerAttemptId"], *attempt);
    assert_eq!(read()["projection"]["toolRounds"][0]["guidanceResponse"], " Keep the exact answer ");
    backend.close();
}

#[test]
fn external_runtime_turn_admits_authorized_regenerate_and_native_switch() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(dir.path().to_path_buf())).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let conversation = "ext-regen-sql";
    let principal = json!({
        "kind": "user",
        "subject_id": "personal-admin",
        "owner_user_id": 11,
        "tenant_id": null,
        "scopes": ["admin", "chat"],
    });
    let ext_identity = json!({
        "version": 1,
        "attended": true,
        "principal": principal.clone(),
        "capabilities": ["external_runtime.local_cli.opencode"],
        "capabilityBinding": Value::Null,
    });
    let native_identity = json!({
        "version": 1,
        "attended": true,
        "principal": principal.clone(),
    });
    invoke(
        &backend,
        "conversation.create",
        "create-ext-sql",
        json!({"conv_id": conversation, "user_id": 11, "settings": {"model": "opencode-go/muse-ember-1.1"}}),
    )
    .unwrap();
    let created = invoke(
        &backend,
        "turn.create_pair",
        "pair-ext-sql",
        json!({
            "conversation_id": conversation,
            "user_id": 11,
            "command_id": "pair-ext-sql",
            "input_actor": "human",
            "input_projection": {"content": "Fix the bug"},
            "dispatch_mode": "conversation_executor",
            "dispatch_worker": true,
            "dispatch_principal": principal.clone(),
            "config": {
                "model": "opencode-go/muse-ember-1.1",
                "_dispatchRequestStartedAtMs": now,
                "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                "_conversationExecutionIdentity": ext_identity.clone(),
            },
        }),
    )
    .unwrap();
    let turn_id = created["turn"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = created["attempt"]["taskId"].as_str().unwrap().to_owned();
    let job = invoke(
        &backend,
        "worker_job.claim_next",
        "claim-ext-sql-1",
        json!({
            "worker_id": "ext-worker-1",
            "task_kinds": ["conversation-attempt"],
            "now_ms": now,
            "lease_ms": 60_000,
        }),
    )
    .unwrap();
    let claim = json!({"worker_id": "ext-worker-1", "fencing_token": job["fencingToken"]});
    invoke(
        &backend,
        "turn.attempt.start",
        "start-ext-sql-1",
        json!({"user_id": 11, "attempt_id": attempt_id, "task_id": task_id, "worker_claim": claim}),
    )
    .unwrap();
    invoke(
        &backend,
        "turn.event.record",
        "retire-ext-sql",
        json!({
            "user_id": 11,
            "attempt_id": attempt_id,
            "task_id": task_id,
            "worker_claim": claim,
            "terminal": true,
            "status": "interrupted",
            "settlement": {
                "outcome": "interrupted",
                "cause": "deferred_terminal_recovery",
                "resumeOptions": [{"operation": "regenerate", "anchor": {"type": "turn_start"}}],
            },
            "event_type": "terminal_settlement",
            "projection": {"content": "", "thinking": "", "toolRounds": []},
        }),
    )
    .unwrap();
    let conv_rev = backend
        .query(
            |session| {
                (registry()["turn.sync.snapshot"].handler)(
                    session,
                    json!({"user_id": 11, "conversation_id": conversation}).as_object().unwrap(),
                )
            },
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap()["conversationRevision"]
        .as_u64()
        .unwrap();
    let rev = backend
        .query(
            |session| {
                (registry()["turn.get"].handler)(
                    session,
                    json!({"user_id": 11, "conversation_id": conversation, "turn_id": turn_id}).as_object().unwrap(),
                )
            },
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap()["projectionRevision"]
        .as_u64()
        .unwrap();

    // Forged externalRuntime regenerate without fresh capability is refused.
    assert_eq!(
        invoke(
            &backend,
            "turn.attempt.create",
            "regen-forged-sql",
            json!({
                "conversation_id": conversation,
                "turn_id": turn_id,
                "user_id": 11,
                "command_id": "regen-forged-sql",
                "expected_conversation_revision": conv_rev,
                "expected_projection_revision": rev,
                "operation": "regenerate",
                "target_actor": "assistant",
                "target_kind": "reply",
                "dispatch_mode": "conversation_executor",
                "dispatch_principal": principal.clone(),
                "config": {
                    "model": "opencode-go/muse-ember-1.1",
                    "_dispatchRequestStartedAtMs": now,
                    "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                    "_conversationExecutionIdentity": native_identity.clone(),
                },
            }),
        )
        .unwrap_err()
        .code,
        "database_conflict"
    );

    // Non-regenerate externalRuntime attempt is still refused.
    assert_eq!(
        invoke(
            &backend,
            "turn.attempt.create",
            "continue-ext-sql-rejected",
            json!({
                "conversation_id": conversation,
                "turn_id": turn_id,
                "user_id": 11,
                "command_id": "continue-ext-sql-rejected",
                "expected_conversation_revision": conv_rev,
                "expected_projection_revision": rev,
                "operation": "continue",
                "resume_anchor": {},
                "dispatch_mode": "conversation_executor",
                "dispatch_principal": principal.clone(),
                "config": {
                    "model": "opencode-go/muse-ember-1.1",
                    "_dispatchRequestStartedAtMs": now,
                    "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                    "_conversationExecutionIdentity": ext_identity.clone(),
                },
            }),
        )
        .unwrap_err()
        .code,
        "database_conflict"
    );

    // Authorized externalRuntime regenerate succeeds and stamps capabilityBinding.
    let regen_ext = invoke(
        &backend,
        "turn.attempt.create",
        "regen-ext-sql",
        json!({
            "conversation_id": conversation,
            "turn_id": turn_id,
            "user_id": 11,
            "command_id": "regen-ext-sql",
            "expected_conversation_revision": conv_rev,
            "expected_projection_revision": rev,
            "operation": "regenerate",
            "target_actor": "assistant",
            "target_kind": "reply",
            "dispatch_mode": "conversation_executor",
            "dispatch_principal": principal.clone(),
            "config": {
                "model": "opencode-go/muse-ember-1.1",
                "_dispatchRequestStartedAtMs": now,
                "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                "_conversationExecutionIdentity": ext_identity,
            },
        }),
    )
    .unwrap();
    let ext_attempt = regen_ext["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let stored = backend
        .query(
            |session| {
                (registry()["turn.attempt.get"].handler)(
                    session,
                    json!({"user_id": 11, "attempt_id": ext_attempt, "include_execution_config": true})
                        .as_object()
                        .unwrap(),
                )
            },
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(
        stored["config"]["_conversationExecutionIdentity"]["capabilityBinding"],
        json!({"conversationId": conversation, "turnId": turn_id, "attemptId": ext_attempt})
    );

    // Settle second attempt and regenerate onto a native model.
    let task2 = regen_ext["attempt"]["taskId"].as_str().unwrap().to_owned();
    let job2 = invoke(
        &backend,
        "worker_job.claim_next",
        "claim-ext-sql-2",
        json!({
            "worker_id": "ext-worker-2",
            "task_kinds": ["conversation-attempt"],
            "now_ms": now + 10,
            "lease_ms": 60_000,
        }),
    )
    .unwrap();
    let claim2 = json!({"worker_id": "ext-worker-2", "fencing_token": job2["fencingToken"]});
    invoke(
        &backend,
        "turn.attempt.start",
        "start-ext-sql-2",
        json!({"user_id": 11, "attempt_id": ext_attempt, "task_id": task2, "worker_claim": claim2}),
    )
    .unwrap();
    invoke(
        &backend,
        "turn.event.record",
        "fail-ext-sql-2",
        json!({
            "user_id": 11,
            "attempt_id": ext_attempt,
            "task_id": task2,
            "worker_claim": claim2,
            "terminal": true,
            "status": "failed",
            "settlement": {
                "outcome": "failed",
                "cause": "provider_error",
                "resumeOptions": [{"operation": "regenerate", "anchor": {"type": "turn_start"}}],
            },
            "event_type": "terminal_settlement",
            "projection": {"content": "", "thinking": "", "toolRounds": []},
        }),
    )
    .unwrap();
    let conv_rev2 = backend
        .query(
            |session| {
                (registry()["turn.sync.snapshot"].handler)(
                    session,
                    json!({"user_id": 11, "conversation_id": conversation}).as_object().unwrap(),
                )
            },
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap()["conversationRevision"]
        .as_u64()
        .unwrap();
    let rev2 = backend
        .query(
            |session| {
                (registry()["turn.get"].handler)(
                    session,
                    json!({"user_id": 11, "conversation_id": conversation, "turn_id": turn_id}).as_object().unwrap(),
                )
            },
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap()["projectionRevision"]
        .as_u64()
        .unwrap();
    let regen_native = invoke(
        &backend,
        "turn.attempt.create",
        "regen-native-sql",
        json!({
            "conversation_id": conversation,
            "turn_id": turn_id,
            "user_id": 11,
            "command_id": "regen-native-sql",
            "expected_conversation_revision": conv_rev2,
            "expected_projection_revision": rev2,
            "operation": "regenerate",
            "target_actor": "assistant",
            "target_kind": "reply",
            "dispatch_mode": "conversation_executor",
            "dispatch_principal": principal,
            "config": {
                "model": "gemini-3.5-flash",
                "_dispatchRequestStartedAtMs": now + 20,
                "_conversationExecutionIdentity": native_identity,
            },
        }),
    )
    .unwrap();
    assert_eq!(regen_native["attempt"]["operation"], "regenerate");
    backend.close();
}

#[test]
fn attended_sql_resume_admits_uncapped_interrupted_usage_incomplete_but_blocks_bounded_and_failed() {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let principal = json!({
        "kind": "user",
        "subject_id": "account:browser",
        "owner_user_id": 11,
        "tenant_id": "7",
        "scopes": [],
    });

    let run_case = |conv: &str, status: &str, cause: &str, limits: Option<Value>, expect_admitted: bool| {
        let directory = tempfile::tempdir().unwrap();
        let backend = Backend::start(Config::for_data_dir(directory.path().to_path_buf())).unwrap();
        let mut config = json!({
            "model": "fixture",
            "_dispatchRequestStartedAtMs": now,
            "_conversationExecutionIdentity": {
                "version": 1,
                "attended": true,
                "principal": principal,
            },
        });
        if let Some(lim) = limits {
            config["executionLimits"] = lim;
        }
        let birth = format!("birth-{conv}");
        let source = invoke(
            &backend,
            "turn.create_pair",
            &birth,
            json!({
                "conversation_id": conv,
                "user_id": 11,
                "command_id": birth,
                "input_projection": {"content": "Long multi-round task"},
                "conversation_defaults": {"allowCreate": true},
                "dispatch_mode": "conversation_executor",
                "dispatch_worker": true,
                "dispatch_principal": principal,
                "config": config,
            }),
        )
        .unwrap();
        let attempt = source["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let turn = source["turn"]["turnId"].as_str().unwrap().to_owned();
        let task = source["attempt"]["taskId"].as_str().unwrap().to_owned();
        let job = invoke(
            &backend,
            "worker_job.claim_next",
            &format!("claim-{conv}"),
            json!({
                "worker_id": "worker-1",
                "task_kinds": ["conversation-attempt"],
                "now_ms": now,
                "lease_ms": 60000,
            }),
        )
        .unwrap();
        let claim = json!({"worker_id": "worker-1", "fencing_token": job["fencingToken"]});
        invoke(
            &backend,
            "turn.attempt.start",
            &format!("start-{conv}"),
            json!({"user_id": 11, "attempt_id": attempt, "task_id": task, "worker_claim": claim}),
        )
        .unwrap();
        let archive = format!("ckpt-{attempt}");
        invoke(
            &backend,
            "compaction_archive.create",
            &format!("arch-create-{conv}"),
            json!({
                "user_id": 11,
                "conversation_id": conv,
                "archive_id": archive,
                "archive_scope": "",
                "messages": [],
                "summary": "",
                "trigger": "checkpoint",
                "task_id": task,
            }),
        )
        .unwrap();
        invoke(
            &backend,
            "compaction_archive.update_summary",
            &format!("arch-done-{conv}"),
            json!({
                "user_id": 11,
                "archive_id": archive,
                "archive_scope": "",
                "summary": "",
                "tokens_after": 0,
                "msgs_after": 3,
                "receipt": {
                    "status": "completed",
                    "implementation": "suspended_working_context",
                    "trigger": "checkpoint",
                    "attemptId": attempt,
                    "turnId": turn,
                    "resumeWitness": {"version": 1, "turnId": turn, "toolRoundCount": 1},
                },
                "post_messages": [{"role": "user", "content": "Long multi-round task"}],
            }),
        )
        .unwrap();
        invoke(
            &backend,
            "turn.event.record",
            &format!("settle-{conv}"),
            json!({
                "user_id": 11,
                "attempt_id": attempt,
                "task_id": task,
                "worker_claim": claim,
                "event_type": "terminal_settlement",
                "terminal": true,
                "status": status,
                "projection": {
                    "content": "",
                    "thinking": "18 tokens of thinking",
                    "usageComplete": false,
                    "toolRounds": [{
                        "toolCallId": "c1",
                        "toolName": "read_file",
                        "toolContent": "ok",
                        "status": "done",
                    }],
                },
                "settlement": {
                    "outcome": status,
                    "cause": cause,
                    "resumeOptions": [
                        {"operation": "continue", "anchor": {"type": "replay_only", "contentChars": 0}},
                        {"operation": "regenerate", "anchor": {"type": "turn_start"}},
                    ],
                },
            }),
        )
        .unwrap();
        invoke(
            &backend,
            "worker_job.complete",
            &format!("complete-{conv}"),
            json!({
                "task_id": task,
                "worker_id": "worker-1",
                "fencing_token": job["fencingToken"],
                "terminal_status": "cancelled",
                "now_ms": now + 10,
            }),
        )
        .unwrap();
        let snap = backend
            .query(
                |session| {
                    (registry()["turn.sync.snapshot"].handler)(
                        session,
                        json!({"user_id": 11, "conversation_id": conv}).as_object().unwrap(),
                    )
                },
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap();
        let rev = backend
            .query(
                |session| {
                    (registry()["turn.get"].handler)(
                        session,
                        json!({"user_id": 11, "conversation_id": conv, "turn_id": turn}).as_object().unwrap(),
                    )
                },
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()["projectionRevision"]
            .as_u64()
            .unwrap();
        let resume_cmd = format!("continue-{conv}");
        let res = invoke(
            &backend,
            "turn.attempt.create",
            &resume_cmd,
            json!({
                "user_id": 11,
                "conversation_id": conv,
                "turn_id": turn,
                "command_id": resume_cmd,
                "expected_conversation_revision": snap["conversationRevision"],
                "expected_projection_revision": rev,
                "operation": "continue",
                "dispatch_mode": "conversation_executor",
                "dispatch_principal": principal,
                "config": config,
                "resume_anchor": {"type": "replay_only", "contentChars": 0},
            }),
        );
        if expect_admitted {
            let ok = res.unwrap_or_else(|e| panic!("{conv} should admit continue: {e:?}"));
            assert_eq!(ok["attempt"]["operation"], "continue");
        } else {
            let err = res.expect_err(&format!("{conv} must refuse continue"));
            assert_eq!(err.code, "database_conflict");
        }
        backend.close();
    };

    run_case("uncapped-interrupted", "interrupted", "server_restart", None, true);
    run_case(
        "bounded-interrupted",
        "interrupted",
        "server_restart",
        Some(json!({"max_tokens": 1000, "max_tool_calls": null, "deadline": null})),
        false,
    );
    run_case("failed-usage-incomplete", "failed", "model_error", None, false);
}
