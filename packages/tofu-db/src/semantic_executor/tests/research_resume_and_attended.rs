//! Domain semantic-executor tests: research resume and attended.

use super::*;

#[test]
fn scheduled_agent_manual_delivery_commits_the_turn_and_receipt_together() {
    let dir = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(dir.path()).unwrap();
    let now = "2026-12-04T09:00:00";
    let mut authority_ms = 1000;
    let mut call = |op: &str, owner: u64, payload: Value, command: Option<&str>| {
        authority_ms += 1;
        execute(
            &mut database,
            &request(op, owner, payload, command),
            authority_ms,
        )
    };
    call(
        "conversation.create",
        11,
        json!({"conv_id":"target", "user_id":11}),
        Some("create-target"),
    )
    .unwrap();
    let metadata = call(
        "conversation.get",
        11,
        json!({"conv_id":"target", "user_id":11, "derive_messages":false}),
        None,
    )
    .unwrap();
    let revision = metadata["metadata"]["rev"]
        .as_u64()
        .expect("current conversation revision");
    call(
        "scheduler.task.create",
        11,
        json!({
            "user_id":11,"task_id":"watcher","name":"Watch points","schedule":"* * * * *",
            "command":"Summarize points","task_type":"agent","target_conv_id":"target",
            "tools_config":{},"created_at":now,"updated_at":now,
        }),
        Some("create-watcher"),
    )
    .unwrap();
    let read = json!({"user_id":11, "task_id":"watcher"});
    let old = call("scheduler.task.get", 11, read.clone(), None).unwrap();
    let delivery = |owner, tools: Value, plan: bool| {
        json!({
            "task_id":"watcher","user_id":owner,"manual_delivery":{
                "target":"target","tools_config":tools,"config":{"model":"gpt-4.1","planMode":plan},
                "command_id":"manual:watcher","now":now,"expected_revision":revision,
            }
        })
    };
    let mut fire = |owner, payload, id| call("scheduler.task.update", owner, payload, Some(id));
    assert_eq!(
        fire(12, delivery(12, json!({}), false), "foreign").unwrap()["outcome"],
        "missing"
    );
    assert_eq!(
        fire(11, delivery(11, json!({"search":false}), false), "changed").unwrap()["outcome"],
        "changed"
    );
    assert_eq!(
        fire(11, delivery(11, json!({}), true), "plan").unwrap()["outcome"],
        "busy"
    );
    let accepted = fire(11, delivery(11, json!({}), false), "accepted").unwrap();
    assert_eq!(accepted["outcome"], "started", "{accepted}");
    assert_eq!(
        fire(11, delivery(11, json!({}), false), "accepted").unwrap(),
        accepted
    );
    assert_eq!(
        fire(11, delivery(11, json!({}), false), "running").unwrap()["outcome"],
        "busy"
    );

    let task_id = accepted["execution_task_id"].as_str().unwrap();
    let job = call(
        "worker_job.get",
        11,
        json!({"task_id":task_id,"user_id":11}),
        None,
    )
    .unwrap();
    assert_eq!(job["status"], "queued");
    let row = call("scheduler.task.get", 11, read.clone(), None).unwrap();
    assert_eq!(
        row["execution_count"].as_i64().unwrap(),
        old["execution_count"].as_i64().unwrap() + 1
    );
    assert_eq!(row["last_execution_task_id"], task_id);
    assert_eq!(row["last_execution_status"], "running");
    let claim = call(
        "worker_job.claim_next",
        11,
        json!({
            "worker_id":"scheduler-test/worker","task_kinds":["conversation-attempt"],
            "now_ms":2000,"lease_ms":60000,
        }),
        Some("claim-scheduled-delivery"),
    )
    .unwrap();
    assert_eq!(claim["taskId"], task_id);
    let settlement = call("worker_job.complete", 11, json!({
        "task_id":task_id,"worker_id":"scheduler-test/worker","fencing_token":claim["fencingToken"],
        "terminal_status":"succeeded","now_ms":2001,
    }), Some("complete-scheduled-delivery")).unwrap();
    assert_eq!(settlement["ok"], true, "{settlement}");
    assert_eq!(
        call("scheduler.task.get", 11, read, None).unwrap()["last_execution_status"],
        "ok"
    );
}

#[test]
fn channel_approval_commits_queue_position_and_active_index_together() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
    let thread = "u11/thread/github:org/repo#1";
    let item = "u11/outbox/ob123";
    let old = "u11/outbox-active/github:org/repo#1/00000000000000000000-ob123";
    let new = "u11/outbox-active/github:org/repo#1/00000000000000000004-ob123";
    for (id, key, value) in [
        (
            "thread",
            thread,
            json!({"key":"github:org/repo#1","outboxSeq":3}),
        ),
        (
            "item",
            item,
            json!({"id":"ob123","thread":"github:org/repo#1","state":"draft","queueSeq":0}),
        ),
        ("old", old, json!({"itemId":"ob123"})),
        ("new", new, json!({"itemId":"ob123"})),
    ] {
        execute(
            &mut db,
            &request(
                "record.put",
                11,
                json!({
                    "namespace":"channels.v1","key":key,"expected_version":0,"value":value,
                }),
                Some(id),
            ),
            1_000,
        )
        .unwrap();
    }
    let decision = json!({
        "namespace":"channels.v1","user_id":11,"channels_approval":{
            "item_id":"ob123","item_version":1,"previous_queue_seq":0,"thread_version":1,
            "item":{"id":"ob123","thread":"github:org/repo#1","state":"queued","queueSeq":4},
            "thread":{"key":"github:org/repo#1","outboxSeq":4},
        }
    });
    let get = |db: &mut AuthorityDatabase, key| {
        execute(
            db,
            &request(
                "record.get",
                11,
                json!({"namespace":"channels.v1","key":key}),
                None,
            ),
            1_010,
        )
        .unwrap()
    };
    assert!(execute(
        &mut db,
        &request("record.put", 12, decision.clone(), Some("foreign")),
        1_003
    )
    .is_err());
    assert!(execute(
        &mut db,
        &request("record.put", 11, decision.clone(), Some("conflict")),
        1_004
    )
    .is_err());
    assert_eq!(get(&mut db, thread)["value"]["outboxSeq"], 3);
    assert_eq!(get(&mut db, item)["value"]["state"], "draft");
    assert_eq!(get(&mut db, old)["value"]["itemId"], "ob123");

    execute(
        &mut db,
        &request(
            "record.delete",
            11,
            json!({"namespace":"channels.v1","key":new}),
            Some("remove-conflict"),
        ),
        1_005,
    )
    .unwrap();
    let approve = request("record.put", 11, decision, Some("approve"));
    let receipt = execute(&mut db, &approve, 1_006).unwrap();
    assert_eq!(receipt["key"], item);
    assert_eq!(receipt["version"], 2);
    assert_eq!(execute(&mut db, &approve, 1_007).unwrap(), receipt);
    assert_eq!(get(&mut db, thread)["value"]["outboxSeq"], 4);
    assert_eq!(get(&mut db, item)["value"]["state"], "queued");
    assert_eq!(get(&mut db, new)["value"]["itemId"], "ob123");
    assert!(get(&mut db, old).is_null());
}

#[test]
fn research_published_resume_cas_updates_run_and_index_together() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut call = |operation: &str, owner: u64, payload: Value, id: Option<&str>| {
        execute(&mut database, &request(operation, owner, payload, id), 1000)
    };
    let run = json!({"namespace":"research.runs.v1","key":"11:research_task"});
    let index = json!({"namespace":"research.run_index.v1","key":"11:9999999999989:research_task"});
    let mut initial = run.clone();
    initial["value"] = json!({"task_id":"research_task","status":"aborted","created_at":10});
    call("record.put", 11, initial, Some("setup-research-run")).unwrap();
    let recovery = json!({
        "namespace":"research.runs.v1", "key":"11:research_task", "user_id":11,
        "expected_version":"research-published-resume/v1",
        "research_resume_record_version":1, "research_resume_index_version":0,
        "value":{"schema_version":1,"task_id":"research_task","created_at":10,"updated_at":12,
            "status":"degraded","direction":"Test","lang":"en","published_resume_v1":true,
            "checkpoint":{"private":true},"result":{"degraded":true}},
    });
    let mut stale = recovery.clone();
    stale["research_resume_index_version"] = json!(4);
    assert!(call("record.put", 11, stale, Some("research-stale-index")).is_err());
    assert_eq!(
        call("record.get", 11, run.clone(), None).unwrap()["value"]["status"],
        "aborted"
    );
    assert_eq!(
        call("record.get", 11, index.clone(), None).unwrap(),
        Value::Null
    );
    let budget_key = format!("11:{:x}", Sha256::digest(b"research_task"));
    let budget = json!({"namespace":"research.model_budget_bindings.v1","key":budget_key});
    let mut binding = budget.clone();
    binding["value"] = json!({"schema_version":1});
    call("record.put", 11, binding, Some("reserve-research-budget")).unwrap();
    assert!(call(
        "record.put",
        11,
        recovery.clone(),
        Some("budgeted-recovery")
    )
    .is_err());
    assert_eq!(
        call("record.get", 11, run.clone(), None).unwrap()["version"],
        1
    );
    assert_eq!(
        call("record.get", 11, index.clone(), None).unwrap(),
        Value::Null
    );
    call(
        "record.delete",
        11,
        budget,
        Some("clear-research-test-binding"),
    )
    .unwrap();
    let result = call("record.put", 11, recovery.clone(), Some("research-resume")).unwrap();
    assert_eq!(result[0]["version"], 2);
    assert_eq!(result[1]["version"], 1);
    assert_eq!(
        call("record.put", 11, recovery, Some("research-resume")).unwrap(),
        result
    );
    assert_eq!(
        call("record.get", 11, run, None).unwrap()["value"]["status"],
        "degraded"
    );
    let summary = call("record.get", 11, index, None).unwrap();
    assert_eq!(summary["value"]["status"], "degraded");
    assert!(summary["value"].get("checkpoint").is_none());
}

#[test]
fn research_publication_pair_handles_conflicts_without_partial_artifacts() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut call = |operation, owner, payload, command_id| {
        execute(
            &mut database,
            &request(operation, owner, payload, command_id),
            1000,
        )
    };
    let row = |hash, lang, kind, report| {
        json!({"paper_hash":hash,"lang_key":lang,"report":report,"created_at":10,
            "meta":{"kind":kind,"direction":"Test","accepted":[],"rejected":[]}})
    };
    let mut existing = row("collision", "ideate:en", "ideate", "current");
    existing["user_id"] = json!(11);
    call(
        "research.artifact.upsert",
        11,
        existing,
        Some("existing-ideas"),
    )
    .unwrap();
    let pair = |hash| {
        json!({"user_id":11,"publication_pair":[
            row(hash,"survey:en","survey","survey"),
            row(hash,"ideate:en","ideate","ideas")
        ]})
    };
    let lookup = |owner, hash| json!({"user_id":owner,"paper_hash":hash,"lang":"en"});
    assert!(call(
        "research.artifact.upsert",
        11,
        pair("collision"),
        Some("collision")
    )
    .is_err());
    let original = call("research.artifacts.get", 11, lookup(11, "collision"), None).unwrap();
    assert_eq!(original.as_array().unwrap().len(), 1);
    assert_eq!(original[0]["report"], "current");
    assert!(call("research.artifact.upsert", 12, pair("new"), Some("foreign")).is_err());
    let saved = json!([{"saved":true},{"saved":true}]);
    assert_eq!(
        call("research.artifact.upsert", 11, pair("new"), Some("publish")).unwrap(),
        saved
    );
    assert_eq!(
        call("research.artifact.upsert", 11, pair("new"), Some("retry")).unwrap(),
        saved
    );
    assert_eq!(
        call("research.artifacts.get", 11, lookup(11, "new"), None)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        call("research.artifacts.get", 12, lookup(12, "new"), None).unwrap(),
        json!([])
    );
    let run = json!({"namespace":"research.runs.v1","key":"11:research_stage"});
    let mut initial = run.clone();
    initial["value"] = json!({"status":"aborted","task_id":"research_stage"});
    call("record.put", 11, initial, Some("stage-run")).unwrap();
    let settlement = |hash| {
        json!({
            "user_id":11, "namespace":"research.runs.v1","key":"11:research_stage",
            "expected_version":"research-published-resume/v2",
            "research_resume_record_version":1,"research_resume_index_version":0,
            "publication_pair":pair(hash)["publication_pair"],
            "value":{"status":"done","task_id":"research_stage","created_at":10,
                     "direction":"Test","lang":"en","published_resume_v1":true}
        })
    };
    assert!(call(
        "record.put",
        11,
        settlement("collision"),
        Some("partial-run")
    )
    .is_err());
    assert_eq!(
        call("record.get", 11, run.clone(), None).unwrap()["value"]["status"],
        "aborted"
    );
    let index =
        json!({"namespace":"research.run_index.v1","key":"11:9999999999989:research_stage"});
    assert!(call("record.get", 11, index.clone(), None)
        .unwrap()
        .is_null());

    let payload = settlement("stage");
    let receipt = call("record.put", 11, payload.clone(), Some("complete-stage")).unwrap();
    assert_eq!(receipt[0]["version"], 2);
    assert_eq!(receipt[1]["version"], 1);
    assert_eq!(receipt[2]["saved"], true);
    assert_eq!(receipt[3]["saved"], true);
    assert_eq!(
        call("record.put", 11, payload, Some("complete-stage")).unwrap(),
        receipt
    );
    assert_eq!(
        call("record.get", 11, run, None).unwrap()["value"]["status"],
        "done"
    );
    assert_eq!(
        call("record.get", 11, index, None).unwrap()["value"]["status"],
        "done"
    );
    assert_eq!(
        call("research.artifacts.get", 11, lookup(11, "stage"), None)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[cfg(all(target_os = "linux", feature = "native-runtime-checkpoints"))]
#[test]
fn research_manuscript_requires_executor_exit_and_commits_workspace_with_terminal() {
    verify_research_action_settlement(false);
}

#[cfg(all(target_os = "linux", feature = "native-runtime-checkpoints"))]
#[test]
fn research_analysis_requires_prior_owned_evidence_and_commits_workspace_with_terminal() {
    verify_research_action_settlement(true);
}

#[cfg(all(target_os = "linux", feature = "native-runtime-checkpoints"))]
fn verify_research_action_settlement(analysis: bool) {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let kernel = tofu_runtime::checkpoint_writer::capture().unwrap();
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let legacy = json!({
        "host":host.trim_end(), "boot":kernel["boot_id"], "pid":kernel["pid"],
        "pid_namespace":kernel["pid_namespace"].as_u64().unwrap().to_string(),
        "started":kernel["start_ticks"].as_u64().unwrap().to_string(),
    });
    let mut old = legacy.clone();
    old["started"] = json!((kernel["start_ticks"].as_u64().unwrap() + 1).to_string());
    let mut call = |name: &str, payload: Value, id: Option<&str>| {
        execute(&mut database, &request(name, 11, payload, id), 1_000)
    };
    let paper = "0123456789abcdef0123456789abcdef";
    let run = json!({"id":"run-owned","task_id":"experiment","execution_status":"completed",
        "artifact_refs":["owned.csv"],"tool_receipts":[{"status":"done","artifact_ref":"owned.csv","result_digest":"b".repeat(64)}]});
    let (action, kind, revision, workspace) = if analysis {
        let initial = json!({"revision":1,"stage":"experiment","runs":[run]});
        call(
            "research.workspace.put",
            json!({"user_id":11,"paper_hash":paper,"lang":"en",
            "expected_revision":0,"updated_at":1,"workspace":initial}),
            Some("analysis-initial"),
        )
        .unwrap();
        let key = format!(
            "11:{:x}:",
            <Sha256 as sha2::Digest>::digest(json!({"task_id":"experiment"}).to_string())
        );
        call("record.put", json!({"namespace":"research.action_terminal.v1","key":key,"value":{
            "user_id":11,"task_id":"experiment","schema_version":1,"action":"experiment","status":"done",
            "direction_hash":paper,"lang":"en","replay_allowed":false,"result":{"action":"experiment","workspace":initial},
        }}), Some("prior-experiment-terminal")).unwrap();
        (
            "analyze",
            "analysis",
            1,
            json!({"revision":2,"stage":"evidence","runs":[run],
            "claims":[{"evidence_refs":["owned.csv"]}]}),
        )
    } else {
        (
            "manuscript",
            "manuscript",
            0,
            json!({"revision":1,"stage":"writing","manuscript":{"title":"Recovered"}}),
        )
    };
    let request_digest = "c".repeat(64);
    for (task, actor, succeeds) in [("live", legacy, false), ("expired", old, true)] {
        let hash = serde_json::to_vec(&json!({"task_id":task})).unwrap();
        let prefix = format!("11:{:x}:", <Sha256 as sha2::Digest>::digest(hash));
        let binding = json!({"user_id":11,"task_id":task,"direction_hash":paper,"lang":"en","revision":revision});
        let usage = json!({"calls":1});
        for (namespace, key, value) in [
            (
                "research.execution_owners.v1",
                prefix.clone(),
                json!({"schema_version":1,"binding":binding,"process":actor,"replay_allowed":false}),
            ),
            (
                "research.model_call_usage.v1",
                format!("{prefix}1"),
                json!({
                    "schema_version":1,"binding":binding,"usage_snapshot":usage,"response_digest":"a".repeat(64),
                    "usage_mapping_received":true,"ordinal":1,"admission_id":"call",
                }),
            ),
        ] {
            let id = format!("{task}:{namespace}");
            call(
                "record.put",
                json!({"namespace":namespace,"key":key,"value":value}),
                Some(&id),
            )
            .unwrap();
        }
        if analysis {
            for (namespace, key, value) in [
                (
                    "research.model_call_intents.v1",
                    format!("{prefix}1"),
                    json!({
                        "schema_version":1,"binding":binding,"ordinal":1,"round_index":0,"admission_id":"call","request_digest":request_digest
                    }),
                ),
                (
                    "research.model_responses.v1",
                    format!("{prefix}1"),
                    json!({
                        "schema_version":1,"binding":binding,"ordinal":1,"admission_id":"call","response_digest":"a".repeat(64)
                    }),
                ),
                (
                    "research.request_contexts.v1",
                    format!("{prefix}{request_digest}"),
                    json!({
                        "schema_version":1,"binding":binding,"request_digest":request_digest,
                        "action_definition":{"action":"analyze","confirm_external_writes":false,"expected_revision":revision,"lang":"en"}
                    }),
                ),
            ] {
                call(
                    "record.put",
                    json!({"namespace":namespace,"key":key,"value":value}),
                    Some(&format!("{task}:{namespace}")),
                )
                .unwrap();
            }
        }
        let terminal = json!({
            "schema_version":1, "user_id":11, "task_id":task,"action":action,"status":"done",
            "direction_hash":paper,"lang":"en","expected_revision":revision,"committed_workspace_revision":revision+1,
            "replay_allowed":false,"result":{"action":action,"workspace":workspace,"tool_receipts":[],"usage_snapshot":usage},
            "usage_snapshot":usage,
        });
        let mut command = json!({
            "user_id":11,"paper_hash":paper,"lang":"en","expected_revision":format!("research-{kind}-resume/v1"),
            "updated_at":1,"workspace":workspace,
        });
        let field = format!("{kind}_settlement");
        command[format!("{kind}_expected_revision")] = json!(revision);
        command[&field] = json!({"terminal":terminal,"response_digest":"a".repeat(64)});
        if analysis {
            command[&field]["evidence"] = json!({"request_digest":request_digest,"experiment_task":"experiment","run_id":"run-owned"});
            let mut wrong = command.clone();
            wrong[&field]["evidence"]["run_id"] = json!("unowned");
            assert!(call(
                "research.workspace.put",
                wrong,
                Some(&format!("{task}:wrong"))
            )
            .is_err());
        }
        let result = call("research.workspace.put", command, Some(task));
        assert_eq!(result.is_ok(), succeeds);
        let record = call(
            "record.get",
            json!({"namespace":"research.action_terminal.v1","key":prefix}),
            None,
        )
        .unwrap();
        let saved = call(
            "research.workspace.get",
            json!({"user_id":11,"paper_hash":paper,"lang":"en"}),
            None,
        )
        .unwrap();
        if succeeds {
            assert_eq!(record["value"]["result"]["workspace"], workspace);
            assert_eq!(saved["workspace"], workspace);
            assert_eq!(saved["revision"], revision + 1);
        } else {
            assert!(record.is_null());
            if analysis {
                assert_eq!(saved["revision"], revision);
            } else {
                assert!(saved.is_null());
            }
        }
    }
}

#[test]
fn turn_create_pair_refusals_name_the_fence() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let base = json!({
        "conversation_id": "fence-conversation",
        "user_id": 11,
        "command_id": "fence-command",
        "input_projection": {"content": "hello"},
        "config": {"model": "test"},
        "conversation_defaults": {"allowCreate": true, "title": "Fence"},
        "now": 1_000
    });
    let mut missing = base.clone();
    missing.as_object_mut().unwrap().remove("command_id");
    let error = execute(
        &mut database,
        &request("turn.create_pair", 11, missing, Some("fence-missing")),
        1_000,
    )
    .unwrap_err();
    assert_eq!(
        error,
        SemanticExecutionError::InvalidPayloadFence(
            "turn.create_pair: command_id is required".to_owned()
        )
    );
    assert_eq!(error.code(), "database_protocol_error");

    let mut bad_dispatch = base;
    bad_dispatch["dispatch_worker"] = json!("yes");
    let error = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            bad_dispatch,
            Some("fence-bad-dispatch"),
        ),
        1_001,
    )
    .unwrap_err();
    assert_eq!(
        error,
        SemanticExecutionError::InvalidPayloadFence(
            "turn.create_pair: dispatch_worker must be a boolean".to_owned()
        )
    );
}

/// Regression: a `turn.create_pair` that asks for a dispatched Worker but
/// omits `dispatch_mode` must still start a runnable attempt.
///
/// `enqueue_live_turn` — the single helper every Coordinator tool
/// (`delegate_project_work`, `control_conversation`, wake/mailbox notices)
/// uses to start a Turn — sent exactly this payload shape until the
/// 2026-12-10 producer pairing fix. The old fence answered it with
/// `database_protocol_error` (`turn.create_pair: dispatch_worker requires
/// conversation_executor dispatch without a queue binding`), which is
/// non-retryable: every delegated Worker birth failed, the tool rolled the
/// assignment back (`assignment_not_found` on the next
/// `dispatch_project_assignment`), and no caller had a recovery path.
/// An unstated mode is not a contradiction — `dispatch_worker` means
/// "run this Turn's attempt", which only the conversation executor may do.
#[test]
fn turn_create_pair_dispatches_when_the_producer_omitted_the_dispatch_mode() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut call = |operation, payload, command| {
        execute(
            &mut database,
            &request(operation, 11, payload, command),
            2_000,
        )
    };
    let conversation = "worker-delegated";
    // The pre-fix `enqueue_live_turn` payload, verbatim: `dispatch_worker`
    // with no `dispatch_mode` at all.
    let pair = call(
        "turn.create_pair",
        json!({
            "conversation_id":conversation,"user_id":11,"command_id":"delegate-worker-turn",
            "lane_id":"main","output_actor":"assistant","kind":"reply",
            "input_actor":"virtual_user","input_kind":"input",
            "dispatch_worker":true,"require_new_conversation":true,
            "require_lane_idle":false,"reject_if_human_queued":false,
            "input_projection":{"content":"Implement the delegated fix"},
            "conversation_defaults":{"allowCreate":true,"title":"Delegated Worker"},
            "config":{"model":"worker-model"},
        }),
        Some("delegate-worker-turn"),
    )
    .unwrap();
    let task = pair["attempt"]["taskId"].clone();
    assert_eq!(pair["attempt"]["conversationId"], json!(conversation));
    assert!(
        pair["attempt"]["attemptId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "the dispatched pair must carry an attempt: {pair}"
    );
    // The whole point of the birth: the Worker job is claimable, i.e. a
    // runnable attempt exists rather than a refused command.
    let job = call(
        "worker_job.claim_next",
        json!({
            "user_id":11,"worker_id":"delegated-worker",
            "task_kinds":["conversation-attempt"],"now_ms":5_000,"lease_ms":60_000,
        }),
        Some("delegated-worker-claim"),
    )
    .unwrap();
    assert_eq!(
        job["taskId"], task,
        "claimed job must be the delegated attempt"
    );

    // The durability guard the fence really protects stays intact: a Turn
    // that is delivered into a lane queue must not dispatch immediately.
    call(
        "conversation.create",
        json!({"conv_id":"worker-busy","user_id":11,"settings":{"model":"worker-model"}}),
        Some("create-busy"),
    )
    .unwrap();
    let queued = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"worker-busy","user_id":11,"command_id":"queued-worker-turn",
                "input_projection":{"content":"Queued delivery"},
                "dispatch_worker":true,
                "queue_binding":{"queueId":"busy-worker-queue","kind":"real","priority":1},
                "conversation_defaults":{"allowCreate":true},
                "config":{"model":"worker-model"},
            }),
            Some("queued-worker-turn"),
        ),
        2_100,
    )
    .unwrap_err();
    assert_eq!(queued.code(), "database_protocol_error");
    assert_eq!(
            queued,
            SemanticExecutionError::InvalidPayloadFence(
                "turn.create_pair: dispatch_worker requires conversation_executor dispatch without a queue binding; the queued Turn dispatches when its queue row drains".to_owned()
            )
        );

    // A *stated* foreign mode is still refused, so the tolerance above can
    // never silently run a Turn under somebody else's dispatch contract.
    let foreign = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"worker-busy","user_id":11,"command_id":"foreign-mode-turn",
                "input_projection":{"content":"Foreign mode"},
                "dispatch_worker":true,
                "dispatch_mode":"managed_planner_typo",
                "conversation_defaults":{"allowCreate":true},
                "config":{"model":"worker-model"},
            }),
            Some("foreign-mode-turn"),
        ),
        2_200,
    )
    .unwrap_err();
    assert_eq!(
        foreign,
        SemanticExecutionError::InvalidPayloadFence(
            "turn.create_pair: unsupported dispatch_mode \"managed_planner_typo\"".to_owned()
        )
    );
}

#[test]
fn turn_attempt_create_admits_regenerate_across_external_runtime_and_binds_capability() {
    let dir = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(dir.path()).unwrap();
    let principal = json!({
        "kind": "user",
        "subject_id": "personal-admin",
        "owner_user_id": 7,
        "tenant_id": "7",
        "scopes": ["admin", "chat"],
    });
    let ext_identity = |cap: &str| {
        json!({
            "version": 1,
            "attended": true,
            "principal": principal.clone(),
            "capabilities": [cap],
            "capabilityBinding": Value::Null,
        })
    };
    let native_identity = json!({
        "version": 1,
        "attended": true,
        "principal": principal.clone(),
    });

    execute(
        &mut database,
        &request(
            "conversation.create",
            7,
            json!({
                "conv_id": "conv-ext-regen",
                "user_id": 7,
                "settings": {
                    "model": "opencode-go/muse-ember-1.1",
                    "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                }
            }),
            Some("create-conv-ext-regen"),
        ),
        1_000,
    )
    .unwrap();

    let created = execute(
            &mut database,
            &request(
                "turn.create_pair",
                7,
                json!({
                    "conversation_id": "conv-ext-regen",
                    "user_id": 7,
                    "command_id": "submit-ext-1",
                    "input_actor": "human",
                    "input_projection": {"content": "Fix the bug"},
                    "dispatch_mode": "conversation_executor",
                    "dispatch_worker": true,
                    "dispatch_principal": principal.clone(),
                    "config": {
                        "model": "opencode-go/muse-ember-1.1",
                        "_dispatchRequestStartedAtMs": 1_010,
                        "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                        "_conversationExecutionIdentity": ext_identity("external_runtime.local_cli.opencode"),
                    },
                }),
                Some("submit-ext-1"),
            ),
            1_010,
        )
        .unwrap();
    let turn_id = created["turn"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = created["attempt"]["taskId"].as_str().unwrap().to_owned();

    // Settle the initial external-runtime attempt as interrupted.
    let claim = execute(
        &mut database,
        &request(
            "worker_job.claim_next",
            7,
            json!({
                "user_id": 7,
                "worker_id": "w-ext",
                "task_kinds": ["conversation-attempt"],
                "now_ms": 1_020,
                "lease_ms": 30_000,
            }),
            Some("claim-w-ext-1"),
        ),
        1_020,
    )
    .unwrap();
    let fence = json!({
        "worker_id": "w-ext",
        "fencing_token": claim["fencingToken"],
    });
    execute(
        &mut database,
        &request(
            "turn.attempt.start",
            7,
            json!({
                "user_id": 7,
                "attempt_id": attempt_id,
                "task_id": task_id,
                "worker_claim": fence,
            }),
            Some("start-ext-1"),
        ),
        1_025,
    )
    .unwrap();
    execute(
            &mut database,
            &request(
                "turn.event.record",
                7,
                json!({
                    "attempt_id": attempt_id,
                    "user_id": 7,
                    "task_id": task_id,
                    "worker_claim": fence,
                    "terminal": true,
                    "status": "interrupted",
                    "settlement": {
                        "outcome": "interrupted",
                        "cause": "deferred_terminal_recovery",
                        "evidence": "system_recovery",
                        "resumeOptions": [{"operation": "regenerate", "anchor": {"type": "turn_start"}}],
                    },
                    "error": Value::Null,
                    "event_type": "terminal_settlement",
                    "event_payload": {"updateKind": "aborted"},
                    "now": 1_030,
                    "projection_patch": {
                        "version": 1,
                        "baseRevision": 1,
                        "targetRevision": 2,
                        "operations": [{"op": "set", "path": [], "value": {"content": "", "thinking": "", "toolRounds": []}}],
                    },
                    "task_event": {
                        "task_id": task_id,
                        "sequence": 1,
                        "event": {"type": "aborted", "reason": "deferred_terminal_recovery", "taskId": task_id, "attemptId": attempt_id, "seq": 1},
                        "user_id": 7,
                    },
                }),
                Some("retire-ext-1"),
            ),
            1_030,
        )
        .unwrap();
    let conv_rev_1 = execute(
        &mut database,
        &request(
            "turn.sync.snapshot",
            7,
            json!({"conversation_id": "conv-ext-regen", "user_id": 7}),
            None,
        ),
        1_035,
    )
    .unwrap()["conversationRevision"]
        .as_u64()
        .unwrap();
    let turn_rev_1 = execute(
        &mut database,
        &request(
            "turn.get",
            7,
            json!({"conversation_id": "conv-ext-regen", "turn_id": turn_id, "user_id": 7}),
            None,
        ),
        1_036,
    )
    .unwrap()["projectionRevision"]
        .as_u64()
        .unwrap();

    // 1. Forged externalRuntime regenerate without fresh capability is refused.
    let forged = execute(
        &mut database,
        &request(
            "turn.attempt.create",
            7,
            json!({
                "conversation_id": "conv-ext-regen",
                "turn_id": turn_id,
                "user_id": 7,
                "command_id": "regen-forged",
                "expected_conversation_revision": conv_rev_1,
                "expected_projection_revision": turn_rev_1,
                "operation": "regenerate",
                "target_actor": "assistant",
                "target_kind": "reply",
                "dispatch_mode": "conversation_executor",
                "dispatch_principal": principal.clone(),
                "config": {
                    "model": "opencode-go/muse-ember-1.1",
                    "_dispatchRequestStartedAtMs": 1_040,
                    "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                    "_conversationExecutionIdentity": native_identity.clone(),
                },
            }),
            Some("regen-forged"),
        ),
        1_040,
    )
    .unwrap_err();
    assert_eq!(forged.code(), "database_conflict");

    // 1b. Non-regenerate externalRuntime attempt is still refused.
    let bad_continue = execute(
            &mut database,
            &request(
                "turn.attempt.create",
                7,
                json!({
                    "conversation_id": "conv-ext-regen",
                    "turn_id": turn_id,
                    "user_id": 7,
                    "command_id": "continue-ext-rejected",
                    "expected_conversation_revision": conv_rev_1,
                    "expected_projection_revision": turn_rev_1,
                    "operation": "continue",
                    "resume_anchor": {},
                    "dispatch_mode": "conversation_executor",
                    "dispatch_principal": principal.clone(),
                    "config": {
                        "model": "opencode-go/muse-ember-1.1",
                        "_dispatchRequestStartedAtMs": 1_045,
                        "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                        "_conversationExecutionIdentity": ext_identity("external_runtime.local_cli.opencode"),
                    },
                }),
                Some("continue-ext-rejected"),
            ),
            1_045,
        )
        .unwrap_err();
    assert_eq!(bad_continue.code(), "database_conflict");

    // 2. Authorized personal-admin externalRuntime regenerate succeeds AND
    //    atomically stamps `capabilityBinding` for the new Attempt.
    let regen_ext = execute(
            &mut database,
            &request(
                "turn.attempt.create",
                7,
                json!({
                    "conversation_id": "conv-ext-regen",
                    "turn_id": turn_id,
                    "user_id": 7,
                    "command_id": "regen-ext-ok",
                    "expected_conversation_revision": conv_rev_1,
                    "expected_projection_revision": turn_rev_1,
                    "operation": "regenerate",
                    "target_actor": "assistant",
                    "target_kind": "reply",
                    "dispatch_mode": "conversation_executor",
                    "dispatch_principal": principal.clone(),
                    "config": {
                        "model": "opencode-go/muse-ember-1.1",
                        "_dispatchRequestStartedAtMs": 1_050,
                        "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                        "_conversationExecutionIdentity": ext_identity("external_runtime.local_cli.opencode"),
                    },
                }),
                Some("regen-ext-ok"),
            ),
            1_050,
        )
        .unwrap();
    let ext_attempt_id = regen_ext["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let stored_ext = execute(
        &mut database,
        &request(
            "turn.attempt.get",
            7,
            json!({"attempt_id": ext_attempt_id, "user_id": 7, "include_execution_config": true}),
            None,
        ),
        1_055,
    )
    .unwrap();
    assert_eq!(
        stored_ext["config"]["_conversationExecutionIdentity"]["capabilityBinding"],
        json!({
            "conversationId": "conv-ext-regen",
            "turnId": turn_id,
            "attemptId": ext_attempt_id,
        })
    );

    // Fail the second external attempt so we can also test switching to a native model.
    let claim2 = execute(
        &mut database,
        &request(
            "worker_job.claim_next",
            7,
            json!({
                "user_id": 7,
                "worker_id": "w-ext-2",
                "task_kinds": ["conversation-attempt"],
                "now_ms": 1_060,
                "lease_ms": 30_000,
            }),
            Some("claim-w-ext-2"),
        ),
        1_060,
    )
    .unwrap();
    let task2 = regen_ext["attempt"]["taskId"].as_str().unwrap().to_owned();
    let fence2 = json!({
        "worker_id": "w-ext-2",
        "fencing_token": claim2["fencingToken"],
    });
    execute(
        &mut database,
        &request(
            "turn.attempt.start",
            7,
            json!({
                "user_id": 7,
                "attempt_id": ext_attempt_id,
                "task_id": task2,
                "worker_claim": fence2,
            }),
            Some("start-ext-2"),
        ),
        1_065,
    )
    .unwrap();
    let turn_rev_before_fail = execute(
        &mut database,
        &request(
            "turn.get",
            7,
            json!({"conversation_id": "conv-ext-regen", "turn_id": turn_id, "user_id": 7}),
            None,
        ),
        1_066,
    )
    .unwrap()["projectionRevision"]
        .as_u64()
        .unwrap();
    execute(
            &mut database,
            &request(
                "turn.event.record",
                7,
                json!({
                    "attempt_id": ext_attempt_id,
                    "user_id": 7,
                    "task_id": task2,
                    "worker_claim": fence2,
                    "terminal": true,
                    "status": "failed",
                    "settlement": {
                        "outcome": "failed",
                        "cause": "provider_error",
                        "resumeOptions": [{"operation": "regenerate", "anchor": {"type": "turn_start"}}],
                    },
                    "error": {"code": "external_runtime_turn_failed"},
                    "event_type": "terminal_settlement",
                    "event_payload": {"updateKind": "done"},
                    "now": 1_070,
                    "projection_patch": {
                        "version": 1,
                        "baseRevision": turn_rev_before_fail,
                        "targetRevision": turn_rev_before_fail + 1,
                        "operations": [{"op": "set", "path": [], "value": {"content": "", "thinking": "", "toolRounds": []}}],
                    },
                    "task_event": {
                        "task_id": task2,
                        "sequence": 1,
                        "event": {"type": "done", "finishReason": "error", "taskId": task2, "attemptId": ext_attempt_id, "seq": 1},
                        "user_id": 7,
                    },
                }),
                Some("fail-ext-2"),
            ),
            1_070,
        )
        .unwrap();
    let conv_rev_2 = execute(
        &mut database,
        &request(
            "turn.sync.snapshot",
            7,
            json!({"conversation_id": "conv-ext-regen", "user_id": 7}),
            None,
        ),
        1_075,
    )
    .unwrap()["conversationRevision"]
        .as_u64()
        .unwrap();
    let turn_rev_2 = execute(
        &mut database,
        &request(
            "turn.get",
            7,
            json!({"conversation_id": "conv-ext-regen", "turn_id": turn_id, "user_id": 7}),
            None,
        ),
        1_076,
    )
    .unwrap()["projectionRevision"]
        .as_u64()
        .unwrap();

    // 3. Switching from an external-runtime source attempt to a native model
    //    via `regenerate` succeeds cleanly.
    let regen_native = execute(
        &mut database,
        &request(
            "turn.attempt.create",
            7,
            json!({
                "conversation_id": "conv-ext-regen",
                "turn_id": turn_id,
                "user_id": 7,
                "command_id": "regen-native-ok",
                "expected_conversation_revision": conv_rev_2,
                "expected_projection_revision": turn_rev_2,
                "operation": "regenerate",
                "target_actor": "assistant",
                "target_kind": "reply",
                "dispatch_mode": "conversation_executor",
                "dispatch_principal": principal,
                "config": {
                    "model": "gemini-3.5-flash",
                    "_dispatchRequestStartedAtMs": 1_080,
                    "_conversationExecutionIdentity": native_identity,
                },
            }),
            Some("regen-native-ok"),
        ),
        1_080,
    )
    .unwrap();
    assert_eq!(regen_native["attempt"]["operation"], "regenerate");
    assert!(regen_native["attempt"]["taskId"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
}

#[test]
fn turn_create_pair_chains_parent_turn_id_to_lane_tail_when_omitted_and_preserves_explicit_parent_and_guards(
) {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();

    let round1 = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "conv-chain-lineage",
                "user_id": 11,
                "command_id": "cmd-r1",
                "input_projection": {"content": "first question"},
                "dispatch_mode": "conversation_executor",
                "conversation_defaults": {"allowCreate": true, "title": "Chain"},
                "now": 1_000,
            }),
            Some("rcpt-r1"),
        ),
        1_000,
    )
    .unwrap();
    let r1_input_id = round1["submittedTurn"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r1_output_id = round1["turn"]["turnId"].as_str().unwrap().to_owned();
    let r1_attempt_id = round1["attempt"]["attemptId"].as_str().unwrap().to_owned();
    assert_eq!(round1["submittedTurn"]["ordinal"], 0);
    assert_eq!(round1["submittedTurn"]["parentTurnId"], Value::Null);
    assert_eq!(round1["turn"]["ordinal"], 1);
    assert_eq!(round1["turn"]["parentTurnId"], json!(r1_input_id));

    execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": r1_attempt_id,
                "user_id": 11,
                "terminal": true,
                "status": "completed",
                "content": "first answer",
                "projection": {"content": "first answer"},
                "settlement": {"outcome": "completed", "cause": "ingested", "resumeOptions": []},
                "event_type": "done",
                "event_payload": {},
                "now": 1_100,
            }),
            Some("rcpt-r1-settle"),
        ),
        1_100,
    )
    .unwrap();

    // Guard fence must still reject omitted parent_turn_id when caller demands tail match.
    let guarded_missing = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "conv-chain-lineage",
                "user_id": 11,
                "command_id": "cmd-guard-miss",
                "input_projection": {"content": "guarded"},
                "dispatch_mode": "conversation_executor",
                "require_parent_is_lane_tail": true,
                "now": 1_150,
            }),
            Some("rcpt-guard-miss"),
        ),
        1_150,
    )
    .unwrap_err();
    assert_eq!(guarded_missing, SemanticExecutionError::TurnLaneAdvanced);

    // Ordinary Round 2 omits parent_turn_id and must automatically chain onto Round 1's output tail.
    let round2 = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "conv-chain-lineage",
                "user_id": 11,
                "command_id": "cmd-r2",
                "input_projection": {"content": "second question"},
                "dispatch_mode": "conversation_executor",
                "now": 1_200,
            }),
            Some("rcpt-r2"),
        ),
        1_200,
    )
    .unwrap();
    let r2_input_id = round2["submittedTurn"]["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    let r2_output_id = round2["turn"]["turnId"].as_str().unwrap().to_owned();
    assert_eq!(round2["submittedTurn"]["ordinal"], 2);
    assert_eq!(
        round2["submittedTurn"]["parentTurnId"],
        json!(r1_output_id),
        "omitted parent_turn_id on non-empty main lane must chain to previous lane tail"
    );
    assert_eq!(round2["turn"]["ordinal"], 3);
    assert_eq!(round2["turn"]["parentTurnId"], json!(r2_input_id));

    // Explicit parent_turn_id on a new branch lane must stay pinned to the caller's anchor,
    // while a subsequent turn on that branch lane omitting parent_turn_id chains to branch tail.
    let branch1 = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "conv-chain-lineage",
                "user_id": 11,
                "lane_id": "branch-1",
                "parent_turn_id": r1_output_id,
                "command_id": "cmd-b1",
                "input_projection": {"content": "branch q1"},
                "dispatch_mode": "conversation_executor",
                "now": 1_300,
            }),
            Some("rcpt-b1"),
        ),
        1_300,
    )
    .unwrap();
    let b1_output_id = branch1["turn"]["turnId"].as_str().unwrap().to_owned();
    let b1_attempt_id = branch1["attempt"]["attemptId"].as_str().unwrap().to_owned();
    assert_eq!(
        branch1["submittedTurn"]["parentTurnId"],
        json!(r1_output_id)
    );

    execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": b1_attempt_id,
                "user_id": 11,
                "terminal": true,
                "status": "completed",
                "content": "branch a1",
                "projection": {"content": "branch a1"},
                "settlement": {"outcome": "completed", "cause": "ingested", "resumeOptions": []},
                "event_type": "done",
                "event_payload": {},
                "now": 1_350,
            }),
            Some("rcpt-b1-settle"),
        ),
        1_350,
    )
    .unwrap();

    let branch2 = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "conv-chain-lineage",
                "user_id": 11,
                "lane_id": "branch-1",
                "command_id": "cmd-b2",
                "input_projection": {"content": "branch q2"},
                "dispatch_mode": "conversation_executor",
                "now": 1_400,
            }),
            Some("rcpt-b2"),
        ),
        1_400,
    )
    .unwrap();
    assert_eq!(
        branch2["submittedTurn"]["parentTurnId"],
        json!(b1_output_id)
    );

    // Verify turn.context.read reflects the unbroken main-lane chain through r2_output_id.
    let ctx = execute(
        &mut database,
        &request(
            "turn.context.read",
            11,
            json!({
                "conversation_id": "conv-chain-lineage",
                "user_id": 11,
                "turn_id": r2_output_id,
                "replay": false,
            }),
            None,
        ),
        1_450,
    )
    .unwrap();
    let turns = ctx["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 4);
    assert_eq!(turns[0]["parentTurnId"], Value::Null);
    assert_eq!(turns[1]["parentTurnId"], turns[0]["turnId"]);
    assert_eq!(turns[2]["parentTurnId"], turns[1]["turnId"]);
    assert_eq!(turns[3]["parentTurnId"], turns[2]["turnId"]);
}

#[test]
fn attended_tofudb_resume_admits_uncapped_interrupted_usage_incomplete_but_blocks_bounded_and_failed(
) {
    let principal = json!({
        "kind": "user",
        "subject_id": "account:browser",
        "owner_user_id": 11,
        "tenant_id": "7",
        "scopes": [],
    });

    let run_case = |conv: &str,
                    status: &str,
                    cause: &str,
                    limits: Option<Value>,
                    expect_admitted: bool| {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut config = json!({
            "model": "fixture",
            "_dispatchRequestStartedAtMs": 1_000,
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
        let source = execute(
            &mut database,
            &request(
                "turn.create_pair",
                11,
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
                    "now": 1_000,
                }),
                Some(&birth),
            ),
            1_000,
        )
        .unwrap();
        let attempt = source["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let turn = source["turn"]["turnId"].as_str().unwrap().to_owned();
        let task = source["attempt"]["taskId"].as_str().unwrap().to_owned();
        let claim_cmd = format!("claim-{conv}");
        let job = execute(
            &mut database,
            &request(
                "worker_job.claim_next",
                11,
                json!({
                    "worker_id": "worker-1",
                    "task_kinds": ["conversation-attempt"],
                    "now_ms": 1_010,
                    "lease_ms": 60_000,
                }),
                Some(&claim_cmd),
            ),
            1_010,
        )
        .unwrap();
        let claim = json!({"worker_id": "worker-1", "fencing_token": job["fencingToken"]});
        let start_cmd = format!("start-{conv}");
        execute(
            &mut database,
            &request(
                "turn.attempt.start",
                11,
                json!({
                    "user_id": 11,
                    "attempt_id": attempt,
                    "task_id": task,
                    "worker_claim": claim,
                    "now": 1_020,
                }),
                Some(&start_cmd),
            ),
            1_020,
        )
        .unwrap();
        let archive = format!("ckpt-{attempt}");
        let arch_create = format!("arch-create-{conv}");
        execute(
            &mut database,
            &request(
                "compaction_archive.create",
                11,
                json!({
                    "user_id": 11,
                    "conversation_id": conv,
                    "archive_id": archive,
                    "archive_scope": "",
                    "messages": [],
                    "summary": "",
                    "trigger": "checkpoint",
                    "task_id": task,
                    "now": 1_030,
                }),
                Some(&arch_create),
            ),
            1_030,
        )
        .unwrap();
        let arch_done = format!("arch-done-{conv}");
        execute(
            &mut database,
            &request(
                "compaction_archive.update_summary",
                11,
                json!({
                    "user_id": 11,
                    "conversation_id": conv,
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
                    "now": 1_040,
                }),
                Some(&arch_done),
            ),
            1_040,
        )
        .unwrap();
        let settle_cmd = format!("settle-{conv}");
        execute(
                &mut database,
                &request(
                    "turn.event.record",
                    11,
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
                        "now": 1_050,
                    }),
                    Some(&settle_cmd),
                ),
                1_050,
            )
            .unwrap();
        let complete_cmd = format!("complete-{conv}");
        execute(
            &mut database,
            &request(
                "worker_job.complete",
                11,
                json!({
                    "task_id": task,
                    "worker_id": "worker-1",
                    "fencing_token": job["fencingToken"],
                    "terminal_status": "cancelled",
                    "now_ms": 1_060,
                }),
                Some(&complete_cmd),
            ),
            1_060,
        )
        .unwrap();
        let snap = execute(
            &mut database,
            &request(
                "turn.sync.snapshot",
                11,
                json!({"user_id": 11, "conversation_id": conv}),
                None,
            ),
            1_070,
        )
        .unwrap();
        let head = execute(
            &mut database,
            &request(
                "turn.get",
                11,
                json!({"user_id": 11, "conversation_id": conv, "turn_id": turn}),
                None,
            ),
            1_070,
        )
        .unwrap();
        let resume_cmd = format!("continue-{conv}");
        let res = execute(
            &mut database,
            &request(
                "turn.attempt.create",
                11,
                json!({
                    "user_id": 11,
                    "conversation_id": conv,
                    "turn_id": turn,
                    "command_id": resume_cmd,
                    "expected_conversation_revision": snap["conversationRevision"],
                    "expected_projection_revision": head["projectionRevision"],
                    "operation": "continue",
                    "dispatch_mode": "conversation_executor",
                    "dispatch_principal": principal,
                    "config": config,
                    "resume_anchor": {"type": "replay_only", "contentChars": 0},
                    "now": 1_080,
                }),
                Some(&resume_cmd),
            ),
            1_080,
        );
        if expect_admitted {
            let ok = res.unwrap_or_else(|e| panic!("{conv} should admit continue: {e:?}"));
            assert_eq!(ok["attempt"]["operation"], "continue");
        } else {
            assert!(res.is_err(), "{conv} must refuse continue");
        }
    };

    run_case(
        "uncapped-interrupted",
        "interrupted",
        "server_restart",
        None,
        true,
    );
    run_case(
        "bounded-interrupted",
        "interrupted",
        "server_restart",
        Some(json!({"max_tokens": 1000, "max_tool_calls": null, "deadline": null})),
        false,
    );
    run_case(
        "failed-usage-incomplete",
        "failed",
        "model_error",
        None,
        false,
    );
}
