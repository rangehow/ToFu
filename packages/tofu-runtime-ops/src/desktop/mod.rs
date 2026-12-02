//! Pure-Rust domain operations for `lib/desktop/`.

pub mod adapter;
pub mod bridge;
pub mod device_policy;
pub mod device_waits;
pub mod egress;
pub mod egress_preferences;
pub mod fabric;
pub mod node_registry;
pub mod pairing;
pub mod remote;
pub mod routing;
pub mod schemas;

use serde_json::Value;

use crate::error::{OpsError, OpsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    // bridge
    "desktop_bridge_format_result",
    "desktop_bridge_system_facts",
    "desktop_bridge_sanitize_protocol_features",
    "desktop_bridge_device_summary",
    "desktop_bridge_devices_listing",
    "desktop_bridge_match_devices",
    "desktop_bridge_resolve_device_target",
    "desktop_bridge_addressing_enqueue_error",
    "desktop_bridge_permission_refusal",
    "desktop_bridge_register_agent_merge",
    "desktop_bridge_validate_timeout",
    "desktop_bridge_validate_stream_limits",
    "desktop_bridge_attach_existing_check",
    "desktop_bridge_sweep_streams_plan",
    "desktop_bridge_resolve_streams_plan",
    "desktop_bridge_reassemble_stream",
    "desktop_bridge_consume_command",
    "desktop_bridge_take_pending_plan",
    "desktop_bridge_expire_lost_agents_plan",
    "desktop_bridge_disconnect_credential_plan",
    "desktop_bridge_settle_lost_claims_plan",
    // egress
    "desktop_egress_host_allowed",
    "desktop_egress_loopback_allowed",
    "desktop_egress_check_target",
    "desktop_egress_filter_online_agents",
    "desktop_egress_note_failure",
    "desktop_egress_order_agents",
    "desktop_egress_route_verdict",
    "desktop_egress_decode_frames",
    "desktop_egress_split_line",
    "desktop_egress_clamp_chunk_size",
    "desktop_egress_status_eval",
    "desktop_egress_build_http_params",
    "desktop_egress_decode_http_response",
    "desktop_egress_build_stream_params",
    "desktop_egress_validate_pin",
    "desktop_egress_build_relay_request",
    // adapter
    "desktop_adapter_provider_id",
    "desktop_adapter_stable_resource_id",
    "desktop_adapter_provider_bundle",
    "desktop_adapter_provider_status",
    "desktop_adapter_account_provider",
    "desktop_adapter_normalize_accounts",
    "desktop_adapter_management_prepare",
    "desktop_adapter_management_parse",
    "desktop_adapter_oauth_start_path",
    "desktop_adapter_oauth_start_parse",
    "desktop_adapter_oauth_status_url",
    "desktop_adapter_oauth_status_parse",
    "desktop_adapter_oauth_callback_payload",
    "desktop_adapter_delete_account_plan",
    "desktop_adapter_parse_models",
    "desktop_adapter_status_summary",
    "desktop_adapter_quota_sync_diff",
    "desktop_adapter_policy_public",
    "desktop_adapter_is_provider",
    "desktop_adapter_ensure_params",
    // fabric
    "desktop_fabric_sanitize_id",
    "desktop_fabric_empty_config",
    "desktop_fabric_normalize_config",
    "desktop_fabric_build_owner_projection",
    "desktop_fabric_check_reachability",
    "desktop_fabric_compact_summary",
    // node_registry
    "desktop_node_validate",
    "desktop_node_valid_id",
    "desktop_node_observe_boot",
    "desktop_node_checked_row",
    "desktop_node_policy_witness",
    "desktop_node_plan_pairing",
    "desktop_node_plan_confirm",
    "desktop_node_plan_reject",
    "desktop_node_plan_rename",
    "desktop_node_plan_forget",
    "desktop_node_plan_forget_credential",
    "desktop_node_plan_admit_poll",
    "desktop_node_plan_adopt",
    "desktop_node_plan_record_conflict",
    // pairing
    "desktop_pairing_digest",
    "desktop_pairing_build_record",
    "desktop_pairing_claim_index_check",
    "desktop_pairing_consume_transition",
    "desktop_pairing_pending_codes",
    "desktop_pairing_sweep_plan",
    "desktop_pairing_ip_budget_check",
    "desktop_pairing_ip_record_failure",
    "desktop_pairing_lan_refusal",
    "desktop_pairing_lan_reply",
    // device_waits
    "desktop_waits_validate",
    "desktop_waits_device_key",
    "desktop_waits_connection_device_keys",
    "desktop_waits_wake_command_id",
    "desktop_waits_iso",
    "desktop_waits_render_notice",
    "desktop_waits_public_view",
    "desktop_waits_wake_capture",
    "desktop_waits_checked_row",
    "desktop_waits_wait_key",
    "desktop_waits_pointer_key",
    "desktop_waits_build_records",
    "desktop_waits_page_prepare",
    "desktop_waits_page_validate_rows",
    "desktop_waits_page_finalize",
    "desktop_waits_close_transition",
    "desktop_waits_deliver_plan",
    "desktop_waits_resolve_device",
    "desktop_waits_match_online_agent",
    "desktop_waits_offline_hint",
    "desktop_waits_await_parse_args",
    "desktop_waits_await_render_result",
    "desktop_waits_bridge_owner",
    // device_policy
    "desktop_policy_validate",
    "desktop_policy_empty",
    "desktop_policy_checked_row",
    "desktop_policy_ceiling_tiers",
    "desktop_policy_intersect",
    "desktop_policy_permissions_view",
    "desktop_policy_permissions_listing",
    "desktop_policy_prepare_ceiling",
    "desktop_policy_mutate_plan",
    // routing
    "desktop_routing_device_kind",
    "desktop_routing_call_idempotency_key",
    "desktop_routing_route_call",
    // remote
    "desktop_remote_worktree_binding",
    "desktop_remote_parse_remote_path",
    "desktop_remote_validate_binding",
    "desktop_remote_parse_workspace_path",
    "desktop_remote_distributed_workspace_binding",
    // egress_preferences
    "desktop_egress_pref_validate_agent_id",
    "desktop_egress_pref_extract_legacy",
    "desktop_egress_pref_result_agent_id",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> OpsResult<Value> {
    if op.starts_with("desktop_bridge_") {
        bridge::dispatch(op, payload)
    } else if op.starts_with("desktop_egress_pref_") {
        egress_preferences::dispatch(op, payload)
    } else if op.starts_with("desktop_egress_") {
        egress::dispatch(op, payload)
    } else if op.starts_with("desktop_adapter_") {
        adapter::dispatch(op, payload)
    } else if op.starts_with("desktop_fabric_") {
        fabric::dispatch(op, payload)
    } else if op.starts_with("desktop_node_") {
        node_registry::dispatch(op, payload)
    } else if op.starts_with("desktop_pairing_") {
        pairing::dispatch(op, payload)
    } else if op.starts_with("desktop_waits_") {
        device_waits::dispatch(op, payload)
    } else if op.starts_with("desktop_policy_") {
        device_policy::dispatch(op, payload)
    } else if op.starts_with("desktop_routing_") {
        routing::dispatch(op, payload)
    } else if op.starts_with("desktop_remote_") {
        remote::dispatch(op, payload)
    } else {
        Err(OpsError::value_error(format!("unknown desktop op: {op}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine;
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn op_names_complete_unique_and_prefixed() {
        let mut expected: Vec<&str> = Vec::new();
        expected.extend(bridge::OP_NAMES);
        expected.extend(egress::OP_NAMES);
        expected.extend(adapter::OP_NAMES);
        expected.extend(fabric::OP_NAMES);
        expected.extend(node_registry::OP_NAMES);
        expected.extend(pairing::OP_NAMES);
        expected.extend(device_waits::OP_NAMES);
        expected.extend(device_policy::OP_NAMES);
        expected.extend(routing::OP_NAMES);
        expected.extend(remote::OP_NAMES);
        expected.extend(egress_preferences::OP_NAMES);
        assert_eq!(OP_NAMES, expected.as_slice());
        let unique: HashSet<&str> = OP_NAMES.iter().copied().collect();
        assert_eq!(unique.len(), OP_NAMES.len());
        for &op in OP_NAMES {
            assert!(op.starts_with("desktop_"), "bad prefix: {op}");
            assert!(!op.starts_with("desktop_dist_"), "collides dist: {op}");
        }
    }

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
        let mut st = RpcState::new();
        let out = dispatch(
            &mut st,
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

        let plan = dispatch(
            &mut st,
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
    fn egress_frames_and_ordering() {
        let mut st = RpcState::new();
        let ordered = dispatch(
            &mut st,
            "desktop_egress_order_agents",
            &json!({
                "agents": [
                    {"agent_id": "a1", "last_seen": 10.0},
                    {"agent_id": "a2", "last_seen": 5.0}
                ],
                "pinned": "a1",
                "last_success": {},
                "last_failure": {"a1": [20.0, 1]},
                "now": 15.0
            }),
        )
        .unwrap();
        assert_eq!(ordered[0]["agent_id"], json!("a2"));
        assert_eq!(ordered[1]["agent_id"], json!("a1"));

        let decoded = dispatch(
            &mut st,
            "desktop_egress_decode_frames",
            &json!({
                "frames": [
                    [1, "meta", "{\"status\":200,\"headers\":{\"x-a\":\"1\"}}"],
                    [2, "body", B64.encode(b"hello\r\nworld")]
                ],
                "done": true,
                "seq": 0,
                "status_code": 0
            }),
        )
        .unwrap();
        assert_eq!(decoded["status_code"], json!(200));
        assert_eq!(decoded["seq"], json!(2));
        let split = dispatch(
            &mut st,
            "desktop_egress_split_line",
            &json!({"buf_b64": decoded["appended_b64"]}),
        )
        .unwrap();
        assert_eq!(split["line"], json!("hello"));
    }

    #[test]
    fn adapter_bundle_and_status() {
        let mut st = RpcState::new();
        let res = dispatch(
            &mut st,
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
        let status = dispatch(
            &mut st,
            "desktop_adapter_provider_status",
            &json!({"agent_id": "agent-123456", "document": bundle}),
        )
        .unwrap();
        assert_eq!(status["provider_ready"], json!(true));
        assert_eq!(status["model_count"], json!(2));
    }

    #[test]
    fn routing_remote_pairing_waits_fabric_smoke() {
        let mut st = RpcState::new();
        let key = dispatch(
            &mut st,
            "desktop_routing_call_idempotency_key",
            &json!({
                "user_id": "7",
                "conv_id": "c",
                "task_id": "t",
                "round_num": "3",
                "tool_call_id": "call_1",
                "fn_name": "desktop_list_files"
            }),
        )
        .unwrap();
        assert!(key.as_str().unwrap().starts_with("call-"));
        assert_eq!(key.as_str().unwrap().len(), 45);

        let parsed = dispatch(
            &mut st,
            "desktop_remote_parse_remote_path",
            &json!({"project_path": "remote:a1:C:\\work"}),
        )
        .unwrap();
        assert_eq!(parsed, json!(["a1", "C:\\work"]));

        let reply = dispatch(
            &mut st,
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

        let wid = dispatch(
            &mut st,
            "desktop_waits_wake_command_id",
            &json!({"owner": 7, "wait_id": "dw-1"}),
        )
        .unwrap();
        assert!(wid.as_str().unwrap().starts_with("device-wait:"));

        let san = dispatch(
            &mut st,
            "desktop_fabric_sanitize_id",
            &json!({"raw": "..bad/name!!", "fallback": "item"}),
        )
        .unwrap();
        assert_eq!(san, json!("bad-name"));
    }

    #[test]
    fn policy_lost_ack_and_stale_detection() {
        let mut st = RpcState::new();
        let rec = dispatch(&mut st, "desktop_policy_empty", &json!({"owner": 7})).unwrap();
        let plan = dispatch(
            &mut st,
            "desktop_policy_mutate_plan",
            &json!({
                "value": rec,
                "version": 0,
                "ceiling_write": {
                    "expected": 0,
                    "node_id": "n1",
                    "ceiling": {"write": true, "exec": false, "gui": false, "egress": false, "codex_login": false}
                },
                "has_nodes": false,
                "keep_policy": false,
                "has_next_in_nodes": false,
                "op_kind": "set_ceiling",
                "op_args": {
                    "node_id": "n1",
                    "ceiling": {"write": true, "exec": false, "gui": false, "egress": false, "codex_login": false}
                }
            }),
        )
        .unwrap();
        assert_eq!(plan["action"], json!("commit"));
        let committed = plan["value"].clone();
        assert_eq!(committed["last_ceiling_write"], json!("n1"));

        // Exact lost-ACK replay at version = expected + 1 recovers cleanly.
        let replay = dispatch(
            &mut st,
            "desktop_policy_mutate_plan",
            &json!({
                "value": committed,
                "version": 1,
                "ceiling_write": {
                    "expected": 0,
                    "node_id": "n1",
                    "ceiling": {"write": true, "exec": false, "gui": false, "egress": false, "codex_login": false}
                },
                "has_nodes": false,
                "keep_policy": false,
                "has_next_in_nodes": false,
                "op_kind": "set_ceiling",
                "op_args": {
                    "node_id": "n1",
                    "ceiling": {"write": true, "exec": false, "gui": false, "egress": false, "codex_login": false}
                }
            }),
        )
        .unwrap();
        assert_eq!(replay["action"], json!("recover_no_nodes"));

        // Different ceiling at version = expected + 1 reports stale.
        let stale = dispatch(
            &mut st,
            "desktop_policy_mutate_plan",
            &json!({
                "value": committed,
                "version": 1,
                "ceiling_write": {
                    "expected": 0,
                    "node_id": "n1",
                    "ceiling": {"write": true, "exec": true, "gui": false, "egress": false, "codex_login": false}
                },
                "has_nodes": false,
                "keep_policy": false,
                "has_next_in_nodes": false,
                "op_kind": "set_ceiling",
                "op_args": {}
            }),
        )
        .unwrap();
        assert_eq!(stale["action"], json!("stale"));
    }

    #[test]
    fn node_boot_supersede_and_waits_notice() {
        let mut st = RpcState::new();
        let first = dispatch(
            &mut st,
            "desktop_node_observe_boot",
            &json!({
                "presence": {"boot_id": "", "superseded": {}, "route": null, "rtt_ms": null, "running": 0, "seen": 0.0},
                "boot_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "frame": {"route": "direct", "rtt_ms": 12, "active_command_ids": ["c1"]},
                "now": 100.0,
                "window": 15.0
            }),
        )
        .unwrap();
        assert_eq!(first["outcome"], json!("same"));
        let second = dispatch(
            &mut st,
            "desktop_node_observe_boot",
            &json!({
                "presence": first["presence"],
                "boot_id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "frame": {"route": "direct", "rtt_ms": 10, "active_command_ids": []},
                "now": 102.0,
                "window": 15.0
            }),
        )
        .unwrap();
        assert_eq!(second["outcome"], json!("restarted"));
        let dup = dispatch(
            &mut st,
            "desktop_node_observe_boot",
            &json!({
                "presence": second["presence"],
                "boot_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "frame": {},
                "now": 103.0,
                "window": 15.0
            }),
        )
        .unwrap();
        assert_eq!(dup["outcome"], json!("superseded"));

        let notice = dispatch(
            &mut st,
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
    fn bridge_stream_bounds_and_fabric_summary() {
        let mut st = RpcState::new();
        let plan = dispatch(
            &mut st,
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

        let summary = dispatch(
            &mut st,
            "desktop_fabric_compact_summary",
            &json!({
                "resource_center": {
                    "nodes": [
                        {"id": "home", "name": "ToFu Home", "online": true, "access": ["local"]},
                        {"id": "gpu1", "name": "GPU Box", "online": true, "access": ["native"], "runtimes": ["python3"], "compute": {"accelerators": [{"count": 2, "model": "H100"}]}}
                    ],
                    "workspaces": [],
                    "network_exports": [{"target": "api.internal", "provider_node_id": "gpu1", "bridge_kind": "service_relay", "authorized": true}]
                },
                "workspace_id": null
            }),
        )
        .unwrap();
        let s = summary.as_str().unwrap();
        assert!(
            s.contains("GPU Box (gpu1): online, native; runtimes: python3; accelerators: 2x H100")
        );
        assert!(s.contains("Authorized network relays: api.internal via gpu1 (service_relay)"));
    }
}
