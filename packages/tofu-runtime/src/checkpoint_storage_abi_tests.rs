//! Exercise the actual exported ABI, including callback reentry and joined close.
use super::*;
use serde_json::json;
use std::sync::{atomic::AtomicUsize, mpsc, Condvar};
use std::time::Duration;

struct Host {
    calls: AtomicUsize,
    block: Mutex<bool>,
    changed: Condvar,
    entered: mpsc::Sender<()>,
    handle: AtomicU64,
    malformed: bool,
}
unsafe extern "C" fn callback(
    context: *mut c_void,
    request: *const u8,
    length: usize,
    output: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> u32 {
    let host = &*(context as *const Host);
    host.calls.fetch_add(1, Ordering::SeqCst);
    let handle = host.handle.load(Ordering::SeqCst);
    if handle != 0 {
        assert_eq!(tofu_checkpoint_storage_close(handle), STATUS_BUSY);
    }
    host.entered.send(()).unwrap();
    let mut blocked = host.block.lock().unwrap();
    while *blocked {
        blocked = host.changed.wait(blocked).unwrap();
    }
    drop(blocked);
    let request: serde_json::Value =
        serde_json::from_slice(std::slice::from_raw_parts(request, length)).unwrap();
    let response = if host.malformed {
        json!({"ok":true,"version":1,"unknown":true})
    } else if request["operation"] == "header" {
        json!({"ok":true,"version":0})
    } else {
        json!({"ok":true,"version":1})
    };
    let bytes = serde_json::to_vec(&response).unwrap();
    assert!(bytes.len() <= capacity);
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
    *written = bytes.len();
    STATUS_OK
}
fn host(block: bool, malformed: bool) -> (Box<Host>, mpsc::Receiver<()>) {
    let (entered, receiver) = mpsc::channel();
    (
        Box::new(Host {
            calls: AtomicUsize::new(0),
            block: Mutex::new(block),
            changed: Condvar::new(),
            entered,
            handle: AtomicU64::new(0),
            malformed,
        }),
        receiver,
    )
}
fn open(host: &Host) -> u64 {
    let mut handle = 0;
    assert_eq!(
        unsafe {
            tofu_checkpoint_storage_open(
                3,
                7,
                8192,
                128,
                Some(callback),
                host as *const Host as *mut c_void,
                &mut handle,
            )
        },
        STATUS_OK
    );
    host.handle.store(handle, Ordering::SeqCst);
    handle
}
fn create(handle: u64, capacity: usize, owner: u64, deadline: u64) -> (u32, serde_json::Value) {
    let request = serde_json::to_vec(
        &json!({"format":"tofu.native-checkpoint-control/v1","parameters":{
        "owner_user_id":owner,"task_id":"task","epoch":"epoch","binding":"binding","token":"token",
        "header_bytes":4096,"snapshot_bytes":4096,"identity_bytes":128}}),
    )
    .unwrap();
    let mut output = vec![0_u8; capacity];
    let mut length = 0;
    let status = unsafe {
        tofu_checkpoint_storage_control(
            handle,
            b"create".as_ptr(),
            6,
            request.as_ptr(),
            request.len(),
            deadline,
            output.as_mut_ptr(),
            output.len(),
            &mut length,
        )
    };
    let response = if status == STATUS_OK {
        serde_json::from_slice(&output[..length]).unwrap()
    } else {
        serde_json::Value::Null
    };
    (status, response)
}

#[test]
fn output_scope_and_deadline_refusals_precede_host_callbacks() {
    let (host, _received) = host(false, false);
    let handle = open(&host);
    assert_eq!(create(handle, 1, 7, u64::MAX).0, STATUS_BUFFER_SMALL);
    assert_eq!(create(handle, 8192, 7, 1).0, STATUS_EXPIRED);
    assert_eq!(create(handle, 8192, 8, u64::MAX).1["accepted"], false);
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    assert_eq!(tofu_checkpoint_storage_close(handle), STATUS_OK);
    assert_eq!(create(handle, 8192, 7, u64::MAX).0, STATUS_UNKNOWN_HANDLE);
}

#[test]
fn malformed_host_acknowledgement_never_creates_a_capability() {
    let (host, _received) = host(false, true);
    let handle = open(&host);
    let response = create(handle, 8192, 7, u64::MAX);
    assert_eq!(response.0, STATUS_OK);
    assert_eq!(response.1["accepted"], false);
    assert_eq!(response.1["error"], "storage");
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        handles().lock().unwrap()[&handle]
            .value
            .registry
            .live_capabilities()
            .unwrap(),
        0
    );
    assert_eq!(tofu_checkpoint_storage_close(handle), STATUS_OK);
}

#[test]
fn exported_close_withdraws_and_joins_accepted_callback_and_reentry_refuses() {
    let (host, received) = host(true, false);
    let handle = open(&host);
    let active = std::thread::spawn(move || create(handle, 8192, 7, u64::MAX));
    received.recv_timeout(Duration::from_secs(5)).unwrap();
    let (done, retired) = mpsc::channel();
    let closing = std::thread::spawn(move || {
        done.send(tofu_checkpoint_storage_close(handle)).unwrap();
    });
    let started = std::time::Instant::now();
    while handles().lock().unwrap().contains_key(&handle) {
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(create(handle, 8192, 7, u64::MAX).0, STATUS_UNKNOWN_HANDLE);
    assert!(matches!(retired.try_recv(), Err(mpsc::TryRecvError::Empty)));
    *host.block.lock().unwrap() = false;
    host.changed.notify_all();
    assert_eq!(active.join().unwrap().1["accepted"], true);
    assert_eq!(
        retired.recv_timeout(Duration::from_secs(5)).unwrap(),
        STATUS_OK
    );
    closing.join().unwrap();
    assert_eq!(host.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn goal_transaction_preflight_and_scope_refuse_before_any_host_io() {
    let (host, _receiver) = host(false, false);
    let value = json!({"format":FORMAT,"operation":"goal_claim","tenant_id":3,"owner_user_id":7,
        "header_bytes":4096,"snapshot_bytes":4096,"evidence_bytes":4096,"authorization":{},"actors":[]});
    for (owner, capacity, expected) in [
        (7, 1, STATUS_BUFFER_SMALL),
        (8, 4096, STATUS_INVALID),
        (7, 4096, STATUS_INVALID),
    ] {
        let bytes = serde_json::to_vec(&value).unwrap();
        let mut output = vec![0_u8; capacity];
        let mut length = 123;
        let status = unsafe {
            tofu_checkpoint_storage_goal_transaction(
                3,
                owner,
                4096,
                128,
                bytes.as_ptr(),
                bytes.len(),
                Some(callback),
                host.as_ref() as *const Host as *mut c_void,
                output.as_mut_ptr(),
                output.len(),
                &mut length,
            )
        };
        assert_eq!(status, expected);
        assert_eq!(
            length,
            if expected == STATUS_BUFFER_SMALL {
                4096
            } else {
                0
            }
        );
        assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    }
}

fn dead_writer_identity() -> serde_json::Value {
    let mut ident = crate::checkpoint_writer::capture().expect("linux writer identity");
    let ticks = ident["start_ticks"].as_u64().unwrap();
    ident["start_ticks"] = json!(ticks.wrapping_add(1).max(1));
    ident
}

#[test]
fn validate_handoff_abi_enforces_completed_pending_lineage_conflict_and_size_rules() {
    let call_validate = |tenant: u64,
                         owner: u64,
                         doc: usize,
                         ident: usize,
                         req: &serde_json::Value,
                         obs: &serde_json::Value|
     -> u32 {
        let req_bytes = serde_json::to_vec(req).unwrap();
        let obs_bytes = serde_json::to_vec(obs).unwrap();
        unsafe {
            tofu_checkpoint_storage_validate_handoff(
                tenant,
                owner,
                doc,
                ident,
                req_bytes.as_ptr(),
                req_bytes.len(),
                obs_bytes.as_ptr(),
                obs_bytes.len(),
            )
        }
    };

    let src_retired = json!({
        "format": "tofu.native-agent-journal/v1",
        "owner_user_id": 7,
        "task_id": "src-task",
        "epoch": "ep",
        "binding": "bind",
        "next_round": 1,
        "phase": "terminal",
        "lease": null,
        "lease_generation": 1
    });
    let tgt_header = json!({
        "format": "tofu.native-agent-journal/v1",
        "owner_user_id": 7,
        "task_id": "tgt-task",
        "epoch": "ep",
        "binding": "bind",
        "next_round": 1,
        "phase": "completed",
        "lease": "tok-new",
        "lease_generation": 1
    });
    let tgt_snap = json!({"owner_user_id": 7, "task_id": "tgt-task"});
    let req = json!({
        "format": FORMAT,
        "operation": "handoff",
        "tenant_id": 3,
        "owner_user_id": 7,
        "task_id": "tgt-task",
        "header_bytes": 4096,
        "snapshot_bytes": 4096,
        "expected_version": 0,
        "header": tgt_header,
        "snapshot": tgt_snap,
        "source": {
            "task_id": "src-task",
            "expected_version": 2,
            "header": src_retired
        },
        "resume": {
            "conversation_id": "conv-1",
            "turn_id": "turn-1",
            "source_attempt_id": "att-1",
            "target_attempt_id": "att-2",
            "source_task_id": "src-task",
            "reserved_micro": 0
        }
    });
    let obs = json!({
        "accepted": {
            "attemptId": "att-2",
            "taskId": "tgt-task",
            "conversationId": "conv-1",
            "turnId": "turn-1",
            "status": "running",
            "operation": "checkpoint_resume",
            "config": {
                "_resumeSource": {
                    "attemptId": "att-1",
                    "taskId": "src-task",
                    "status": "interrupted",
                    "cause": "worker_lost"
                }
            }
        },
        "source_attempt": {
            "attemptId": "att-1",
            "taskId": "src-task",
            "conversationId": "conv-1",
            "turnId": "turn-1",
            "status": "interrupted"
        },
        "turn": {
            "turnId": "turn-1",
            "conversationId": "conv-1",
            "currentAttemptId": "att-2",
            "status": "running"
        },
        "source_header": {
            "format": "tofu.native-agent-journal/v1",
            "owner_user_id": 7,
            "task_id": "src-task",
            "epoch": "ep",
            "binding": "bind",
            "next_round": 1,
            "phase": "completed",
            "lease": null,
            "lease_generation": 1
        },
        "source_version": 2,
        "source_snapshot": null
    });

    // Valid completed handoff -> STATUS_OK
    assert_eq!(call_validate(3, 7, 8192, 128, &req, &obs), STATUS_OK);

    // Tenant / owner mismatch -> STATUS_INVALID
    assert_eq!(call_validate(9, 7, 8192, 128, &req, &obs), STATUS_INVALID);
    assert_eq!(call_validate(3, 8, 8192, 128, &req, &obs), STATUS_INVALID);

    // Source header version conflict -> STATUS_CONFLICT
    let mut conflict_obs = obs.clone();
    conflict_obs["source_version"] = json!(5);
    assert_eq!(
        call_validate(3, 7, 8192, 128, &req, &conflict_obs),
        STATUS_CONFLICT
    );

    // Lineage mismatch -> STATUS_INELIGIBLE
    let mut bad_lineage = obs.clone();
    bad_lineage["accepted"]["operation"] = json!("new_turn");
    assert_eq!(
        call_validate(3, 7, 8192, 128, &req, &bad_lineage),
        STATUS_INELIGIBLE
    );

    // Header oversize against header_bytes -> STATUS_OVERSIZE
    let mut tiny_req = req.clone();
    tiny_req["header_bytes"] = json!(16);
    assert_eq!(
        call_validate(3, 7, 8192, 128, &tiny_req, &obs),
        STATUS_OVERSIZE
    );

    // tools_pending: live writer refuses (STATUS_INELIGIBLE); dead writer with valid cost-only snapshot succeeds (STATUS_OK)
    let live_writer = crate::checkpoint_writer::capture().unwrap();
    let dead_writer = dead_writer_identity();
    let mut pend_req = req.clone();
    pend_req["header"]["phase"] = json!("tools_pending");
    pend_req["snapshot"]["tools_pending"] = json!(true);
    pend_req["source"]["header"]["writer_process"] = live_writer.clone();
    let mut pend_obs = obs.clone();
    pend_obs["source_header"]["phase"] = json!("tools_pending");
    pend_obs["source_header"]["lease"] = json!("old-tok");
    pend_obs["source_header"]["writer_process"] = live_writer;
    pend_obs["source_snapshot"] = json!({"host_fee_projection": {"wallet_user_id": ""}});
    assert_eq!(
        call_validate(3, 7, 8192, 128, &pend_req, &pend_obs),
        STATUS_INELIGIBLE
    );

    pend_req["source"]["header"]["writer_process"] = dead_writer.clone();
    pend_obs["source_header"]["writer_process"] = dead_writer;
    assert_eq!(
        call_validate(3, 7, 8192, 128, &pend_req, &pend_obs),
        STATUS_OK
    );
}

#[derive(Default)]
struct GoalSqlHost {
    runs: std::collections::BTreeMap<String, (serde_json::Value, serde_json::Value)>,
    events: std::collections::BTreeMap<(String, u64), serde_json::Value>,
    attempts: std::collections::BTreeMap<String, serde_json::Value>,
    turns: std::collections::BTreeMap<String, serde_json::Value>,
    records: std::collections::BTreeMap<String, serde_json::Value>,
    headers: std::collections::BTreeMap<String, (u64, serde_json::Value)>,
    snapshots: std::collections::BTreeMap<String, serde_json::Value>,
    wallet: Option<String>,
    ledger: std::collections::BTreeMap<(String, String, String, String), serde_json::Value>,
    settle_applied: bool,
    settle_calls: usize,
    delete_snapshot_ok: bool,
}

unsafe extern "C" fn goal_sql_callback(
    context: *mut c_void,
    request: *const u8,
    length: usize,
    output: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> u32 {
    let host = &mut *(context as *mut GoalSqlHost);
    let req: serde_json::Value =
        serde_json::from_slice(std::slice::from_raw_parts(request, length)).unwrap();
    let op = req["operation"].as_str().unwrap();
    let p = &req["payload"];
    let value: serde_json::Value = match op {
        "goal.run" => host
            .runs
            .get(p["run"].as_str().unwrap())
            .map(|(a, b)| json!([a, b]))
            .unwrap_or(serde_json::Value::Null),
        "goal.event" => host
            .events
            .get(&(
                p["run"].as_str().unwrap().into(),
                p["sequence"].as_u64().unwrap(),
            ))
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        "goal.attempt" => host
            .attempts
            .get(p["id"].as_str().unwrap())
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        "goal.turn" => host
            .turns
            .get(p["id"].as_str().unwrap())
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        "goal.record" => host
            .records
            .get(p["task"].as_str().unwrap())
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        "goal.header" => host
            .headers
            .get(p["task"].as_str().unwrap())
            .map(|(v, val)| json!({"version": v, "value": val}))
            .unwrap_or(serde_json::Value::Null),
        "goal.snapshot" => {
            let task = p["task"].as_str().unwrap();
            let ver = p["version"].as_u64().unwrap();
            if ver == 0 || host.headers.get(task).map(|(v, _)| *v) == Some(ver) {
                host.snapshots
                    .get(task)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        "goal.wallet" => host
            .wallet
            .as_ref()
            .map(|w| json!(w))
            .unwrap_or(serde_json::Value::Null),
        "goal.ledger" => host
            .ledger
            .get(&(
                p["wallet"].as_str().unwrap().into(),
                p["kind"].as_str().unwrap().into(),
                p["reference"].as_str().unwrap().into(),
                p["root"].as_str().unwrap().into(),
            ))
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        "goal.put" => {
            let task = p["task"].as_str().unwrap().to_owned();
            let ns = p["namespace"].as_str().unwrap();
            let expected = p["expected"].as_u64().unwrap();
            if ns == "header" {
                let cur = host.headers.get(&task).map_or(0, |(v, _)| *v);
                if cur != expected {
                    let resp =
                        serde_json::to_vec(&json!({"ok": false, "error": "conflict"})).unwrap();
                    std::ptr::copy_nonoverlapping(resp.as_ptr(), output, resp.len());
                    *written = resp.len();
                    return STATUS_OK;
                }
                host.headers
                    .insert(task, (expected + 1, p["value"].clone()));
            } else {
                host.snapshots.insert(task, p["value"].clone());
            }
            json!(true)
        }
        "goal.settle" => {
            host.settle_calls += 1;
            json!({"applied": host.settle_applied})
        }
        "goal.append" => {
            let run = p["run"].as_str().unwrap().to_owned();
            let cursor = p["cursor"].as_u64().unwrap();
            host.events
                .insert((run.clone(), cursor), p["value"].clone());
            if let Some((_, state)) = host.runs.get_mut(&run) {
                state["next_event_sequence"] = json!(cursor + 1);
            }
            json!(true)
        }
        "goal.delete_snapshot" => {
            if host.delete_snapshot_ok {
                host.snapshots.remove(p["task"].as_str().unwrap());
                json!(true)
            } else {
                json!(false)
            }
        }
        other => panic!("unexpected goal op: {other}"),
    };
    let resp = serde_json::to_vec(&json!({"ok": true, "value": value})).unwrap();
    assert!(resp.len() <= capacity);
    std::ptr::copy_nonoverlapping(resp.as_ptr(), output, resp.len());
    *written = resp.len();
    STATUS_OK
}

#[test]
fn goal_transaction_abi_executes_claim_idempotent_replay_and_handoff_consume() {
    use sha2::{Digest, Sha256};

    let quote = json!({
        "amounts": {
            "inputTokens": 1000, "outputTokens": 200, "totalInputTokens": 10000,
            "cacheWriteTokens": 0, "cacheReadTokens": 9000, "thinkingTokens": 0,
            "costUsd": 0.0068, "costCny": 0.0489, "inputCostUsd": 0.0025, "outputCostUsd": 0.002,
            "cacheWriteCostUsd": 0.0, "cacheReadCostUsd": 0.00225, "inputCostCny": 0.0181,
            "outputCostCny": 0.01448, "cacheWriteCostCny": 0.0, "cacheReadCostCny": 0.01629,
            "cacheSavingsUsd": 0.02025, "cacheSavingsCny": 0.14661
        },
        "price": {
            "cache_read_multiplier": 0.1, "cache_write_multiplier": 1.25, "currency": "USD",
            "input": 2.5, "margin": 0.125, "output": 10.0, "prompt_tokens": 10000, "usd_to_cny": 7.24
        },
        "credits": {"base": 6750, "cache_read": 2250, "cache_write": 0, "input": 2500, "margin": 843, "output": 2000, "total": 7593}
    });
    let snapshot = json!({
        "format": "tofu.native-agent-checkpoint/v1",
        "owner_user_id": 7, "task_id": "pending-a", "epoch": "epoch", "binding": "binding",
        "next_round": 1, "tool_calls": 1,
        "messages": [
            {"role": "user", "content": "Preserve work"},
            {"role": "assistant", "tool_calls": [{"id": "w1", "type": "function", "function": {"name": "write_file", "arguments": "{}"}}]}
        ],
        "usage": [{"prompt_tokens": 10000, "completion_tokens": 200, "cache_read_tokens": 9000}],
        "round_limit": 3, "tool_limit": 3, "no_progress_limit": 0, "failure_limit": 0,
        "tools_pending": true,
        "progress": {"codec": "sha256-token-sequence/v1", "last_calls": null, "last_world": "", "last_evidence": null, "last_failure": null, "no_progress_streak": 0, "failure_streak": 0},
        "shared_model_account": {
            "format": "tofu.native-shared-account/v1", "owner_user_id": 7, "root_task_id": "source-root",
            "actor_task_id": "pending-a", "tokens": 10200, "tool_calls": 0, "control_tool_calls": 0,
            "model_ordinal": 1, "tool_ordinal": 0, "complete": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null},
            "counter_policy": {"encoding": "cl100k_base", "output_field": "max_tokens", "wire_model": "alpha"}
        },
        "host_fee_projection": {
            "format": "tofu.native-fee-checkpoint/v1", "owner_user_id": 7, "tenant_id": "3",
            "task_id": "pending-a", "logical_model": "alpha", "provider_id": "provider-a",
            "wallet_user_id": "", "reserved_micro": 0,
            "rounds": [{"round": 1, "task_id": "pending-a", "billable_task_id": "source-root", "cost": quote}]
        }
    });
    let source_cut = json!({
        "format": "tofu.execution-account-frontier/v1", "version": 11, "reason": "detached",
        "snapshot": {
            "format": "tofu.execution-budget-snapshot/v1", "owner_user_id": 7, "root_task_id": "source-root",
            "tokens": 10200, "root_tokens": 0, "tool_calls": 0, "model_ordinal": 1, "tool_ordinal": 0,
            "complete": false, "settled": true, "usage_known": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null}
        },
        "actors": {
            "source-root": {"parent_task_id": "", "tokens": 0, "tool_calls": 0, "model_ordinal": 0, "tool_ordinal": 0},
            "pending-a": {"parent_task_id": "source-root", "tokens": 10200, "tool_calls": 0, "model_ordinal": 1, "tool_ordinal": 0}
        },
        "child_ordinal": 1, "closed_tokens": 0, "closed_tool_calls": 0, "model_requests": []
    });
    let invoice = json!({
        "format": "tofu.native-billing/v1", "task_id": "source-root", "owner_user_id": 7,
        "wallet_user_id": "wallet-7", "model": "alpha", "reserved_micro": 100000,
        "componentsMicro": {"input": 2500, "output": 2000, "cache_read": 2250, "cache_write": 0, "baseMicro": 6750, "marginMicro": 843, "totalMicro": 7593},
        "roundCount": 1
    });

    let mut host = Box::new(GoalSqlHost {
        settle_applied: false,
        delete_snapshot_ok: true,
        wallet: Some("wallet-7".into()),
        ..GoalSqlHost::default()
    });
    host.runs.insert(
        "goal_source-root".into(),
        (
            json!({"id": "goal_source-root", "owner": 7, "tenant_label": "3", "created_by": "chat_goal_mode", "orch_id": "chat-goal:conv", "input": "obj", "definition": {"same": true}}),
            json!({"status": "error", "next_event_sequence": 3, "error": {"kind": "worker_lost", "source": "orchestration.startup_recovery"}}),
        ),
    );
    host.runs.insert(
        "goal_target-root".into(),
        (
            json!({"id": "goal_target-root", "owner": 7, "tenant_label": "3", "created_by": "chat_goal_mode", "orch_id": "chat-goal:conv", "input": "obj", "definition": {"same": true}}),
            json!({"status": "running", "next_event_sequence": 0, "error": null}),
        ),
    );
    host.events.insert(
        ("goal_source-root".into(), 0),
        json!({
            "type": "execution_journal_start",
            "launch_metadata": {
                "format": "tofu.goal-execution-launch/v2", "launch_id": "l-src", "owner_user_id": 7,
                "tenant_id": "3", "run_id": "goal_source-root", "task_id": "source-root",
                "conversation_id": "conv", "objective": "obj", "attempt_id": "src-att",
                "turn_id": "src-turn", "launch": {"model": "alpha"}, "invocation_policy": {"max": 3},
                "fee_account": {"mode": "wallet", "wallet_user_id": "wallet-7", "reserved_micro": 100000}
            }
        }),
    );
    let pend_birth = json!({"user_id": 7, "conversation_id": "conv", "parent_task_id": "source-root", "child_task_id": "pending-a", "archive_scope": "invocation:7:pending-a"});
    host.events.insert(
        ("goal_source-root".into(), 1),
        json!({
            "type": "execution_effect_started", "kind": "agent", "key": "eff-a",
            "input_hash": "a".repeat(64), "invocation_id": "pending-a",
            "invocation_completion": {"format": "tofu.flow.invocation-completion/v1", "nonce": "2".repeat(32), "account_root_task_id": "source-root", "identity": pend_birth}
        }),
    );
    host.events.insert(
        ("goal_source-root".into(), 2),
        json!({"type": "execution_account_frontier", "launch_id": "l-src", "frontier": source_cut}),
    );
    host.attempts.insert(
        "src-att".into(),
        json!({"attemptId": "src-att", "taskId": "source-root", "turnId": "src-turn", "conversationId": "conv", "status": "interrupted", "config": {}}),
    );
    host.attempts.insert(
        "tgt-att".into(),
        json!({
            "attemptId": "tgt-att", "taskId": "target-root", "turnId": "tgt-turn", "conversationId": "conv",
            "status": "running", "operation": "generate",
            "commandId": format!("goal-recovery-{:x}", Sha256::digest(b"goal_source-root")),
            "config": {"_goalRecoverySourceRunId": "goal_source-root", "_goalObjective": "obj", "_turnPrincipalTenantId": "3"}
        }),
    );
    host.turns.insert("tgt-turn".into(), json!({"currentAttemptId": "tgt-att", "status": "running", "parentTurnId": "in-turn", "laneId": "lane"}));
    host.turns.insert(
        "in-turn".into(),
        json!({"actor": "virtual_user", "kind": "continuation", "parentTurnId": "src-turn"}),
    );
    host.turns.insert(
        "src-turn".into(),
        json!({"currentAttemptId": "src-att", "laneId": "lane"}),
    );
    host.records.insert(
        "pending-a".into(),
        json!({"version": 3, "value": {"task_id": "pending-a", "user_id": 7, "conv_id": "conv", "status": "running", "child_invocation": pend_birth}}),
    );
    host.headers.insert(
        "pending-a".into(),
        (
            2,
            json!({
                "format": "tofu.native-agent-journal/v1", "owner_user_id": 7, "task_id": "pending-a",
                "epoch": "epoch", "binding": "binding", "phase": "tools_pending", "lease": "old-tok",
                "lease_generation": 1, "next_round": 1, "writer_process": dead_writer_identity()
            }),
        ),
    );
    host.snapshots.insert("pending-a".into(), snapshot.clone());
    host.ledger.insert(
        (
            "wallet-7".into(),
            "reserve".into(),
            "reserve".into(),
            "source-root".into(),
        ),
        json!({"amount_micro": -100000}),
    );
    host.ledger.insert(
        (
            "wallet-7".into(),
            "native_admission".into(),
            "reserve".into(),
            "source-root".into(),
        ),
        json!({"amount_micro": 0}),
    );

    let claim_auth = json!({
        "format": "tofu.native-goal-actor-claim/v1",
        "tenant_id": "3", "source_run_id": "goal_source-root", "target_attempt_id": "tgt-att",
        "source_cursor": 3, "launch_sequence": 0, "account_sequence": 2,
        "actors": [{"event_sequence": 1, "registration_version": 3, "checkpoint_version": 2}],
        "invoice": invoice
    });
    let goal_claim_req = json!({
        "format": FORMAT, "operation": "goal_claim", "tenant_id": 3, "owner_user_id": 7,
        "header_bytes": 16384, "snapshot_bytes": 65536, "evidence_bytes": 131072,
        "authorization": claim_auth, "actors": []
    });

    let run_tx = |host: &mut GoalSqlHost, req: &serde_json::Value| -> (u32, serde_json::Value) {
        let bytes = serde_json::to_vec(req).unwrap();
        let mut out = vec![0_u8; 262_144];
        let mut len = 0;
        let st = unsafe {
            tofu_checkpoint_storage_goal_transaction(
                3,
                7,
                262_144,
                1024,
                bytes.as_ptr(),
                bytes.len(),
                Some(goal_sql_callback),
                host as *mut GoalSqlHost as *mut c_void,
                out.as_mut_ptr(),
                out.len(),
                &mut len,
            )
        };
        let val = if st == STATUS_OK {
            serde_json::from_slice(&out[..len]).unwrap()
        } else {
            serde_json::Value::Null
        };
        (st, val)
    };

    // Settlement refused by host (applied=false) -> STATUS_CONFLICT
    assert_eq!(run_tx(&mut host, &goal_claim_req).0, STATUS_CONFLICT);
    // Reset header version back to 2 (simulating SQL transaction rollback on error)
    host.headers.get_mut("pending-a").unwrap().0 = 2;
    host.headers.get_mut("pending-a").unwrap().1["phase"] = json!("tools_pending");
    host.headers.get_mut("pending-a").unwrap().1["lease"] = json!("old-tok");
    host.headers
        .get_mut("pending-a")
        .unwrap()
        .1
        .as_object_mut()
        .unwrap()
        .remove("goal_actor_claim");
    host.settle_applied = true;

    // Fresh claim succeeds -> retires header, settles wallet once, appends claim receipt
    let (st, receipt) = run_tx(&mut host, &goal_claim_req);
    assert_eq!(st, STATUS_OK);
    assert_eq!(receipt["type"], "execution_recovery_claim");
    assert_eq!(host.headers["pending-a"].0, 3);
    assert_eq!(host.headers["pending-a"].1["phase"], "terminal");
    let settle_after_first = host.settle_calls;

    // Idempotent replay of exact same claim returns identical receipt without calling goal.settle again
    let (st_replay, receipt_replay) = run_tx(&mut host, &goal_claim_req);
    assert_eq!(st_replay, STATUS_OK);
    assert_eq!(receipt_replay, receipt);
    assert_eq!(host.settle_calls, settle_after_first);

    // Prepare target run + records + wallet hold for goal_handoff (consume)
    let target_before = json!({
        "format": "tofu.execution-account-frontier/v1", "version": 2, "reason": "attached",
        "snapshot": {
            "format": "tofu.execution-budget-snapshot/v1", "owner_user_id": 7, "root_task_id": "target-root",
            "tokens": 10200, "root_tokens": 0, "tool_calls": 0, "model_ordinal": 1, "tool_ordinal": 0,
            "complete": false, "settled": true, "usage_known": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null}
        },
        "actors": {
            "target-root": {"parent_task_id": "", "tokens": 0, "tool_calls": 0, "model_ordinal": 0, "tool_ordinal": 0},
            "target-a": {"parent_task_id": "target-root", "tokens": 0, "tool_calls": 0, "model_ordinal": 0, "tool_ordinal": 0}
        },
        "child_ordinal": 1, "closed_tokens": 0, "closed_tool_calls": 0, "model_requests": [],
        "recovery": {
            "source_root_task_id": "source-root", "source_frontier_version": 11,
            "pending_actors": {"pending-a": {"parent_task_id": "source-root", "tokens": 10200, "tool_calls": 0, "model_ordinal": 1, "tool_ordinal": 0}}
        }
    });
    let target_rebound = json!({
        "format": "tofu.execution-account-frontier/v1", "version": 3, "reason": "actor_rebound",
        "snapshot": target_before["snapshot"],
        "actors": {
            "target-root": {"parent_task_id": "", "tokens": 0, "tool_calls": 0, "model_ordinal": 0, "tool_ordinal": 0},
            "target-a": {"parent_task_id": "target-root", "tokens": 10200, "tool_calls": 0, "model_ordinal": 1, "tool_ordinal": 0}
        },
        "child_ordinal": 1, "closed_tokens": 0, "closed_tool_calls": 0, "model_requests": [],
        "recovery": {"source_root_task_id": "source-root", "source_frontier_version": 11, "pending_actors": {}},
        "actor_rebinding": {"source_task_id": "pending-a", "target_task_id": "target-a"}
    });
    let tgt_birth = json!({"user_id": 7, "conversation_id": "conv", "parent_task_id": "target-root", "child_task_id": "target-a", "archive_scope": "invocation:7:target-a"});
    host.runs.get_mut("goal_target-root").unwrap().1["next_event_sequence"] = json!(2);
    host.events.insert(
        ("goal_target-root".into(), 0),
        json!({
            "type": "execution_journal_start", "parent_run_id": "goal_source-root",
            "launch_metadata": {
                "format": "tofu.goal-execution-launch/v2", "launch_id": "l-tgt", "owner_user_id": 7,
                "tenant_id": "3", "run_id": "goal_target-root", "task_id": "target-root",
                "conversation_id": "conv", "objective": "obj", "attempt_id": "tgt-att",
                "turn_id": "tgt-turn", "launch": {"model": "alpha"}, "invocation_policy": {"max": 3},
                "fee_account": {"mode": "wallet", "wallet_user_id": "wallet-7", "reserved_micro": 50000}
            }
        }),
    );
    host.events.insert(
        ("goal_target-root".into(), 1),
        json!({"type": "execution_account_frontier", "launch_id": "l-tgt", "frontier": target_before}),
    );
    host.records.insert(
        "target-a".into(),
        json!({"version": 1, "value": {"task_id": "target-a", "user_id": 7, "conv_id": "conv", "status": "registered", "child_invocation": tgt_birth}}),
    );
    host.ledger.insert(
        (
            "wallet-7".into(),
            "reserve".into(),
            "reserve".into(),
            "target-root".into(),
        ),
        json!({"amount_micro": -50000}),
    );
    host.ledger.insert(
        (
            "wallet-7".into(),
            "native_admission".into(),
            "reserve".into(),
            "target-root".into(),
        ),
        json!({"amount_micro": 0}),
    );

    // Prepare exact target_header + target_snapshot using Journal::prepare_retired_actor
    let writer_now = crate::checkpoint_writer::capture();
    let mut target_hdr = host.headers["pending-a"].1.clone();
    target_hdr
        .as_object_mut()
        .unwrap()
        .remove("goal_actor_claim");
    target_hdr["task_id"] = json!("target-a");
    target_hdr["phase"] = json!("tools_pending");
    target_hdr["lease"] = json!("new-tok");
    target_hdr["lease_generation"] = json!(1);
    if let Some(w) = writer_now {
        target_hdr["writer_process"] = w;
    }
    let mut target_snap = snapshot.clone();
    target_snap["task_id"] = json!("target-a");
    target_snap["shared_model_account"]["root_task_id"] = json!("target-root");
    target_snap["shared_model_account"]["actor_task_id"] = json!("target-a");
    target_snap["host_fee_projection"]["task_id"] = json!("target-a");

    let handoff_auth = json!({
        "format": "tofu.native-goal-actor-handoff/v1",
        "claim_request": claim_auth,
        "target_launch_sequence": 0,
        "target_account_sequence": 1,
        "target_cursor": 2,
        "target_reserved_micro": 50000,
        "actors": [{"source_task_id": "pending-a", "target_task_id": "target-a", "target_registration_version": 1}],
        "account_frontiers": [target_rebound]
    });
    let goal_handoff_req = json!({
        "format": FORMAT, "operation": "goal_handoff", "tenant_id": 3, "owner_user_id": 7,
        "header_bytes": 16384, "snapshot_bytes": 65536, "evidence_bytes": 131072,
        "authorization": handoff_auth,
        "actors": [{
            "source_task_id": "pending-a",
            "source_root_task_id": "source-root",
            "target_root_task_id": "target-root",
            "source_version": 3,
            "source_header": host.headers["pending-a"].1,
            "target_header": target_hdr,
            "target_snapshot": target_snap
        }]
    });

    // Execute goal_handoff -> creates target-a, retires source snapshot, appends rebound frontier & consumed receipt
    let (st_h, val_h) = run_tx(&mut host, &goal_handoff_req);
    assert_eq!(st_h, STATUS_OK);
    assert_eq!(val_h, json!({}));
    assert_eq!(host.headers["pending-a"].0, 4);
    assert_eq!(
        host.headers["pending-a"].1["goal_actor_handoff"]["target_task_id"],
        "target-a"
    );
    assert!(!host.snapshots.contains_key("pending-a"));
    assert_eq!(host.headers["target-a"].0, 1);
    assert!(host.snapshots.contains_key("target-a"));
    assert_eq!(
        host.events[&("goal_target-root".into(), 3)]["type"],
        "execution_recovery_consumed"
    );

    // Re-running goal_handoff fails because target run already contains execution_recovery_consumed -> STATUS_INVALID
    assert_eq!(run_tx(&mut host, &goal_handoff_req).0, STATUS_INVALID);
}
