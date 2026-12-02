//! Calendar overview report-day directory scanning and monthly cost-day projection.

use crate::daily_report::storage::{normalize_report, validate_report_date};
use crate::daily_report::todos::is_truthy;
use crate::error::StudioResult;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

/// Scan `reports_dir` for canonical `YYYY-MM-DD.json` reports matching `(year, month)`,
/// normalize statuses, and compute `{total, done, incomplete}` counts.
pub fn scan_report_days(
    reports_dir: &str,
    year: i32,
    month: u32,
) -> (Map<String, Value>, Option<String>) {
    let prefix = format!("{year:04}-{month:02}-");
    let mut days = Map::new();

    let entries = match fs::read_dir(reports_dir) {
        Ok(it) => it,
        Err(e) => return (days, Some(e.to_string())),
    };

    for entry_res in entries {
        let Ok(entry) = entry_res else {
            continue;
        };
        let fname = entry.file_name();
        let Some(fname_str) = fname.to_str() else {
            continue;
        };
        if !(fname_str.starts_with(&prefix) && fname_str.ends_with(".json")) {
            continue;
        }
        let stem = &fname_str[..fname_str.len() - 5];
        let day_part = &stem[prefix.len()..];
        let Ok(day_num) = day_part.parse::<i32>() else {
            continue;
        };
        if validate_report_date(stem).is_err() {
            continue;
        }
        let path = Path::new(reports_dir).join(fname_str);
        let Ok(raw_bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(mut report) = serde_json::from_slice::<Value>(&raw_bytes) else {
            continue;
        };
        if !normalize_report(&mut report) {
            continue;
        }
        let Some(obj) = report.as_object() else {
            continue;
        };
        if !(obj.contains_key("streams") || obj.contains_key("tasks")) {
            continue;
        }
        let streams = obj.get("streams").and_then(Value::as_array);
        let tasks = obj.get("tasks").and_then(Value::as_array);
        let (total, done) = if let Some(s) = streams.filter(|a| !a.is_empty()) {
            let d = s
                .iter()
                .filter(|item| {
                    item.as_object()
                        .and_then(|m| m.get("status"))
                        .and_then(Value::as_str)
                        == Some("done")
                })
                .count();
            (s.len(), d)
        } else if let Some(t) = tasks.filter(|a| !a.is_empty()) {
            let d = t
                .iter()
                .filter(|item| {
                    item.as_object()
                        .and_then(|m| m.get("status"))
                        .and_then(Value::as_str)
                        == Some("done")
                })
                .count();
            (t.len(), d)
        } else {
            continue;
        };
        let date_key = format!("{prefix}{day_num:02}");
        days.insert(
            date_key,
            json!({
                "total": total,
                "done": done,
                "incomplete": total - done,
            }),
        );
    }

    (days, None)
}

/// Project raw monthly costs into calendar `cost_days` + optional `today_token_costs`,
/// preserving non-zero days, partial days, and free today usage with conversations.
pub fn project_cost_days(raw_costs: &Map<String, Value>) -> Value {
    let mut cost_days: Vec<Value> = Vec::new();
    let mut today_token_costs = Value::Null;

    for (day_key, day_val) in raw_costs {
        let Some(day_obj) = day_val.as_object() else {
            continue;
        };
        if today_token_costs.is_null() {
            if let Some(tc) = day_obj.get("token_costs") {
                today_token_costs = tc.clone();
            }
        }
        let cost_num = day_obj.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
        let partial = is_truthy(day_obj.get("partial"));
        let has_free_today =
            day_obj.contains_key("token_costs") && is_truthy(day_obj.get("conversations"));
        if cost_num > 0.0 || partial || has_free_today {
            let Ok(day_num) = day_key.parse::<i64>() else {
                continue;
            };
            let mut projected = Map::new();
            projected.insert(
                "cost".into(),
                day_obj.get("cost").cloned().unwrap_or_else(|| json!(0.0)),
            );
            projected.insert(
                "conversations".into(),
                day_obj
                    .get("conversations")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            );
            if partial {
                projected.insert("partial".into(), Value::Bool(true));
            }
            cost_days.push(json!([day_num, Value::Object(projected)]));
        }
    }

    json!({
        "cost_days": cost_days,
        "today_token_costs": today_token_costs,
    })
}

// ── RPC Handlers ──────────────────────────────────────────────────────────

pub fn op_scan_report_days(payload: &Value) -> StudioResult<Value> {
    let reports_dir = payload
        .get("reports_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let year = payload.get("year").and_then(Value::as_i64).unwrap_or(0) as i32;
    let month = payload.get("month").and_then(Value::as_u64).unwrap_or(0) as u32;
    let (days, warning) = scan_report_days(reports_dir, year, month);
    Ok(json!({
        "days": Value::Object(days),
        "warning": warning,
    }))
}

pub fn op_project_cost_days(payload: &Value) -> StudioResult<Value> {
    let empty = Map::new();
    let raw_costs = payload
        .get("raw_costs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    Ok(project_cost_days(raw_costs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_project_cost_days_preserves_free_today_and_partial() {
        let mut raw = Map::new();
        raw.insert("2".into(), json!({"cost": 0, "conversations": {}}));
        raw.insert(
            "3".into(),
            json!({
                "cost": 0,
                "conversations": {"free": {"name": "Free", "cost": 0, "tokens": 17}},
                "token_costs": {"date": "2026-11-03", "total_cny": 0}
            }),
        );
        raw.insert(
            "4".into(),
            json!({
                "cost": 0,
                "partial": true,
                "conversations": {"u": {"name": "Unknown", "cost": 0, "tokens": 139}}
            }),
        );
        let out = project_cost_days(&raw);
        let entries = out["cost_days"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0][0], 3);
        assert_eq!(entries[1][0], 4);
        assert_eq!(entries[1][1]["partial"], true);
        assert_eq!(out["today_token_costs"]["date"], "2026-11-03");
    }
}
