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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StepResetInput {
    #[serde(default)]
    pub capacity_wait_cycles: i64,
    #[serde(default)]
    pub now_monotonic: f64,
    #[serde(default)]
    pub last_exclusion_reset: f64,
    #[serde(default = "default_reset_interval_s")]
    pub reset_interval_s: f64,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub initial_exclude_models: Vec<String>,
    #[serde(default)]
    pub exclude_models_durable: Vec<String>,
    #[serde(default)]
    pub exclude_keys: Vec<String>,
    #[serde(default)]
    pub exclude_pairs: Vec<(String, String)>,
    #[serde(default)]
    pub exclude_keys_durable: Vec<String>,
    #[serde(default)]
    pub exclude_pairs_durable: Vec<(String, String)>,
}

fn default_reset_interval_s() -> f64 {
    EXCLUSION_RESET_INTERVAL_S
}

pub fn step_reset(inp: &StepResetInput) -> Value {
    if inp.capacity_wait_cycles <= 0
        || (inp.now_monotonic - inp.last_exclusion_reset) < inp.reset_interval_s
    {
        return json!({"reset": false});
    }
    let had_transient =
        !inp.exclude.is_empty() || !inp.exclude_keys.is_empty() || !inp.exclude_pairs.is_empty();
    let new_exclude: Vec<String> = if had_transient {
        let mut s: BTreeSet<String> = inp.initial_exclude_models.iter().cloned().collect();
        s.extend(inp.exclude_models_durable.iter().cloned());
        s.into_iter().collect()
    } else {
        inp.exclude.clone()
    };
    let has_durable = !inp.exclude_models_durable.is_empty()
        || !inp.exclude_keys_durable.is_empty()
        || !inp.exclude_pairs_durable.is_empty();

    json!({
        "reset": true,
        "had_transient": had_transient,
        "has_durable": has_durable,
        "new_exclude": new_exclude,
        "new_exclude_keys": if had_transient { Vec::<String>::new() } else { inp.exclude_keys.clone() },
        "new_exclude_pairs": if had_transient { Vec::<(String, String)>::new() } else { inp.exclude_pairs.clone() },
        "new_last_exclusion_reset": inp.now_monotonic,
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EffectiveExclusionsInput {
    #[serde(default)]
    pub total_attempts: i64,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub initial_exclude_models: Vec<String>,
    #[serde(default)]
    pub exclude_models_durable: Vec<String>,
    #[serde(default)]
    pub exclude_keys: Vec<String>,
    #[serde(default)]
    pub exclude_keys_durable: Vec<String>,
    #[serde(default)]
    pub outage_keys: Vec<String>,
    #[serde(default)]
    pub exclude_pairs: Vec<(String, String)>,
    #[serde(default)]
    pub exclude_pairs_durable: Vec<(String, String)>,
    #[serde(default)]
    pub held_pairs: Vec<(String, String)>,
    #[serde(default)]
    pub has_initial_avoid: bool,
}

pub fn effective_exclusions(inp: &EffectiveExclusionsInput) -> Value {
    let models = if inp.total_attempts > 0 || !inp.initial_exclude_models.is_empty() {
        let mut s: BTreeSet<String> = inp.exclude.iter().cloned().collect();
        s.extend(inp.exclude_models_durable.iter().cloned());
        json!(s.into_iter().collect::<Vec<_>>())
    } else {
        Value::Null
    };

    let keys = if inp.total_attempts <= 0 {
        if inp.outage_keys.is_empty() {
            Value::Null
        } else {
            let s: BTreeSet<String> = inp.outage_keys.iter().cloned().collect();
            json!(s.into_iter().collect::<Vec<_>>())
        }
    } else {
        let mut s: BTreeSet<String> = inp.exclude_keys.iter().cloned().collect();
        s.extend(inp.exclude_keys_durable.iter().cloned());
        s.extend(inp.outage_keys.iter().cloned());
        json!(s.into_iter().collect::<Vec<_>>())
    };

    let pairs = if inp.total_attempts <= 0
        && !inp.has_initial_avoid
        && inp.exclude_pairs_durable.is_empty()
        && inp.held_pairs.is_empty()
    {
        Value::Null
    } else {
        let mut s: BTreeSet<(String, String)> = inp.exclude_pairs.iter().cloned().collect();
        s.extend(inp.exclude_pairs_durable.iter().cloned());
        s.extend(inp.held_pairs.iter().cloned());
        json!(s.into_iter().collect::<Vec<_>>())
    };

    json!({
        "models": models,
        "keys": keys,
        "pairs": pairs,
    })
}

pub fn note_429(
    count_429: i64,
    is_gateway: bool,
    quota_hold: bool,
    gateway_streak_start: Option<f64>,
    saturation_start: Option<f64>,
    now_monotonic: f64,
) -> Value {
    let next_429 = count_429 + 1;
    let (next_gw, next_sat) = if is_gateway {
        (
            gateway_streak_start.or(Some(now_monotonic)),
            saturation_start,
        )
    } else {
        let sat = if quota_hold {
            None
        } else {
            saturation_start.or(Some(now_monotonic))
        };
        (None, sat)
    };
    json!({
        "count_429": next_429,
        "gateway_streak_start": next_gw,
        "saturation_start": next_sat,
    })
}

pub fn note_generic(
    key_name: &str,
    model: &str,
    is_timeout: bool,
    strict_model: bool,
    is_chat: bool,
    hard_attempts: i64,
) -> Value {
    if is_timeout || strict_model {
        json!({
            "add_pair": [key_name, model],
            "add_model": Value::Null,
            "add_model_durable": Value::Null,
            "hard_attempts": hard_attempts + 1,
        })
    } else {
        json!({
            "add_pair": Value::Null,
            "add_model": model,
            "add_model_durable": if is_chat { json!(model) } else { Value::Null },
            "hard_attempts": hard_attempts + 1,
        })
    }
}

pub fn wait_status(
    started_at: f64,
    now_monotonic: f64,
    cooldown_cause: &str,
    provider_wait_until: f64,
    provider_retry_at: f64,
    provider_wait_action: &str,
) -> Value {
    let elapsed = (now_monotonic - started_at).max(0.0);
    let cooldown_until = if provider_wait_until != 0.0 {
        provider_wait_until
    } else {
        provider_retry_at
    };
    json!({
        "kind": "waiting_slot",
        "request_elapsed_s": elapsed,
        "transport_idle_s": elapsed,
        "semantic_idle_s": elapsed,
        "cooldown_cause": cooldown_cause,
        "cooldown_until": cooldown_until,
        "requires_user_action": !provider_wait_action.is_empty(),
    })
}

pub fn relax_avoid(
    initial_avoid: &[(String, String)],
    exclude_pairs: &[(String, String)],
) -> Value {
    if initial_avoid.is_empty() {
        return json!({
            "relaxed": false,
            "exclude_pairs": exclude_pairs,
        });
    }
    let avoid_set: BTreeSet<&(String, String)> = initial_avoid.iter().collect();
    let excl_set: BTreeSet<&(String, String)> = exclude_pairs.iter().collect();
    if avoid_set.is_subset(&excl_set) {
        let remaining: Vec<(String, String)> = exclude_pairs
            .iter()
            .filter(|p| !avoid_set.contains(p))
            .cloned()
            .collect();
        json!({
            "relaxed": true,
            "exclude_pairs": remaining,
        })
    } else {
        json!({
            "relaxed": false,
            "exclude_pairs": exclude_pairs,
        })
    }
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
