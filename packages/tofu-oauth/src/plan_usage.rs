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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_code_usage_parses_windows_clamps_bounds_and_converts_ms_timestamps() {
        let res = op_parse_command_code_usage(&json!({
            "now": 1_700_000_000.0,
            "payload": {
                "credits": {
                    "windowLimits": {
                        "fiveHour": {
                            "used": 125.0,
                            "cap": 100.0,
                            "resetAt": 1_700_010_000_000_i64
                        },
                        "weekly": {
                            "used": -5.0,
                            "cap": 500.0,
                            "resetAt": 1_700_500_000_i64
                        }
                    }
                }
            }
        }))
        .unwrap();

        assert_eq!(res["source"], "provider_api");
        assert_eq!(res["captured_at"], 1_700_000_000);
        let windows = res["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 2);
        // Clamped used > cap to 100%, converted ms resetAt -> seconds.
        assert_eq!(windows[0]["name"], "rolling");
        assert_eq!(windows[0]["used_percent"], 100.0);
        assert_eq!(windows[0]["remaining_percent"], 0.0);
        assert_eq!(windows[0]["resets_at"], 1_700_010_000);
        // Clamped negative used to 0%, preserved seconds resetAt.
        assert_eq!(windows[1]["name"], "weekly");
        assert_eq!(windows[1]["used_percent"], 0.0);
        assert_eq!(windows[1]["remaining_percent"], 100.0);
        assert_eq!(windows[1]["resets_at"], 1_700_500_000);

        // Zero cap, boolean meters, or missing windowLimits return Null.
        assert_eq!(
            op_parse_command_code_usage(&json!({
                "now": 100.0,
                "payload": {
                    "credits": {
                        "windowLimits": {
                            "fiveHour": {"used": 10, "cap": 0},
                            "weekly": {"used": true, "cap": 100}
                        }
                    }
                }
            }))
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            op_parse_command_code_usage(&json!({"payload": "corrupt"})).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn command_code_org_id_and_status_reason_cover_types_and_http_codes() {
        assert_eq!(
            op_command_code_org_id(&json!({"payload": {"org": {"id": "  org_abc  "}}})).unwrap(),
            json!("org_abc")
        );
        assert_eq!(
            op_command_code_org_id(&json!({"payload": {"org": {"id": 98765}}})).unwrap(),
            json!("98765")
        );
        assert_eq!(
            op_command_code_org_id(&json!({"payload": {"org": {"id": "   "}}})).unwrap(),
            json!("")
        );
        assert_eq!(
            op_command_code_org_id(&json!({"payload": null})).unwrap(),
            json!("")
        );

        assert_eq!(
            op_command_code_status_reason(&json!({"status": 401})).unwrap(),
            json!("unauthorized")
        );
        assert_eq!(
            op_command_code_status_reason(&json!({"status": 403})).unwrap(),
            json!("entitlement")
        );
        assert_eq!(
            op_command_code_status_reason(&json!({"status": 503})).unwrap(),
            json!("http_503")
        );
    }

    #[test]
    fn opencode_go_usage_parses_windows_rfc3339_resets_and_caps_status_text() {
        let long_status = "x".repeat(60);
        let res = op_parse_opencode_go_usage(&json!({
            "now": 1_700_000_000.0,
            "payload": {
                "usage": {
                    "rolling": {
                        "percent": 33.33333,
                        "resetsAt": "2026-12-01T00:00:00Z",
                        "status": format!("  {long_status}  ")
                    },
                    "weekly": {
                        "percent": 150.0,
                        "resetsAt": "not-a-timestamp",
                        "status": "   "
                    },
                    "monthly": {
                        "percent": true
                    }
                }
            }
        }))
        .unwrap();

        let windows = res["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0]["name"], "rolling");
        assert_eq!(windows[0]["used_percent"], 33.333);
        assert_eq!(windows[0]["remaining_percent"], 66.667);
        assert_eq!(windows[0]["resets_at"], 1_796_083_200);
        assert_eq!(windows[0]["status"].as_str().unwrap().chars().count(), 32);

        assert_eq!(windows[1]["name"], "weekly");
        assert_eq!(windows[1]["used_percent"], 100.0);
        assert_eq!(windows[1]["remaining_percent"], 0.0);
        assert!(windows[1].get("resets_at").is_none());
        assert!(windows[1].get("status").is_none());

        assert_eq!(
            op_parse_opencode_go_usage(&json!({"payload": {"usage": {}}})).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn plan_usage_summary_and_unreadable_plan_handle_empty_single_and_multi_accounts() {
        // Empty accounts -> credential_unavailable.
        let empty = op_summarize_plan_usage(&json!({"accounts": {}, "now": 500})).unwrap();
        assert_eq!(empty["status"], "unavailable");
        assert_eq!(empty["reason"], "credential_unavailable");

        // Single failed account returns that account's error directly.
        let single_err = op_summarize_plan_usage(&json!({
            "accounts": {
                "oa_1": {"source": "provider_api", "status": "unavailable", "reason": "unauthorized"}
            },
            "now": 500
        }))
        .unwrap();
        assert_eq!(single_err["status"], "unavailable");
        assert_eq!(single_err["reason"], "unauthorized");

        // Single ok account flattens its windows to the top level while retaining `accounts`.
        let single_ok = op_summarize_plan_usage(&json!({
            "accounts": {
                "oa_1": {"status": "ok", "windows": [{"name": "rolling", "used_percent": 20.0}]}
            },
            "default_account_id": "oa_1",
            "now": 500
        }))
        .unwrap();
        assert_eq!(single_ok["status"], "ok");
        assert_eq!(single_ok["default_account_id"], "oa_1");
        assert_eq!(single_ok["windows"][0]["used_percent"], 20.0);

        // Multi-account keeps per-account details nested without flattening windows.
        let multi = op_summarize_plan_usage(&json!({
            "accounts": {
                "oa_1": {"status": "ok", "windows": []},
                "oa_2": {"status": "unavailable", "reason": "http_500"}
            },
            "now": 500
        }))
        .unwrap();
        assert_eq!(multi["status"], "ok");
        assert!(multi.get("windows").is_none());
        assert_eq!(multi["accounts"]["oa_2"]["reason"], "http_500");

        // Unreadable plan summaries cover null ids, empty ids, provider-specific reasons, and sorted keys.
        assert_eq!(
            op_unreadable_plan_summary(&json!({"provider_id": "codex"})).unwrap()["reason"],
            "credential_unavailable"
        );
        assert_eq!(
            op_unreadable_plan_summary(&json!({"provider_id": "codex", "account_ids": []}))
                .unwrap()["reason"],
            "not_connected"
        );
        let bailian = op_unreadable_plan_summary(&json!({
            "provider_id": "bailian_coding_plan",
            "account_ids": ["oa_b", "oa_a"],
            "default_account_id": "oa_a"
        }))
        .unwrap();
        assert_eq!(bailian["reason"], "account_credential_required");
        assert_eq!(bailian["default_account_id"], "oa_a");
        assert_eq!(
            bailian["accounts"]["oa_a"]["reason"],
            "account_credential_required"
        );
        let generic = op_unreadable_plan_summary(&json!({
            "provider_id": "other_plan",
            "account_ids": ["oa_1"]
        }))
        .unwrap();
        assert_eq!(generic["reason"], "usage_not_integrated");
    }
}
