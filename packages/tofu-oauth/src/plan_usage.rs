//! Plan and OAuth subscription quota usage parsing and summarization
//! (Codex, Claude, Kimi Code, GLM Coding Plan, Command Code, OpenCode Go, unreadable plans).

use chrono::DateTime;
use serde_json::{json, Map, Value};

use crate::error::OAuthError;

type PlanUsageResult = Result<Value, OAuthError>;

fn finite_number(val: Option<&Value>) -> Option<f64> {
    let v = val?;
    if v.is_boolean() {
        return None;
    }
    match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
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
    let normalized = if let Some(prefix) = raw.strip_suffix('Z') {
        format!("{prefix}+00:00")
    } else if let Some(prefix) = raw.strip_suffix('z') {
        format!("{prefix}+00:00")
    } else {
        raw
    };
    let parsed = DateTime::parse_from_rfc3339(&normalized).ok()?;
    let stamp = parsed.timestamp();
    if stamp > 0 {
        Some(stamp)
    } else {
        None
    }
}

fn codex_window_object(window: Option<&Value>, now: i64) -> Option<Map<String, Value>> {
    let wm = window?.as_object()?;
    let used_raw = finite_number(wm.get("used_percent"))?;
    let used = round3(used_raw.clamp(0.0, 100.0));
    let mut out = Map::new();
    out.insert("used_percent".to_owned(), json!(used));
    out.insert(
        "remaining_percent".to_owned(),
        json!(round3((100.0 - used).clamp(0.0, 100.0))),
    );
    if let Some(secs) = finite_number(wm.get("limit_window_seconds")) {
        if (60.0..=(10.0 * 366.0 * 24.0 * 3600.0)).contains(&secs) {
            out.insert("window_minutes".to_owned(), Value::from((secs as i64) / 60));
        }
    }
    if let Some(ra) = epoch_seconds_num(wm.get("reset_at")) {
        if ra <= 253_402_300_799 {
            out.insert("resets_at".to_owned(), Value::from(ra));
            return Some(out);
        }
    }
    if let Some(after) = finite_number(wm.get("reset_after_seconds")) {
        if after > 0.0 && after <= 10.0 * 366.0 * 24.0 * 3600.0 {
            out.insert("resets_at".to_owned(), Value::from(now + (after as i64)));
        }
    }
    Some(out)
}

fn canonical_window_name(window_minutes: Option<i64>, fallback: &str) -> String {
    match window_minutes {
        Some(m) if m >= 28 * 1440 => "monthly".to_owned(),
        Some(m) if m >= 6 * 1440 => "weekly".to_owned(),
        Some(m) if m > 0 => "rolling".to_owned(),
        _ => fallback.to_owned(),
    }
}

/// Parse ChatGPT Codex `GET https://chatgpt.com/backend-api/wham/usage` response
/// into the unified `OAuthPlanQuota` account-reading shape (`windows` array) plus
/// optional `plan_type`.
pub fn op_parse_codex_usage(payload: &Value) -> PlanUsageResult {
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .map(|f| f as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let body = payload.get("payload").unwrap_or(&Value::Null);
    let Some(pm) = body.as_object() else {
        return Ok(Value::Null);
    };
    let Some(rl) = pm.get("rate_limit").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    let mut windows: Vec<Value> = Vec::new();
    for (source_key, fallback_name) in [
        ("primary_window", "rolling"),
        ("secondary_window", "weekly"),
    ] {
        let Some(mut parsed) = codex_window_object(rl.get(source_key), now) else {
            continue;
        };
        let mins = parsed.get("window_minutes").and_then(Value::as_i64);
        let name = canonical_window_name(mins, fallback_name);
        parsed.remove("window_minutes");
        parsed.insert("name".to_owned(), Value::String(name));
        windows.push(Value::Object(parsed));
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

/// Parse ChatGPT Codex `GET https://chatgpt.com/backend-api/wham/usage` directly
/// into the `/api/v4/oauth/status` `codex.quota` projection (`primary`/`secondary`
/// windows with `window_minutes`, `resets_at`, `source: "usage_api"`, `plan_type`).
pub fn parse_codex_status_quota(body: &Value, now: i64) -> Option<Value> {
    let pm = body.as_object()?;
    let rl = pm.get("rate_limit")?.as_object()?;
    let primary = codex_window_object(rl.get("primary_window"), now);
    let secondary = codex_window_object(rl.get("secondary_window"), now);
    if primary.is_none() && secondary.is_none() {
        return None;
    }
    let mut snap = Map::new();
    snap.insert("provider".to_owned(), Value::String("codex".to_owned()));
    snap.insert("source".to_owned(), Value::String("usage_api".to_owned()));
    snap.insert("captured_at".to_owned(), Value::from(now));
    snap.insert("age_seconds".to_owned(), Value::from(0));
    snap.insert(
        "primary".to_owned(),
        primary.map(Value::Object).unwrap_or(Value::Null),
    );
    snap.insert(
        "secondary".to_owned(),
        secondary.map(Value::Object).unwrap_or(Value::Null),
    );
    if let Some(plan) = pm
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        snap.insert(
            "plan_type".to_owned(),
            Value::String(plan.chars().take(64).collect()),
        );
    }
    Some(Value::Object(snap))
}

/// Extract Codex earned usage-limit reset credit projection from `wham/usage`.
pub fn parse_codex_reset_offer(body: &Value, now: i64) -> Value {
    let available = body
        .as_object()
        .and_then(|o| o.get("rate_limit_reset_credits"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("available_count"))
        .and_then(Value::as_i64)
        .filter(|&c| (0..=100).contains(&c));
    match available {
        Some(count) if count > 0 => json!({
            "state": "available",
            "available_count": count,
            "source": "codex_usage_api",
            "captured_at": now,
            "stale": false,
            "refreshing": false,
        }),
        Some(_) => json!({
            "state": "none",
            "available_count": 0,
            "source": "codex_usage_api",
            "captured_at": now,
            "stale": false,
            "refreshing": false,
        }),
        None => json!({
            "state": "none",
            "available_count": 0,
            "source": "codex_usage_api",
            "captured_at": now,
            "stale": false,
            "refreshing": false,
        }),
    }
}

/// Parse Claude OAuth `GET https://api.anthropic.com/api/oauth/usage` response
/// (`five_hour`, `seven_day`, optional `seven_day_sonnet` / `seven_day_opus`).
pub fn op_parse_claude_usage(payload: &Value) -> PlanUsageResult {
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .map(|f| f as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let body = payload.get("payload").unwrap_or(&Value::Null);
    let Some(obj) = body.as_object() else {
        return Ok(Value::Null);
    };
    let mut windows: Vec<Value> = Vec::new();
    for (field, name) in [("five_hour", "rolling"), ("seven_day", "weekly")] {
        let Some(meter) = obj.get(field).and_then(Value::as_object) else {
            continue;
        };
        let Some(raw_used) = finite_number(meter.get("utilization")) else {
            continue;
        };
        let used = round3(raw_used.clamp(0.0, 100.0));
        let mut win = Map::new();
        win.insert("name".to_owned(), Value::String(name.to_owned()));
        win.insert("used_percent".to_owned(), json!(used));
        win.insert(
            "remaining_percent".to_owned(),
            json!(round3((100.0 - used).clamp(0.0, 100.0))),
        );
        if let Some(resets_at) =
            epoch_iso(meter.get("resets_at")).or_else(|| epoch_seconds_num(meter.get("resets_at")))
        {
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

/// Project Claude OAuth usage into the `/api/v4/oauth/status` `claude.quota` shape.
pub fn parse_claude_status_quota(body: &Value, now: i64) -> Option<Value> {
    let obj = body.as_object()?;
    let build = |field: &str, default_minutes: i64| -> Option<Value> {
        let meter = obj.get(field)?.as_object()?;
        let raw_used = finite_number(meter.get("utilization"))?;
        let used = round3(raw_used.clamp(0.0, 100.0));
        let mut win = Map::new();
        win.insert("used_percent".to_owned(), json!(used));
        win.insert(
            "remaining_percent".to_owned(),
            json!(round3((100.0 - used).clamp(0.0, 100.0))),
        );
        win.insert("window_minutes".to_owned(), json!(default_minutes));
        if let Some(resets_at) =
            epoch_iso(meter.get("resets_at")).or_else(|| epoch_seconds_num(meter.get("resets_at")))
        {
            win.insert("resets_at".to_owned(), json!(resets_at));
        }
        Some(Value::Object(win))
    };
    let primary = build("five_hour", 300);
    let secondary = build("seven_day", 10_080);
    if primary.is_none() && secondary.is_none() {
        return None;
    }
    Some(json!({
        "provider": "claude",
        "source": "usage_api",
        "captured_at": now,
        "age_seconds": 0,
        "primary": primary.unwrap_or(Value::Null),
        "secondary": secondary.unwrap_or(Value::Null),
    }))
}

/// Parse Kimi Code `GET https://api.kimi.com/coding/v1/usages` response.
pub fn op_parse_kimi_usage(payload: &Value) -> PlanUsageResult {
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .map(|f| f as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let body = payload.get("payload").unwrap_or(&Value::Null);
    let Some(obj) = body.as_object() else {
        return Ok(Value::Null);
    };
    let mut windows: Vec<Value> = Vec::new();
    let parse_ratio = |detail: &Map<String, Value>, name: String| -> Option<Value> {
        let limit = finite_number(detail.get("limit"))?;
        if limit <= 0.0 {
            return None;
        }
        let used_raw = if let Some(u) = finite_number(detail.get("used")) {
            u
        } else {
            let rem = finite_number(detail.get("remaining"))?;
            (limit - rem).max(0.0)
        };
        let used_pct = round3((used_raw.clamp(0.0, limit) / limit) * 100.0);
        let mut win = Map::new();
        win.insert("name".to_owned(), Value::String(name));
        win.insert("used_percent".to_owned(), json!(used_pct));
        win.insert(
            "remaining_percent".to_owned(),
            json!(round3((100.0 - used_pct).clamp(0.0, 100.0))),
        );
        if let Some(resets_at) = epoch_iso(detail.get("resetTime"))
            .or_else(|| epoch_seconds_num(detail.get("resetTime")))
        {
            win.insert("resets_at".to_owned(), json!(resets_at));
        }
        Some(Value::Object(win))
    };

    if let Some(limits) = obj.get("limits").and_then(Value::as_array) {
        for item in limits.iter().filter_map(Value::as_object) {
            let Some(detail) = item.get("detail").and_then(Value::as_object) else {
                continue;
            };
            let mins = item.get("window").and_then(Value::as_object).and_then(|w| {
                let dur = finite_number(w.get("duration"))? as i64;
                let unit = w.get("timeUnit").and_then(Value::as_str).unwrap_or("");
                match unit {
                    "TIME_UNIT_MINUTE" => Some(dur),
                    "TIME_UNIT_HOUR" => Some(dur * 60),
                    "TIME_UNIT_DAY" => Some(dur * 1440),
                    _ => Some(dur),
                }
            });
            let name = canonical_window_name(mins, "rolling");
            if let Some(win) = parse_ratio(detail, name) {
                windows.push(win);
            }
        }
    }
    if let Some(overall) = obj.get("usage").and_then(Value::as_object) {
        let name = if windows.iter().any(|w| w["name"] == "weekly") {
            "monthly".to_owned()
        } else {
            "weekly".to_owned()
        };
        if let Some(win) = parse_ratio(overall, name) {
            windows.push(win);
        }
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

/// Parse Zhipu GLM Coding Plan `GET https://open.bigmodel.cn/api/monitor/usage/quota/limit`
/// response (`data.limits[]`, `unit: 3` -> 5h rolling, `unit: 6` -> 7d weekly).
pub fn op_parse_glm_coding_usage(payload: &Value) -> PlanUsageResult {
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .map(|f| f as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let body = payload.get("payload").unwrap_or(&Value::Null);
    let Some(limits) = body
        .as_object()
        .and_then(|o| o.get("data"))
        .and_then(Value::as_object)
        .and_then(|d| d.get("limits"))
        .and_then(Value::as_array)
    else {
        return Ok(Value::Null);
    };
    let mut windows: Vec<Value> = Vec::new();
    for item in limits.iter().filter_map(Value::as_object) {
        let unit = item.get("unit").and_then(Value::as_i64).unwrap_or(0);
        let name = match unit {
            3 => "rolling",
            6 => "weekly",
            _ => continue,
        };
        let used_raw = if let Some(pct) = finite_number(item.get("percentage")) {
            pct
        } else if let (Some(cur), Some(cap)) = (
            finite_number(item.get("currentValue")),
            finite_number(item.get("usage")),
        ) {
            if cap <= 0.0 {
                continue;
            }
            (cur / cap) * 100.0
        } else {
            continue;
        };
        let used = round3(used_raw.clamp(0.0, 100.0));
        let mut win = Map::new();
        win.insert("name".to_owned(), Value::String(name.to_owned()));
        win.insert("used_percent".to_owned(), json!(used));
        win.insert(
            "remaining_percent".to_owned(),
            json!(round3((100.0 - used).clamp(0.0, 100.0))),
        );
        if let Some(resets_at) = epoch_seconds_num(item.get("nextResetTime")) {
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
            "bailian_token_plan"
            | "bailian_coding_plan"
            | "opendesign"
            | "minimax_mplan"
            | "tencent_coding_plan"
            | "ark_coding_plan"
            | "baidu_token_plan" => "account_credential_required",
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
    fn parses_codex_wham_usage_and_reset_offer() {
        let body = json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 18.5,
                    "limit_window_seconds": 18000,
                    "reset_at": 1_800_000_000
                },
                "secondary_window": {
                    "used_percent": 42.0,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 3600
                }
            },
            "rate_limit_reset_credits": {
                "available_count": 2
            }
        });
        let plan = op_parse_codex_usage(&json!({"payload": body, "now": 1_799_990_000.0})).unwrap();
        let windows = plan["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0]["name"], "rolling");
        assert_eq!(windows[0]["remaining_percent"], 81.5);
        assert_eq!(windows[0]["resets_at"], 1_800_000_000);
        assert_eq!(windows[1]["name"], "weekly");
        assert_eq!(windows[1]["remaining_percent"], 58.0);
        assert_eq!(windows[1]["resets_at"], 1_799_993_600);

        let status_quota = parse_codex_status_quota(&body, 1_799_990_000).unwrap();
        assert_eq!(status_quota["source"], "usage_api");
        assert_eq!(status_quota["plan_type"], "pro");
        assert_eq!(status_quota["primary"]["window_minutes"], 300);
        assert_eq!(status_quota["secondary"]["window_minutes"], 10_080);

        let offer = parse_codex_reset_offer(&body, 1_799_990_000);
        assert_eq!(offer["state"], "available");
        assert_eq!(offer["available_count"], 2);
    }

    #[test]
    fn parses_claude_oauth_usage() {
        let body = json!({
            "five_hour": {"utilization": 33.0, "resets_at": "2026-12-14T07:00:00Z"},
            "seven_day": {"utilization": 13.5, "resets_at": "2026-12-20T00:59:59+00:00"}
        });
        let plan =
            op_parse_claude_usage(&json!({"payload": body, "now": 1_797_173_000.0})).unwrap();
        assert_eq!(plan["windows"][0]["name"], "rolling");
        assert_eq!(plan["windows"][0]["remaining_percent"], 67.0);
        assert_eq!(plan["windows"][1]["name"], "weekly");
        assert_eq!(plan["windows"][1]["remaining_percent"], 86.5);

        let status = parse_claude_status_quota(&body, 1_797_173_000).unwrap();
        assert_eq!(status["primary"]["window_minutes"], 300);
        assert_eq!(status["secondary"]["window_minutes"], 10_080);
    }

    #[test]
    fn parses_kimi_and_glm_coding_usage() {
        let kimi = json!({
            "usage": {"limit": "100", "remaining": "75", "resetTime": "2026-12-21T00:00:00Z"},
            "limits": [{
                "window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"},
                "detail": {"limit": "100", "used": "12", "remaining": "88", "resetTime": "2026-12-14T10:00:00Z"}
            }]
        });
        let kp = op_parse_kimi_usage(&json!({"payload": kimi, "now": 1_797_173_000.0})).unwrap();
        assert_eq!(kp["windows"][0]["name"], "rolling");
        assert_eq!(kp["windows"][0]["used_percent"], 12.0);
        assert_eq!(kp["windows"][1]["name"], "weekly");
        assert_eq!(kp["windows"][1]["used_percent"], 25.0);

        let glm = json!({
            "success": true,
            "data": {
                "limits": [
                    {"unit": 3, "percentage": 25.5, "nextResetTime": 1_797_200_000_000i64},
                    {"unit": 6, "currentValue": 120.0, "usage": 500.0, "nextResetTime": 1_797_500_000_000i64}
                ]
            }
        });
        let gp =
            op_parse_glm_coding_usage(&json!({"payload": glm, "now": 1_797_173_000.0})).unwrap();
        assert_eq!(gp["windows"][0]["name"], "rolling");
        assert_eq!(gp["windows"][0]["remaining_percent"], 74.5);
        assert_eq!(gp["windows"][0]["resets_at"], 1_797_200_000);
        assert_eq!(gp["windows"][1]["name"], "weekly");
        assert_eq!(gp["windows"][1]["used_percent"], 24.0);
    }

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
