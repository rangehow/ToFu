#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_background_services.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{
    normalize_process_role, opt_str, opt_str_or, parse_py_int, process_role_has, py_repr_str,
    req_str, truncate_chars,
};
use serde_json::{json, Value};

pub fn plan_role_capabilities(role: &str) -> RpcResult<Value> {
    let canonical = normalize_process_role(role)?;
    Ok(json!({
        "role": canonical,
        "frontend": process_role_has(canonical, "frontend")?,
        "request_services": process_role_has(canonical, "request_services")?,
        "network_configuration": process_role_has(canonical, "network_configuration")?,
        "task_recovery": process_role_has(canonical, "task_recovery")?,
        "task_workers": process_role_has(canonical, "task_workers")?,
        "attempt_execution": process_role_has(canonical, "attempt_execution")?,
        "scheduled_jobs": process_role_has(canonical, "scheduled_jobs")?,
        "event_maintenance": process_role_has(canonical, "event_maintenance")?,
    }))
}

pub fn validate_role_latch(registered_role: &str, requested_role: &str) -> RpcResult<()> {
    if registered_role != requested_role {
        return Err(RpcError::runtime_error(format!(
            "background services already belong to process role {}, not {}",
            py_repr_str(registered_role),
            py_repr_str(requested_role),
        )));
    }
    Ok(())
}

pub fn bridge_relay_specs() -> Value {
    json!([
        {
            "label": "browser bridge relay",
            "module": "lib.browser.bridge_relay",
            "start_fn": "configure_bridge_owner",
            "stop_fn": "stop_bridge_owner",
            "warn_start": "Browser bridge relay unavailable for role",
        },
        {
            "label": "desktop bridge relay",
            "module": "lib.desktop.bridge_relay",
            "start_fn": "configure_bridge_owner",
            "stop_fn": "stop_bridge_owner",
            "warn_start": "Desktop bridge relay unavailable for role",
        },
        {
            "label": "MCP bridge relay",
            "module": "lib.mcp.bridge_relay",
            "start_fn": "configure_mcp_owner",
            "stop_fn": "stop_mcp_owner",
            "warn_start": "MCP bridge relay unavailable for role",
        },
    ])
}

pub fn plan_process_owners(channel_adapters: &[Value]) -> Value {
    let mut owners: Vec<Value> = vec![
        json!([
            "knowledge visual enrichment",
            "lib.knowledge.enrichment",
            "stop_visual_enrichment",
            "task_workers",
            true,
            null
        ]),
        json!([
            "knowledge attachment OCR",
            "lib.knowledge.image_ocr_jobs",
            "stop_attachment_image_ocr",
            "task_workers",
            true,
            null
        ]),
        json!([
            "Codex model catalogue",
            "lib.oauth.codex_catalog",
            "stop_codex_catalog_refresher",
            "request_services",
            true,
            null
        ]),
        json!([
            "proactive scheduler",
            "lib.scheduler.manager",
            "stop_scheduler_worker",
            "scheduled_jobs",
            true,
            null
        ]),
    ];
    for adapter in channel_adapters {
        let channel = adapter.get("channel").and_then(Value::as_str).unwrap_or("");
        let supervisor_module = adapter
            .get("supervisor_module")
            .and_then(Value::as_str)
            .unwrap_or("");
        let label = if channel == "dx" {
            "channel bridges".to_string()
        } else {
            format!("{channel} channel bridges")
        };
        owners.push(json!([
            label,
            supervisor_module,
            "stop_channel_bridges",
            "scheduled_jobs",
            true,
            "begin_stopping_channel_bridges",
        ]));
    }
    owners.push(json!([
        "GitHub channel sessions",
        "lib.channels.github.supervisor",
        "stop_github_sessions",
        "scheduled_jobs",
        true,
        "begin_stopping_github_sessions"
    ]));
    owners.push(json!([
        "bot channel sessions",
        "lib.channels.bots.supervisor",
        "stop_bot_sessions",
        "scheduled_jobs",
        true,
        "begin_stopping_bot_sessions"
    ]));
    owners.push(json!([
        "database panel maintenance",
        "lib.database_panel.maintenance",
        "stop_maintenance",
        "scheduled_jobs",
        true,
        null
    ]));
    Value::Array(owners)
}

pub fn describe_late_owner(label: &str, reason: &str) -> String {
    if reason.is_empty() {
        label.to_string()
    } else {
        format!("{label} ({reason})")
    }
}

pub fn truncate_reason(exc_type: &str, exc_msg: &str) -> String {
    let full = format!("{exc_type}: {exc_msg}");
    truncate_chars(&full, 200).to_string()
}

pub fn format_still_live_error(owners: &[Value], detail: &str) -> Value {
    let mut fences_storage = false;
    let mut parts: Vec<String> = Vec::with_capacity(owners.len());
    for owner in owners {
        let label = owner.get("label").and_then(Value::as_str).unwrap_or("");
        let reason = owner.get("reason").and_then(Value::as_str).unwrap_or("");
        let writes = owner
            .get("writes_storage")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if writes {
            fences_storage = true;
        }
        parts.push(describe_late_owner(label, reason));
    }
    let names = parts.join("; ");
    let consequence = if fences_storage {
        "storage stays open"
    } else {
        "storage still closes"
    };
    let detail_prefix = if detail.is_empty() {
        String::new()
    } else {
        format!("{detail}; ")
    };
    let message = format!(
        "Process background services have not quiesced: {names} ({detail_prefix}{consequence})"
    );
    json!({
        "fences_storage": fences_storage,
        "message": message,
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.background_services.plan_role_capabilities" => {
            let role = opt_str_or(payload, "process_role", "all");
            plan_role_capabilities(role)
        }
        "server.background_services.validate_role_latch" => {
            let reg = req_str(payload, "registered_role")?;
            let req = req_str(payload, "requested_role")?;
            validate_role_latch(reg, req)?;
            Ok(Value::Bool(true))
        }
        "server.background_services.bridge_relay_specs" => Ok(bridge_relay_specs()),
        "server.background_services.plan_process_owners" => {
            let adapters = payload
                .get("channel_adapters")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            Ok(plan_process_owners(adapters))
        }
        "server.background_services.describe_late_owner" => {
            let label = req_str(payload, "label")?;
            let reason = opt_str_or(payload, "reason", "");
            Ok(Value::String(describe_late_owner(label, reason)))
        }
        "server.background_services.truncate_reason" => {
            let exc_type = req_str(payload, "exc_type")?;
            let exc_msg = opt_str_or(payload, "exc_msg", "");
            Ok(Value::String(truncate_reason(exc_type, exc_msg)))
        }
        "server.background_services.format_still_live_error" => {
            let owners = payload
                .get("owners")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            let detail = opt_str_or(payload, "detail", "");
            Ok(format_still_live_error(owners, detail))
        }
        "server.background_services.plan_lan_discovery_args" => {
            let raw_port = opt_str(payload, "raw_port").unwrap_or("");
            let port_str = if raw_port.is_empty() {
                "15000"
            } else {
                raw_port
            };
            let port = parse_py_int(port_str).map_err(RpcError::value_error)?;
            let bind_host = opt_str(payload, "raw_host").unwrap_or("");
            Ok(json!({"port": port, "bind_host": bind_host}))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown background_services op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_capabilities_match_contract() {
        let api = plan_role_capabilities("api").unwrap();
        assert_eq!(api["request_services"], true);
        assert_eq!(api["task_workers"], false);
        assert_eq!(api["scheduled_jobs"], false);
        let exec = plan_role_capabilities("execution").unwrap();
        assert_eq!(exec["task_workers"], true);
        assert_eq!(exec["scheduled_jobs"], true);
        assert_eq!(exec["request_services"], false);
    }

    #[test]
    fn still_live_error_formats_fence_and_names() {
        let out = format_still_live_error(
            &[
                json!({"label": "proactive scheduler", "writes_storage": true, "reason": "still running"}),
            ],
            "",
        );
        assert_eq!(out["fences_storage"], true);
        assert_eq!(
            out["message"],
            "Process background services have not quiesced: proactive scheduler (still running) (storage stays open)"
        );
    }

    #[test]
    fn role_latch_mismatch_raises_runtime_error() {
        let err = validate_role_latch("api", "worker").unwrap_err();
        assert_eq!(err.error_type, "RuntimeError");
        assert!(err.message.contains("'api'"));
        assert!(err.message.contains("'worker'"));
    }
}
