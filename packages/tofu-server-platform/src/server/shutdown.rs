#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_shutdown.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{opt_f64, opt_str, parse_py_float, py_format_g, py_truthy, req_str};
use serde_json::{json, Value};

pub fn clamp_budget(kind: &str, raw: &str) -> RpcResult<Value> {
    let (default_val, min_val, max_val, has_bounds) = match kind {
        "hard_deadline" => (30.0, 5.0, 300.0, true),
        "keep_alive" => (15.0, 1.0, 120.0, true),
        "drain" => (3.0, f64::NEG_INFINITY, f64::INFINITY, false),
        _ => {
            return Err(RpcError::value_error(format!(
                "unknown shutdown budget kind: {kind}"
            )))
        }
    };

    let (parsed, error) = if raw.is_empty() {
        (default_val, None)
    } else {
        match parse_py_float(raw) {
            Ok(v) if v.is_finite() => (v, None),
            Ok(v) if !has_bounds => (v, None),
            Ok(v) => (v, None),
            Err(err) => (default_val, Some(err)),
        }
    };

    let value = if has_bounds {
        parsed.clamp(min_val, max_val)
    } else {
        parsed
    };
    Ok(json!({
        "value": value,
        "invalid": error.is_some(),
        "error": error,
    }))
}

pub fn independent_producers() -> Value {
    json!([
        {"module": "lib.swarm.integration", "function": "stop_swarm_cleanup_timer", "label": "swarm cleanup timer", "timeout": 2.0},
        {"module": "lib.swarm.integration", "function": "stop_swarm_output_cleanup", "label": "swarm output cleanup", "timeout": 2.0},
        {"module": "lib.netpath", "function": "stop_prober", "label": "netpath prober", "timeout": null},
        {"module": "lib.server.server_background_services", "function": "stop_lan_discovery_responder", "label": "LAN discovery responder", "timeout": 2.0},
        {"module": "lib.llm_dispatch.health_local", "function": "stop_local_health_checker", "label": "local-health checker", "timeout": 2.0},
        {"module": "lib.fs_keepalive", "function": "stop_fs_keepalive", "label": "filesystem keepalive", "timeout": 2.0},
        {"module": "lib.tasks_pkg.manager._presence_keepalive", "function": "stop_keepalive", "label": "presence keepalive", "timeout": 2.0},
        {"module": "lib.presence", "function": "stop_sweeper", "label": "presence sweeper", "timeout": 2.0},
        {"module": "lib.integration_control", "function": "stop_worker", "label": "integration worker", "timeout": 2.0},
    ])
}

pub fn post_background_steps() -> Value {
    json!([
        {"kind": "import_call", "module": "lib.storage.warmup", "attr": "stop_keep_warm", "timeout": 2.0, "label": "storage warm-up shutdown"},
        {"kind": "import_call", "module": "lib.storage.mcp_declarations", "attr": "stop_legacy_slot_compaction", "timeout": 2.0, "label": "MCP declaration compaction shutdown"},
        {"kind": "import_call", "module": "lib.pricing", "attr": "stop_pricing_refresh", "timeout": 2.0, "label": "pricing refresh shutdown"},
        {"kind": "import_call", "module": "lib.mcp.startup", "attr": "stop_mcp_auto_connect", "timeout": 2.0, "label": "MCP startup worker shutdown"},
        {"kind": "import_call", "module": "lib.mcp.client", "attr": "disconnect_all_bridges", "timeout": null, "label": "MCP bridge shutdown"},
        {"kind": "import_attr_call", "module": "lib.agent_core.admission", "obj": "controller", "attr": "shutdown", "timeout": 0.5, "label": "admission heartbeat stop"},
        {"kind": "import_call_warn_false", "module": "lib.tasks_pkg.event_delivery", "attr": "shutdown_event_delivery", "timeout": 10.0, "label": "task event delivery shutdown", "warn_false": "[Server] task event delivery drain incomplete; pending evidence was not discarded"},
        {"kind": "import_attr_call", "module": "lib.agent_core.push", "obj": "hub", "attr": "stop", "timeout": null, "label": "push bus stop"},
        {"kind": "async_import_call", "module": "lib.http_transport.client", "attr": "close_http_clients", "label": "HTTP client pool stop"},
        {"kind": "get_store_close", "module": "lib.runtime.runtime_state_store", "attr": "get_store", "label": "runtime-state stop"},
        {"kind": "loaded_module", "module": "lib.key_stats", "attr": "shutdown_key_stats", "label": "key-stats flush"},
        {"kind": "loaded_module", "module": "lib.usage_tracker", "attr": "flush", "label": "usage-counter flush"},
        {"kind": "import_call_pair", "module": "lib.tasks_pkg.event_log", "first": "stop_storage_maintenance", "first_timeout": 2.0, "second": "stop_sidecar_batcher", "second_timeout": 3.0, "label": "event-storage shutdown"},
    ])
}

pub fn should_exit_after_lifespan(lifecycle: &Value) -> bool {
    let status = lifecycle.get("status").and_then(Value::as_str);
    let errors = lifecycle.get("shutdown_errors").unwrap_or(&Value::Null);
    status == Some("stopped") && !py_truthy(errors)
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.shutdown.clamp_budget" => {
            let kind = req_str(payload, "kind")?;
            let raw = opt_str(payload, "raw").unwrap_or("");
            clamp_budget(kind, raw)
        }
        "server.shutdown.independent_producers" => Ok(independent_producers()),
        "server.shutdown.post_background_steps" => Ok(post_background_steps()),
        "server.shutdown.should_exit_after_lifespan" => {
            let lifecycle = payload.get("lifecycle").unwrap_or(&Value::Null);
            Ok(Value::Bool(should_exit_after_lifespan(lifecycle)))
        }
        "server.shutdown.format_background_timeout" => {
            let owner = opt_str(payload, "owner")
                .filter(|s| !s.is_empty())
                .unwrap_or("an unnamed owner");
            let budget = opt_f64(payload, "budget_seconds").unwrap_or(10.0);
            let detail = format!(
                "process background services did not stop within {}s; still stopping: {owner}",
                py_format_g(budget)
            );
            Ok(json!({"owner": owner, "detail": detail}))
        }
        "server.shutdown.storage_timeout_seconds" => {
            let hard_deadline = opt_f64(payload, "hard_deadline").unwrap_or(30.0);
            Ok(json!(hard_deadline / 2.0))
        }
        _ => Err(RpcError::value_error(format!("unknown shutdown op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_clamping_matches_bounds() {
        assert_eq!(clamp_budget("hard_deadline", "").unwrap()["value"], 30.0);
        assert_eq!(
            clamp_budget("hard_deadline", "invalid").unwrap()["value"],
            30.0
        );
        assert_eq!(clamp_budget("hard_deadline", "1").unwrap()["value"], 5.0);
        assert_eq!(
            clamp_budget("hard_deadline", "999").unwrap()["value"],
            300.0
        );
        assert_eq!(clamp_budget("keep_alive", "0").unwrap()["value"], 1.0);
        assert_eq!(clamp_budget("keep_alive", "999").unwrap()["value"], 120.0);
    }

    #[test]
    fn lifespan_exit_predicate() {
        assert!(should_exit_after_lifespan(&json!({"status": "stopped"})));
        assert!(!should_exit_after_lifespan(
            &json!({"status": "stopped", "shutdown_errors": [["x", "y"]]})
        ));
        assert!(!should_exit_after_lifespan(&json!({"status": "stopping"})));
        assert!(!should_exit_after_lifespan(&json!({})));
    }
}
