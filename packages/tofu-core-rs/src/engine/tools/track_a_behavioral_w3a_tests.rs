use super::*;

#[test]
fn route_to_project_resolves_live_human_steer_by_id_and_stale_source_turn_excerpt() {
    use crate::engine::storage_v2::WorkerClaim;

    let owner = 211u64;
    let db = IsolatedTofuDb::start("route-steer", owner);
    let client = db.client();
    let root = temp_dir("route-steer-data");
    let home = router_home_path(&root, owner);
    fs::create_dir_all(&home).unwrap();
    create_conv(&client, owner, "router-0", &home, "global_router_l0");

    let mut target_paths = Vec::new();
    for n in 1..=2 {
        let proj = root.join(format!("repo-route-{n}"));
        init_git_repo(&proj);
        let proj_str = normalize_project_path(&proj.to_string_lossy());
        let coord = format!("coord-route-{n}");
        create_conv(&client, owner, &coord, &proj_str, "project_coordinator_l1");
        bind_project(&client, owner, &proj_str, &coord);
        target_paths.push(proj_str);
    }

    let owner_text = "请检查论文图的质量";
    let now = 1_750_200_000_000u64;
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "command_id": "router-live-steer-pair-1",
                "input_projection": {
                    "content": owner_text,
                    "origin": {"initiator": "human"}
                },
                "config": {"model": "test-model", "sessionRole": "global_router_l0"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "Router",
                    "createdAt": now,
                    "settings": {}
                }
            })
            .as_object(),
            Some("router-live-steer-pair-1"),
            None,
        )
        .unwrap();
    let human_turn_id = pair["submittedTurn"]["turnId"].as_str().unwrap().to_owned();
    let reply_turn_id = pair["turn"]["turnId"].as_str().unwrap().to_owned();
    let reply_attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    client
        .command(
            "turn.attempt.bind",
            json!({
                "attempt_id": reply_attempt_id,
                "task_id": "task-router-live-steer",
                "user_id": owner
            })
            .as_object(),
            Some("bind-router-live-steer"),
            None,
        )
        .unwrap();

    let steer_text = "一定一定要让Tofu想办法再去优化机制。你们要配合，让我们的Tofu负责人和论文负责人打通、配合起来。";
    let steer = client
        .command(
            "turn.steer.commit",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "attempt_id": reply_attempt_id,
                "command_id": "router-live-steer-1",
                "text": steer_text,
                "author": {
                    "actor": "human",
                    "text": steer_text
                }
            })
            .as_object(),
            Some("router-live-steer-1"),
            None,
        )
        .unwrap();
    assert_eq!(steer["steered"], json!(true), "{steer}");

    // Transcript projection: the pending steer is visible on the reply Turn immediately.
    let live_turn = client
        .query(
            "turn.get",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "turn_id": reply_turn_id,
                "include_projection": true
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let pending = live_turn
        .pointer("/projection/_userSteerInjects/0")
        .expect("pending steer must be in the reply Turn projection immediately");
    assert_eq!(pending["commandId"], json!("router-live-steer-1"));
    assert_eq!(pending["deliveryState"], json!("pending"));
    assert_eq!(pending["author"]["actor"], json!("human"));
    assert_eq!(pending["author"]["text"], json!(steer_text));

    // A nonhuman steer (e.g. watchdog notice) committed onto the reply must never
    // grant owner authority, even with a matching verbatim excerpt.
    let nonhuman_text = "[Watchdog Notice] nonhuman steering context";
    client
        .command(
            "turn.steer.commit",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "attempt_id": reply_attempt_id,
                "command_id": "router-nonhuman-steer-1",
                "text": nonhuman_text,
                "author": {
                    "actor": "virtual_user",
                    "text": nonhuman_text,
                    "origin": {"initiator": "proactive"}
                }
            })
            .as_object(),
            Some("router-nonhuman-steer-1"),
            None,
        )
        .unwrap();

    // Scope the tool to the live reply Turn so the active steer record resolves
    // exactly as in production execution.
    let router_port = ProductionToolPort::new(
        PathBuf::from(&home),
        owner,
        "task-router-live-steer".to_owned(),
        None,
        None,
    )
    .with_storage(Arc::clone(&client), "router-0".to_owned())
    .with_data_root(root.clone())
    .with_session_role(SessionRole::GlobalRouterL0)
    .with_working_file_sources(
        None,
        &reply_turn_id,
        &reply_attempt_id,
        WorkerClaim {
            worker_id: "worker-router-test".to_owned(),
            fencing_token: 1,
        },
    );

    // 1) source_steer_id alone forwards the live owner steer.
    let (is_err, accepted) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[0],
            "source_steer_id": "router-live-steer-1",
            "owner_excerpt": steer_text
        }),
    );
    assert!(
        !is_err,
        "live human steer must forward by source_steer_id: {accepted}"
    );
    assert_eq!(accepted["ok"], json!(true), "{accepted}");
    assert_eq!(
        accepted["forwarded_from"]["steerId"],
        json!("router-live-steer-1")
    );
    assert_eq!(accepted["forwarded_from"]["turnId"], json!(reply_turn_id));

    // 2) A stale source_turn_id (the Turn that started this reply) with an exact
    //    excerpt from the one active human steer resolves to that steer record.
    let (is_err, resolved) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[1],
            "source_turn_id": human_turn_id,
            "owner_excerpt": "一定一定要让Tofu想办法再去优化机制"
        }),
    );
    assert!(
        !is_err,
        "stale source_turn_id with an exact active-steer excerpt must resolve: {resolved}"
    );
    assert_eq!(resolved["ok"], json!(true), "{resolved}");
    assert_eq!(
        resolved["forwarded_from"]["steerId"],
        json!("router-live-steer-1")
    );
    assert_eq!(resolved["forwarded_from"]["turnId"], json!(reply_turn_id));

    // 3) Explicit nonhuman steer is rejected.
    let (is_err, refused) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[0],
            "source_steer_id": "router-nonhuman-steer-1",
            "owner_excerpt": nonhuman_text
        }),
    );
    assert!(is_err, "nonhuman steer must be refused: {refused}");
    assert_eq!(
        refused["error"],
        json!("source_steer_not_human"),
        "{refused}"
    );

    // 4) A stale source_turn_id whose excerpt matches only a nonhuman steer is
    //    refused; the error names the active human steer id, never the nonhuman one.
    let (is_err, mismatch) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[0],
            "source_turn_id": human_turn_id,
            "owner_excerpt": "[Watchdog Notice]"
        }),
    );
    assert!(
        is_err,
        "nonhuman steer excerpt must not resolve: {mismatch}"
    );
    assert_eq!(
        mismatch["error"],
        json!("owner_excerpt_mismatch"),
        "{mismatch}"
    );
    assert_eq!(
        mismatch["active_steer_id"],
        json!("router-live-steer-1"),
        "{mismatch}"
    );
    assert_eq!(
        mismatch["active_steer_ids"],
        json!(["router-live-steer-1"]),
        "{mismatch}"
    );

    // 5) Two active human steers matching one excerpt are ambiguous and refused
    //    with the active steer ids so the caller can pass source_steer_id.
    client
        .command(
            "turn.steer.commit",
            json!({
                "conversation_id": "router-0",
                "user_id": owner,
                "attempt_id": reply_attempt_id,
                "command_id": "router-live-steer-2",
                "text": "你们要配合把图修好",
                "author": {
                    "actor": "human",
                    "text": "你们要配合把图修好"
                }
            })
            .as_object(),
            Some("router-live-steer-2"),
            None,
        )
        .unwrap();
    let (is_err, ambiguous) = call_tool(
        &router_port,
        "route_to_project",
        json!({
            "project_path": target_paths[0],
            "source_turn_id": human_turn_id,
            "owner_excerpt": "你们要配合"
        }),
    );
    assert!(is_err, "ambiguous active steers must refuse: {ambiguous}");
    assert_eq!(
        ambiguous["error"],
        json!("owner_excerpt_mismatch"),
        "{ambiguous}"
    );
    assert!(ambiguous.get("active_steer_id").is_none(), "{ambiguous}");
    assert_eq!(
        ambiguous["active_steer_ids"],
        json!(["router-live-steer-1", "router-live-steer-2"]),
        "{ambiguous}"
    );
    assert_eq!(
        ambiguous["matched_steer_ids"],
        json!(["router-live-steer-1", "router-live-steer-2"]),
        "{ambiguous}"
    );
}
