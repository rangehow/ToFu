//! Behavioral specs for `graph`, `io_plane`, `journal`, and `events` in `tofu-orchestration`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use tofu_orchestration::{events, graph, io_plane, journal, specs};

fn sample_completion_binding(user_id: i64, child_id: &str, with_root: bool) -> Value {
    let mut binding = json!({
        "format": journal::INVOCATION_COMPLETION_FORMAT,
        "nonce": "0123456789abcdef0123456789abcdef",
        "identity": {
            "user_id": user_id,
            "conversation_id": "conv-1",
            "parent_task_id": "parent-1",
            "child_task_id": child_id,
            "archive_scope": format!("invocation:{user_id}:{child_id}"),
        }
    });
    if with_root {
        binding["account_root_task_id"] = json!("root-1");
    }
    binding
}

#[test]
fn graph_navigator_covers_start_resolution_loops_planners_barriers_and_reachability() {
    // Explicit start + loop with planner before loop & critic inside loop body
    let nodes = json!({
        "start": {"id": "start", "type": "control", "kind": "start"},
        "plan": {"id": "plan", "type": "role", "role": "planner", "name": "Lead Planner"},
        "loop": {"id": "loop", "type": "control", "kind": "loop"},
        "work": {"id": "work", "type": "role", "role": "worker"},
        "crit": {"id": "crit", "type": "role", "role": "critic"},
        "stop": {"id": "stop", "type": "control", "kind": "stop"},
        "island": {"id": "island", "type": "role"}
    })
    .as_object()
    .unwrap()
    .clone();
    let edges = vec![
        json!({"from": "start", "to": "plan"}),
        json!({"from": "plan", "to": "loop"}),
        json!({"from": "loop", "to": "work"}),
        json!({"from": "work", "to": "crit"}),
        json!({"from": "crit", "to": "loop"}),
        json!({"from": "loop", "to": "stop"}),
    ];
    let nav = graph::GraphNavigator::from_edges(nodes, &edges);

    assert_eq!(nav.find_start(), Ok("start".to_string()));
    assert_eq!(nav.node_label("plan"), "Lead Planner");
    assert_eq!(nav.node_label("work"), "worker");
    assert_eq!(nav.node_label("loop"), "loop");
    assert_eq!(nav.node_label("island"), "island");
    assert_eq!(nav.node_label("missing"), "missing");
    assert_eq!(nav.single_next("start"), Some("plan".to_string()));
    assert_eq!(nav.single_next("stop"), None);

    assert_eq!(
        nav.reachable("start"),
        BTreeSet::from([
            "start".to_string(),
            "plan".to_string(),
            "loop".to_string(),
            "work".to_string(),
            "crit".to_string(),
            "stop".to_string(),
        ])
    );
    assert!(nav.can_reach("work", "loop", "loop"));
    assert!(!nav.can_reach("stop", "loop", "loop"));
    assert_eq!(nav.distance("start", "crit"), 4);
    assert_eq!(nav.distance("start", "island"), 1 << 30);

    // loop_parts identifies body entry (cycles back to loop) vs exit node (does not)
    let (body, exit_node) = nav.loop_parts("loop");
    assert_eq!(body.as_deref(), Some("work"));
    assert_eq!(exit_node.as_deref(), Some("stop"));

    // find_loop_planner returns "plan" (role pred not reachable from body_entry) and skips "crit"
    assert_eq!(
        nav.find_loop_planner("loop", body.as_deref()),
        Some("plan".to_string())
    );

    // Pure cycle with no start and no source node fails find_start
    let cycle_nodes = json!({
        "a": {"id": "a", "type": "role", "role": "worker"},
        "b": {"id": "b", "type": "role", "role": "critic"},
    })
    .as_object()
    .unwrap()
    .clone();
    let cycle_nav = graph::GraphNavigator::from_edges(
        cycle_nodes,
        &[
            json!({"from": "a", "to": "b"}),
            json!({"from": "b", "to": "a"}),
        ],
    );
    assert_eq!(
        cycle_nav.find_start(),
        Err("no start node and no source node".to_string())
    );

    // Source fallback when no start kind exists, plus common non-barrier fallback & disjoint branches
    let diamond_nodes = json!({
        "root": {"id": "root", "type": "role", "role": "router"},
        "left": {"id": "left", "type": "role", "role": "worker"},
        "right": {"id": "right", "type": "role", "role": "coder"},
        "merge": {"id": "merge", "type": "role", "role": "synthesizer"},
        "disjoint": {"id": "disjoint", "type": "role", "role": "writer"},
    })
    .as_object()
    .unwrap()
    .clone();
    let diamond_nav = graph::GraphNavigator::from_edges(
        diamond_nodes,
        &[
            json!({"from": "root", "to": "left"}),
            json!({"from": "root", "to": "right"}),
            json!({"from": "left", "to": "merge"}),
            json!({"from": "right", "to": "merge"}),
        ],
    );
    assert_eq!(diamond_nav.find_start(), Ok("root".to_string()));
    assert_eq!(
        diamond_nav.find_common_barrier(&["left".into(), "right".into()]),
        Some("merge".to_string())
    );
    assert_eq!(
        diamond_nav.find_common_barrier(&["left".into(), "disjoint".into()]),
        None
    );
    assert_eq!(diamond_nav.find_common_barrier(&[]), None);
}

#[test]
fn graph_layout_subflow_expansion_plan_compiler_and_fanout_dag_validation() {
    // Layout detection rejects bool/missing coords, fills missing coords, preserves valid layout
    let unlaid = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Diamond",
        "nodes": [
            {"id": "s", "type": "control", "kind": "start", "pos": {"x": true, "y": 10}},
            {"id": "a", "type": "role", "role": "worker"},
            {"id": "b", "type": "role", "role": "coder"},
            {"id": "e", "type": "control", "kind": "stop"},
            {"id": "orphan", "type": "control", "kind": "barrier"}
        ],
        "edges": [
            {"from": "s", "to": "a"},
            {"from": "s", "to": "b"},
            {"from": "a", "to": "e"},
            {"from": "b", "to": "e"}
        ]
    });
    assert!(!graph::has_definition_layout(&unlaid));
    let projected = graph::project_definition_layout(&unlaid);
    assert!(graph::has_definition_layout(&projected));
    let y_of = |id: &str| {
        projected["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["id"] == id)
            .unwrap()["pos"]["y"]
            .as_i64()
            .unwrap()
    };
    assert!(y_of("s") < y_of("a"));
    assert_eq!(y_of("a"), y_of("b"));
    assert!(y_of("a") < y_of("e"));
    // Second projection is an exact no-op when already laid out
    assert_eq!(graph::project_definition_layout(&projected), projected);

    // Subflow expansion error paths: unresolved ref, invalid ref, depth exceeded, isolated kept
    let ref_flow = json!({
        "schema": specs::SCHEMA_ID,
        "name": "RefFlow",
        "nodes": [
            {"id": "s", "type": "control", "kind": "start"},
            {"id": "sub", "type": "subflow", "params": {"scope": "inline", "ref": "stored-1"}},
            {"id": "e", "type": "control", "kind": "stop"}
        ],
        "edges": [{"from": "s", "to": "sub"}, {"from": "sub", "to": "e"}]
    });
    assert_eq!(
        graph::expand_subflows(&ref_flow, &Map::new(), 0),
        Err(
            "subflow 'sub' has a ref 'stored-1' but no resolver was supplied to expand it"
                .to_string()
        )
    );
    let mut bad_refs = Map::new();
    bad_refs.insert("stored-1".into(), json!("not-a-definition"));
    assert_eq!(
        graph::expand_subflows(&ref_flow, &bad_refs, 0),
        Err("subflow 'sub' ref 'stored-1' did not resolve to a definition".to_string())
    );
    assert_eq!(
        graph::expand_subflows(&ref_flow, &Map::new(), specs::MAX_SUBFLOW_DEPTH + 1),
        Err(format!(
            "subflow nesting exceeds MAX_SUBFLOW_DEPTH ({})",
            specs::MAX_SUBFLOW_DEPTH
        ))
    );

    // compile_plan covers role, isolated subflow, artifact, human, control, stop, and invalid def
    let bad_plan = graph::compile_plan(&json!({"name": ""}));
    assert_eq!(bad_plan["ok"], json!(false));
    assert_eq!(bad_plan["steps"], json!([]));
    assert!(bad_plan["error"]
        .as_str()
        .unwrap()
        .contains("name is required"));

    let child_def = specs::build_blank_definition("Sub");
    let rich_flow = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Rich",
        "nodes": [
            {"id": "s", "type": "control", "kind": "start"},
            {"id": "sub", "type": "subflow", "role": "worker", "params": {"scope": "isolated", "definition": child_def}},
            {"id": "art", "type": "control", "kind": "artifact", "params": {"path": "report.md"}},
            {"id": "hum", "type": "control", "kind": "human", "params": {"mode": "input"}},
            {"id": "e", "type": "control", "kind": "stop"}
        ],
        "edges": [
            {"from": "s", "to": "sub"},
            {"from": "sub", "to": "art"},
            {"from": "art", "to": "hum"},
            {"from": "hum", "to": "e"}
        ]
    });
    let rich_plan = graph::compile_plan(&rich_flow);
    assert_eq!(rich_plan["ok"], json!(true));
    assert_eq!(
        rich_plan["steps"],
        json!([
            {"node_id": "s", "kind": "start", "action": "start"},
            {"node_id": "sub", "role": "worker", "action": "run-subflow", "scope": "isolated"},
            {"node_id": "art", "kind": "artifact", "action": "declare-deliverable", "path": "report.md"},
            {"node_id": "hum", "kind": "human", "action": "human-input"},
            {"node_id": "e", "kind": "stop", "action": "stop"},
        ])
    );

    // Fanout expansion specs validation matrix
    assert_eq!(
        graph::validate_fanout_expansion_specs(&"a".repeat(64 * 1024 + 1)),
        Err("fanout expansion exceeds 64 KiB".to_string())
    );
    assert_eq!(
        graph::validate_fanout_expansion_specs("{bad json"),
        Err("fanout requires a JSON task array".to_string())
    );
    assert_eq!(
        graph::validate_fanout_expansion_specs("[]"),
        Err("fanout requires a nonempty task array".to_string())
    );
    assert_eq!(
        graph::validate_fanout_expansion_specs(
            &json!([{"id": "t1", "objective": "ok", "evil": 1}]).to_string()
        ),
        Err("invalid fanout task fields".to_string())
    );
    assert_eq!(
        graph::validate_fanout_expansion_specs(
            &json!([{"id": "   ", "objective": "ok"}]).to_string()
        ),
        Err("fanout task requires a bounded id".to_string())
    );
    assert_eq!(
        graph::validate_fanout_expansion_specs(
            &json!([{"id": "t1", "objective": "  "}]).to_string()
        ),
        Err("invalid fanout task identity, context or dependencies".to_string())
    );
    assert_eq!(
        graph::validate_fanout_expansion_specs(
            &json!([
                {"id": "t1", "objective": "Same Task"},
                {"id": "t2", "objective": "  same task  "}
            ])
            .to_string()
        ),
        Err("fanout tasks must have distinct objectives".to_string())
    );
    assert_eq!(
        graph::validate_fanout_expansion_specs(
            &json!([
                {"id": "t1", "objective": "Task 1", "depends_on": ["missing"]}
            ])
            .to_string()
        ),
        Err("fanout contains duplicate ids or unknown dependencies".to_string())
    );
    assert_eq!(
        graph::validate_fanout_expansion_specs(
            &json!([
                {"id": "t1", "objective": "Task 1", "tools": "not-a-list"}
            ])
            .to_string()
        ),
        Err("t1 param 'tools' must be a list of nonempty strings".to_string())
    );
}

#[test]
fn io_plane_validation_refs_manifest_outputs_and_input_composition() {
    assert_eq!(
        io_plane::io_contract_schema()["maxPorts"],
        json!(io_plane::MAX_IO_PORTS)
    );
    assert_eq!(
        io_plane::io_contract_schema()["startRef"],
        json!(io_plane::IO_START_REF)
    );
    assert_eq!(
        io_plane::io_client_failure_codes()["maxPorts"],
        json!(io_plane::IO_SIDE_MAX_PORTS)
    );

    // coerce_list handles multiline strings, mixed-type arrays, and non-list values
    assert_eq!(
        io_plane::coerce_list(&json!("  alpha \n\n beta \n")),
        vec!["alpha".to_string(), "beta".to_string()]
    );
    assert_eq!(
        io_plane::coerce_list(&json!(["  x ", "", 42, true, "y"])),
        vec![
            "x".to_string(),
            "42".to_string(),
            "True".to_string(),
            "y".to_string()
        ]
    );
    assert_eq!(io_plane::coerce_list(&json!(123)), Vec::<String>::new());

    // parse_io_ref & node_output_names
    assert_eq!(
        io_plane::parse_io_ref(&json!("w1.report")),
        ("w1".to_string(), Some("report".to_string()))
    );
    assert_eq!(
        io_plane::parse_io_ref(&json!("w1.")),
        ("w1".to_string(), None)
    );
    assert_eq!(
        io_plane::parse_io_ref(&json!("start")),
        ("start".to_string(), None)
    );
    assert_eq!(io_plane::parse_io_ref(&json!(99)), (String::new(), None));
    assert_eq!(
        io_plane::node_output_names(&json!({})),
        vec!["text".to_string()]
    );
    assert_eq!(
        io_plane::node_output_names(&json!({
            "params": {"io": {"outputs": [{"name": "summary"}, {"name": ""}, {"name": "diff"}]}}
        })),
        vec!["summary".to_string(), "diff".to_string()]
    );

    // validate_node_io catches malformed io, port cap, duplicate port, bad type, bad from, unknown node & unknown output warning
    let node_ids = BTreeSet::from(["w1".to_string(), "c1".to_string()]);
    let mut id_to_node = BTreeMap::new();
    id_to_node.insert(
        "w1".to_string(),
        json!({"id": "w1", "params": {"io": {"outputs": [{"name": "summary", "type": "text"}]}}}),
    );

    let mut errs = Vec::new();
    let mut warns = Vec::new();
    io_plane::validate_node_io(
        "node 'c1'",
        json!({"io": "not-an-object"}).as_object().unwrap(),
        &node_ids,
        &id_to_node,
        "/nodes/1",
        &mut errs,
        &mut warns,
    );
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0].code, "io.type.object");

    errs.clear();
    warns.clear();
    let too_many: Vec<Value> = (0..=io_plane::MAX_IO_PORTS)
        .map(|i| json!({"name": format!("p{i}"), "type": "text"}))
        .collect();
    io_plane::validate_node_io(
        "node 'c1'",
        json!({
            "io": {
                "outputs": too_many,
                "inputs": [
                    "not-object",
                    {"name": ""},
                    {"name": "dup", "type": "text", "from": "start"},
                    {"name": "dup", "type": "binary", "from": 42},
                    {"name": "bad_node", "type": "text", "from": "ghost.out"},
                    {"name": "bad_port", "type": "text", "from": "w1.nonexistent"},
                    {"name": "good_port", "type": "text", "from": "w1.summary"},
                ]
            }
        })
        .as_object()
        .unwrap(),
        &node_ids,
        &id_to_node,
        "/nodes/1",
        &mut errs,
        &mut warns,
    );
    let err_codes: BTreeSet<&str> = errs.iter().map(|d| d.code.as_str()).collect();
    assert_eq!(
        err_codes,
        BTreeSet::from([
            io_plane::IO_SIDE_MAX_PORTS,
            "io.port.type.object",
            io_plane::IO_PORT_NAME_REQUIRED,
            io_plane::IO_PORT_NAME_DUPLICATE,
            "io.port.type.invalid",
            "io.input.from.type.string",
            "io.input.from.unknown_node",
        ])
    );
    assert_eq!(warns.len(), 1);
    assert_eq!(warns[0].code, "io.input.from.unknown_output");

    // build_change_manifest, publish_outputs_map, compose_inputs
    assert_eq!(
        io_plane::build_change_manifest(&[], 5),
        "## Change manifest\n(no state-changing actions; 5 exploratory calls)"
    );
    assert_eq!(
        io_plane::build_change_manifest(
            &["edit_file".into(), "write_file".into(), "edit_file".into()],
            2
        ),
        "## Change manifest\n3 state-changing action(s), 2 exploratory:\n- edit_file ×2\n- write_file"
    );
    assert!(io_plane::publish_outputs_map(&json!({}), "hi", &[], 0).is_none());
    let (pid, pmap) = io_plane::publish_outputs_map(
        &json!({"id": "w1", "params": {"io": {"outputs": [{"name": "summary", "type": "text"}, {"name": "patch", "type": "file"}]}}}),
        "work done",
        &["write_file".into()],
        0,
    )
    .unwrap();
    assert_eq!(pid, "w1");
    assert_eq!(pmap["summary"], json!("work done"));
    assert!(pmap["patch"].as_str().unwrap().contains("- write_file"));

    let mut store = Map::new();
    store.insert(pid, Value::Object(pmap));
    let consumer = json!({
        "id": "c1",
        "params": {"io": {"inputs": [
            {"name": "implicit_first", "from": "w1"},
            {"name": "missing_skipped", "from": "absent.text"},
            {"name": "seed", "from": "start"},
        ]}}
    });
    assert_eq!(
        io_plane::compose_inputs(&consumer, &store, "root task"),
        Some("## implicit_first\nwork done\n\n## seed\nroot task".to_string())
    );
    assert_eq!(
        io_plane::compose_inputs(&json!({"id": "plain"}), &store, "root"),
        None
    );
}

#[test]
fn journal_fingerprints_bindings_segments_lifecycle_and_frontier_selection() {
    // Canonical fingerprint: key-order invariant, distinct values diverge, format_identity tuple
    let f1 = journal::fingerprint(&json!({"z": [1, true, null, "β"], "a": {"k2": 2, "k1": 1}}));
    let f2 = journal::fingerprint(&json!({"a": {"k1": 1, "k2": 2}, "z": [1, true, null, "β"]}));
    assert_eq!(f1, f2);
    assert_ne!(f1, journal::fingerprint(&json!({"a": 1})));
    assert_eq!(
        journal::format_identity("root", "agent", "w1", 2, 0),
        r#"["root","agent","w1",2,0]"#
    );

    // Invocation locator validation
    assert_eq!(
        journal::validate_invocation_locator(&json!({"kind": "human"})),
        Ok(None)
    );
    assert_eq!(
        journal::validate_invocation_locator(&json!({"kind": "agent", "invocation_id": "inv-1"})),
        Ok(Some("inv-1".to_string()))
    );
    assert_eq!(
        journal::validate_invocation_locator(&json!({"kind": "human", "invocation_id": "inv-1"})),
        Err("Execution invocation locator is invalid".to_string())
    );
    assert_eq!(
        journal::validate_invocation_locator(&json!({"kind": "agent", "invocation_id": ""})),
        Err("Execution invocation locator is invalid".to_string())
    );
    assert_eq!(
        journal::validate_invocation_locator(
            &json!({"kind": "agent", "invocation_id": "a".repeat(513)})
        ),
        Err("Execution invocation locator is invalid".to_string())
    );

    // Completion binding valid + tamper paths
    let valid_binding = sample_completion_binding(3, "child-9", true);
    let agent_ev = json!({
        "type": "execution_effect_prepared",
        "key": "k-agent",
        "kind": "agent",
        "input_hash": "0".repeat(64),
        "invocation_id": "child-9",
        "invocation_completion": valid_binding.clone(),
    });
    assert_eq!(
        journal::completion_binding(&agent_ev),
        Ok(Some(valid_binding.clone()))
    );
    assert_eq!(
        journal::validate_prepared_agent_entry("k-agent", &agent_ev),
        Ok(())
    );
    assert_eq!(
        journal::validate_prepared_agent_entry("wrong-key", &agent_ev),
        Err("Prepared agent correlation is incomplete".to_string())
    );

    let mut bad_root = agent_ev.clone();
    bad_root["invocation_completion"]["account_root_task_id"] = json!("");
    assert_eq!(
        journal::completion_binding(&bad_root),
        Err("Invalid invocation account root binding".to_string())
    );

    let mut bad_scope = agent_ev.clone();
    bad_scope["invocation_completion"]["identity"]["archive_scope"] =
        json!("invocation:999:child-9");
    assert_eq!(
        journal::completion_binding(&bad_scope),
        Err("Invalid registered invocation completion binding".to_string())
    );

    let mut bad_nonce = agent_ev.clone();
    bad_nonce["invocation_completion"]["nonce"] = json!("ZZZZ");
    assert_eq!(
        journal::completion_binding(&bad_nonce),
        Err("Invalid registered invocation completion binding".to_string())
    );

    // split_journal_segments: orphan continuation, prefix event before header, conflicting non-continuation
    let defn = json!({"schema": specs::SCHEMA_ID, "name": "J", "nodes": [], "edges": []});
    let hdr = |continuation: bool| {
        json!({
            "type": "execution_journal_start",
            "version": journal::JOURNAL_VERSION,
            "definition_hash": journal::fingerprint(&defn),
            "input_hash": journal::fingerprint(&json!("seed")),
            "parent_run_id": "",
            "continuation": continuation,
        })
    };
    assert_eq!(
        journal::split_journal_segments(&[hdr(true)]),
        Err("Continuation has no preceding journal authority".to_string())
    );
    assert_eq!(
        journal::split_journal_segments(&[
            json!({"type": "execution_journal_ready"}),
            hdr(false),
            hdr(true)
        ]),
        Err("Execution journal precedes its header".to_string())
    );
    assert_eq!(
        journal::split_journal_segments(&[hdr(false), hdr(false)]),
        Err("Conflicting continuation header".to_string())
    );
    let two_segs = journal::split_journal_segments(&[
        hdr(false),
        json!({"type": "execution_journal_ready", "seed_hash": journal::fingerprint(&json!({})), "seed_count": 0}),
        hdr(true),
    ])
    .unwrap();
    assert_eq!(two_segs.len(), 2);

    // read_journal_segment: launch_metadata witness, prepared->started->completed + frontier + failure modes
    let meta = json!({"source": "chat"});
    let mut meta_hdr = hdr(false);
    meta_hdr["launch_metadata"] = meta.clone();
    meta_hdr["launch_metadata_hash"] = json!(journal::fingerprint(&meta));

    let full_seg = vec![
        meta_hdr.clone(),
        json!({"type": "execution_journal_ready", "seed_hash": journal::fingerprint(&json!({})), "seed_count": 0}),
        agent_ev.clone(),
        json!({
            "type": "execution_effect_started",
            "key": "k-agent",
            "kind": "agent",
            "input_hash": "0".repeat(64),
            "invocation_id": "child-9",
            "invocation_completion": valid_binding.clone(),
        }),
        json!({
            "type": "execution_effect_completed",
            "key": "k-agent",
            "kind": "agent",
            "input_hash": "0".repeat(64),
            "invocation_id": "child-9",
            "invocation_completion": valid_binding.clone(),
            "result": {"output": "ok"},
            "execution_account": {"tokens": 50},
        }),
        json!({
            "type": "execution_account_frontier",
            "frontier": {"tokens": 50, "complete": true, "settled": true},
        }),
    ];
    let parsed = journal::read_journal_segment(&full_seg, &defn, "seed", None).unwrap();
    assert_eq!(parsed["ready"], json!(true));
    assert_eq!(
        parsed["records"]["k-agent"]["result"],
        json!({"output": "ok"})
    );
    assert_eq!(
        parsed["records"]["k-agent"]["execution_account"],
        json!({"tokens": 50})
    );
    assert_eq!(parsed["account_frontiers"].as_array().unwrap().len(), 1);

    // Tampered launch metadata witness
    let mut bad_meta_hdr = meta_hdr.clone();
    bad_meta_hdr["launch_metadata_hash"] = json!("deadbeef");
    assert_eq!(
        journal::read_journal_segment(&[bad_meta_hdr], &defn, "seed", None),
        Err("Execution launch metadata does not match its witness".to_string())
    );

    // Tampered admission after preparation
    let mutated_admit = vec![
        hdr(false),
        json!({"type": "execution_journal_ready", "seed_hash": journal::fingerprint(&json!({})), "seed_count": 0}),
        agent_ev.clone(),
        json!({
            "type": "execution_effect_started",
            "key": "k-agent",
            "kind": "agent",
            "input_hash": "f".repeat(64),
            "invocation_id": "child-9",
            "invocation_completion": valid_binding.clone(),
        }),
    ];
    assert_eq!(
        journal::read_journal_segment(&mutated_admit, &defn, "seed", None),
        Err("Execution admission changed its preparation".to_string())
    );

    // Completion without admission
    let orphan_complete = vec![
        hdr(false),
        json!({"type": "execution_journal_ready", "seed_hash": journal::fingerprint(&json!({})), "seed_count": 0}),
        json!({
            "type": "execution_effect_completed",
            "key": "k-missing",
            "kind": "human",
            "input_hash": "a".repeat(64),
            "result": {},
        }),
    ];
    assert_eq!(
        journal::read_journal_segment(&orphan_complete, &defn, "seed", None),
        Err("Execution result has no matching admission".to_string())
    );

    // Account frontier before ready fails closed
    let early_frontier = vec![
        hdr(false),
        json!({"type": "execution_account_frontier", "frontier": {}}),
    ];
    assert_eq!(
        journal::read_journal_segment(&early_frontier, &defn, "seed", None),
        Err("Execution account precedes ready admission".to_string())
    );

    // select_recovery_account_frontier edge cases
    assert_eq!(
        journal::select_recovery_account_frontier(&[], None, true, true),
        Err("Bounded Flow recovery has no spent-account evidence".to_string())
    );
    assert_eq!(
        journal::select_recovery_account_frontier(&[], None, false, false),
        Ok(None)
    );
    let non_dominated = vec![
        json!({"complete": true, "settled": true, "tokens": 100, "tool_calls": 1, "model_ordinal": 2, "tool_ordinal": 1}),
        json!({"complete": true, "settled": true, "tokens": 50, "tool_calls": 5, "model_ordinal": 1, "tool_ordinal": 3}),
    ];
    assert_eq!(
        journal::select_recovery_account_frontier(&non_dominated, None, false, true),
        Err("Flow recovery has no complete settled consumption frontier".to_string())
    );
}

#[test]
fn events_contract_projection_gates_header_state_rounding_and_trace_truncation() {
    // Event durability, status, gate effect, and live projection stripping
    assert!(events::is_durable_event("flow_start"));
    assert!(!events::is_durable_event("step_delta"));
    assert!(events::is_durable_event("unknown_future_event"));
    assert_eq!(events::event_run_status("human_request"), "paused");
    assert_eq!(events::event_run_status("human_resolved"), "running");
    assert_eq!(events::event_gate_effect("human_request"), "open");
    assert_eq!(events::event_gate_effect("human_resolved"), "close");
    assert_eq!(events::event_gate_effect("flow_start"), "");

    let long_utf8 = "漢".repeat(events::EVENT_PREVIEW_CHARS + 25);
    let preview = events::event_preview(&json!(long_utf8));
    assert_eq!(preview.chars().count(), events::EVENT_PREVIEW_CHARS);
    assert_eq!(events::event_preview(&Value::Null), "");
    assert_eq!(events::event_preview(&json!(true)), "True");

    let comp_ev =
        json!({"type": "execution_effect_completed", "key": "k1", "result": {"secret": 1}});
    let live_comp = events::live_event_projection(&comp_ev);
    assert_eq!(
        live_comp,
        json!({"type": "execution_effect_completed", "key": "k1"})
    );
    let front_ev =
        json!({"type": "execution_account_frontier", "seq": 2, "frontier": {"tokens": 99}});
    assert_eq!(
        events::live_event_projection(&front_ev),
        json!({"type": "execution_account_frontier", "seq": 2})
    );
    let plain_ev = json!({"type": "flow_start", "name": "Demo"});
    assert_eq!(events::live_event_projection(&plain_ev), plain_ev);

    // Human gate event constructors
    assert_eq!(
        events::human_gate_notify_event(&json!("g1"), &json!(""), &json!("Heads up")),
        json!({"type": "human_notify", "node_id": "g1", "name": "Human", "prompt": "Heads up"})
    );
    assert_eq!(
        events::human_gate_request_event(
            &json!("g1"),
            &json!("Gate"),
            &json!("approve"),
            &json!("Ship?"),
            &json!("req-1")
        ),
        json!({"type": "human_request", "node_id": "g1", "name": "Gate", "mode": "approve", "prompt": "Ship?", "request_id": "req-1"})
    );
    assert_eq!(
        events::human_gate_resolved_event(
            &json!("g1"),
            &json!("input"),
            &json!("req-1"),
            "answered",
            Some(true),
            Some(&json!("go ahead")),
        ),
        json!({
            "type": "human_resolved",
            "node_id": "g1",
            "mode": "input",
            "request_id": "req-1",
            "resolution": "answered",
            "approved": true,
            "preview": "go ahead",
        })
    );

    // RuntimeHeaderProjectionState roundtrip + anonymous gates + unknown close ignored
    let s1 = events::header_state_step(&json!({}), "flow_start", &json!({}));
    assert_eq!(s1["transition"], json!("running"));
    let s2 = events::header_state_step(&s1["state"], "human_request", &json!({}));
    assert_eq!(s2["transition"], json!("paused"));
    assert_eq!(s2["state"]["anonymous_gate_count"], json!(1));
    // Closing an unknown named gate does NOT unpause
    let s3 = events::header_state_step(
        &s2["state"],
        "human_resolved",
        &json!({"request_id": "wrong"}),
    );
    assert_eq!(s3["transition"], json!(""));
    assert_eq!(s3["state"]["status"], json!("paused"));
    // Closing the anonymous gate unpauses back to running
    let s4 = events::header_state_step(&s3["state"], "human_resolved", &json!({}));
    assert_eq!(s4["transition"], json!("running"));
    assert_eq!(s4["state"]["anonymous_gate_count"], json!(0));

    // trace_activity_snapshot, py_round_2 (ties-to-even + -0.0 normalization), build_trace_entry truncation flags
    assert_eq!(
        events::trace_activity_snapshot(
            &json!(-3),
            &json!("4"),
            &json!(["  write_file ", "", "edit_file"])
        ),
        json!({"state_changing": 0, "exploratory": 4, "state_changing_tools": ["write_file", "edit_file"]})
    );
    assert_eq!(events::py_round_2(2.505), 2.5);
    assert_eq!(events::py_round_2(2.515), 2.52);
    assert_eq!(events::py_round_2(-0.0001).to_bits(), 0.0_f64.to_bits());
    assert!(events::py_round_2(f64::NAN).is_nan());

    let entry = events::build_trace_entry(
        5,
        &json!({"id": "n1", "name": "Coder", "role": "coder", "type": "role"}),
        1,
        &"b".repeat(20),
        &"i".repeat(20),
        &"o".repeat(20),
        "failed",
        &"e".repeat(20),
        1.235,
        "assistant",
        "shared-context",
        &json!(2),
        &json!(1),
        &json!(["edit_file"]),
        true,
        &"t".repeat(20),
        10,
        12,
        8,
        Some("2026-12-13T00:00:00Z"),
    );
    assert_eq!(entry["brief_truncated"], json!(true));
    assert_eq!(entry["input_truncated"], json!(true));
    assert_eq!(entry["output_truncated"], json!(true));
    assert_eq!(entry["thinking_truncated"], json!(true));
    assert_eq!(entry["error_truncated"], json!(true));
    assert_eq!(entry["brief"].as_str().unwrap().len(), 10);
    assert_eq!(entry["output"].as_str().unwrap().len(), 12);
    assert_eq!(entry["error"].as_str().unwrap().len(), 8);
    assert_eq!(entry["elapsed"], json!(1.24));
    assert_eq!(entry["subflow"], json!(true));

    // Contract schema builders
    assert_eq!(
        events::runtime_event_contract()["schema"],
        json!(events::EVENT_SCHEMA)
    );
    assert_eq!(
        events::runtime_event_contract_schema()["properties"]["types"]["additionalProperties"],
        json!(true)
    );
    assert_eq!(
        events::trace_contract()["format"],
        json!(events::TRACE_CONTRACT_FORMAT)
    );
    assert_eq!(
        events::trace_contract_schema()["properties"]["historyLimit"]["const"],
        json!(events::TRACE_HISTORY_ENTRIES)
    );
}
