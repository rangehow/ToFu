//! Pure-Rust Feishu startup route selection, saved-config extraction, and connection state machine.

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::feishu::{opt_bool, opt_str, opt_str_vec};

const ROUTE_UNREACHABLE_DETAIL: &str =
    "This server cannot reach the Feishu open platform; Tofu reconnects once its network route recovers";
const SESSION_CLOSED_DETAIL: &str = "The Feishu long connection closed; reconnecting";
const NOT_RUNNING_DETAIL: &str = "The Feishu bot is not running; save the settings again";

/// Select the network route index matching `lark_oapi`'s process-proxy behavior.
pub(crate) fn op_select_session_route(payload: &Value) -> CoreUtilsResult<Value> {
    let route_ids = opt_str_vec(payload, "route_ids");
    let has_env_proxy = opt_bool(payload, "has_env_proxy").unwrap_or(false);
    let idx = if has_env_proxy {
        route_ids
            .iter()
            .position(|id| id.starts_with("env:"))
            .unwrap_or(0)
    } else {
        0
    };
    Ok(json!({ "index": idx }))
}

/// Evaluate the channel account-state `{state, detail}` of Feishu's long connection.
pub(crate) fn op_connection_status(payload: &Value) -> CoreUtilsResult<Value> {
    let enabled = opt_bool(payload, "enabled").unwrap_or(false);
    if !enabled {
        return Ok(json!({ "state": "disabled", "detail": "" }));
    }
    let state = opt_str(payload, "state").unwrap_or("disabled");
    let detail = opt_str(payload, "detail").unwrap_or_default();
    let bot_running = opt_bool(payload, "bot_running").unwrap_or(false);

    if state == "starting" && bot_running {
        return Ok(json!({ "state": "connected", "detail": "" }));
    }
    if !bot_running && matches!(state, "starting" | "disabled") {
        return Ok(json!({ "state": "disconnected", "detail": NOT_RUNNING_DETAIL }));
    }
    Ok(json!({ "state": state, "detail": detail }))
}

/// Compute state transition and route failure classification for one WebSocket loop event.
pub(crate) fn op_connection_loop_step(payload: &Value) -> CoreUtilsResult<Value> {
    let event = opt_str(payload, "event")
        .ok_or_else(|| CoreUtilsError::value_error("startup loop event is required"))?;
    match event {
        "circuit_blocked" => {
            let current_state = opt_str(payload, "current_state").unwrap_or_default();
            let should_report = current_state != "disconnected";
            Ok(json!({
                "should_report": should_report,
                "state": "disconnected",
                "detail": ROUTE_UNREACHABLE_DETAIL,
            }))
        }
        "session_ended" => Ok(json!({
            "state": "disconnected",
            "detail": SESSION_CLOSED_DETAIL,
            "failure_kind": "session_failed",
        })),
        "session_error" => {
            let exc_type = opt_str(payload, "exc_type").unwrap_or("Exception");
            let exc_msg = opt_str(payload, "exc_msg").unwrap_or_default();
            let is_connect_fail = opt_bool(payload, "is_connect_fail").unwrap_or(false);
            let failure_kind = if is_connect_fail {
                "network_fail"
            } else {
                "session_failed"
            };
            Ok(json!({
                "state": "disconnected",
                "detail": format!("{exc_type}: {exc_msg}"),
                "failure_kind": failure_kind,
            }))
        }
        "sdk_missing" => {
            let error = opt_str(payload, "error").unwrap_or_default();
            Ok(json!({
                "state": "runtime_unavailable",
                "detail": format!("The Lark SDK (lark_oapi) is not installed on this server: {error}"),
            }))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown startup loop event: {event}"
        ))),
    }
}

/// Extract a non-empty `feishu` configuration block from `server_config.json`.
pub(crate) fn op_extract_saved_config_block(payload: &Value) -> CoreUtilsResult<Value> {
    let block = payload
        .get("saved")
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("feishu"))
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .cloned();
    match block {
        Some(obj) => Ok(json!({ "has_block": true, "block": Value::Object(obj) })),
        None => Ok(json!({ "has_block": false, "block": Value::Null })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_session_route_prefers_env_when_proxy_active() {
        let env = op_select_session_route(&json!({
            "route_ids": ["direct", "env:https"],
            "has_env_proxy": true
        }))
        .unwrap();
        assert_eq!(env["index"], json!(1));

        let direct = op_select_session_route(&json!({
            "route_ids": ["direct", "env:https"],
            "has_env_proxy": false
        }))
        .unwrap();
        assert_eq!(direct["index"], json!(0));
    }

    #[test]
    fn connection_status_transitions() {
        let disabled = op_connection_status(&json!({
            "enabled": false, "state": "starting", "detail": "", "bot_running": true
        }))
        .unwrap();
        assert_eq!(disabled, json!({"state": "disabled", "detail": ""}));

        let connected = op_connection_status(&json!({
            "enabled": true, "state": "starting", "detail": "", "bot_running": true
        }))
        .unwrap();
        assert_eq!(connected, json!({"state": "connected", "detail": ""}));

        let stopped = op_connection_status(&json!({
            "enabled": true, "state": "starting", "detail": "", "bot_running": false
        }))
        .unwrap();
        assert_eq!(stopped["state"], json!("disconnected"));
        assert!(stopped["detail"].as_str().unwrap().contains("not running"));
    }

    #[test]
    fn connection_loop_step_classifies_failures() {
        let net = op_connection_loop_step(&json!({
            "event": "session_error",
            "exc_type": "ConnectTimeout",
            "exc_msg": "timed out",
            "is_connect_fail": true
        }))
        .unwrap();
        assert_eq!(net["failure_kind"], json!("network_fail"));
        assert_eq!(net["detail"], json!("ConnectTimeout: timed out"));

        let blocked = op_connection_loop_step(&json!({
            "event": "circuit_blocked",
            "current_state": "starting"
        }))
        .unwrap();
        assert_eq!(blocked["should_report"], json!(true));
        assert!(blocked["detail"]
            .as_str()
            .unwrap()
            .contains("network route"));
    }

    #[test]
    fn extract_saved_config_block_ignores_empty_or_missing() {
        let empty = op_extract_saved_config_block(&json!({ "saved": { "feishu": {} } })).unwrap();
        assert_eq!(empty["has_block"], json!(false));

        let present = op_extract_saved_config_block(&json!({
            "saved": { "feishu": { "app_id": "cli_1" } }
        }))
        .unwrap();
        assert_eq!(present["has_block"], json!(true));
        assert_eq!(present["block"]["app_id"], json!("cli_1"));
    }
}
