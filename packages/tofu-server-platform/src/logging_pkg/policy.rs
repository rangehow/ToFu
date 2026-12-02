#![forbid(unsafe_code)]
//! Declarative storage policy engine for Tofu log streams
//! (`lib/logging_pkg/log_policy.py`).

use crate::error::{RpcError, RpcResult};
use crate::logging_pkg::common::{bounded_int_str, GIB, LOG_FILE_MODE, MIB};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy)]
pub struct StreamPolicySpec {
    pub name: &'static str,
    pub filename: &'static str,
    pub max_bytes: u64,
    pub backup_count: u64,
    pub family_budget_bytes: u64,
    pub retention_days: u64,
    pub priority: i64,
}

pub const POLICIES: &[StreamPolicySpec] = &[
    StreamPolicySpec {
        name: "app",
        filename: "app.log",
        max_bytes: 32 * MIB,
        backup_count: 14,
        family_budget_bytes: 256 * MIB,
        retention_days: 14,
        priority: 90,
    },
    StreamPolicySpec {
        name: "access",
        filename: "access.log",
        max_bytes: 16 * MIB,
        backup_count: 7,
        family_budget_bytes: 96 * MIB,
        retention_days: 7,
        priority: 35,
    },
    StreamPolicySpec {
        name: "error",
        filename: "error.log",
        max_bytes: 8 * MIB,
        backup_count: 8,
        family_budget_bytes: 72 * MIB,
        retention_days: 30,
        priority: 100,
    },
    StreamPolicySpec {
        name: "vendor",
        filename: "vendor.log",
        max_bytes: 8 * MIB,
        backup_count: 3,
        family_budget_bytes: 32 * MIB,
        retention_days: 14,
        priority: 25,
    },
    StreamPolicySpec {
        name: "frontend",
        filename: "frontend.log",
        max_bytes: 16 * MIB,
        backup_count: 4,
        family_budget_bytes: 64 * MIB,
        retention_days: 7,
        priority: 55,
    },
    StreamPolicySpec {
        name: "desktop_client_diag",
        filename: "desktop_client_diag.log",
        max_bytes: 8 * MIB,
        backup_count: 3,
        family_budget_bytes: 32 * MIB,
        retention_days: 30,
        priority: 80,
    },
    StreamPolicySpec {
        name: "incident",
        filename: "incident.jsonl",
        max_bytes: 8 * MIB,
        backup_count: 4,
        family_budget_bytes: 40 * MIB,
        retention_days: 30,
        priority: 100,
    },
    StreamPolicySpec {
        name: "audit",
        filename: "audit.log",
        max_bytes: 16 * MIB,
        backup_count: 6,
        family_budget_bytes: 112 * MIB,
        retention_days: 30,
        priority: 100,
    },
    StreamPolicySpec {
        name: "server_console",
        filename: "server-console.log",
        max_bytes: 32 * MIB,
        backup_count: 3,
        family_budget_bytes: 128 * MIB,
        retention_days: 14,
        priority: 70,
    },
    StreamPolicySpec {
        name: "server_manager",
        filename: "server-manager.log",
        max_bytes: 8 * MIB,
        backup_count: 3,
        family_budget_bytes: 32 * MIB,
        retention_days: 30,
        priority: 85,
    },
    StreamPolicySpec {
        name: "supervisor_tofu",
        filename: "supervisor_tofu.log",
        max_bytes: 16 * MIB,
        backup_count: 3,
        family_budget_bytes: 64 * MIB,
        retention_days: 14,
        priority: 70,
    },
    StreamPolicySpec {
        name: "supervisor_watchdog",
        filename: "supervisor-watchdog.log",
        max_bytes: 4 * MIB,
        backup_count: 2,
        family_budget_bytes: 12 * MIB,
        retention_days: 30,
        priority: 85,
    },
    StreamPolicySpec {
        name: "watchdog",
        filename: "watchdog.log",
        max_bytes: 4 * MIB,
        backup_count: 2,
        family_budget_bytes: 12 * MIB,
        retention_days: 30,
        priority: 95,
    },
    StreamPolicySpec {
        name: "storage_postgres",
        filename: "storage-postgresql.log",
        max_bytes: 8 * MIB,
        backup_count: 3,
        family_budget_bytes: 32 * MIB,
        retention_days: 14,
        priority: 80,
    },
    StreamPolicySpec {
        name: "raw_sse_anomaly",
        filename: "raw_sse_anomaly.log",
        max_bytes: 16 * MIB,
        backup_count: 2,
        family_budget_bytes: 48 * MIB,
        retention_days: 14,
        priority: 75,
    },
    StreamPolicySpec {
        name: "raw_sse",
        filename: "raw_sse.log",
        max_bytes: 16 * MIB,
        backup_count: 1,
        family_budget_bytes: 32 * MIB,
        retention_days: 3,
        priority: 20,
    },
    StreamPolicySpec {
        name: "cgroup_pressure",
        filename: "cgroup_pressure.log",
        max_bytes: 4 * MIB,
        backup_count: 1,
        family_budget_bytes: 8 * MIB,
        retention_days: 14,
        priority: 90,
    },
    StreamPolicySpec {
        name: "faulthandler_legacy",
        filename: "faulthandler.log",
        max_bytes: 8 * MIB,
        backup_count: 2,
        family_budget_bytes: 24 * MIB,
        retention_days: 30,
        priority: 100,
    },
    StreamPolicySpec {
        name: "faulthandler_process",
        filename: "tofu_faulthandler_*.log",
        max_bytes: 16 * MIB,
        backup_count: 8,
        family_budget_bytes: 64 * MIB,
        retention_days: 30,
        priority: 100,
    },
    StreamPolicySpec {
        name: "desktop_console",
        filename: "desktop.log",
        max_bytes: 8 * MIB,
        backup_count: 3,
        family_budget_bytes: 32 * MIB,
        retention_days: 14,
        priority: 75,
    },
    StreamPolicySpec {
        name: "desktop_agent_console",
        filename: "desktop-agent.log",
        max_bytes: 8 * MIB,
        backup_count: 3,
        family_budget_bytes: 32 * MIB,
        retention_days: 14,
        priority: 75,
    },
    StreamPolicySpec {
        name: "desktop_adapter_console",
        filename: "adapter.log",
        max_bytes: 8 * MIB,
        backup_count: 3,
        family_budget_bytes: 32 * MIB,
        retention_days: 14,
        priority: 65,
    },
    StreamPolicySpec {
        name: "supervisor_server_console",
        filename: "supervisor-server.log",
        max_bytes: 16 * MIB,
        backup_count: 3,
        family_budget_bytes: 64 * MIB,
        retention_days: 14,
        priority: 70,
    },
];

pub fn find_policy(name: &str) -> Option<&'static StreamPolicySpec> {
    POLICIES.iter().find(|p| p.name == name)
}

pub fn find_policy_by_filename(filename: &str) -> Option<&'static StreamPolicySpec> {
    POLICIES.iter().find(|p| p.filename == filename)
}

fn legacy_env_name(stream_name: &str, field: &str) -> Option<&'static str> {
    match (stream_name, field) {
        ("audit", "max_bytes") => Some("TOFU_AUDIT_LOG_MAX_BYTES"),
        ("audit", "backup_count") => Some("TOFU_AUDIT_LOG_BACKUPS"),
        ("raw_sse_anomaly", "max_bytes") => Some("TOFU_RAW_SSE_ANOMALY_MAX_BYTES"),
        ("raw_sse_anomaly", "backup_count") => Some("TOFU_RAW_SSE_ANOMALY_BACKUPS"),
        ("faulthandler_process", "max_bytes") => Some("TOFU_FAULT_DUMP_MAX_BYTES"),
        ("faulthandler_process", "backup_count") => Some("TOFU_FAULT_DUMP_FILES"),
        ("faulthandler_process", "family_budget_bytes") => Some("TOFU_FAULT_DUMP_TOTAL_BYTES"),
        _ => None,
    }
}

fn env_key_for(stream_name: &str, field: &str) -> String {
    if let Some(legacy) = legacy_env_name(stream_name, field) {
        return legacy.to_string();
    }
    let upper = stream_name.to_ascii_uppercase();
    match field {
        "max_bytes" => format!("TOFU_{upper}_LOG_MAX_BYTES"),
        "backup_count" => format!("TOFU_{upper}_LOG_BACKUPS"),
        _ => format!("TOFU_{upper}_LOG_FAMILY_BYTES"),
    }
}

fn env_lookup<'a>(env: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    env.get(key).and_then(Value::as_str)
}

pub fn resolve_stream_max_bytes(name: &str, env: &Map<String, Value>) -> RpcResult<u64> {
    let policy = find_policy(name).ok_or_else(|| RpcError::key_error(name.to_string()))?;
    let key = env_key_for(name, "max_bytes");
    Ok(bounded_int_str(
        env_lookup(env, &key),
        policy.max_bytes as i128,
        MIB as i128,
        GIB as i128,
    ) as u64)
}

pub fn resolve_stream_backup_count(name: &str, env: &Map<String, Value>) -> RpcResult<u64> {
    let policy = find_policy(name).ok_or_else(|| RpcError::key_error(name.to_string()))?;
    let key = env_key_for(name, "backup_count");
    Ok(bounded_int_str(env_lookup(env, &key), policy.backup_count as i128, 1, 64) as u64)
}

pub fn resolve_stream_family_budget_bytes(name: &str, env: &Map<String, Value>) -> RpcResult<u64> {
    let policy = find_policy(name).ok_or_else(|| RpcError::key_error(name.to_string()))?;
    let key = env_key_for(name, "family_budget_bytes");
    let minimum = resolve_stream_max_bytes(name, env)?;
    let default = minimum.max(policy.family_budget_bytes);
    Ok(bounded_int_str(
        env_lookup(env, &key),
        default as i128,
        minimum as i128,
        (4 * GIB) as i128,
    ) as u64)
}

pub fn resolve_total_log_budget_bytes(
    default_mb: i128,
    raw_bytes: Option<&str>,
    raw_mb: Option<&str>,
) -> u64 {
    if let Some(raw) = raw_bytes {
        if !raw.is_empty() {
            return bounded_int_str(
                Some(raw),
                default_mb * MIB as i128,
                (64 * MIB) as i128,
                (16 * GIB) as i128,
            ) as u64;
        }
    }
    (bounded_int_str(raw_mb, default_mb, 64, 16 * 1024) * MIB as i128) as u64
}

pub fn resolve_maintenance_interval_seconds(raw: Option<&str>) -> f64 {
    let value = match raw {
        Some(text) if !text.is_empty() => text.trim().parse::<f64>().unwrap_or(900.0),
        _ => 900.0,
    };
    let clean = if value.is_nan() { 900.0 } else { value };
    clean.clamp(60.0, 86_400.0)
}

pub fn resolve_policy_manifest(env: &Map<String, Value>) -> RpcResult<Vec<Value>> {
    let mode = format!("{LOG_FILE_MODE:04o}");
    let mut rows = Vec::with_capacity(POLICIES.len());
    for policy in POLICIES {
        rows.push(json!({
            "name": policy.name,
            "filename": policy.filename,
            "file_mode": mode,
            "max_bytes": resolve_stream_max_bytes(policy.name, env)?,
            "backup_count": resolve_stream_backup_count(policy.name, env)?,
            "family_budget_bytes": resolve_stream_family_budget_bytes(policy.name, env)?,
            "retention_days": policy.retention_days,
            "priority": policy.priority,
        }));
    }
    Ok(rows)
}

fn empty_map() -> Map<String, Value> {
    Map::new()
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    let empty = empty_map();
    let env = payload
        .get("env")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    match op {
        "logging_pkg.policy_stream_max_bytes" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key_error("missing stream name"))?;
            Ok(json!(resolve_stream_max_bytes(name, env)?))
        }
        "logging_pkg.policy_stream_backup_count" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key_error("missing stream name"))?;
            Ok(json!(resolve_stream_backup_count(name, env)?))
        }
        "logging_pkg.policy_stream_family_budget_bytes" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key_error("missing stream name"))?;
            Ok(json!(resolve_stream_family_budget_bytes(name, env)?))
        }
        "logging_pkg.policy_total_budget_bytes" => {
            let default_mb = payload
                .get("default_mb")
                .and_then(Value::as_i64)
                .unwrap_or(1024) as i128;
            let raw_bytes = payload.get("raw_bytes").and_then(Value::as_str);
            let raw_mb = payload.get("raw_mb").and_then(Value::as_str);
            Ok(json!(resolve_total_log_budget_bytes(
                default_mb, raw_bytes, raw_mb
            )))
        }
        "logging_pkg.policy_maintenance_interval" => {
            let raw = payload.get("raw").and_then(Value::as_str);
            Ok(json!(resolve_maintenance_interval_seconds(raw)))
        }
        "logging_pkg.policy_manifest" => Ok(Value::Array(resolve_policy_manifest(env)?)),
        _ => Err(RpcError::value_error(format!("unknown policy op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_defaults_and_legacy_overrides() {
        let mut env = Map::new();
        assert_eq!(resolve_stream_max_bytes("app", &env).unwrap(), 32 * MIB);
        assert_eq!(resolve_stream_backup_count("audit", &env).unwrap(), 6);
        env.insert("TOFU_AUDIT_LOG_BACKUPS".to_string(), json!("12"));
        assert_eq!(resolve_stream_backup_count("audit", &env).unwrap(), 12);
        env.insert(
            "TOFU_WATCHDOG_LOG_MAX_BYTES".to_string(),
            json!("9999999999999"),
        );
        assert_eq!(resolve_stream_max_bytes("watchdog", &env).unwrap(), GIB);
        assert_eq!(
            resolve_stream_family_budget_bytes("watchdog", &env).unwrap(),
            GIB
        );
        assert_eq!(resolve_policy_manifest(&env).unwrap().len(), 23);
    }

    #[test]
    fn unknown_stream_returns_key_error() {
        let err = resolve_stream_max_bytes("nope", &Map::new()).unwrap_err();
        assert_eq!(err.error_type, "KeyError");
    }
}
