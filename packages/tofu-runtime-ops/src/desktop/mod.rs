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
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine;
    use serde_json::json;

    #[test]
    fn schemas_validate_all_four_contracts() {
        assert!(schemas::is_valid_system_facts(&json!({
            "os": "linux",
            "release": "6.8",
            "arch": "x86_64",
            "shells": {"available": ["sh"], "default": "sh"}
        })));
        assert!(!schemas::is_valid_system_facts(&json!({
            "os": "freebsd",
            "shells": {"available": ["sh"], "default": "sh"}
        })));

        let err = schemas::validate_device_policy(
            &json!({"expected_revision": 0, "tiers": {"read": false}}),
            "CeilingRequest",
        )
        .unwrap_err();
        assert!(err
            .message
            .starts_with("Invalid device policy CeilingRequest (tiers.read):"));

        let err = schemas::validate_device_wait(
            &json!({"device": "", "reason": "hi"}),
            "awaitDeviceArguments",
        )
        .unwrap_err();
        assert!(err
            .message
            .starts_with("Invalid device wait awaitDeviceArguments (device):"));

        let err =
            schemas::validate_node_registry(&json!({"name": ""}), "renameRequest").unwrap_err();
        assert!(err
            .message
            .starts_with("Invalid node registry renameRequest (name):"));
    }

    #[test]
    fn bridge_format_and_take_pending() {
        let out = bridge::dispatch(
            "desktop_bridge_format_result",
            &json!({
                "cmd_type": "desktop_list_files",
                "result": {
                    "file_receipts_version": 1,
                    "output": {
                        "path": "/tmp",
                        "entries": [
                            {"name": "dir1", "type": "dir"},
                            {"name": "a.txt", "type": "file", "size": 123456}
                        ],
                        "total": 2
                    }
                }
            }),
        )
        .unwrap();
        assert_eq!(
            out,
            json!("Directory: /tmp (2 entries)\n  dir1/\n  a.txt (123,456 bytes)")
        );

        let plan = bridge::dispatch(
            "desktop_bridge_take_pending_plan",
            &json!({
                "agent_id": "a1",
                "user_id": "7",
                "home_tiers": {"read": true, "write": false, "exec": false, "gui": false, "egress": false, "codex_login": false},
                "now": 100.0,
                "connected_window_s": 15.0,
                "command_ttl_s": 90.0,
                "command_batch_limit": 256,
                "protocol_version": 3,
                "agents": {"a1": {"user_id": "7", "last_seen": 99.0, "protocol_version": 3, "active_command_ids": []}},
                "commands": [
                    {"id": "c1", "type": "desktop_list_files", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 98.0, "event_set": false},
                    {"id": "c2", "type": "egress_cancel", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 99.0, "event_set": false},
                    {"id": "c3", "type": "desktop_write_file", "params": {}, "user_id": "7", "target_agent_id": "a1", "created_at": 99.0, "event_set": false}
                ]
            }),
        )
        .unwrap();
        assert_eq!(plan["pending"][0]["id"], json!("c2"));
        assert_eq!(plan["pending"][1]["id"], json!("c1"));
        assert_eq!(plan["pending"][1]["deadline_enforced"], json!(false));
        assert_eq!(plan["withdrawn"][0]["id"], json!("c3"));
    }

    #[test]
    fn adapter_bundle_and_status() {
        let res = adapter::dispatch(
            "desktop_adapter_provider_bundle",
            &json!({
                "agent_id": "agent-123456",
                "agent_name": "box",
                "port": 8317,
                "model_ids": ["gpt-5", "claude-opus"],
                "unknown_context_budget": 128000
            }),
        )
        .unwrap();
        let bundle = &res["bundle"];
        assert_eq!(
            bundle["providers"][0]["provider_id"],
            json!("adapter_agent-12")
        );
        assert_eq!(
            bundle["offerings"][0]["pending_model_id"],
            json!("claude-opus")
        );
        let status = adapter::dispatch(
            "desktop_adapter_provider_status",
            &json!({"agent_id": "agent-123456", "document": bundle}),
        )
        .unwrap();
        assert_eq!(status["provider_ready"], json!(true));
        assert_eq!(status["model_count"], json!(2));
    }

    #[test]
    fn pairing_and_waits_smoke() {
        let reply = pairing::dispatch(
            "desktop_pairing_lan_reply",
            &json!({
                "data_b64": B64.encode(b"TOFU-DESKTOP-DISC\x01"),
                "magic_b64": B64.encode(b"TOFU-DESKTOP-DISC\x01"),
                "secret": "sec",
                "url": "http://192.168.1.50:15000"
            }),
        )
        .unwrap();
        let raw = B64.decode(reply.as_str().unwrap()).unwrap();
        assert_eq!(&raw[16..], b"http://192.168.1.50:15000");

        let wid = device_waits::dispatch(
            "desktop_waits_wake_command_id",
            &json!({"owner": 7, "wait_id": "dw-1"}),
        )
        .unwrap();
        assert!(wid.as_str().unwrap().starts_with("device-wait:"));

        let notice = device_waits::dispatch(
            "desktop_waits_render_notice",
            &json!({
                "record": {
                    "waitId": "dw-1",
                    "device": {"selector": "laptop", "agentId": "a1", "name": "Laptop"},
                    "createdAt": 1_700_000_000_000i64,
                    "reason": "build project"
                },
                "connection": {"agent_id": "a1", "name": "Laptop", "connected_at": 1_700_000_060.0}
            }),
        )
        .unwrap();
        let text = notice.as_str().unwrap();
        assert!(text.contains("Device: Laptop (agent a1) connected at 2023-11-14T22:14:20+00:00."));
        assert!(text.contains("Wait dw-1"));
        assert!(text.contains("build project"));
    }

    #[test]
    fn bridge_stream_bounds() {
        let plan = bridge::dispatch(
            "desktop_bridge_resolve_streams_plan",
            &json!({
                "frames": [
                    {"cmd_id": "s1", "seq": 1, "stream": "stdout", "data": "ok"},
                    {"cmd_id": "s1", "seq": 2, "stream": "stdout", "data": "toolong"}
                ],
                "agent_id": "a1",
                "user_id": "7",
                "now": 100.0,
                "connected_window_s": 15.0,
                "command_ttl_s": 90.0,
                "streams": {},
                "commands": {
                    "s1": {
                        "id": "s1",
                        "type": "desktop_run_command",
                        "user_id": "7",
                        "claimed_agent_id": "a1",
                        "event_set": false,
                        "stream_limits": {"bytes": 100, "frames": 10, "frame_bytes": 4}
                    }
                },
                "agents": {}
            }),
        )
        .unwrap();
        assert_eq!(plan["count"], json!(1));
        assert_eq!(plan["stream_errors"], json!(["s1"]));
    }
}
