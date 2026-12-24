//! Stream complete reported scientific receipts without retaining payload history
//! (ports `packages/tofu-research/src/research`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{as_exact_i64, canonical_digest, is_hex64};
use crate::research::execution_observation::{
    command_stdout, error_body, receipt_execution_status,
};
use crate::research::observation_audit::{
    decode_observation_json, verify_observations, AUDIT_VERSION, CHECKS,
};
use crate::research::program::{dependency_digests, normalize_run_evidence};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

const MARKERS: [&str; 2] = ["\"scientific_observations\"", "\"scientific_outcome\""];

pub(super) fn failed_scientific_marker(raw: &str) -> bool {
    // Error messages may quote field names or return them as option values.
    // Require the position of an object key, including a truncated final key.
    MARKERS.iter().any(|key| {
        raw.match_indices(*key).any(|(start, field)| {
            raw[..start].trim_end().ends_with(['{', ','])
                || raw[start + field.len()..].trim_start().starts_with(':')
        })
    })
}

/// A failed attempt can invalidate a verdict, never establish one. Unwrap old
/// previews as well as current command output before checking malformed JSON.
pub(super) fn failed_observation_body<'a>(
    raw: &'a str,
    display_command: Option<&str>,
) -> Option<&'a str> {
    let text = raw.trim_start();
    let text = error_body(text).unwrap_or(text);
    let body = command_stdout(text, display_command)
        .unwrap_or(text)
        .trim_start();
    let body = error_body(body).unwrap_or(body);
    // A log preamble may precede a damaged report. Bare field names in
    // ordinary setup diagnostics have no measurement object.
    body.contains('{').then_some(body)
}

fn observation_text(receipt: &Value) -> &str {
    receipt
        .get("observation_excerpt")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .or_else(|| receipt.get("result_excerpt").and_then(Value::as_str))
        .unwrap_or("")
}

fn reports_measurement(receipt: &Value) -> bool {
    if !receipt["result_digest"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
    {
        return false;
    }
    if receipt["observation_incomplete"] == true {
        return true;
    }
    let Some(body) = failed_observation_body(observation_text(receipt), None) else {
        return false;
    };
    // Also recognize escaped JSON keys without treating a quoted option
    // name in an ordinary setup error as a failed measurement.
    failed_scientific_marker(body)
        || (body.contains('\\')
            && decode_observation_json(body).is_ok_and(|p| {
                p.get("scientific_outcome").is_some() || p.get("scientific_observations").is_some()
            }))
}

pub(super) fn run_has_measurement(run: &Value) -> bool {
    run["tool_receipts"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(reports_measurement))
}

#[derive(Debug, Clone)]
pub struct ScientificReceiptReducer {
    pub protocol: Value,
    pub refs: HashSet<String>,
    pub receipt_refs: bool,
    pub outcomes: HashSet<String>,
    pub numeric_rule: bool,
    pub valid_outcomes: bool,
    pub valid_numeric: bool,
    pub measured: bool,
    pub verified_audit: bool,
    pub observed_receipts: i64,
}

impl ScientificReceiptReducer {
    pub fn new(protocol: Value, evidence_refs: Vec<String>, receipt_refs: bool) -> Self {
        let numeric_rule = protocol
            .as_object()
            .map(|o| o.contains_key("decision_rule"))
            .unwrap_or(false);
        Self {
            protocol,
            refs: evidence_refs.into_iter().collect(),
            receipt_refs,
            outcomes: HashSet::new(),
            numeric_rule,
            valid_outcomes: true,
            valid_numeric: true,
            measured: false,
            verified_audit: false,
            observed_receipts: 0,
        }
    }

    /// Replay a retained receipt with its original payload when the excerpt was incomplete.
    pub fn observe(&mut self, receipt: &Value, loaded_original: Option<&Value>) {
        let Ok(state) = receipt_execution_status(receipt, false) else {
            self.valid_outcomes = false;
            return;
        };
        self.observe_execution(receipt, &state, loaded_original);
    }

    pub(super) fn observe_execution(
        &mut self,
        receipt: &Value,
        state: &str,
        loaded_original: Option<&Value>,
    ) {
        let Some(robj) = receipt.as_object() else {
            return;
        };
        let status = robj.get("status").and_then(Value::as_str).unwrap_or("");
        let rdig = robj
            .get("result_digest")
            .and_then(Value::as_str)
            .unwrap_or("");
        if rdig.is_empty() {
            return;
        }
        if state != "completed" {
            // Provisional and failed measurements cannot establish a verdict.
            // They also cannot disappear behind another trial's success.
            if self.numeric_rule && reports_measurement(receipt) {
                self.valid_numeric = false;
            }
            return;
        }
        if status != "done" {
            return;
        }
        self.observed_receipts += 1;
        let raw = observation_text(receipt);
        let incomplete = robj.get("observation_incomplete").and_then(Value::as_bool) == Some(true);
        let marked = MARKERS.iter().any(|key| raw.contains(*key));

        let payload: Value = if incomplete {
            match loaded_original {
                Some(v) if v.is_object() => v.clone(),
                _ => {
                    self.valid_outcomes = false;
                    self.valid_numeric = false;
                    return;
                }
            }
        } else {
            match decode_observation_json(raw) {
                Ok(v) => v,
                Err(_) => {
                    if marked {
                        self.valid_outcomes = false;
                        self.valid_numeric = false;
                    }
                    return;
                }
            }
        };

        let Some(pobj) = payload.as_object() else {
            if marked {
                self.valid_outcomes = false;
                self.valid_numeric = false;
            }
            return;
        };
        if marked
            && !pobj.contains_key("scientific_observations")
            && !pobj.contains_key("scientific_outcome")
        {
            self.valid_outcomes = false;
            self.valid_numeric = false;
            return;
        }

        let explicit = pobj.contains_key("scientific_outcome");
        let has_measurement = explicit || pobj.contains_key("scientific_observations");
        if explicit {
            match pobj.get("scientific_outcome").and_then(Value::as_str) {
                Some(o @ ("supported" | "refuted" | "inconclusive")) => {
                    self.outcomes.insert(o.to_string());
                }
                _ => {
                    self.valid_outcomes = false;
                }
            }
        }

        let audit = pobj.get("scientific_audit").and_then(Value::as_object);
        // A measurement cannot disappear from a frozen decision by omitting its label.
        let needs_numeric = self.numeric_rule && has_measurement;
        let mut refs = self.refs.clone();
        if self.receipt_refs {
            if let Some(ar) = robj.get("artifact_ref").and_then(Value::as_str) {
                if !ar.is_empty() {
                    refs.insert(ar.to_string());
                }
            }
        }
        let needs_audit = audit.is_some() && !refs.is_empty();
        if !needs_numeric && !needs_audit {
            return;
        }

        let computed = verify_observations(&payload, &self.protocol);
        if needs_numeric {
            if computed.values().all(|v| v.as_bool() == Some(true)) {
                self.measured = true;
            } else {
                self.valid_numeric = false;
            }
        }
        if let Some(audit_obj) = audit {
            if needs_audit {
                let mut all_linked = true;
                for key in CHECKS {
                    let comp_ok = computed.get(key).and_then(Value::as_bool).unwrap_or(false);
                    let linked_ok = audit_obj
                        .get(key)
                        .and_then(Value::as_object)
                        .and_then(|c| c.get("evidence_refs"))
                        .and_then(Value::as_array)
                        .map(|arr| {
                            !arr.is_empty()
                                && arr.iter().all(|item| {
                                    item.as_str().map(|s| refs.contains(s)).unwrap_or(false)
                                })
                        })
                        .unwrap_or(false);
                    if !(comp_ok && linked_ok) {
                        all_linked = false;
                        break;
                    }
                }
                self.verified_audit |= all_linked;
            }
        }
    }

    pub fn outcome_valid(&self) -> bool {
        self.valid_outcomes && self.valid_numeric && (!self.numeric_rule || self.measured)
    }

    pub fn reported_outcome(&self) -> String {
        if self.outcome_valid() && self.outcomes.len() == 1 {
            self.outcomes
                .iter()
                .next()
                .cloned()
                .unwrap_or_else(|| "inconclusive".into())
        } else {
            "inconclusive".into()
        }
    }

    pub fn consistent_with(&self, expected: &str) -> bool {
        if !self.outcome_valid() {
            return false;
        }
        self.outcomes.is_empty() || expected == self.reported_outcome()
    }

    pub fn summary(&self, expected: &str) -> Value {
        let consistent = self.consistent_with(expected);
        let mut checks = Map::new();
        for key in CHECKS {
            checks.insert(
                key.to_string(),
                Value::Bool(consistent && self.verified_audit),
            );
        }
        json!({
            "audit_version": AUDIT_VERSION,
            "scientific_outcome": self.reported_outcome(),
            "outcome_consistent": consistent,
            "observed_receipts": self.observed_receipts,
            "checks": Value::Object(checks),
            "verification_basis": "reported_observation_consistency/v1",
        })
    }

    pub fn state_snapshot(&self) -> Value {
        let mut outcomes: Vec<String> = self.outcomes.iter().cloned().collect();
        outcomes.sort();
        json!({
            "outcome_valid": self.outcome_valid(),
            "reported_outcome": self.reported_outcome(),
            "observed_receipts": self.observed_receipts,
            "valid_outcomes": self.valid_outcomes,
            "valid_numeric": self.valid_numeric,
            "measured": self.measured,
            "verified_audit": self.verified_audit,
            "outcomes": outcomes,
        })
    }
}

pub fn reduce_scientific_receipts(
    receipts: &[Value],
    expected_outcome: &str,
    protocol: Value,
    evidence_refs: Vec<String>,
    loaded_originals: Option<&[Value]>,
) -> Value {
    let mut reducer = ScientificReceiptReducer::new(protocol, evidence_refs, false);
    for (idx, r) in receipts.iter().enumerate() {
        let orig = loaded_originals
            .and_then(|arr| arr.get(idx))
            .filter(|v| !v.is_null());
        reducer.observe(r, orig);
    }
    reducer.summary(expected_outcome)
}

/// Validates `#/$defs/receiptEvidence` from `contracts/research_program_v1.schema.json`.
pub fn normalize_receipt_evidence(value: &Value) -> ResearchResult<Value> {
    let Some(obj) = value.as_object() else {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    };
    let mut expected_keys: HashSet<&str> = [
        "version",
        "run_digest",
        "scientific_outcome",
        "outcome_consistent",
        "observed_receipts",
        "checks",
        "verification_basis",
    ]
    .into_iter()
    .collect();
    if let Some(version) = obj.get("audit_version") {
        if !as_exact_i64(version).is_some_and(|v| (0..=AUDIT_VERSION).contains(&v)) {
            return Err(ResearchError::value_error(
                "Invalid Research complete receipt evidence",
            ));
        }
        expected_keys.insert("audit_version");
    }
    let keys: HashSet<&str> = obj.keys().map(String::as_str).collect();
    if keys != expected_keys {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    }
    if as_exact_i64(&obj["version"]) != Some(1) {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    }
    if !obj["run_digest"].as_str().map(is_hex64).unwrap_or(false) {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    }
    if !matches!(
        obj["scientific_outcome"].as_str(),
        Some("supported" | "refuted" | "inconclusive")
    ) {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    }
    if !obj["outcome_consistent"].is_boolean() {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    }
    if as_exact_i64(&obj["observed_receipts"])
        .map(|n| n < 0)
        .unwrap_or(true)
    {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    }
    if obj["verification_basis"].as_str() != Some("reported_observation_consistency/v1") {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    }
    let Some(checks) = obj["checks"].as_object() else {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    };
    if checks.len() != 4
        || !CHECKS
            .iter()
            .all(|k| checks.get(*k).map(Value::is_boolean).unwrap_or(false))
    {
        return Err(ResearchError::value_error(
            "Invalid Research complete receipt evidence",
        ));
    }
    Ok(value.clone())
}

pub fn receipt_evidence_digest(run: &Value) -> ResearchResult<String> {
    let mut material = run.as_object().cloned().ok_or_else(|| {
        ResearchError::value_error("Research run evidence contains malformed records")
    })?;
    material.remove("receipt_evidence");
    let canonical = normalize_run_evidence(&Value::Array(vec![Value::Object(material)]))?;
    Ok(canonical_digest(&canonical[0]))
}

pub fn bound_receipt_evidence(run: &Value, protocol: Option<&Value>) -> Option<Value> {
    let evidence_raw = run.get("receipt_evidence")?;
    if evidence_raw.is_null() {
        return None;
    }
    let evidence = normalize_receipt_evidence(evidence_raw).ok()?;
    let dig = receipt_evidence_digest(run).ok()?;
    if evidence.get("run_digest").and_then(Value::as_str) != Some(dig.as_str()) {
        return None;
    }
    if let Some(proto) = protocol {
        if !proto.is_null() {
            let deps = dependency_digests(&json!({"protocol": proto})).ok()?;
            if run.get("protocol_digest").and_then(Value::as_str)
                != Some(deps.protocol_digest.as_str())
            {
                return None;
            }
        }
    }
    Some(evidence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::research::observation_audit::test_fixtures::sample_protocol_and_observation;

    #[test]
    fn audit_v10_paged_summaries_require_current_verification_but_stay_readable() {
        use crate::research::decisions::{authoritative, effective_outcome, manuscript_audit};

        let (protocol, _, receipt) =
            sample_protocol_and_observation(&[0.9, 0.91], &[0.7, 0.72], "r1");
        let deps = dependency_digests(&json!({"protocol": protocol})).unwrap();
        let mut run = json!({
            "id":"run-1", "execution_status":"completed", "validity":"current",
            "protocol_digest":deps.protocol_digest, "artifact_ref":"r1",
            "scientific_outcome":"supported", "tool_receipts":[receipt],
        });
        let outcome = |run: &Value| effective_outcome(run, Some(&protocol));
        assert_eq!(outcome(&run), "supported");
        let archived = run["tool_receipts"].take();
        run["tool_receipts"] = json!([]);
        run["receipt_history"] = json!({"head":"a".repeat(64),"count":1});
        let mut verified = reduce_scientific_receipts(
            archived.as_array().unwrap(),
            "supported",
            protocol.clone(),
            vec!["r1".into()],
            None,
        );
        verified["version"] = json!(1);
        verified["run_digest"] = json!(receipt_evidence_digest(&run).unwrap());
        let mut legacy = verified.clone();
        legacy.as_object_mut().unwrap().remove("audit_version");
        run["receipt_evidence"] = legacy;
        assert!(authoritative(&run));
        assert_eq!(outcome(&run), "inconclusive");
        let audit = manuscript_audit(std::slice::from_ref(&run), &[], None, Some(&protocol));
        assert!(audit["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["ok"] == false));
        for version in [8, 9] {
            run["receipt_evidence"]["audit_version"] = json!(version);
            assert!(authoritative(&run));
            assert_eq!(outcome(&run), "inconclusive");
        }
        assert_eq!(verified["audit_version"], AUDIT_VERSION);
        run["receipt_evidence"] = verified;
        assert_eq!(outcome(&run), "supported");
        run["receipt_evidence"]["audit_version"] = json!(AUDIT_VERSION + 1);
        assert!(!authoritative(&run));
    }

    #[test]
    fn audit_v9_replays_failed_wrapped_measurements_without_trusting_command_or_stderr() {
        let (protocol, _, good) = sample_protocol_and_observation(&[0.9, 0.91], &[0.7, 0.72], "r1");
        for (raw, expected) in [
            (
                "$ train\n{\"scientific_outcome\":\"refuted\"}\n[exit code: 1]",
                false,
            ),
            ("$ train\n{\"scientific_outcome\":\"refuted\"", false),
            (r#"ERROR: {"scientific_outcome":"refuted"}"#, false),
            (
                r#"MCP tool error: {"scientific_\u006futcome":"refuted"}"#,
                false,
            ),
            (r#"error: unknown option "scientific_outcome""#, true),
            (r#"[setup] unknown option "scientific_outcome""#, true),
            (r#"error: {"option":"scientific_outcome"}"#, true),
            (
                "$ train '{\"scientific_outcome\":null}'\nsetup failed\n[exit code: 1]",
                true,
            ),
            (
                "$ train\nsetup failed\n[stderr]\n{\"scientific_outcome\":null}\n[exit code: 1]",
                true,
            ),
        ] {
            let failed = json!({
                "tool":"run_command", "status":"error", "result_digest":"a".repeat(64),
                "result_excerpt":raw,
            });
            let report = reduce_scientific_receipts(
                &[failed, good.clone()],
                "supported",
                protocol.clone(),
                vec!["r1".into()],
                None,
            );
            assert_eq!(report["outcome_consistent"], expected, "{raw}");
            assert_eq!(report["observed_receipts"], 1);
        }
    }

    #[test]
    fn audit_v9_only_completed_executions_can_supply_support_or_references() {
        let (protocol, _, mut receipt) =
            sample_protocol_and_observation(&[0.9, 0.91], &[0.7, 0.72], "r1");
        for state in ["running", "queued", "failed"] {
            receipt["execution_observation"] = json!({"state":state});
            let mut reducer = ScientificReceiptReducer::new(protocol.clone(), vec![], true);
            reducer.observe(&receipt, None);
            assert_eq!(reducer.observed_receipts, 0);
            assert_eq!(reducer.reported_outcome(), "inconclusive");
            assert!(!reducer.verified_audit);
        }
    }

    #[test]
    fn audit_v9_raw_measurements_cannot_hide_exclusions_in_closed_objects() {
        let (protocol, mut payload, mut receipt) =
            sample_protocol_and_observation(&[0.9, 0.91], &[0.7, 0.72], "r1");
        payload["job"] = json!({"state":"completed","id":"job-1"});
        let reduce = |receipt: &Value| {
            reduce_scientific_receipts(
                std::slice::from_ref(receipt),
                "supported",
                protocol.clone(),
                vec!["r1".into()],
                None,
            )
        };
        receipt["result_excerpt"] = json!(payload.to_string());
        assert_eq!(reduce(&receipt)["outcome_consistent"], true);
        for (path, key, value) in [
            ("/samples", "failed_seeds", json!([2])),
            ("/comparison/method", "tuning_partition", json!("test")),
            ("/comparison/baseline", "extra_budget", json!(100)),
            ("/comparison", "excluded_baseline", json!("stronger")),
            ("", "excluded_runs", json!(1)),
        ] {
            let mut invalid = payload.clone();
            invalid["scientific_observations"]
                .pointer_mut(path)
                .unwrap()[key] = value;
            receipt["observation_excerpt"] = json!(invalid.to_string());
            let report = reduce(&receipt);
            assert_eq!(report["scientific_outcome"], "inconclusive", "{key}");
            assert_eq!(report["outcome_consistent"], false);
            for check in CHECKS {
                assert_eq!(report["checks"][check], false, "{key}");
            }
        }
    }

    #[test]
    fn numeric_protocol_cannot_silently_drop_an_unlabelled_measurement() {
        let (protocol, _, good) =
            sample_protocol_and_observation(&[0.90, 0.91], &[0.7, 0.72], "r1");
        let (_, mut observed, mut other) =
            sample_protocol_and_observation(&[0.7, 0.72], &[0.90, 0.91], "r2");
        observed
            .as_object_mut()
            .unwrap()
            .remove("scientific_outcome");
        other["result_excerpt"] = json!(observed.to_string());
        for pair in [[&good, &other], [&other, &good]] {
            let report = reduce_scientific_receipts(
                &pair.map(Clone::clone),
                "supported",
                protocol.clone(),
                vec!["r1".into(), "r2".into()],
                None,
            );
            assert_eq!(report["scientific_outcome"], "inconclusive");
            assert_eq!(report["outcome_consistent"], false);
            for check in CHECKS {
                assert_eq!(report["checks"][check], false);
            }
        }
    }

    #[test]
    fn reducer_accepts_consistent_observations_and_rejects_mismatched_outcomes() {
        let (protocol, _obs, receipt) =
            sample_protocol_and_observation(&[0.90, 0.92, 0.91], &[0.80, 0.81, 0.82], "art-1");
        let summary = reduce_scientific_receipts(
            std::slice::from_ref(&receipt),
            "supported",
            protocol.clone(),
            vec!["art-1".into()],
            None,
        );
        assert_eq!(summary["scientific_outcome"], "supported");
        assert_eq!(summary["outcome_consistent"], true);
        assert_eq!(summary["observed_receipts"], 1);
        assert_eq!(
            summary["verification_basis"],
            "reported_observation_consistency/v1"
        );
        for key in CHECKS {
            assert_eq!(summary["checks"][key], true, "check {key}");
        }

        // Claiming "refuted" when receipts measured "supported" is inconsistent
        let mismatch = reduce_scientific_receipts(
            std::slice::from_ref(&receipt),
            "refuted",
            protocol.clone(),
            vec!["art-1".into()],
            None,
        );
        assert_eq!(mismatch["outcome_consistent"], false);
        for key in CHECKS {
            assert_eq!(mismatch["checks"][key], false);
        }

        // Conflicting receipts (one supported, one refuted) yield inconclusive and inconsistent
        let (_p2, _o2, refuted_receipt) =
            sample_protocol_and_observation(&[0.70, 0.71, 0.69], &[0.85, 0.86, 0.84], "art-2");
        let conflict = reduce_scientific_receipts(
            &[receipt, refuted_receipt],
            "supported",
            protocol,
            vec!["art-1".into(), "art-2".into()],
            None,
        );
        assert_eq!(conflict["scientific_outcome"], "inconclusive");
        assert_eq!(conflict["outcome_consistent"], false);
        assert_eq!(conflict["observed_receipts"], 2);
    }

    #[test]
    fn reducer_handles_incomplete_observations_corrupt_marked_excerpts_and_receipt_refs() {
        let (protocol, obs, mut receipt) =
            sample_protocol_and_observation(&[0.91, 0.93, 0.92], &[0.80, 0.81, 0.80], "art-inline");
        receipt["observation_incomplete"] = json!(true);
        receipt["result_excerpt"] = json!("truncated");

        // Missing loaded original for incomplete observation invalidates reducer
        let mut r_missing =
            ScientificReceiptReducer::new(protocol.clone(), vec!["art-inline".into()], false);
        r_missing.observe(&receipt, None);
        assert!(!r_missing.outcome_valid());
        assert_eq!(r_missing.reported_outcome(), "inconclusive");
        assert!(!r_missing.consistent_with("supported"));

        // Supplying loaded original with receipt_refs=true verifies audit via receipt.artifact_ref
        let mut r_loaded = ScientificReceiptReducer::new(protocol.clone(), vec![], true);
        r_loaded.observe(&receipt, Some(&obs));
        assert!(r_loaded.outcome_valid());
        assert!(r_loaded.verified_audit);
        let snap = r_loaded.state_snapshot();
        assert_eq!(snap["reported_outcome"], "supported");
        assert_eq!(snap["observed_receipts"], 1);
        assert_eq!(snap["outcomes"], json!(["supported"]));

        // Corrupt JSON that contains the `"scientific_outcome"` marker must fail closed
        let corrupt = json!({
            "status": "done",
            "result_digest": "c".repeat(64),
            "result_excerpt": "{\"scientific_outcome\": \"supported\" broken"
        });
        let mut r_corrupt = ScientificReceiptReducer::new(protocol, vec![], false);
        r_corrupt.observe(&corrupt, None);
        assert!(!r_corrupt.valid_outcomes);
        assert!(!r_corrupt.valid_numeric);
        assert!(!r_corrupt.outcome_valid());
    }

    #[test]
    fn receipt_evidence_normalization_digest_determinism_and_binding() {
        let (protocol, _obs, receipt) =
            sample_protocol_and_observation(&[0.90, 0.92, 0.91], &[0.80, 0.81, 0.82], "art-1");
        let deps = dependency_digests(&json!({"protocol": protocol})).unwrap();
        let mut run = json!({
            "id": "run-1",
            "task_id": "exp-task-1",
            "execution_status": "completed",
            "scientific_outcome": "supported",
            "validity": "current",
            "protocol_digest": deps.protocol_digest,
            "artifact_ref": "art-1",
            "artifact_refs": ["art-1"],
            "tool_receipts": [receipt],
        });
        let dig1 = receipt_evidence_digest(&run).unwrap();
        let dig2 = receipt_evidence_digest(&run).unwrap();
        assert_eq!(dig1, dig2);
        assert!(is_hex64(&dig1));

        let evidence = json!({
            "version": 1,
            "run_digest": dig1,
            "scientific_outcome": "supported",
            "outcome_consistent": true,
            "observed_receipts": 1,
            "checks": {
                "validation_split": true,
                "baseline_fairness": true,
                "seeds": true,
                "uncertainty": true,
            },
            "verification_basis": "reported_observation_consistency/v1",
        });
        assert_eq!(normalize_receipt_evidence(&evidence).unwrap(), evidence);

        // Attaching receipt_evidence does not change receipt_evidence_digest
        run["receipt_evidence"] = evidence.clone();
        assert_eq!(receipt_evidence_digest(&run).unwrap(), dig1);
        assert_eq!(
            bound_receipt_evidence(&run, Some(&protocol)),
            Some(evidence.clone())
        );

        // Mutating run invalidates digest binding
        let mut tampered_run = run.clone();
        tampered_run["scientific_outcome"] = json!("refuted");
        assert_eq!(bound_receipt_evidence(&tampered_run, Some(&protocol)), None);

        // Mismatched protocol invalidates binding
        let mut other_proto = protocol.clone();
        other_proto["baseline"] = json!("OtherBaseline");
        assert_eq!(bound_receipt_evidence(&run, Some(&other_proto)), None);

        // Malformed receipt evidence variants rejected
        for bad in [
            json!({}),
            json!({
                "version": 2,
                "run_digest": dig1,
                "scientific_outcome": "supported",
                "outcome_consistent": true,
                "observed_receipts": 1,
                "checks": {"validation_split": true, "baseline_fairness": true, "seeds": true, "uncertainty": true},
                "verification_basis": "reported_observation_consistency/v1",
            }),
            json!({
                "version": 1,
                "run_digest": "short",
                "scientific_outcome": "supported",
                "outcome_consistent": true,
                "observed_receipts": 1,
                "checks": {"validation_split": true, "baseline_fairness": true, "seeds": true, "uncertainty": true},
                "verification_basis": "reported_observation_consistency/v1",
            }),
            json!({
                "version": 1,
                "run_digest": dig1,
                "scientific_outcome": "supported",
                "outcome_consistent": true,
                "observed_receipts": -1,
                "checks": {"validation_split": true, "baseline_fairness": true, "seeds": true, "uncertainty": true},
                "verification_basis": "reported_observation_consistency/v1",
            }),
        ] {
            let err = normalize_receipt_evidence(&bad).unwrap_err();
            assert_eq!(err.message, "Invalid Research complete receipt evidence");
        }
    }
}
