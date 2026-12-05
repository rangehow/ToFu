//! Executable specifications for the desktop bridge state authority.

use serde_json::{json, Value};

use crate::rpc::RpcEngine;

#[test]
fn pending_count_is_scoped_to_the_current_agent_bindings() {
    use crate::state::{DesktopEngine, NewCommand};

    let engine = DesktopEngine::default();
    for (id, owner, agent) in [
        ("current", "owner-tenant", Some("binding")),
        ("retired", "owner-tenant", Some("old-binding")),
        ("foreign", "other-owner-tenant", Some("binding")),
        ("unclaimed", "owner-tenant", None),
    ] {
        engine.enqueue_command(NewCommand {
            cmd_type: "desktop_read_file".into(),
            params: json!({}),
            target_agent_id: agent.map(str::to_owned),
            user_id: owner.into(),
            cmd_id: id.into(),
            ttl: None,
            stream_limits: None,
            fire_and_forget: false,
            now: 1.0,
        }).unwrap();
    }
    let bindings = ["binding".to_owned()].into_iter().collect();
    assert_eq!(engine.pending_commands_count(), 4);
    assert_eq!(engine.pending_commands_for_agents("owner-tenant", &bindings), 1);
    engine.retire_command("current");
    assert_eq!(engine.pending_commands_for_agents("owner-tenant", &bindings), 0);
}

fn engine() -> RpcEngine {
    RpcEngine::new()
}

fn call(engine: &mut RpcEngine, op: &str, payload: Value) -> Value {
    engine.dispatch(op, &payload).expect("op succeeds")
}

fn register(engine: &mut RpcEngine, agent_id: &str, now: f64, meta: Value) {
    call(
        engine,
        "desktop.agent.register",
        json!({
            "agent_id": agent_id,
            "meta": meta,
            "user_id": "1",
            "key_id": "key-1",
            "now": now,
        }),
    );
}

fn enqueue(engine: &mut RpcEngine, cmd_id: &str, cmd_type: &str, target: &str, now: f64) {
    call(
        engine,
        "desktop.command.enqueue",
        json!({
            "cmd_id": cmd_id,
            "cmd_type": cmd_type,
            "params": {},
            "target_agent_id": target,
            "user_id": "1",
            "now": now,
        }),
    );
}

fn tiers() -> Value {
    json!({"read": true, "write": true, "exec": true, "gui": true, "egress": true, "codex_login": true})
}

fn take(engine: &mut RpcEngine, agent_id: &str, user_id: &str, now: f64) -> Vec<Value> {
    call(
        engine,
        "desktop.command.take_pending",
        json!({
            "agent_id": agent_id,
            "user_id": user_id,
            "home_tiers": tiers(),
            "now": now,
        }),
    )
    .as_array()
    .cloned()
    .unwrap_or_default()
}

#[test]
fn config_matches_contracts() {
    let mut engine = engine();
    let config = call(&mut engine, "desktop.config", json!({}));
    assert_eq!(config["protocol_version"], json!(3));
    assert_eq!(config["connected_window_s"], json!(15.0));
    assert_eq!(config["command_ttl_s"], json!(90.0));
    assert_eq!(config["command_batch_limit"], json!(256));
}

#[test]
fn agent_registration_records_identity_and_liveness() {
    let mut engine = engine();
    register(
        &mut engine,
        "agent-A",
        100.0,
        json!({
            "name": "macbook",
            "platform": "linux",
            "capabilities": {"write": true, "exec": false},
            "share_roots": [{"name": "app", "path": "/code/app"}],
        }),
    );

    let online = call(&mut engine, "desktop.agent.online", json!({"now": 114.9}));
    let agents = online.as_array().expect("online list");
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["agent_id"], json!("agent-A"));
    assert_eq!(agents[0]["user_id"], json!("1"));
    assert_eq!(agents[0]["name"], json!("macbook"));
    assert_eq!(
        agents[0]["capabilities"],
        json!({"write": true, "exec": false})
    );
    assert_eq!(
        agents[0]["share_roots"],
        json!([{"name": "app", "path": "/code/app"}])
    );
    assert!(
        agents[0].get("active_command_ids").is_none(),
        "internal active ids never leak"
    );

    assert!(
        call(&mut engine, "desktop.time.connected", json!({"now": 114.9})).as_bool() == Some(true)
    );
    assert!(
        call(&mut engine, "desktop.time.connected", json!({"now": 115.0})).as_bool() == Some(false)
    );
    assert_eq!(
        call(&mut engine, "desktop.agent.online", json!({"now": 115.0})),
        json!([])
    );
    let listed = call(
        &mut engine,
        "desktop.agent.list",
        json!({"now": 115.0, "user_id": "1"}),
    );
    assert_eq!(listed[0]["online"], json!(false));
}

#[test]
fn heartbeat_preserves_known_fields_and_reconnect_bumps_epoch() {
    let mut engine = engine();
    register(
        &mut engine,
        "agent-A",
        100.0,
        json!({"name": "mac", "version": "2.0"}),
    );
    let first = call(
        &mut engine,
        "desktop.agent.get",
        json!({"agent_id": "agent-A"}),
    );
    assert_eq!(first["connection_epoch"], json!(1));
    assert_eq!(first["connected_at"], json!(100.0));

    let connection = call(
        &mut engine,
        "desktop.agent.register",
        json!({
            "agent_id": "agent-A",
            "meta": {"name": "mac"},
            "user_id": "1",
            "key_id": "key-1",
            "now": 105.0,
        }),
    );
    assert_eq!(connection, Value::Null);
    let heartbeat = call(
        &mut engine,
        "desktop.agent.get",
        json!({"agent_id": "agent-A"}),
    );
    assert_eq!(heartbeat["version"], json!("2.0"));
    assert_eq!(heartbeat["connection_epoch"], json!(1));

    let reconnected = call(
        &mut engine,
        "desktop.agent.register",
        json!({
            "agent_id": "agent-A",
            "meta": {"name": "mac", "version": "2.1"},
            "user_id": "1",
            "key_id": "key-1",
            "now": 130.0,
        }),
    );
    assert_eq!(reconnected["agent_id"], json!("agent-A"));
    assert_eq!(reconnected["connection_epoch"], json!(2));
    assert_eq!(reconnected["connected_at"], json!(130.0));
    let record = call(
        &mut engine,
        "desktop.agent.get",
        json!({"agent_id": "agent-A"}),
    );
    assert_eq!(record["connection_epoch"], json!(2));
    assert_eq!(record["last_seen"], json!(130.0));
}

#[test]
fn targeted_commands_reach_only_the_target_and_become_claimed() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({"name": "mac"}));
    register(&mut engine, "agent-B", 100.0, json!({"name": "win"}));
    enqueue(&mut engine, "cmd-1", "desktop_list_files", "agent-A", 101.0);

    assert!(take(&mut engine, "agent-B", "1", 102.0).is_empty());
    let batch = take(&mut engine, "agent-A", "1", 102.0);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0]["id"], json!("cmd-1"));
    assert_eq!(batch[0]["target_agent_id"], json!("agent-A"));
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.get",
            json!({"cmd_id": "cmd-1"})
        )["claimed_agent_id"],
        json!("agent-A")
    );
    assert_eq!(
        call(&mut engine, "desktop.command.pending_count", json!({})),
        json!(1)
    );
}

#[test]
fn cancel_commands_sort_ahead_of_normal_work() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({"name": "mac"}));
    enqueue(&mut engine, "work", "desktop_system_info", "agent-A", 101.0);
    enqueue(&mut engine, "cancel", "egress_cancel", "agent-A", 101.0);
    let batch = take(&mut engine, "agent-A", "1", 102.0);
    assert_eq!(
        batch
            .iter()
            .map(|row| row["id"].clone())
            .collect::<Vec<_>>(),
        vec![json!("cancel"), json!("work")]
    );
}

#[test]
fn unaddressed_commands_use_the_owner_singleton_only() {
    let mut engine = engine();
    call(
        &mut engine,
        "desktop.agent.register",
        json!({"agent_id": "agent-A", "meta": {"name": "mac"}, "user_id": "1", "now": 100.0}),
    );
    call(
        &mut engine,
        "desktop.agent.register",
        json!({"agent_id": "agent-B", "meta": {"name": "win"}, "user_id": "2", "now": 100.0}),
    );
    call(
        &mut engine,
        "desktop.command.enqueue",
        json!({"cmd_id": "cmd-1", "cmd_type": "desktop_list_files", "params": {}, "user_id": "1", "now": 101.0}),
    );
    assert!(take(&mut engine, "agent-B", "2", 102.0).is_empty());
    assert_eq!(
        take(&mut engine, "agent-A", "1", 102.0)[0]["id"],
        json!("cmd-1")
    );
}

#[test]
fn many_devices_without_a_target_are_refused_before_enqueue() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({"name": "mac"}));
    register(&mut engine, "agent-B", 100.0, json!({"name": "win"}));
    let error = call(
        &mut engine,
        "desktop.command.addressing_error",
        json!({"target_agent_id": null, "user_id": "1", "now": 101.0}),
    );
    let message = error.as_str().expect("refusal");
    assert!(message.contains("device"));
    assert!(message.contains("mac (agent agent-A)"));
    assert!(message.contains("win (agent agent-B)"));

    let offline = call(
        &mut engine,
        "desktop.command.addressing_error",
        json!({"target_agent_id": "missing", "user_id": "1", "now": 101.0}),
    );
    assert!(offline.as_str().unwrap().contains("missing"));
}

#[test]
fn command_batch_stays_within_the_contract_ceiling() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    for index in 0..300 {
        enqueue(
            &mut engine,
            &format!("cmd-{index}"),
            "desktop_system_info",
            "agent-A",
            101.0,
        );
    }
    let batch = take(&mut engine, "agent-A", "1", 102.0);
    assert_eq!(batch.len(), 256);
}

#[test]
fn negotiated_replay_returns_the_same_batch_without_extending_expiry() {
    let mut engine = engine();
    register(
        &mut engine,
        "agent-A",
        100.0,
        json!({"protocol_version": 3, "execution_slots": 2}),
    );
    for index in 0..4 {
        enqueue(
            &mut engine,
            &format!("cmd-{index}"),
            "desktop_system_info",
            "agent-A",
            101.0,
        );
    }
    let first = take(&mut engine, "agent-A", "1", 102.0);
    assert_eq!(first.len(), 4);
    assert_eq!(first[0]["deadline_enforced"], json!(false));
    assert_eq!(first[0]["expires_at"], json!(192.0));
    let replay = take(&mut engine, "agent-A", "1", 103.0);
    assert_eq!(first, replay, "lost responses replay without a new horizon");

    register(
        &mut engine,
        "agent-A",
        104.0,
        json!({
            "protocol_version": 3,
            "execution_slots": 1,
            "active_command_ids": ["cmd-0"],
        }),
    );
    let acknowledged = take(&mut engine, "agent-A", "1", 105.0);
    assert_eq!(
        acknowledged
            .iter()
            .map(|row| row["id"].clone())
            .collect::<Vec<_>>(),
        vec![json!("cmd-1"), json!("cmd-2"), json!("cmd-3")]
    );
}

#[test]
fn consume_drains_contiguous_frames_and_release_removes_state() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    call(
        &mut engine,
        "desktop.command.enqueue",
        json!({
            "cmd_id": "cmd-1",
            "cmd_type": "project_run_command",
            "params": {},
            "target_agent_id": "agent-A",
            "user_id": "1",
            "now": 101.0,
            "stream_limits": {"bytes": 1024, "frames": 16, "frame_bytes": 256},
        }),
    );
    take(&mut engine, "agent-A", "1", 102.0);

    call(
        &mut engine,
        "desktop.command.resolve_streams",
        json!({
            "frames": [
                {"cmd_id": "cmd-1", "seq": 2, "stream": "stdout", "data": "B", "done": false},
                {"cmd_id": "cmd-1", "seq": 1, "stream": "stdout", "data": "A", "done": false}
            ],
            "agent_id": "agent-A",
            "user_id": "1",
            "now": 103.0,
        }),
    );
    let consumed = call(
        &mut engine,
        "desktop.command.consume",
        json!({"cmd_id": "cmd-1", "target_agent_id": "agent-A", "user_id": "1"}),
    );
    assert_eq!(
        consumed["frames"],
        json!([[1, "stdout", "A"], [2, "stdout", "B"]])
    );
    assert_eq!(consumed["stream_done"], json!(false));
    assert_eq!(
        call(
            &mut engine,
            "desktop.stream.snapshot",
            json!({"cmd_id": "cmd-1"})
        )["bytes"],
        json!(0)
    );
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.consume",
            json!({"cmd_id": "cmd-1", "target_agent_id": "agent-A", "user_id": "2"})
        ),
        Value::Null
    );
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.release",
            json!({"cmd_id": "cmd-1", "target_agent_id": "agent-A", "user_id": "1"})
        ),
        json!(true)
    );
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.get",
            json!({"cmd_id": "cmd-1"})
        ),
        Value::Null
    );
    assert_eq!(
        call(
            &mut engine,
            "desktop.stream.snapshot",
            json!({"cmd_id": "cmd-1"})
        ),
        Value::Null
    );
}

#[test]
fn stream_resolution_reassembles_and_deduplicates() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    enqueue(
        &mut engine,
        "cmd-1",
        "project_run_command",
        "agent-A",
        101.0,
    );
    take(&mut engine, "agent-A", "1", 102.0);
    let frames = json!([
        {"cmd_id": "cmd-1", "seq": 2, "stream": "stdout", "data": "B", "done": false},
        {"cmd_id": "cmd-1", "seq": 1, "stream": "stdout", "data": "A", "done": false},
        {"cmd_id": "cmd-1", "seq": 3, "stream": "stderr", "data": "E", "done": false},
        {"cmd_id": "cmd-1", "seq": 4, "stream": "meta", "data": "", "done": true}
    ]);
    let first = call(
        &mut engine,
        "desktop.command.resolve_streams",
        json!({"frames": frames, "agent_id": "agent-A", "user_id": "1", "now": 103.0}),
    );
    assert_eq!(first["count"], json!(4));
    let replay = call(
        &mut engine,
        "desktop.command.resolve_streams",
        json!({"frames": frames, "agent_id": "agent-A", "user_id": "1", "now": 103.0}),
    );
    assert_eq!(replay["count"], json!(0));

    let raw = call(
        &mut engine,
        "desktop.stream.frames",
        json!({"cmd_id": "cmd-1", "since_seq": 0, "now": 103.0}),
    );
    assert_eq!(raw[0].as_array().unwrap().len(), 4);
    assert_eq!(raw[1], json!(true));
    let reassembled = call(
        &mut engine,
        "desktop.stream.reassemble",
        json!({"frames": raw[0], "done": raw[1]}),
    );
    assert_eq!(reassembled["stdout"], json!("AB"));
    assert_eq!(reassembled["stderr"], json!("E"));
    assert_eq!(reassembled["done"], json!(true));
    assert_eq!(reassembled["last_seq"], json!(4));

    let incremental = call(
        &mut engine,
        "desktop.stream.frames",
        json!({"cmd_id": "cmd-1", "since_seq": 2, "now": 103.0}),
    );
    assert_eq!(
        incremental[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row[0].clone())
            .collect::<Vec<_>>(),
        vec![json!(3), json!(4)]
    );
}

#[test]
fn bounded_stream_pressure_fails_explicitly_without_dropping_bytes() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    call(
        &mut engine,
        "desktop.command.enqueue",
        json!({
            "cmd_id": "cmd-1",
            "cmd_type": "paper_build",
            "params": {},
            "target_agent_id": "agent-A",
            "user_id": "1",
            "now": 101.0,
            "stream_limits": {"bytes": 16, "frames": 4, "frame_bytes": 8},
        }),
    );
    take(&mut engine, "agent-A", "1", 102.0);
    let push = |engine: &mut RpcEngine, seq: i64, data: &str| {
        call(
            engine,
            "desktop.command.resolve_streams",
            json!({
                "frames": [{"cmd_id": "cmd-1", "seq": seq, "stream": "artifact", "data": data, "done": false}],
                "agent_id": "agent-A",
                "user_id": "1",
                "now": 103.0,
            }),
        )
    };
    assert_eq!(push(&mut engine, 1, "12345678")["count"], json!(1));
    assert_eq!(push(&mut engine, 2, "12345678")["count"], json!(1));
    let overflow = push(&mut engine, 3, "12345678");
    assert_eq!(overflow["count"], json!(0));
    assert_eq!(overflow["settled"][0]["id"], json!("cmd-1"));
    assert_eq!(
        call(
            &mut engine,
            "desktop.stream.snapshot",
            json!({"cmd_id": "cmd-1"})
        )["bytes"],
        json!(16)
    );
    let state = call(
        &mut engine,
        "desktop.command.consume",
        json!({"cmd_id": "cmd-1", "target_agent_id": "agent-A", "user_id": "1"}),
    );
    assert_eq!(state["settled"], json!(true));
    assert!(state["error"].as_str().unwrap().contains("bounds"));
    assert_eq!(state["frames"].as_array().unwrap().len(), 2);
}

#[test]
fn only_the_claiming_device_and_owner_can_resolve_results() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    register(&mut engine, "agent-B", 100.0, json!({}));
    enqueue(&mut engine, "cmd-1", "desktop_list_files", "agent-A", 101.0);
    take(&mut engine, "agent-A", "1", 102.0);

    let foreign = call(
        &mut engine,
        "desktop.command.resolve_results",
        json!({"results": [{"id": "cmd-1", "result": {"ok": true}}], "agent_id": "agent-B", "user_id": "1"}),
    );
    assert_eq!(foreign["count"], json!(0));
    assert_eq!(foreign["rejected"], json!(["cmd-1"]));
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.get",
            json!({"cmd_id": "cmd-1"})
        )["settled"],
        json!(false)
    );

    let accepted = call(
        &mut engine,
        "desktop.command.resolve_results",
        json!({"results": [{"id": "cmd-1", "result": {"ok": true}, "error": null}], "agent_id": "agent-A", "user_id": "1"}),
    );
    assert_eq!(accepted["count"], json!(1));
    assert_eq!(accepted["resolved"][0]["result"], json!({"ok": true}));
    let snapshot = call(
        &mut engine,
        "desktop.command.get",
        json!({"cmd_id": "cmd-1"}),
    );
    assert_eq!(snapshot["settled"], json!(true));
    assert_eq!(snapshot["result"], json!({"ok": true}));
}

#[test]
fn detached_callers_are_retired_after_settlement() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    enqueue(
        &mut engine,
        "cmd-1",
        "desktop_system_info",
        "agent-A",
        101.0,
    );
    take(&mut engine, "agent-A", "1", 102.0);
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.detach",
            json!({"cmd_id": "cmd-1"})
        ),
        json!(true)
    );
    call(
        &mut engine,
        "desktop.command.resolve_results",
        json!({"results": [{"id": "cmd-1", "result": "done"}], "agent_id": "agent-A", "user_id": "1"}),
    );
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.get",
            json!({"cmd_id": "cmd-1"})
        ),
        Value::Null
    );
}

#[test]
fn attach_rejects_reused_ids_with_a_different_owner_type_or_target() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    enqueue(
        &mut engine,
        "cmd-1",
        "desktop_system_info",
        "agent-A",
        101.0,
    );
    let ok = call(
        &mut engine,
        "desktop.command.attach",
        json!({"cmd_id": "cmd-1", "cmd_type": "desktop_system_info", "target_agent_id": "agent-A", "user_id": "1"}),
    );
    assert_eq!(ok["ok"], json!(true));
    let wrong_type = call(
        &mut engine,
        "desktop.command.attach",
        json!({"cmd_id": "cmd-1", "cmd_type": "desktop_read_file", "target_agent_id": "agent-A", "user_id": "1"}),
    );
    assert_eq!(wrong_type["ok"], json!(false));
    assert_eq!(wrong_type["missing"], json!(false));
    let missing = call(
        &mut engine,
        "desktop.command.attach",
        json!({"cmd_id": "nope", "cmd_type": "desktop_system_info", "user_id": "1"}),
    );
    assert_eq!(missing["missing"], json!(true));
}

#[test]
fn explicit_ttl_expires_before_pickup_but_live_claims_survive_replay_ttl() {
    let mut engine = engine();
    register(
        &mut engine,
        "agent-A",
        100.0,
        json!({"protocol_version": 3, "execution_slots": 1}),
    );
    call(
        &mut engine,
        "desktop.command.enqueue",
        json!({
            "cmd_id": "explicit",
            "cmd_type": "desktop_system_info",
            "params": {},
            "target_agent_id": "agent-A",
            "user_id": "1",
            "now": 100.0,
            "ttl": 1.0,
        }),
    );
    assert!(take(&mut engine, "agent-A", "1", 102.0).is_empty());
    let expired = call(
        &mut engine,
        "desktop.command.get",
        json!({"cmd_id": "explicit"}),
    );
    assert_eq!(expired["settled"], json!(true));
    assert!(expired["error"].as_str().unwrap().contains("expired"));

    call(
        &mut engine,
        "desktop.command.enqueue",
        json!({
            "cmd_id": "long-work",
            "cmd_type": "desktop_system_info",
            "params": {},
            "target_agent_id": "agent-A",
            "user_id": "1",
            "now": 200.0,
            "ttl": 90.0,
        }),
    );
    let claimed = take(&mut engine, "agent-A", "1", 201.0);
    assert_eq!(claimed[0]["id"], json!("long-work"));
    register(
        &mut engine,
        "agent-A",
        300.0,
        json!({
            "protocol_version": 3,
            "execution_slots": 1,
            "active_command_ids": ["long-work"],
        }),
    );
    assert!(take(&mut engine, "agent-B", "1", 301.0).is_empty());
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.get",
            json!({"cmd_id": "long-work"})
        )["settled"],
        json!(false)
    );
    // The claiming device goes stale: a later poll from anyone settles it.
    let batch = take(&mut engine, "agent-B", "1", 1000.0);
    assert!(batch.is_empty());
    let settled = call(
        &mut engine,
        "desktop.command.get",
        json!({"cmd_id": "long-work"}),
    );
    assert_eq!(settled["settled"], json!(true));
    assert!(settled["error"].as_str().unwrap().contains("expired"));
}

#[test]
fn stale_streams_are_swept_after_the_replay_ttl() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    enqueue(&mut engine, "cmd-1", "egress_http_stream", "agent-A", 101.0);
    take(&mut engine, "agent-A", "1", 102.0);
    call(
        &mut engine,
        "desktop.command.resolve_streams",
        json!({
            "frames": [{"cmd_id": "cmd-1", "seq": 1, "stream": "body", "data": "x", "done": false}],
            "agent_id": "agent-A",
            "user_id": "1",
            "now": 103.0,
        }),
    );
    assert_eq!(
        call(
            &mut engine,
            "desktop.stream.frames",
            json!({"cmd_id": "cmd-1", "now": 1000.0})
        )[0]
        .as_array()
        .unwrap()
        .len(),
        1,
        "an unsettled command without a TTL keeps its stream"
    );
    call(
        &mut engine,
        "desktop.command.resolve_results",
        json!({"results": [{"id": "cmd-1", "result": "done"}], "agent_id": "agent-A", "user_id": "1"}),
    );
    assert_eq!(
        call(
            &mut engine,
            "desktop.stream.frames",
            json!({"cmd_id": "cmd-1", "now": 1001.0})
        ),
        Value::Null,
        "settled streams are reclaimed after the global replay TTL"
    );
}

#[test]
fn device_summaries_listing_and_matching_use_names_and_ids() {
    let mut engine = engine();
    let agents = json!([
        {
            "agent_id": "agent-A",
            "name": "MacBook",
            "online": true,
            "platform": "darwin",
            "system": {"os": "macOS", "release": "15.0", "arch": "arm64",
                       "shells": {"default": "zsh", "available": ["zsh", "bash"]}}
        },
        {
            "agent_id": "agent-B",
            "name": "windows-box",
            "online": false,
            "platform": "win32"
        }
    ]);
    let summary = call(
        &mut engine,
        "desktop.device.summary",
        json!({"agent": agents[0]}),
    );
    let text = summary.as_str().unwrap();
    assert!(text.contains("MacBook (agent agent-A)"));
    assert!(text.contains("macOS 15.0"));
    assert!(text.contains("default shell zsh (available: zsh, bash)"));

    let listing = call(
        &mut engine,
        "desktop.device.listing",
        json!({"agents": agents}),
    );
    let listing = listing.as_str().unwrap();
    assert!(listing.contains("Your online devices:"));
    assert!(listing.contains("MacBook (agent agent-A)"));

    let by_name = call(
        &mut engine,
        "desktop.device.match",
        json!({"agents": agents, "selector": "macbook"}),
    );
    assert_eq!(by_name.as_array().unwrap().len(), 1);
    assert_eq!(by_name[0]["agent_id"], json!("agent-A"));
    let by_id = call(
        &mut engine,
        "desktop.device.match",
        json!({"agents": agents, "selector": "agent-B"}),
    );
    assert_eq!(by_id[0]["agent_id"], json!("agent-B"));

    let resolved = call(
        &mut engine,
        "desktop.device.resolve",
        json!({"agents": agents, "selector": "macbook"}),
    );
    assert_eq!(resolved["agent"]["agent_id"], json!("agent-A"));
    assert_eq!(resolved["error"], Value::Null);
    let offline = call(
        &mut engine,
        "desktop.device.resolve",
        json!({"agents": agents, "selector": "windows-box"}),
    );
    assert!(offline["error"].as_str().unwrap().contains("offline"));
    let unknown = call(
        &mut engine,
        "desktop.device.resolve",
        json!({"agents": agents, "selector": "missing"}),
    );
    assert!(unknown["error"]
        .as_str()
        .unwrap()
        .contains("None of your devices"));
}

#[test]
fn permission_refusal_checks_device_tiers_then_home_ceiling() {
    let mut engine = engine();
    let agent = json!({
        "agent_id": "agent-A",
        "name": "mac",
        "capabilities": {"write": true, "exec": false}
    });
    let device_refusal = call(
        &mut engine,
        "desktop.device.permission_refusal",
        json!({"cmd_type": "desktop_run_command", "params": {}, "agent": agent, "home_tiers": tiers()}),
    );
    assert!(device_refusal
        .as_str()
        .unwrap()
        .starts_with("permission_denied:"));
    let home_refusal = call(
        &mut engine,
        "desktop.device.permission_refusal",
        json!({
            "cmd_type": "desktop_write_file",
            "params": {},
            "agent": agent,
            "home_tiers": {"read": true, "write": false, "exec": false, "gui": false,
                           "egress": false, "codex_login": false}
        }),
    );
    assert!(home_refusal.as_str().unwrap().contains("Home"));
    let allowed = call(
        &mut engine,
        "desktop.device.permission_refusal",
        json!({
            "cmd_type": "desktop_list_files",
            "params": {},
            "agent": agent,
            "home_tiers": {"read": true, "write": false, "exec": false, "gui": false,
                           "egress": false, "codex_login": false}
        }),
    );
    assert_eq!(allowed, Value::Null);
}

#[test]
fn credential_revocation_removes_devices_and_settles_claimed_commands() {
    let mut engine = engine();
    call(
        &mut engine,
        "desktop.agent.register",
        json!({"agent_id": "agent-A", "meta": {"agent_id":"node-A","name": "mac"}, "user_id": "1", "key_id": "key-1", "now": 100.0}),
    );
    call(
        &mut engine,
        "desktop.agent.register",
        json!({"agent_id": "agent-B", "meta": {"name": "win"}, "user_id": "2", "key_id": "key-1", "now": 100.0}),
    );
    enqueue(
        &mut engine,
        "cmd-1",
        "desktop_system_info",
        "agent-A",
        101.0,
    );
    take(&mut engine, "agent-A", "1", 102.0);
    let plan = call(
        &mut engine,
        "desktop.credential.disconnect",
        json!({"key_id": "key-1", "user_id": "1"}),
    );
    assert_eq!(plan["removed_agents"], json!(["agent-A"]));
    assert_eq!(plan["wire_agent_ids"], json!(["node-A"]));
    assert_eq!(plan["settled"][0]["id"], json!("cmd-1"));
    assert_eq!(
        call(
            &mut engine,
            "desktop.agent.get",
            json!({"agent_id": "agent-A"})
        ),
        Value::Null
    );
    assert_ne!(
        call(
            &mut engine,
            "desktop.agent.get",
            json!({"agent_id": "agent-B"})
        ),
        Value::Null,
        "another owner's device on the same key id is untouched"
    );
    let command = call(
        &mut engine,
        "desktop.command.get",
        json!({"cmd_id": "cmd-1"}),
    );
    assert_eq!(command["settled"], json!(true));
    assert!(command["error"]
        .as_str()
        .unwrap()
        .contains("credential revoked"));
}

#[test]
fn lost_claims_settle_with_unknown_outcome_and_lost_agents_report_owners() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({"name": "mac"}));
    enqueue(
        &mut engine,
        "cmd-1",
        "desktop_system_info",
        "agent-A",
        101.0,
    );
    take(&mut engine, "agent-A", "1", 102.0);

    let sweep = call(
        &mut engine,
        "desktop.agent.sweep_liveness",
        json!({"now": 200.0}),
    );
    assert_eq!(sweep["lost_agents"][0]["agent_id"], json!("agent-A"));
    assert_eq!(sweep["owners"], json!(["1"]));
    assert_eq!(sweep["settled"][0]["id"], json!("cmd-1"));
    let command = call(
        &mut engine,
        "desktop.command.get",
        json!({"cmd_id": "cmd-1"}),
    );
    assert_eq!(command["settled"], json!(true));
    assert_eq!(command["device_lost"], json!(true));
    assert!(command["error"]
        .as_str()
        .unwrap()
        .contains("device_unavailable"));
    assert_eq!(
        call(
            &mut engine,
            "desktop.agent.next_liveness_deadline",
            json!({"now": 201.0})
        ),
        Value::Null
    );

    // A restarted device settles work it claimed but no longer lists as active.
    register(&mut engine, "agent-A", 300.0, json!({"name": "mac"}));
    enqueue(
        &mut engine,
        "cmd-2",
        "desktop_system_info",
        "agent-A",
        301.0,
    );
    take(&mut engine, "agent-A", "1", 302.0);
    let settled = call(
        &mut engine,
        "desktop.agent.settle_lost_claims",
        json!({"agent_id": "agent-A", "user_id": "1", "active_command_ids": []}),
    );
    assert_eq!(settled["settled"][0]["id"], json!("cmd-2"));
    let command = call(
        &mut engine,
        "desktop.command.get",
        json!({"cmd_id": "cmd-2"}),
    );
    assert!(command["error"].as_str().unwrap().contains("restarted"));
}

#[test]
fn fire_and_forget_commands_retire_after_claim_or_ttl() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    call(
        &mut engine,
        "desktop.command.enqueue",
        json!({
            "cmd_id": "cancel",
            "cmd_type": "paper_build_cancel",
            "params": {},
            "target_agent_id": "agent-A",
            "user_id": "1",
            "now": 100.0,
            "ttl": 5.0,
            "fire_and_forget": true,
        }),
    );
    let batch = take(&mut engine, "agent-A", "1", 101.0);
    assert_eq!(batch[0]["id"], json!("cancel"));
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.get",
            json!({"cmd_id": "cancel"})
        ),
        Value::Null
    );

    call(
        &mut engine,
        "desktop.command.enqueue",
        json!({
            "cmd_id": "expire",
            "cmd_type": "paper_build_cancel",
            "params": {},
            "target_agent_id": "agent-A",
            "user_id": "1",
            "now": 100.0,
            "ttl": 5.0,
            "fire_and_forget": true,
        }),
    );
    assert!(take(&mut engine, "agent-A", "1", 106.0).is_empty());
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.get",
            json!({"cmd_id": "expire"})
        ),
        Value::Null
    );
}

#[test]
fn state_reset_and_clear_agents_isolate_specs() {
    let mut engine = engine();
    register(&mut engine, "agent-A", 100.0, json!({}));
    enqueue(
        &mut engine,
        "cmd-1",
        "desktop_system_info",
        "agent-A",
        101.0,
    );
    call(&mut engine, "desktop.state.clear_agents", json!({}));
    assert_eq!(
        call(
            &mut engine,
            "desktop.agent.get",
            json!({"agent_id": "agent-A"})
        ),
        Value::Null
    );
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.get",
            json!({"cmd_id": "cmd-1"})
        )["id"],
        json!("cmd-1")
    );
    call(&mut engine, "desktop.state.reset", json!({}));
    assert_eq!(
        call(
            &mut engine,
            "desktop.command.get",
            json!({"cmd_id": "cmd-1"})
        ),
        Value::Null
    );
    assert_eq!(
        call(&mut engine, "desktop.time.last_poll", json!({})),
        json!(0.0)
    );
}

#[test]
fn pending_pickup_tracks_live_poll_and_withdraws_only_unclaimed_commands() {
    use crate::config::connected_window_s;
    use crate::state::{AgentRegistration, DesktopEngine, NewCommand, PendingPickup};

    let engine = DesktopEngine::default();
    let now = 10_000.0;
    let register_at = |time| {
        engine.register_agent(AgentRegistration {
            agent_id: "provider",
            user_id: "owner",
            key_id: "credential",
            meta: json!({
                "agent_id": "provider",
                "protocol_version": crate::config::protocol_version(),
                "capabilities": {"egress": true}
            }).as_object().unwrap(),
            now: time,
            merged_manifest: Value::Null,
            resync_required: false,
        }).unwrap();
    };
    let enqueue_read = |id: &str| {
        engine.enqueue_command(NewCommand {
            cmd_type: "egress_http".into(),
            params: json!({}),
            target_agent_id: Some("provider".into()),
            user_id: "owner".into(),
            cmd_id: id.into(),
            ttl: None,
            stream_limits: None,
            fire_and_forget: false,
            now,
        }).unwrap();
    };

    register_at(now);
    let expires = now + connected_window_s();
    enqueue_read("waiting");
    assert_eq!(engine.pending_pickup("waiting", now, false), PendingPickup::WaitUntil(expires));
    register_at(now + 1.0);
    assert_eq!(engine.pending_pickup("waiting", expires, false), PendingPickup::WaitUntil(expires + 1.0));
    assert_eq!(engine.pending_pickup("waiting", expires + 1.0, false), PendingPickup::Withdrawn);
    assert!(engine.command_snapshot("waiting", false).is_null());
    assert!(engine.take_pending_commands("provider", "owner", tiers(), expires + 1.0)
        .unwrap().as_array().unwrap().is_empty());

    register_at(now);
    enqueue_read("claimed");
    let deliveries = engine.take_pending_commands("provider", "owner", tiers(), now).unwrap();
    assert_eq!(deliveries[0]["id"], "claimed");
    assert_eq!(engine.command_snapshot("claimed", false)["delivery_acknowledged"], false);
    assert_eq!(engine.pending_pickup("claimed", expires, true), PendingPickup::ObserveCompletion);
    assert_eq!(engine.command_snapshot("claimed", false)["claimed_agent_id"], "provider");

    enqueue_read("deadline");
    assert_eq!(engine.pending_pickup("deadline", now, true), PendingPickup::Withdrawn);
    assert_eq!(engine.pending_pickup("missing", expires, true), PendingPickup::ObserveCompletion);
}
