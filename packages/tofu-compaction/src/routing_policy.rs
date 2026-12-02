//! Summary routing policy, auxiliary candidate ranking & summary cost helpers.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::common::{char_prefix, nonneg_finite, py_is_truthy, strict_int};

const MAIN: &str = "main";
const AA_CHEAPEST: &str = "aa-cheapest";
const CHEAPEST_ALIAS: &str = "qualified-cheapest";
const AUX_RANKING: &str = "paid_api_then_resource_cost_aa";

fn pos_tokens(val: Option<&Value>) -> Option<i64> {
    strict_int(val?).filter(|&v| v >= 0)
}

pub fn init_summary_route(
    task: &Value,
    config: &Value,
    input_tokens: Option<&Value>,
    output_tokens: Option<&Value>,
    capacity_output_tokens: Option<&Value>,
    pinned_provider: Option<&str>,
) -> Value {
    let tobj = task.as_object();
    let cobj = config.as_object();
    let compaction = cobj
        .and_then(|c| c.get("compaction"))
        .and_then(Value::as_object);
    let requested_val = compaction.and_then(|c| c.get("summaryPolicy"));
    let requested = requested_val.and_then(Value::as_str);
    let mut policy = match requested_val {
        None => AA_CHEAPEST,
        Some(Value::String(s)) if s == AA_CHEAPEST || s == CHEAPEST_ALIAS => AA_CHEAPEST,
        _ => MAIN,
    };
    let disabled = cobj
        .and_then(|c| c.get("disableModelFallback"))
        .is_some_and(py_is_truthy)
        || tobj
            .and_then(|t| t.get("disableModelFallback"))
            .is_some_and(py_is_truthy);
    if disabled {
        policy = MAIN;
    }
    let model = tobj
        .and_then(|t| t.get("model"))
        .filter(|v| py_is_truthy(v))
        .or_else(|| {
            cobj.and_then(|c| c.get("model"))
                .filter(|v| py_is_truthy(v))
        })
        .or_else(|| {
            cobj.and_then(|c| c.get("preset"))
                .filter(|v| py_is_truthy(v))
        })
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let task_pin = tobj
        .and_then(|t| t.get("_pinned_provider_id"))
        .filter(|v| py_is_truthy(v))
        .or_else(|| {
            cobj.and_then(|c| c.get("_pinned_provider_id"))
                .filter(|v| py_is_truthy(v))
        })
        .map(|v| crate::common::val_to_py_str_or_empty(Some(v)))
        .unwrap_or_default();
    let provider = tobj
        .and_then(|t| t.get("provider_id"))
        .filter(|v| py_is_truthy(v))
        .or_else(|| {
            cobj.and_then(|c| c.get("providerId"))
                .filter(|v| py_is_truthy(v))
        })
        .or_else(|| {
            cobj.and_then(|c| c.get("provider_id"))
                .filter(|v| py_is_truthy(v))
        })
        .map(|v| crate::common::val_to_py_str_or_empty(Some(v)))
        .unwrap_or_default();
    let initial_reason = if requested == Some(MAIN) {
        "main_explicit"
    } else if policy == AA_CHEAPEST {
        "no_eligible_cheaper_aa_route"
    } else {
        "invalid_summary_policy"
    };
    let pin = match pinned_provider {
        Some(p) if !p.is_empty() => p.to_owned(),
        _ => task_pin.clone(),
    };
    let config_pin =
        crate::common::val_to_py_str_or_empty(cobj.and_then(|c| c.get("_pinned_provider_id")));

    let mut result = json!({
        "modelId": model,
        "providerId": if !pin.is_empty() { pin.clone() } else { provider.clone() },
        "policy": policy,
        "reason": initial_reason,
        "projectedCostUsd": Value::Null,
        "costBasis": {"source": "unknown"},
        "selectionBasis": {},
    });

    if !task_pin.is_empty()
        && (pin != task_pin || (!config_pin.is_empty() && config_pin != task_pin))
    {
        result["providerId"] = Value::String(task_pin);
        result["reason"] = Value::String("conflicting_provider_pins".into());
        return json!({
            "earlyReturn": true,
            "result": result,
        });
    }
    if model.is_empty() {
        result["reason"] = Value::String("missing_main_model".into());
        return json!({
            "earlyReturn": true,
            "result": result,
        });
    }
    let in_tok = pos_tokens(input_tokens);
    let out_tok = pos_tokens(output_tokens).filter(|&v| v > 0);
    let cap_tok = pos_tokens(capacity_output_tokens).filter(|&v| v > 0);
    match (in_tok, out_tok, cap_tok) {
        (Some(_), Some(o), Some(c)) if c >= o => {}
        _ => {
            result["reason"] = Value::String("invalid_token_budget".into());
            return json!({
                "earlyReturn": true,
                "result": result,
            });
        }
    }

    json!({
        "earlyReturn": false,
        "result": result,
        "policy": policy,
        "disabled": disabled,
        "model": model,
        "pin": pin,
        "provider": provider,
    })
}

type LegacyCandidateRow = (f64, f64, (String, String), Value, Value);

pub fn rank_legacy_candidates(candidates: &[Value], main_cost: f64) -> Option<Value> {
    let mut eligible: Vec<LegacyCandidateRow> = Vec::new();
    for item in candidates {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(cost) = obj.get("cost").and_then(Value::as_f64) else {
            continue;
        };
        if !cost.is_finite() || cost >= main_cost {
            continue;
        }
        let Some(aa_score) = obj.get("aaScore").and_then(Value::as_f64) else {
            continue;
        };
        let key_prov = obj
            .get("providerId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let key_model = obj
            .get("modelId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let basis = obj.get("basis").cloned().unwrap_or_else(|| json!({}));
        let scores = obj.get("aaScores").cloned().unwrap_or_else(|| json!({}));
        eligible.push((cost, aa_score, (key_prov, key_model), basis, scores));
    }
    let count = eligible.len();
    if count == 0 {
        return None;
    }
    eligible.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let (cost, score, (prov, model), basis, scores) = eligible.into_iter().next().unwrap();
    let fetched_at = nonneg_finite(scores.get("fetched_at"));
    let aa_slug_raw = crate::common::val_to_py_str_or_empty(scores.get("aa_slug"));
    let aa_slug = char_prefix(&aa_slug_raw, 200).to_owned();
    Some(json!({
        "modelId": model,
        "providerId": prov,
        "reason": "lowest_projected_cost_highest_aa",
        "projectedCostUsd": cost,
        "costBasis": basis,
        "selectionBasis": {
            "source": "Artificial Analysis",
            "metric": "intelligence",
            "score": score,
            "match": "exact",
            "ranking": "cost_asc_aa_desc",
            "eligibleRoutes": count,
            "fetchedAt": fetched_at,
            "aaSlug": aa_slug,
        },
    }))
}

pub fn credential_excluded(
    owner: &Value,
    tenant: &str,
    cred_id: &str,
    secret_ref: &str,
    exclusions: &[Value],
) -> bool {
    for ex in exclusions {
        let Some(eobj) = ex.as_object() else {
            continue;
        };
        if eobj.get("owner") != Some(owner) {
            continue;
        }
        if eobj.get("tenant").and_then(Value::as_str).unwrap_or("") != tenant {
            continue;
        }
        let cid_match = eobj
            .get("credentialIds")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(cred_id)));
        let sref_match = !secret_ref.is_empty()
            && eobj
                .get("secretReferences")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(secret_ref)));
        if cid_match || sref_match {
            return true;
        }
    }
    false
}

pub fn group_credential_excluded(
    owner: &Value,
    tenant: &str,
    primary_oauth: &str,
    exclusions: &[Value],
) -> bool {
    if primary_oauth != "codex" {
        return false;
    }
    exclusions.iter().any(|ex| {
        ex.as_object().is_some_and(|eobj| {
            eobj.get("owner") == Some(owner)
                && eobj.get("tenant").and_then(Value::as_str).unwrap_or("") == tenant
                && eobj.get("resolver").and_then(Value::as_str) == Some("codex")
        })
    })
}

pub fn filter_auxiliary_profiles(
    profiles: &[Value],
    owner: &Value,
    tenant: &str,
    authority_revision: &Value,
    parent_offering_ids: &HashSet<String>,
) -> Vec<usize> {
    let mut kept = Vec::new();
    for (idx, profile) in profiles.iter().enumerate() {
        let Some(pobj) = profile.as_object() else {
            continue;
        };
        if pobj.get("enabled") != Some(&Value::Bool(true)) {
            continue;
        }
        let Some(prov) = pobj.get("provenance").and_then(Value::as_object) else {
            continue;
        };
        if prov.get("identityState").and_then(Value::as_str) != Some("confirmed")
            || prov.get("source").and_then(Value::as_str) != Some("model_routing_v2")
            || prov.get("ownerUserId") != Some(owner)
        {
            continue;
        }
        let p_tenant = crate::common::val_to_py_str_or_empty(prov.get("tenantId"));
        if p_tenant != tenant {
            continue;
        }
        if prov.get("revision") != Some(authority_revision) {
            continue;
        }
        let oid = prov.get("offeringId").and_then(Value::as_str).unwrap_or("");
        if parent_offering_ids.contains(oid) {
            continue;
        }
        kept.push(idx);
    }
    kept
}

#[allow(clippy::too_many_arguments)]
pub fn score_auxiliary_candidate(
    profile: &Value,
    aa: Option<f64>,
    resource: bool,
    proxy_cost: Option<f64>,
    paid_cost: Option<f64>,
    paid_basis: Option<&Value>,
    maximum_cost: Option<f64>,
    subscription_main: bool,
    main_serves_summary: bool,
    main_cost: Option<f64>,
) -> Option<Value> {
    let pobj = profile.as_object()?;
    let quality = pobj.get("quality").and_then(Value::as_str);
    let declared = matches!(
        pobj.get("evidence").and_then(Value::as_str),
        Some("provider_catalog" | "vendor_declaration")
    ) && pobj.get("autoSelectable") == Some(&Value::Bool(true))
        && nonneg_finite(pobj.get("confidence")).unwrap_or(0.0) >= 0.8
        && matches!(quality, Some("light" | "standard" | "heavy" | "frontier"));

    if resource && !subscription_main && main_serves_summary {
        return None;
    }
    let quality_rank: i64 = if declared {
        match quality {
            Some("light") => 0,
            Some("standard") => 1,
            Some("heavy") => 2,
            Some("frontier") => 3,
            _ => 4,
        }
    } else {
        4
    };

    let (tier, economic_rank, cost, basis, max_cost) = if resource {
        let mut b = Map::new();
        b.insert(
            "source".into(),
            Value::String("authorized_resource_policy".into()),
        );
        b.insert(
            "tier".into(),
            Value::String(quality.unwrap_or("unknown").to_owned()),
        );
        b.insert("marginalCostKnown".into(), Value::Bool(false));
        let er = if let Some(pc) = proxy_cost {
            b.insert("referenceProxyUsd".into(), json!(pc));
            b.insert(
                "referenceSource".into(),
                Value::String("maintained_model_price_table".into()),
            );
            pc
        } else {
            f64::INFINITY
        };
        (1i64, er, Value::Null, Value::Object(b), Value::Null)
    } else {
        let c = paid_cost?;
        let mc = maximum_cost?;
        if !subscription_main && main_serves_summary && main_cost.is_none_or(|m| c >= m) {
            return None;
        }
        (
            0i64,
            c,
            json!(c),
            paid_basis.cloned().unwrap_or_else(|| json!({})),
            json!(mc),
        )
    };

    let evidence = json!({
        "source": if aa.is_some() {
            "Artificial Analysis"
        } else if declared {
            "maintained_declared_rule"
        } else {
            "routing_admission"
        },
        "metric": if aa.is_some() {
            "intelligence"
        } else if declared {
            "declared_capability"
        } else {
            "text_capability"
        },
        "score": if let Some(a) = aa {
            json!(a)
        } else if declared {
            pobj.get("qualityScore").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
        "match": if aa.is_some() {
            "exact"
        } else if declared {
            "declared"
        } else {
            "confirmed"
        },
        "ranking": AUX_RANKING,
        "qualityTier": quality.unwrap_or("unknown"),
        "resourceTier": tier,
    });

    Some(json!({
        "tier": tier,
        "economicRank": if economic_rank.is_finite() { json!(economic_rank) } else { Value::Null },
        "aaIsNone": aa.is_none(),
        "negAa": -(aa.unwrap_or(0.0)),
        "qualityRank": quality_rank,
        "cost": cost,
        "basis": basis,
        "evidence": evidence,
        "maximumCost": max_cost,
    }))
}

pub fn pick_best_auxiliary_index(rows: &[Value]) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    let key_of = |v: &Value| {
        let o = v.as_object();
        let tier = o
            .and_then(|m| m.get("tier"))
            .and_then(Value::as_i64)
            .unwrap_or(99);
        let econ = o
            .and_then(|m| m.get("economicRank"))
            .and_then(Value::as_f64)
            .unwrap_or(f64::INFINITY);
        let aa_none = o
            .and_then(|m| m.get("aaIsNone"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let neg_aa = o
            .and_then(|m| m.get("negAa"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let qrank = o
            .and_then(|m| m.get("qualityRank"))
            .and_then(Value::as_i64)
            .unwrap_or(4);
        let p = o
            .and_then(|m| m.get("providerId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let oid = o
            .and_then(|m| m.get("offeringId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let did = o
            .and_then(|m| m.get("deploymentId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let cid = o
            .and_then(|m| m.get("credentialId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        (tier, econ, aa_none, neg_aa, qrank, p, oid, did, cid)
    };
    let mut best_idx = 0usize;
    let mut best_key = key_of(&rows[0]);
    for (idx, row) in rows.iter().enumerate().skip(1) {
        let k = key_of(row);
        let ord =
            k.0.cmp(&best_key.0)
                .then_with(|| k.1.total_cmp(&best_key.1))
                .then_with(|| k.2.cmp(&best_key.2))
                .then_with(|| k.3.total_cmp(&best_key.3))
                .then_with(|| k.4.cmp(&best_key.4))
                .then_with(|| k.5.cmp(&best_key.5))
                .then_with(|| k.6.cmp(&best_key.6))
                .then_with(|| k.7.cmp(&best_key.7))
                .then_with(|| k.8.cmp(&best_key.8));
        if ord == std::cmp::Ordering::Less {
            best_idx = idx;
            best_key = k;
        }
    }
    Some(best_idx)
}

pub fn summary_cost_extract_calls(
    usage: &Value,
    fallback_model: &str,
    fallback_provider: Option<&Value>,
) -> Vec<Value> {
    let raw = usage.as_object();
    let has_calls_key = raw.is_some_and(|m| m.contains_key("_summaryCalls"));
    let calls: Vec<Value> = if !has_calls_key {
        let route = raw
            .and_then(|m| m.get("_summaryRoute"))
            .and_then(Value::as_object);
        let model = route
            .and_then(|r| r.get("modelId"))
            .filter(|v| py_is_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String(fallback_model.to_owned()));
        let provider = route
            .and_then(|r| r.get("providerId"))
            .filter(|v| py_is_truthy(v))
            .cloned()
            .unwrap_or_else(|| fallback_provider.cloned().unwrap_or(Value::Null));
        vec![json!({
            "usage": usage,
            "model": model,
            "provider_id": provider,
        })]
    } else {
        match raw
            .and_then(|m| m.get("_summaryCalls"))
            .and_then(Value::as_array)
        {
            Some(arr) if !arr.is_empty() => arr.clone(),
            _ => vec![Value::Null],
        }
    };

    calls
        .into_iter()
        .map(|row| {
            let robj = row.as_object();
            let call_usage = robj
                .and_then(|r| r.get("usage"))
                .cloned()
                .unwrap_or(Value::Null);
            let dispatch = call_usage
                .as_object()
                .and_then(|u| u.get("_dispatch"))
                .and_then(Value::as_object);
            let model = dispatch
                .and_then(|d| d.get("logical_model"))
                .filter(|v| py_is_truthy(v))
                .or_else(|| {
                    dispatch
                        .and_then(|d| d.get("model"))
                        .filter(|v| py_is_truthy(v))
                })
                .or_else(|| {
                    robj.and_then(|r| r.get("model"))
                        .filter(|v| py_is_truthy(v))
                })
                .cloned()
                .unwrap_or_else(|| Value::String(fallback_model.to_owned()));
            let provider = dispatch
                .and_then(|d| d.get("provider_id"))
                .filter(|v| py_is_truthy(v))
                .or_else(|| {
                    robj.and_then(|r| r.get("provider_id"))
                        .filter(|v| py_is_truthy(v))
                })
                .cloned()
                .unwrap_or_else(|| fallback_provider.cloned().unwrap_or(Value::Null));
            let has_cost = robj.is_some_and(|r| r.contains_key("cost"));
            let cost_val = robj
                .and_then(|r| r.get("cost"))
                .cloned()
                .unwrap_or(Value::Null);
            json!({
                "usage": call_usage,
                "model": model,
                "provider_id": provider,
                "hasCost": has_cost,
                "cost": cost_val,
            })
        })
        .collect()
}

pub fn summary_cost_resolve_declared_cache_muls(
    declared_pricing: &Value,
    resolved_input: f64,
    prompt_tokens: i64,
) -> Result<Value, String> {
    let dobj = declared_pricing
        .as_object()
        .ok_or_else(|| "offering_pricing_unavailable".to_owned())?;
    let rate_row: &Map<String, Value> =
        if let Some(tiers) = dobj.get("contextTiers").and_then(Value::as_array) {
            if tiers.is_empty() {
                dobj
            } else {
                let mut sorted: Vec<(&Map<String, Value>, i64)> = tiers
                    .iter()
                    .filter_map(|t| {
                        let o = t.as_object()?;
                        let m = o.get("maxPromptTokens")?.as_i64()?;
                        Some((o, m))
                    })
                    .collect();
                sorted.sort_by_key(|&(_, m)| m);
                sorted
                    .into_iter()
                    .find(|&(_, m)| prompt_tokens <= m)
                    .map(|(o, _)| o)
                    .ok_or_else(|| "pricing_unavailable".to_owned())?
            }
        } else {
            dobj
        };

    let mut updates = Map::new();
    for (abs_key, mul_key) in [
        ("cache_read", "cacheReadMul"),
        ("cache_write", "cacheWriteMul"),
    ] {
        let rate_val = rate_row.get(abs_key).or_else(|| dobj.get(abs_key));
        if let Some(rv) = rate_val.filter(|v| !v.is_null()) {
            let rate = rv
                .as_f64()
                .ok_or_else(|| "unresolved_cache_rate".to_owned())?;
            if resolved_input == 0.0 && rate != 0.0 {
                return Err("unresolved_cache_rate".to_owned());
            }
            let mul = if resolved_input != 0.0 {
                rate / resolved_input
            } else {
                0.0
            };
            updates.insert(mul_key.into(), json!(mul));
        }
    }
    Ok(Value::Object(updates))
}
