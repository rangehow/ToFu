//! Executable specifications for the desktop bridge state authority.

use serde_json::{json, Value};

fn tiers() -> Value {
    json!({"read": true, "write": true, "exec": true, "gui": true, "egress": true, "codex_login": true})
}

#[test]
fn a_concurrent_retry_cannot_replace_a_live_command_or_steal_its_result() {
    use crate::desktop_domain::state::{DesktopEngine, NewCommand};

    let engine = DesktopEngine::default();
    let command = |agent: &str| NewCommand {
        cmd_type: "desktop_step".into(),
        params: json!({"action":"observe"}),
        target_agent_id: Some(agent.into()),
        user_id: "owner".into(),
        cmd_id: "same-invocation".into(),
        ttl: None,
        stream_limits: None,
        fire_and_forget: false,
        now: 1.0,
    };
    // A previous permission read may finish after the user revoked access.
    assert!(engine.enqueue_command(command("unreserved")).is_err());
    {
        let _guard = engine.reserve_desktop_step("same-invocation").unwrap();
        engine.withdraw_desktop_steps("owner", "same-");
        assert!(engine.reserve_desktop_step("same-invocation").is_none());
        assert!(engine.enqueue_command(command("revoked")).is_err());
    }
    let _guard = engine.reserve_desktop_step("same-invocation").unwrap();
    engine.enqueue_command(command("first")).unwrap();
    assert!(engine.enqueue_command(command("other")).is_err());
    assert_eq!(
        engine.command_snapshot("same-invocation", false)["target_agent_id"],
        "first"
    );
}

#[test]
fn pending_count_is_scoped_to_the_current_agent_bindings() {
    use crate::desktop_domain::state::{DesktopEngine, NewCommand};

    let engine = DesktopEngine::default();
    for (id, owner, agent) in [
        ("current", "owner-tenant", Some("binding")),
        ("retired", "owner-tenant", Some("old-binding")),
        ("foreign", "other-owner-tenant", Some("binding")),
        ("unclaimed", "owner-tenant", None),
    ] {
        engine
            .enqueue_command(NewCommand {
                cmd_type: "desktop_read_file".into(),
                params: json!({}),
                target_agent_id: agent.map(str::to_owned),
                user_id: owner.into(),
                cmd_id: id.into(),
                ttl: None,
                stream_limits: None,
                fire_and_forget: false,
                now: 1.0,
            })
            .unwrap();
    }
    let bindings = ["binding".to_owned()].into_iter().collect();
    assert_eq!(engine.pending_commands_count(), 4);
    assert_eq!(
        engine.pending_commands_for_agents("owner-tenant", &bindings),
        1
    );
    engine.retire_command("current");
    assert_eq!(
        engine.pending_commands_for_agents("owner-tenant", &bindings),
        0
    );
}

#[test]
fn pending_pickup_tracks_live_poll_and_withdraws_only_unclaimed_commands() {
    use crate::desktop_domain::config::connected_window_s;
    use crate::desktop_domain::state::{
        AgentRegistration, DesktopEngine, NewCommand, PendingPickup,
    };

    let engine = DesktopEngine::default();
    let now = 10_000.0;
    let register_at = |time| {
        engine
            .register_agent(AgentRegistration {
                agent_id: "provider",
                user_id: "owner",
                key_id: "credential",
                meta: json!({
                    "agent_id": "provider",
                    "protocol_version": crate::desktop_domain::config::protocol_version(),
                    "capabilities": {"egress": true}
                })
                .as_object()
                .unwrap(),
                now: time,
                merged_manifest: Value::Null,
                resync_required: false,
            })
            .unwrap();
    };
    let enqueue_read = |id: &str| {
        engine
            .enqueue_command(NewCommand {
                cmd_type: "egress_http".into(),
                params: json!({}),
                target_agent_id: Some("provider".into()),
                user_id: "owner".into(),
                cmd_id: id.into(),
                ttl: None,
                stream_limits: None,
                fire_and_forget: false,
                now,
            })
            .unwrap();
    };

    register_at(now);
    let expires = now + connected_window_s();
    enqueue_read("waiting");
    assert_eq!(
        engine.pending_pickup("waiting", now, false),
        PendingPickup::WaitUntil(expires)
    );
    register_at(now + 1.0);
    assert_eq!(
        engine.pending_pickup("waiting", expires, false),
        PendingPickup::WaitUntil(expires + 1.0)
    );
    assert_eq!(
        engine.pending_pickup("waiting", expires + 1.0, false),
        PendingPickup::Withdrawn
    );
    assert!(engine.command_snapshot("waiting", false).is_null());
    assert!(engine
        .take_pending_commands("provider", "owner", tiers(), expires + 1.0)
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());

    register_at(now);
    enqueue_read("claimed");
    let deliveries = engine
        .take_pending_commands("provider", "owner", tiers(), now)
        .unwrap();
    assert_eq!(deliveries[0]["id"], "claimed");
    assert_eq!(
        engine.command_snapshot("claimed", false)["delivery_acknowledged"],
        false
    );
    assert_eq!(
        engine.pending_pickup("claimed", expires, true),
        PendingPickup::ObserveCompletion
    );
    assert_eq!(
        engine.command_snapshot("claimed", false)["claimed_agent_id"],
        "provider"
    );

    enqueue_read("deadline");
    assert_eq!(
        engine.pending_pickup("deadline", now, true),
        PendingPickup::Withdrawn
    );
    assert_eq!(
        engine.pending_pickup("missing", expires, true),
        PendingPickup::ObserveCompletion
    );
}
