//! Derive bounded research decisions and audit gates from current run receipts
//! (ports `packages/tofu-research/src/research`).

use crate::json_util::truncate_chars;
use crate::research::observation_audit::CHECKS as AUDIT_CHECKS;
use crate::research::science_reduction::{bound_receipt_evidence, reduce_scientific_receipts};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

pub fn normalize_portfolio(value: &Value) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(raw) = value.as_object() else {
        return result;
    };
    let specs: [(&str, &[&str]); 2] = [
        (
            "competing_hypotheses",
            &["id", "statement", "prediction", "scope"],
        ),
        (
            "discriminating_experiments",
            &[
                "id",
                "hypothesis_ids",
                "design",
                "decision_rule",
                "expected_information",
                "expected_value",
                "cost",
            ],
        ),
    ];
    for (key, fields) in specs {
        let Some(rows) = raw.get(key).and_then(Value::as_array) else {
            continue;
        };
        let mut normalized = Vec::new();
        for row in rows.iter().take(16) {
            let Some(robj) = row.as_object() else {
                continue;
            };
            let mut item = Map::new();
            for &field in fields {
                if field == "hypothesis_ids" {
                    let ids: Vec<Value> = robj
                        .get("hypothesis_ids")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .take(16)
                                .map(|x| Value::String(truncate_chars(&value_to_str(x), 96)))
                                .collect()
                        })
                        .unwrap_or_default();
                    item.insert("hypothesis_ids".into(), Value::Array(ids));
                } else {
                    let text = robj
                        .get(field)
                        .map(value_to_str_or_empty)
                        .unwrap_or_default();
                    item.insert(
                        field.into(),
                        Value::String(truncate_chars(text.trim(), 2000)),
                    );
                }
            }
            if !item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            {
                normalized.push(Value::Object(item));
            }
        }
        if !normalized.is_empty() {
            result.insert(key.into(), Value::Array(normalized));
        }
    }
    result
}

pub(crate) fn value_to_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn value_to_str_or_empty(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(false) => String::new(),
        Value::Bool(true) => "True".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Value::Array(a) if a.is_empty() => String::new(),
        Value::Object(m) if m.is_empty() => String::new(),
        other => other.to_string(),
    }
}

pub fn authoritative(run: &Value) -> bool {
    let Some(obj) = run.as_object() else {
        return false;
    };
    if obj.get("validity").and_then(Value::as_str) != Some("current")
        || obj.get("execution_status").and_then(Value::as_str) != Some("completed")
    {
        return false;
    }
    let has_head = obj
        .get("receipt_history")
        .and_then(Value::as_object)
        .and_then(|h| h.get("head"))
        .and_then(Value::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if has_head {
        return bound_receipt_evidence(run, None)
            .and_then(|ev| ev.get("observed_receipts").and_then(Value::as_i64))
            .map(|c| c > 0)
            .unwrap_or(false);
    }
    obj.get("tool_receipts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().any(|r| {
                r.get("status").and_then(Value::as_str) == Some("done")
                    && !r
                        .get("result_digest")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .is_empty()
            })
        })
        .unwrap_or(false)
}

pub fn receipt_outcome_consistent(run: &Value, protocol: Option<&Value>) -> bool {
    let Some(obj) = run.as_object() else {
        return false;
    };
    let expected = obj
        .get("scientific_outcome")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_head = obj
        .get("receipt_history")
        .and_then(Value::as_object)
        .and_then(|h| h.get("head"))
        .and_then(Value::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if has_head {
        if let Some(ev) = bound_receipt_evidence(run, protocol) {
            return ev.get("outcome_consistent").and_then(Value::as_bool) == Some(true)
                && ev.get("scientific_outcome").and_then(Value::as_str) == Some(expected);
        }
        return false;
    }
    let receipts = obj
        .get("tool_receipts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let proto = protocol.cloned().unwrap_or(Value::Null);
    let summary = reduce_scientific_receipts(receipts, expected, proto, Vec::new(), None);
    summary
        .get("outcome_consistent")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn effective_outcome(run: &Value, protocol: Option<&Value>) -> String {
    if receipt_outcome_consistent(run, protocol) {
        run.get("scientific_outcome")
            .and_then(Value::as_str)
            .unwrap_or("inconclusive")
            .to_string()
    } else {
        "inconclusive".to_string()
    }
}

fn history_outcomes(history: Option<&Value>) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Some(outcomes) = history
        .and_then(Value::as_object)
        .and_then(|h| h.get("outcomes"))
        .and_then(Value::as_object)
    {
        for (k, v) in outcomes {
            if v.as_i64().unwrap_or(0) > 0 {
                out.insert(k.clone());
            }
        }
    }
    out
}

pub fn has_conflicting_evidence(
    runs: &[Value],
    history: Option<&Value>,
    protocol: Option<&Value>,
) -> bool {
    let mut outcomes = history_outcomes(history);
    for run in runs {
        if authoritative(run) {
            outcomes.insert(effective_outcome(run, protocol));
        }
    }
    outcomes.contains("supported") && outcomes.contains("refuted")
}

pub fn has_unresolved_evidence(
    runs: &[Value],
    history: Option<&Value>,
    protocol: Option<&Value>,
) -> bool {
    if has_conflicting_evidence(runs, history, protocol) {
        return true;
    }
    if runs
        .iter()
        .any(|r| authoritative(r) && effective_outcome(r, protocol) == "inconclusive")
    {
        return true;
    }
    history
        .and_then(Value::as_object)
        .and_then(|h| h.get("outcomes"))
        .and_then(Value::as_object)
        .and_then(|o| o.get("inconclusive"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0
}

pub fn research_decision(protocol: &Value, runs: &[Value], history: Option<&Value>) -> Value {
    let observed: Vec<&Value> = runs.iter().filter(|r| authoritative(r)).collect();
    let mut outcomes = history_outcomes(history);
    for r in &observed {
        outcomes.insert(effective_outcome(r, Some(protocol)));
    }
    let observed_owned: Vec<Value> = observed.iter().map(|&r| r.clone()).collect();
    let status = if outcomes.len() == 1 && outcomes.contains("supported") {
        "retain"
    } else if outcomes.len() == 1 && outcomes.contains("refuted") {
        "refute"
    } else if has_conflicting_evidence(&observed_owned, history, Some(protocol)) {
        "refine"
    } else {
        "inconclusive"
    };
    let reason = match status {
        "retain" => "Retain only within the tested protocol scope; independent validation remains necessary.",
        "refute" => "The tested hypothesis is refuted in this protocol scope. A negative-result manuscript is valid.",
        "refine" => "Conflicting results require a narrower scope and a discriminating replication.",
        _ => "No decisive current evidence; repair missing evidence or resolve uncertainty before claiming support.",
    };
    let portfolio = normalize_portfolio(protocol);
    let mut next_actions = Vec::new();
    if let Some(plans) = portfolio
        .get("discriminating_experiments")
        .and_then(Value::as_array)
    {
        for (index, plan) in plans.iter().enumerate() {
            if let Some(mut obj) = plan.as_object().cloned() {
                obj.insert("priority".into(), json!((index + 1) as i64));
                obj.insert("requires_confirmation".into(), Value::Bool(true));
                next_actions.push(Value::Object(obj));
            }
        }
    }
    let proto_obj = protocol.as_object();
    if next_actions.is_empty() {
        let falsifier = proto_obj
            .and_then(|p| p.get("falsifier"))
            .map(value_to_str_or_empty)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Owner must freeze a falsifier before execution.".to_string());
        let resources = proto_obj
            .and_then(|p| p.get("resources"))
            .map(value_to_str_or_empty)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                "Unknown; estimate compute, data, time and tool costs before confirmation."
                    .to_string()
            });
        next_actions.push(json!({
            "id": "resolve-current-evidence",
            "hypothesis_ids": [],
            "priority": 1,
            "design": "Replicate the frozen comparison on independent held-out data; separate scope effects from the competing explanation.",
            "decision_rule": falsifier,
            "expected_information": "Distinguish reproducible effects from uncertainty or protocol-specific failure.",
            "expected_value": "Bound the claims that can be reported, including a negative result.",
            "cost": resources,
            "requires_confirmation": true,
        }));
    }
    let run_ids: Vec<Value> = observed
        .iter()
        .map(|r| r.get("id").cloned().unwrap_or(Value::Null))
        .collect();
    let scope = proto_obj
        .and_then(|p| p.get("dataset"))
        .map(value_to_str_or_empty)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unspecified tested population".to_string());

    json!({
        "status": status,
        "reason": reason,
        "run_ids": run_ids,
        "scope": scope,
        "next_actions": next_actions,
    })
}

pub fn manuscript_audit(
    runs: &[Value],
    claims: &[Value],
    history: Option<&Value>,
    protocol: Option<&Value>,
) -> Value {
    let eligible: Vec<&Value> = runs.iter().filter(|r| authoritative(r)).collect();
    let archived: i64 = history
        .and_then(Value::as_object)
        .and_then(|h| h.get("outcomes"))
        .and_then(Value::as_object)
        .map(|o| o.values().filter_map(Value::as_i64).sum())
        .unwrap_or(0);
    let audit_failures = history
        .and_then(Value::as_object)
        .and_then(|h| h.get("audit_failures"))
        .and_then(Value::as_object);

    let mut checks: Vec<(&str, bool)> = AUDIT_CHECKS
        .iter()
        .map(|&key| {
            let fails = audit_failures
                .and_then(|m| m.get(key))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            (key, (!eligible.is_empty() || archived > 0) && fails == 0)
        })
        .collect();

    for run in &eligible {
        let mut refs_set: HashSet<String> = HashSet::new();
        if let Some(id) = run
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            refs_set.insert(id.to_string());
        }
        if let Some(ar) = run
            .get("artifact_ref")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            refs_set.insert(ar.to_string());
        }
        if let Some(arr) = run.get("artifact_refs").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                    refs_set.insert(s.to_string());
                }
            }
        }
        let has_head = run
            .get("receipt_history")
            .and_then(Value::as_object)
            .and_then(|h| h.get("head"))
            .and_then(Value::as_str)
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let (summary_opt, valid) = if has_head {
            (
                bound_receipt_evidence(run, protocol),
                receipt_outcome_consistent(run, protocol),
            )
        } else {
            let receipts = run
                .get("tool_receipts")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let expected = run
                .get("scientific_outcome")
                .and_then(Value::as_str)
                .unwrap_or("");
            let proto = protocol.cloned().unwrap_or(Value::Null);
            let refs_vec: Vec<String> = refs_set.into_iter().collect();
            let sum = reduce_scientific_receipts(receipts, expected, proto, refs_vec, None);
            let ok = sum
                .get("outcome_consistent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (Some(sum), ok)
        };
        for (key, ok_slot) in &mut checks {
            let ck = valid
                && summary_opt
                    .as_ref()
                    .and_then(|s| s.get("checks"))
                    .and_then(|c| c.get(*key))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            *ok_slot &= ck;
        }
    }

    let claim_traceability = !claims.is_empty()
        && claims.iter().all(|c| {
            c.get("status").and_then(Value::as_str) == Some("supported")
                && c.get("validity").and_then(Value::as_str) == Some("current")
        });
    checks.push(("claim_traceability", claim_traceability));
    let passed = checks.iter().all(|&(_, ok)| ok);
    let checks_json: Vec<Value> = checks
        .into_iter()
        .map(|(id, ok)| json!({"id": id, "ok": ok}))
        .collect();
    json!({
        "passed": passed,
        "verification_basis": "reported_observation_consistency/v1",
        "checks": checks_json,
    })
}
