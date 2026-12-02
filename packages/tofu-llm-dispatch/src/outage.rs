//! Outage routing, route attempt lineage tracing, credential/endpoint/route holds,
//! stream hygiene classification, and upstream rate-limit budget validation.
//!
//! Pure-Rust authority for:
//!   - `lib/llm_dispatch/_route_trace.py`
//!   - `lib/llm_dispatch/_route_unavailable.py`
//!   - `lib/llm_dispatch/_endpoint_outage.py`
//!   - `lib/llm_dispatch/_credential_outage.py`
//!   - `lib/llm_dispatch/_api_hygiene.py`
//!   - `lib/llm_dispatch/_api_budget.py`

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::retry_i18n::ROUTE_UNAVAILABLE_REASON_PREFIX;
use crate::url::network_endpoint;

pub const ROUTE_UNAVAILABLE_BACKOFF_S: [f64; 6] = [2.0, 5.0, 10.0, 20.0, 30.0, 60.0];
pub const CREDENTIAL_DELIVERY_ANOMALY_MAX_ATTEMPTS: i64 = 4;
pub const MAX_ROUTE_SNAPSHOT_BYTES_DEFAULT: usize = 8192;

pub fn backoff_delay(count: usize) -> f64 {
    let idx = count.min(ROUTE_UNAVAILABLE_BACKOFF_S.len() - 1);
    ROUTE_UNAVAILABLE_BACKOFF_S[idx]
}

pub fn route_unavailable_reason(gateway_message: &str, error_str: &str) -> String {
    let message = if !gateway_message.is_empty() {
        gateway_message.to_owned()
    } else {
        error_str.chars().take(160).collect()
    };
    format!("{ROUTE_UNAVAILABLE_REASON_PREFIX}{message}")
}

// ── RouteAttemptTrace ──

#[derive(Clone, Debug, Default)]
pub struct RouteAttemptTraceState {
    pub snapshot: Value,
    pub transitions: Vec<Value>,
    pub pending_cause: String,
}

impl RouteAttemptTraceState {
    pub fn new() -> Self {
        Self {
            snapshot: Value::Object(Map::new()),
            transitions: Vec::new(),
            pending_cause: String::new(),
        }
    }

    pub fn note_cause(&mut self, cause: &str) {
        let truncated: String = cause.chars().take(120).collect();
        if !truncated.is_empty() {
            self.pending_cause = truncated;
        }
    }

    pub fn start(&mut self, template: Option<&Value>, now_epoch: f64, max_bytes: usize) -> Value {
        let Some(tpl) = template.and_then(Value::as_object) else {
            self.snapshot = Value::Object(Map::new());
            self.transitions.clear();
            return self.snapshot.clone();
        };
        if tpl.is_empty() {
            self.snapshot = Value::Object(Map::new());
            self.transitions.clear();
            return self.snapshot.clone();
        }
        let has_required = ["provider_id", "offering_id", "deployment_id"]
            .iter()
            .all(|k| {
                tpl.get(*k)
                    .map(|v| match v {
                        Value::Null => false,
                        Value::String(s) => !s.is_empty(),
                        Value::Bool(b) => *b,
                        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                        Value::Array(a) => !a.is_empty(),
                        Value::Object(o) => !o.is_empty(),
                    })
                    .unwrap_or(false)
            });
        if !has_required {
            self.snapshot = Value::Object(Map::new());
            self.transitions.clear();
            return self.snapshot.clone();
        }

        let mut current = tpl.clone();
        let target = json!({
            "provider_id": current["provider_id"],
            "offering_id": current["offering_id"],
            "deployment_id": current["deployment_id"],
        });
        let prev_obj = self.snapshot.as_object().filter(|o| !o.is_empty());
        let source = prev_obj.map(|p| {
            json!({
                "provider_id": p.get("provider_id").cloned().unwrap_or(Value::Null),
                "offering_id": p.get("offering_id").cloned().unwrap_or(Value::Null),
                "deployment_id": p.get("deployment_id").cloned().unwrap_or(Value::Null),
            })
        });

        if source.as_ref() != Some(&target) {
            let cross_model =
                prev_obj.is_some_and(|p| p.get("actual_model") != current.get("actual_model"));
            let mut transition = Map::new();
            let kind = if source.is_none() {
                "initial"
            } else if cross_model {
                "model_fallback"
            } else {
                "provider_failover"
            };
            let reason = if source.is_none() {
                "computed_v2_route"
            } else if cross_model {
                "compatible_model_fallback"
            } else {
                "provider_or_deployment_failover"
            };
            transition.insert("kind".into(), json!(kind));
            transition.insert("from".into(), source.clone().unwrap_or(Value::Null));
            transition.insert("to".into(), target);
            transition.insert("reason".into(), json!(reason));
            if source.is_some() && !self.pending_cause.is_empty() {
                transition.insert("cause".into(), json!(self.pending_cause));
            }
            self.pending_cause.clear();
            self.transitions.push(Value::Object(transition));
            if self.transitions.len() > 32 {
                let start = self.transitions.len() - 32;
                self.transitions = self.transitions.split_off(start);
            }
        }

        current.insert("transitions".into(), Value::Array(self.transitions.clone()));
        current.insert("recorded_at".into(), json!(now_epoch));

        let mut cur_val = Value::Object(current);
        loop {
            // Python `json.dumps` uses `, ` and `: ` separators; use a slightly generous
            // check against compact vs Python spacing — actually compute exact Python-style length
            // or standard serde_json length. To match Python's `json.dumps` byte count accurately,
            // format with Python's `(", ", ": ")` spacing helper when checking the bound!
            let byte_len = python_json_byte_len(&cur_val);
            if byte_len <= max_bytes {
                break;
            }
            let Some(obj) = cur_val.as_object_mut() else {
                break;
            };
            let trimmed_trans = obj
                .get_mut("transitions")
                .and_then(Value::as_array_mut)
                .is_some_and(|arr| {
                    if !arr.is_empty() {
                        arr.remove(0);
                        true
                    } else {
                        false
                    }
                });
            if trimmed_trans {
                continue;
            }
            let trimmed_deg = obj
                .get_mut("degradation_reasons")
                .and_then(Value::as_array_mut)
                .is_some_and(|arr| arr.pop().is_some());
            if trimmed_deg {
                continue;
            }
            cur_val = Value::Object(Map::new());
            break;
        }

        self.transitions = cur_val
            .get("transitions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.snapshot = cur_val;
        self.snapshot.clone()
    }
}

/// Exact UTF-8 byte length matching Python `len(json.dumps(v, ensure_ascii=False).encode())`.
pub fn python_json_byte_len(v: &Value) -> usize {
    match v {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(_) => serde_json::to_string(v).map(|s| s.len()).unwrap_or(2),
        Value::Array(arr) => {
            if arr.is_empty() {
                2
            } else {
                2 + arr.iter().map(python_json_byte_len).sum::<usize>() + 2 * (arr.len() - 1)
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                2
            } else {
                let mut total = 2 + 2 * (map.len() - 1);
                for (k, val) in map {
                    total += serde_json::to_string(k).map(|s| s.len()).unwrap_or(2);
                    total += 2; // ": "
                    total += python_json_byte_len(val);
                }
                total
            }
        }
    }
}

// ── Credential-source sharing ──

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CredentialSlotInfo {
    pub key_name: String,
    #[serde(default)]
    pub oauth: String,
    #[serde(default)]
    pub bound_account_id: String,
    #[serde(default)]
    pub route_credential_id: String,
    #[serde(default)]
    pub routing_owner_user_id: i64,
    #[serde(default)]
    pub routing_tenant_id: String,
}

pub fn shares_credential_source(slot: &CredentialSlotInfo, failed: &CredentialSlotInfo) -> bool {
    if slot.key_name == failed.key_name {
        return true;
    }
    if !failed.oauth.is_empty() && slot.oauth == failed.oauth {
        if !failed.bound_account_id.is_empty() && !slot.bound_account_id.is_empty() {
            return failed.bound_account_id == slot.bound_account_id
                && slot.routing_owner_user_id == failed.routing_owner_user_id
                && slot.routing_tenant_id == failed.routing_tenant_id;
        }
        if !failed.bound_account_id.is_empty() || !slot.bound_account_id.is_empty() {
            return false;
        }
    }
    if !failed.route_credential_id.is_empty()
        && slot.route_credential_id == failed.route_credential_id
        && slot.routing_owner_user_id == failed.routing_owner_user_id
        && slot.routing_tenant_id == failed.routing_tenant_id
    {
        return true;
    }
    !failed.oauth.is_empty() && slot.oauth == failed.oauth
}

/// Given failed slot + pool of candidate slots, return excluded key_names,
/// learned subscription account targets, and learned credential targets.
pub fn compute_credential_outage_impact(
    failed: &CredentialSlotInfo,
    pool: &[CredentialSlotInfo],
    owner: Option<i64>,
) -> Value {
    let mut keys = BTreeSet::new();
    keys.insert(failed.key_name.clone());
    let mut matching: Vec<&CredentialSlotInfo> = vec![failed];
    for cand in pool {
        if shares_credential_source(cand, failed) {
            keys.insert(cand.key_name.clone());
            matching.push(cand);
        }
    }

    let mut learned_accounts: BTreeSet<(i64, String, String, String)> = BTreeSet::new();
    let mut learned_credentials: BTreeSet<(i64, String, String)> = BTreeSet::new();
    if let Some(owner_id) = owner {
        for cand in matching {
            if cand.routing_owner_user_id != owner_id {
                continue;
            }
            if !cand.bound_account_id.is_empty() {
                learned_accounts.insert((
                    owner_id,
                    cand.routing_tenant_id.clone(),
                    cand.bound_account_id.clone(),
                    cand.oauth.clone(),
                ));
            } else if !cand.route_credential_id.is_empty() {
                learned_credentials.insert((
                    owner_id,
                    cand.routing_tenant_id.clone(),
                    cand.route_credential_id.clone(),
                ));
            }
        }
    }

    json!({
        "keys": keys.into_iter().collect::<Vec<_>>(),
        "learned_accounts": learned_accounts.into_iter().map(|(o, t, a, p)| json!([o, t, a, p])).collect::<Vec<_>>(),
        "learned_credentials": learned_credentials.into_iter().map(|(o, t, c)| json!([o, t, c])).collect::<Vec<_>>(),
    })
}

// ── Route unavailable & endpoint outage pair matching ──

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RouteSlotRef {
    pub key_name: String,
    pub model: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub routing_provider_id: String,
    #[serde(default)]
    pub base_url: String,
}

pub fn route_identity(slot: &RouteSlotRef) -> (String, String, String) {
    let prov = if !slot.routing_provider_id.is_empty() {
        slot.routing_provider_id.clone()
    } else {
        slot.provider_id.clone()
    };
    (prov, slot.base_url.clone(), slot.model.clone())
}

pub fn matching_route_pairs(slot: &RouteSlotRef, pool: &[RouteSlotRef]) -> Vec<(String, String)> {
    let target = route_identity(slot);
    let mut pairs = BTreeSet::new();
    pairs.insert((slot.key_name.clone(), slot.model.clone()));
    for cand in pool {
        if route_identity(cand) == target {
            pairs.insert((cand.key_name.clone(), cand.model.clone()));
        }
    }
    pairs.into_iter().collect()
}

pub type NetworkEndpoint = (String, Option<u16>);
pub type SlotPair = (String, String);

pub fn matching_endpoint_pairs(
    slot: &RouteSlotRef,
    pool: &[RouteSlotRef],
    default_base_url: &str,
) -> (Option<NetworkEndpoint>, Vec<SlotPair>) {
    let resolve_ep = |s: &RouteSlotRef| {
        let u = if !s.base_url.is_empty() {
            s.base_url.as_str()
        } else {
            default_base_url
        };
        network_endpoint(u)
    };
    let endpoint = resolve_ep(slot);
    let mut pairs = BTreeSet::new();
    pairs.insert((slot.key_name.clone(), slot.model.clone()));
    if let Some(ref ep) = endpoint {
        for cand in pool {
            if resolve_ep(cand).as_ref() == Some(ep) {
                pairs.insert((cand.key_name.clone(), cand.model.clone()));
            }
        }
    }
    (endpoint, pairs.into_iter().collect())
}

// ── Hygiene & Budget ──

pub fn advance_credential_delivery_anomaly(is_anomaly: bool, attempts: i64) -> (i64, bool, i64) {
    if !is_anomaly {
        return (attempts, false, CREDENTIAL_DELIVERY_ANOMALY_MAX_ATTEMPTS);
    }
    let next = attempts.max(0) + 1;
    (
        next,
        next >= CREDENTIAL_DELIVERY_ANOMALY_MAX_ATTEMPTS,
        CREDENTIAL_DELIVERY_ANOMALY_MAX_ATTEMPTS,
    )
}

pub fn is_unusable_stream_state(stream_state: &str, missing_done: bool) -> Option<&'static str> {
    if !stream_state.is_empty() {
        return match stream_state {
            "premature_close" => Some("premature_close"),
            "malformed_stream" => Some("malformed_stream"),
            "semantic_progress_timeout" => Some("semantic_progress_timeout"),
            "no_actionable_output" => Some("no_actionable_output"),
            "empty_response" => Some("empty_response"),
            "tool_payload_missing" => Some("tool_payload_missing"),
            "unknown" => Some("unknown"),
            "gateway_limit_response" => Some("gateway_limit_response"),
            _ => None,
        };
    }
    if missing_done {
        Some("legacy_missing_done")
    } else {
        None
    }
}

pub fn provider_hold_seconds(
    error_retry_after: Option<f64>,
    signal_retry_after: Option<f64>,
    signal_remaining: Option<i64>,
    signal_reset_s: Option<f64>,
) -> f64 {
    let mut seconds = 0.0f64;
    let mut consider = |opt: Option<f64>| {
        if let Some(v) = opt {
            if v.is_finite() && v > seconds {
                seconds = v;
            }
        }
    };
    consider(error_retry_after);
    consider(signal_retry_after);
    if signal_remaining == Some(0) {
        consider(signal_reset_s);
    }
    seconds
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_attempt_trace_builds_transitions_and_bounds_bytes() {
        let mut trace = RouteAttemptTraceState::new();
        let tpl1 = json!({
            "provider_id": "p1",
            "offering_id": "o1",
            "deployment_id": "d1",
            "actual_model": "m1",
        });
        let snap1 = trace.start(Some(&tpl1), 100.0, 8192);
        assert_eq!(snap1["transitions"].as_array().unwrap().len(), 1);
        assert_eq!(snap1["transitions"][0]["kind"], json!("initial"));

        trace.note_cause("RateLimitError");
        let tpl2 = json!({
            "provider_id": "p2",
            "offering_id": "o2",
            "deployment_id": "d2",
            "actual_model": "m2",
        });
        let snap2 = trace.start(Some(&tpl2), 101.0, 8192);
        assert_eq!(snap2["transitions"].as_array().unwrap().len(), 2);
        assert_eq!(snap2["transitions"][1]["kind"], json!("model_fallback"));
        assert_eq!(snap2["transitions"][1]["cause"], json!("RateLimitError"));
    }

    #[test]
    fn credential_source_sharing_separates_bound_accounts() {
        let a1 = CredentialSlotInfo {
            key_name: "k1".into(),
            oauth: "codex".into(),
            bound_account_id: "acct-1".into(),
            route_credential_id: "cred-1".into(),
            routing_owner_user_id: 7,
            routing_tenant_id: "t".into(),
        };
        let a2 = CredentialSlotInfo {
            key_name: "k2".into(),
            oauth: "codex".into(),
            bound_account_id: "acct-2".into(),
            route_credential_id: "cred-1".into(),
            routing_owner_user_id: 7,
            routing_tenant_id: "t".into(),
        };
        assert!(!shares_credential_source(&a2, &a1));
        assert!(shares_credential_source(&a1, &a1));
    }

    #[test]
    fn provider_hold_seconds_picks_max_finite() {
        assert_eq!(
            provider_hold_seconds(Some(10.0), Some(30.0), Some(0), Some(60.0)),
            60.0
        );
        assert_eq!(
            provider_hold_seconds(Some(10.0), Some(30.0), Some(5), Some(60.0)),
            30.0
        );
    }
}
