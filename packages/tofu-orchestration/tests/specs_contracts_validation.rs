//! Behavioral specs for `specs`, `contracts`, and `validation` in `tofu-orchestration`.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};
use tofu_orchestration::{contracts, graph, specs, validation};

fn minimal_personas() -> Map<String, Value> {
    let mut personas = Map::new();
    for &role in specs::KNOWN_ROLES {
        let tier = if role == "planner" || role == "coder" {
            "heavy"
        } else {
            "standard"
        };
        personas.insert(
            role.to_string(),
            json!({
                "prompt": format!("Act as {role}"),
                "whenToUse": format!("When {role} work is needed"),
                "tier": tier,
            }),
        );
    }
    personas
}

fn minimal_replay_contract() -> Value {
    json!({
        "format": "tofu.orchestration.replay/v1",
        "queryField": "after",
        "caughtUpField": "caught_up",
    })
}

fn valid_linear_flow() -> Value {
    json!({
        "schema": specs::SCHEMA_ID,
        "name": "Valid Linear Flow",
        "nodes": [
            {"id": "start", "type": "control", "kind": "start", "params": {"seed": "go"}},
            {
                "id": "w1",
                "type": "role",
                "role": "worker",
                "params": {"objective": "Implement fix", "tier": "standard", "isolation": "fresh-context"}
            },
            {"id": "stop", "type": "control", "kind": "stop"}
        ],
        "edges": [
            {"from": "start", "to": "w1"},
            {"from": "w1", "to": "stop"}
        ]
    })
}

#[test]
fn specs_builtin_definitions_satisfy_graph_layout_and_schema_invariants() {
    let blank = specs::build_blank_definition("Empty Draft");
    assert_eq!(blank["schema"], json!(specs::SCHEMA_ID));
    assert_eq!(blank["name"], json!("Empty Draft"));
    assert_eq!(blank["nodes"], json!([]));
    assert_eq!(blank["edges"], json!([]));
    let blank_verdict = validation::validate_definition(&blank, 0, &BTreeSet::new());
    assert_eq!(blank_verdict["ok"], json!(true));
    assert_eq!(blank_verdict["errors"], json!([]));
    assert_eq!(blank_verdict["warnings"], json!([]));

    let auto = specs::build_autopilot_definition("Goal Run", 12, "coder", "heavy", "");
    assert!(graph::has_definition_layout(&auto));
    let auto_verdict = validation::validate_definition(&auto, 0, &BTreeSet::new());
    assert_eq!(auto_verdict["ok"], json!(true));
    assert_eq!(auto_verdict["errors"], json!([]));
    assert_eq!(auto_verdict["warnings"], json!([]));
    let worker = auto["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "worker")
        .unwrap();
    assert_eq!(worker["role"], json!("coder"));
    assert_eq!(worker["params"]["tier"], json!("heavy"));
    assert_eq!(worker["params"]["isolation"], json!("shared-context"));
    assert_eq!(worker["params"]["emits"], json!("assistant"));
    let vu = auto["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "vu")
        .unwrap();
    assert_eq!(vu["params"]["tier"], json!(specs::DEFAULT_ROLE_TIER));
    assert_eq!(vu["params"]["emits"], json!("user"));

    let fanout = specs::build_fanout_definition("Parallel Research", "light", "heavy");
    assert!(graph::has_definition_layout(&fanout));
    let fanout_verdict = validation::validate_definition(&fanout, 0, &BTreeSet::new());
    assert_eq!(fanout_verdict["ok"], json!(true));
    assert_eq!(fanout_verdict["warnings"], json!([]));
    assert_eq!(fanout["nodes"].as_array().unwrap().len(), 8);
    assert_eq!(fanout["edges"].as_array().unwrap().len(), 9);

    let adv = specs::build_adversarial_definition("Red Team", "heavy", "standard", "light");
    assert!(graph::has_definition_layout(&adv));
    let adv_verdict = validation::validate_definition(&adv, 0, &BTreeSet::new());
    assert_eq!(adv_verdict["ok"], json!(true));
    assert_eq!(adv_verdict["warnings"], json!([]));
    assert_eq!(validation::chat_projection_for_flow(&adv), "critic");
    assert_eq!(validation::initial_phase_for_flow(&adv), "working");
}

#[test]
fn specs_field_validation_enforces_every_type_bound_choice_and_severity() {
    let custom_schema = vec![
        specs::field_spec(
            "strict_tags",
            "list",
            "Tags",
            json!({"strictList": true, "maxItems": 2, "maxItemLength": 5})
                .as_object()
                .unwrap(),
        ),
        specs::field_spec(
            "loose_items",
            "list",
            "Items",
            json!({"maxItems": 2, "maxItemLength": 4})
                .as_object()
                .unwrap(),
        ),
        specs::field_spec("flag", "bool", "Flag", &Map::new()),
        specs::field_spec(
            "count",
            "int",
            "Count",
            json!({"min": 1, "max": 10, "runtimeMax": 5})
                .as_object()
                .unwrap(),
        ),
        specs::field_spec(
            "upper_only",
            "int",
            "Upper",
            json!({"max": 3}).as_object().unwrap(),
        ),
        specs::field_spec(
            "mode",
            "select",
            "Mode",
            json!({
                "errorName": "execution mode",
                "options": [{"value": "a", "label": "A"}, {"value": "b", "label": "B"}]
            })
            .as_object()
            .unwrap(),
        ),
        specs::field_spec(
            "warn_select",
            "select",
            "WarnSelect",
            json!({
                "severity": "warning",
                "options": [{"value": "x", "label": "X"}]
            })
            .as_object()
            .unwrap(),
        ),
        specs::field_spec(
            "open_select",
            "select",
            "OpenSelect",
            json!({"allowUnknown": true, "options": [{"value": "known", "label": "K"}]})
                .as_object()
                .unwrap(),
        ),
        specs::field_spec(
            "note",
            "text",
            "Note",
            json!({"maxLength": 4}).as_object().unwrap(),
        ),
    ];

    let params = json!({
        "strict_tags": ["ok", "   "],
        "loose_items": 42,
        "flag": "yes",
        "count": 0,
        "upper_only": 9,
        "mode": "invalid",
        "warn_select": "y",
        "open_select": "custom_value",
        "note": "12345",
        "ignored_infra": "ok",
        "extra_unknown": 1,
        "null_ignored": null,
    })
    .as_object()
    .unwrap()
    .clone();

    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    specs::validate_field_specs(
        &custom_schema,
        "node 'n1'",
        &params,
        "role",
        "worker",
        &["ignored_infra"],
        100,
        None,
        None,
        "/nodes/0/params",
        &mut errors,
        &mut warnings,
    );

    let err_codes: BTreeSet<(&str, &str)> = errors
        .iter()
        .map(|d| (d.code.as_str(), d.path.as_str()))
        .collect();
    assert_eq!(
        err_codes,
        BTreeSet::from([
            (specs::FIELD_TYPE_LIST, "/nodes/0/params/strict_tags"),
            (specs::FIELD_TYPE_LIST, "/nodes/0/params/loose_items"),
            (specs::FIELD_TYPE_BOOLEAN, "/nodes/0/params/flag"),
            (specs::FIELD_MINIMUM, "/nodes/0/params/count"),
            (specs::FIELD_MAXIMUM, "/nodes/0/params/upper_only"),
            (specs::FIELD_CHOICE, "/nodes/0/params/mode"),
            (specs::FIELD_MAX_LENGTH, "/nodes/0/params/note"),
        ])
    );
    assert!(errors
        .iter()
        .any(|d| d.code == specs::FIELD_CHOICE && d.message.contains("execution mode")));

    let warn_codes: BTreeSet<(&str, &str)> = warnings
        .iter()
        .map(|d| (d.code.as_str(), d.path.as_str()))
        .collect();
    assert_eq!(
        warn_codes,
        BTreeSet::from([
            (specs::FIELD_CHOICE, "/nodes/0/params/warn_select"),
            (specs::FIELD_UNKNOWN, "/nodes/0/params/extra_unknown"),
            (specs::FIELD_UNKNOWN, "/nodes/0/params/null_ignored"),
        ])
    );

    // Second pass: list maxItems/maxItemLength, int max + runtimeMax + non-int, string non-string
    let params2 = json!({
        "loose_items": "aa\nbb\nccccc",
        "count": 8,
        "upper_only": "not-int",
        "note": 999,
        "open_select": 123,
    })
    .as_object()
    .unwrap()
    .clone();
    let mut errors2 = Vec::new();
    let mut warnings2 = Vec::new();
    specs::validate_field_specs(
        &custom_schema,
        "node 'n2'",
        &params2,
        "role",
        "worker",
        &[],
        100,
        None,
        None,
        "",
        &mut errors2,
        &mut warnings2,
    );
    let err2_codes: BTreeSet<&str> = errors2.iter().map(|d| d.code.as_str()).collect();
    assert_eq!(
        err2_codes,
        BTreeSet::from([
            specs::FIELD_MAX_ITEMS,
            specs::FIELD_MAX_ITEM_LENGTH,
            specs::FIELD_TYPE_INTEGER,
            specs::FIELD_TYPE_STRING,
            specs::FIELD_CHOICE,
        ])
    );
    assert_eq!(warnings2.len(), 1);
    assert_eq!(warnings2[0].code, specs::FIELD_RUNTIME_MAX);

    // Control loop max_iterations exceeding runtime ceiling emits warning, not error.
    let mut loop_errs = Vec::new();
    let mut loop_warns = Vec::new();
    let loop_params = json!({"max_iterations": specs::MAX_EXECUTOR_MAX_ITERATIONS + 10})
        .as_object()
        .unwrap()
        .clone();
    specs::validate_control_params(
        "loop",
        "node 'loop1'",
        &loop_params,
        "/nodes/1",
        &mut loop_errs,
        &mut loop_warns,
    );
    assert!(loop_errs.is_empty());
    assert_eq!(loop_warns.len(), 1);
    assert_eq!(loop_warns[0].code, specs::FIELD_RUNTIME_MAX);
    assert_eq!(loop_warns[0].path, "/nodes/1/params/max_iterations");
}

#[test]
fn specs_resolution_canonicalization_authoring_params_and_composer() {
    // Role axis defaults and overrides
    assert_eq!(specs::resolve_emits(&json!({"role": "critic"})), "user");
    assert_eq!(
        specs::resolve_emits(&json!({"role": "worker"})),
        "assistant"
    );
    assert_eq!(
        specs::resolve_emits(&json!({"role": "worker", "params": {"emits": "user"}})),
        "user"
    );
    assert_eq!(
        specs::resolve_emits(&json!({"role": "critic", "params": {"emits": "bogus"}})),
        "user"
    );
    assert_eq!(
        specs::resolve_tier(&json!({"params": {"tier": "heavy"}})),
        "heavy"
    );
    assert_eq!(
        specs::resolve_tier(&json!({"params": {"tier": "invalid"}})),
        specs::DEFAULT_ROLE_TIER
    );
    assert_eq!(
        specs::resolve_isolation(&json!({"params": {"isolation": "shared-context"}})),
        "shared-context"
    );
    assert_eq!(
        specs::resolve_isolation(&json!({"params": {"isolation": "invalid"}})),
        specs::DEFAULT_ROLE_ISOLATION
    );
    assert_eq!(
        specs::resolve_scope(&json!({"type": "subflow", "params": {"scope": "isolated"}})),
        "isolated"
    );
    assert_eq!(specs::resolve_scope(&json!({"type": "subflow"})), "inline");
    assert_eq!(
        specs::node_authoring_params("subflow", "", &Map::new()).unwrap(),
        json!({"scope": "isolated"})
    );

    // Compact role (no type), subflow, control default inference, non-object fallback
    assert_eq!(
        specs::resolve_node_runtime_param(&json!({"role": "reviewer"}), "emits"),
        json!("user")
    );
    assert_eq!(
        specs::resolve_node_runtime_param(&json!({"type": "control", "kind": "human"}), "mode"),
        json!("approve")
    );
    assert_eq!(
        specs::resolve_node_runtime_param(
            &json!({"type": "control", "kind": "human", "params": {"mode": ""}}),
            "mode"
        ),
        json!("approve")
    );
    assert_eq!(
        specs::resolve_node_runtime_param(&json!({}), "timeout_sec"),
        json!(specs::DEFAULT_HUMAN_APPROVAL_TIMEOUT)
    );
    assert_eq!(
        specs::resolve_node_runtime_param(&json!("not-an-object"), "mode"),
        json!("approve")
    );

    // node_authoring_params valid & invalid
    let mut ov = Map::new();
    ov.insert("tier".into(), json!("light"));
    let role_p = specs::node_authoring_params("role", "", &ov).unwrap();
    assert_eq!(
        role_p,
        json!({"objective": "", "tier": "light", "isolation": "fresh-context"})
    );
    assert_eq!(
        specs::node_authoring_params("control", "nope", &Map::new()),
        Err("unknown orchestration control kind: 'nope'".to_string())
    );
    assert_eq!(
        specs::node_authoring_params("alien", "", &Map::new()),
        Err("unknown orchestration node type: 'alien'".to_string())
    );

    // Canonicalization preserves empty `tools: []` (preserveEmpty), coerces newline lists,
    // strips empty strings / nulls, and recurses into embedded subflows.
    let nested_def = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Nested",
        "nodes": [
            {
                "id": "inner_w",
                "type": "role",
                "role": "worker",
                "params": {
                    "objective": "",
                    "must_do": "  first \n\n second ",
                    "must_not_do": "  \n  ",
                    "tools": [],
                    "expected_outcome": null
                }
            }
        ],
        "edges": []
    });
    let outer_def = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Outer",
        "nodes": [
            {
                "id": "sub",
                "type": "subflow",
                "params": {"scope": "isolated", "definition": nested_def}
            },
            {
                "id": "art",
                "type": "control",
                "kind": "artifact",
                "params": {"path": "out.md", "description": ""}
            }
        ],
        "edges": []
    });
    let canon = specs::canonicalize_definition_field_values(&outer_def);
    let inner_params = &canon["nodes"][0]["params"]["definition"]["nodes"][0]["params"];
    assert_eq!(inner_params.get("objective"), None);
    assert_eq!(inner_params.get("must_not_do"), None);
    assert_eq!(inner_params.get("expected_outcome"), None);
    assert_eq!(inner_params["must_do"], json!(["first", "second"]));
    assert_eq!(inner_params["tools"], json!([]));
    assert_eq!(canon["nodes"][1]["params"], json!({"path": "out.md"}));
    assert_eq!(
        specs::canonicalize_definition_field_values(&json!("bad")),
        json!({})
    );

    // Composer history normalization & prompt generation
    let long_history: Vec<Value> = (0..12)
        .map(|i| {
            json!({
                "role": if i % 2 == 0 { "user" } else { "assistant" },
                "content": format!("  msg-{i}  ")
            })
        })
        .collect();
    let norm = specs::normalize_compose_history(&Value::Array(long_history));
    assert_eq!(norm.len(), specs::MAX_COMPOSE_HISTORY_ITEMS);
    assert_eq!(norm[0]["content"], json!("msg-4"));
    assert_eq!(norm[7]["content"], json!("msg-11"));

    let mixed_history = json!([
        {"role": "system", "content": "ignored"},
        {"role": "user", "content": "   "},
        {"role": "assistant", "content": "kept"}
    ]);
    assert_eq!(
        specs::normalize_compose_history(&mixed_history),
        vec![json!({"role": "assistant", "content": "kept"})]
    );

    let msgs_new = specs::build_composer_messages("Build a review loop", None, &json!([]));
    assert_eq!(msgs_new.len(), 2);
    assert_eq!(msgs_new[0]["role"], json!("system"));
    assert!(msgs_new[0]["content"]
        .as_str()
        .unwrap()
        .contains("Available agent roles:"));
    assert_eq!(
        msgs_new[1]["content"],
        json!("Create a new orchestration graph for this request:\nBuild a review loop")
    );

    let msgs_mod =
        specs::build_composer_messages("Add a critic", Some(&valid_linear_flow()), &mixed_history);
    assert_eq!(msgs_mod.len(), 3);
    assert_eq!(msgs_mod[1]["content"], json!("kept"));
    let mod_prompt = msgs_mod[2]["content"].as_str().unwrap();
    assert!(mod_prompt.starts_with("Current graph:\n"));
    assert!(mod_prompt.ends_with("\n\nModify it per this request:\nAdd a critic"));

    // Bootstrap tables & pointer helpers
    let tables = specs::bootstrap_tables();
    assert_eq!(tables["known_roles"], json!(specs::KNOWN_ROLES));
    assert_eq!(tables["verifier_roles"], json!(specs::VERIFIER_ROLES));
    assert_eq!(
        specs::json_pointer_path("/nodes/0/", &["a/b", "c~d"]),
        "/nodes/0/a~1b/c~0d"
    );
    assert_eq!(specs::join_json_pointer("/a/", "/b"), "/a/b");
    assert_eq!(specs::join_json_pointer("/a", "b"), "/a/b");
    assert_eq!(specs::join_json_pointer("/a/", ""), "/a");
    assert_eq!(specs::py_str_repr("it's"), "\"it's\"");
    assert_eq!(
        specs::py_repr(&json!([true, false, null, {"k": 1}])),
        "[True, False, None, {'k': 1}]"
    );
}

#[test]
fn contracts_preconditions_conflicts_snapshots_and_full_schemas() {
    // Version checks
    assert!(contracts::is_definition_version(&json!(0)));
    assert!(contracts::is_definition_version(&json!(
        contracts::MAX_DEFINITION_VERSION
    )));
    assert!(!contracts::is_definition_version(&json!(-1)));
    assert!(!contracts::is_definition_version(&json!(
        contracts::MAX_DEFINITION_VERSION + 1
    )));
    assert!(!contracts::is_definition_version(&json!("42")));
    assert_eq!(
        contracts::require_definition_version(&Value::Null, "updatedAt", true),
        Ok(None)
    );
    assert_eq!(
        contracts::require_definition_version(&Value::Null, "updatedAt", false),
        Err("updatedAt must be a safe non-negative int".to_string())
    );
    assert_eq!(
        contracts::definition_version_schema(true)["type"],
        json!(["integer", "null"])
    );
    assert_eq!(
        contracts::definition_version_schema(false)["type"],
        json!("integer")
    );

    // Precondition parsing matrix
    assert_eq!(
        contracts::parse_definition_write_precondition(Some(&json!("\"0\""))),
        Ok(0)
    );
    assert_eq!(
        contracts::parse_definition_write_precondition(Some(&json!("  W/\"12345\"  "))),
        Ok(12345)
    );
    assert_eq!(
        contracts::parse_definition_write_precondition(Some(&json!(99))),
        Ok(99)
    );
    assert_eq!(
        contracts::parse_definition_write_precondition(None),
        Err(("If-Match is required".to_string(), "If-Match".to_string()))
    );
    assert_eq!(
        contracts::parse_definition_write_precondition(Some(&Value::Null)),
        Err(("If-Match is required".to_string(), "If-Match".to_string()))
    );
    assert_eq!(
        contracts::parse_definition_write_precondition(Some(&json!("\"-5\""))),
        Err((
            "If-Match must be a quoted updatedAt integer".to_string(),
            "If-Match".to_string()
        ))
    );
    assert_eq!(
        contracts::parse_definition_write_precondition(Some(&json!(format!(
            "\"{}\"",
            contracts::MAX_DEFINITION_VERSION + 1
        )))),
        Err((
            "If-Match version exceeds the safe integer range".to_string(),
            "If-Match".to_string()
        ))
    );

    // Conflict envelopes & version tokens
    assert_eq!(
        contracts::definition_write_version_token(&json!(7)),
        Ok("\"7\"".to_string())
    );
    assert_eq!(
        contracts::definition_write_version_token(&json!(-1)),
        Err("definition version must be a safe non-negative int".to_string())
    );
    let del_conflict =
        contracts::definition_write_conflict(&json!(5), &json!(8), "delete").unwrap();
    assert_eq!(del_conflict["write"]["operation"], json!("delete"));
    assert_eq!(del_conflict["write"]["expectedUpdatedAt"], json!(5));
    assert_eq!(del_conflict["write"]["currentUpdatedAt"], json!(8));
    assert_eq!(
        contracts::definition_write_conflict(&json!(5), &json!(8), "create"),
        Err("unsupported definition write operation 'create'".to_string())
    );

    // Definition summary, list & entry projections
    assert_eq!(
        contracts::definition_entry_summary(&json!("bad")),
        Value::Null
    );
    assert_eq!(
        contracts::definition_entry_summary(&json!({"id": ""})),
        Value::Null
    );
    let summary = contracts::definition_entry_summary(&json!({
        "id": "orch-1",
        "definition": {"name": "Fallback Name", "nodes": [{"id": "a"}, {"id": "b"}]},
        "createdAt": 100,
        "updatedAt": -5,
    }));
    assert_eq!(
        summary,
        json!({
            "id": "orch-1",
            "name": "Fallback Name",
            "nodeCount": 2,
            "createdAt": 100,
            "updatedAt": null,
        })
    );
    let list_proj = contracts::project_definition_list(&json!([summary.clone()]));
    assert_eq!(
        list_proj["format"],
        json!(contracts::DEFINITION_LIST_FORMAT)
    );
    assert_eq!(list_proj["items"][0]["id"], json!("orch-1"));

    let insp = validation::inspect_definition(&valid_linear_flow(), false);
    let entry_proj = contracts::project_definition_entry(&json!({"id": "orch-1"}), Some(&insp));
    assert_eq!(
        entry_proj["format"],
        json!(contracts::DEFINITION_ENTRY_FORMAT)
    );
    assert_eq!(entry_proj["inspection"]["ok"], json!(true));
    assert_eq!(entry_proj["warnings"], json!([]));
    assert_eq!(entry_proj["contract"]["nodes"], json!(3));

    let fields_with_errs = contracts::inspection_response_fields(&json!("non-obj"), true);
    assert_eq!(fields_with_errs["inspection"], json!({}));
    assert_eq!(fields_with_errs["errors"], json!([]));
    assert_eq!(fields_with_errs["warnings"], json!([]));

    // Durable run snapshots (list header vs full detail)
    let mut run_row = json!({
        "id": "r1",
        "orch_id": "o1",
        "name": "Run 1",
        "status": "done",
        "terminal": true,
        "final": "ok",
        "error": null,
        "created_by": "owner",
        "created_at": 1,
        "updated_at": 2,
        "finished_at": 3,
        "definition": valid_linear_flow(),
        "input": "hello",
        "extra_ignored": true,
    });
    let hdr = contracts::project_durable_run_snapshot(&run_row, false).unwrap();
    assert_eq!(
        hdr.as_object().unwrap().len(),
        contracts::DURABLE_RUN_HEADER_FIELDS.len()
    );
    assert!(hdr.get("definition").is_none());
    let det = contracts::project_durable_run_snapshot(&run_row, true).unwrap();
    assert_eq!(
        det.as_object().unwrap().len(),
        contracts::DURABLE_RUN_DETAIL_FIELDS.len()
    );
    assert_eq!(det["input"], json!("hello"));

    run_row.as_object_mut().unwrap().remove("input");
    assert_eq!(
        contracts::project_durable_run_snapshot(&run_row, true),
        Err("missing durable run field: input".to_string())
    );
    assert_eq!(
        contracts::project_durable_run_snapshot(&json!([]), false),
        Err("values must be a dict".to_string())
    );

    // Runtime start contracts
    assert_eq!(
        contracts::project_runtime_start("run-1", "durable").unwrap(),
        json!({
            "format": contracts::RUNTIME_START_FORMAT,
            "kind": "durable",
            "id": "run-1",
        })
    );
    assert_eq!(
        contracts::project_runtime_start("", "ephemeral"),
        Err("runtime start id is required".to_string())
    );
    assert_eq!(
        contracts::project_runtime_start("r1", "stream"),
        Err("unknown runtime start kind 'stream'".to_string())
    );
    assert_eq!(
        contracts::run_start_response_schema("unknown"),
        Err("unknown runtime start kind 'unknown'".to_string())
    );
    let start_schema = contracts::run_start_response_schema("ephemeral").unwrap();
    assert_eq!(
        start_schema["properties"]["start"]["properties"]["kind"]["enum"],
        json!(["ephemeral"])
    );

    // Full authoring contract and OpenAPI response schemas
    let personas = minimal_personas();
    let replay = minimal_replay_contract();
    let replay_schema = contracts::contract_snapshot_schema(&replay, &[]);
    let builtins = vec!["autopilot".to_string(), "fanout".to_string()];

    let full = contracts::authoring_contract_full(&personas, &replay, &builtins);
    assert_eq!(full["format"], json!(contracts::AUTHORING_CONTRACT_FORMAT));
    assert_eq!(full["schema"], json!(specs::SCHEMA_ID));
    for &section in contracts::AUTHORING_OBJECT_SECTION_NAMES {
        assert!(
            full.get(section).is_some_and(Value::is_object),
            "authoring_contract_full missing object section {section}"
        );
    }

    let full_schema =
        contracts::authoring_contract_response_schema(&personas, &replay_schema, &builtins);
    assert_eq!(full_schema["type"], json!("object"));
    assert_eq!(
        full_schema["properties"]["format"]["enum"],
        json!([contracts::AUTHORING_CONTRACT_FORMAT])
    );

    // Exercise remaining OpenAPI schema builders and verify key required fields
    let layout_action = contracts::definition_action_response_schema(true, true, true);
    assert_eq!(
        layout_action["required"],
        json!(["ok", "definition", "inspection", "definitionSource"])
    );
    assert!(
        layout_action["properties"]["definition"]["properties"]["nodes"]["items"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("pos"))
    );
    assert_eq!(
        contracts::compose_response_schema()["required"],
        json!(["ok", "reply", "definition", "validation", "error"])
    );
    assert_eq!(
        contracts::plan_response_schema()["required"],
        json!([
            "ok",
            "steps",
            "error",
            "inspection",
            "warnings",
            "contract",
            "definitionSource"
        ])
    );
    assert_eq!(
        contracts::compose_request_schema()["required"],
        json!(["requirement"])
    );
    assert_eq!(
        contracts::human_approval_request_schema()["required"],
        json!(["requestId"])
    );
    assert_eq!(
        contracts::human_input_request_schema()["required"],
        json!(["requestId", "response"])
    );
    assert_eq!(
        contracts::definition_selection_request_schema(true)["properties"]["input"]["maxLength"],
        json!(specs::MAX_RUN_INPUT_LENGTH)
    );
    assert_eq!(
        contracts::definition_conflict_response_schema()["properties"]["conflict"]["enum"],
        json!(["stale_definition"])
    );
    let req_map = contracts::response_required_fields_map(
        &["ok".into(), "events".into()],
        &["ok".into(), "events".into()],
        &["ok".into(), "format".into()],
    );
    assert_eq!(req_map["definition-delete"], json!(["ok"]));
    assert!(req_map["mutation"]
        .as_array()
        .unwrap()
        .contains(&json!("ok")));
}

#[test]
fn contracts_http_and_browser_endpoint_validators_enforce_every_invariant() {
    let endpoints = contracts::http_endpoint_registry("after")
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(contracts::validate_http_endpoints(&endpoints), Ok(()));

    let policy = contracts::browser_endpoint_policy();
    let resp_opts = policy["response_options"].as_object().unwrap();
    let client_methods = policy["client_methods"].as_object().unwrap();
    let req_fields =
        contracts::response_required_fields_map(&["ok".into()], &["ok".into()], &["ok".into()]);
    assert_eq!(
        contracts::validate_browser_endpoint_policy(
            &endpoints,
            resp_opts,
            client_methods,
            req_fields.as_object()
        ),
        Ok(())
    );

    // Every HTTP endpoint failure mode
    let check_ep_err = |ep: Map<String, Value>, expected: &str| {
        assert_eq!(
            contracts::validate_http_endpoints(&ep),
            Err(expected.to_string())
        );
    };
    let single = |name: &str, val: Value| -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(name.to_string(), val);
        m
    };

    check_ep_err(
        single(" bad ", json!({})),
        "Invalid orchestration endpoint name: ' bad '",
    );
    check_ep_err(
        single(
            "ep",
            json!({"route": "/api/other", "method": "GET", "response_contract": "ok"}),
        ),
        "Orchestration endpoint escapes API namespace: 'ep'",
    );
    check_ep_err(
        single(
            "ep",
            json!({"route": "/api/v1/orchestrations/x", "method": "PATCH", "response_contract": "ok"}),
        ),
        "Unsupported orchestration HTTP method: 'PATCH'",
    );
    check_ep_err(
        single(
            "ep",
            json!({"route": "/api/v1/orchestrations/x", "method": "GET", "response_contract": "Bad_Name"}),
        ),
        "Invalid orchestration response contract: 'ep'",
    );
    check_ep_err(
        single(
            "ep",
            json!({"route": "/api/v1/orchestrations/<id>", "method": "GET", "response_contract": "ok", "path_args": [["id", -1]]}),
        ),
        "Invalid orchestration path mapping: 'ep'",
    );
    check_ep_err(
        single(
            "ep",
            json!({"route": "/api/v1/orchestrations/<id>", "method": "GET", "response_contract": "ok", "path_args": [["other", 0]]}),
        ),
        "Orchestration path mapping drift: 'ep'",
    );
    check_ep_err(
        single(
            "ep",
            json!({"route": "/api/v1/orchestrations/x", "method": "POST", "response_contract": "ok", "body_arg": 0, "body_args": [["a", 0]]}),
        ),
        "Ambiguous orchestration body mapping: 'ep'",
    );
    check_ep_err(
        single(
            "ep",
            json!({"route": "/api/v1/orchestrations/x", "method": "POST", "response_contract": "ok", "body_arg": 0, "request_options_arg": 0}),
        ),
        "Orchestration request options overlap payload: 'ep'",
    );
    check_ep_err(
        single(
            "ep",
            json!({"route": "/api/v1/orchestrations/x", "method": "POST", "response_contract": "ok", "write_operation": "upsert"}),
        ),
        "Invalid definition write operation: 'ep'",
    );
    check_ep_err(
        single(
            "ep",
            json!({"route": "/api/v1/orchestrations/x", "method": "PUT", "response_contract": "ok", "write_operation": "replace", "write_version_arg": 0}),
        ),
        "Incomplete definition write mapping: 'ep'",
    );
    let mut dup = Map::new();
    dup.insert(
        "a".into(),
        json!({"route": "/api/v1/orchestrations/dup", "method": "GET", "response_contract": "ok"}),
    );
    dup.insert(
        "b".into(),
        json!({"route": "/api/v1/orchestrations/dup", "method": "GET", "response_contract": "ok"}),
    );
    check_ep_err(
        dup,
        "Duplicate orchestration endpoint identity: ('/api/v1/orchestrations/dup', 'GET')",
    );

    // Browser endpoint policy mismatches
    let mut missing_cm = client_methods.clone();
    missing_cm.remove("plan");
    assert_eq!(
        contracts::validate_browser_endpoint_policy(&endpoints, resp_opts, &missing_cm, None),
        Err("Orchestration HTTP/client method contract coverage mismatch".to_string())
    );
    let mut bad_ro = resp_opts.clone();
    bad_ro.remove("plan");
    assert_eq!(
        contracts::validate_browser_endpoint_policy(&endpoints, &bad_ro, client_methods, None),
        Err("Orchestration HTTP/response policy coverage mismatch".to_string())
    );
    let mut empty_cm = client_methods.clone();
    empty_cm.insert("plan".into(), json!(["only_one"]));
    assert_eq!(
        contracts::validate_browser_endpoint_policy(&endpoints, resp_opts, &empty_cm, None),
        Err("Empty orchestration browser client method".to_string())
    );
    let mut empty_ro = resp_opts.clone();
    empty_ro.insert("plan".into(), json!(""));
    assert_eq!(
        contracts::validate_browser_endpoint_policy(&endpoints, &empty_ro, client_methods, None),
        Err("Empty orchestration browser response option".to_string())
    );
    let mut unknown_req = Map::new();
    unknown_req.insert("nonexistent".into(), json!(["ok"]));
    assert_eq!(
        contracts::validate_browser_endpoint_policy(
            &endpoints,
            resp_opts,
            client_methods,
            Some(&unknown_req)
        ),
        Err("Unknown orchestration browser response field policy".to_string())
    );
    let mut dup_req = Map::new();
    dup_req.insert("plan".into(), json!(["ok", "ok"]));
    assert_eq!(
        contracts::validate_browser_endpoint_policy(
            &endpoints,
            resp_opts,
            client_methods,
            Some(&dup_req)
        ),
        Err("Invalid orchestration browser response fields".to_string())
    );
}

#[test]
fn validation_catches_structural_node_edge_subflow_and_topology_defects() {
    // Non-object definition
    let non_obj = validation::validate_definition(&json!([]), 0, &BTreeSet::new());
    assert_eq!(non_obj["ok"], json!(false));
    assert_eq!(
        non_obj["diagnostics"][0]["code"],
        json!("definition.type.object")
    );

    // Overlong name, bad schema, non-array nodes/edges
    let bad_header = validation::validate_definition(
        &json!({
            "schema": "wrong/v0",
            "name": "x".repeat(specs::MAX_NAME_LEN + 1),
            "nodes": "not-array",
            "edges": 123,
        }),
        0,
        &BTreeSet::new(),
    );
    assert_eq!(bad_header["ok"], json!(false));
    let hdr_codes: BTreeSet<&str> = bad_header["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert_eq!(
        hdr_codes,
        BTreeSet::from([
            "definition.schema.unexpected",
            "definition.name.max_length",
            "definition.nodes.type.array",
            "definition.edges.type.array",
        ])
    );

    // Comprehensive node + edge defects
    let messy = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Messy",
        "nodes": [
            "not-an-object",
            {"id": "", "type": "role", "role": "worker"},
            {"id": "s1", "type": "control", "kind": "start"},
            {"id": "s2", "type": "control", "kind": "start"},
            {"id": "e1", "type": "control", "kind": "stop"},
            {"id": "dup", "type": "role", "role": "custom_alien", "params": {
                "tier": "ultra",
                "isolation": "telepathy",
                "emits": "system",
                "objective": "a".repeat(specs::MAX_OBJECTIVE_LEN + 1),
            }},
            {"id": "dup", "type": "role", "params": "bad-params"},
            {"id": "badctrl", "type": "control", "kind": "teleport"},
            {"id": "art", "type": "control", "kind": "artifact", "params": {}},
            {"id": "weird", "type": "widget"},
        ],
        "edges": [
            "bad-edge",
            {"from": "ghost", "to": "e1"},
            {"from": "s1", "to": "s1"},
            {"from": "dup", "to": "s1"},
            {"from": "e1", "to": "dup"},
            {"from": "s1", "to": "dup"},
            {"from": "s1", "to": "dup"},
        ]
    });
    let messy_verdict = validation::validate_definition(&messy, 0, &BTreeSet::new());
    assert_eq!(messy_verdict["ok"], json!(false));
    let codes: BTreeSet<&str> = messy_verdict["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    for expected in [
        "node.type.object",
        "node.id.required",
        "node.id.duplicate",
        "node.params.type.object",
        "node.type.invalid",
        "role.unknown",
        "role.required",
        "role.tier.invalid",
        "role.isolation.invalid",
        "role.objective.max_length",
        "role.emits.invalid",
        "control.kind.invalid",
        "control.kind.max_instances",
        "control.artifact.path.missing",
        "edge.type.object",
        "edge.from.unknown_node",
        "edge.self_loop",
        "edge.target.start",
        "edge.source.stop",
        "edge.duplicate",
    ] {
        assert!(
            codes.contains(expected),
            "missing diagnostic {expected} in {codes:?}"
        );
    }

    // Missing start/stop/agent warnings
    let bare = json!({
        "schema": specs::SCHEMA_ID,
        "name": "NoAnchors",
        "nodes": [{"id": "b", "type": "control", "kind": "barrier"}],
        "edges": []
    });
    let bare_v = validation::validate_definition(&bare, 0, &BTreeSet::new());
    assert_eq!(bare_v["ok"], json!(true));
    let bare_warns: BTreeSet<&str> = bare_v["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert_eq!(
        bare_warns,
        BTreeSet::from([
            "topology.start.missing",
            "topology.stop.missing",
            "topology.agent.missing",
        ])
    );

    // Parallel verdict race: verifier AFTER barrier must NOT trigger warning, while verifier inside region MUST.
    let safe_parallel = json!({
        "schema": specs::SCHEMA_ID,
        "name": "SafeParallel",
        "nodes": [
            {"id": "s", "type": "control", "kind": "start"},
            {"id": "p", "type": "control", "kind": "parallel"},
            {"id": "r1", "type": "role", "role": "researcher"},
            {"id": "r2", "type": "role", "role": "coder"},
            {"id": "j", "type": "control", "kind": "barrier"},
            {"id": "c", "type": "role", "role": "critic"},
            {"id": "e", "type": "control", "kind": "stop"},
        ],
        "edges": [
            {"from": "s", "to": "p"},
            {"from": "p", "to": "r1"},
            {"from": "p", "to": "r2"},
            {"from": "r1", "to": "j"},
            {"from": "r2", "to": "j"},
            {"from": "j", "to": "c"},
            {"from": "c", "to": "e"},
        ]
    });
    let safe_v = validation::validate_definition(&safe_parallel, 0, &BTreeSet::new());
    assert_eq!(safe_v["ok"], json!(true));
    assert_eq!(safe_v["warnings"], json!([]));
}

#[test]
fn validation_subflows_brief_rendering_phases_and_prepare_definition() {
    // Subflow header validation: missing source, recursive ref, empty ref, depth exceeded, bad emits/scope
    let seen = BTreeSet::from(["ancestor-flow".to_string()]);
    let hdr_missing = validation::validate_subflow_node_header(
        "node 'sub'",
        json!({"emits": "bad", "scope": "wide"})
            .as_object()
            .unwrap(),
        0,
        &seen,
        "/nodes/1",
    );
    assert_eq!(hdr_missing["validate_child"], json!(false));
    let missing_codes: BTreeSet<&str> = hdr_missing["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert_eq!(
        missing_codes,
        BTreeSet::from([
            "subflow.emits.invalid",
            "subflow.scope.invalid",
            "subflow.source.required",
        ])
    );

    let hdr_rec = validation::validate_subflow_node_header(
        "node 'sub'",
        json!({"ref": "ancestor-flow"}).as_object().unwrap(),
        0,
        &seen,
        "/nodes/1",
    );
    assert_eq!(hdr_rec["errors"][0]["code"], json!("subflow.ref.recursive"));

    let hdr_empty_ref = validation::validate_subflow_node_header(
        "node 'sub'",
        json!({"ref": ""}).as_object().unwrap(),
        0,
        &seen,
        "/nodes/1",
    );
    assert_eq!(
        hdr_empty_ref["errors"][0]["code"],
        json!("subflow.ref.required")
    );

    let hdr_depth = validation::validate_subflow_node_header(
        "node 'sub'",
        json!({"definition": valid_linear_flow()})
            .as_object()
            .unwrap(),
        specs::MAX_SUBFLOW_DEPTH,
        &seen,
        "/nodes/1",
    );
    assert_eq!(hdr_depth["validate_child"], json!(false));
    assert_eq!(
        hdr_depth["errors"][0]["code"],
        json!("subflow.depth.exceeded")
    );

    // Embedded child diagnostics propagate with prefixed path and message
    let bad_child = json!({
        "schema": specs::SCHEMA_ID,
        "name": "",
        "nodes": [],
        "edges": []
    });
    let parent_with_bad_child = json!({
        "schema": specs::SCHEMA_ID,
        "name": "Parent",
        "nodes": [
            {"id": "s", "type": "control", "kind": "start"},
            {"id": "sub", "type": "subflow", "params": {"definition": bad_child}},
            {"id": "e", "type": "control", "kind": "stop"},
        ],
        "edges": [{"from": "s", "to": "sub"}, {"from": "sub", "to": "e"}]
    });
    let nested_v = validation::validate_definition(&parent_with_bad_child, 0, &BTreeSet::new());
    assert_eq!(nested_v["ok"], json!(false));
    assert!(nested_v["diagnostics"].as_array().unwrap().iter().any(|d| {
        d["code"] == json!("definition.name.required")
            && d["path"] == json!("/nodes/1/params/definition/name")
    }));

    // merge_nested_validation_verdict fallback when diagnostics array is absent
    let merged = validation::merge_nested_validation_verdict(
        &json!({"errors": ["boom"], "warnings": ["careful"]}),
        "sub: ",
        "/nodes/0/params/definition",
        "subflow.child",
    );
    assert_eq!(merged["errors"][0]["code"], json!("subflow.child.error"));
    assert_eq!(merged["errors"][0]["message"], json!("sub: boom"));
    assert_eq!(
        merged["warnings"][0]["code"],
        json!("subflow.child.warning")
    );
    assert_eq!(merged["warnings"][0]["message"], json!("sub: careful"));

    // render_role_brief across field kinds (excluding execution keys model_override/tools)
    let critic_node = json!({
        "type": "role",
        "role": "critic",
        "params": {
            "objective": "Audit changes",
            "must_check": ["tests pass", "no panics"],
            "verdict_format": "pass_fail",
            "adversarial": true,
            "model_override": "gpt-5",
            "tools": ["read_file"],
        }
    });
    let brief = validation::render_role_brief(&critic_node);
    assert_eq!(
        brief,
        "Audit changes\n\n### Must Check\n- tests pass\n- no panics\n\n### Verdict Format\npass_fail\n\n### Adversarial Verification\nYes."
    );
    assert!(!brief.contains("gpt-5"));
    assert!(!brief.contains("read_file"));

    // initial_phase_for_flow & chat_projection_for_flow
    let planner_flow = json!({
        "nodes": [
            {"id": "s", "type": "control", "kind": "start"},
            {"id": "p", "type": "role", "role": "planner"},
            {"id": "e", "type": "control", "kind": "stop"}
        ],
        "edges": [{"from": "s", "to": "p"}, {"from": "p", "to": "e"}]
    });
    assert_eq!(
        validation::initial_phase_for_flow(&planner_flow),
        "planning"
    );
    assert_eq!(
        validation::chat_projection_for_flow(&planner_flow),
        "critic"
    );

    let reviewer_first = json!({
        "nodes": [{"id": "r", "type": "role", "role": "reviewer"}],
        "edges": []
    });
    assert_eq!(
        validation::initial_phase_for_flow(&reviewer_first),
        "reviewing"
    );

    // prepare_definition returns canonical value when valid, None when invalid
    let (canon_ok, insp_ok) = validation::prepare_definition(&valid_linear_flow(), true);
    assert_eq!(insp_ok["ok"], json!(true));
    assert_eq!(insp_ok["plan"]["ok"], json!(true));
    assert_eq!(
        canon_ok.expect("valid flow canonicalizes")["name"],
        json!("Valid Linear Flow")
    );
    let (canon_bad, insp_bad) = validation::prepare_definition(&json!({"name": ""}), false);
    assert!(canon_bad.is_none());
    assert_eq!(insp_bad["ok"], json!(false));
    assert!(insp_bad.get("plan").is_none());
}
