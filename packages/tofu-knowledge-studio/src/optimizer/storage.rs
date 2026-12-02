//! Pure-Rust storage payload preparation (truncation, JSON serialization,
//! limit clamping, and TTL expiration timestamp arithmetic).

use crate::error::{StudioError, StudioResult};
use crate::optimizer::common::{
    is_py_falsy, parse_iso_datetime, py_json_dumps, py_str_or_empty, py_to_f64, py_to_i64, ParsedDt,
};
use crate::util::{char_prefix, opt_str, req_str};
use chrono::Days;
use serde_json::{json, Value};

fn as_json_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_json_dumps(other),
    }
}

fn add_days_iso(now_iso: &str, days: u64) -> StudioResult<String> {
    let parsed = parse_iso_datetime(now_iso)
        .ok_or_else(|| StudioError::value_error(format!("invalid ISO datetime: {now_iso}")))?;
    let d = Days::new(days);
    let updated = match parsed {
        ParsedDt::Naive(dt) => dt
            .checked_add_days(d)
            .map(ParsedDt::Naive)
            .ok_or_else(|| StudioError::value_error("ttl_days overflow"))?,
        ParsedDt::Aware(dt) => dt
            .checked_add_days(d)
            .map(ParsedDt::Aware)
            .ok_or_else(|| StudioError::value_error("ttl_days overflow"))?,
    };
    Ok(updated.to_iso_string())
}

pub fn op_storage_prepare(payload: &Value) -> StudioResult<Value> {
    let op = req_str(payload, "op")?;
    match op {
        "create_proposal" => {
            let prop_id = req_str(payload, "proposal_id")?;
            let now = req_str(payload, "created_at")?;
            let title = opt_str(payload, "title").unwrap_or("");
            let rationale = opt_str(payload, "rationale").unwrap_or("");
            let action_type = opt_str(payload, "action_type").unwrap_or("");
            let action_args = payload
                .get("action_args")
                .filter(|v| !is_py_falsy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let severity = opt_str(payload, "severity").unwrap_or("low");
            let confidence = payload
                .get("confidence")
                .and_then(py_to_f64)
                .ok_or_else(|| StudioError::value_error("invalid confidence float"))?;
            let evidence = payload
                .get("evidence")
                .filter(|v| !is_py_falsy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!([]));
            let status = opt_str(payload, "status").unwrap_or("pending_review");
            let status_reason = opt_str(payload, "status_reason").unwrap_or("");
            Ok(json!({
                "proposal_id": prop_id,
                "created_at": now,
                "title": char_prefix(title, 500),
                "rationale": char_prefix(rationale, 4000),
                "action_type": action_type,
                "action_args": as_json_str(&action_args),
                "severity": severity,
                "confidence": confidence,
                "evidence": as_json_str(&evidence),
                "status": status,
                "status_reason": char_prefix(status_reason, 500),
            }))
        }
        "update_proposal_status" => {
            let proposal_id = req_str(payload, "proposal_id")?;
            let status = req_str(payload, "status")?;
            let reason = opt_str(payload, "reason").unwrap_or("");
            Ok(json!({
                "proposal_id": proposal_id,
                "status": status,
                "reason": char_prefix(reason, 500),
            }))
        }
        "list_proposals" => {
            let status = py_str_or_empty(payload.get("status"));
            let limit = payload
                .get("limit")
                .and_then(py_to_i64)
                .ok_or_else(|| StudioError::value_error("invalid limit integer"))?
                .clamp(1, 500);
            Ok(json!({
                "status": status,
                "limit": limit,
            }))
        }
        "record_applied" => {
            let log_id = req_str(payload, "log_id")?;
            let proposal_id = req_str(payload, "proposal_id")?;
            let now_iso = req_str(payload, "now_iso")?;
            let ttl_days = payload
                .get("ttl_days")
                .and_then(py_to_i64)
                .ok_or_else(|| StudioError::value_error("invalid ttl_days integer"))?
                .max(1) as u64;
            let expires_at = add_days_iso(now_iso, ttl_days)?;
            let pre_metric = payload
                .get("pre_metric")
                .filter(|v| !is_py_falsy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!({}));
            Ok(json!({
                "log_id": log_id,
                "proposal_id": proposal_id,
                "applied_at": now_iso,
                "expires_at": expires_at,
                "pre_metric": as_json_str(&pre_metric),
            }))
        }
        "record_outcome_metric" => {
            let log_id = req_str(payload, "log_id")?;
            let recorded_at = req_str(payload, "recorded_at")?;
            let outcome = payload.get("outcome_metric").unwrap_or(&Value::Null);
            Ok(json!({
                "log_id": log_id,
                "outcome_metric": as_json_str(outcome),
                "recorded_at": recorded_at,
            }))
        }
        "mark_reverted" => {
            let log_id = req_str(payload, "log_id")?;
            let reverted_at = req_str(payload, "reverted_at")?;
            let reason = opt_str(payload, "reason").unwrap_or("");
            Ok(json!({
                "log_id": log_id,
                "reverted_at": reverted_at,
                "reason": char_prefix(reason, 500),
            }))
        }
        "list_applied_actions" => {
            let include_reverted = payload
                .get("include_reverted")
                .is_some_and(|v| !is_py_falsy(Some(v)));
            let limit = payload
                .get("limit")
                .and_then(py_to_i64)
                .ok_or_else(|| StudioError::value_error("invalid limit integer"))?
                .clamp(1, 500);
            Ok(json!({
                "include_reverted": include_reverted,
                "limit": limit,
            }))
        }
        other => Err(StudioError::value_error(format!(
            "unknown storage prepare op: {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_storage_prepare_record_applied_ttl() {
        let res = op_storage_prepare(&json!({
            "op": "record_applied",
            "log_id": "act_1",
            "proposal_id": "opt_1",
            "now_iso": "2026-06-28T10:20:30.123456",
            "ttl_days": 2,
            "pre_metric": {"writer_depth": 10},
        }))
        .unwrap();
        assert_eq!(res["expires_at"], "2026-06-30T10:20:30.123456");
        assert_eq!(res["pre_metric"], r#"{"writer_depth": 10}"#);
    }

    #[test]
    fn test_storage_prepare_clamps_limits() {
        let res = op_storage_prepare(&json!({
            "op": "list_proposals",
            "status": null,
            "limit": 9999,
        }))
        .unwrap();
        assert_eq!(res, json!({"status": "", "limit": 500}));
    }
}
