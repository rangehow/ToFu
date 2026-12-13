//! Behavioral contracts for My Day goals, decomposition, evidence projection, and mutations.

use serde_json::{json, Value};
use tofu_business_domains::error::RpcError;
use tofu_business_domains::myday::{
    agent_item_id, dispatch, evidence_item_id, goal_view, merge_suggestions, normalized_text,
    progress_view, MyDayState, OPS, SYSTEM_PROMPT,
};

fn call(op: &str, payload: &Value) -> Result<Value, RpcError> {
    let mut state = MyDayState;
    dispatch(&mut state, op, payload)
}

fn assert_value_err(err: RpcError, needle: &str) {
    assert_eq!(err.error_type, "ValueError", "err={err:?}");
    assert!(
        err.message.contains(needle),
        "expected message containing {needle:?}, got {:?}",
        err.message
    );
}

fn assert_storage_err(err: RpcError, expected_code: &str, needle: &str) {
    let resp = err.to_response_map();
    assert_eq!(err.error_type, "StorageError", "resp={resp:?}");
    assert_eq!(
        resp.get("code").and_then(Value::as_str),
        Some(expected_code),
        "resp={resp:?}"
    );
    assert!(
        err.message.contains(needle),
        "expected message containing {needle:?}, got {:?}",
        err.message
    );
}

fn sample_goal_id() -> &'static str {
    "g-0123456789abcdef"
}

fn create_sample_goal(text: &str, now_ms: i64) -> Value {
    call(
        "myday_goal_create",
        &json!({
            "owner": 42,
            "goal_id": sample_goal_id(),
            "text": text,
            "now_ms": now_ms,
        }),
    )
    .expect("create sample goal")
}

fn sample_link() -> Value {
    json!({
        "projectPath": "/workspace/tofu",
        "coordinatorId": "coord-1",
        "sourceAttemptId": "att-1",
        "requestTurnId": "turn-1",
        "label": "Ship Rust Cutover",
    })
}

#[test]
fn contract_info_validate_and_unknown_op_fail_closed() {
    let info = call("myday_contract_info", &json!({})).expect("contract info");
    assert_eq!(info["namespace"], json!("myday.goal.v1"));
    assert_eq!(info["cas_attempts"], json!(8));
    assert_eq!(info["max_items"], json!(128));
    assert_eq!(info["contract"]["$defs"]["goal"]["type"], json!("object"));

    let goal = create_sample_goal("  Ship My Day  ", 1_700_000_000_000);
    let validated = call(
        "myday_validate",
        &json!({"name": "goal", "value": goal.clone()}),
    )
    .expect("valid goal passes contract");
    assert_eq!(validated, goal);
    assert_eq!(validated["text"], json!("Ship My Day"));

    let missing_name = call("myday_validate", &json!({"value": {}})).unwrap_err();
    assert_value_err(missing_name, "missing name");

    let bad_goal = call(
        "myday_validate",
        &json!({"name": "goal", "value": {"id": "not-valid"}}),
    )
    .unwrap_err();
    assert_value_err(bad_goal, "Invalid My Day goal");

    let unknown = call("myday_nonexistent_op", &json!({})).unwrap_err();
    assert_value_err(unknown, "unknown myday op: myday_nonexistent_op");

    // Ensure every declared op name in OPS is wired (not falling through to unknown op).
    assert_eq!(OPS.len(), 27);
    for op in OPS {
        let res = call(op, &json!({}));
        if let Err(err) = res {
            assert_ne!(
                err.message,
                format!("unknown myday op: {op}"),
                "op {op} in OPS is not dispatched"
            );
        }
    }
}

#[test]
fn text_normalization_and_item_ids_are_deterministic_and_unicode_safe() {
    assert_eq!(
        normalized_text("  Ship   Rust_Cutover! v2.0  "),
        "shiprust_cutoverv20"
    );
    assert_eq!(
        normalized_text("完成：测试覆盖率 100%"),
        "完成测试覆盖率100"
    );
    assert_eq!(
        call("myday_normalized_text", &json!({"text": "Alpha / Beta"}))
            .expect("dispatch normalized_text"),
        json!("alphabeta")
    );

    let id_a = agent_item_id(sample_goal_id(), "Write unit tests!");
    let id_b = agent_item_id(sample_goal_id(), "  write   UNIT tests ");
    let id_other_goal = agent_item_id("g-fedcba9876543210", "Write unit tests!");
    assert_eq!(id_a, id_b);
    assert_ne!(id_a, id_other_goal);
    assert!(id_a.starts_with("a-"));
    assert_eq!(id_a.len(), 18);
    assert_eq!(
        call(
            "myday_agent_item_id",
            &json!({"goal_id": sample_goal_id(), "text": "Write unit tests!"})
        )
        .expect("dispatch agent_item_id"),
        json!(id_a)
    );

    let wid = evidence_item_id("assign-42");
    assert!(wid.starts_with("w-"));
    assert_eq!(wid.len(), 18);
    assert_eq!(
        call(
            "myday_evidence_item_id",
            &json!({"assignment_id": "assign-42"})
        )
        .expect("dispatch evidence_item_id"),
        json!(wid)
    );
}

#[test]
fn decompose_prompt_messages_and_item_parsing_cover_kept_declined_and_workers() {
    let prompt = call("myday_decompose_system_prompt", &json!({})).expect("system prompt");
    assert_eq!(prompt, json!(SYSTEM_PROMPT));

    let goal = json!({
        "id": sample_goal_id(),
        "text": "Release v2",
        "items": [
            {"id": "o-1", "text": "Cut release branch", "origin": "owner", "status": "completed"},
            {"id": "o-2", "text": "Verify migration", "origin": "owner", "status": "in_progress"},
            {"id": "a-1", "text": "Accepted suggestion", "origin": "agent", "proposal": "accepted", "status": "pending"},
            {"id": "a-2", "text": "Pending suggestion ignored", "origin": "agent", "proposal": "pending", "status": "pending"},
            {"id": "a-3", "text": "Declined idea", "origin": "agent", "proposal": "dismissed", "status": "pending"},
            {"id": "w-1", "text": "Worker evidence ignored here", "origin": "evidence", "status": "in_progress"},
        ],
    });
    let workers = json!([
        {"title": "Run benchmarks", "state": "in_progress"},
        {"title": "Build artifacts", "state": "completed"},
    ]);
    let msgs = call(
        "myday_decompose_build_messages",
        &json!({"goal": goal, "workers": workers}),
    )
    .expect("build messages");
    let arr = msgs.as_array().expect("two chat messages");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["role"], json!("system"));
    assert_eq!(arr[0]["content"], json!(SYSTEM_PROMPT));
    assert_eq!(arr[1]["role"], json!("user"));
    let user_text = arr[1]["content"].as_str().expect("user content string");
    assert!(user_text.contains("Goal:\nRelease v2"));
    assert!(user_text.contains("- Cut release branch (done)"));
    assert!(user_text.contains("- Verify migration (in progress)"));
    assert!(user_text.contains("- Accepted suggestion (not started)"));
    assert!(!user_text.contains("Pending suggestion ignored"));
    assert!(!user_text.contains("Worker evidence ignored here"));
    assert!(user_text
        .contains("Suggestions the person declined (never propose them again):\n- Declined idea"));
    assert!(user_text.contains("Workers already assigned to this goal:\n- Run benchmarks (in progress)\n- Build artifacts (completed)"));

    // Empty goal renders `(none)` and omits optional declined/workers sections.
    let empty_msgs = call(
        "myday_decompose_build_messages",
        &json!({"goal": {"text": "Empty"}, "workers": []}),
    )
    .expect("empty build messages");
    let empty_user = empty_msgs[1]["content"].as_str().unwrap();
    assert_eq!(
        empty_user,
        "Goal:\nEmpty\n\nItems the person already has:\n(none)"
    );

    // Parse items from wrapped object, bare array, mixed objects/strings, and invalid input.
    let parsed_obj = call(
        "myday_decompose_parse_items",
        &json!({
            "data": {
                "items": [
                    "  Draft changelog  ",
                    {"text": "  Publish tag  "},
                    "   ",
                    {"text": ""},
                    42,
                    {"other": "ignored"},
                ]
            }
        }),
    )
    .expect("parse wrapped items");
    assert_eq!(parsed_obj, json!(["Draft changelog", "Publish tag"]));

    let parsed_arr = call(
        "myday_decompose_parse_items",
        &json!({"data": ["Step one", {"text": "Step two"}]}),
    )
    .expect("parse bare array");
    assert_eq!(parsed_arr, json!(["Step one", "Step two"]));

    let parsed_bad = call(
        "myday_decompose_parse_items",
        &json!({"data": {"items": "not-an-array"}}),
    )
    .expect("non-array returns null");
    assert_eq!(parsed_bad, Value::Null);
}

#[test]
fn worker_evidence_precedence_request_resolution_and_linkable_grouping() {
    let rows = json!([
        // Coordinator row is always excluded.
        {
            "id": "coord-row",
            "request": {"profile": {"mode": "coordinator"}, "recipientId": "c-0", "brief": "Lead"}
        },
        // 1. Revoked beats everything (even accept and superseded).
        {
            "id": "a-revoked",
            "request": {"recipientId": "w-1", "brief": "\n  Revoked task  \nsecond line"},
            "grant": {"revoked": true},
            "review": {"decision": "accept"},
            "execution": {"started": true}
        },
        // 2. Superseded (referenced by reworkOf) beats accept.
        {
            "id": "a-old",
            "request": {"recipientId": "w-2", "brief": "Old attempt"},
            "review": {"decision": "accept"},
            "execution": {"started": true}
        },
        // 3. Accepted beats running/rework.
        {
            "id": "a-accept",
            "request": {
                "recipientId": "w-3",
                "brief": "Accepted replacement",
                "reworkOf": {"assignmentId": "a-old"}
            },
            "review": {"decision": "accept"},
            "execution": {"started": true}
        },
        // 4. Rejected.
        {
            "id": "a-reject",
            "request": {"recipientId": "w-4", "brief": "Rejected work"},
            "review": {"decision": "reject"},
            "execution": {"started": true}
        },
        // 5. No execution -> pending / queued.
        {
            "id": "a-queued",
            "request": {"recipientId": "w-5", "brief": "   \n  "},
            "execution": null
        },
        // 6. Executing and recipient in busy -> in_progress / running (beats rework).
        {
            "id": "a-running",
            "request": {"recipientId": "w-busy", "brief": "Active worker"},
            "review": {"decision": "rework"},
            "execution": {"started": true}
        },
        // 7. Executing, not busy, review == rework -> in_progress / rework.
        {
            "id": "a-rework",
            "request": {"recipientId": "w-6", "brief": "Needs rework"},
            "review": {"decision": "rework"},
            "execution": {"started": true}
        },
        // 8. Executing, not busy, no review -> in_progress / awaiting_review.
        {
            "id": "a-await",
            "request": {"recipientId": "w-7", "brief": "Waiting for review"},
            "execution": {"started": true}
        }
    ]);

    let evidence = call(
        "myday_evidence_worker_evidence",
        &json!({"rows": rows, "busy": ["w-busy"]}),
    )
    .expect("worker evidence");
    let list = evidence.as_array().expect("workers array");
    assert_eq!(list.len(), 8);
    let summary: Vec<(&str, &str, &str, &str)> = list
        .iter()
        .map(|w| {
            (
                w["assignmentId"].as_str().unwrap(),
                w["title"].as_str().unwrap(),
                w["state"].as_str().unwrap(),
                w["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("a-revoked", "Revoked task", "cancelled", "cancelled"),
            ("a-old", "Old attempt", "cancelled", "superseded"),
            ("a-accept", "Accepted replacement", "completed", "accepted"),
            ("a-reject", "Rejected work", "cancelled", "rejected"),
            ("a-queued", "Worker", "pending", "queued"),
            ("a-running", "Active worker", "in_progress", "running"),
            ("a-rework", "Needs rework", "in_progress", "rework"),
            (
                "a-await",
                "Waiting for review",
                "in_progress",
                "awaiting_review"
            ),
        ]
    );

    // Resolve request: without steerId -> needs_request_text = true; with steerId -> false.
    let resolved_plain = call(
        "myday_evidence_resolve_request",
        &json!({
            "project_path": "/ws/p1",
            "source_attempt_id": "att-9",
            "rows": [
                {"request": {"profile": {"mode": "coordinator"}}},
                {
                    "request": {
                        "coordinatorId": "coord-9",
                        "brief": "  Build index  \nextra details",
                        "authorizationSource": {"turnId": "t-9"}
                    }
                }
            ]
        }),
    )
    .expect("resolve plain request");
    assert_eq!(
        resolved_plain,
        json!({
            "link": {
                "projectPath": "/ws/p1",
                "coordinatorId": "coord-9",
                "sourceAttemptId": "att-9",
                "requestTurnId": "t-9",
                "label": "Build index",
            },
            "needs_request_text": true,
        })
    );

    let resolved_steered = call(
        "myday_evidence_resolve_request",
        &json!({
            "project_path": "/ws/p1",
            "source_attempt_id": "att-10",
            "rows": [{
                "request": {
                    "coordinatorId": "coord-9",
                    "brief": "Steered run",
                    "authorizationSource": {"turnId": "t-10", "steerId": "st-1"}
                }
            }]
        }),
    )
    .expect("resolve steered request");
    assert_eq!(resolved_steered["needs_request_text"], json!(false));

    let no_worker_err = call(
        "myday_evidence_resolve_request",
        &json!({"rows": [{"request": {"profile": {"mode": "coordinator"}}}]}),
    )
    .unwrap_err();
    assert_value_err(
        no_worker_err,
        "No Worker of this owner belongs to that request",
    );

    let missing_auth_err = call(
        "myday_evidence_resolve_request",
        &json!({"rows": [{"request": {"coordinatorId": "c"}}]}),
    )
    .unwrap_err();
    assert_value_err(missing_auth_err, "missing authorizationSource");

    // Group linkable requests: aggregates worker count, picks earliest createdAt, flags steered.
    let grouped = call(
        "myday_evidence_group_linkable",
        &json!({
            "project_path": "/ws/p1",
            "coordinator_id": "coord-1",
            "rows": [
                {
                    "grant": {"createdAt": 200},
                    "request": {
                        "coordinatorId": "coord-1",
                        "delegation": {"attemptId": "att-A"},
                        "brief": "First task",
                        "authorizationSource": {"turnId": "t-1"}
                    }
                },
                {
                    "grant": {"createdAt": 150},
                    "request": {
                        "coordinatorId": "coord-1",
                        "delegation": {"attemptId": "att-A"},
                        "brief": "Second worker same attempt",
                        "authorizationSource": {"turnId": "t-1"}
                    }
                },
                {
                    "grant": {"createdAt": 300},
                    "request": {
                        "coordinatorId": "coord-1",
                        "delegation": {"attemptId": "att-B"},
                        "brief": "Delegated run",
                        "authorizationSource": {"turnId": "t-2", "ownerDelegation": {"id": "d-1"}}
                    }
                },
                // Wrong coordinator -> excluded.
                {
                    "grant": {"createdAt": 100},
                    "request": {
                        "coordinatorId": "coord-other",
                        "delegation": {"attemptId": "att-C"},
                        "brief": "Ignored"
                    }
                }
            ]
        }),
    )
    .expect("group linkable");
    assert_eq!(
        grouped,
        json!([
            {
                "projectPath": "/ws/p1",
                "coordinatorId": "coord-1",
                "sourceAttemptId": "att-A",
                "requestTurnId": "t-1",
                "createdAt": 150_000,
                "workers": 2,
                "label": "First task",
                "steered": false,
            },
            {
                "projectPath": "/ws/p1",
                "coordinatorId": "coord-1",
                "sourceAttemptId": "att-B",
                "requestTurnId": "t-2",
                "createdAt": 300_000,
                "workers": 1,
                "label": "Delegated run",
                "steered": true,
            }
        ])
    );
}

#[test]
fn coord_page_and_goal_storage_validation_enforce_owner_isolation_and_monotonicity() {
    let valid_coord = call(
        "myday_evidence_validate_coord_page",
        &json!({
            "prefix": "42:",
            "after": "42:a",
            "user_id": 42,
            "limit": 2,
            "rows": [
                {"key": "42:b", "value": {"user_id": 42, "projectPath": "/ws/b"}},
                {"key": "42:c", "value": {"user_id": 42, "projectPath": "/ws/c"}},
            ]
        }),
    )
    .expect("valid coord page");
    assert_eq!(
        valid_coord,
        json!({"projects": ["/ws/b", "/ws/c"], "next_after": "42:c", "done": false})
    );

    // Exceeding limit fails closed.
    let over_limit = call(
        "myday_evidence_validate_coord_page",
        &json!({
            "prefix": "42:",
            "user_id": 42,
            "limit": 1,
            "rows": [
                {"key": "42:a", "value": {"user_id": 42, "projectPath": "/a"}},
                {"key": "42:b", "value": {"user_id": 42, "projectPath": "/b"}},
            ]
        }),
    )
    .unwrap_err();
    assert_storage_err(
        over_limit,
        "database_integrity",
        "Invalid coordination binding page",
    );

    // Prefix escape, non-monotonic key, or wrong user_id fails closed.
    for bad_rows in [
        json!([{"key": "99:a", "value": {"user_id": 42, "projectPath": "/a"}}]),
        json!([{"key": "42:a", "value": {"user_id": 42, "projectPath": "/a"}}]),
        json!([{"key": "42:b", "value": {"user_id": 99, "projectPath": "/b"}}]),
        json!([{"key": "42:b", "value": {"user_id": 42, "projectPath": 123}}]),
    ] {
        let err = call(
            "myday_evidence_validate_coord_page",
            &json!({
                "prefix": "42:",
                "after": "42:a",
                "user_id": 42,
                "limit": 10,
                "rows": bad_rows,
            }),
        )
        .unwrap_err();
        assert_storage_err(
            err,
            "database_integrity",
            "Coordination binding page escaped its owner",
        );
    }

    // Goal key checks.
    assert_eq!(
        call(
            "myday_goal_check_key",
            &json!({"prefix": "42:", "goal_id": sample_goal_id()})
        )
        .expect("valid goal key"),
        json!(format!("42:{}", sample_goal_id()))
    );
    for bad_id in [
        json!("g-short"),
        json!("g-0123456789ABCDEF"),
        json!("x-0123456789abcdef"),
        json!("g-0123456789abcdeg"),
        Value::Null,
    ] {
        let err = call(
            "myday_goal_check_key",
            &json!({"prefix": "42:", "goal_id": bad_id}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "GoalNotFound");
        assert_eq!(err.message, "Unknown goal");
    }

    // Validate row and page.
    let goal = create_sample_goal("Goal A", 1_700_000_000_000);
    let row_ok = call(
        "myday_goal_validate_row",
        &json!({"owner": 42, "row": {"version": 3, "value": goal.clone()}}),
    )
    .expect("valid goal row");
    assert_eq!(row_ok["version"], json!(3));
    assert_eq!(row_ok["value"], goal);

    let missing_row = call(
        "myday_goal_validate_row",
        &json!({"owner": 42, "row": null}),
    )
    .unwrap_err();
    assert_eq!(missing_row.error_type, "GoalNotFound");

    let bad_ver = call(
        "myday_goal_validate_row",
        &json!({"owner": 42, "row": {"version": 0, "value": goal.clone()}}),
    )
    .unwrap_err();
    assert_storage_err(
        bad_ver,
        "database_integrity",
        "Invalid My Day goal record version",
    );

    let wrong_owner = call(
        "myday_goal_validate_row",
        &json!({"owner": 99, "row": {"version": 1, "value": goal.clone()}}),
    )
    .unwrap_err();
    assert_storage_err(
        wrong_owner,
        "database_integrity",
        "Invalid My Day goal record",
    );

    let page_ok = call(
        "myday_goal_validate_page",
        &json!({
            "owner": 42,
            "prefix": "42:",
            "after": "",
            "limit": 10,
            "rows": [{"key": format!("42:{}", sample_goal_id()), "value": goal.clone()}],
        }),
    )
    .expect("valid goal page");
    assert_eq!(page_ok["done"], json!(true));
    assert_eq!(page_ok["goals"].as_array().unwrap().len(), 1);

    let escaped_page = call(
        "myday_goal_validate_page",
        &json!({
            "owner": 42,
            "prefix": "42:",
            "after": "42:z",
            "limit": 10,
            "rows": [{"key": format!("42:{}", sample_goal_id()), "value": goal}],
        }),
    )
    .unwrap_err();
    assert_storage_err(
        escaped_page,
        "database_integrity",
        "My Day goal page escaped its owner",
    );
}

#[test]
fn merge_suggestions_deduplicates_prunes_untouched_preserves_decisions_and_caps_max_items() {
    let base = create_sample_goal("Ship quality tests", 1_000);
    // Add an owner item first.
    let with_owner = call(
        "myday_goal_mutate_add_item",
        &json!({"goal": base, "item_id": "o-1", "text": "Write   core   specs", "now_ms": 1_001}),
    )
    .expect("add owner item");

    // First decomposition adds 2 distinct suggestions (deduping punctuation/case & owner overlap).
    let merged1 = merge_suggestions(
        &with_owner,
        &[
            json!("write core specs!"), // duplicates owner item
            json!("  Audit   coverage  "),
            json!("audit coverage!"), // duplicates previous suggestion
            json!("Review edge cases"),
            json!("!!!"), // empty after normalization -> skipped
        ],
        2_000,
    )
    .expect("first merge");
    let items1 = merged1["items"].as_array().unwrap();
    assert_eq!(items1.len(), 3);
    assert_eq!(items1[1]["text"], json!("Audit coverage"));
    assert_eq!(items1[1]["origin"], json!("agent"));
    assert_eq!(items1[1]["proposal"], json!("pending"));
    assert_eq!(items1[2]["text"], json!("Review edge cases"));

    // Repeating identical suggestions is a no-op returning Null.
    let noop = merge_suggestions(
        &merged1,
        &[json!("Audit coverage"), json!("Review edge cases")],
        2_500,
    )
    .expect("noop merge");
    assert_eq!(noop, Value::Null);

    // Accept the first suggestion so it is no longer untouched; leave the second untouched.
    let accepted_id = items1[1]["id"].as_str().unwrap().to_owned();
    let with_accepted = call(
        "myday_goal_mutate_update_item",
        &json!({
            "goal": merged1,
            "item_id": accepted_id,
            "proposal": "accepted",
            "now_ms": 2_600,
        }),
    )
    .expect("accept suggestion");

    // Second merge drops untouched "Review edge cases", keeps accepted "Audit coverage", adds "Publish notes".
    let merged2 = call(
        "myday_goal_mutate_record_decomposition",
        &json!({
            "goal": with_accepted,
            "texts": ["Publish notes"],
            "now_ms": 3_000,
        }),
    )
    .expect("record decomposition");
    assert_eq!(merged2["decomposedAt"], json!(3_000));
    let texts2: Vec<&str> = merged2["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts2,
        vec!["Write core specs", "Audit coverage", "Publish notes"]
    );

    // Max items cap (128): proposing 140 unique items truncates at 128 total.
    let many_texts: Vec<Value> = (0..140)
        .map(|i| json!(format!("Unique step {i}")))
        .collect();
    let capped = merge_suggestions(&base, &many_texts, 4_000).expect("capped merge");
    assert_eq!(capped["items"].as_array().unwrap().len(), 128);

    // Adding a 129th item via mutate_add_item is refused with exact capacity message.
    let over_cap = call(
        "myday_goal_mutate_add_item",
        &json!({"goal": capped, "item_id": "o-129", "text": "Overflow", "now_ms": 4_001}),
    )
    .unwrap_err();
    assert_value_err(over_cap, "A goal holds at most 128 items");

    // Invalid now_ms fails closed on dispatch.
    let bad_now = call(
        "myday_merge_suggestions",
        &json!({"goal": base, "texts": ["One"], "now_ms": "not-an-int"}),
    )
    .unwrap_err();
    assert_value_err(bad_now, "invalid now_ms");
}

#[test]
fn goal_mutations_enforce_lifecycle_overrides_adoption_and_link_invariants() {
    let g0 = create_sample_goal("Initial goal", 1_000);

    // Edit: error on empty edit, no-op returns Null, archive sets archivedAt, restore clears it.
    let empty_edit = call(
        "myday_goal_mutate_edit",
        &json!({"goal": g0, "now_ms": 1_100}),
    )
    .unwrap_err();
    assert_value_err(empty_edit, "Nothing to change");

    let noop_edit = call(
        "myday_goal_mutate_edit",
        &json!({"goal": g0, "text": "  Initial goal  ", "now_ms": 1_100}),
    )
    .expect("noop edit");
    assert_eq!(noop_edit, Value::Null);

    let archived = call(
        "myday_goal_mutate_edit",
        &json!({"goal": g0, "text": "Renamed", "state": "archived", "now_ms": 1_200}),
    )
    .expect("archive goal");
    assert_eq!(archived["text"], json!("Renamed"));
    assert_eq!(archived["state"], json!("archived"));
    assert_eq!(archived["archivedAt"], json!(1_200));

    let restored = call(
        "myday_goal_mutate_edit",
        &json!({"goal": archived, "state": "active", "now_ms": 1_300}),
    )
    .expect("restore goal");
    assert_eq!(restored["state"], json!("active"));
    assert_eq!(restored["archivedAt"], Value::Null);

    // Add owner item and exercise status transitions: pending -> in_progress -> completed -> pending.
    let g1 = call(
        "myday_goal_mutate_add_item",
        &json!({"goal": restored, "item_id": "o-1", "text": "Task one", "now_ms": 1_400}),
    )
    .expect("add item");
    let g2 = call(
        "myday_goal_mutate_update_item",
        &json!({"goal": g1, "item_id": "o-1", "status": "in_progress", "now_ms": 1_500}),
    )
    .expect("start item");
    assert_eq!(g2["items"][0]["status"], json!("in_progress"));
    assert_eq!(g2["items"][0]["startedAt"], json!(1_500));
    assert_eq!(g2["items"][0]["completedAt"], Value::Null);
    assert_eq!(g2["items"][0]["manual"], json!(true));

    // Re-applying identical status when already manual is a no-op returning Null.
    let noop_status = call(
        "myday_goal_mutate_update_item",
        &json!({"goal": g2, "item_id": "o-1", "status": "in_progress", "now_ms": 1_550}),
    )
    .expect("noop status");
    assert_eq!(noop_status, Value::Null);

    let g3 = call(
        "myday_goal_mutate_update_item",
        &json!({"goal": g2, "item_id": "o-1", "status": "completed", "now_ms": 1_600}),
    )
    .expect("complete item");
    assert_eq!(g3["items"][0]["completedAt"], json!(1_600));
    assert_eq!(g3["items"][0]["startedAt"], json!(1_500));

    // Link request, create evidence override, verify restrictions, and follow_evidence.
    let g_linked = call(
        "myday_goal_mutate_link",
        &json!({"goal": g3, "link": sample_link(), "now_ms": 1_700}),
    )
    .expect("link request");
    assert_eq!(g_linked["link"]["linkedAt"], json!(1_700));

    // Linking identical (sourceAttemptId, projectPath) is a no-op returning Null.
    let relink_noop = call(
        "myday_goal_mutate_link",
        &json!({"goal": g_linked, "link": sample_link(), "now_ms": 1_750}),
    )
    .expect("relink noop");
    assert_eq!(relink_noop, Value::Null);

    let wid = evidence_item_id("asgn-1");
    // Mismatched evidence assignmentId refused.
    let bad_ev = call(
        "myday_goal_mutate_update_item",
        &json!({
            "goal": g_linked,
            "item_id": wid,
            "status": "completed",
            "evidence": {"assignmentId": "asgn-other", "title": "Wrong"},
            "now_ms": 1_800,
        }),
    )
    .unwrap_err();
    assert_value_err(bad_ev, "The Worker evidence does not match this item");

    // Matching evidence creates override item.
    let g_ov = call(
        "myday_goal_mutate_update_item",
        &json!({
            "goal": g_linked,
            "item_id": wid,
            "status": "completed",
            "evidence": {"assignmentId": "asgn-1", "title": "Worker job"},
            "now_ms": 1_800,
        }),
    )
    .expect("create evidence override");
    assert_eq!(g_ov["items"][1]["id"], json!(wid));
    assert_eq!(g_ov["items"][1]["origin"], json!("evidence"));
    assert_eq!(g_ov["items"][1]["status"], json!("completed"));
    assert_eq!(g_ov["items"][1]["manual"], json!(true));

    // Evidence item title cannot be edited and cannot be removed directly.
    let edit_ev_title = call(
        "myday_goal_mutate_update_item",
        &json!({"goal": g_ov, "item_id": wid, "text": "Rename", "now_ms": 1_850}),
    )
    .unwrap_err();
    assert_value_err(edit_ev_title, "A linked Worker item keeps its Worker title");

    let remove_ev = call(
        "myday_goal_mutate_remove_item",
        &json!({"goal": g_ov, "item_id": wid}),
    )
    .unwrap_err();
    assert_value_err(
        remove_ev,
        "A linked Worker cannot be removed; unlink the request instead",
    );

    // follow_evidence on non-evidence item is refused; on evidence item deletes override;
    // on absent `w-*` item returns Null.
    let follow_owner = call(
        "myday_goal_mutate_update_item",
        &json!({"goal": g_ov, "item_id": "o-1", "follow_evidence": true, "now_ms": 1_860}),
    )
    .unwrap_err();
    assert_value_err(follow_owner, "Only a linked Worker item follows evidence");

    let g_followed = call(
        "myday_goal_mutate_update_item",
        &json!({"goal": g_ov, "item_id": wid, "follow_evidence": true, "now_ms": 1_870}),
    )
    .expect("follow evidence removes override");
    assert_eq!(g_followed["items"].as_array().unwrap().len(), 1);

    let follow_absent = call(
        "myday_goal_mutate_update_item",
        &json!({"goal": g_followed, "item_id": wid, "follow_evidence": true, "now_ms": 1_880}),
    )
    .expect("follow absent w-* is noop");
    assert_eq!(follow_absent, Value::Null);

    // Unlink removes link & any stored evidence overrides; second unlink returns Null.
    let g_unlinked = call("myday_goal_mutate_unlink", &json!({"goal": g_ov})).expect("unlink");
    assert_eq!(g_unlinked["link"], Value::Null);
    assert_eq!(g_unlinked["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        call("myday_goal_mutate_unlink", &json!({"goal": g_unlinked})).expect("second unlink"),
        Value::Null
    );

    // Suggestions: bulk decide, single remove -> dismiss, dismissed edit refusal, invalid inputs.
    let g_sug = merge_suggestions(&g_unlinked, &[json!("Sug A"), json!("Sug B")], 1_900)
        .expect("merge suggestions");
    let sug_a_id = g_sug["items"][1]["id"].as_str().unwrap().to_owned();
    let g_dismissed_a = call(
        "myday_goal_mutate_remove_item",
        &json!({"goal": g_sug, "item_id": sug_a_id}),
    )
    .expect("dismiss suggestion via remove");
    assert_eq!(g_dismissed_a["items"][1]["proposal"], json!("dismissed"));

    // Second remove of dismissed suggestion returns Null.
    assert_eq!(
        call(
            "myday_goal_mutate_remove_item",
            &json!({"goal": g_dismissed_a, "item_id": sug_a_id})
        )
        .expect("idempotent dismiss"),
        Value::Null
    );

    // Updating a dismissed suggestion fails closed.
    let edit_dismissed = call(
        "myday_goal_mutate_update_item",
        &json!({"goal": g_dismissed_a, "item_id": sug_a_id, "status": "completed", "now_ms": 1_950}),
    )
    .unwrap_err();
    assert_value_err(edit_dismissed, "This suggestion was dismissed");

    // Decide remaining pending suggestions.
    let g_accepted_all = call(
        "myday_goal_mutate_decide_suggestions",
        &json!({"goal": g_dismissed_a, "decision": "accept"}),
    )
    .expect("accept pending suggestions");
    assert_eq!(g_accepted_all["items"][2]["proposal"], json!("accepted"));
    // No pending left -> Null.
    assert_eq!(
        call(
            "myday_goal_mutate_decide_suggestions",
            &json!({"goal": g_accepted_all, "decision": "dismiss"})
        )
        .expect("no pending left"),
        Value::Null
    );

    // Invalid status, invalid proposal, invalid decision, unknown item.
    assert_value_err(
        call(
            "myday_goal_mutate_update_item",
            &json!({"goal": g_accepted_all, "item_id": "o-1", "status": "bogus", "now_ms": 2_000}),
        )
        .unwrap_err(),
        "status must be pending, in_progress or completed",
    );
    assert_value_err(
        call(
            "myday_goal_mutate_update_item",
            &json!({"goal": g_accepted_all, "item_id": "o-1", "proposal": "dismissed", "now_ms": 2_000}),
        )
        .unwrap_err(),
        "proposal can only be accepted",
    );
    assert_value_err(
        call(
            "myday_goal_mutate_update_item",
            &json!({"goal": g_accepted_all, "item_id": "o-1", "proposal": "accepted", "now_ms": 2_000}),
        )
        .unwrap_err(),
        "Only a suggestion can be accepted",
    );
    assert_value_err(
        call(
            "myday_goal_mutate_decide_suggestions",
            &json!({"goal": g_accepted_all, "decision": "defer"}),
        )
        .unwrap_err(),
        "decision must be accept or dismiss",
    );
    assert_value_err(
        call(
            "myday_goal_mutate_remove_item",
            &json!({"goal": g_accepted_all, "item_id": "missing"}),
        )
        .unwrap_err(),
        "Unknown item",
    );
    // Remove owner item deletes it from items array.
    let after_rm_owner = call(
        "myday_goal_mutate_remove_item",
        &json!({"goal": g_accepted_all, "item_id": "o-1"}),
    )
    .expect("remove owner item");
    assert_eq!(after_rm_owner["items"].as_array().unwrap().len(), 2);
}

#[test]
fn goal_view_and_progress_view_project_live_evidence_overrides_and_unavailable_requests() {
    let w1_id = evidence_item_id("asgn-live-1");
    let orphan_id = evidence_item_id("asgn-orphan");
    let goal = json!({
        "version": 1,
        "owner": 42,
        "id": sample_goal_id(),
        "text": "Ship dashboard",
        "origin": "owner",
        "state": "active",
        "createdAt": 1_000,
        "updatedAt": 2_000,
        "archivedAt": null,
        "decomposedAt": 1_500,
        "link": sample_link(),
        "items": [
            {"id": "o-1", "text": "Owner done", "origin": "owner", "status": "completed", "manual": true, "createdAt": 1_000, "statusChangedAt": 1_100, "startedAt": 1_050, "completedAt": 1_100},
            {"id": "a-pend", "text": "Pending sug", "origin": "agent", "proposal": "pending", "status": "pending", "manual": false, "createdAt": 1_000, "statusChangedAt": 1_000, "startedAt": null, "completedAt": null},
            {"id": "a-dism", "text": "Dismissed sug", "origin": "agent", "proposal": "dismissed", "status": "pending", "manual": false, "createdAt": 1_000, "statusChangedAt": 1_000, "startedAt": null, "completedAt": null},
            {"id": w1_id, "text": "Manual override title", "origin": "evidence", "assignmentId": "asgn-live-1", "status": "completed", "manual": true, "createdAt": 1_200, "statusChangedAt": 1_200, "startedAt": null, "completedAt": 1_200},
            {"id": orphan_id, "text": "Orphan override", "origin": "evidence", "assignmentId": "asgn-orphan", "status": "pending", "manual": true, "createdAt": 1_250, "statusChangedAt": 1_250, "startedAt": null, "completedAt": null},
        ]
    });

    let request_ok = json!({
        "available": true,
        "settled": false,
        "workers": [
            {"assignmentId": "asgn-live-1", "conversationId": "c-1", "title": "Live 1", "review": null, "state": "in_progress", "reason": "running"},
            {"assignmentId": "asgn-live-2", "conversationId": "c-2", "title": "Live 2", "review": null, "state": "in_progress", "reason": "running"},
            {"assignmentId": "asgn-live-3", "conversationId": "c-3", "title": "Cancelled worker", "review": "reject", "state": "cancelled", "reason": "rejected"},
        ]
    });

    let view = goal_view(&goal, Some(&request_ok), true);
    assert_eq!(view["decomposing"], json!(true));
    assert_eq!(
        view["request"],
        json!({"available": true, "settled": false, "workers": 3, "reason": null})
    );
    let items = view["items"].as_array().unwrap();
    // Dismissed suggestion is excluded; 1 owner + 1 pending agent + 3 live workers + 1 orphan = 6 items.
    assert_eq!(items.len(), 6);
    assert!(!items.iter().any(|it| it["id"] == json!("a-dism")));

    // Live worker 1 uses stored manual override ("completed") while attaching live evidence metadata.
    let live1 = items.iter().find(|it| it["id"] == json!(w1_id)).unwrap();
    assert_eq!(live1["status"], json!("completed"));
    assert_eq!(live1["manual"], json!(true));
    assert_eq!(live1["evidence"]["state"], json!("in_progress"));
    assert_eq!(live1["counted"], json!(true));

    // Cancelled worker is not counted.
    let live3 = items
        .iter()
        .find(|it| it["id"] == json!(evidence_item_id("asgn-live-3")))
        .unwrap();
    assert_eq!(live3["counted"], json!(false));

    // Progress: counted = o-1 (completed) + live1 override (completed) + live2 (in_progress) + orphan (pending) = 4.
    // completed = 2 -> percent = 50. suggested = 1 (a-pend).
    assert_eq!(
        view["progress"],
        json!({
            "counted": 4,
            "completed": 2,
            "inProgress": 1,
            "pending": 1,
            "suggested": 1,
            "percent": 50,
        })
    );

    // Unavailable linked request sets percent to Null and falls back to default reason when missing.
    let view_unavail = call(
        "myday_goal_view",
        &json!({"goal": goal, "request": {"available": false, "reason": ""}, "decomposing": false}),
    )
    .expect("unavailable goal view");
    assert_eq!(view_unavail["progress"]["percent"], Value::Null);
    assert_eq!(
        view_unavail["request"],
        json!({
            "available": false,
            "settled": false,
            "workers": 0,
            "reason": "Evidence was not read",
        })
    );

    // Direct progress_view with complete=false yields percent=Null even when counted > 0.
    let prog = progress_view(
        &[json!({"counted": true, "status": "completed", "origin": "owner"})],
        false,
    );
    assert_eq!(prog["percent"], Value::Null);
    assert_eq!(
        call(
            "myday_goal_progress",
            &json!({"items": [{"counted": true, "status": "completed", "origin": "owner"}], "complete": true})
        )
        .expect("dispatch progress"),
        json!({"counted": 1, "completed": 1, "inProgress": 0, "pending": 0, "suggested": 0, "percent": 100})
    );
}
