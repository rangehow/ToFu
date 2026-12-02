//! Request-local dispatch retry & exclusion policy computations.
//!
//! Pure-Rust authority for `lib/llm_dispatch/_api_retry_state.py` exclusion
//! escalation, bad-request route grouping, account generation exclusion,
//! unrepresentable route exclusion, and periodic transient exclusion reset.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::outage::{matching_route_pairs, RouteSlotRef};
use crate::quota_watch::WINDOW_S;

pub const EXCLUSION_RESET_INTERVAL_S: f64 = 60.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountSlotRef {
    pub key_name: String,
    #[serde(default)]
    pub bound_account_id: String,
    #[serde(default)]
    pub routing_owner_user_id: i64,
    #[serde(default)]
    pub routing_tenant_id: String,
}

pub fn account_exclusion_keys(slot: &AccountSlotRef, pool: &[AccountSlotRef]) -> Vec<String> {
    if slot.bound_account_id.is_empty() {
        return Vec::new();
    }
    let mut keys = BTreeSet::new();
    keys.insert(slot.key_name.clone());
    for cand in pool {
        if cand.bound_account_id == slot.bound_account_id
            && cand.routing_owner_user_id == slot.routing_owner_user_id
            && cand.routing_tenant_id == slot.routing_tenant_id
        {
            keys.insert(cand.key_name.clone());
        }
    }
    keys.into_iter().collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BadRequestSlotRef {
    pub key_name: String,
    pub model: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub routing_provider_id: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub route_deployment_id: String,
}

pub fn bad_request_route_pairs(
    slot: &BadRequestSlotRef,
    pool: &[BadRequestSlotRef],
    state_bound_pairs: &[(String, String)],
) -> Vec<(String, String)> {
    let bound: BTreeSet<(&str, &str)> = state_bound_pairs
        .iter()
        .map(|(k, m)| (k.as_str(), m.as_str()))
        .collect();
    let has_bound = !bound.is_empty();
    fn prov_of(s: &BadRequestSlotRef) -> &str {
        if !s.routing_provider_id.is_empty() {
            s.routing_provider_id.as_str()
        } else {
            s.provider_id.as_str()
        }
    }
    let target = (prov_of(slot), slot.base_url.as_str(), slot.model.as_str());
    let mut pairs = BTreeSet::new();
    for cand in pool {
        let pair = (cand.key_name.as_str(), cand.model.as_str());
        if bound.contains(&pair) {
            continue;
        }
        let route = (prov_of(cand), cand.base_url.as_str(), cand.model.as_str());
        if route != target {
            continue;
        }
        if has_bound
            && !cand.route_deployment_id.is_empty()
            && cand.route_deployment_id == slot.route_deployment_id
        {
            continue;
        }
        pairs.insert((cand.key_name.clone(), cand.model.clone()));
    }
    pairs.insert((slot.key_name.clone(), slot.model.clone()));
    pairs.into_iter().collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PermissionSlotRef {
    pub key_name: String,
    pub model: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Evaluate whether excluding `(slot.key_name, slot.model)` escalates to whole-key exclusion.
pub fn evaluate_permission_pair(
    key_name: &str,
    model: &str,
    existing_durable_pairs: &[(String, String)],
    pool: &[PermissionSlotRef],
    capability: &str,
) -> Value {
    let mut excluded_models: BTreeSet<String> = existing_durable_pairs
        .iter()
        .filter(|(kn, _)| kn == key_name)
        .map(|(_, m)| m.clone())
        .collect();
    excluded_models.insert(model.to_owned());

    let key_models: BTreeSet<String> = pool
        .iter()
        .filter(|s| {
            s.key_name == key_name
                && (capability.is_empty() || s.capabilities.iter().any(|c| c == capability))
        })
        .map(|s| s.model.clone())
        .collect();

    let escalate_whole_key = !key_models.is_empty() && key_models.is_subset(&excluded_models);
    json!({
        "pair": [key_name, model],
        "escalate_whole_key": escalate_whole_key,
    })
}

pub fn unrepresentable_route_pairs(
    slot: &RouteSlotRef,
    pool: &[RouteSlotRef],
) -> Vec<(String, String)> {
    matching_route_pairs(slot, pool)
}

pub fn minute_limit_window_elapsed(since: f64, now: f64, window_s: f64) -> bool {
    let win = if window_s > 0.0 && window_s.is_finite() {
        window_s
    } else {
        WINDOW_S
    };
    now - since >= win
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_pair_escalates_when_all_key_models_excluded() {
        let pool = vec![
            PermissionSlotRef {
                key_name: "k1".into(),
                model: "m1".into(),
                capabilities: vec!["text".into()],
            },
            PermissionSlotRef {
                key_name: "k1".into(),
                model: "m2".into(),
                capabilities: vec!["text".into()],
            },
        ];
        let r1 = evaluate_permission_pair("k1", "m1", &[], &pool, "text");
        assert_eq!(r1["escalate_whole_key"], json!(false));
        let r2 = evaluate_permission_pair("k1", "m2", &[("k1".into(), "m1".into())], &pool, "text");
        assert_eq!(r2["escalate_whole_key"], json!(true));
    }
}
