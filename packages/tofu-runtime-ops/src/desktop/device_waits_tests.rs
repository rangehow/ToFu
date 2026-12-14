use super::*;

fn sample_wait_record(owner: i64, wait_id: &str, device_key: &str) -> Value {
    dispatch(
        "desktop_waits_build_records",
        &json!({
            "kind": "wait",
            "owner": owner,
            "wait_id": wait_id,
            "conversation_id": "conv-1",
            "device": {
                "selector": "MacBook",
                "agentId": "agent-1",
                "name": "MacBook Pro",
                "key": device_key,
            },
            "reason": "run local xcode build",
            "wake": {"toolsConfig": {"shell": true}, "overrides": {"desktopEnabled": true}},
            "source": {"taskId": "task-1", "turnId": "turn-1"},
            "created_at": 1_700_000_000_000i64,
        }),
    )
    .expect("build wait record")
}

#[test]
fn wait_creation_wake_idempotency_and_notice_rendering() {
    let key_id = dispatch(
        "desktop_waits_device_key",
        &json!({"kind": "id", "value": "agent-1"}),
    )
    .unwrap();
    let key_str = key_id.as_str().unwrap();
    assert_eq!(key_str.len(), 32);

    let conn_keys = dispatch(
        "desktop_waits_connection_device_keys",
        &json!({"agent_id": "agent-1", "name": "MacBook Pro"}),
    )
    .unwrap();
    assert!(conn_keys.as_array().unwrap().contains(&key_id));

    // Wake command ID is deterministic (idempotent) for identical (owner, wait_id)
    // and distinct across owners or wait IDs.
    let wid_a1 = dispatch(
        "desktop_waits_wake_command_id",
        &json!({"owner": 7, "wait_id": "dw-1"}),
    )
    .unwrap();
    let wid_a2 = dispatch(
        "desktop_waits_wake_command_id",
        &json!({"owner": 7, "wait_id": "dw-1"}),
    )
    .unwrap();
    let wid_other_owner = dispatch(
        "desktop_waits_wake_command_id",
        &json!({"owner": 8, "wait_id": "dw-1"}),
    )
    .unwrap();
    assert_eq!(wid_a1, wid_a2);
    assert_ne!(wid_a1, wid_other_owner);
    assert!(wid_a1.as_str().unwrap().starts_with("device-wait:"));
    assert_eq!(wid_a1.as_str().unwrap().len(), "device-wait:".len() + 64);

    // Build wait & pointer records and validate public view projection.
    let wait = sample_wait_record(7, "dw-1", key_str);
    assert_eq!(wait["state"], json!("pending"));
    let ptr = dispatch(
        "desktop_waits_build_records",
        &json!({
            "kind": "pointer",
            "owner": 7,
            "wait_id": "dw-1",
            "conversation_id": "conv-1",
            "device_key": key_str,
        }),
    )
    .expect("build pointer");
    assert_eq!(ptr["deviceKey"], key_id);

    let public = dispatch("desktop_waits_public_view", &json!({"record": wait})).unwrap();
    assert_eq!(public["waitId"], json!("dw-1"));
    assert!(public.get("wake").is_none());
    assert!(public["device"].get("key").is_none());

    // Notice rendering preserves nonhuman warning, timestamps, fallback labels, and reason.
    let notice = dispatch(
        "desktop_waits_render_notice",
        &json!({
            "record": wait,
            "connection": {"agent_id": "agent-1", "name": "Fallback", "connected_at": 1_700_000_060.0},
        }),
    )
    .unwrap();
    let text = notice.as_str().unwrap();
    assert!(text.contains("not authority"));
    assert!(text
        .contains("Device: MacBook Pro (agent agent-1) connected at 2023-11-14T22:14:20+00:00."));
    assert!(text.contains("Wait dw-1, registered by this conversation with await_device at 2023-11-14T22:13:20+00:00."));
    assert!(text.contains("run local xcode build"));
    assert_eq!(
        dispatch("desktop_waits_iso", &json!({"seconds": 0.0})).unwrap(),
        json!("1970-01-01T00:00:00+00:00")
    );
}

#[test]
fn close_transitions_delivery_plans_and_owner_scoped_paging_enforce_boundaries() {
    let key = dispatch(
        "desktop_waits_device_key",
        &json!({"kind": "id", "value": "agent-1"}),
    )
    .unwrap();
    let wait = sample_wait_record(7, "dw-1", key.as_str().unwrap());

    // Delivery plan maps started/steered/queued -> close/delivered, target_missing -> cancelled, start_failed -> failed, other -> pending.
    let delivered_plan = dispatch(
        "desktop_waits_deliver_plan",
        &json!({
            "disposition": "started",
            "wait_id": "dw-1",
            "command_id": "cmd-1",
            "now_ms": 1_700_000_090_000i64,
            "connection": {"agent_id": "agent-1", "connection_epoch": 3, "connected_at": 1_700_000_060.0},
        }),
    )
    .unwrap();
    assert_eq!(delivered_plan["action"], json!("close"));
    assert_eq!(delivered_plan["state"], json!("delivered"));
    assert_eq!(
        delivered_plan["delivery"]["connectedAt"],
        json!(1_700_000_060_000i64)
    );

    assert_eq!(
        dispatch(
            "desktop_waits_deliver_plan",
            &json!({"disposition": "target_missing", "wait_id": "dw-1"})
        )
        .unwrap()["close_reason"],
        json!("conversation_missing")
    );
    assert_eq!(
        dispatch(
            "desktop_waits_deliver_plan",
            &json!({"disposition": "start_failed", "wait_id": "dw-1"})
        )
        .unwrap()["state"],
        json!("failed")
    );
    assert_eq!(
        dispatch(
            "desktop_waits_deliver_plan",
            &json!({"disposition": "busy", "wait_id": "dw-1"})
        )
        .unwrap()["action"],
        json!("pending")
    );

    // Close transition is idempotent once closed (changed=false on second transition).
    let closed = dispatch(
        "desktop_waits_close_transition",
        &json!({
            "current": wait,
            "state": "delivered",
            "closed_at": 1_700_000_090_000i64,
            "close_reason": null,
            "delivery": delivered_plan["delivery"],
        }),
    )
    .unwrap();
    assert_eq!(closed["changed"], json!(true));
    assert_eq!(closed["record"]["state"], json!("delivered"));

    let second_close = dispatch(
        "desktop_waits_close_transition",
        &json!({
            "current": closed["record"],
            "state": "cancelled",
            "closed_at": 1_700_000_099_000i64,
            "close_reason": "owner_cancelled",
        }),
    )
    .unwrap();
    assert_eq!(second_close["changed"], json!(false));
    assert_eq!(second_close["record"]["state"], json!("delivered"));

    // Owner isolation on checked_row and page_validate_rows.
    let foreign_row = json!({"key": "7:dw-1", "version": 1, "value": wait});
    let escaped = dispatch(
        "desktop_waits_checked_row",
        &json!({"owner": 99, "definition": "wait", "row": foreign_row}),
    )
    .expect_err("wrong owner must be rejected");
    assert_eq!(escaped.message, "Device wait record escaped its owner");

    let page_prep = dispatch(
        "desktop_waits_page_prepare",
        &json!({"prefix": "7:", "include_closed": true, "limit": 1, "cursor": "dw-0"}),
    )
    .unwrap();
    assert_eq!(page_prep["namespace_key"], json!("waits"));
    assert_eq!(page_prep["after_key"], json!("7:dw-0"));
    assert_eq!(page_prep["limit"], json!(2));

    let wait2 = sample_wait_record(7, "dw-2", key.as_str().unwrap());
    let page_valid = dispatch(
        "desktop_waits_page_validate_rows",
        &json!({
            "owner": 7,
            "prefix": "7:",
            "max_rows": 10,
            "take_limit": 1,
            "definition": "wait",
            "rows": [
                {"key": "7:dw-1", "version": 1, "value": wait},
                {"key": "7:dw-2", "version": 1, "value": wait2},
            ],
        }),
    )
    .unwrap();
    assert_eq!(page_valid["ok"], json!(true));
    assert_eq!(page_valid["checked"].as_array().unwrap().len(), 1);
    assert_eq!(page_valid["next_cursor"], json!("dw-1"));

    let escaped_page = dispatch(
        "desktop_waits_page_validate_rows",
        &json!({
            "owner": 7,
            "prefix": "7:",
            "max_rows": 10,
            "take_limit": 2,
            "definition": "wait",
            "rows": [{"key": "8:dw-1", "version": 1, "value": wait}],
        }),
    )
    .unwrap();
    assert_eq!(
        escaped_page,
        json!({"ok": false, "error": "Device wait page escaped its owner"})
    );

    let finalized = dispatch(
        "desktop_waits_page_finalize",
        &json!({"values": [wait], "next_cursor": "dw-1"}),
    )
    .unwrap();
    assert_eq!(finalized["waits"].as_array().unwrap().len(), 1);
    assert_eq!(finalized["nextCursor"], json!("dw-1"));
}

#[test]
fn device_resolution_online_matching_hints_args_and_wake_capture() {
    let agents = json!([
        {"agent_id": "a1", "name": "Studio", "online": true},
        {"agent_id": "a2", "name": "studio", "online": false},
        {"agent_id": "a3", "name": "Lab", "online": false},
    ]);

    let ambig = dispatch(
        "desktop_waits_resolve_device",
        &json!({"selector": "Studio", "agents": agents}),
    )
    .unwrap();
    assert_eq!(ambig["ambiguous"], json!(true));
    assert!(ambig["labels"].as_str().unwrap().contains("agent a1"));
    assert!(ambig["labels"].as_str().unwrap().contains("agent a2"));

    let exact = dispatch(
        "desktop_waits_resolve_device",
        &json!({"selector": "a1", "agents": agents}),
    )
    .unwrap();
    assert_eq!(exact["ambiguous"], json!(false));
    assert_eq!(exact["device"]["agentId"], json!("a1"));

    let unseen = dispatch(
        "desktop_waits_resolve_device",
        &json!({"selector": "FutureBox", "agents": agents}),
    )
    .unwrap();
    assert_eq!(unseen["device"]["agentId"], Value::Null);

    assert_eq!(
        dispatch(
            "desktop_waits_match_online_agent",
            &json!({"device": {"selector": "studio", "agentId": null}, "agents": agents}),
        )
        .unwrap(),
        json!("a1")
    );
    assert_eq!(
        dispatch(
            "desktop_waits_match_online_agent",
            &json!({"device": {"selector": "Lab", "agentId": "a3"}, "agents": agents}),
        )
        .unwrap(),
        Value::Null
    );

    // Offline hint is empty when agent is online, informative when offline.
    assert_eq!(
        dispatch(
            "desktop_waits_offline_hint",
            &json!({"agent_id": "a1", "agents": agents}),
        )
        .unwrap(),
        json!("")
    );
    let hint = dispatch(
        "desktop_waits_offline_hint",
        &json!({"agent_id": "a3", "agents": agents}),
    )
    .unwrap();
    assert!(hint.as_str().unwrap().contains("'a3' is offline"));

    // await_parse_args strips private '_' keys and rejects whitespace-only values.
    let parsed = dispatch(
        "desktop_waits_await_parse_args",
        &json!({"arguments": {"_internal": 1, "device": " Lab ", "reason": " deploy "}}),
    )
    .unwrap();
    assert_eq!(parsed, json!({"selector": "Lab", "reason": "deploy"}));
    assert_eq!(
        dispatch(
            "desktop_waits_await_parse_args",
            &json!({"arguments": {"device": "   ", "reason": "ok"}}),
        )
        .unwrap_err()
        .message,
        "device and reason must not be blank."
    );

    // Render result differs for newly created vs existing wait and unknown agentId.
    let rendered_new = dispatch(
        "desktop_waits_await_render_result",
        &json!({
            "wait": {"waitId": "dw-9", "reason": "compile"},
            "device": {"selector": "FutureBox", "agentId": null, "name": null},
            "created": true,
            "agents": agents,
        }),
    )
    .unwrap();
    let text_new = rendered_new.as_str().unwrap();
    assert!(text_new.contains("Registered wait dw-9 for device 'FutureBox'."));
    assert!(text_new.contains("Devices seen since the server started:"));

    let rendered_dup = dispatch(
        "desktop_waits_await_render_result",
        &json!({
            "wait": {"waitId": "dw-9", "reason": "compile"},
            "device": {"selector": "a1", "agentId": "a1", "name": "Studio"},
            "created": false,
            "agents": agents,
        }),
    )
    .unwrap();
    assert!(rendered_dup
        .as_str()
        .unwrap()
        .contains("was already registered; its notice repeats: compile"));

    // Wake capture, key builders, and bridge owner validation.
    let capture = dispatch(
        "desktop_waits_wake_capture",
        &json!({
            "config": {"desktopEnabled": true, "schedulerEnabled": false, "shell": "allow", "ignored": 1},
            "remote": {"host": "box"},
            "continuation_tool_choices": ["shell"],
            "captured_policy": {"tier": "exec"},
        }),
    )
    .unwrap();
    assert_eq!(capture["overrides"]["desktopEnabled"], json!(true));
    assert_eq!(
        capture["overrides"]["project_remote"],
        json!({"host": "box"})
    );
    assert_eq!(
        capture["toolsConfig"],
        json!({"shell": "allow", "tier": "exec"})
    );

    assert_eq!(
        dispatch(
            "desktop_waits_wait_key",
            &json!({"prefix": "w:", "wait_id": "dw-1"})
        )
        .unwrap(),
        json!("w:dw-1")
    );
    assert_eq!(
        dispatch(
            "desktop_waits_wait_key",
            &json!({"prefix": "w:", "wait_id": "   "})
        )
        .unwrap_err()
        .message,
        "wait_id is required"
    );
    assert_eq!(
        dispatch(
            "desktop_waits_pointer_key",
            &json!({"prefix": "p:", "key": "abc", "conversation_id": "c1"})
        )
        .unwrap(),
        json!("p:abc:c1")
    );
    assert_eq!(
        dispatch("desktop_waits_bridge_owner", &json!({"user_id": "42"})).unwrap(),
        json!(42)
    );
    assert_eq!(
        dispatch("desktop_waits_bridge_owner", &json!({"user_id": "0"})).unwrap(),
        Value::Null
    );
    assert_eq!(
        dispatch("desktop_waits_bridge_owner", &json!({"user_id": "abc"})).unwrap(),
        Value::Null
    );
}
