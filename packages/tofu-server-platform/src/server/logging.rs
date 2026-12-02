#![forbid(unsafe_code)]
//! Pure-Rust cold-path engine for `lib/server/server_logging.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{opt_bool, opt_f64, opt_i64, opt_str, parse_py_int, py_str_val, req_str};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;

pub fn log_queue_capacity(raw: &str) -> i64 {
    let val = if raw.is_empty() {
        20000
    } else {
        parse_py_int(raw).unwrap_or(20000)
    };
    val.clamp(1000, 500000)
}

fn valid_mailbox_token(s: &str) -> bool {
    let len = s.len();
    (1..=256).contains(&len)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

pub fn format_mailbox_correlation_prefix(
    fields: &Value,
    process: &Value,
    existing_prefix: &str,
) -> String {
    let mut tokens: Vec<String> = Vec::with_capacity(3);
    for key in ["user_id", "conversation_id", "swarm_run_id"] {
        let raw = fields
            .get(key)
            .map(py_str_val)
            .unwrap_or_else(|| "-".to_string());
        if valid_mailbox_token(&raw) {
            tokens.push(raw);
        } else {
            tokens.push("-".to_string());
        }
    }
    let attempt = match fields.get("attempt_id").and_then(Value::as_str) {
        Some(s) if valid_mailbox_token(s) => s.to_string(),
        _ => "-".to_string(),
    };
    let pid = match process.as_i64() {
        Some(p) if p > 0 => p.to_string(),
        _ => "-".to_string(),
    };
    format!(
        "[mailbox-correlation owner={} conversation={} run={} attempt={attempt} pid={pid}] {existing_prefix}",
        tokens[0], tokens[1], tokens[2]
    )
}

pub fn select_rotation_filename(
    candidate: &str,
    existing_names: &[String],
    fallback_ns: i64,
) -> String {
    let base = Path::new(candidate)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(candidate);
    let existing: HashSet<&str> = existing_names.iter().map(String::as_str).collect();
    if !existing.contains(base) {
        return candidate.to_string();
    }
    for seq in 1..=99999u32 {
        let probe_name = format!("{base}.{seq:05}");
        if !existing.contains(probe_name.as_str()) {
            return format!("{candidate}.{seq:05}");
        }
    }
    format!("{candidate}.{fallback_ns}")
}

pub fn filter_expired_before_today(entries: &[Value], today: f64) -> Vec<String> {
    let mut expired = Vec::new();
    for item in entries {
        let path = match item.get("path").and_then(Value::as_str) {
            Some(p) => p,
            None => continue,
        };
        let mtime = match item.get("mtime").and_then(Value::as_f64) {
            Some(m) => m,
            None => continue,
        };
        if mtime < today {
            expired.push(path.to_string());
        }
    }
    expired
}

pub fn plan_family_budget_prune(
    initial_total: i64,
    total_budget_bytes: i64,
    today_ns: i64,
    rotated: &[Value],
) -> Vec<Value> {
    if total_budget_bytes <= 0 {
        return Vec::new();
    }
    let mut items: Vec<(i64, String, String, i64)> = Vec::new();
    let mut total = initial_total.max(0);
    for entry in rotated {
        let Some(mtime_ns) = entry.get("mtime_ns").and_then(Value::as_i64) else {
            continue;
        };
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let Some(size) = entry.get("size").and_then(Value::as_i64) else {
            continue;
        };
        total = total.saturating_add(size.max(0));
        items.push((mtime_ns, name.to_string(), path.to_string(), size));
    }
    items.sort();

    let mut deletions = Vec::new();
    for (mtime_ns, _name, path, size) in items {
        if total <= total_budget_bytes || mtime_ns >= today_ns {
            break;
        }
        deletions.push(json!({
            "path": path,
            "size": size,
            "modified": (mtime_ns as f64) / 1e9,
            "budget_bytes": total_budget_bytes,
            "family_bytes": total,
        }));
        total = total.saturating_sub(size);
    }
    deletions
}

pub fn format_queue_shed_notice(
    dropped: i64,
    dropped_occurrences: i64,
    capacity: i64,
    dropped_total: i64,
    dropped_occurrences_total: i64,
) -> Value {
    let msg = format!(
        "Async log queue recovered; shed {dropped} physical record(s) / {dropped_occurrences} occurrence(s) while full (capacity={capacity}, total_records={dropped_total}, total_occurrences={dropped_occurrences_total})."
    );
    json!({
        "msg": msg,
        "occurrence_delta": dropped_occurrences.max(1),
        "window_count": dropped_occurrences_total.max(1),
        "event_name": "logging.queue_shed",
        "event_fields": {
            "dropped_records": dropped,
            "dropped_occurrences": dropped_occurrences,
            "capacity": capacity,
            "total_dropped_records": dropped_total,
            "total_dropped_occurrences": dropped_occurrences_total,
        }
    })
}

pub fn plan_runtime_handlers(
    log_dir: &str,
    under_pytest: bool,
    log_agg_enabled: bool,
    is_server_worker: bool,
    incident_filename: &str,
) -> Value {
    let join = |name: &str| Path::new(log_dir).join(name).to_string_lossy().into_owned();
    let specs = json!([
        {"kind": "size_time", "stream": "app", "path": join("app.log"), "level": "INFO", "filters": ["biz", "budget"]},
        {"kind": "size_time", "stream": "access", "path": join("access.log"), "level": "INFO", "filters": ["access"]},
        {"kind": "private_rotating", "stream": "error", "path": join("error.log"), "level": "WARNING", "filters": ["biz_and_server"]},
        {"kind": "private_rotating", "stream": "vendor", "path": join("vendor.log"), "level": "WARNING", "filters": ["vendor"]},
        {"kind": "size_time", "stream": "frontend", "path": join("frontend.log"), "level": "INFO", "filters": ["frontend"]},
        {"kind": "console", "level": if is_server_worker { "CRITICAL_PLUS_1" } else { "WARNING" }, "filters": ["biz_and_server"]},
    ]);
    json!({
        "handlers": specs,
        "incident_path": join(incident_filename),
        "include_agg": log_agg_enabled && !under_pytest,
        "include_incident": !under_pytest,
        "use_queue": !under_pytest,
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.logging.log_queue_capacity" => {
            let raw = opt_str(payload, "raw").unwrap_or("");
            Ok(json!(log_queue_capacity(raw)))
        }
        "server.logging.format_mailbox_correlation_prefix" => {
            let fields = payload.get("fields").unwrap_or(&Value::Null);
            let process = payload.get("process").unwrap_or(&Value::Null);
            let existing = opt_str(payload, "existing_prefix").unwrap_or("");
            Ok(Value::String(format_mailbox_correlation_prefix(
                fields, process, existing,
            )))
        }
        "server.logging.select_rotation_filename" => {
            let candidate = req_str(payload, "candidate")?;
            let existing: Vec<String> = payload
                .get("existing_names")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let fallback_ns = opt_i64(payload, "fallback_ns").unwrap_or(0);
            Ok(Value::String(select_rotation_filename(
                candidate,
                &existing,
                fallback_ns,
            )))
        }
        "server.logging.filter_expired_before_today" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            let today = opt_f64(payload, "today").unwrap_or(0.0);
            Ok(json!(filter_expired_before_today(entries, today)))
        }
        "server.logging.plan_family_budget_prune" => {
            let initial_total = opt_i64(payload, "initial_total").unwrap_or(0);
            let total_budget_bytes = opt_i64(payload, "total_budget_bytes").unwrap_or(0);
            let today_ns = opt_i64(payload, "today_ns").unwrap_or(0);
            let rotated = payload
                .get("rotated")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            Ok(Value::Array(plan_family_budget_prune(
                initial_total,
                total_budget_bytes,
                today_ns,
                rotated,
            )))
        }
        "server.logging.format_queue_shed_notice" => Ok(format_queue_shed_notice(
            opt_i64(payload, "dropped").unwrap_or(0),
            opt_i64(payload, "dropped_occurrences").unwrap_or(0),
            opt_i64(payload, "capacity").unwrap_or(0),
            opt_i64(payload, "dropped_total").unwrap_or(0),
            opt_i64(payload, "dropped_occurrences_total").unwrap_or(0),
        )),
        "server.logging.plan_runtime_handlers" => {
            let log_dir = req_str(payload, "log_dir")?;
            let under_pytest = opt_bool(payload, "under_pytest", false);
            let log_agg_enabled = opt_bool(payload, "log_agg_enabled", false);
            let is_server_worker = opt_bool(payload, "is_server_worker", false);
            let incident_filename = opt_str(payload, "incident_filename").unwrap_or("incident.log");
            Ok(plan_runtime_handlers(
                log_dir,
                under_pytest,
                log_agg_enabled,
                is_server_worker,
                incident_filename,
            ))
        }
        _ => Err(RpcError::value_error(format!("unknown logging op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_capacity_clamps() {
        assert_eq!(log_queue_capacity(""), 20000);
        assert_eq!(log_queue_capacity("bad"), 20000);
        assert_eq!(log_queue_capacity("50"), 1000);
        assert_eq!(log_queue_capacity("9999999"), 500000);
    }

    #[test]
    fn rotation_filename_picks_next_sequence() {
        let existing = vec![
            "app.log.2026-01-01".to_string(),
            "app.log.2026-01-01.00001".to_string(),
        ];
        assert_eq!(
            select_rotation_filename("/logs/app.log.2026-01-01", &existing, 99),
            "/logs/app.log.2026-01-01.00002"
        );
    }

    #[test]
    fn family_budget_never_deletes_today() {
        let rotated = vec![
            json!({"mtime_ns": 1, "name": "app.log.1", "path": "/l/app.log.1", "size": 80}),
            json!({"mtime_ns": 200, "name": "app.log.2", "path": "/l/app.log.2", "size": 80}),
        ];
        let plan = plan_family_budget_prune(10, 50, 100, &rotated);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0]["path"], "/l/app.log.1");
        assert_eq!(plan[0]["family_bytes"], 170);
    }
}
