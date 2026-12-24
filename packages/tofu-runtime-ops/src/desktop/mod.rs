//! Pure-Rust domain operations for `packages/tofu-front-rs/host/src/desktop_domain/`.

pub mod adapter;
pub mod bridge;
pub mod device_waits;
pub mod node_registry;
pub mod pairing;
pub mod schemas;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn pairing_record_passes_node_registry_schema_through_redeem_and_sweep() {
        let pairing_id = "pr-abcdef0123456789abcdef0123456789";
        let record = pairing::dispatch(
            "desktop_pairing_build_record",
            &json!({
                "owner": 7,
                "account_user_id": "user-7",
                "tenant_id": "tenant-1",
                "pairing_id": pairing_id,
                "expires_at": 1_700_001_000.0,
                "code": "PAIR-9999",
                "link_secret": "secret-link",
            }),
        )
        .expect("build pairing record");
        schemas::validate_node_registry(&record, "pairingRecord")
            .expect("built pairing record must conform to node_registry schema");

        let digest = pairing::dispatch(
            "desktop_pairing_digest",
            &json!({"kind": "code", "secret": "PAIR-9999"}),
        )
        .unwrap();
        let redeemed = pairing::dispatch(
            "desktop_pairing_consume_transition",
            &json!({
                "kind": "code",
                "digest": digest,
                "now": 1_700_000_500.0,
                "node_id": "node-laptop",
                "value": record,
            }),
        )
        .expect("consume pairing");
        assert_eq!(redeemed["matched"], json!(true));
        schemas::validate_node_registry(&redeemed["value"], "pairingRecord")
            .expect("redeemed record must remain schema-valid");
    }

    #[test]
    fn wait_record_lifecycle_validates_against_device_waits_contract_schema() {
        let device_key = device_waits::dispatch(
            "desktop_waits_device_key",
            &json!({"kind": "id", "value": "agent-1"}),
        )
        .unwrap();
        let wait = device_waits::dispatch(
            "desktop_waits_build_records",
            &json!({
                "kind": "wait",
                "owner": 7,
                "wait_id": "dw-1",
                "conversation_id": "conv-1",
                "device": {"selector": "Laptop", "agentId": "agent-1", "name": "Laptop", "key": device_key},
                "reason": "run integration suite",
                "wake": {"toolsConfig": {}, "overrides": {}},
                "source": {"taskId": "task-1", "turnId": "turn-1"},
                "created_at": 1_700_000_000_000i64,
            }),
        )
        .expect("build wait");
        schemas::validate_device_wait(&wait, "wait").expect("wait conforms to schema");

        let plan = device_waits::dispatch(
            "desktop_waits_deliver_plan",
            &json!({
                "disposition": "started",
                "wait_id": "dw-1",
                "command_id": "device-wait:abc",
                "now_ms": 1_700_000_060_000i64,
                "connection": {"agent_id": "agent-1", "connection_epoch": 1, "connected_at": 1_700_000_050.0},
            }),
        )
        .expect("deliver plan");
        let closed = device_waits::dispatch(
            "desktop_waits_close_transition",
            &json!({
                "current": wait,
                "state": plan["state"],
                "closed_at": 1_700_000_060_000i64,
                "close_reason": plan["close_reason"],
                "delivery": plan["delivery"],
            }),
        )
        .expect("close wait");
        assert_eq!(closed["changed"], json!(true));
        schemas::validate_device_wait(&closed["record"], "wait")
            .expect("delivered wait conforms to schema");
    }

    #[test]
    fn bridge_registered_agent_projects_the_latest_admitted_route() {
        let register = |meta: Value, prev: Value| {
            bridge::dispatch(
                "desktop_bridge_register_agent_merge",
                &json!({
                    "agent_id": "a1", "user_id": "7", "key_id": "k1", "now": 100.0,
                    "meta": meta, "prev": prev,
                }),
            )
            .unwrap()["record"]
                .clone()
        };
        let relayed = register(json!({"route":"browser_relay"}), Value::Null);
        assert_eq!(relayed["route"], json!("browser_relay"));
        let direct = register(json!({"route":"direct"}), relayed);
        assert_eq!(direct["route"], json!("direct"));
        assert_eq!(
            register(json!({"route":"unrecognized"}), direct.clone())["route"],
            Value::Null
        );
        assert_eq!(register(json!({}), direct)["route"], Value::Null);
    }

    #[test]
    fn bridge_registered_agent_projects_valid_system_facts_and_gating() {
        let reg = bridge::dispatch(
            "desktop_bridge_register_agent_merge",
            &json!({
                "agent_id": "a1",
                "user_id": "7",
                "key_id": "k1",
                "now": 100.0,
                "connected_window_s": 15.0,
                "meta": {
                    "name": "DevBox",
                    "protocol_version": 3,
                    "capabilities": {"write": true},
                    "system": {"os": "linux", "release": "6.8", "arch": "x86_64", "shells": {"available": ["sh"], "default": "sh"}},
                },
            }),
        )
        .expect("register agent");
        assert!(schemas::is_valid_system_facts(&reg["record"]["system"]));
        let refusal = bridge::dispatch(
            "desktop_bridge_permission_refusal",
            &json!({
                "cmd_type": "desktop_write_file",
                "agent": reg["record"],
                "home_tiers": {"read": true, "write": false},
            }),
        )
        .unwrap();
        assert!(refusal
            .as_str()
            .unwrap()
            .contains("PUT /api/v4/devices/a1/ceiling"));
    }

    #[test]
    fn adapter_bundle_provisions_ready_provider_and_reconciles_model_drift() {
        let built = adapter::dispatch(
            "desktop_adapter_provider_bundle",
            &json!({
                "agent_id": "agent-123456",
                "agent_name": "box",
                "port": 8317,
                "model_ids": ["gpt-5", "claude-opus"],
                "unknown_context_budget": 128000,
            }),
        )
        .expect("build bundle");
        let status = adapter::dispatch(
            "desktop_adapter_provider_status",
            &json!({"agent_id": "agent-123456", "document": built["bundle"]}),
        )
        .expect("eval status");
        assert_eq!(status["provider_ready"], json!(true));
        assert_eq!(status["model_count"], json!(2));

        let diff = adapter::dispatch(
            "desktop_adapter_quota_sync_diff",
            &json!({"agent_id": "agent-123456", "document": built["bundle"], "models": ["gpt-5", "claude-opus", "gemini-2.5"]}),
        )
        .expect("diff models");
        assert_eq!(diff["should_provision"], json!(true));
        assert_eq!(diff["agent_name"], json!("box"));
    }
}
