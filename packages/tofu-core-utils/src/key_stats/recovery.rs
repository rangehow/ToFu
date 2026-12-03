//! Quota recovery admission, billing-stop evidence extraction, and probe-flight key derivation.

use std::fmt::Write as _;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::CoreUtilsResult;

use super::enable::{credential_auto_disabled, has_explicit_false_override};
use super::model::{clone_map_or_empty, f64_eq, is_truthy, json_semantic_eq};

#[derive(Debug, Clone)]
pub struct BillingStopSpec {
    pub model: String,
    pub receipt_kind: String, // "managed" | "legacy"
    pub receipt: Option<String>,
    pub legacy: Value,
    pub retry_at: f64,
    pub provider_named: bool,
    pub step: u64,
}

impl BillingStopSpec {
    pub fn to_value(&self) -> Value {
        json!({
            "model": self.model,
            "receipt_kind": self.receipt_kind,
            "receipt": self.receipt,
            "legacy": self.legacy,
            "retry_at": self.retry_at,
            "provider_named": self.provider_named,
            "step": self.step,
        })
    }

    pub fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let model = obj.get("model").and_then(Value::as_str)?.to_string();
        let receipt_kind = obj
            .get("receipt_kind")
            .and_then(Value::as_str)
            .unwrap_or("legacy")
            .to_string();
        let receipt = obj.get("receipt").and_then(Value::as_str).map(String::from);
        let legacy = obj.get("legacy").cloned().unwrap_or(Value::Null);
        let retry_at = obj.get("retry_at").and_then(Value::as_f64).unwrap_or(0.0);
        let provider_named = is_truthy(obj.get("provider_named"));
        let step = obj.get("step").and_then(Value::as_u64).unwrap_or(0);
        Some(Self {
            model,
            receipt_kind,
            receipt,
            legacy,
            retry_at,
            provider_named,
            step,
        })
    }

    pub fn matches(&self, other: &Self) -> bool {
        if self.model != other.model
            || self.receipt_kind != other.receipt_kind
            || !f64_eq(self.retry_at, other.retry_at)
            || self.provider_named != other.provider_named
            || self.step != other.step
        {
            return false;
        }
        if self.receipt_kind == "managed" {
            self.receipt == other.receipt
        } else {
            json_semantic_eq(&self.legacy, &other.legacy)
        }
    }
}

fn parse_managed_stop(evidence: &Map<String, Value>, model: &str) -> Option<BillingStopSpec> {
    let receipt = evidence.get("receipt").and_then(Value::as_str)?;
    let retry_at = match evidence.get("retry_at") {
        None => Some(0.0),
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(_) => None,
    }?;
    let step = match evidence.get("step") {
        None => Some(0u64),
        Some(Value::Number(n)) => n.as_u64(),
        Some(_) => None,
    }?;
    Some(BillingStopSpec {
        model: model.to_string(),
        receipt_kind: "managed".into(),
        receipt: Some(receipt.to_string()),
        legacy: Value::Null,
        retry_at,
        provider_named: is_truthy(evidence.get("provider_named")),
        step,
    })
}

pub fn extract_stop(entry: Option<&Map<String, Value>>, model: &str) -> Option<BillingStopSpec> {
    let entry = entry?;
    let legacy = if !model.is_empty() {
        let models = entry.get("exhausted_models").and_then(Value::as_object)?;
        models.get(model)?.clone()
    } else if is_truthy(entry.get("exhausted")) {
        entry.get("exhausted_at").cloned().unwrap_or(Value::Null)
    } else {
        return None;
    };

    if let Some(managed) = entry
        .get("quota_recovery")
        .and_then(Value::as_object)
        .and_then(|holds| holds.get(model))
        .and_then(Value::as_object)
        .and_then(|evidence| parse_managed_stop(evidence, model))
    {
        return Some(managed);
    }

    Some(BillingStopSpec {
        model: model.to_string(),
        receipt_kind: "legacy".into(),
        receipt: None,
        legacy,
        retry_at: 0.0,
        provider_named: false,
        step: 0,
    })
}

pub fn recovery_admission_op(payload: &Value) -> CoreUtilsResult<Value> {
    let pk = payload.get("pk").and_then(Value::as_str).unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let entry = payload.get("entry").and_then(Value::as_object);
    let empty_map = Map::new();
    let overrides = payload
        .get("overrides")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let allowed = !has_explicit_false_override(pk, overrides)
        && (overrides.get(pk) == Some(&Value::Bool(true)) || !credential_auto_disabled(entry));

    let mut stops = Vec::new();
    if let Some(key_stop) = extract_stop(entry, "") {
        stops.push(key_stop.to_value());
    }
    if let Some(model_stop) = (!model.is_empty())
        .then(|| extract_stop(entry, model))
        .flatten()
    {
        stops.push(model_stop.to_value());
    }

    Ok(json!({
        "allowed": allowed,
        "stops": stops,
    }))
}

pub fn apply_finish_billing_probe(
    stats: &mut Map<String, Value>,
    overrides: &Map<String, Value>,
    pk: &str,
    stops_val: &[Value],
) {
    if overrides.get(pk) == Some(&Value::Bool(false)) {
        return;
    }
    let Some(entry) = stats.get_mut(pk).and_then(Value::as_object_mut) else {
        return;
    };
    for raw_stop in stops_val {
        let Some(stop) = BillingStopSpec::from_value(raw_stop) else {
            continue;
        };
        if !stop.model.is_empty() && stop.receipt_kind != "managed" {
            continue;
        }
        let current = extract_stop(Some(entry), &stop.model);
        if !current.as_ref().is_some_and(|c| c.matches(&stop)) {
            continue;
        }
        if !stop.model.is_empty() {
            let mut models = clone_map_or_empty(entry.get("exhausted_models"));
            models.shift_remove(&stop.model);
            entry.insert("exhausted_models".into(), Value::Object(models));
        } else {
            entry.insert("exhausted".into(), Value::Bool(false));
            entry.insert("exhausted_at".into(), Value::Null);
            entry.insert("probe_due".into(), Value::Bool(false));
        }
        let mut recovery = clone_map_or_empty(entry.get("quota_recovery"));
        recovery.shift_remove(&stop.model);
        entry.insert("quota_recovery".into(), Value::Object(recovery));
    }
}

/// Serialize a JSON value identically to Python `json.dumps(v, ensure_ascii=True, separators=(',', ':'))`.
pub fn to_ascii_compact_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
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
                        let _ = write!(out, "\\u{:04x}", c as u32);
                    }
                    c if (c as u32) < 0x80 => out.push(c),
                    c => {
                        let code = c as u32;
                        if code <= 0xffff {
                            let _ = write!(out, "\\u{code:04x}");
                        } else {
                            let u = code - 0x10000;
                            let hi = 0xd800 + (u >> 10);
                            let lo = 0xdc00 + (u & 0x3ff);
                            let _ = write!(out, "\\u{hi:04x}\\u{lo:04x}");
                        }
                    }
                }
            }
            out.push('"');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                to_ascii_compact_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                to_ascii_compact_json(&Value::String(k.clone()), out);
                out.push(':');
                to_ascii_compact_json(v, out);
            }
            out.push('}');
        }
    }
}

pub fn probe_flight_key_op(payload: &Value) -> CoreUtilsResult<Value> {
    let identity = payload.get("identity").unwrap_or(&Value::Null);
    let mut scope = String::new();
    to_ascii_compact_json(identity, &mut scope);
    let digest = Sha256::digest(scope.as_bytes());
    let hex_digest = hex::encode(digest);
    Ok(Value::String(hex_digest[..24].to_string()))
}
