//! Additional pure-domain orchestration helpers for summary cost, routing buckets,
//! source planning, manual apply, compact metadata, and step capability gating.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::common::{char_len, char_prefix, nonneg_finite, py_is_truthy, strict_int};
use crate::layer2_helpers::summary_request_key_from_identity;

const ESTIMATED_SOURCES: &[&str] = &["default_estimate", "qwen_default_estimate"];
const COST_COMPONENTS: &[&str] = &[
    "inputCostUsd",
    "outputCostUsd",
    "cacheWriteCostUsd",
    "cacheReadCostUsd",
];

pub fn summary_cost_complete_usage_check(
    usage: &Value,
    key_aliases: &Map<String, Value>,
    nested_aliases: &Map<String, Value>,
    split_prompt_tokens: i64,
    cache_sum: i64,
) -> bool {
    let Some(uobj) = usage.as_object() else {
        return false;
    };
    if uobj.is_empty() {
        return false;
    }
    let mut observed: HashMap<String, Vec<i64>> = HashMap::new();
    for (channel, aliases_val) in key_aliases {
        let mut values: Vec<&Value> = Vec::new();
        if let Some(aliases) = aliases_val.as_array() {
            for a in aliases {
                if let Some(k) = a.as_str() {
                    if let Some(v) = uobj.get(k) {
                        values.push(v);
                    }
                }
            }
        }
        if let Some(pairs) = nested_aliases.get(channel).and_then(Value::as_array) {
            for pair in pairs {
                let Some(arr) = pair.as_array() else {
                    continue;
                };
                let (Some(pk), Some(ck)) = (
                    arr.first().and_then(Value::as_str),
                    arr.get(1).and_then(Value::as_str),
                ) else {
                    continue;
                };
                if let Some(parent) = uobj.get(pk) {
                    if !parent.is_null() {
                        let Some(pobj) = parent.as_object() else {
                            return false;
                        };
                        if let Some(child) = pobj.get(ck) {
                            values.push(child);
                        }
                    }
                }
            }
        }
        let mut counts: Vec<i64> = Vec::new();
        for val in values {
            if val.is_null() {
                continue;
            }
            let Some(num) = nonneg_finite(Some(val)) else {
                return false;
            };
            let count = match val {
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        i
                    } else if let Some(f) = n.as_f64() {
                        if f.fract() != 0.0 || !f.is_finite() || f < 0.0 {
                            return false;
                        }
                        f as i64
                    } else {
                        return false;
                    }
                }
                Value::String(s) => match s.trim().parse::<i64>() {
                    Ok(i) if i >= 0 => i,
                    _ => return false,
                },
                _ => return false,
            };
            if (count as f64) != num {
                return false;
            }
            counts.push(count);
        }
        observed.insert(channel.clone(), counts);
    }
    let has_input = observed.get("input").is_some_and(|v| !v.is_empty());
    let has_output = observed.get("output").is_some_and(|v| !v.is_empty());
    let has_thinking = observed
        .get("thinking")
        .is_some_and(|v| v.iter().any(|&c| c != 0));
    if !(has_input && (has_output || has_thinking)) {
        return false;
    }
    split_prompt_tokens >= cache_sum
}

pub fn summary_cost_zero_usage_snapshot(
    model: &str,
    provider_id: &str,
    prompt_tokens: i64,
    rates: &Value,
    selected_tier: Option<&Value>,
) -> Value {
    let robj = rates.as_object();
    let tier = selected_tier.and_then(Value::as_object);
    let source = robj
        .and_then(|r| r.get("source"))
        .cloned()
        .unwrap_or(Value::Null);
    let currency = robj
        .and_then(|r| r.get("currency"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut rate_map = Map::new();
    for key in ["input", "output", "cacheWriteMul", "cacheReadMul"] {
        if let Some(v) = robj.and_then(|r| r.get(key)) {
            rate_map.insert(key.into(), v.clone());
        }
    }
    json!({
        "costUsd": 0.0,
        "pricingSource": source.clone(),
        "pricingSnapshot": {
            "model": model,
            "provider": provider_id,
            "source": source,
            "currency": currency,
            "selectedPromptTokens": prompt_tokens,
            "tierId": tier.and_then(|t| t.get("id")).cloned().unwrap_or(Value::Null),
            "maxPromptTokens": tier.and_then(|t| t.get("maxPromptTokens")).cloned().unwrap_or(Value::Null),
            "rates": Value::Object(rate_map),
        },
    })
}

pub fn summary_cost_finalize_price(
    cost: Option<&Value>,
    model: &str,
    provider_id: &str,
    rates: &Value,
    is_zero_usage: bool,
    prompt_tokens: i64,
    selected_tier: Option<&Value>,
) -> Value {
    let unknown = |reason: &str| {
        json!({
            "costUsd": Value::Null,
            "known": false,
            "reason": reason,
            "costBasis": "metered_api_equivalent",
        })
    };

    let (cost_obj, amount) = if cost.is_none_or(Value::is_null) && is_zero_usage {
        (
            summary_cost_zero_usage_snapshot(
                model,
                provider_id,
                prompt_tokens,
                rates,
                selected_tier,
            ),
            0.0,
        )
    } else {
        let Some(cobj) = cost.and_then(Value::as_object) else {
            return unknown("pricing_unavailable");
        };
        if cobj
            .get("pricingSource")
            .and_then(Value::as_str)
            .is_some_and(|s| ESTIMATED_SOURCES.contains(&s))
        {
            return unknown("pricing_unavailable");
        }
        let mut sum = 0.0f64;
        for key in COST_COMPONENTS {
            let Some(v) = nonneg_finite(cobj.get(*key)) else {
                return unknown("pricing_unavailable");
            };
            sum += v;
        }
        (Value::Object(cobj.clone()), sum)
    };

    let Some(cobj) = cost_obj.as_object() else {
        return unknown("pricing_unavailable");
    };
    let mut snapshot = cobj
        .get("pricingSnapshot")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let snap_model = snapshot.get("model").and_then(Value::as_str).unwrap_or("");
    let snap_prov = snapshot
        .get("provider")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let expected_prov = if provider_id.is_empty() {
        None
    } else {
        Some(provider_id)
    };
    if snap_model != model || snap_prov != expected_prov {
        return unknown("route_unavailable");
    }

    let mut verify_pricing = snapshot
        .get("rates")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(cur) = snapshot.get("currency") {
        verify_pricing.insert("currency".into(), cur.clone());
    }
    if let Some(ps) = cobj.get("pricingSource") {
        verify_pricing.insert("_pricingSource".into(), ps.clone());
    }
    let usd_to_cny = rates.as_object().and_then(|r| r.get("usdToCny"));
    if crate::summary_cost::verified_rates(&Value::Object(verify_pricing), usd_to_cny).is_err() {
        return unknown("pricing_unavailable");
    }
    if let Some(fx) = usd_to_cny.filter(|v| !v.is_null()) {
        snapshot.insert("usdToCny".into(), fx.clone());
    }
    if !amount.is_finite() || amount < 0.0 {
        return unknown("pricing_unavailable");
    }
    let rounded = (amount * 1e9).round() / 1e9;
    let mut out = Map::new();
    out.insert("costUsd".into(), json!(rounded));
    out.insert("known".into(), Value::Bool(true));
    out.insert(
        "pricingSource".into(),
        cobj.get("pricingSource").cloned().unwrap_or(Value::Null),
    );
    out.insert("pricingSnapshot".into(), Value::Object(snapshot));
    out.insert(
        "costBasis".into(),
        Value::String("metered_api_equivalent".into()),
    );
    if let Some(cw1h) = cobj.get("cacheWrite1hTokens").filter(|v| py_is_truthy(v)) {
        out.insert("cacheWrite1hTokens".into(), cw1h.clone());
    }
    Value::Object(out)
}

pub fn routing_fits_bucket(members: &[Value], input_tokens: i64, output_tokens: i64) -> bool {
    for m in members {
        let Some(obj) = m.as_object() else {
            return false;
        };
        let window = obj.get("window").and_then(strict_int).filter(|&v| v > 0);
        let slot_window = obj
            .get("slotWindow")
            .and_then(strict_int)
            .filter(|&v| v > 0);
        let output_limit = obj
            .get("outputLimit")
            .and_then(strict_int)
            .filter(|&v| v > 0);
        match (window, slot_window, output_limit) {
            (Some(w), Some(sw), Some(ol))
                if output_tokens <= ol
                    && (input_tokens as i128) + (output_tokens as i128) <= w.min(sw) as i128 => {}
            _ => return false,
        }
    }
    true
}

pub fn routing_parent_identities(members: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(members.len());
    for m in members {
        let Some(obj) = m.as_object() else {
            return Vec::new();
        };
        if obj.get("revision").is_none_or(Value::is_null) {
            return Vec::new();
        }
        for key in [
            "providerId",
            "providerAccessId",
            "offeringId",
            "deploymentId",
            "connectionId",
            "credentialId",
        ] {
            if !obj.get(key).is_some_and(py_is_truthy) {
                return Vec::new();
            }
        }
        out.push(Value::Object(obj.clone()));
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn summary_build_request_key(
    messages: &[Value],
    owner_user_id: Option<&Value>,
    summary_route: &Value,
    model: Option<&Value>,
    pinned_provider: Option<&Value>,
    codex_provider: &str,
    compaction_cfg: Option<&Value>,
    expected_route: Option<&Value>,
    output_tokens: Option<&Value>,
) -> String {
    let key_route = summary_route
        .as_object()
        .and_then(|r| r.get("_requestRoute"))
        .filter(|v| py_is_truthy(v))
        .unwrap_or(summary_route);
    let kobj = key_route.as_object();
    let route_model = kobj
        .and_then(|o| o.get("modelId"))
        .filter(|v| py_is_truthy(v))
        .or(model)
        .cloned()
        .unwrap_or(Value::Null);
    let route_provider = pinned_provider
        .filter(|v| py_is_truthy(v))
        .or_else(|| {
            kobj.and_then(|o| o.get("providerId"))
                .filter(|v| py_is_truthy(v))
        })
        .cloned()
        .unwrap_or_else(|| Value::String(codex_provider.to_owned()));
    let comp_val = compaction_cfg
        .filter(|v| py_is_truthy(v))
        .cloned()
        .unwrap_or_else(|| json!({}));

    let mut identity: Vec<Value> = vec![
        Value::Array(messages.to_vec()),
        owner_user_id.cloned().unwrap_or(Value::Null),
        route_model,
        route_provider,
        comp_val,
    ];
    if kobj
        .and_then(|o| o.get("requestOwned"))
        .is_some_and(py_is_truthy)
    {
        identity.push(
            kobj.and_then(|o| o.get("routeIdentity"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        identity.push(
            kobj.and_then(|o| o.get("declaredPricing"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        identity.push(
            kobj.and_then(|o| o.get("capacityOutputTokens"))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    let quote_constraints = expected_route
        .and_then(Value::as_object)
        .map(|er| {
            let mut m = Map::new();
            for key in [
                "modelId",
                "providerId",
                "policy",
                "requestOwned",
                "projectedCostUsd",
                "routeIdentity",
                "declaredPricing",
                "capacityOutputTokens",
                "_parentRouteIdentities",
            ] {
                m.insert(key.into(), er.get(key).cloned().unwrap_or(Value::Null));
            }
            Value::Object(m)
        })
        .unwrap_or(Value::Null);
    identity.push(
        kobj.and_then(|o| o.get("_parentRouteIdentities"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    identity.push(quote_constraints);
    identity.push(output_tokens.cloned().unwrap_or(Value::Null));
    summary_request_key_from_identity(&Value::Array(identity))
}

pub fn summary_codex_resolve(
    pinned: &str,
    candidates: &[String],
    codex_providers: &HashSet<String>,
) -> String {
    let is_codex = |p: &str| !p.is_empty() && (p == "oauth_codex" || codex_providers.contains(p));
    if !pinned.is_empty() {
        return if is_codex(pinned) {
            pinned.to_owned()
        } else {
            String::new()
        };
    }
    for p in candidates {
        if is_codex(p) {
            return p.clone();
        }
    }
    String::new()
}

pub fn source_plan_budget_step(
    retained_tokens: i64,
    summary_output_budget: i64,
    dispatch_target: i64,
    budget_tokens: i64,
    summary_max_tokens: i64,
    has_folded_observations: bool,
) -> Value {
    let reserved_tokens = retained_tokens.saturating_add(summary_output_budget);
    if reserved_tokens <= dispatch_target {
        return json!({
            "action": "fit",
            "reservedTokens": reserved_tokens,
            "summaryOutputBudget": summary_output_budget,
        });
    }
    if budget_tokens <= 1 {
        let available = dispatch_target.saturating_sub(retained_tokens);
        if available >= summary_max_tokens {
            let next_sob = summary_output_budget.min(available);
            return json!({
                "action": "fit",
                "reservedTokens": retained_tokens.saturating_add(next_sob),
                "summaryOutputBudget": next_sob,
            });
        }
        return json!({
            "action": if has_folded_observations { "refuse" } else { "try_fold_continuity" },
            "reservedTokens": reserved_tokens,
        });
    }
    json!({
        "action": "shrink",
        "nextBudget": (budget_tokens / 2).max(1),
        "reservedTokens": reserved_tokens,
    })
}

pub fn steps_check_grant(
    step_exists: bool,
    step_kind: &str,
    step_needs_llm: bool,
    allow_kinds: &[String],
    allow_llm: bool,
) -> &'static str {
    if !step_exists {
        return "unknown";
    }
    if !allow_kinds.iter().any(|k| k == step_kind) {
        return "disallowed_kind";
    }
    if step_needs_llm && !allow_llm {
        return "disallowed_llm";
    }
    "run"
}

pub fn compact_persist_meta_prep(
    budget_decision: Option<&Value>,
    prompt_evidence: Option<&Value>,
    has_economics: bool,
    trigger: &str,
    summary_fallback: bool,
    summary_rejected: bool,
) -> Value {
    let mut cb = budget_decision
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(pe) = prompt_evidence.and_then(Value::as_object) {
        for (k, v) in pe {
            cb.insert(k.clone(), v.clone());
        }
    }
    let decision_kind = if has_economics {
        "economic"
    } else if trigger == "manual" {
        "manual"
    } else {
        "safety"
    };
    cb.insert(
        "decisionKind".into(),
        Value::String(decision_kind.to_owned()),
    );
    let implementation = if summary_fallback {
        "deterministic_recovery_receipt"
    } else if summary_rejected {
        "deterministic_task_state_projection"
    } else {
        "model_summary"
    };
    json!({
        "contextBudget": Value::Object(cb),
        "implementation": implementation,
    })
}

pub fn settlement_build_rounds(
    calls: &[Value],
    existing_compaction_count: usize,
    default_model: &str,
    default_provider: &str,
) -> Vec<Value> {
    let mut out = Vec::new();
    for (idx, call) in calls.iter().enumerate() {
        let Some(cobj) = call.as_object() else {
            continue;
        };
        let Some(usage) = cobj.get("usage").filter(|v| py_is_truthy(v)) else {
            continue;
        };
        let index = existing_compaction_count + 1 + idx;
        let model = cobj
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_model);
        let provider = cobj
            .get("provider_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_provider);
        let kind = cobj
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("SUMMARY")
            .to_uppercase();
        out.push(json!({
            "round": format!("compaction-{index}"),
            "kind": "compaction",
            "model": model,
            "provider_id": provider,
            "usage": usage.clone(),
            "tag": format!("COMPACTION-{kind}"),
        }));
    }
    out
}

pub fn summary_transport_validate_finish(finish_reason: Option<&str>) -> Value {
    let f = finish_reason.unwrap_or("").to_lowercase();
    let ok = matches!(
        f.as_str(),
        "stop" | "end_turn" | "stop_sequence" | "completed"
    );
    let err = if ok {
        String::new()
    } else if f.is_empty() {
        "summary_not_complete:missing_terminal".to_owned()
    } else {
        format!("summary_not_complete:{f}")
    };
    json!({"ok": ok, "error": err})
}

pub fn summary_transport_route_fields(metadata: &Value, summary_route: &Value) -> Value {
    let mobj = metadata.as_object();
    let robj = summary_route.as_object();
    let reason = robj
        .and_then(|o| o.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let declared_pricing = if reason == "main_after_auxiliary_route_refusal" {
        mobj.and_then(|o| o.get("offering_actual_pricing"))
            .filter(|v| py_is_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!({}))
    } else {
        robj.and_then(|o| o.get("declaredPricing"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let pick_str = |candidates: [Option<&Value>; 3]| -> Value {
        for c in candidates.into_iter().flatten() {
            if py_is_truthy(c) {
                return c.clone();
            }
        }
        Value::String(String::new())
    };
    let model_id = pick_str([
        mobj.and_then(|o| o.get("logical_model")),
        mobj.and_then(|o| o.get("model")),
        robj.and_then(|o| o.get("modelId")),
    ]);
    let provider_id = mobj
        .and_then(|o| o.get("provider_id"))
        .filter(|v| py_is_truthy(v))
        .or_else(|| robj.and_then(|o| o.get("providerId")))
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "declaredPricing": declared_pricing,
        "modelId": model_id,
        "providerId": provider_id,
    })
}

pub fn methods_summarize_turn_blob(messages: &[Value], indices: &[usize]) -> Value {
    let mut chunks = Vec::new();
    for &i in indices {
        let Some(msg_val) = messages.get(i) else {
            continue;
        };
        let Some(t) = crate::methods::content_str(msg_val) else {
            continue;
        };
        if !t.is_empty() && !crate::methods::already_compacted(&t) {
            let role = msg_val
                .as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            chunks.push(format!("[{role}] {t}"));
        }
    }
    let blob = chunks.join("\n\n").trim().to_owned();
    let usable = blob.chars().count() >= 400;
    json!({"blob": blob, "usable": usable})
}

pub fn faithful_openclaw_plan(ctx_window: i64, reserve: i64, total: i64) -> Value {
    faithful_openclaw_plan_full(ctx_window, reserve, total, None, 20_000, "", 0, false)
}

#[allow(clippy::too_many_arguments)]
pub fn faithful_openclaw_plan_full(
    ctx_window: i64,
    reserve: i64,
    total: i64,
    messages: Option<&[Value]>,
    keep_recent: usize,
    conv_id: &str,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    let threshold = ctx_window.saturating_sub(reserve).max(0);
    let trigger = total > threshold;
    let lid = if conv_id.is_empty() {
        "?"
    } else {
        char_prefix(conv_id, 12)
    };
    let mut out = json!({
        "threshold": threshold,
        "trigger": trigger,
        "prompt": "Summarize the earlier portion of this AI coding agent session into a compact entry so the agent can continue. IDENTIFIER PRESERVATION IS STRICT: reproduce every file path, opaque ID, symbol name, and error string EXACTLY — never paraphrase or invent identifiers. Cover the goal, what was done, key decisions, and what remains. Output only the summary.",
        "header": "[Compaction entry — earlier turns summarized (identifiers preserved)]",
        "skipLog": format!("[OpenClaw] conv={lid} under threshold ({total}≤{threshold}) — skip"),
    });
    if trigger {
        if let Some(msgs) = messages {
            let sel = crate::methods::select_middle_turns(
                msgs,
                keep_recent,
                1,
                1,
                cache_prefix_count,
                ignore_cache_prefix,
            );
            let turns = sel
                .get("turns")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let text = sel
                .get("renderedText")
                .and_then(Value::as_str)
                .unwrap_or("");
            let usable = !turns.is_empty() && char_len(text) >= 400;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("turns".into(), Value::Array(turns));
                obj.insert("renderedText".into(), Value::String(text.to_owned()));
                obj.insert("usable".into(), Value::Bool(usable));
            }
        }
    }
    out
}

pub fn summary_codex_resolve_full(
    pinned: &str,
    explicit_candidates: &[String],
    sticky_key: &str,
    model_hint: &str,
    slots: &[Value],
) -> String {
    let mut codex_providers: HashSet<String> = HashSet::new();
    let mut sticky_candidates: Vec<String> = Vec::new();
    let mut matching_all_codex = true;
    let mut matching_count = 0usize;
    let mut matching_providers: HashSet<String> = HashSet::new();

    for slot in slots {
        let Some(sobj) = slot.as_object() else {
            continue;
        };
        let provider_id = sobj.get("providerId").and_then(Value::as_str).unwrap_or("");
        let oauth = sobj.get("oauth").and_then(Value::as_str).unwrap_or("");
        if oauth == "codex" && !provider_id.is_empty() {
            codex_providers.insert(provider_id.to_owned());
        }
        if pinned.is_empty() && !sticky_key.is_empty() && oauth == "codex" {
            let aff = sobj
                .get("affinityKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            if aff == sticky_key && !provider_id.is_empty() {
                sticky_candidates.push(provider_id.to_owned());
            }
        }
        if pinned.is_empty() && !model_hint.is_empty() {
            let model = sobj.get("model").and_then(Value::as_str).unwrap_or("");
            let logical = sobj
                .get("logicalModel")
                .and_then(Value::as_str)
                .unwrap_or("");
            if model_hint == model || model_hint == logical {
                matching_count += 1;
                if oauth != "codex" {
                    matching_all_codex = false;
                } else if !provider_id.is_empty() {
                    matching_providers.insert(provider_id.to_owned());
                }
            }
        }
    }

    let mut all_candidates = explicit_candidates.to_vec();
    all_candidates.extend(sticky_candidates);
    if matching_count > 0 && matching_all_codex && matching_providers.len() == 1 {
        all_candidates.extend(matching_providers);
    }
    summary_codex_resolve(pinned, &all_candidates, &codex_providers)
}

#[allow(clippy::too_many_arguments)]
pub fn routing_join_buckets(
    profiles: &[Value],
    groups: &[Value],
    owner: &Value,
    tenant: &Value,
    pin: &str,
    provider: &str,
    allow_mixed_scope: bool,
    excluded_caps: &HashSet<String>,
) -> Vec<Value> {
    let mut index: std::collections::HashMap<(String, String, String), Vec<usize>> =
        std::collections::HashMap::new();
    for (pidx, profile) in profiles.iter().enumerate() {
        let Some(pobj) = profile.as_object() else {
            continue;
        };
        if pobj.get("enabled") != Some(&Value::Bool(true)) {
            continue;
        }
        let Some(prov) = pobj.get("provenance").and_then(Value::as_object) else {
            continue;
        };
        if prov.get("source").and_then(Value::as_str) != Some("model_routing_v2")
            || prov.get("identityState").and_then(Value::as_str) != Some("confirmed")
            || prov.get("ownerUserId") != Some(owner)
            || prov.get("tenantId") != Some(tenant)
        {
            continue;
        }
        let k = (
            pobj.get("providerId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            prov.get("offeringId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            pobj.get("modelId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        );
        index.entry(k).or_default().push(pidx);
    }

    let mut out = Vec::new();
    for group in groups {
        let Some(gobj) = group.as_object() else {
            continue;
        };
        let key0 = gobj.get("pin").and_then(Value::as_str).unwrap_or("");
        let key1 = gobj.get("model").and_then(Value::as_str).unwrap_or("");
        let members = gobj
            .get("members")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if key0.is_empty() || key1.is_empty() || members.is_empty() {
            continue;
        }
        let mut joined: Vec<(usize, usize)> = Vec::new();
        let mut scopes: HashSet<(String, String, String)> = HashSet::new();
        let mut valid = true;
        for m in members {
            let Some(mobj) = m.as_object() else {
                valid = false;
                break;
            };
            let slot_idx = mobj.get("slotIdx").and_then(Value::as_u64).unwrap_or(0) as usize;
            let actual_provider = mobj
                .get("actualProvider")
                .and_then(Value::as_str)
                .unwrap_or("");
            let offering_id = mobj.get("offeringId").and_then(Value::as_str).unwrap_or("");
            let caps: HashSet<&str> = mobj
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let req_scoped = mobj
                .get("requestScoped")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let slot_owner_matches = mobj.get("ownerUserId") == Some(owner);
            let matches = index.get(&(
                actual_provider.to_owned(),
                offering_id.to_owned(),
                key1.to_owned(),
            ));
            let has_non_chat = caps.iter().any(|c| excluded_caps.contains(*c));
            if (!provider.is_empty() && provider != key0 && provider != actual_provider)
                || !slot_owner_matches
                || (req_scoped && pin.is_empty())
                || !caps.contains("text")
                || has_non_chat
                || matches.map(Vec::len) != Some(1)
            {
                valid = false;
                break;
            }
            let pidx = matches.unwrap()[0];
            let access = profiles[pidx]
                .as_object()
                .and_then(|o| o.get("provenance"))
                .and_then(Value::as_object)
                .and_then(|p| p.get("providerAccessId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if access.is_empty() {
                valid = false;
                break;
            }
            let billing = mobj
                .get("billing")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("token_api");
            scopes.insert((
                actual_provider.to_owned(),
                access.to_owned(),
                billing.to_owned(),
            ));
            joined.push((slot_idx, pidx));
        }
        if !valid {
            continue;
        }
        let pairs: Vec<Value> = joined.into_iter().map(|(s, p)| json!([s, p])).collect();
        if scopes.len() == 1 {
            let (ap, acc, bil) = scopes.into_iter().next().unwrap();
            out.push(json!({
                "key": [key0, key1],
                "pairs": pairs,
                "scope": [ap, acc, bil],
                "nativeOnly": false,
            }));
        } else if allow_mixed_scope {
            out.push(json!({
                "key": [key0, key1],
                "pairs": pairs,
                "scope": ["", "", "token_api"],
                "nativeOnly": true,
            }));
        }
    }
    out
}
