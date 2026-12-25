//! Domain semantic-executor tests: swarm timers and scheduler.

use super::*;

fn swarm_fault_request() -> Request {
    request(
        "swarm.agent.save",
        11,
        json!({
            "swarm_key":"swarm-fault","agent_id":"agent-a",
            "role":"coder","objective":"recover atomically",
            "status":"completed",
            "messages":[{"role":"assistant","content":"durable result"}],
            "result":{"final_answer":"done"},"rounds_used":2,
            "delivered":false,"now_ms":2_000
        }),
        Some("swarm-fault-agent-save"),
    )
}

fn seeded_swarm_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "swarm.session.save",
            11,
            json!({
                "swarm_key":"swarm-fault","conv_id":"conversation",
                "task_id":"task","status":"running","specs":[{"id":"agent-a"}],
                "config":{"user_id":11},"now_ms":1_000
            }),
            Some("swarm-fault-session-save"),
        ),
        1_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_swarm_checkpoint_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut recovered, command, 3_000).unwrap(),
        json!({"saved":true})
    );
    let session = execute(
        &mut recovered,
        &request(
            "swarm.session.get",
            11,
            json!({"swarm_key":"swarm-fault"}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(session["agents"].as_array().unwrap().len(), 1);
    assert_eq!(session["agents"][0]["agent_id"], "agent-a");
    assert_eq!(session["agents"][0]["result"]["final_answer"], "done");
    let resumable = execute(
        &mut recovered,
        &request("swarm.resumable.list", 11, json!({}), None),
        3_002,
    )
    .unwrap();
    assert_eq!(resumable.as_array().unwrap().len(), 1);
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        2
    );
}

#[test]
fn every_swarm_checkpoint_fault_recovers_core_state_index_receipt_and_outbox_atomically() {
    let command = swarm_fault_request();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_swarm_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_swarm_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_swarm_checkpoint_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_swarm_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_swarm_checkpoint_fault_replay_converges(vfs, &command);
    }
}

fn integration_register_request(owner_id: u64, task_id: &str, now: f64) -> Request {
    request(
        "integration.workspace.register",
        owner_id,
        json!({
            "user_id":owner_id,"project_root":"/shared-project",
            "task_id":task_id,"title":task_id,
            "workspace_path":format!("/workspace/{task_id}"),
            "managed":false,"base_sha":"a".repeat(40),"now":now
        }),
        Some(&format!("integration-register-{owner_id}-{task_id}")),
    )
}

fn prepare_integration_ready(
    database: &mut AuthorityDatabase,
    owner_id: u64,
    task_id: &str,
    now: f64,
) {
    execute(
        database,
        &integration_register_request(owner_id, task_id, now),
        now as u64,
    )
    .unwrap();
    execute(
        database,
        &request(
            "integration.workspace.save_checkpoint",
            owner_id,
            json!({
                "user_id":owner_id,"project_root":"/shared-project",
                "task_id":task_id,"checkpoint_sha":"b".repeat(40),
                "now":now + 0.1
            }),
            Some(&format!("integration-checkpoint-{owner_id}-{task_id}")),
        ),
        now as u64,
    )
    .unwrap();
    execute(
        database,
        &request(
            "integration.workspace.submit",
            owner_id,
            json!({
                "user_id":owner_id,"project_root":"/shared-project",
                "task_id":task_id,"now":now + 0.2
            }),
            Some(&format!("integration-submit-{owner_id}-{task_id}")),
        ),
        now as u64,
    )
    .unwrap();
}

#[test]
fn integration_global_claim_serializes_one_project_across_owners() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    prepare_integration_ready(&mut database, 11, "alpha", 100.0);
    prepare_integration_ready(&mut database, 12, "beta", 200.0);

    let first = execute(
        &mut database,
        &request(
            "integration.workspace.claim_next",
            11,
            json!({"now":300.0}),
            Some("integration-first-claim"),
        ),
        300,
    )
    .unwrap();
    assert_eq!(first["user_id"], 11);
    assert_eq!(first["task_id"], "alpha");
    assert_eq!(
        execute(
            &mut database,
            &request(
                "integration.workspace.claim_next",
                11,
                json!({"now":301.0}),
                Some("integration-blocked-claim"),
            ),
            301,
        )
        .unwrap(),
        Value::Null
    );
    execute(
        &mut database,
        &request(
            "integration.workspace.mark_merged",
            11,
            json!({
                "row_id":first["id"],"candidate_sha":"c".repeat(40),
                "now":302.0
            }),
            Some("integration-first-merged"),
        ),
        302,
    )
    .unwrap();
    let second = execute(
        &mut database,
        &request(
            "integration.workspace.claim_next",
            11,
            json!({"now":303.0}),
            Some("integration-second-claim"),
        ),
        303,
    )
    .unwrap();
    assert_eq!(second["user_id"], 12);
    assert_eq!(second["task_id"], "beta");
}

fn assert_integration_register_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut recovered, command, 1_000).unwrap(),
        json!({"ok":true})
    );
    let status = execute(
        &mut recovered,
        &request(
            "integration.status",
            11,
            json!({"user_id":11,"project_root":"/shared-project"}),
            None,
        ),
        1_001,
    )
    .unwrap();
    assert_eq!(status["rows"].as_array().unwrap().len(), 1);
    assert_eq!(status["events"].as_array().unwrap().len(), 1);
    assert_eq!(status["rows"][0]["task_id"], "fault");
    assert_eq!(status["events"][0]["kind"], "registered");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_integration_register_fault_recovers_document_indexes_event_receipt_and_outbox() {
    let command = integration_register_request(11, "fault", 100.0);
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 100).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 100);
        drop(database);
        assert_integration_register_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 100);
        drop(database);
        assert_integration_register_fault_replay_converges(vfs, &command);
    }
}

#[test]
fn integration_events_retain_300_and_status_projects_the_newest_30() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    for index in 1..=305_u64 {
        execute(
            &mut database,
            &request(
                "integration.event.record",
                11,
                json!({
                    "user_id":11,"project_root":"/retention",
                    "task_id":"","kind":"probe",
                    "message":format!("event-{index}"),"detail":"",
                    "now":index as f64
                }),
                Some(&format!("integration-retention-{index}")),
            ),
            index,
        )
        .unwrap();
    }
    let status = execute(
        &mut database,
        &request(
            "integration.status",
            11,
            json!({"user_id":11,"project_root":"/retention"}),
            None,
        ),
        306,
    )
    .unwrap();
    let status_events = status["events"].as_array().unwrap();
    assert_eq!(status_events.len(), 30);
    assert_eq!(status_events.first().unwrap()["message"], "event-305");
    assert_eq!(status_events.last().unwrap()["message"], "event-276");

    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let (start, end) = EntityKey::prefix_range(
        7,
        crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
        crate::generated_tofudb_ir::INTEGRATION_EVENT_NAMESPACE,
        b"",
    )
    .unwrap();
    assert_eq!(
        database
            .entity_scan(&mut transaction, &start, &end, 301)
            .unwrap()
            .len(),
        300
    );
}

#[test]
fn queue_idle_reap_is_not_receipted_and_same_command_can_later_release_work() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[61; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let reap = request(
        "queue.reap",
        11,
        json!({"now_ms":100}),
        Some("queue-reap-reusable"),
    );
    assert_eq!(
        execute(&mut database, &reap, 1_000).unwrap(),
        json!({"ok":false,"conversations":[]})
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        0
    );
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"queue-reap-conversation","user_id":11}),
            Some("queue-reap-conversation-create"),
        ),
        1_001,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "queue.enqueue",
            11,
            json!({
                "conv_id":"queue-reap-conversation","user_id":11,
                "queue_id":"queue-reap-item","message":{"text":"pending"},
                "config":{},"kind":"real","created_at_ms":1
            }),
            Some("queue-reap-enqueue"),
        ),
        1_002,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "queue.dequeue",
            11,
            json!({
                "conv_id":"queue-reap-conversation","user_id":11,
                "now_ms":1,"lease_ms":1
            }),
            Some("queue-reap-dequeue"),
        ),
        1_003,
    )
    .unwrap();
    assert_eq!(
        execute(&mut database, &reap, 1_004).unwrap(),
        json!({
            "ok":true,
            "conversations":[{"userId":11,"convId":"queue-reap-conversation"}]
        })
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        4
    );
}

fn goal_policy_fixture() -> Value {
    json!({
        "solutionHorizon":"long_term","rootCauseRequired":true,
        "verificationEvidenceRequired":true,
        "temporaryPatchPolicy":"reject_when_robust_solution_is_in_scope",
        "objectiveFidelity":"never_shrink_original_scope",
        "iterationBudget":{"windowDefault":40,"windowHardCeiling":64,"policy":"checkpoint_extend","stallBreaker":"zero_state_changes_and_zero_verified_progress_in_window"},
        "workerContext":{"policy":"conversation","history":"model_messages_with_tool_results","compaction":"ordinary_chat","reviewer":"isolated_latest_work"},
        "directive":"Pursue the stated objective for durable long-term benefit. Diagnose and fix root causes, require concrete verification evidence, and do not substitute a temporary patch when a robust maintainable solution is within the delegated scope. Never shrink, narrow, or redefine the objective to fit what is easy to finish now: work is aligned only when it makes the full requested end state more true, and a smaller, safer, or easier-to-verify substitute that preserves a different end state is misaligned. Completion means the complete original scope is true and verified, not the largest subset that fits the moment."
    })
}

fn goal_start_fault_request() -> Request {
    request(
        "goal.run.start",
        11,
        json!({
            "run_id":"goal-fault-second","conversation_id":"goal-fault-conversation",
            "objective":"second objective","user_id":11,"tenant_id":"label",
            "definition":{"nodes":[{"id":"second"}]},
            "policy":goal_policy_fixture()
        }),
        Some("goal-fault-second-start"),
    )
}

fn seeded_goal_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "goal.run.start",
            11,
            json!({
                "run_id":"goal-fault-first","conversation_id":"goal-fault-conversation",
                "objective":"first objective","user_id":11,"tenant_id":"label",
                "definition":{"nodes":[{"id":"first"}]},
                "policy":goal_policy_fixture()
            }),
            Some("goal-fault-first-start"),
        ),
        1_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_goal_start_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replayed = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(replayed["created"], true);
    assert_eq!(replayed["run"]["runId"], "goal-fault-second");
    assert_eq!(replayed["run"]["status"], "active");
    let first = execute(
        &mut recovered,
        &request(
            "goal.run.get",
            11,
            json!({"run_id":"goal-fault-first","user_id":11,"tenant_id":"label"}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(first["status"], "cancelled");
    assert_eq!(first["reason"], "superseded_by_new_goal");
    let latest = execute(
        &mut recovered,
        &request(
            "goal.run.latest",
            11,
            json!({"conversation_id":"goal-fault-conversation","user_id":11,"tenant_id":"label"}),
            None,
        ),
        3_002,
    )
    .unwrap();
    assert_eq!(latest["runId"], "goal-fault-second");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        2
    );
}

#[test]
fn every_goal_start_fault_recovers_supersession_events_claims_receipt_and_outbox_atomically() {
    let command = goal_start_fault_request();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_goal_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_goal_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_goal_start_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_goal_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_goal_start_fault_replay_converges(vfs, &command);
    }
}

fn timer_create_request(
    owner: u64,
    timer_id: &str,
    conversation_id: &str,
    created_at: &str,
    command_id: &str,
) -> Request {
    request(
        "timer.create",
        owner,
        json!({
            "timer_id": timer_id,
            "user_id": owner,
            "conv_id": conversation_id,
            "check_instruction": "Check status",
            "continuation_message": "Continue when ready",
            "poll_interval": 60,
            "max_polls": 10,
            "created_at": created_at,
            "updated_at": created_at,
            "tools_config": {"web": false}
        }),
        Some(command_id),
    )
}

fn timer_poll_request(operation: &str, timer_id: &str, command_id: &str) -> Request {
    request(
        operation,
        11,
        json!({
            "timer_id": timer_id,
            "user_id": 11,
            "poll_id": "poll-fault",
            "poll_time": "2026-09-04T01:00:00",
            "decision": "run",
            "reason": "ready",
            "check_output": "ready",
            "tokens_used": 7,
            "model": "model-x",
            "raw_output": "raw",
            "tier": "llm",
            "predicate_matched": 1,
            "llm_agreed": 1
        }),
        Some(command_id),
    )
}

#[test]
fn timer_code_only_admission_preserves_unlimited_and_rejects_empty_condition() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut create = timer_create_request(
        11,
        "timer-code",
        "conv-code",
        "2026-10-04",
        "timer-code-create",
    );
    let mut payload: Value = serde_json::from_slice(&create.payload).unwrap();
    payload["check_instruction"] = json!("");
    payload["condition_command"] = json!("test -f ready");
    payload["condition_kind"] = json!("code");
    payload["max_polls"] = json!(0);
    create.payload = serde_json::to_vec(&payload).unwrap();
    let result = execute(&mut database, &create, 1_000).unwrap();
    assert_eq!(result["timer"]["condition_kind"], "code");
    assert_eq!(result["timer"]["max_polls"], 0);
    assert_eq!(execute(&mut database, &create, 1_000).unwrap(), result);
    payload["timer_id"] = json!("timer-invalid");
    payload["condition_command"] = json!("");
    create.command_id = Some("timer-invalid-create".to_owned());
    create.payload = serde_json::to_vec(&payload).unwrap();
    assert!(matches!(
        execute(&mut database, &create, 1_000),
        Err(SemanticExecutionError::InvalidPayloadFence(_))
    ));
}

#[test]
fn timer_lifecycle_is_owner_scoped_globally_ordered_bounded_and_poll_idempotent() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[65; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    database.configure_timer_live_capacity(1).unwrap();

    execute(
        &mut database,
        &timer_create_request(11, "timer-a", "conv-a", "2026-09-01", "timer-create-a"),
        1_000,
    )
    .unwrap();
    execute(
        &mut database,
        &timer_create_request(12, "timer-b", "conv-b", "2026-09-02", "timer-create-b"),
        1_001,
    )
    .unwrap();
    assert_eq!(
        execute(
            &mut database,
            &timer_create_request(11, "timer-a", "conv-c", "2026-09-03", "timer-create-c"),
            1_002,
        )
        .unwrap_err(),
        SemanticExecutionError::Conflict
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "timer.get",
                12,
                json!({"timer_id":"timer-a","user_id":12}),
                None,
            ),
            1_003,
        )
        .unwrap(),
        Value::Null
    );
    let global = execute(
        &mut database,
        &request("timer.active.list_all", 11, json!({"limit":20}), None),
        1_004,
    )
    .unwrap();
    assert_eq!(global.as_array().unwrap().len(), 2);
    assert_eq!(global[0]["id"], "timer-a");
    assert_eq!(global[1]["id"], "timer-b");

    let append = timer_poll_request("timer.poll.append", "timer-a", "timer-poll-append");
    let inserted = execute(&mut database, &append, 1_005).unwrap();
    assert_eq!(inserted["inserted"], true);
    let duplicate = timer_poll_request(
        "timer.poll.append",
        "timer-a",
        "timer-poll-append-duplicate",
    );
    let duplicate_result = execute(&mut database, &duplicate, 1_006).unwrap();
    assert_eq!(duplicate_result["inserted"], false);
    assert_eq!(duplicate_result["id"], inserted["id"]);

    let commit = request(
        "timer.poll.commit",
        11,
        json!({
            "timer_id":"timer-a", "user_id":11,
            "poll_id":"timer-commit", "poll_time":"2026-09-04T02:00:00",
            "decision":"run", "reason":"ready", "check_output":"ready",
            "tokens_used":8, "model":"model-x", "raw_output":"raw",
            "tier":"llm", "predicate_matched":1, "llm_agreed":1
        }),
        Some("timer-poll-commit"),
    );
    let committed = execute(&mut database, &commit, 1_007).unwrap();
    assert_eq!(committed["inserted"], true);
    assert_eq!(committed["advanced"], true);
    assert_eq!(execute(&mut database, &commit, 1_008).unwrap(), committed);
    let timer = execute(
        &mut database,
        &request(
            "timer.get",
            11,
            json!({"timer_id":"timer-a","user_id":11}),
            None,
        ),
        1_009,
    )
    .unwrap();
    assert_eq!(timer["poll_count"], 1);
    let polls = execute(
        &mut database,
        &request(
            "timer.poll.log",
            11,
            json!({"timer_id":"timer-a","user_id":11,"limit":20}),
            None,
        ),
        1_010,
    )
    .unwrap();
    assert_eq!(polls.as_array().unwrap().len(), 2);
    assert_eq!(polls[0]["poll_id"], "timer-commit");
}

fn timer_commit_request(timer_id: &str, poll_id: &str, command_id: &str) -> Request {
    request(
        "timer.poll.commit",
        11,
        json!({
            "timer_id":timer_id, "user_id":11,
            "poll_id":poll_id, "poll_time":"2026-11-03T02:00:00",
            "decision":"wait", "reason":"Timer no longer active",
            "check_output":"", "tokens_used":0, "model":"", "raw_output":"",
            "tier":"llm", "predicate_matched":-1, "llm_agreed":-1
        }),
        Some(command_id),
    )
}

#[test]
fn timer_poll_commit_after_settlement_keeps_the_receipt_and_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for (timer_id, created) in [
        ("timer-triggered", "2026-11-01"),
        ("timer-cancelled", "2026-11-02"),
    ] {
        execute(
            &mut database,
            &timer_create_request(
                11,
                timer_id,
                "conv-settled",
                created,
                &format!("{timer_id}-create"),
            ),
            1_000,
        )
        .unwrap();
    }
    // A poll recorded while active keeps its idempotent identity.
    let early = execute(
        &mut database,
        &timer_commit_request("timer-triggered", "timer-triggered.p1", "commit-early"),
        1_001,
    )
    .unwrap();
    assert_eq!(early["advanced"], true);
    let settle = request(
        "timer.update",
        11,
        json!({"timer_id":"timer-triggered","user_id":11,"status":"triggered",
                   "last_poll_decision":"started","updated_at":"2026-11-03T01:59:00",
                   "expected_status":"active"}),
        Some("settle-triggered"),
    );
    assert_eq!(
        execute(&mut database, &settle, 1_002).unwrap()["changed"],
        true
    );
    execute(
        &mut database,
        &request(
            "timer.cancel",
            11,
            json!({"timer_id":"timer-cancelled","user_id":11,"now":"2026-11-03T01:59:00"}),
            Some("settle-cancelled"),
        ),
        1_003,
    )
    .unwrap();

    for (timer_id, status) in [
        ("timer-triggered", "triggered"),
        ("timer-cancelled", "cancelled"),
    ] {
        let late = timer_commit_request(
            timer_id,
            &format!("{timer_id}.p2"),
            &format!("{timer_id}-late"),
        );
        let refused = execute(&mut database, &late, 1_004).unwrap();
        assert_eq!(
            refused,
            json!({"inserted":false,"id":null,"advanced":false,"status":status})
        );
        assert_eq!(execute(&mut database, &late, 1_005).unwrap(), refused);
    }
    // The replayed pre-settlement poll ID still answers with its own row.
    let replayed = execute(
        &mut database,
        &timer_commit_request("timer-triggered", "timer-triggered.p1", "commit-replayed"),
        1_006,
    )
    .unwrap();
    assert_eq!(
        replayed,
        json!({"inserted":false,"id":early["id"],"advanced":false})
    );

    let triggered = execute(
        &mut database,
        &request(
            "timer.get",
            11,
            json!({"timer_id":"timer-triggered","user_id":11}),
            None,
        ),
        1_007,
    )
    .unwrap();
    assert_eq!(triggered["last_poll_decision"], "started");
    assert_eq!(triggered["poll_count"], 1);
    let cancelled_polls = execute(
        &mut database,
        &request(
            "timer.poll.log",
            11,
            json!({"timer_id":"timer-cancelled","user_id":11,"limit":20}),
            None,
        ),
        1_008,
    )
    .unwrap();
    assert_eq!(cancelled_polls, json!([]));
}

#[test]
fn conversation_delete_atomically_retires_queue_and_timer_executable_state() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[64; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"timer-conversation","user_id":11}),
            Some("timer-conversation-create"),
        ),
        1_000,
    )
    .unwrap();
    execute(
        &mut database,
        &timer_create_request(
            11,
            "timer-delete",
            "timer-conversation",
            "2026-09-01",
            "timer-delete-create",
        ),
        1_001,
    )
    .unwrap();
    let mut poll = timer_poll_request("timer.poll.append", "timer-delete", "timer-delete-poll");
    poll.payload = serde_json::to_vec(&json!({
        "timer_id":"timer-delete", "user_id":11, "poll_id":"delete-poll",
        "poll_time":"2026-09-02", "decision":"wait", "reason":"pending"
    }))
    .unwrap();
    execute(&mut database, &poll, 1_002).unwrap();
    execute(
        &mut database,
        &request(
            "queue.enqueue",
            11,
            json!({
                "conv_id":"timer-conversation","user_id":11,
                "queue_id":"queue-delete","message":{"text":"pending"},
                "config":{},"kind":"real","created_at_ms":3
            }),
            Some("queue-delete-create"),
        ),
        1_002,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "queue.autopilot.arm",
            11,
            json!({
                "conv_id":"timer-conversation","user_id":11,
                "queue_id":"queue-delete-marker","config":{}
            }),
            Some("queue-delete-marker-create"),
        ),
        1_002,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "conversation.delete",
            11,
            json!({"conv_id":"timer-conversation","user_id":11}),
            Some("timer-conversation-delete"),
        ),
        1_003,
    )
    .unwrap();
    assert_eq!(
        execute(
            &mut database,
            &request(
                "timer.get",
                11,
                json!({"timer_id":"timer-delete","user_id":11}),
                None,
            ),
            1_004,
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        execute(
            &mut database,
            &request("timer.history", 11, json!({"user_id":11}), None),
            1_005,
        )
        .unwrap(),
        false
    );
    assert_eq!(
        execute(
            &mut database,
            &request("timer.active.count", 11, json!({"user_id":11}), None),
            1_006,
        )
        .unwrap(),
        0
    );
    execute(
        &mut database,
        &request(
            "conversation.restore",
            11,
            json!({"conv_id":"timer-conversation","user_id":11}),
            Some("timer-conversation-restore"),
        ),
        1_007,
    )
    .unwrap();
    assert_eq!(
        execute(
            &mut database,
            &request("timer.list", 11, json!({"user_id":11,"limit":20}), None),
            1_008,
        )
        .unwrap(),
        json!([])
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "queue.list",
                11,
                json!({"conv_id":"timer-conversation","user_id":11}),
                None,
            ),
            1_009,
        )
        .unwrap(),
        json!([])
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "queue.autopilot.get",
                11,
                json!({"conv_id":"timer-conversation","user_id":11}),
                None,
            ),
            1_010,
        )
        .unwrap(),
        Value::Null
    );
}

fn seeded_timer_poll_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &timer_create_request(
            11,
            "timer-fault",
            "fault-conversation",
            "2026-09-04T00:00:00",
            "timer-fault-create",
        ),
        1_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_timer_poll_commit_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replayed = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(replayed["inserted"], true);
    assert_eq!(replayed["advanced"], true);
    let timer = execute(
        &mut recovered,
        &request(
            "timer.get",
            11,
            json!({"timer_id":"timer-fault","user_id":11}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(timer["poll_count"], 1);
    assert_eq!(timer["last_poll_decision"], "run");
    let polls = execute(
        &mut recovered,
        &request(
            "timer.poll.log",
            11,
            json!({"timer_id":"timer-fault","user_id":11,"limit":20}),
            None,
        ),
        3_002,
    )
    .unwrap();
    assert_eq!(polls.as_array().unwrap().len(), 1);
    assert_eq!(polls[0]["poll_id"], "poll-fault");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        2
    );
}

#[test]
fn every_timer_poll_commit_fault_recovers_ledger_progress_receipt_and_outbox_atomically() {
    let command = timer_poll_request("timer.poll.commit", "timer-fault", "timer-fault-commit");
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_timer_poll_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_timer_poll_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_timer_poll_commit_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_timer_poll_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_timer_poll_commit_fault_replay_converges(vfs, &command);
    }
}

#[test]
fn timer_counts_and_recovery_feed_have_no_live_or_saved_row_admission_quota() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.configure_timer_live_capacity(1).unwrap();
    let started = std::time::Instant::now();
    for index in 0..650 {
        execute(
            &mut database,
            &timer_create_request(
                11,
                &format!("timer-demand-{index:04}"),
                "conv-demand",
                "2026-09-01",
                &format!("timer-demand-create-{index:04}"),
            ),
            1000 + index,
        )
        .unwrap();
    }
    let all = execute(
        &mut database,
        &request("timer.active.list_all", 11, json!({"limit":0}), None),
        2000,
    )
    .unwrap();
    assert_eq!(all.as_array().unwrap().len(), 650);
    assert_eq!(
        execute(
            &mut database,
            &request("timer.active.count", 11, json!({"user_id":11}), None),
            2001
        )
        .unwrap(),
        json!(650)
    );
    let projected = execute(
        &mut database,
        &request("timer.active.list_all", 11, json!({"limit":20}), None),
        2002,
    )
    .unwrap();
    assert_eq!(projected.as_array().unwrap().len(), 20);
    eprintln!(
        "timer demand: 650 durable active rows plus complete recovery feed, {:?}",
        started.elapsed()
    );
    assert_eq!(
        database
            .snapshot_pin_metrics()
            .unwrap()
            .retained_transaction_bytes,
        0
    );
}

#[test]
fn scheduler_crud_is_owner_scoped_ordered_indexed_and_receipted() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[66; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let create = |task_id: &str, created_at: &str, command_id: &str| {
        request(
            "scheduler.task.create",
            11,
            json!({
                "task_id": task_id,
                "user_id": 11,
                "name": task_id,
                "schedule": "*/5 * * * *",
                "task_type": "agent",
                "command": "status",
                "created_at": created_at,
                "updated_at": created_at,
                "target_conv_id": "conv-scheduler",
                "tools_config": {"web": false}
            }),
            Some(command_id),
        )
    };
    let older = create("scheduler-a", "2026-09-01", "scheduler-create-a");
    let newer = create("scheduler-b", "2026-09-02", "scheduler-create-b");
    let created = execute(&mut database, &older, 1_000).unwrap();
    assert_eq!(created["applied"], true);
    assert_eq!(created["task"]["enabled"], 1);
    assert_eq!(created["task"]["notify_on_failure"], 1);
    assert_eq!(created["task"]["max_runtime"], 300);
    assert_eq!(execute(&mut database, &older, 9_000).unwrap(), created);
    execute(&mut database, &newer, 1_001).unwrap();

    let listed = execute(
        &mut database,
        &request(
            "scheduler.task.list",
            11,
            json!({"user_id":11,"limit":1,"enabled_only":false}),
            None,
        ),
        1_002,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], "scheduler-b");

    assert_eq!(
        execute(
            &mut database,
            &request(
                "scheduler.task.update",
                11,
                json!({
                    "task_id":"scheduler-b", "user_id":11,
                    "enabled":0, "description":"paused", "now":"later"
                }),
                Some("scheduler-update-b"),
            ),
            1_003,
        )
        .unwrap(),
        json!({"changed":true})
    );
    let enabled = execute(
        &mut database,
        &request(
            "scheduler.task.list",
            11,
            json!({"user_id":11,"limit":0,"enabled_only":true}),
            None,
        ),
        1_004,
    )
    .unwrap();
    assert_eq!(enabled.as_array().unwrap().len(), 1);
    assert_eq!(enabled[0]["id"], "scheduler-a");
    assert_eq!(
        execute(
            &mut database,
            &request(
                "scheduler.task.get",
                12,
                json!({"task_id":"scheduler-a","user_id":12}),
                None,
            ),
            1_005,
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "scheduler.task.delete",
                11,
                json!({"task_id":"scheduler-a","user_id":11}),
                Some("scheduler-delete-a"),
            ),
            1_006,
        )
        .unwrap(),
        json!({"deleted":true})
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        4
    );
}

#[test]
fn scheduler_ensure_adopts_oldest_legacy_and_global_feed_spans_owners() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[67; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let create = |owner: u64, task_id: &str, created_at: &str, command_id: &str| {
        request(
            "scheduler.task.create",
            owner,
            json!({
                "task_id":task_id, "user_id":owner, "name":"Builtin",
                "schedule":"0 * * * *", "task_type":"agent", "command":"maintain",
                "created_at":created_at, "updated_at":created_at, "tools_config":{}
            }),
            Some(command_id),
        )
    };
    execute(
        &mut database,
        &create(11, "legacy-old", "2026-01-01", "legacy-old"),
        1,
    )
    .unwrap();
    execute(
        &mut database,
        &create(11, "legacy-new", "2026-01-02", "legacy-new"),
        2,
    )
    .unwrap();
    execute(
        &mut database,
        &create(12, "other-owner", "2026-01-04", "other-owner"),
        3,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "scheduler.task.ensure",
            11,
            json!({
                "task_id":"keyed-short-lived", "user_id":11, "system_key":"builtin",
                "name":"Other name", "schedule":"0 * * * *", "task_type":"agent",
                "command":"maintain", "created_at":"2026-01-03", "updated_at":"2026-01-03",
                "tools_config":{}
            }),
            Some("keyed-create"),
        ),
        4,
    )
    .unwrap();
    let adopted = execute(
        &mut database,
        &request(
            "scheduler.task.ensure",
            11,
            json!({
                "task_id":"unused", "user_id":11, "system_key":"builtin",
                "name":"Builtin", "schedule":"30 * * * *", "task_type":"agent",
                "command":"maintain", "description":"reconciled",
                "created_at":"2026-01-05", "updated_at":"2026-01-05", "tools_config":{}
            }),
            Some("keyed-adopt"),
        ),
        5,
    )
    .unwrap();
    assert_eq!(adopted["created"], false);
    assert_eq!(adopted["updated"], true);
    assert_eq!(adopted["task"]["id"], "legacy-old");
    assert_eq!(adopted["task"]["system_key"], "builtin");
    for retired in ["legacy-new", "keyed-short-lived"] {
        assert_eq!(
            execute(
                &mut database,
                &request(
                    "scheduler.task.get",
                    11,
                    json!({"task_id":retired,"user_id":11}),
                    None,
                ),
                6,
            )
            .unwrap(),
            Value::Null
        );
    }
    let global = execute(
        &mut database,
        &request(
            "scheduler.task.list_all",
            11,
            json!({"limit":20,"enabled_only":true}),
            None,
        ),
        7,
    )
    .unwrap();
    assert_eq!(global.as_array().unwrap().len(), 2);
    assert_eq!(global[0]["id"], "other-owner");
    assert_eq!(global[1]["id"], "legacy-old");
}

fn scheduler_fault_create() -> Request {
    request(
        "scheduler.task.create",
        11,
        json!({
            "task_id":"scheduler-fault", "user_id":11,
            "name":"Fault task", "schedule":"*/5 * * * *",
            "task_type":"agent", "command":"status",
            "created_at":"2026-09-04T00:00:00",
            "updated_at":"2026-09-04T00:00:00", "tools_config":{}
        }),
        Some("scheduler-fault-create"),
    )
}

fn assert_scheduler_create_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replayed = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(replayed["task"]["id"], "scheduler-fault");
    let listed = execute(
        &mut recovered,
        &request(
            "scheduler.task.list",
            11,
            json!({"user_id":11,"limit":20,"enabled_only":false}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], "scheduler-fault");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "scheduler.task.create",
                12,
                json!({
                    "task_id":"scheduler-fault", "user_id":12,
                    "name":"Collision", "schedule":"0 * * * *",
                    "command":"status", "created_at":"later",
                    "updated_at":"later", "tools_config":{}
                }),
                Some("scheduler-cross-owner-collision"),
            ),
            3_002,
        )
        .unwrap_err(),
        SemanticExecutionError::Conflict
    );
}

#[test]
fn every_scheduler_create_fault_recovers_document_claim_count_indexes_and_outbox_atomically() {
    let command = scheduler_fault_create();
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_scheduler_create_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_scheduler_create_fault_replay_converges(vfs, &command);
    }
}

#[test]
fn scheduler_task_update_rejects_null_last_run_and_last_poll_at() {
    let vfs = prepared_vfs();
    let mut database = simulated_database(vfs);
    execute(&mut database, &scheduler_fault_create(), 2_000).unwrap();

    for field in ["last_run", "last_poll_at"] {
        let mut payload = json!({
            "task_id": "scheduler-fault",
            "user_id": 11,
        });
        payload[field] = Value::Null;
        let err = execute(
            &mut database,
            &request(
                "scheduler.task.update",
                11,
                payload,
                Some(&format!("sched-null-{field}")),
            ),
            2_100,
        )
        .unwrap_err();
        assert!(
            matches!(err, SemanticExecutionError::InvalidPayloadFence(ref msg) if msg.contains(field)),
            "expected InvalidPayloadFence naming {field}, got {err:?}"
        );
    }
}
