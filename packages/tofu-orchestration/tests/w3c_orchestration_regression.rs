use std::collections::BTreeSet;

use serde_json::{json, Value};
use tofu_orchestration::{graph, journal, recovery_runtime, runtime_state, specs, validation};

#[test]
fn subflow_rejects_dual_ref_and_definition_tracks_recursive_refs_and_bounds_canonicalization() {
    // 1. Specifying both `ref` and `definition` MUST fail validation even with a dummy ref.
    let dual = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Dual Subflow",
        "nodes": [
            {"id": "s", "type": "control", "kind": "start"},
            {
                "id": "sub",
                "type": "subflow",
                "params": {
                    "ref": "dummy-ref",
                    "definition": {
                        "schema": specs::SCHEMA_ID,
                        "name": "",
                        "nodes": [],
                        "edges": []
                    }
                }
            },
            {"id": "e", "type": "control", "kind": "stop"}
        ],
        "edges": [
            {"from": "s", "to": "sub"},
            {"from": "sub", "to": "e"}
        ]
    });
    let verdict = validation::validate_definition(&dual, 0, &BTreeSet::new());
    assert_eq!(verdict["ok"], json!(false));
    let diags = verdict["diagnostics"].as_array().unwrap();
    assert!(
        diags
            .iter()
            .any(|d| d["code"] == "subflow.source.ambiguous"),
        "expected subflow.source.ambiguous in {diags:?}"
    );

    // 2. Recursive ref pointing to ancestor definition's own `id` triggers `subflow.ref.recursive`.
    let recursive = json!({
        "id": "flow-root",
        "schema": specs::SCHEMA_ID,
        "name": "Recursive Flow",
        "nodes": [
            {"id": "s", "type": "control", "kind": "start"},
            {"id": "sub", "type": "subflow", "params": {"ref": "flow-root"}},
            {"id": "e", "type": "control", "kind": "stop"}
        ],
        "edges": [
            {"from": "s", "to": "sub"},
            {"from": "sub", "to": "e"}
        ]
    });
    let rec_verdict = validation::validate_definition(&recursive, 0, &BTreeSet::new());
    assert_eq!(rec_verdict["ok"], json!(false));
    assert!(
        rec_verdict["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "subflow.ref.recursive"),
        "expected subflow.ref.recursive in {rec_verdict:?}"
    );

    // 3. Deeply nested subflow canonicalization is bounded and never overflows the stack.
    let mut deep = json!({
        "schema": specs::SCHEMA_ID,
        "name": "leaf",
        "nodes": [],
        "edges": []
    });
    for i in 0..40 {
        deep = json!({
            "schema": specs::SCHEMA_ID,
            "name": format!("lvl-{i}"),
            "nodes": [{"id": "sub", "type": "subflow", "params": {"definition": deep}}],
            "edges": []
        });
    }
    let canon = specs::canonicalize_definition_field_values(&deep);
    assert!(canon.is_object());
}

#[test]
fn replan_preserves_tools_and_model_override_and_nested_loops_preserve_body_vs_exit() {
    // 1. Replan must preserve `tools`, `model_override`, and `io` so tool-free planners cannot escalate.
    let planner = json!({
        "id": "plan",
        "type": "role",
        "role": "planner",
        "params": {
            "objective": "Make a plan",
            "tier": "light",
            "tools": [],
            "model_override": "cheap-model",
            "io": {"inputs": [{"name": "spec", "from": "start"}]}
        }
    });
    let (replanned, _) =
        runtime_state::build_replan_payload(&planner, "ctx", Some("gap"), "done", 1);
    assert_eq!(replanned["params"]["tools"], json!([]));
    assert_eq!(replanned["params"]["model_override"], json!("cheap-model"));
    assert_eq!(
        replanned["params"]["io"],
        json!({"inputs": [{"name": "spec", "from": "start"}]})
    );

    // 2. Nested loop: outer -> inner -> inner_body -> inner; inner -> after_inner -> outer; outer -> stop.
    // Even if `after_inner` appears FIRST in `inner`'s outgoing edges, `loop_parts("inner")`
    // MUST still classify `inner_body` as body and `after_inner` as exit!
    let defn = json!({
        "nodes": [
            {"id": "start", "type": "control", "kind": "start"},
            {"id": "outer", "type": "control", "kind": "loop"},
            {"id": "inner", "type": "control", "kind": "loop"},
            {"id": "inner_body", "type": "role", "role": "worker"},
            {"id": "after_inner", "type": "role", "role": "reviewer"},
            {"id": "stop", "type": "control", "kind": "stop"}
        ],
        "edges": [
            {"from": "start", "to": "outer"},
            {"from": "outer", "to": "inner"},
            {"from": "outer", "to": "stop"},
            {"from": "inner", "to": "after_inner"},
            {"from": "inner", "to": "inner_body"},
            {"from": "inner_body", "to": "inner"},
            {"from": "after_inner", "to": "outer"}
        ]
    });
    let nodes_map = defn["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| (n["id"].as_str().unwrap().to_owned(), n.clone()))
        .collect();
    let nav = graph::GraphNavigator::from_edges(nodes_map, defn["edges"].as_array().unwrap());
    let (inner_body, inner_exit) = nav.loop_parts("inner");
    assert_eq!(inner_body.as_deref(), Some("inner_body"));
    assert_eq!(inner_exit.as_deref(), Some("after_inner"));

    // 3. Parallel inside a loop retains hop-2+ branch verifier nodes in verdict race detection.
    let par_in_loop = json!({
        "nodes": [
            {"id": "start", "type": "control", "kind": "start"},
            {"id": "lp", "type": "control", "kind": "loop"},
            {"id": "par", "type": "control", "kind": "parallel"},
            {"id": "b1_a", "type": "role", "role": "worker"},
            {"id": "b1_rev", "type": "role", "role": "reviewer"},
            {"id": "b2_a", "type": "role", "role": "worker"},
            {"id": "join", "type": "control", "kind": "barrier"},
            {"id": "stop", "type": "control", "kind": "stop"}
        ],
        "edges": [
            {"from": "start", "to": "lp"},
            {"from": "lp", "to": "par"},
            {"from": "lp", "to": "stop"},
            {"from": "par", "to": "b1_a"},
            {"from": "par", "to": "b2_a"},
            {"from": "b1_a", "to": "b1_rev"},
            {"from": "b1_rev", "to": "join"},
            {"from": "b2_a", "to": "join"},
            {"from": "join", "to": "lp"}
        ]
    });
    let nodes = par_in_loop["nodes"].as_array().unwrap();
    let edges = par_in_loop["edges"].as_array().unwrap();
    let id_to_node = nodes
        .iter()
        .map(|n| (n["id"].as_str().unwrap().to_owned(), n.clone()))
        .collect();
    let issues = validation::parallel_verdict_channel_issues(nodes, edges, &id_to_node);
    assert!(
        issues
            .iter()
            .any(|i| i["message"].as_str().unwrap_or("").contains("b1_rev")),
        "expected hop-2 verifier b1_rev to be caught inside loop-enclosed parallel: {issues:?}"
    );
}

#[test]
fn journal_started_rejects_injected_fields_and_frontier_rejects_corrupt_counters() {
    // 1. Corrupt non-integer frontier counter returns Err instead of silently coercing to 0.
    let corrupt = vec![json!({
        "complete": true,
        "settled": true,
        "tokens": "not-an-int",
        "tool_calls": 1,
        "model_ordinal": 1,
        "tool_ordinal": 1
    })];
    assert!(journal::select_recovery_account_frontier(&corrupt, None, false, true).is_err());

    // 2. execution_effect_started cannot inject un-prepared invocation_id.
    let defn = json!({"schema": specs::SCHEMA_ID, "name": "f", "nodes": [], "edges": []});
    let dfp = journal::fingerprint(&defn);
    let ifp = journal::fingerprint(&json!("seed"));
    let seg = vec![
        json!({
            "type": "execution_journal_start",
            "version": journal::JOURNAL_VERSION,
            "definition_hash": dfp,
            "input_hash": ifp,
        }),
        json!({
            "type": "execution_journal_ready",
            "seed_count": 0,
            "seed_hash": journal::fingerprint(&json!({})),
        }),
        json!({
            "type": "execution_effect_prepared",
            "key": "k1",
            "kind": "agent",
            "input_hash": "a".repeat(64)
        }),
        json!({
            "type": "execution_effect_started",
            "key": "k1",
            "kind": "agent",
            "input_hash": "a".repeat(64),
            "invocation_id": "injected-conv-1",
            "invocation_completion": {
                "conversation_id": "injected-conv-1",
                "task_id": "t1",
                "idempotency_key": "idem-1"
            }
        }),
    ];
    let err = journal::read_journal_segment(&seg, &defn, "seed", None).unwrap_err();
    assert!(
        err.contains("changed its preparation"),
        "expected preparation mismatch error, got: {err}"
    );

    // 3. Expired human-approval request rejects late approval without mutating context or answer.
    let node = json!({"id": "g", "name": "Gate", "params": {"mode": "approve", "timeout_sec": 10}});
    let req = recovery_runtime::build_human_request("r1", "k1", &node, "orig", "dig", 100.0);
    let rid = req["request_id"].as_str().unwrap();
    let res = recovery_runtime::plan_continuation_resolution(
        rid,
        &json!(true),
        "approve",
        "paused",
        std::slice::from_ref(&req),
        200.0,
        "deadbeef",
    );
    assert_eq!(res["action"], json!("return"));
    assert_eq!(res["value"], json!(false));
    assert_eq!(res["expired"], json!(true));
    let sys_expire = recovery_runtime::plan_continuation_resolution(
        rid,
        &Value::Null,
        "approve",
        "paused",
        std::slice::from_ref(&req),
        200.0,
        "deadbeef",
    );
    assert_eq!(sys_expire["action"], json!("claim"));
    assert_eq!(sys_expire["record"]["result"]["context"], json!("orig"));
    assert_eq!(sys_expire["claim"]["decision_answer"], Value::Null);
}
