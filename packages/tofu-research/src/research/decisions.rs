//! Derive bounded research decisions and audit gates from current run receipts
//! (ports `packages/tofu-research/src/research`).

use crate::json_util::truncate_chars;
use crate::research::observation_audit::{AUDIT_VERSION, CHECKS as AUDIT_CHECKS};
use crate::research::science_reduction::{
    bound_receipt_evidence, reduce_scientific_receipts, run_has_measurement,
};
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
            // Keep legacy summaries visible as observations, but only a replay
            // of every page can certify the outcome under a newer verifier.
            return ev.get("audit_version").and_then(Value::as_i64) == Some(AUDIT_VERSION)
                && ev.get("outcome_consistent").and_then(Value::as_bool) == Some(true)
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

/// A failed or provisional measurement may leave the question open, but
/// cannot establish either direction of the effect.
pub(super) fn unresolved_measurement(run: &Value) -> bool {
    run.get("validity").and_then(Value::as_str) == Some("current")
        && run.get("execution_status").and_then(Value::as_str) != Some("completed")
        && run_has_measurement(run)
}

pub(super) fn evidence_ids(run: &Value) -> impl Iterator<Item = &str> {
    ["id", "task_id", "artifact_ref"]
        .into_iter()
        .filter_map(|key| run.get(key))
        .chain(
            run.get("artifact_refs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten(),
        )
        .filter_map(Value::as_str)
        .filter(|id| !id.trim().is_empty())
}

/// The same review serves normalized workspaces and direct report audits.
/// Resolve the outcome of the whole scope before looking up cited rows.
#[derive(Default)]
pub(super) struct EvidenceReview<'a> {
    supported: bool,
    refuted: bool,
    uncertain: bool,
    references: HashSet<&'a str>,
}

impl<'a> EvidenceReview<'a> {
    fn new(history: Option<&Value>) -> Self {
        let mut review = Self::default();
        if let Some(archive) = history {
            let current = archive["audit_version"].as_i64() == Some(AUDIT_VERSION);
            for label in ["supported", "refuted", "inconclusive"] {
                if archive["outcomes"][label].as_i64().is_some_and(|n| n > 0) {
                    review.observe_label(if current { label } else { "inconclusive" });
                }
            }
        }
        review
    }

    fn observe_label(&mut self, label: &str) {
        match label {
            "supported" => self.supported = true,
            "refuted" => self.refuted = true,
            _ => self.uncertain = true,
        }
    }

    pub(super) fn collect(
        runs: &'a [Value],
        history: Option<&Value>,
        protocol: Option<&Value>,
    ) -> Self {
        let mut review = Self::new(history);
        for run in runs {
            if authoritative(run) {
                review.observe(run, &effective_outcome(run, protocol));
            } else if unresolved_measurement(run) {
                review.uncertain = true;
            }
        }
        review
    }

    fn observe(&mut self, run: &'a Value, outcome: &str) {
        self.observe_label(outcome);
        if matches!(outcome, "supported" | "refuted") {
            self.references.extend(evidence_ids(run));
        }
    }

    fn conflicting(&self) -> bool {
        self.supported && self.refuted
    }

    pub(super) fn unresolved(&self) -> bool {
        self.uncertain || self.conflicting()
    }

    pub(super) fn supports_claim(&self, claim: &Value) -> bool {
        if self.unresolved() || !claim["text"].as_str().is_some_and(|s| !s.trim().is_empty()) {
            return false;
        }
        let matches_scope = match claim.get("outcome_scope") {
            None => self.supported,
            Some(scope) if scope == "supported" => self.supported,
            Some(scope) if scope == "refuted" => self.refuted,
            _ => false,
        };
        matches_scope
            && claim["evidence_refs"].as_array().is_some_and(|refs| {
                !refs.is_empty()
                    && refs
                        .iter()
                        .all(|r| r.as_str().is_some_and(|s| self.references.contains(s)))
            })
    }
}

pub fn has_conflicting_evidence(
    runs: &[Value],
    history: Option<&Value>,
    protocol: Option<&Value>,
) -> bool {
    EvidenceReview::collect(runs, history, protocol).conflicting()
}

pub fn has_unresolved_evidence(
    runs: &[Value],
    history: Option<&Value>,
    protocol: Option<&Value>,
) -> bool {
    EvidenceReview::collect(runs, history, protocol).unresolved()
}

pub fn research_decision(protocol: &Value, runs: &[Value], history: Option<&Value>) -> Value {
    let review = EvidenceReview::collect(runs, history, Some(protocol));
    let status = if review.conflicting() {
        "refine"
    } else if review.uncertain {
        "inconclusive"
    } else if review.supported {
        "retain"
    } else if review.refuted {
        "refute"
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
    let run_ids: Vec<Value> = runs
        .iter()
        .filter(|run| authoritative(run) || unresolved_measurement(run))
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
    let mut review = EvidenceReview::new(history);
    let eligible: Vec<&Value> = runs.iter().filter(|r| authoritative(r)).collect();
    review.uncertain |= runs.iter().any(unresolved_measurement);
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
        if valid {
            review.observe(
                run,
                run["scientific_outcome"].as_str().unwrap_or("inconclusive"),
            );
        } else {
            review.uncertain = true;
        }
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
                && review.supports_claim(c)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::research::observation_audit::test_fixtures::sample_protocol_and_observation;

    fn make_run(id: &str, outcome: &str, receipt: Value, artifact_ref: &str) -> Value {
        json!({
            "id": id,
            "validity": "current",
            "execution_status": "completed",
            "scientific_outcome": outcome,
            "artifact_ref": artifact_ref,
            "artifact_refs": [artifact_ref],
            "tool_receipts": [receipt],
        })
    }

    #[test]
    fn authoritative_and_outcome_consistency_enforce_receipt_integrity() {
        let (protocol, _obs, receipt) =
            sample_protocol_and_observation(&[0.91, 0.93, 0.92], &[0.80, 0.81, 0.80], "art-1");
        let valid_run = make_run("run-1", "supported", receipt.clone(), "art-1");
        assert!(authoritative(&valid_run));
        assert!(receipt_outcome_consistent(&valid_run, Some(&protocol)));
        assert_eq!(effective_outcome(&valid_run, Some(&protocol)), "supported");

        // Stale or incomplete runs are never authoritative
        let mut stale = valid_run.clone();
        stale["validity"] = json!("stale");
        assert!(!authoritative(&stale));

        let mut running = valid_run.clone();
        running["execution_status"] = json!("running");
        assert!(!authoritative(&running));

        // Claiming wrong outcome against measured receipt downgrades effective_outcome to inconclusive
        let forged = make_run("run-forged", "refuted", receipt, "art-1");
        assert!(!receipt_outcome_consistent(&forged, Some(&protocol)));
        assert_eq!(effective_outcome(&forged, Some(&protocol)), "inconclusive");
    }

    #[test]
    fn conflicting_and_unresolved_evidence_drive_decision_statuses_and_next_actions() {
        let (mut protocol, _, sup_rcpt) =
            sample_protocol_and_observation(&[0.91, 0.93, 0.92], &[0.80, 0.81, 0.80], "art-sup");
        let (_, _, ref_rcpt) =
            sample_protocol_and_observation(&[0.70, 0.71, 0.69], &[0.85, 0.86, 0.84], "art-ref");
        let (_, _, inc_rcpt) =
            sample_protocol_and_observation(&[0.82, 0.83, 0.81], &[0.80, 0.81, 0.80], "art-inc");

        let sup_run = make_run("r-sup", "supported", sup_rcpt, "art-sup");
        let ref_run = make_run("r-ref", "refuted", ref_rcpt, "art-ref");
        let inc_run = make_run("r-inc", "inconclusive", inc_rcpt, "art-inc");

        // Retain when solely supported
        let d_retain = research_decision(&protocol, std::slice::from_ref(&sup_run), None);
        assert_eq!(d_retain["status"], "retain");
        assert_eq!(d_retain["run_ids"], json!(["r-sup"]));
        assert_eq!(d_retain["scope"], "heldout-bench-v1");
        assert_eq!(
            d_retain["next_actions"][0]["id"],
            "resolve-current-evidence"
        );
        assert_eq!(d_retain["next_actions"][0]["requires_confirmation"], true);
        assert!(!has_conflicting_evidence(
            std::slice::from_ref(&sup_run),
            None,
            Some(&protocol)
        ));
        assert!(!has_unresolved_evidence(
            std::slice::from_ref(&sup_run),
            None,
            Some(&protocol)
        ));

        // Refute when solely refuted
        let d_refute = research_decision(&protocol, std::slice::from_ref(&ref_run), None);
        assert_eq!(d_refute["status"], "refute");
        assert!(d_refute["reason"]
            .as_str()
            .unwrap()
            .contains("negative-result manuscript is valid"));

        // Refine when supported + refuted conflict (or via history)
        assert!(has_conflicting_evidence(
            &[sup_run.clone(), ref_run.clone()],
            None,
            Some(&protocol)
        ));
        assert!(has_unresolved_evidence(
            &[sup_run.clone(), ref_run.clone()],
            None,
            Some(&protocol)
        ));
        let d_refine = research_decision(&protocol, &[sup_run.clone(), ref_run], None);
        assert_eq!(d_refine["status"], "refine");

        // Inconclusive when run or history has inconclusive evidence
        assert!(has_unresolved_evidence(
            std::slice::from_ref(&inc_run),
            None,
            Some(&protocol)
        ));
        assert!(has_unresolved_evidence(
            &[],
            Some(&json!({"outcomes": {"inconclusive": 1}})),
            Some(&protocol)
        ));
        let d_inc = research_decision(&protocol, &[inc_run], None);
        assert_eq!(d_inc["status"], "inconclusive");

        // Portfolio discriminating_experiments populate next_actions with priority & confirmation gate
        protocol["discriminating_experiments"] = json!([
            {"id": "", "design": "dropped missing id"},
            {
                "id": "exp-ablate",
                "hypothesis_ids": ["h1", "h2"],
                "design": "Isolate regularization term",
                "decision_rule": "delta > 0.05",
                "expected_information": "High",
                "expected_value": "Resolves confound",
                "cost": "2 gpu-hours"
            }
        ]);
        let d_port = research_decision(&protocol, &[sup_run], None);
        assert_eq!(d_port["next_actions"].as_array().unwrap().len(), 1);
        assert_eq!(d_port["next_actions"][0]["id"], "exp-ablate");
        assert_eq!(d_port["next_actions"][0]["priority"], 1);
        assert_eq!(d_port["next_actions"][0]["requires_confirmation"], true);
    }

    #[test]
    fn direct_audit_cannot_select_only_the_supporting_run_or_omit_its_source() {
        let (protocol, _, positive) =
            sample_protocol_and_observation(&[0.90, 0.92], &[0.70, 0.72], "art-pos");
        let (_, _, negative) =
            sample_protocol_and_observation(&[0.70, 0.72], &[0.90, 0.92], "art-neg");
        let positive = make_run("r-pos", "supported", positive, "art-pos");
        let negative = make_run("r-neg", "refuted", negative, "art-neg");
        let claim = json!({
            "id":"c1", "status":"supported", "validity":"current",
            "text":"The treatment improved the registered metric.",
            "evidence_refs":["art-pos"]
        });
        let passes = |runs: &[Value], claim: &Value, history: Option<&Value>| {
            manuscript_audit(runs, std::slice::from_ref(claim), history, Some(&protocol))["passed"]
                == true
        };
        assert!(passes(std::slice::from_ref(&positive), &claim, None));
        for runs in [
            [positive.clone(), negative.clone()],
            [negative.clone(), positive.clone()],
        ] {
            assert_eq!(
                research_decision(&protocol, &runs, None)["status"],
                "refine"
            );
            assert!(
                !passes(&runs, &claim, None),
                "a cited win cannot erase an uncited loss"
            );
        }
        for outcome in ["refuted", "inconclusive"] {
            let history = json!({"audit_version":AUDIT_VERSION,"outcomes":{(outcome):1}});
            assert!(!passes(
                std::slice::from_ref(&positive),
                &claim,
                Some(&history)
            ));
        }
        let mut scoped = claim.clone();
        scoped["evidence_refs"] = json!(["r-neg"]);
        assert!(!passes(std::slice::from_ref(&negative), &scoped, None));
        scoped["outcome_scope"] = json!("refuted");
        scoped["text"] = json!("The treatment did not meet the registered margin.");
        assert!(passes(std::slice::from_ref(&negative), &scoped, None));
    }

    #[test]
    fn direct_audit_does_not_treat_unreplayed_history_as_decisive() {
        let (protocol, _, receipt) =
            sample_protocol_and_observation(&[0.90, 0.92], &[0.70, 0.72], "art-pos");
        let run = make_run("r-pos", "supported", receipt, "art-pos");
        let claim = json!({"status":"supported","validity":"current","text":"Measured positive",
            "evidence_refs":["art-pos"]});
        let history = json!({"audit_version":AUDIT_VERSION - 1, "outcomes":{"supported":1}});
        assert_eq!(
            research_decision(&protocol, &[], Some(&history))["status"],
            "inconclusive"
        );
        assert!(has_unresolved_evidence(
            &[],
            Some(&history),
            Some(&protocol)
        ));
        assert_eq!(
            manuscript_audit(&[run], &[claim], Some(&history), Some(&protocol))["passed"],
            false
        );
    }

    #[test]
    fn direct_audit_requires_nonblank_claim_and_all_refs_in_the_tested_scope() {
        let (protocol, _, receipt) =
            sample_protocol_and_observation(&[0.90, 0.92], &[0.70, 0.72], "art-pos");
        let run = make_run("r-pos", "supported", receipt, "art-pos");
        for (text, refs) in [
            ("A positive result", json!([])),
            ("A positive result", json!(["art-pos", "unseen"])),
            ("   ", json!(["art-pos"])),
        ] {
            let claim =
                json!({"status":"supported","validity":"current","text":text,"evidence_refs":refs});
            let audit =
                manuscript_audit(std::slice::from_ref(&run), &[claim], None, Some(&protocol));
            assert_eq!(audit["passed"], false, "{text:?} {refs}");
        }
    }

    #[test]
    fn manuscript_audit_verdicts_require_verified_receipts_and_current_supported_claims() {
        let (protocol, _, receipt) =
            sample_protocol_and_observation(&[0.91, 0.93, 0.92], &[0.80, 0.81, 0.80], "art-1");
        let run = make_run("r-1", "supported", receipt, "art-1");
        let claims = vec![
            json!({"id": "c-1", "text":"The registered metric improved.",
            "evidence_refs":["art-1"],"status": "supported", "validity": "current"}),
        ];

        let pass = manuscript_audit(std::slice::from_ref(&run), &claims, None, Some(&protocol));
        assert_eq!(pass["passed"], true);
        assert_eq!(
            pass["verification_basis"],
            "reported_observation_consistency/v1"
        );
        assert!(pass["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["ok"] == true));

        // Empty claims fail claim_traceability
        let no_claims = manuscript_audit(std::slice::from_ref(&run), &[], None, Some(&protocol));
        assert_eq!(no_claims["passed"], false);
        let trace_check = no_claims["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "claim_traceability")
            .unwrap();
        assert_eq!(trace_check["ok"], false);

        // Stale claim fails claim_traceability
        let stale_claims = vec![json!({"id": "c-1", "status": "supported", "validity": "stale"})];
        let stale_audit = manuscript_audit(
            std::slice::from_ref(&run),
            &stale_claims,
            None,
            Some(&protocol),
        );
        assert_eq!(stale_audit["passed"], false);

        // Historical audit failure on seeds fails overall audit
        let hist_fail = json!({"outcomes": {"supported": 1}, "audit_failures": {"seeds": 1}});
        let fail_audit = manuscript_audit(&[run], &claims, Some(&hist_fail), Some(&protocol));
        assert_eq!(fail_audit["passed"], false);
        let seeds_check = fail_audit["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "seeds")
            .unwrap();
        assert_eq!(seeds_check["ok"], false);
    }
}
