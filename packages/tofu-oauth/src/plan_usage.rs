//! Plan quota usage parsing and summarization (Command Code, OpenCode Go, unreadable plans).

use chrono::DateTime;
use serde_json::{json, Map, Value};

use crate::error::OAuthError;

type PlanUsageResult = Result<Value, OAuthError>;

fn finite_number(val: Option<&Value>) -> Option<f64> {
    let v = val?;
    if v.is_boolean() {
        return None;
    }
    let f = v.as_f64()?;
    if f.is_finite() {
        Some(f)
    } else {
        None
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn epoch_seconds_num(val: Option<&Value>) -> Option<i64> {
    let mut stamp = finite_number(val)?;
    if stamp <= 0.0 {
        return None;
    }
    if stamp > 100_000_000_000.0 {
        stamp /= 1000.0;
    }
    let res = stamp as i64;
    if res > 0 {
        Some(res)
    } else {
        None
    }
}

fn epoch_iso(val: Option<&Value>) -> Option<i64> {
    let raw = match val {
        Some(Value::String(s)) => s.trim().to_owned(),
        _ => return None,
    };
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.replace('Z', "+00:00");
    let parsed = DateTime::parse_from_rfc3339(&normalized).ok()?;
    let stamp = parsed.timestamp();
    if stamp > 0 {
        Some(stamp)
    } else {
        None
    }
}

pub fn op_parse_command_code_usage(payload: &Value) -> PlanUsageResult {
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .map(|f| f as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let body = payload.get("payload").unwrap_or(&Value::Null);
    let Some(credits) = body
        .as_object()
        .and_then(|o| o.get("credits"))
        .and_then(Value::as_object)
    else {
        return Ok(Value::Null);
    };
    let Some(limits) = credits.get("windowLimits").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    let mut windows: Vec<Value> = Vec::new();
    for (source_name, name) in [("fiveHour", "rolling"), ("weekly", "weekly")] {
        let Some(meter) = limits.get(source_name).and_then(Value::as_object) else {
            continue;
        };
        let (Some(raw_used), Some(cap)) = (
            finite_number(meter.get("used")),
            finite_number(meter.get("cap")),
        ) else {
            continue;
        };
        if cap <= 0.0 {
            continue;
        }
        let used = raw_used.clamp(0.0, cap);
        let used_percent = round3(used / cap * 100.0);
        let mut win = Map::new();
        win.insert("name".to_owned(), Value::String(name.to_owned()));
        win.insert("used_percent".to_owned(), json!(used_percent));
        win.insert(
            "remaining_percent".to_owned(),
            json!(round3(100.0 - used_percent)),
        );
        if let Some(resets_at) = epoch_seconds_num(meter.get("resetAt")) {
            win.insert("resets_at".to_owned(), json!(resets_at));
        }
        windows.push(Value::Object(win));
    }
    if windows.is_empty() {
        return Ok(Value::Null);
    }
    Ok(json!({
        "source": "provider_api",
        "captured_at": now,
        "windows": windows,
    }))
}

pub fn op_command_code_org_id(payload: &Value) -> PlanUsageResult {
    let body = payload.get("payload").unwrap_or(&Value::Null);
    let val = body
        .as_object()
        .and_then(|o| o.get("org"))
        .and_then(Value::as_object)
        .and_then(|o| o.get("id"));
    let out = match val {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
        Some(Value::Number(n)) => n.as_i64().map(|i| i.to_string()).unwrap_or_default(),
        _ => String::new(),
    };
    Ok(Value::String(out))
}

pub fn op_command_code_status_reason(payload: &Value) -> PlanUsageResult {
    let status = payload.get("status").and_then(Value::as_i64).unwrap_or(0);
    let reason = match status {
        401 => "unauthorized".to_owned(),
        403 => "entitlement".to_owned(),
        other => format!("http_{other}"),
    };
    Ok(Value::String(reason))
}

pub fn op_parse_opencode_go_usage(payload: &Value) -> PlanUsageResult {
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .map(|f| f as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let body = payload.get("payload").unwrap_or(&Value::Null);
    let Some(usage) = body
        .as_object()
        .and_then(|o| o.get("usage"))
        .and_then(Value::as_object)
    else {
        return Ok(Value::Null);
    };
    let mut windows: Vec<Value> = Vec::new();
    for name in ["rolling", "weekly", "monthly"] {
        let Some(meter) = usage.get(name).and_then(Value::as_object) else {
            continue;
        };
        let Some(raw_used) = finite_number(meter.get("percent")) else {
            continue;
        };
        let used = round3(raw_used.clamp(0.0, 100.0));
        let mut win = Map::new();
        win.insert("name".to_owned(), Value::String(name.to_owned()));
        win.insert("used_percent".to_owned(), json!(used));
        win.insert("remaining_percent".to_owned(), json!(round3(100.0 - used)));
        if let Some(resets_at) = epoch_iso(meter.get("resetsAt")) {
            win.insert("resets_at".to_owned(), json!(resets_at));
        }
        if let Some(st) = meter.get("status").and_then(Value::as_str) {
            let trimmed = st.trim();
            if !trimmed.is_empty() {
                let capped: String = trimmed.chars().take(32).collect();
                win.insert("status".to_owned(), Value::String(capped));
            }
        }
        windows.push(Value::Object(win));
    }
    if windows.is_empty() {
        return Ok(Value::Null);
    }
    Ok(json!({
        "source": "provider_api",
        "captured_at": now,
        "windows": windows,
    }))
}

pub fn op_summarize_plan_usage(payload: &Value) -> PlanUsageResult {
    let accounts = payload
        .get("accounts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let default_account_id = payload
        .get("default_account_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = payload
        .get("now")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());

    if accounts.is_empty() {
        return Ok(json!({
            "source": "provider_api",
            "status": "unavailable",
            "reason": "credential_unavailable",
        }));
    }
    if accounts.len() == 1 {
        let only = accounts.values().next().unwrap();
        if only.get("status").and_then(Value::as_str) != Some("ok") {
            return Ok(only.clone());
        }
    }
    let mut summary = Map::new();
    summary.insert(
        "source".to_owned(),
        Value::String("provider_api".to_owned()),
    );
    summary.insert("status".to_owned(), Value::String("ok".to_owned()));
    summary.insert("captured_at".to_owned(), json!(now));
    summary.insert("accounts".to_owned(), Value::Object(accounts.clone()));
    if !default_account_id.is_empty() {
        summary.insert(
            "default_account_id".to_owned(),
            Value::String(default_account_id.to_owned()),
        );
    }
    if accounts.len() == 1 {
        if let Some(only) = accounts.values().next().and_then(Value::as_object) {
            for (k, v) in only {
                if k != "status" {
                    summary.insert(k.clone(), v.clone());
                }
            }
        }
    }
    Ok(Value::Object(summary))
}

pub fn op_unreadable_plan_summary(payload: &Value) -> PlanUsageResult {
    let provider_id = payload
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let default_account_id = payload
        .get("default_account_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let account_ids_val = payload.get("account_ids");
    if account_ids_val.is_none() || account_ids_val == Some(&Value::Null) {
        return Ok(json!({
            "source": "provider_api",
            "status": "unavailable",
            "reason": "credential_unavailable",
        }));
    }
    let mut ids: Vec<String> = account_ids_val
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        return Ok(json!({
            "source": "provider_api",
            "status": "unavailable",
            "reason": "not_connected",
        }));
    }
    ids.sort();
    let reason = payload
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(match provider_id {
            "bailian_token_plan" | "bailian_coding_plan" | "opendesign" => {
                "account_credential_required"
            }
            _ => "usage_not_integrated",
        });
    let mut accounts = Map::new();
    for id in ids {
        accounts.insert(
            id,
            json!({
                "source": "provider_api",
                "status": "unavailable",
                "reason": reason,
            }),
        );
    }
    let mut summary = Map::new();
    summary.insert(
        "source".to_owned(),
        Value::String("provider_api".to_owned()),
    );
    summary.insert("status".to_owned(), Value::String("unavailable".to_owned()));
    summary.insert("reason".to_owned(), Value::String(reason.to_owned()));
    summary.insert("accounts".to_owned(), Value::Object(accounts));
    if !default_account_id.is_empty() {
        summary.insert(
            "default_account_id".to_owned(),
            Value::String(default_account_id.to_owned()),
        );
    }
    Ok(Value::Object(summary))
}
