//! Behavioral contracts for human-gate continuation preparation and
//! approve-wait expiry — the resume boundary the front-host orchestrations
//! routes drive when an owner answers (or fails to answer) a gate card.

use serde_json::{json, Value};
use tofu_orchestration::{engine_runtime, recovery_runtime};

fn gated_definition(mode: Option<&str>) -> Value {
    let mut human = json!({"id": "gate", "type": "control", "kind": "human",
                           "params": {"prompt": "Proceed?"}});
    if let Some(mode) = mode {
        human["params"]["mode"] = json!(mode);
    }
    json!({
        "name": "Gated flow",
        "nodes": [
            {"id": "start", "type": "control", "kind": "start", "params": {"seed": "seed text"}},
            {"id": "before", "type": "control", "kind": "branch", "params": {"classifier": "router"}},
            human,
            {"id": "after", "type": "control", "kind": "branch", "params": {"classifier": "router"}},
            {"id": "stop", "type": "control", "kind": "stop"}
        ],
        "edges": [
            {"from": "start", "to": "before"},
            {"from": "before", "to": "gate"},
            {"from": "gate", "to": "after"},
            {"from": "after", "to": "stop"}
        ]
    })
}

#[test]
fn human_gate_continuation_splits_branch_events_around_the_gate() {
    let flow = engine_runtime::prepare_human_gate_continuation(
        &gated_definition(Some("approve")),
        "owner input",
    )
    .expect("approve gate prepares");
    assert_eq!(flow.node["id"], "gate");
    assert_eq!(
        flow.before_gate().len(),
        1,
        "branch before the gate stays before"
    );
    assert_eq!(
        flow.after_gate().len(),
        1,
        "branch after the gate stays after"
    );
    assert!(flow.has_branches());
    assert_eq!(flow.opening_event_count(), 5 + flow.before_gate().len());
    // Context is the flow start context (explicit owner input overrides seed).
    assert_eq!(flow.context, "owner input");

    // Opening events: begin pair, flow start, before-gate branches, the
    // human effect start, and finally the human request itself.
    let expected_opening = flow.opening_event_count();
    let opening = flow
        .open("run-1", "owner input", 1_700_000_000.0)
        .expect("opens");
    assert_eq!(opening.events.len(), expected_opening);
    assert!(opening.first_edge_branch);
    assert_eq!(opening.events.last().unwrap()["type"], "human_request");
    let entered = &opening.events[opening.events.len() - 2];
    assert_eq!(entered["type"], "execution_effect_started");
    assert_eq!(entered["kind"], "human");
    // Deterministic identity: same definition+input, same effect key/digest.
    let again = engine_runtime::prepare_human_gate_continuation(
        &gated_definition(Some("approve")),
        "owner input",
    )
    .unwrap();
    let (key_a, digest_a) = {
        let f = engine_runtime::prepare_human_gate_continuation(
            &gated_definition(Some("approve")),
            "owner input",
        )
        .unwrap();
        f.effect_identity()
    };
    let (key_b, digest_b) = again.effect_identity();
    assert_eq!((key_a, digest_a), (key_b, digest_b));
}

#[test]
fn human_gate_modes_and_refusals_are_exact() {
    // input mode is a continuation gate too; missing mode resolves the
    // spec default (approve). notify/other modes need the resident path.
    let input_flow =
        engine_runtime::prepare_human_gate_continuation(&gated_definition(Some("input")), "")
            .expect("input mode prepares a human gate continuation");
    assert_eq!(input_flow.node["id"], "gate");
    assert_eq!(
        tofu_orchestration::specs::resolve_node_runtime_param(&input_flow.node, "mode"),
        json!("input")
    );
    assert_eq!(input_flow.context, "seed text");

    let default_flow = engine_runtime::prepare_human_gate_continuation(&gated_definition(None), "")
        .expect("omitted mode defaults to approve continuation");
    assert_eq!(default_flow.node["id"], "gate");
    assert_eq!(
        tofu_orchestration::specs::resolve_node_runtime_param(&default_flow.node, "mode"),
        json!("approve")
    );
    assert_eq!(default_flow.context, "seed text");

    // A supported-but-different mode (notify) defers to the resident
    // executor; a nonsense mode is rejected even earlier, at definition
    // validation. Both are refusals — only the layer differs.
    let notify =
        engine_runtime::prepare_human_gate_continuation(&gated_definition(Some("notify")), "");
    assert!(
        matches!(
            notify,
            Err(engine_runtime::ControlFlowRunError::RequiresResidentExecutor)
        ),
        "notify must defer to resident"
    );
    let Err(engine_runtime::ControlFlowRunError::InvalidDefinition(bogus_inspection)) =
        engine_runtime::prepare_human_gate_continuation(&gated_definition(Some("bogus")), "")
    else {
        panic!("bogus mode must fail definition validation with InvalidDefinition");
    };
    assert_eq!(bogus_inspection["ok"], json!(false));
    let bogus_diags = bogus_inspection["diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert!(
        bogus_diags.iter().any(|d| {
            d["severity"] == json!("error")
                && d["code"] == json!("field.choice")
                && d["path"] == json!("/nodes/2/params/mode")
        }),
        "expected field.choice error at /nodes/2/params/mode, got {bogus_diags:?}"
    );
    // No human node at all: not a gate continuation.
    let plain = json!({
        "name": "Plain",
        "nodes": [
            {"id": "start", "type": "control", "kind": "start", "params": {"seed": "s"}},
            {"id": "stop", "type": "control", "kind": "stop"}
        ],
        "edges": [{"from": "start", "to": "stop"}]
    });
    assert!(matches!(
        engine_runtime::prepare_human_gate_continuation(&plain, ""),
        Err(engine_runtime::ControlFlowRunError::RequiresResidentExecutor)
    ));
    // Subflow-bearing definitions always defer to the resident executor.
    let mut with_subflow = gated_definition(Some("approve"));
    with_subflow["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "sub", "type": "subflow"}));
    assert!(matches!(
        engine_runtime::prepare_human_gate_continuation(&with_subflow, ""),
        Err(engine_runtime::ControlFlowRunError::RequiresResidentExecutor)
    ));
    // A second human gate cannot be prepared as one continuation.
    let mut two_gates = gated_definition(Some("approve"));
    two_gates["nodes"].as_array_mut().unwrap().insert(
        3,
        json!({"id": "gate2", "type": "control", "kind": "human", "params": {"mode": "approve"}}),
    );
    two_gates["edges"] = json!([
        {"from": "start", "to": "before"},
        {"from": "before", "to": "gate"},
        {"from": "gate", "to": "gate2"},
        {"from": "gate2", "to": "after"},
        {"from": "after", "to": "stop"}
    ]);
    assert!(matches!(
        engine_runtime::prepare_human_gate_continuation(&two_gates, ""),
        Err(engine_runtime::ControlFlowRunError::RequiresResidentExecutor)
    ));
    // Missing nodes array and null definitions defer to resident refusal, never panic.
    assert!(matches!(
        engine_runtime::prepare_human_gate_continuation(&json!({"name": "x"}), ""),
        Err(engine_runtime::ControlFlowRunError::RequiresResidentExecutor)
    ));
    assert!(matches!(
        engine_runtime::prepare_human_gate_continuation(&Value::Null, ""),
        Err(engine_runtime::ControlFlowRunError::RequiresResidentExecutor)
    ));
}

fn wait_event(mode: &str, expires_at: f64) -> Value {
    json!({
        "type": "human_request", "mode": mode, "request_id": "req-1", "node_id": "gate",
        "continuation": {"expires_at": expires_at},
    })
}

#[test]
fn expire_wait_claims_only_overdue_approve_waits() {
    // Before deadline: noop. At deadline: claim (inclusive boundary).
    assert_eq!(
        recovery_runtime::plan_expire_wait(&wait_event("approve", 100.0), 99.9),
        json!({"action": "noop"})
    );
    let claimed = recovery_runtime::plan_expire_wait(&wait_event("approve", 100.0), 100.0);
    assert_eq!(claimed["action"], "claim_and_update");
    assert_eq!(claimed["event"]["type"], "human_resolved");
    assert_eq!(claimed["event"]["resolution"], "cancelled");
    assert_eq!(claimed["event"]["continuation_expired"], json!(true));
    assert_eq!(claimed["event"]["request_id"], "req-1");
    assert_eq!(claimed["event"]["node_id"], "gate");
    assert_eq!(claimed["event"]["mode"], "approve");
    // Input-mode waits never auto-cancel; missing/zero deadlines never fire.
    assert_eq!(
        recovery_runtime::plan_expire_wait(&wait_event("input", 100.0), 999.0),
        json!({"action": "noop"})
    );
    assert_eq!(
        recovery_runtime::plan_expire_wait(&wait_event("approve", 0.0), 999.0),
        json!({"action": "noop"})
    );
    let no_deadline = json!({"type": "human_request", "mode": "approve", "request_id": "r"});
    assert_eq!(
        recovery_runtime::plan_expire_wait(&no_deadline, 999.0),
        json!({"action": "noop"})
    );
    // Non-human events and malformed records are noops, never panics.
    assert_eq!(
        recovery_runtime::plan_expire_wait(&json!({"type": "flow_start"}), 999.0),
        json!({"action": "noop"})
    );
    assert_eq!(
        recovery_runtime::plan_expire_wait(&Value::Null, 999.0),
        json!({"action": "noop"})
    );
    assert_eq!(
        recovery_runtime::plan_expire_wait(&json!("junk"), 999.0),
        json!({"action": "noop"})
    );
    // Already-expired continuations degrade to update-only (replay-safe).
    let mut expired = wait_event("approve", 100.0);
    expired["continuation_expired"] = json!(true);
    assert_eq!(
        recovery_runtime::plan_expire_wait(&expired, 50.0),
        json!({"action": "update_only"})
    );
    // Missing identity fields propagate as nulls rather than dropping the claim.
    let anonymous = json!({
        "type": "human_request", "mode": "approve",
        "continuation": {"expires_at": 10.0},
    });
    let claimed = recovery_runtime::plan_expire_wait(&anonymous, 11.0);
    assert_eq!(claimed["action"], "claim_and_update");
    assert_eq!(claimed["event"]["request_id"], Value::Null);
    assert_eq!(claimed["event"]["node_id"], Value::Null);
}
