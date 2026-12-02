//! Pure-Rust applier gate decision engine and expired-row revert planner.

use crate::error::{StudioError, StudioResult};
use crate::optimizer::common::{is_py_falsy, py_display_opt, py_str, py_str_or_empty, py_to_i64};
use serde_json::{json, Map, Value};

pub fn op_applier_gate_decision(payload: &Value) -> StudioResult<Value> {
    let proposal = payload
        .get("proposal")
        .and_then(Value::as_object)
        .ok_or_else(|| StudioError::type_error("proposal must be a JSON object"))?;
    let action_type_val = proposal
        .get("action_type")
        .ok_or_else(|| StudioError::key_error("action_type"))?;
    let action_type = py_str(action_type_val);

    let action_args = proposal
        .get("action_args")
        .filter(|v| !is_py_falsy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));

    let ttl_src = if !is_py_falsy(proposal.get("ttl_days")) {
        proposal.get("ttl_days")
    } else if let Some(args_obj) = action_args.as_object() {
        if !is_py_falsy(args_obj.get("ttl_days")) {
            args_obj.get("ttl_days")
        } else {
            None
        }
    } else {
        None
    };
    let ttl_days = match ttl_src {
        Some(v) => py_to_i64(v)
            .ok_or_else(|| StudioError::value_error(format!("invalid ttl_days: {v}")))?,
        None => 7,
    };

    let entry_exists = payload
        .get("entry_exists")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auto_apply = payload
        .get("auto_apply")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let action_available = payload
        .get("action_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let dry_run = payload
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let should_execute = entry_exists && auto_apply && action_available && !dry_run;
    let initial_status = if should_execute {
        "applied"
    } else {
        "pending_review"
    };
    let status_reason = if should_execute {
        String::new()
    } else if dry_run {
        "dry_run".to_string()
    } else if !entry_exists {
        format!("unknown action_type: {action_type}")
    } else if !action_available {
        "action unavailable in this deployment mode".to_string()
    } else {
        "not in auto-apply whitelist".to_string()
    };

    let pre_metric = proposal
        .get("pre_metric")
        .filter(|v| !is_py_falsy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));

    Ok(json!({
        "action_type": action_type,
        "action_args": action_args,
        "ttl_days": ttl_days,
        "initial_status": initial_status,
        "status_reason": status_reason,
        "should_execute": should_execute,
        "pre_metric": pre_metric,
        "create_kwargs": {
            "title": proposal.get("title").cloned().unwrap_or_else(|| json!("")),
            "rationale": proposal.get("rationale").cloned().unwrap_or_else(|| json!("")),
            "action_type": action_type,
            "action_args": action_args,
            "severity": proposal.get("severity").cloned().unwrap_or_else(|| json!("low")),
            "confidence": proposal.get("confidence").cloned().unwrap_or_else(|| json!(0.5)),
            "evidence": proposal.get("evidence_ids").cloned().unwrap_or_else(|| json!([])),
            "status": initial_status,
            "status_reason": status_reason,
        },
    }))
}

pub fn op_applier_plan_expired_reverts(payload: &Value) -> StudioResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let empty_map = Map::new();
    let registry_info = payload
        .get("registry_info")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let mut plans = Vec::with_capacity(rows.len());
    for item in rows {
        let Some(row) = item.as_object() else {
            continue;
        };
        let action_type = py_str_or_empty(row.get("p_action_type"));
        let log_id = row.get("id").cloned().unwrap_or(Value::Null);
        let proposal_id = row.get("proposal_id").cloned().unwrap_or(Value::Null);

        let (args, bad_args_error) = match row.get("p_action_args") {
            None | Some(Value::Null) => (json!({}), None),
            Some(Value::String(s)) if s.is_empty() => (json!({}), None),
            Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                Ok(v) => (v, None),
                Err(e) => (json!({}), Some(e.to_string())),
            },
            Some(other) => (other.clone(), None),
        };

        let reason = format!("ttl expired at {}", py_display_opt(row.get("expires_at")));
        let info = registry_info.get(&action_type).and_then(Value::as_object);
        let has_revert = info
            .and_then(|i| i.get("has_revert"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let available = info
            .and_then(|i| i.get("available"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if !has_revert {
            plans.push(json!({
                "mode": "no_handler",
                "log_id": log_id,
                "proposal_id": proposal_id,
                "action_type": action_type,
                "bad_args_error": bad_args_error,
                "mark_reason": format!("{reason} (no revert handler)"),
                "status_reason": reason,
                "descriptor": {
                    "log_id": log_id,
                    "status": "expired",
                    "note": "no revert handler",
                },
            }));
        } else if !available {
            plans.push(json!({
                "mode": "blocked",
                "log_id": log_id,
                "proposal_id": proposal_id,
                "action_type": action_type,
                "bad_args_error": bad_args_error,
                "descriptor": {
                    "log_id": log_id,
                    "status": "blocked",
                    "note": "action unavailable in this deployment mode",
                },
            }));
        } else {
            plans.push(json!({
                "mode": "revert",
                "log_id": log_id,
                "proposal_id": proposal_id,
                "action_type": action_type,
                "bad_args_error": bad_args_error,
                "args": args,
                "reason": reason,
                "descriptor": {
                    "log_id": log_id,
                    "status": "expired",
                    "action_type": action_type,
                    "args": args,
                },
            }));
        }
    }

    Ok(Value::Array(plans))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gate_decision_reasons() {
        let base_prop = json!({
            "title": "Block x",
            "rationale": "r",
            "action_type": "block_search_domain",
            "action_args": {"domain": "x.example"},
        });
        let applied = op_applier_gate_decision(&json!({
            "proposal": base_prop,
            "entry_exists": true,
            "auto_apply": true,
            "action_available": true,
            "dry_run": false,
        }))
        .unwrap();
        assert_eq!(applied["initial_status"], "applied");
        assert_eq!(applied["should_execute"], true);
        assert_eq!(applied["ttl_days"], 7);

        let dry = op_applier_gate_decision(&json!({
            "proposal": base_prop,
            "entry_exists": true,
            "auto_apply": true,
            "action_available": true,
            "dry_run": true,
        }))
        .unwrap();
        assert_eq!(dry["status_reason"], "dry_run");
        assert_eq!(dry["should_execute"], false);

        let unavail = op_applier_gate_decision(&json!({
            "proposal": base_prop,
            "entry_exists": true,
            "auto_apply": true,
            "action_available": false,
            "dry_run": false,
        }))
        .unwrap();
        assert_eq!(
            unavail["status_reason"],
            "action unavailable in this deployment mode"
        );
    }
}
