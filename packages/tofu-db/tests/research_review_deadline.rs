//! A queued Research review must check the budget when its intent is committed.

#![cfg(all(target_os = "linux", feature = "native-runtime-checkpoints"))]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::process::Command;
use tofu_contracts::research_discovery::{BUDGETS, JOURNAL, OWNERS, RUNS};
use tofu_contracts::research_review_dispatch::protocol;
use tofu_db::authority::AuthorityDatabase;
use tofu_db::generated_storage_operations::STORAGE_SCHEMA_VERSION;
use tofu_db::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
use tofu_db::semantic::{admit_request, AuthenticatedScope};
use tofu_db::semantic_executor::{execute_admitted_request, SemanticExecutionError};

fn digest(value: &Value) -> String {
    let mut value = value.clone();
    value.sort_all_objects();
    format!("{:x}", Sha256::digest(serde_json::to_vec(&value).unwrap()))
}

#[test]
fn a_queued_review_uses_current_budget_deadline_when_writing_its_intent() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut execute = |operation: &str, payload: Value, command_id: Option<&str>| {
        let request = Request {
            correlation_id: [3; 16],
            deadline_unix_ms: 10_000_000_000,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: command_id.map(str::to_owned),
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: operation.into(),
            payload: serde_json::to_vec(&payload).unwrap(),
        };
        // The authority begins processing a queued command with the timestamp
        // captured before the retained absolute budget deadline.
        let request_time_ms = 1_000;
        let admitted = admit_request(
            &request,
            NegotiatedProtocol {
                protocol_version: PROTOCOL_VERSION,
                schema_id: STORAGE_SCHEMA_VERSION,
            },
            AuthenticatedScope {
                owner_id: request.owner_id,
                tenant_id: request.tenant_id,
            },
            request_time_ms,
        )
        .unwrap();
        execute_admitted_request(&mut database, admitted, request_time_ms)
            .map(|response| serde_json::from_slice::<Value>(&response).unwrap())
    };
    let mut put = |namespace, key: &str, value| {
        execute(
            "record.put",
            json!({"namespace":namespace,"key":key,"value":value,"expected_version":0}),
            Some(&format!("{namespace}:{key}")),
        )
        .unwrap()
    };
    let task = "review-deadline";
    let run_key = format!("11:{task}");
    let budget_key = format!("11:{:x}", Sha256::digest(task));
    let mut run = json!({"created_at":1,"direction":"Fixture","lang":"en",
        "request":{"model":"fixture"},"task_id":task});
    let budget = json!({"schema_version":1,"owner_user_id":11,"task_id":task,
        "source_identity_sha256":digest(&run),
        "execution_limits":{"max_tokens":100,"max_tool_calls":null,"deadline":2.0}});
    let binding = digest(&budget);
    run["schema_version"] = json!(1);
    run["status"] = json!("running");
    run["research_progress"] =
        json!({"schema_version":1,"run_id":task,"stage":"ideate","activity":"stage_done"});
    run["checkpoint"] = json!({"version":1,"stages":{},"evaluation_plan_v1":{
        "model":"fixture","primary_judges":1,"budget_binding_digest":binding,"previous_attempt_ordinal":1
    }});
    for (stage, version, contract) in [
        (
            "harvest",
            "",
            "4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
        ),
        (
            "survey",
            "comparison-matrix-v2",
            "cfde6c54c3300102fad97c6692451b755abae01fa83d711d8ee8055507bde293",
        ),
        (
            "ideate",
            "causal-mechanism-v2",
            "dda6f4b361ec5555fca218fd0444b7e1a55d12aae2748ea337006b8464543437",
        ),
    ] {
        run["checkpoint"]["stages"][stage] = json!({"ok":true,"checkpoint_version":version,
            "checkpoint_contract":contract,"artifact":{"usage":{"total_tokens":0}}});
    }
    put(RUNS, &run_key, run.clone());
    put(BUDGETS, &budget_key, budget);
    let mut writer = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = writer.id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let start = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap();
    let kernel = tofu_runtime::checkpoint_writer::capture().unwrap();
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    writer.kill().unwrap();
    writer.wait().unwrap();
    let process = json!({"host":host.trim(),"boot":kernel["boot_id"],"pid":pid,
        "pid_namespace":kernel["pid_namespace"].to_string(),"started":start});
    assert!(tofu_runtime::checkpoint_writer::legacy_research_writer_quiescent(&process).unwrap());
    put(
        OWNERS,
        &budget_key,
        json!({"schema_version":1,"binding_sha256":binding,
        "replay_allowed":false,"process":process,"nonce":"11111111111111111111111111111111"}),
    );
    for (phase, key_phase, complete) in [
        ("dispatch_intent", "dispatch_intent", false),
        ("settled", "terminal", true),
    ] {
        put(
            JOURNAL,
            &format!("{budget_key}-{:020}-{key_phase}", 1),
            json!({
                "schema_version":1,"binding_sha256":binding,"producer_id":"22222222222222222222222222222222",
                "attempt_ordinal":1,"attempt_task_id":"previous","phase":phase,"usage_complete":complete,
                "reserved_tokens":10,"reported_tokens":0,"account_observed_tokens":0
            }),
        );
    }
    let result = execute(
        "record.put",
        json!({
            "namespace":RUNS,"key":run_key,"expected_version":protocol(),"research_review":{
                "version":1,"producer_id":"33333333333333333333333333333333","transition":{"reserve":{
                    "slot":1,"request_digest":"a".repeat(64),"nonce":"44444444444444444444444444444444","reserved_tokens":20
                }}
            }
        }),
        Some("expired-review"),
    );
    assert!(
        matches!(result, Err(SemanticExecutionError::Conflict)),
        "{result:?}"
    );
    let saved = execute("record.get", json!({"namespace":RUNS,"key":run_key}), None).unwrap();
    assert_eq!(saved["version"], 1);
    assert_eq!(saved["value"], run);
    let intent = execute(
        "record.get",
        json!({"namespace":JOURNAL,
        "key":format!("{budget_key}-{:020}-dispatch_intent",2)}),
        None,
    )
    .unwrap();
    assert!(intent.is_null());
}
