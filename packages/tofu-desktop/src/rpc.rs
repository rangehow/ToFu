//! JSON-lines RPC dispatcher for the desktop bridge state authority.

use serde_json::{json, Map, Value};

use tofu_runtime_ops::desktop::bridge::dispatch as bridge_op;

use crate::error::{DesktopError, DesktopResult};
use crate::state::DesktopEngine;

pub const OP_NAMES: &[&str] = &[
    "desktop.state.reset",
    "desktop.state.clear_agents",
    "desktop.config",
    "desktop.time.last_poll",
    "desktop.time.record_poll",
    "desktop.time.connected",
    "desktop.agent.register",
    "desktop.agent.get",
    "desktop.agent.needs_manifest_resync",
    "desktop.agent.online",
    "desktop.agent.list",
    "desktop.agent.online_connection",
    "desktop.agent.sweep_liveness",
    "desktop.agent.next_liveness_deadline",
    "desktop.agent.settle_lost_claims",
    "desktop.command.enqueue",
    "desktop.command.attach",
    "desktop.command.detach",
    "desktop.command.retire",
    "desktop.command.get",
    "desktop.command.active",
    "desktop.command.pending_count",
    "desktop.command.take_pending",
    "desktop.command.consume",
    "desktop.command.release",
    "desktop.command.resolve_results",
    "desktop.command.resolve_streams",
    "desktop.command.addressing_error",
    "desktop.stream.frames",
    "desktop.stream.snapshot",
    "desktop.stream.reassemble",
    "desktop.stream.sweep",
    "desktop.credential.disconnect",
    "desktop.device.summary",
    "desktop.device.listing",
    "desktop.device.match",
    "desktop.device.resolve",
    "desktop.device.permission_refusal",
    "desktop.result.format",
    "desktop.system.facts",
    "desktop.protocol_features.sanitize",
    "desktop.validate.timeout",
    "desktop.validate.stream_limits",
];

pub struct RpcEngine {
    state: DesktopEngine,
}

impl Default for RpcEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RpcEngine {
    pub fn new() -> Self {
        Self {
            state: DesktopEngine::new(),
        }
    }

    pub fn dispatch(&mut self, op: &str, payload: &Value) -> DesktopResult<Value> {
        if op == "ping" {
            return Ok(json!({
                "ok": true,
                "engine": "tofu-desktop",
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
            }));
        }
        match op {
            "desktop.config" => Ok(self.state.config_snapshot()),
            "desktop.state.reset" => {
                self.state.reset();
                Ok(Value::Null)
            }
            "desktop.state.clear_agents" => {
                self.state.clear_agents();
                Ok(Value::Null)
            }
            "desktop.time.last_poll" => Ok(json!(self.state.last_poll_time())),
            "desktop.time.record_poll" => {
                self.state.record_poll(number(payload, "now"));
                Ok(Value::Null)
            }
            "desktop.time.connected" => {
                Ok(Value::Bool(self.state.is_connected(number(payload, "now"))))
            }
            "desktop.agent.register" => {
                let meta = object(payload, "meta");
                let merged_manifest = payload
                    .get("merged_manifest")
                    .cloned()
                    .unwrap_or(Value::Null);
                let resync_required = payload
                    .get("resync_required")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.state.register_agent(crate::state::AgentRegistration {
                    agent_id: &text(payload, "agent_id"),
                    meta: &meta,
                    user_id: &text(payload, "user_id"),
                    key_id: &text(payload, "key_id"),
                    now: number(payload, "now"),
                    merged_manifest,
                    resync_required,
                })
            }
            "desktop.agent.get" => Ok(self.state.agent_snapshot(&text(payload, "agent_id"))),
            "desktop.agent.needs_manifest_resync" => {
                Ok(Value::Bool(self.state.agent_needs_manifest_resync(
                    &text(payload, "agent_id"),
                    &text(payload, "user_id"),
                )))
            }
            "desktop.agent.online" => Ok(Value::Array(
                self.state.online_agents(number(payload, "now")),
            )),
            "desktop.agent.list" => {
                let user_id = payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty());
                Ok(Value::Array(
                    self.state.list_agents(number(payload, "now"), user_id),
                ))
            }
            "desktop.agent.online_connection" => Ok(self.state.online_connection(
                &text(payload, "agent_id"),
                &text(payload, "user_id"),
                number(payload, "now"),
            )),
            "desktop.agent.sweep_liveness" => self.state.sweep_liveness(number(payload, "now")),
            "desktop.agent.next_liveness_deadline" => Ok(json!(self
                .state
                .next_liveness_deadline(number(payload, "now")))),
            "desktop.agent.settle_lost_claims" => {
                let active = payload
                    .get("active_command_ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                self.state.settle_lost_claims(
                    &text(payload, "agent_id"),
                    &text(payload, "user_id"),
                    &active,
                )
            }
            "desktop.command.enqueue" => {
                let stream_limits = payload
                    .get("stream_limits")
                    .filter(|value| !value.is_null())
                    .cloned();
                self.state.enqueue_command(crate::state::NewCommand {
                    cmd_type: text(payload, "cmd_type"),
                    params: payload.get("params").cloned().unwrap_or(Value::Null),
                    target_agent_id: optional_text(payload, "target_agent_id"),
                    user_id: text(payload, "user_id"),
                    cmd_id: text(payload, "cmd_id"),
                    ttl: optional_number(payload, "ttl"),
                    stream_limits,
                    fire_and_forget: payload
                        .get("fire_and_forget")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    now: number(payload, "now"),
                })
            }
            "desktop.command.attach" => self.state.attach_existing(
                &text(payload, "cmd_id"),
                &text(payload, "cmd_type"),
                optional_text(payload, "target_agent_id").as_deref(),
                &text(payload, "user_id"),
            ),
            "desktop.command.detach" => Ok(Value::Bool(
                self.state.detach_command(&text(payload, "cmd_id")),
            )),
            "desktop.command.retire" => Ok(self.state.retire_command(&text(payload, "cmd_id"))),
            "desktop.command.get" => Ok(self.state.command_snapshot(
                &text(payload, "cmd_id"),
                payload
                    .get("include_params")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            )),
            "desktop.command.active" => Ok(Value::Bool(
                self.state
                    .command_active_by_id(&text(payload, "cmd_id"), number(payload, "now")),
            )),
            "desktop.command.pending_count" => Ok(json!(self.state.pending_commands_count())),
            "desktop.command.take_pending" => self.state.take_pending_commands(
                &text(payload, "agent_id"),
                &text(payload, "user_id"),
                Value::Object(object(payload, "home_tiers")),
                number(payload, "now"),
            ),
            "desktop.command.consume" => self.state.consume_command(
                &text(payload, "cmd_id"),
                &text(payload, "target_agent_id"),
                &text(payload, "user_id"),
            ),
            "desktop.command.release" => Ok(Value::Bool(self.state.release_command(
                &text(payload, "cmd_id"),
                &text(payload, "target_agent_id"),
                &text(payload, "user_id"),
            ))),
            "desktop.command.resolve_results" => {
                let results = payload
                    .get("results")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                Ok(self.state.resolve_results(
                    &results,
                    &text(payload, "agent_id"),
                    &text(payload, "user_id"),
                ))
            }
            "desktop.command.resolve_streams" => {
                let frames = payload
                    .get("frames")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                self.state.resolve_streams(
                    &frames,
                    &text(payload, "agent_id"),
                    &text(payload, "user_id"),
                    number(payload, "now"),
                )
            }
            "desktop.command.addressing_error" => self.state.addressing_enqueue_error(
                optional_text(payload, "target_agent_id").as_deref(),
                &text(payload, "user_id"),
                number(payload, "now"),
            ),
            "desktop.stream.frames" => self.state.stream_frames(
                &text(payload, "cmd_id"),
                payload
                    .get("since_seq")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                number(payload, "now"),
            ),
            "desktop.stream.snapshot" => Ok(self.state.stream_snapshot(&text(payload, "cmd_id"))),
            "desktop.stream.reassemble" => {
                let frames = payload
                    .get("frames")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                bridge_op(
                    "desktop_bridge_reassemble_stream",
                    &json!({
                        "frames": frames,
                        "done": payload.get("done").and_then(Value::as_bool).unwrap_or(false),
                    }),
                )
                .map_err(DesktopError::from)
            }
            "desktop.stream.sweep" => {
                Ok(json!(self.state.sweep_streams(number(payload, "now"))?))
            }
            "desktop.credential.disconnect" => self
                .state
                .disconnect_credential(&text(payload, "key_id"), &text(payload, "user_id")),
            "desktop.device.summary" => bridge_op(
                "desktop_bridge_device_summary",
                &json!({ "agent": payload.get("agent").cloned().unwrap_or(Value::Null) }),
            )
            .map_err(DesktopError::from),
            "desktop.device.listing" => bridge_op(
                "desktop_bridge_devices_listing",
                &json!({
                    "agents": payload.get("agents").cloned().unwrap_or_else(|| json!([])),
                }),
            )
            .map_err(DesktopError::from),
            "desktop.device.match" => bridge_op(
                "desktop_bridge_match_devices",
                &json!({
                    "agents": payload.get("agents").cloned().unwrap_or_else(|| json!([])),
                    "selector": text(payload, "selector"),
                }),
            )
            .map_err(DesktopError::from),
            "desktop.device.resolve" => bridge_op(
                "desktop_bridge_resolve_device_target",
                &json!({
                    "selector": text(payload, "selector"),
                    "agents": payload.get("agents").cloned().unwrap_or_else(|| json!([])),
                }),
            )
            .map_err(DesktopError::from),
            "desktop.device.permission_refusal" => bridge_op(
                "desktop_bridge_permission_refusal",
                &json!({
                    "cmd_type": text(payload, "cmd_type"),
                    "params": payload.get("params").cloned().unwrap_or_else(|| json!({})),
                    "agent": payload.get("agent").cloned().unwrap_or(Value::Null),
                    "home_tiers": payload.get("home_tiers").cloned().unwrap_or_else(|| json!({})),
                }),
            )
            .map_err(DesktopError::from),
            "desktop.result.format" => bridge_op(
                "desktop_bridge_format_result",
                &json!({
                    "cmd_type": text(payload, "cmd_type"),
                    "result": payload.get("result").cloned().unwrap_or(Value::Null),
                }),
            )
            .map_err(DesktopError::from),
            "desktop.system.facts" => bridge_op(
                "desktop_bridge_system_facts",
                &json!({ "value": payload.get("value").cloned().unwrap_or(Value::Null) }),
            )
            .map_err(DesktopError::from),
            "desktop.protocol_features.sanitize" => bridge_op(
                "desktop_bridge_sanitize_protocol_features",
                &json!({ "value": payload.get("value").cloned().unwrap_or(Value::Null) }),
            )
            .map_err(DesktopError::from),
            "desktop.validate.timeout" => bridge_op(
                "desktop_bridge_validate_timeout",
                &json!({ "timeout": payload.get("timeout").cloned().unwrap_or(Value::Null) }),
            )
            .map_err(DesktopError::from),
            "desktop.validate.stream_limits" => bridge_op(
                "desktop_bridge_validate_stream_limits",
                &json!({
                    "stream_limits": payload.get("stream_limits").cloned().unwrap_or(Value::Null),
                }),
            )
            .map_err(DesktopError::from),
            _ => Err(DesktopError::unknown_op(op)),
        }
    }
}

fn text(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn optional_text(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn number(payload: &Value, key: &str) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn optional_number(payload: &Value, key: &str) -> Option<f64> {
    payload.get(key).and_then(Value::as_f64)
}

fn object(payload: &Value, key: &str) -> Map<String, Value> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}
