//! Pure-Rust progress/no-progress ledger and operation/result fingerprinting.
//!
//! Mirrors `lib/agent_core/progress_ledger.py` and `lib/agent_core/progress_evidence.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::CoreError;

const DEFAULT_MAX_EVIDENCE_IDS: usize = 2048;

/// Recursively sort object keys so serialization matches Python's `sort_keys=True`.
pub fn sort_json_keys(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let ordered: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, sort_json_keys(v))).collect();
            let mut out = Map::with_capacity(ordered.len());
            for (k, v) in ordered {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

/// Format JSON with Python's default separators `(", ", ": ")` and `sort_keys=True`
/// and `ensure_ascii=True` (matching Python `json.dumps(val, sort_keys=True)`).
pub fn python_json_dumps_ascii_spaced(val: &Value) -> String {
    let sorted = sort_json_keys(val);
    let mut out = String::new();
    write_py_json(&sorted, true, true, &mut out);
    out
}

/// Format JSON with Python's `ensure_ascii=False, sort_keys=True, separators=(',', ':')`.
pub fn python_json_dumps_utf8_compact(val: &Value) -> String {
    let sorted = sort_json_keys(val);
    let mut out = String::new();
    write_py_json(&sorted, false, false, &mut out);
    out
}

fn write_py_json(val: &Value, ensure_ascii: bool, spaced: bool, out: &mut String) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                // Match Python's json float formatting (e.g., 1.0 stays "1.0").
                let s = serde_json::to_string(&f).unwrap_or_else(|_| f.to_string());
                out.push_str(&s);
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_py_json_str(s, ensure_ascii, out),
        Value::Array(arr) => {
            out.push('[');
            let sep = if spaced { ", " } else { "," };
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                write_py_json(item, ensure_ascii, spaced, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let item_sep = if spaced { ", " } else { "," };
            let kv_sep = if spaced { ": " } else { ":" };
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_py_json_str(k, ensure_ascii, out);
                out.push_str(kv_sep);
                write_py_json(v, ensure_ascii, spaced, out);
            }
            out.push('}');
        }
    }
}

fn write_py_json_str(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if ensure_ascii && (c as u32) > 0x7f => {
                let code = c as u32;
                if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn normalized_call(call: &Map<String, Value>) -> Value {
    let function = call
        .get("function")
        .and_then(Value::as_object)
        .unwrap_or(call);
    let raw_args = function
        .get("arguments")
        .or_else(|| call.get("arguments"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let arguments = if let Value::String(s) = &raw_args {
        serde_json::from_str::<Value>(s).unwrap_or(raw_args)
    } else {
        raw_args
    };
    let name = function
        .get("name")
        .filter(|v| {
            !v.is_null() && **v != Value::String(String::new()) && **v != Value::Bool(false)
        })
        .or_else(|| {
            call.get("name").filter(|v| {
                !v.is_null() && **v != Value::String(String::new()) && **v != Value::Bool(false)
            })
        })
        .map(py_str_val)
        .unwrap_or_default();
    let mut out = Map::new();
    out.insert("name".into(), Value::String(name));
    out.insert("arguments".into(), arguments);
    Value::Object(out)
}

fn py_str_val(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn tool_calls_signature(tool_calls: &[Value]) -> String {
    let normalized: Vec<Value> = tool_calls
        .iter()
        .filter_map(Value::as_object)
        .map(normalized_call)
        .collect();
    let payload = python_json_dumps_utf8_compact(&Value::Array(normalized));
    sha256_hex(payload.as_bytes())
}

pub fn visible_result_evidence(result: &Value) -> String {
    let payload = python_json_dumps_utf8_compact(result);
    sha256_hex(payload.as_bytes())
}

pub fn tool_result_evidence(call: &Map<String, Value>, result: &Value) -> String {
    let arr = Value::Array(vec![normalized_call(call), result.clone()]);
    visible_result_evidence(&arr)
}

pub fn counted_result_evidence(counts: &Map<String, Value>) -> Vec<String> {
    let mut pairs: Vec<(&String, &Value)> = counts.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    pairs
        .into_iter()
        .map(|(digest, count)| format!("{}:{digest}", py_str_val(count)))
        .collect()
}

/// Compute `nonretryable_failure_signature` given pre-resolved `code`, `call`,
/// optional `batch_field`, normalized `arguments`, and optional `payload`.
pub fn compute_nonretryable_failure_signature(
    code: &str,
    fn_name: Option<&Value>,
    arguments: &Value,
    batch_field: Option<&str>,
    payload: Option<&Value>,
) -> Option<String> {
    if code.is_empty() {
        return None;
    }
    let name_str = fn_name.and_then(Value::as_str).unwrap_or("");
    let mut eff_args = if let Some(s) = arguments.as_str() {
        serde_json::from_str::<Value>(s).unwrap_or_else(|_| arguments.clone())
    } else {
        arguments.clone()
    };
    let mut failure_codes: Option<Vec<Value>> = None;

    if code == "tool_batch_failed" {
        if let Some(bf) = batch_field {
            let batch_len = eff_args
                .as_object()
                .and_then(|o| o.get(bf))
                .and_then(Value::as_array)
                .map(Vec::len)?;
            let items = payload
                .and_then(Value::as_object)
                .and_then(|p| p.get("items"))
                .and_then(Value::as_array)?;
            let first = items.first()?.as_object()?;
            let carrier = if first.contains_key("failureCodes") {
                first
            } else {
                first
                    .get("items")
                    .and_then(Value::as_array)
                    .and_then(|nested| nested.first())
                    .and_then(Value::as_object)?
            };
            let fc: Vec<Value> = if carrier.contains_key("failureCodes") {
                carrier.get("failureCodes")?.as_array()?.clone()
            } else {
                // Sparse model projections keep each child error, not the
                // synthetic failureCodes carrier. Derive the same stable
                // signature from the child codes in input order.
                let mut codes = Vec::with_capacity(items.len());
                for item in items {
                    let code = item
                        .get("error")
                        .and_then(Value::as_object)
                        .and_then(|e| e.get("code"))
                        .and_then(Value::as_str)
                        .or_else(|| item.get("code").and_then(Value::as_str))?;
                    codes.push(Value::String(code.to_owned()));
                }
                codes
            };
            if fc.is_empty() || fc.len() != batch_len {
                return None;
            }
            for item in &fc {
                let s = item.as_str()?;
                if s.trim() != s || s.is_empty() || s.chars().count() > 96 {
                    return None;
                }
            }
            failure_codes = Some(fc);
            if name_str == "execute" || name_str == "execute_tools" {
                if let Some(obj) = eff_args.as_object_mut() {
                    if let Some(calls) = obj.get("calls").and_then(Value::as_array) {
                        let stripped: Vec<Value> = calls
                            .iter()
                            .map(|child| {
                                if let Some(co) = child.as_object() {
                                    let mut next = Map::new();
                                    for (k, v) in co {
                                        if k != "call_id" {
                                            next.insert(k.clone(), v.clone());
                                        }
                                    }
                                    Value::Object(next)
                                } else {
                                    child.clone()
                                }
                            })
                            .collect();
                        obj.insert("calls".into(), Value::Array(stripped));
                    }
                }
            }
        }
    }

    let mut identity = vec![fn_name.cloned().unwrap_or(Value::Null), eff_args];
    if let Some(fc) = failure_codes {
        identity.push(Value::Array(fc));
    }
    let operation = python_json_dumps_ascii_spaced(&Value::Array(identity));
    let digest = sha256_hex(operation.as_bytes());
    Some(format!("{code}:{}", &digest[..16]))
}

/// Extended entry point for `progress_nonretryable_failure_signature` that also
/// evaluates `execution_status` gating and parses JSON-string payloads directly in Rust.
pub fn evaluate_nonretryable_failure_signature(p: &Map<String, Value>) -> Option<String> {
    if let Some(exec_status) = p.get("execution_status").and_then(Value::as_str) {
        if let Some(allowed) = p.get("failed_statuses").and_then(Value::as_array) {
            if !allowed.iter().any(|v| v.as_str() == Some(exec_status)) {
                return None;
            }
        }
    }
    let code = p.get("code").and_then(Value::as_str).unwrap_or("");
    if code.is_empty() {
        return None;
    }
    let fn_name = p.get("fn_name");
    let arguments = p.get("arguments").unwrap_or(&Value::Null);
    let batch_field = p.get("batch_field").and_then(Value::as_str);
    let parsed_payload: Option<Value> = match p.get("payload") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
        Some(other) => Some(other.clone()),
    };
    compute_nonretryable_failure_signature(
        code,
        fn_name,
        arguments,
        batch_field,
        parsed_payload.as_ref(),
    )
}

// ── ProgressLedgerV2 ─────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressLedgerState {
    pub maximum_evidence_ids: usize,
    pub last_call_signature: String,
    pub last_world_version: String,
    pub last_evidence_signature: String,
    pub no_progress_streak: usize,
    pub observed_evidence_ids: BTreeSet<String>,
    pub last_nonretryable_failure_signature: String,
    pub nonretryable_failure_streak: usize,
}

impl Default for ProgressLedgerState {
    fn default() -> Self {
        Self {
            maximum_evidence_ids: DEFAULT_MAX_EVIDENCE_IDS,
            last_call_signature: String::new(),
            last_world_version: String::new(),
            last_evidence_signature: String::new(),
            no_progress_streak: 0,
            observed_evidence_ids: BTreeSet::new(),
            last_nonretryable_failure_signature: String::new(),
            nonretryable_failure_streak: 0,
        }
    }
}

fn is_valid_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn as_exact_nonneg_int(val: &Value) -> Option<usize> {
    if val.is_boolean() {
        return None;
    }
    let n = val.as_u64()?;
    usize::try_from(n).ok()
}

impl ProgressLedgerState {
    pub fn snapshot(&self) -> Value {
        let ids: Vec<&String> = self.observed_evidence_ids.iter().collect();
        json!({
            "schema_version": 1,
            "maximum_evidence_ids": self.maximum_evidence_ids,
            "last_call_signature": self.last_call_signature,
            "last_world_version": self.last_world_version,
            "last_evidence_signature": self.last_evidence_signature,
            "no_progress_streak": self.no_progress_streak,
            "observed_evidence_ids": ids,
            "last_nonretryable_failure_signature": self.last_nonretryable_failure_signature,
            "nonretryable_failure_streak": self.nonretryable_failure_streak,
        })
    }

    pub fn from_snapshot(val: &Value) -> Result<Self, CoreError> {
        let Some(obj) = val.as_object() else {
            return Err(CoreError::value(
                "Incomplete or unsupported progress ledger checkpoint",
            ));
        };
        const EXPECTED_KEYS: &[&str] = &[
            "schema_version",
            "maximum_evidence_ids",
            "last_call_signature",
            "last_world_version",
            "last_evidence_signature",
            "no_progress_streak",
            "observed_evidence_ids",
            "last_nonretryable_failure_signature",
            "nonretryable_failure_streak",
        ];
        if obj.len() != EXPECTED_KEYS.len() || !EXPECTED_KEYS.iter().all(|k| obj.contains_key(*k)) {
            return Err(CoreError::value(
                "Incomplete or unsupported progress ledger checkpoint",
            ));
        }
        let sv = obj.get("schema_version").and_then(as_exact_nonneg_int);
        if sv != Some(1) {
            return Err(CoreError::value(
                "Incomplete or unsupported progress ledger checkpoint",
            ));
        }
        let max_ids = obj
            .get("maximum_evidence_ids")
            .and_then(as_exact_nonneg_int)
            .ok_or_else(|| CoreError::value("Invalid progress ledger checkpoint counter"))?;
        let no_prog = obj
            .get("no_progress_streak")
            .and_then(as_exact_nonneg_int)
            .ok_or_else(|| CoreError::value("Invalid progress ledger checkpoint counter"))?;
        let nonretry = obj
            .get("nonretryable_failure_streak")
            .and_then(as_exact_nonneg_int)
            .ok_or_else(|| CoreError::value("Invalid progress ledger checkpoint counter"))?;

        if max_ids != DEFAULT_MAX_EVIDENCE_IDS {
            return Err(CoreError::value(
                "Progress ledger checkpoint changes evidence capacity",
            ));
        }

        let check_sig = |key: &str| -> Result<String, CoreError> {
            let s = obj
                .get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| CoreError::value("Invalid progress ledger checkpoint signature"))?;
            if !s.is_empty() && !is_valid_hex64(s) {
                return Err(CoreError::value(
                    "Invalid progress ledger checkpoint signature",
                ));
            }
            Ok(s.to_owned())
        };
        let last_call = check_sig("last_call_signature")?;
        let last_ev = check_sig("last_evidence_signature")?;
        let last_fail = check_sig("last_nonretryable_failure_signature")?;

        let last_world = obj
            .get("last_world_version")
            .and_then(Value::as_str)
            .ok_or_else(|| CoreError::value("Invalid progress ledger checkpoint evidence"))?
            .to_owned();
        let ev_arr = obj
            .get("observed_evidence_ids")
            .and_then(Value::as_array)
            .ok_or_else(|| CoreError::value("Invalid progress ledger checkpoint evidence"))?;
        if ev_arr.len() > max_ids {
            return Err(CoreError::value(
                "Invalid progress ledger checkpoint evidence",
            ));
        }
        let mut observed = BTreeSet::new();
        for item in ev_arr {
            let s = item
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CoreError::value("Invalid progress ledger checkpoint evidence"))?;
            if !observed.insert(s.to_owned()) {
                return Err(CoreError::value(
                    "Invalid progress ledger checkpoint evidence",
                ));
            }
        }
        if (no_prog > 0 && (last_call.is_empty() || last_ev.is_empty()))
            || (nonretry > 0 && last_fail.is_empty())
        {
            return Err(CoreError::value(
                "Progress ledger checkpoint streak has no signature",
            ));
        }
        Ok(Self {
            maximum_evidence_ids: max_ids,
            last_call_signature: last_call,
            last_world_version: last_world,
            last_evidence_signature: last_ev,
            no_progress_streak: no_prog,
            observed_evidence_ids: observed,
            last_nonretryable_failure_signature: last_fail,
            nonretryable_failure_streak: nonretry,
        })
    }

    pub fn from_live_fields(val: &Value) -> Result<Self, CoreError> {
        let obj = val
            .as_object()
            .ok_or_else(|| CoreError::value("progress ledger state must be an object"))?;
        let max_ids = obj
            .get("maximum_evidence_ids")
            .and_then(as_exact_nonneg_int)
            .unwrap_or(DEFAULT_MAX_EVIDENCE_IDS);
        let observed: BTreeSet<String> = obj
            .get("observed_evidence_ids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            maximum_evidence_ids: max_ids,
            last_call_signature: obj
                .get("last_call_signature")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            last_world_version: obj
                .get("last_world_version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            last_evidence_signature: obj
                .get("last_evidence_signature")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            no_progress_streak: obj
                .get("no_progress_streak")
                .and_then(as_exact_nonneg_int)
                .unwrap_or(0),
            observed_evidence_ids: observed,
            last_nonretryable_failure_signature: obj
                .get("last_nonretryable_failure_signature")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            nonretryable_failure_streak: obj
                .get("nonretryable_failure_streak")
                .and_then(as_exact_nonneg_int)
                .unwrap_or(0),
        })
    }

    pub fn observe(
        &mut self,
        tool_calls: &[Value],
        world_version: &str,
        evidence_ids: &[String],
        verification: &str,
        evidence_complete: bool,
    ) -> Value {
        let signature = tool_calls_signature(tool_calls);
        let incoming: BTreeSet<String> = evidence_ids
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        let new_evidence: Vec<String> = incoming
            .difference(&self.observed_evidence_ids)
            .cloned()
            .collect();
        let evidence_signature = if evidence_complete {
            let sorted_arr: Vec<Value> = incoming.iter().cloned().map(Value::String).collect();
            let payload = python_json_dumps_utf8_compact(&Value::Array(sorted_arr));
            sha256_hex(payload.as_bytes())
        } else {
            String::new()
        };
        let verified = matches!(
            verification.to_lowercase().as_str(),
            "passed" | "success" | "verified" | "ok"
        );
        let same_calls = !signature.is_empty() && signature == self.last_call_signature;
        let same_world = world_version == self.last_world_version;
        let same_evidence = evidence_complete && evidence_signature == self.last_evidence_signature;
        let stalled = same_calls && same_world && same_evidence && !verified;
        self.no_progress_streak = if stalled {
            self.no_progress_streak + 1
        } else {
            0
        };
        self.last_call_signature = signature.clone();
        self.last_world_version = world_version.to_owned();
        self.last_evidence_signature = evidence_signature;
        if !new_evidence.is_empty() {
            for id in &new_evidence {
                self.observed_evidence_ids.insert(id.clone());
            }
            if self.observed_evidence_ids.len() > self.maximum_evidence_ids {
                let excess = self.observed_evidence_ids.len() - self.maximum_evidence_ids;
                let kept: BTreeSet<String> = self
                    .observed_evidence_ids
                    .iter()
                    .skip(excess)
                    .cloned()
                    .collect();
                self.observed_evidence_ids = kept;
            }
        }
        let reason = if verified {
            "verification_passed"
        } else if !evidence_complete {
            "evidence_unavailable"
        } else if !same_evidence {
            "visible_result_changed"
        } else if !same_world {
            "world_changed"
        } else if !same_calls {
            "calls_changed"
        } else {
            "same_calls_world_visible_result"
        };
        json!({
            "contractVersion": "tofu.progress-ledger/v2",
            "progress": !stalled,
            "reason": reason,
            "noProgressStreak": self.no_progress_streak,
            "newEvidenceIds": new_evidence,
            "evidenceComplete": evidence_complete,
            "worldVersion": world_version,
            "callSignature": &signature[..signature.len().min(24)],
        })
    }

    pub fn observe_nonretryable_failures(&mut self, failure_signatures: &[String]) -> Value {
        let normalized_set: BTreeSet<String> = failure_signatures
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let signature = if normalized_set.is_empty() {
            String::new()
        } else {
            let arr: Vec<Value> = normalized_set.into_iter().map(Value::String).collect();
            let payload = python_json_dumps_utf8_compact(&Value::Array(arr));
            sha256_hex(payload.as_bytes())
        };
        let same_failure =
            !signature.is_empty() && signature == self.last_nonretryable_failure_signature;
        if signature.is_empty() {
            self.nonretryable_failure_streak = 0;
        } else if same_failure {
            self.nonretryable_failure_streak += 1;
        } else {
            self.nonretryable_failure_streak = 1;
        }
        self.last_nonretryable_failure_signature = signature.clone();
        let reason = if signature.is_empty() {
            "round_not_terminal_failure"
        } else if same_failure {
            "same_nonretryable_failure"
        } else {
            "nonretryable_failure_changed"
        };
        json!({
            "contractVersion": "tofu.progress-ledger/v2",
            "progress": signature.is_empty(),
            "reason": reason,
            "nonretryableFailureStreak": self.nonretryable_failure_streak,
            "failureSignature": &signature[..signature.len().min(24)],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_ledger_detects_stall_and_roundtrips_snapshot() {
        let mut ledger = ProgressLedgerState::default();
        let calls =
            vec![json!({"function": {"name": "read_files", "arguments": "{\"path\":\"a\"}"}})];
        let r1 = ledger.observe(&calls, "v1", &["ev1".into()], "", true);
        assert_eq!(r1["progress"], json!(true));
        let r2 = ledger.observe(&calls, "v1", &["ev1".into()], "", true);
        assert_eq!(r2["progress"], json!(false));
        assert_eq!(r2["noProgressStreak"], json!(1));

        let snap = ledger.snapshot();
        let restored = ProgressLedgerState::from_snapshot(&snap).unwrap();
        assert_eq!(restored, ledger);
    }

    #[test]
    fn progress_ledger_rejects_streak_without_signature() {
        let mut snap = ProgressLedgerState::default().snapshot();
        snap["no_progress_streak"] = json!(2);
        assert!(ProgressLedgerState::from_snapshot(&snap).is_err());
    }
}
