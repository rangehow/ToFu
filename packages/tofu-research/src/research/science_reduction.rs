//! Stream complete reported scientific receipts without retaining payload history
//! (ports `packages/tofu-research/src/research`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{as_exact_i64, canonical_digest, is_hex64};
use crate::research::observation_audit::{decode_observation_json, verify_observations, CHECKS};
use crate::research::program::{dependency_digests, normalize_run_evidence};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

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

    /// Observe one receipt; `loaded_original` supplies the resolved original payload
    /// when `receipt.observation_incomplete` is true (fetched via Python `original_loader` if any).
    pub fn observe(&mut self, receipt: &Value, loaded_original: Option<&Value>) {
        let Some(robj) = receipt.as_object() else {
            return;
        };
        let status = robj.get("status").and_then(Value::as_str).unwrap_or("");
        let rdig = robj
            .get("result_digest")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status != "done" || rdig.is_empty() {
            return;
        }
        self.observed_receipts += 1;

        let raw = robj
            .get("observation_excerpt")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| robj.get("result_excerpt").and_then(Value::as_str))
            .unwrap_or("");
        let marked =
            raw.contains("\"scientific_observations\"") || raw.contains("\"scientific_outcome\"");

        let payload: Value =
            if robj.get("observation_incomplete").and_then(Value::as_bool) == Some(true) {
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
        let needs_numeric = explicit && self.numeric_rule;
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
    let expected_keys: HashSet<&str> = [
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
