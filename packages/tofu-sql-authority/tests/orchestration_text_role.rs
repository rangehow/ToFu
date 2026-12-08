use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::orchestration_role_chain as chain;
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
            spec.requires_receipt(body.as_object().unwrap()),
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
    assert_eq!(
        query(&backend, "event.list", json!({"task_id":task,"user_id":11,"after_sequence":0,"limit":5})),
        json!([])
    );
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
    let replay = query(&backend, "event.list", json!({"task_id":task,"user_id":11,"after_sequence":0,"limit":5}));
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
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let claim = |backend: &Backend, worker| {
        command(backend, "worker_job.claim_next", worker, &json!({
        "user_id":11,"worker_id":worker,"task_kinds":["orchestration-text-role"],"now_ms":now(),"lease_ms":60_000,
    })).unwrap()
    };
    let claimed = claim(&backend, "old-role-worker");
    assert_eq!(claimed["taskId"], task);
    let stale = json!({"worker_id":"old-role-worker","fencing_token":claimed["fencingToken"]});
    let entry = |backend: &Backend, receipt, proof: &Value| {
        command(
            backend,
            "orchestration.run.update_status",
            receipt,
            &json!({
                "run_id":run_id,"user_id":11,"status":"running",
                "native_text_role_entry":{"task_id":task,"worker_claim":proof,"events":[
                    {"type":"flow_start","name":"Summary"},
                    {"type":"step_start","node_id":"summarize"},
                ]},
            }),
        )
    };
    assert_eq!(entry(&backend, "enter-accepted-role", &stale).unwrap()["entered"], true);
    assert_eq!(entry(&backend, "enter-accepted-role", &stale).unwrap()["entered"], true);
    backend.close();

    let backend = Backend::start(config()).unwrap();
    let replacement = claim(&backend, "replacement-role-worker");
    assert_eq!(replacement["taskId"], task);
    let active = json!({"worker_id":"replacement-role-worker","fencing_token":replacement["fencingToken"]});
    assert!(entry(&backend, "old-lease-after-reopen", &stale).is_err());
    assert_eq!(entry(&backend, "replacement-role-entry", &active).unwrap()["entered"], false);
    let record = query(&backend, "record.get", json!({"namespace":"task_results","key":task,"user_id":11}));
    let mut terminal = record["value"].clone();
    terminal["status"] = json!("error");
    terminal["content"] = json!("");
    terminal["error"] = json!("Worker stopped after entry");
    terminal["completed_at"] = json!(now());
    let checkpoint = |backend: &Backend, receipt, proof: &Value| {
        command(
            backend,
            "task_results.checkpoint",
            receipt,
            &json!({
                "key":task,"user_id":11,"guard_contract":"tofu.task-results.checkpoint.guard/v1",
                "expected_version":1,"worker_claim":proof,"_nativeRoleCheckpoint":true,"value":terminal,
                "headless_event":{"taskId":task,"seq":2,"type":"error","content":""},
            }),
        )
    };
    assert!(checkpoint(&backend, "retired-role-checkpoint", &stale).is_err());
    let saved = checkpoint(&backend, "saved-role-terminal", &active).unwrap();
    assert_eq!(saved["version"], 2);
    assert_eq!(checkpoint(&backend, "saved-role-terminal", &active).unwrap(), saved);
    let finish = |backend: &Backend, receipt, proof: &Value, version| {
        command(
            backend,
            "orchestration.run.update_status",
            receipt,
            &json!({
                "run_id":run_id,"user_id":11,"status":"error","final":"",
                "native_text_role_finish":{
                    "task_id":task,"worker_claim":proof,"checkpoint_version":version,"events":[
                        {"type":"step_complete","node_id":"summarize","output":""},
                        {"type":"flow_complete","lifecycle_status":"error","ok":false},
                    ],
                },
            }),
        )
    };
    assert!(finish(&backend, "old-role-finish", &stale, 2).is_err());
    assert!(finish(&backend, "unsaved-role-checkpoint", &active, 1).is_err());
    backend.command(
        "test.fail_role_finish", "", None,
        &|session| {
            session.execute(
                "CREATE TRIGGER fail_role_flow_complete BEFORE INSERT ON orchestration_run_events WHEN NEW.type='flow_complete' BEGIN SELECT RAISE(ABORT, 'injected role flow completion failure'); END",
                &[],
            )?;
            Ok(Value::Null)
        }, deadline(), false, None,
    ).unwrap();
    assert!(finish(&backend, "finish-accepted-role", &active, 2).is_err());
    assert_eq!(counts(&backend), json!([1, 4, 1, 1]));
    let run = query(&backend, "orchestration.run.get", json!({"run_id":run_id,"user_id":11}));
    assert_eq!(run["status"], "running");
    backend
        .command(
            "test.allow_role_finish",
            "",
            None,
            &|session| {
                session.execute("DROP TRIGGER fail_role_flow_complete", &[])?;
                Ok(Value::Null)
            },
            deadline(),
            false,
            None,
        )
        .unwrap();
    let finished = finish(&backend, "finish-accepted-role", &active, 2).unwrap();
    assert_eq!(finished["settled"], true);
    assert_eq!(finish(&backend, "finish-accepted-role", &active, 2).unwrap(), finished);
    assert_eq!(counts(&backend), json!([1, 6, 1, 1]));
    let run = query(&backend, "orchestration.run.get", json!({"run_id":run_id,"user_id":11}));
    assert_eq!(run["status"], "error");
    assert_eq!(run["error"], "Worker stopped after entry");
    backend.close();
}

#[test]
fn role_chain_handoff_rolls_back_after_successor_birth_and_replays_once() {
    assert_role_chain_handoff_rolls_back_after_successor_birth(false, false);
}

#[test]
fn first_edge_handoff_rolls_back_if_the_branch_pick_cannot_commit() {
    assert_role_chain_handoff_rolls_back_after_successor_birth(true, false);
}

#[test]
fn first_edge_checklist_handoff_rolls_back_the_selected_tool_role() {
    assert_role_chain_handoff_rolls_back_after_successor_birth(true, true);
}

fn assert_role_chain_handoff_rolls_back_after_successor_birth(branch: bool, checklist: bool) {
    let directory = tempfile::tempdir().unwrap();
    let config = || Config::for_data_dir(directory.path().to_path_buf());
    let deadline = || Instant::now() + Duration::from_secs(10);
    let previous = Backend::start(config()).unwrap();
    previous
        .command(
            "test.previous_schema",
            "",
            None,
            &|session| {
                session.execute("ALTER TABLE orchestration_runs DROP COLUMN resident_role_cursor", &[])?;
                session.execute("UPDATE storage_meta SET meta_value='71' WHERE meta_key='schema_version'", &[])?;
                session
                    .execute("INSERT INTO orchestration_runs(id,user_id,status) VALUES ('old-run',11,'done')", &[])?;
                Ok(Value::Null)
            },
            deadline(),
            false,
            None,
        )
        .unwrap();
    previous.close();
    let backend = Backend::start(config()).unwrap();
    let issue = |name: &str, receipt: &str, value: Value| {
        let spec = &registry()[name];
        let scope = value.as_object().unwrap();
        backend.command(
            name,
            &hex::encode(Sha256::digest(value.to_string())),
            Some(receipt),
            &|session| (spec.handler)(session, scope),
            deadline(),
            spec.requires_receipt(scope),
            spec.transaction_timeout_s,
        )
    };
    let view = |name: &str, value: Value| {
        backend.query(|session| (registry()[name].handler)(session, value.as_object().unwrap()), deadline()).unwrap()
    };
    assert_eq!(view("orchestration.run.get", json!({"user_id":11,"run_id":"old-run"}))["status"], "done");
    let alter = |sql: &str| {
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
            .unwrap()
    };
    let run_id = "sql-chain";
    let first = chain::task_id(run_id, 0);
    let next = chain::task_id(run_id, 1);
    let messages = json!([{"role":"system","content":"Role policy"},{"role":"user","content":"Owner draft"}]);
    let mut admission = json!({
        "run_id":run_id,"user_id":11,"input":"Owner draft",
        "native_text_role":{
            "version":2,"node_id":"draft","model":"gpt-4.1","messages":messages,
            "definition":{"name":"Draft and polish","nodes":[
                {"id":"start","type":"control","kind":"start"},
                {"id":"draft","type":"role","role":"general","params":{"tools":[],"model_override":"gpt-4.1"}},
                {"id":"polish","type":"role","role":"general","params":{"tools":[],"model_override":"gpt-4.1"}},
                {"id":"stop","type":"control","kind":"stop"}
            ],"edges":[{"from":"start","to":"draft"},{"from":"draft","to":"polish"},{"from":"polish","to":"stop"}]},
            "events":[{"type":"execution_journal_start"},{"type":"execution_journal_ready"}],
        },
    });
    if branch {
        let prepared = &mut admission["native_text_role"];
        prepared["version"] = json!(if checklist { 5 } else { 3 });
        if checklist {
            prepared["definition"]["nodes"][2]["params"]["tools"] = json!(["todo_write"]);
        }
        let nodes = prepared["definition"]["nodes"].as_array_mut().unwrap();
        nodes.push(json!({"id":"choose","type":"control","kind":"branch"}));
        nodes
            .push(json!({"id":"skip","type":"role","role":"general","params":{"tools":[],"model_override":"gpt-4.1"}}));
        prepared["definition"]["edges"] = json!([
            {"from":"start","to":"draft"},{"from":"draft","to":"choose"},
            {"from":"choose","to":"polish"},{"from":"choose","to":"skip"},
            {"from":"polish","to":"stop"},{"from":"skip","to":"stop"},
        ]);
    }
    issue("orchestration.run.create", "chain-admit", admission).unwrap();
    let kind = if checklist {
        chain::FIRST_EDGE_CHECKLIST_JOB_KIND
    } else if branch {
        chain::FIRST_EDGE_JOB_KIND
    } else {
        chain::JOB_KIND
    };
    let claim_job = issue(
        "worker_job.claim_next",
        "chain-claim",
        json!({
            "user_id":11,"worker_id":"chain-worker","task_kinds":[kind],
            "now_ms":SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64,"lease_ms":60_000,
        }),
    )
    .unwrap();
    let proof = json!({"worker_id":"chain-worker","fencing_token":claim_job["fencingToken"]});
    issue(
        "orchestration.run.update_status",
        "chain-entry",
        json!({
            "run_id":run_id,"user_id":11,"status":"running",
            "native_text_role_entry":{"task_id":first,"worker_claim":proof,
                "events":[{"type":"flow_start"},{"type":"step_start","node_id":"draft"}]},
        }),
    )
    .unwrap();
    let mut terminal =
        view("record.get", json!({"namespace":"task_results","key":first,"user_id":11}))["value"].clone();
    terminal["status"] = json!("done");
    terminal["content"] = json!("Committed draft");
    terminal["completed_at"] = json!(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64);
    let saved = issue(
        "task_results.checkpoint",
        "chain-checkpoint",
        json!({
            "key":first,"user_id":11,"guard_contract":"tofu.task-results.checkpoint.guard/v1",
            "expected_version":1,"worker_claim":proof,"_nativeRoleCheckpoint":true,"value":terminal,
            "headless_event":{"taskId":first,"seq":2,"type":"done","content":"Committed draft"},
        }),
    )
    .unwrap();
    let handoff = json!({
        "run_id":run_id,"user_id":11,"status":"done","final":"Committed draft",
        "native_text_role_finish":{"task_id":first,"worker_claim":proof,"checkpoint_version":saved["version"],
            "events":[{"type":"step_complete","node_id":"draft","output":"Committed draft","status":"completed"}],
            "next":{"node_id":"polish","model":"gpt-4.1","messages":[
                {"role":"system","content":"Role policy"},{"role":"user","content":"Committed draft"},
            ]}},
    });
    let event_type = if branch { "branch_pick" } else { "step_complete" };
    alter(&format!("CREATE TRIGGER fail_role_handoff BEFORE INSERT ON orchestration_run_events WHEN NEW.type='{event_type}' BEGIN SELECT RAISE(ABORT,'injected chain handoff failure'); END"));
    assert!(issue("orchestration.run.update_status", "chain-handoff", handoff.clone()).is_err());
    assert!(view("worker_job.get", json!({"user_id":11,"task_id":next})).is_null());
    assert!(view("record.get", json!({"namespace":"task_results","key":next,"user_id":11})).is_null());
    assert_eq!(view("event.list", json!({"task_id":next,"user_id":11,"after_sequence":0,"limit":5})), json!([]));
    assert_eq!(view("worker_job.get", json!({"user_id":11,"task_id":first}))["status"], "running");
    let page = || view("orchestration.event.page", json!({"user_id":11,"run_id":run_id,"cursor":0}));
    assert!(page()["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|event| event["type"] != "step_complete" && event["type"] != "branch_pick"));
    alter("DROP TRIGGER fail_role_handoff");
    let receipt = issue("orchestration.run.update_status", "chain-handoff", handoff.clone()).unwrap();
    assert_eq!(receipt["nextTask"]["taskId"], next);
    assert_eq!(issue("orchestration.run.update_status", "chain-handoff", handoff).unwrap(), receipt);
    assert_eq!(view("worker_job.get", json!({"user_id":11,"task_id":first}))["status"], "succeeded");
    assert_eq!(view("worker_job.get", json!({"user_id":11,"task_id":next}))["status"], "queued");
    assert_eq!(view("worker_job.get", json!({"user_id":11,"task_id":next}))["taskKind"], kind);
    assert_eq!(view("orchestration.run.get", json!({"user_id":11,"run_id":run_id}))["status"], "running");
    let page = page();
    let events = page["events"].as_array().unwrap();
    assert_eq!(events.iter().filter(|event| event["type"] == "step_complete").count(), 1);
    if branch {
        assert_eq!(events.last().unwrap()["type"], "branch_pick");
        assert_eq!(events.last().unwrap()["chosen"], "polish");
    }
    backend.close();
}
