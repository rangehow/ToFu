//! Comprehensive pure-Rust integration tests for `tofu_orchestration`.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use tofu_orchestration::{
    adoption, chat_projection, contracts, engine_runtime, events, graph, io_plane, journal,
    lifecycle, recovery_runtime, rpc, runtime_state, specs, usage_accounting, validation,
};

#[test]
fn control_flow_executes_and_builds_durable_replay_evidence() {
    let definition = json!({
        "name":"Native control flow",
        "nodes":[
            {"id":"start","type":"control","kind":"start","params":{"seed":"seed text"}},
            {"id":"barrier","type":"control","kind":"barrier"},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"barrier"},{"from":"barrier","to":"stop"}]
    });
    let input = "operator input";
    let run = engine_runtime::execute_control_flow(&definition, input).unwrap();
    assert_eq!(run.inspection["ok"], true);
    assert_eq!(run.result["final"], input);
    assert_eq!(run.result["agents_run"], 0);
    assert_eq!(run.result["status"], "completed");
    assert_eq!(run.events[0]["type"], "flow_start");
    assert_eq!(run.events[1]["type"], "flow_complete");
    assert_eq!(run.events[1]["outcome"], run.result["outcome"]);
    assert_eq!(run.events[1]["lifecycle_status"], "done");

    let journal =
        recovery_runtime::build_begin_events(&run.definition, input, &Map::new(), "", false, None);
    assert_eq!(
        journal[0]["definition_hash"],
        journal::fingerprint(&run.definition)
    );
    assert_eq!(
        journal[0]["input_hash"],
        journal::fingerprint(&json!(input))
    );
    assert_eq!(journal[1]["seed_count"], 0);

    let seeded = engine_runtime::execute_control_flow(&definition, "").unwrap();
    assert_eq!(seeded.result["final"], "seed text");
}

#[test]
fn control_flow_refuses_effects_and_incomplete_graphs() {
    use engine_runtime::ControlFlowRunError;

    let role = specs::build_autopilot_definition("Autopilot", 2, "worker", "standard", "standard");
    assert!(matches!(
        engine_runtime::execute_control_flow(&role, ""),
        Err(ControlFlowRunError::RequiresResidentExecutor)
    ));

    let mut flow = json!({
        "name":"Incomplete run",
        "nodes":[
            {"id":"start","type":"control","kind":"start"},
            {"id":"stop","type":"control","kind":"stop"},
            {"id":"other","type":"control","kind":"barrier"}
        ],
        "edges":[{"from":"start","to":"stop"}]
    });
    assert!(matches!(
        engine_runtime::execute_control_flow(&flow, ""),
        Err(ControlFlowRunError::RequiresResidentExecutor)
    ));
    flow["edges"] = json!([{"from":"start","to":"missing"}]);
    let Err(ControlFlowRunError::InvalidDefinition(inspection)) =
        engine_runtime::execute_control_flow(&flow, "")
    else {
        panic!("expected graph validation diagnostics");
    };
    assert_eq!(inspection["ok"], false);
    assert!(!inspection["diagnostics"].as_array().unwrap().is_empty());
}

#[test]
fn native_control_flow_executes_inline_subflows_and_preserves_the_definition() {
    let child = json!({
        "name": "Inline child",
        "nodes": [
            {"id":"inner-start","type":"control","kind":"start","params":{"seed":"child seed"}},
            {"id":"inner-wait","type":"control","kind":"barrier"},
            {"id":"inner-stop","type":"control","kind":"stop"}
        ],
        "edges": [
            {"from":"inner-start","to":"inner-wait"},
            {"from":"inner-wait","to":"inner-stop"}
        ]
    });
    let mut flow = json!({
        "name": "Inline parent",
        "nodes": [
            {"id":"start","type":"control","kind":"start"},
            {"id":"child","type":"subflow","params":{"scope":"inline","definition":child}},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges": [{"from":"start","to":"child"},{"from":"child","to":"stop"}]
    });
    let run = engine_runtime::execute_control_flow(&flow, "parent input").unwrap();
    assert_eq!(run.result["final"], "parent input");
    assert_eq!(run.result["agents_run"], 0);
    assert_eq!(run.definition["nodes"][1]["type"], "subflow");

    let inner = &mut flow["nodes"][1]["params"]["definition"];
    inner["nodes"].as_array_mut().unwrap().remove(1);
    inner["edges"] = json!([{"from":"inner-start","to":"inner-stop"}]);
    let run = engine_runtime::execute_control_flow(&flow, "parent input").unwrap();
    assert_eq!(run.result["final"], "parent input");

    let inner = &mut flow["nodes"][1]["params"]["definition"];
    inner["nodes"].as_array_mut().unwrap().push(
        json!({"id":"worker","type":"role","role":"worker"}),
    );
    inner["edges"] = json!([
        {"from":"inner-start","to":"worker"},
        {"from":"worker","to":"inner-stop"}
    ]);
    assert!(matches!(
        engine_runtime::execute_control_flow(&flow, "parent input"),
        Err(engine_runtime::ControlFlowRunError::RequiresResidentExecutor)
    ));
}

#[test]
fn tool_free_role_plan_resolves_the_authored_model_and_preserves_seed_and_objective() {
    let role = json!({
        "id":"summarize","type":"role","role":"general",
        "params":{"objective":"Summarize the draft","model_override":"gpt-4.1","tools":[]}
    });
    let definition = json!({
        "name":"Summarize a draft",
        "nodes":[
            {"id":"start","type":"control","kind":"start","params":{"seed":"Seed draft"}},
            role,
            {"id":"checkpoint","type":"control","kind":"barrier"},
            {"id":"stop","type":"control","kind":"stop"}
        ],
        "edges":[{"from":"start","to":"summarize"},{"from":"summarize","to":"checkpoint"},
            {"from":"checkpoint","to":"stop"}]
    });
    let plan = engine_runtime::plan_text_role_flow(&definition, "Owner's draft").unwrap();
    assert_eq!(plan.inspection["ok"], true);
    assert_eq!(plan.definition["nodes"][1]["id"], "summarize");
    assert_eq!(plan.node["id"], "summarize");
    assert_eq!(plan.model_route["resolved_model"], "gpt-4.1");
    assert_eq!(plan.model_route["kind"], "selected");
    assert_eq!(plan.objective, "Summarize the draft");
    assert_eq!(plan.input_context, "Owner's draft");
    assert_eq!(plan.start_event["type"], "flow_start");
    assert_eq!(
        engine_runtime::plan_text_role_flow(&definition, "").unwrap().input_context,
        "Seed draft"
    );
    assert!(matches!(
        engine_runtime::execute_control_flow(&definition, "Owner's draft"),
        Err(engine_runtime::ControlFlowRunError::RequiresResidentExecutor)
    ));

    let refusal = |flow| assert!(matches!(
        engine_runtime::plan_text_role_flow(&flow, "Owner's draft"),
        Err(engine_runtime::ControlFlowRunError::RequiresResidentExecutor)
    ));
    for (field, value) in [
        ("tools", json!(null)),
        ("tools", json!(["write_file"])),
        ("model_override", json!(null)),
        ("isolation", json!("shared-context")),
        ("emits", json!("user")),
    ] {
        let mut unsupported = definition.clone();
        unsupported["nodes"][1]["params"][field] = value;
        refusal(unsupported);
    }
    let mut verifier = definition.clone();
    verifier["nodes"][1]["role"] = json!("reviewer");
    refusal(verifier);
    let mut two_roles = definition;
    two_roles["nodes"][2] = role;
    two_roles["nodes"][2]["id"] = json!("checkpoint");
    refusal(two_roles);
}

#[test]
fn linear_role_chain_uses_committed_predecessor_outputs_in_graph_order() {
    let definition = json!({
        "name":"Draft and polish",
        "nodes":[
            {"id":"stop","type":"control","kind":"stop"},
            {"id":"polish","type":"role","role":"general","params":{
                "objective":"Polish the draft","model_override":"gpt-4.1","tools":[],
                "io":{"inputs":[{"name":"draft","type":"text","from":"draft.text"}]}
            }},
            {"id":"start","type":"control","kind":"start","params":{"seed":"Seed draft"}},
            {"id":"draft","type":"role","role":"general","params":{
                "objective":"Write a draft","model_override":"gpt-4.1","tools":[]
            }}
        ],
        "edges":[{"from":"draft","to":"polish"},{"from":"polish","to":"stop"},
            {"from":"start","to":"draft"}]
    });
    let chain = engine_runtime::plan_text_role_chain(&definition, "").unwrap();
    assert_eq!(chain.node_ids().collect::<Vec<_>>(), ["draft", "polish"]);
    let first = chain.next_step(&[]).unwrap();
    assert_eq!(first.input_context, "Seed draft");
    let second = chain.next_step(&[("draft", "Committed draft")]).unwrap();
    assert_eq!(second.input_context, "## draft\nCommitted draft");
    assert!(second.messages()[1]["content"].as_str().unwrap().contains("Committed draft"));
    assert!(chain.next_step(&[("polish", "Wrong role")]).is_none());
    assert!(chain.next_step(&[("draft", "Draft"), ("polish", "Final")]).is_none());

    let mut invalid = definition.clone();
    invalid["nodes"][1]["params"]["tools"] = json!(["write_file"]);
    assert!(engine_runtime::plan_text_role_chain(&invalid, "").is_err());
    let mut forward = definition;
    forward["nodes"][3]["params"]["io"] = json!({
        "inputs":[{"name":"review","type":"text","from":"polish.text"}]
    });
    assert!(engine_runtime::plan_text_role_chain(&forward, "").is_err());
}

#[test]
fn builtin_definitions_validate_layout_and_compile_plan() {
    let auto = specs::build_autopilot_definition("Autopilot", 40, "worker", "standard", "standard");
    assert!(graph::has_definition_layout(&auto));
    let verdict = validation::validate_definition(&auto, 0, &BTreeSet::new());
    assert_eq!(verdict["ok"], json!(true));
    assert_eq!(validation::chat_projection_for_flow(&auto), "autopilot");
    assert_eq!(validation::initial_phase_for_flow(&auto), "working");

    let plan = graph::compile_plan(&auto);
    assert_eq!(plan["ok"], json!(true));
    assert!(plan["steps"].as_array().unwrap().len() >= 4);

    let fanout = specs::build_fanout_definition("Fan-out", "standard", "standard");
    assert!(graph::has_definition_layout(&fanout));
    assert_eq!(
        validation::validate_definition(&fanout, 0, &BTreeSet::new())["ok"],
        json!(true)
    );

    let adv = specs::build_adversarial_definition("Adversarial", "heavy", "standard", "standard");
    assert!(graph::has_definition_layout(&adv));
    assert_eq!(
        validation::validate_definition(&adv, 0, &BTreeSet::new())["ok"],
        json!(true)
    );
    assert_eq!(validation::chat_projection_for_flow(&adv), "critic");
}

#[test]
fn graph_navigator_topology_and_barrier() {
    let nodes = json!({
        "s": {"id": "s", "type": "control", "kind": "start"},
        "p": {"id": "p", "type": "control", "kind": "parallel"},
        "a": {"id": "a", "type": "role", "role": "researcher"},
        "b": {"id": "b", "type": "role", "role": "coder"},
        "j": {"id": "j", "type": "control", "kind": "barrier"},
        "e": {"id": "e", "type": "control", "kind": "stop"},
    })
    .as_object()
    .unwrap()
    .clone();
    let edges = vec![
        json!({"from": "s", "to": "p"}),
        json!({"from": "p", "to": "a"}),
        json!({"from": "p", "to": "b"}),
        json!({"from": "a", "to": "j"}),
        json!({"from": "b", "to": "j"}),
        json!({"from": "j", "to": "e"}),
    ];
    let nav = graph::GraphNavigator::from_edges(nodes, &edges);
    assert_eq!(nav.find_start().unwrap(), "s");
    assert_eq!(
        nav.find_common_barrier(&["a".to_string(), "b".to_string()]),
        Some("j".to_string())
    );
    assert_eq!(nav.distance("s", "e"), 4);
    assert!(nav.can_reach("p", "e", ""));
    assert!(!nav.can_reach("p", "e", "j"));
}

#[test]
fn subflow_inline_expansion_rewires_edges_and_namespaces_nodes() {
    let child = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Inner",
        "nodes": [
            {"id": "cs", "type": "control", "kind": "start"},
            {"id": "cw", "type": "role", "role": "worker"},
            {"id": "ce", "type": "control", "kind": "stop"},
        ],
        "edges": [
            {"from": "cs", "to": "cw"},
            {"from": "cw", "to": "ce"},
        ],
    });
    let parent = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Outer",
        "nodes": [
            {"id": "s", "type": "control", "kind": "start"},
            {"id": "g", "type": "subflow", "role": "worker", "params": {"scope": "inline", "definition": child}},
            {"id": "e", "type": "control", "kind": "stop"},
        ],
        "edges": [
            {"from": "s", "to": "g"},
            {"from": "g", "to": "e"},
        ],
    });
    let expanded = graph::expand_subflows(&parent, &Map::new(), 0).unwrap();
    let node_ids: Vec<&str> = expanded["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    assert_eq!(node_ids, vec!["s", "g/cw", "e"]);
    assert_eq!(
        expanded["edges"],
        json!([
            {"from": "s", "to": "g/cw"},
            {"from": "g/cw", "to": "e"},
        ])
    );
}

#[test]
fn validation_catches_parallel_verdict_race_and_bad_fields() {
    let defn = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Race",
        "nodes": [
            {"id": "s", "type": "control", "kind": "start"},
            {"id": "p", "type": "control", "kind": "parallel"},
            {"id": "w1", "type": "role", "role": "worker", "params": {"isolation": "shared-context"}},
            {"id": "c1", "type": "role", "role": "critic"},
            {"id": "j", "type": "control", "kind": "barrier"},
            {"id": "e", "type": "control", "kind": "stop"},
        ],
        "edges": [
            {"from": "s", "to": "p"},
            {"from": "p", "to": "w1"},
            {"from": "p", "to": "c1"},
            {"from": "w1", "to": "j"},
            {"from": "c1", "to": "j"},
            {"from": "j", "to": "e"},
        ],
    });
    let verdict = validation::validate_definition(&defn, 0, &BTreeSet::new());
    assert_eq!(verdict["ok"], json!(true));
    let diags = verdict["diagnostics"].as_array().unwrap();
    assert!(diags
        .iter()
        .any(|d| d["code"] == json!("topology.parallel.verdict_channel_race")));
}

#[test]
fn io_plane_manifest_and_input_composition() {
    let manifest = io_plane::build_change_manifest(&["write_file".into(), "write_file".into()], 3);
    assert!(manifest.contains("2 state-changing action(s), 3 exploratory"));
    assert!(manifest.contains("- write_file ×2"));

    let producer = json!({
        "id": "w1",
        "params": {"io": {"outputs": [
            {"name": "summary", "type": "text"},
            {"name": "changes", "type": "artifact"},
        ]}}
    });
    let (nid, vals) =
        io_plane::publish_outputs_map(&producer, "done!", &["edit_file".into()], 1).unwrap();
    assert_eq!(nid, "w1");
    let mut store = Map::new();
    store.insert(nid, Value::Object(vals));

    let consumer = json!({
        "id": "c1",
        "params": {"io": {"inputs": [
            {"name": "seed", "from": "start"},
            {"name": "diff", "from": "w1.changes"},
        ]}}
    });
    let composed = io_plane::compose_inputs(&consumer, &store, "initial").unwrap();
    assert!(composed.contains("## seed\ninitial"));
    assert!(composed.contains("## diff\n## Change manifest"));
}

#[test]
fn contracts_precondition_and_endpoint_validation() {
    assert_eq!(
        contracts::parse_definition_write_precondition(Some(&json!("W/\"42\""))).unwrap(),
        42
    );
    assert!(contracts::parse_definition_write_precondition(Some(&json!("\"abc\""))).is_err());
    assert_eq!(
        contracts::definition_write_version_token(&json!(42)).unwrap(),
        "\"42\""
    );
    let conflict = contracts::definition_write_conflict(&json!(10), &json!(12), "replace").unwrap();
    assert_eq!(conflict["conflict"], json!("stale_definition"));
    assert_eq!(conflict["currentUpdatedAt"], json!(12));
}

#[test]
fn events_header_state_machine_and_trace_entry() {
    let mut st = events::RuntimeHeaderProjectionState::default();
    assert_eq!(st.consume("flow_start", &json!({})), "running");
    assert_eq!(st.consume("flow_start", &json!({})), "");
    assert_eq!(
        st.consume("human_request", &json!({"request_id": "g1"})),
        "paused"
    );
    assert_eq!(
        st.consume("human_request", &json!({"request_id": "g2"})),
        ""
    );
    assert_eq!(
        st.consume("human_resolved", &json!({"request_id": "g1"})),
        ""
    );
    assert_eq!(
        st.consume("human_resolved", &json!({"request_id": "g2"})),
        "running"
    );

    let entry = events::build_trace_entry(
        1,
        &json!({"id": "n1", "role": "worker", "type": "role"}),
        2,
        "brief",
        "input",
        "output",
        "done",
        "",
        1.236,
        "assistant",
        "fresh-context",
        &json!(1),
        &json!(2),
        &json!(["edit_file"]),
        false,
        "",
        8000,
        16000,
        4000,
        Some("2026-12-02T00:00:00"),
    );
    assert_eq!(entry["elapsed"], json!(1.24));
    assert_eq!(entry["state_changing"], json!(1));
}

#[test]
fn lifecycle_outcomes_mutations_and_transitions() {
    let out =
        lifecycle::classify_terminal_outcome("completed", "", "", "stalled", Some(false), &[], &[]);
    assert_eq!(out.category, "incomplete");
    assert_eq!(out.lifecycle_status, "error");
    assert_eq!(out.chat_status, "done");

    let m = lifecycle::classify_transition(
        "run-1",
        "done",
        false,
        Some(&json!({"status": "done", "terminal": true, "final": "ok", "error": null})),
        Some(&json!("ok")),
        None,
    );
    assert!(m.ok);
    assert_eq!(m.canonical_reason(), "accepted");
    let (body, status) = lifecycle::mutation_response(&m);
    assert_eq!(status, 200);
    assert_eq!(body["ok"], json!(true));
}

#[test]
fn adoption_evidence_distinguishes_projection_from_actual_adoption() {
    let mut task = json!({
        "_toolOrchestrationDecisions": [{
            "policyVersion": adoption::ORCHESTRATION_POLICY_V2,
            "shape": "ptc_bounded_reduction",
            "round": 1,
            "programmaticReason": "large output",
            "multiAgentReason": "single lane",
            "expectedSavings": {"basis": "reduction"},
        }],
    });
    adoption::record_orchestration_projection(
        &mut task["_toolOrchestrationDecisions"][0],
        "programmatic",
        "local_toolscript",
    );
    let projected = adoption::public_orchestration_decisions(&task);
    assert_eq!(projected[0]["adoptionStatus"], json!("not_adopted"));
    adoption::validate_public_orchestration_decision(&projected[0]).unwrap();

    adoption::record_orchestration_execution(
        &mut task["_toolOrchestrationDecisions"],
        "programmatic",
        "program_run",
        "local_toolscript",
        "call-1",
        "completed",
        None,
        Some(&json!(2)),
        Some(0),
        None,
    )
    .unwrap();
    let adopted = adoption::public_orchestration_decisions(&task);
    assert_eq!(adopted[0]["adoptionStatus"], json!("adopted"));
    adoption::validate_public_orchestration_decision(&adopted[0]).unwrap();
}

#[test]
fn chat_projection_and_usage_accounting() {
    let rounds = chat_projection::project_flow_tool_rounds(&json!([
        {"tool": "read_file", "args_brief": "a.py", "status": "done", "preview": "hello\nworld"},
        {"tool": "edit_file", "edited_path": "a.py", "edited_action": "modified", "error": "boom"},
    ]));
    assert_eq!(rounds.len(), 2);
    assert_eq!(rounds[0]["status"], json!("done"));
    assert_eq!(rounds[1]["status"], json!("error"));

    let files = chat_projection::project_flow_modified_files(&json!([
        {"edited_path": "a.py", "edited_action": "created"},
        {"edited_path": "b.py"},
        {"edited_path": "a.py", "edited_action": "updated"},
    ]));
    assert_eq!(
        files,
        vec![
            json!({"action": "updated", "path": "a.py"}),
            json!({"action": "edited", "path": "b.py"}),
        ]
    );

    let child = usage_accounting::project_child_accounting(
        &json!({
            "usage": {"input_tokens": 100, "output_tokens": 50, "cache_read_input_tokens": 200},
            "apiRounds": [{
                "round": 1,
                "usage": {"input_tokens": 100, "output_tokens": 50, "cache_read_input_tokens": 200},
                "cost": {"costUsd": 0.01, "inputTokens": 100, "outputTokens": 50},
            }],
        }),
        "inv-1",
    );
    assert_eq!(
        child["usageAccounting"]["tokenTotalsStatus"],
        json!("complete")
    );
    assert_eq!(
        child["usageAccounting"]["recordedTokenTotals"]["totalInputTokens"],
        json!(300)
    );
    assert_eq!(
        child["usageAccounting"]["recordedTokenTotals"]["uncachedInputTokens"],
        json!(100)
    );
}

#[test]
fn runtime_state_branch_disambiguation_and_journal_fingerprint() {
    let labels = json!({"a": "Review", "b": "Security Review"})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        runtime_state::classifier_choice("I choose Security Review.", &labels),
        Some("b".to_string())
    );
    assert_eq!(
        runtime_state::classifier_choice("Either Review or Security Review", &labels),
        None
    );

    // Key-order independent SHA-256 canonical fingerprint
    let h1 = journal::fingerprint(&json!({"b": 2, "a": 1}));
    let h2 = journal::fingerprint(&json!({"a": 1, "b": 2}));
    assert_eq!(h1, h2);
    assert_eq!(h1.len(), 64);

    let mut engine = rpc::RpcEngine::new();
    let ping = engine.dispatch("ping", &json!({})).unwrap();
    assert_eq!(ping["ok"], json!(true));
    assert_eq!(ping["engine"], json!("tofu-orchestration"));
}

#[test]
fn chat_flow_adapter_state_machine_and_replay_conflict() {
    let init_state = json!({
        "vu_run_id": "",
        "vu_flow": false,
        "projection": "critic",
        "vu_msg_id": "",
        "iteration": 0,
        "planner_iteration": 0,
        "next_phase": "worker",
        "pending_replan": false,
        "cur_role": "",
        "terminal_fingerprints": {},
    });
    let r1 = chat_projection::adapter_on_event(
        &init_state,
        &json!({"type": "step_start", "role": "worker"}),
        "2026-12-02T00:00:00",
        "",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(r1["state"]["iteration"], json!(1));
    assert_eq!(r1["actions"][0]["event"]["phase"], json!("working"));

    let complete_ev = json!({
        "type": "step_complete",
        "role": "worker",
        "status": "completed",
        "outputProjection": {
            "content": "all done",
            "usage": {"input_tokens": 10, "output_tokens": 5},
            "usageAccounting": {"invocationId": "inv-42"},
            "apiRounds": [{"round": 1, "usage": {"input_tokens": 10, "output_tokens": 5}}],
        },
    });
    let r2 = chat_projection::adapter_on_event(
        &r1["state"],
        &complete_ev,
        "2026-12-02T00:00:01",
        "",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(r2["actions"][0]["kind"], json!("push"));
    assert_eq!(r2["actions"][0]["message"]["content"], json!("all done"));

    // Idempotent replay succeeds with replay_emit
    let r3 = chat_projection::adapter_on_event(
        &r2["state"],
        &complete_ev,
        "2026-12-02T00:00:02",
        "",
        None,
        &["inv-42".to_string()],
    )
    .unwrap();
    assert_eq!(r3["actions"][0]["kind"], json!("replay_emit"));

    // Conflicting replay fails closed
    let mut bad_ev = complete_ev.clone();
    bad_ev["outputProjection"]["content"] = json!("tampered");
    let conflict = chat_projection::adapter_on_event(
        &r2["state"],
        &bad_ev,
        "2026-12-02T00:00:03",
        "",
        None,
        &["inv-42".to_string()],
    );
    assert!(conflict.is_err());
    assert!(conflict.unwrap_err().contains("Conflicting Flow child"));
}

#[test]
fn journal_segment_reading_completion_binding_and_frontier_dominance() {
    let nonce = "0123456789abcdef0123456789abcdef";
    let binding_event = json!({
        "kind": "agent",
        "invocation_id": "child-1",
        "invocation_completion": {
            "format": journal::INVOCATION_COMPLETION_FORMAT,
            "nonce": nonce,
            "account_root_task_id": "root-1",
            "identity": {
                "user_id": 7,
                "conversation_id": "conv-1",
                "parent_task_id": "parent-1",
                "child_task_id": "child-1",
                "archive_scope": "invocation:7:child-1",
            },
        },
    });
    assert!(journal::completion_binding(&binding_event)
        .unwrap()
        .is_some());

    let defn = json!({"schema": specs::SCHEMA_ID, "name": "J", "nodes": [], "edges": []});
    let events = vec![
        json!({
            "type": "execution_journal_start",
            "version": journal::JOURNAL_VERSION,
            "definition_hash": journal::fingerprint(&defn),
            "input_hash": journal::fingerprint(&json!("seed")),
            "parent_run_id": "",
            "continuation": false,
        }),
        json!({
            "type": "execution_journal_ready",
            "seed_hash": journal::fingerprint(&json!({})),
            "seed_count": 0,
        }),
        json!({
            "type": "execution_effect_started",
            "key": "k1",
            "kind": "human",
            "input_hash": "a".repeat(64),
        }),
        json!({
            "type": "execution_effect_completed",
            "key": "k1",
            "kind": "human",
            "input_hash": "a".repeat(64),
            "result": {"context": "ok", "aborted": false},
        }),
    ];
    let segs = journal::split_journal_segments(&events).unwrap();
    assert_eq!(segs.len(), 1);
    let parsed = journal::read_journal_segment(&segs[0], &defn, "seed", None).unwrap();
    assert_eq!(parsed["ready"], json!(true));
    assert!(parsed["records"]["k1"].is_object());
    assert!(parsed["pending"].as_object().unwrap().is_empty());

    let snaps = vec![
        json!({"complete": true, "settled": true, "tokens": 10, "tool_calls": 1, "model_ordinal": 1, "tool_ordinal": 1}),
        json!({"complete": true, "settled": true, "tokens": 25, "tool_calls": 2, "model_ordinal": 2, "tool_ordinal": 2}),
    ];
    assert_eq!(
        journal::select_recovery_account_frontier(&snaps, None, false, true).unwrap(),
        Some(1)
    );
    assert!(journal::select_recovery_account_frontier(&snaps, Some(0), false, true).is_err());
}

#[test]
fn fanout_expansion_dag_subflow_header_and_endpoint_registries() {
    let valid_json = json!([
        {"id": "t1", "role": "worker", "objective": "First task"},
        {"id": "t2", "role": "worker", "objective": "Second task", "depends_on": ["t1"]},
    ])
    .to_string();
    let specs = graph::validate_fanout_expansion_specs(&valid_json).unwrap();
    assert_eq!(specs.as_array().unwrap().len(), 2);

    let cyclic_json = json!([
        {"id": "a", "role": "worker", "objective": "Task A", "depends_on": ["b"]},
        {"id": "b", "role": "worker", "objective": "Task B", "depends_on": ["a"]},
    ])
    .to_string();
    let cycle_err = graph::validate_fanout_expansion_specs(&cyclic_json).unwrap_err();
    assert!(cycle_err.contains("Cycle detected"));

    let subflow_res = validation::validate_subflow_node_header(
        "node 'sub'",
        json!({"ref": "parent-flow"}).as_object().unwrap(),
        0,
        &BTreeSet::from(["parent-flow".to_string()]),
        "/nodes/1",
    );
    assert_eq!(subflow_res["validate_child"], json!(false));
    assert_eq!(
        subflow_res["errors"][0]["code"],
        json!("subflow.ref.recursive")
    );

    let reg = contracts::http_endpoint_registry("cursor");
    assert_eq!(reg.as_object().unwrap().len(), 23);
    assert_eq!(reg["run-start"]["method"], json!("POST"));
    let policy = contracts::browser_endpoint_policy();
    assert_eq!(policy["client_methods"].as_object().unwrap().len(), 23);
}
