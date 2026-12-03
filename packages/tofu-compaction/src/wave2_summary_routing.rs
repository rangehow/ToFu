//! Wave 2 pure-Rust ops for `_layer2/_summary.py`, `_summary_routing.py`,
//! `_auxiliary_route.py`, `_layer2/_summary_input.py`, `_layer2/_summary_transport.py`,
//! `_summary_budget.py`, `_summary_cost.py`, and `_summary_failure.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::common::{
    char_len, estimate_msg_tokens, human_size, py_is_truthy, strict_int, val_to_py_str_or_empty,
};
use crate::continuity::{
    build_continuity, fold_continuity, observation_key, render_continuity,
    render_folded_observations,
};
use crate::layer2_helpers::{bucket_aa, strip_analysis, summary_route_matches_quote};
use crate::orchestration_helpers::{summary_build_request_key, summary_transport_validate_finish};
use crate::prompt::{
    build_summary_user_content, extract_latest_assistant_conclusions, format_messages_for_summary,
    receipt_body_from_text,
};
use crate::routing_policy::{
    filter_auxiliary_profiles, pick_best_auxiliary_index, rank_legacy_candidates,
};
use crate::summary_cost::{aggregate_summary_cost_calls, unknown_cost, validate_recorded_cost};
use crate::summary_failure::{
    failure_matches_attempts, validate_summary_attempts, validate_summary_failure,
    MAX_SUMMARY_ATTEMPTS, SUMMARY_FAILURE_CODE, TRANSIENT_AUTH_ISSUES,
};
use crate::summary_policy::{
    summary_input_build_ledger, summary_input_history_budget, summary_input_pullback_boundary,
    summary_input_split_user_cut, summary_main_fallback_route, PASS_CONTINUES,
};

fn py_str_opt(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// _layer2/_summary.py (5 ops)
// ---------------------------------------------------------------------------

/// Evaluate the initial route, budget, authority, quote, and identity-conflict gates.
pub fn summary_initial_route_gate(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_obj = json!({});
    let summary_route = get("summary_route").unwrap_or(&empty_obj);
    let robj = summary_route.as_object();
    let fallback_model = get("fallback_model").and_then(Value::as_str).unwrap_or("");
    let model = robj
        .and_then(|o| o.get("modelId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_model)
        .to_owned();

    let mut dispatch_output_tokens = get("dispatch_output_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if robj
        .and_then(|o| o.get("requestOwned"))
        .is_some_and(py_is_truthy)
    {
        if let Some(cap) = robj
            .and_then(|o| o.get("capacityOutputTokens"))
            .and_then(Value::as_i64)
        {
            dispatch_output_tokens = dispatch_output_tokens.min(cap);
        }
    }

    let is_bounded = get("is_bounded").is_some_and(py_is_truthy);
    let has_aborted_key = get("has_aborted_key").is_some_and(py_is_truthy);
    let needs_budget = is_bounded || has_aborted_key;
    let expected_route = get("expected_route").filter(|v| !v.is_null());

    let request_key = if is_bounded {
        let empty_vec: Vec<Value> = Vec::new();
        let messages = get("messages")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec);
        let model_val = if model.is_empty() {
            None
        } else {
            Some(Value::String(model.clone()))
        };
        let out_tok_val = Value::from(dispatch_output_tokens);
        Some(summary_build_request_key(
            messages,
            get("owner_user_id"),
            summary_route,
            model_val.as_ref(),
            get("pinned_provider"),
            get("codex_provider").and_then(Value::as_str).unwrap_or(""),
            get("compaction_cfg"),
            expected_route,
            Some(&out_tok_val),
        ))
    } else {
        None
    };

    let tag = get("tag").and_then(Value::as_str).unwrap_or("[Summary]");
    let aborted = get("aborted").is_some_and(py_is_truthy);
    if needs_budget && (aborted || model.is_empty()) {
        return json!({
            "action": "abort",
            "model": model,
            "dispatchOutputTokens": dispatch_output_tokens,
            "requestKey": request_key,
            "needsBudget": needs_budget,
            "failureReason": Value::Null,
            "logMessage": Value::Null,
            "logLevel": Value::Null,
        });
    }

    if get("authority_changed").is_some_and(py_is_truthy) {
        return json!({
            "action": "abort",
            "model": model,
            "dispatchOutputTokens": dispatch_output_tokens,
            "requestKey": request_key,
            "needsBudget": needs_budget,
            "failureReason": "summary_route_revalidation_failed",
            "logMessage": format!(
                "{tag} Summary authority changed during initial selection; preserving source without dispatch"
            ),
            "logLevel": "info",
        });
    }

    if let Some(er) = expected_route {
        if !summary_route_matches_quote(summary_route, er) {
            return json!({
                "action": "abort",
                "model": model,
                "dispatchOutputTokens": dispatch_output_tokens,
                "requestKey": request_key,
                "needsBudget": needs_budget,
                "failureReason": "summary_route_revalidation_failed",
                "logMessage": format!(
                    "{tag} Summary route/quote changed since preflight; preserving source without dispatch"
                ),
                "logLevel": "info",
            });
        }
    }

    let route_reason = robj
        .and_then(|o| o.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if matches!(
        route_reason,
        "conflicting_provider_pins"
            | "conflicting_tenant_identity"
            | "native_parent_route_unready"
            | "parent_route_changed"
    ) {
        return json!({
            "action": "abort",
            "model": model,
            "dispatchOutputTokens": dispatch_output_tokens,
            "requestKey": request_key,
            "needsBudget": needs_budget,
            "failureReason": "summary_route_revalidation_failed",
            "logMessage": format!(
                "{tag} Summary route identity conflict ({route_reason}); keeping source intact"
            ),
            "logLevel": "warning",
        });
    }

    let dispatch_options = if !model.is_empty() {
        json!({
            "prefer_model": model,
            "strict_model": true,
            "thinking_enabled": false,
        })
    } else {
        json!({
            "thinking_enabled": false,
        })
    };

    json!({
        "action": "proceed",
        "model": model,
        "dispatchOutputTokens": dispatch_output_tokens,
        "requestKey": request_key,
        "needsBudget": needs_budget,
        "dispatchOptions": dispatch_options,
    })
}

/// Decide whether summary requalification is permitted and how to apply a requalified candidate.
pub fn summary_plan_reroute_decision(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let expected_route_is_none = get("expected_route_is_none").is_some_and(py_is_truthy);
    let iobj = get("initial_route").and_then(Value::as_object);
    let attempts_len = get("attempts_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    let observed_work = get("observed_provider_work").is_some_and(py_is_truthy);
    let transport_completed = get("transport_completed").is_some_and(py_is_truthy);
    let aborted = get("aborted").is_some_and(py_is_truthy);
    let authority_matches = get("authority_matches").is_some_and(py_is_truthy);

    let may_requalify = expected_route_is_none
        && iobj
            .and_then(|o| o.get("requestOwned"))
            .is_some_and(py_is_truthy)
        && iobj.and_then(|o| o.get("policy")).and_then(Value::as_str) == Some("aa-cheapest")
        && attempts_len < MAX_SUMMARY_ATTEMPTS
        && !(observed_work || transport_completed)
        && !aborted
        && authority_matches;

    let checked_groups = get("checked_groups").and_then(Value::as_i64).unwrap_or(0);
    let eligible_checks = get("eligible_checks").and_then(Value::as_i64).unwrap_or(1);
    let allow_qualified_main = get("allow_qualified_main").is_some_and(py_is_truthy);
    let phase = get("phase")
        .and_then(Value::as_str)
        .unwrap_or("can_reselect");

    if phase == "can_reselect" {
        let can_reselect =
            may_requalify && (checked_groups < eligible_checks || allow_qualified_main);
        return json!({
            "mayRequalify": may_requalify,
            "canReselect": can_reselect,
        });
    }

    let candidate = get("candidate").filter(|v| !v.is_null());
    let Some(cand) = candidate else {
        return json!({"action": "stop", "mayRequalify": may_requalify});
    };
    if !may_requalify {
        return json!({"action": "stop", "mayRequalify": false});
    }
    let Some(cobj) = cand.as_object() else {
        return json!({"action": "stop", "mayRequalify": may_requalify});
    };
    if !cobj.get("requestOwned").is_some_and(py_is_truthy) {
        if allow_qualified_main {
            return json!({"action": "try_qualified_main", "mayRequalify": may_requalify});
        }
        return json!({"action": "stop", "mayRequalify": may_requalify});
    }
    if checked_groups >= eligible_checks {
        return json!({"action": "stop", "mayRequalify": may_requalify});
    }
    let orig_allowance = get("original_output_allowance")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cap = cobj
        .get("capacityOutputTokens")
        .and_then(Value::as_i64)
        .unwrap_or(orig_allowance);
    let allowance = orig_allowance.min(cap);
    let model = cobj
        .get("modelId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    json!({
        "action": "use_route",
        "mayRequalify": may_requalify,
        "route": cand,
        "model": model,
        "allowance": allowance,
    })
}

/// Evaluate and build a main-route fallback candidate (`_fall_back_to_main_route`).
pub fn summary_apply_qualified_main(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let main_fallback_used = get("main_fallback_used").is_some_and(py_is_truthy);
    let main_model = get("main_model").and_then(Value::as_str).unwrap_or("");
    let main_pin = get("main_pin").and_then(Value::as_str).unwrap_or("");
    let may_requalify = get("may_requalify").is_some_and(py_is_truthy);
    if main_fallback_used || main_model.is_empty() || main_pin.is_empty() || !may_requalify {
        return json!({"ok": false});
    }

    let initial_policy = get("initial_policy").and_then(Value::as_str).unwrap_or("");
    let main_slots_oauth: Vec<String> = get("main_slots_oauth")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| v.as_str().unwrap_or("").to_owned())
                .collect()
        })
        .unwrap_or_default();
    let excluded_resolvers: Vec<String> = get("excluded_resolvers")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| v.as_str().unwrap_or("").to_owned())
                .collect()
        })
        .unwrap_or_default();

    let Some(mut candidate) = summary_main_fallback_route(
        main_model,
        main_pin,
        initial_policy,
        &main_slots_oauth,
        &excluded_resolvers,
    ) else {
        return json!({"ok": false});
    };

    let mut allowance = get("original_output_allowance")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    if let Some(qobj) = get("qualified").and_then(Value::as_object) {
        let Some(q_allow) = qobj
            .get("_mainRecoveryOutputTokens")
            .and_then(strict_int)
            .filter(|&a| a > 0)
        else {
            return json!({"ok": false});
        };
        let q_model = qobj.get("modelId").and_then(Value::as_str).unwrap_or("");
        let q_prov = qobj.get("providerId").and_then(Value::as_str).unwrap_or("");
        if q_model != main_model || q_prov != main_pin {
            return json!({"ok": false});
        }
        allowance = q_allow;
        if let Some(cobj) = candidate.as_object_mut() {
            cobj.insert(
                "reason".into(),
                Value::String("main_after_auxiliary_route_refusal".into()),
            );
            cobj.insert("capacityOutputTokens".into(), Value::from(allowance));
        }
    }

    json!({
        "ok": true,
        "route": candidate,
        "model": main_model,
        "allowance": allowance,
    })
}

/// Handle `LocalRequestPreparationError` inside `_generate_query_aware_summary`.
pub fn summary_handle_local_prep_error(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let provider_reached = get("provider_reached").is_some_and(py_is_truthy);
    let observed_work = get("observed_provider_work").is_some_and(py_is_truthy);
    let transport_completed = get("transport_completed").is_some_and(py_is_truthy);
    let unsent = !provider_reached && !observed_work && !transport_completed;

    let is_login_required = get("is_login_required").is_some_and(py_is_truthy);
    let is_cred_unavailable = get("is_cred_unavailable").is_some_and(py_is_truthy);
    let sign_in_required = unsent && is_login_required;

    let safe = if unsent && is_cred_unavailable {
        validate_summary_failure(&json!({
            "code": SUMMARY_FAILURE_CODE,
            "authIssue": get("cause_reason").cloned().unwrap_or(Value::Null),
            "credentialSource": get("cause_credential_source").cloned().unwrap_or(Value::Null),
            "providerReached": false,
        }))
    } else {
        None
    };

    if safe.is_none() && !sign_in_required {
        return json!({"reraise": true});
    }

    let robj = get("summary_route").and_then(Value::as_object);
    let model = robj
        .and_then(|o| o.get("modelId"))
        .filter(|v| py_is_truthy(v))
        .or_else(|| get("model"))
        .cloned()
        .unwrap_or(Value::Null);
    let provider_id = robj
        .and_then(|o| o.get("providerId"))
        .filter(|v| py_is_truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));

    let mut attempt = Map::new();
    attempt.insert("modelId".into(), model);
    attempt.insert("providerId".into(), provider_id);
    attempt.insert("status".into(), Value::String("failed".into()));
    attempt.insert("providerReached".into(), Value::Bool(false));

    let failure_reason = if let Some(ref s) = safe {
        if let Some(sobj) = s.as_object() {
            if let Some(ai) = sobj.get("authIssue") {
                attempt.insert("authIssue".into(), ai.clone());
            }
            if let Some(cs) = sobj.get("credentialSource") {
                attempt.insert("credentialSource".into(), cs.clone());
            }
        }
        SUMMARY_FAILURE_CODE
    } else {
        "summary_dispatch_failed"
    };

    let cause_transient = get("cause_transient").is_some_and(py_is_truthy);
    let reroutable = sign_in_required || cause_transient;
    let tag = get("tag").and_then(Value::as_str).unwrap_or("[Summary]");

    json!({
        "reraise": false,
        "failureEvidence": safe.unwrap_or(Value::Null),
        "failureReason": failure_reason,
        "attempt": Value::Object(attempt),
        "reroutable": reroutable,
        "signInRequired": sign_in_required,
        "signInExhausted": {
            "failureReason": "summary_permission_denied",
            "failureEvidence": {"code": "summary_permission_denied"},
            "logMessage": format!(
                "{tag} Summary route requires subscription sign-in and no independent route qualified (will keep messages intact)"
            ),
        },
    })
}

/// Finalize summary output (`post_strip` or `finalize_shaped` phase).
pub fn summary_finalize_output_verdict(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let phase = get("phase").and_then(Value::as_str).unwrap_or("post_strip");
    let tag = get("tag").and_then(Value::as_str).unwrap_or("[Summary]");

    if phase == "finalize_shaped" {
        let Some(s) = get("content").and_then(Value::as_str) else {
            return json!({
                "ok": false,
                "text": Value::Null,
                "logMessages": [{
                    "level": "warning",
                    "message": format!("{tag} Summary model returned empty or non-text content"),
                }],
            });
        };
        let processed = s.trim();
        if processed.is_empty() {
            return json!({
                "ok": false,
                "text": Value::Null,
                "logMessages": [{
                    "level": "warning",
                    "message": format!("{tag} Summary became empty after post-processing"),
                }],
            });
        }
        let advisory_max = get("advisory_max_chars")
            .and_then(Value::as_u64)
            .unwrap_or(8_800) as usize;
        let len = char_len(processed);
        let uobj = get("usage").and_then(Value::as_object);
        let in_tok = uobj
            .and_then(|u| u.get("prompt_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let out_tok = uobj
            .and_then(|u| u.get("completion_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut logs = Vec::new();
        if len > advisory_max {
            logs.push(json!({
                "level": "info",
                "message": format!(
                    "{tag} Complete summary exceeds advisory target ({len} chars); preserving tail for candidate validation"
                ),
            }));
        }
        logs.push(json!({
            "level": "info",
            "message": format!("{tag} Summary generated: {len} chars  in={in_tok}  out={out_tok} tokens"),
        }));
        return json!({
            "ok": true,
            "text": processed,
            "logMessages": logs,
        });
    }

    // post_strip
    let stripped = get("content").and_then(Value::as_str).map(strip_analysis);
    let mut dispatch_succeeded = stripped.as_deref().is_some_and(|s| !s.trim().is_empty());
    let (failure_reason, failure_evidence) = if !dispatch_succeeded {
        (
            Value::String("summary_empty".into()),
            json!({"code": "summary_empty"}),
        )
    } else {
        (Value::Null, Value::Null)
    };
    let budget_aborted = get("budget_aborted").is_some_and(py_is_truthy);
    if budget_aborted {
        dispatch_succeeded = false;
    }
    json!({
        "stripped": stripped.map(Value::String).unwrap_or_else(|| get("content").cloned().unwrap_or(Value::Null)),
        "dispatchSucceeded": dispatch_succeeded,
        "failureReason": failure_reason,
        "failureEvidence": failure_evidence,
        "aborted": budget_aborted,
    })
}

// ---------------------------------------------------------------------------
// _summary_routing.py (4 ops)
// ---------------------------------------------------------------------------

/// Evaluate main bucket provenance, pin conflicts, subscription/paid branching, and pricing baseline.
pub fn routing_evaluate_main_bucket(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let mut result = get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let main_key_provider = get("main_key_provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    result.insert(
        "providerId".into(),
        Value::String(main_key_provider.to_owned()),
    );

    if let Some(ip) = get("issued_parent").and_then(Value::as_object) {
        if let Some(ri) = ip.get("routeIdentity") {
            result.insert("routeIdentity".into(), ri.clone());
        }
        if let Some(pi) = get("parent_identities") {
            result.insert("_parentRouteIdentities".into(), pi.clone());
        }
        let expected_rev = ip
            .get("routeIdentity")
            .and_then(Value::as_object)
            .and_then(|r| r.get("revision"));
        let member_revisions = get("member_revisions")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if member_revisions.iter().any(|rev| Some(rev) != expected_rev) {
            result.insert(
                "reason".into(),
                Value::String("parent_route_changed".into()),
            );
            return json!({"action": "return", "result": Value::Object(result)});
        }
    }

    let mut allowed: HashSet<String> = HashSet::new();
    allowed.insert(main_key_provider.to_owned());
    if let Some(mps) = get("member_providers").and_then(Value::as_array) {
        for mp in mps {
            if let Some(s) = mp.as_str() {
                allowed.insert(s.to_owned());
            }
        }
    }
    if let Some(restrictions) = get("restrictions").and_then(Value::as_array) {
        for r in restrictions {
            if let Some(s) = r.as_str() {
                if !s.is_empty() && !allowed.contains(s) {
                    result.insert(
                        "reason".into(),
                        Value::String("conflicting_provider_pins".into()),
                    );
                    return json!({"action": "return", "result": Value::Object(result)});
                }
            }
        }
    }

    let empty_vec: Vec<Value> = Vec::new();
    let main_prices = get("main_prices")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let mut min_cost: Option<f64> = None;
    let mut max_entry: Option<(f64, Value)> = None;
    for entry in main_prices {
        let Some(eobj) = entry.as_object() else {
            continue;
        };
        let Some(cost) = eobj.get("cost").and_then(Value::as_f64) else {
            continue;
        };
        let basis = eobj.get("basis").cloned().unwrap_or_else(|| json!({}));
        min_cost = Some(min_cost.map_or(cost, |c| c.min(cost)));
        if max_entry.as_ref().is_none_or(|(mc, _)| cost > *mc) {
            max_entry = Some((cost, basis));
        }
    }

    let billing = get("main_scope_billing")
        .and_then(Value::as_str)
        .unwrap_or("token_api");
    let disabled = get("disabled").is_some_and(py_is_truthy);
    let policy = get("policy").and_then(Value::as_str).unwrap_or("main");

    if billing != "token_api" {
        result.insert(
            "reason".into(),
            Value::String("subscription_route_preserved".into()),
        );
        result.insert(
            "costBasis".into(),
            json!({"source": "subscription_unpriced"}),
        );
        if disabled {
            result.insert("policy".into(), Value::String("main".into()));
            result.insert(
                "reason".into(),
                Value::String("disable_model_fallback".into()),
            );
            return json!({"action": "return", "result": Value::Object(result)});
        }
        if policy == "main" {
            return json!({"action": "return", "result": Value::Object(result)});
        }
        return json!({
            "action": "try_aux_subscription",
            "result": Value::Object(result),
            "mainCost": min_cost,
        });
    }

    if let Some((mc, mb)) = max_entry {
        result.insert("projectedCostUsd".into(), json!(mc));
        result.insert("costBasis".into(), mb);
    }
    if disabled {
        result.insert("policy".into(), Value::String("main".into()));
        result.insert(
            "reason".into(),
            Value::String("disable_model_fallback".into()),
        );
        return json!({"action": "return", "result": Value::Object(result)});
    }
    if policy == "main" {
        return json!({"action": "return", "result": Value::Object(result)});
    }

    json!({
        "action": "try_aux_paid",
        "result": Value::Object(result),
        "mainCost": min_cost,
    })
}

/// Resolve post-auxiliary native response and legacy same-pin AA fallback in `select_summary_route`.
pub fn routing_resolve_legacy_fallback(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let mut result = get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let has_exclusions = get("has_exclusions").is_some_and(py_is_truthy);
    let has_excluded_identities = get("has_excluded_identities").is_some_and(py_is_truthy);

    if let Some(nobj) = get("native").and_then(Value::as_object) {
        if nobj.get("requestOwned").is_some_and(py_is_truthy)
            || nobj.get("reason").and_then(Value::as_str) == Some("parent_route_changed")
        {
            return json!({"action": "return_native"});
        }
        if has_excluded_identities
            && nobj
                .get("_exhaustedAuxiliarySupply")
                .is_some_and(py_is_truthy)
        {
            return json!({"action": "qualify_exhausted_main"});
        }
        if let Some(rr) = nobj.get("_requestRoute").filter(|v| py_is_truthy(v)) {
            result.insert("_requestRoute".into(), rr.clone());
        }
    }

    if has_exclusions || has_excluded_identities {
        result.insert(
            "reason".into(),
            Value::String("no_remaining_authorized_auxiliary_route".into()),
        );
        return json!({"action": "return", "result": Value::Object(result)});
    }
    if get("main_native_only").is_some_and(py_is_truthy) {
        result.insert(
            "reason".into(),
            Value::String("main_route_unresolved".into()),
        );
        return json!({"action": "return", "result": Value::Object(result)});
    }
    if !get("main_fits_capacity").is_some_and(py_is_truthy) {
        result.insert(
            "reason".into(),
            Value::String("main_capacity_unqualified".into()),
        );
        return json!({"action": "return", "result": Value::Object(result)});
    }
    if !get("has_main_prices").is_some_and(py_is_truthy) {
        result.insert("reason".into(), Value::String("main_price_unknown".into()));
        return json!({"action": "return", "result": Value::Object(result)});
    }

    if let Some(candidates) = get("candidates").and_then(Value::as_array) {
        let main_cost = get("main_cost").and_then(Value::as_f64).unwrap_or(0.0);
        if let Some(chosen) = rank_legacy_candidates(candidates, main_cost) {
            if let Some(cobj) = chosen.as_object() {
                for (k, v) in cobj {
                    result.insert(k.clone(), v.clone());
                }
            }
            return json!({"action": "return", "result": Value::Object(result)});
        }
        result.insert(
            "reason".into(),
            Value::String("no_eligible_cheaper_aa_route".into()),
        );
        return json!({"action": "return", "result": Value::Object(result)});
    }

    json!({
        "action": "collect_legacy_candidates",
        "result": Value::Object(result),
    })
}

/// Exact port of `_summary_routing._qualify_exhausted_main`.
pub fn routing_qualify_exhausted_main(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let route = get("route").cloned().unwrap_or_else(|| json!({}));
    let Some(robj) = route.as_object() else {
        return route;
    };
    let has_exclusions = get("has_exclusions").is_some_and(py_is_truthy);
    let pin = get("pin").and_then(Value::as_str).unwrap_or("");
    let supply = robj
        .get("_exhaustedAuxiliarySupply")
        .and_then(Value::as_array);
    let route_prov = robj.get("providerId").and_then(Value::as_str).unwrap_or("");
    let Some(sup) = supply.filter(|a| a.len() == 2) else {
        return route;
    };
    if !has_exclusions || pin.is_empty() || route_prov != pin {
        return route;
    }
    let revision = &sup[0];
    let input_tokens = get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
    let target = get("target").and_then(Value::as_i64).unwrap_or(0);
    let mut allowance = get("allowance").and_then(Value::as_i64).unwrap_or(0);
    let members = get("members")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for m in members {
        let Some(mobj) = m.as_object() else {
            return route;
        };
        if let Some(issued_rev) = mobj.get("issuedRevision").filter(|v| !v.is_null()) {
            if issued_rev != revision {
                return route;
            }
        }
        let slot_win = mobj.get("slotWindow").and_then(Value::as_i64).unwrap_or(0);
        let prof_win = mobj
            .get("profileWindow")
            .and_then(strict_int)
            .filter(|&v| v >= 0)
            .unwrap_or(0);
        let window = slot_win.min(prof_win);
        let clamped_max = mobj
            .get("clampedMaxTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        allowance = allowance.min((window - input_tokens).min(clamped_max));
        if allowance < target {
            return route;
        }
    }

    let mut out = robj.clone();
    out.insert("_mainRecoveryOutputTokens".into(), Value::from(allowance));
    Value::Object(out)
}

/// Pre-check for `_select_with_absent_legacy_main`.
pub fn routing_absent_legacy_main_check(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let mut result = get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let pin = get("pin").and_then(Value::as_str).unwrap_or("");
    let model = result
        .get("modelId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let mut distinct: HashSet<String> = HashSet::new();
    for key in [
        "task_provider_id",
        "config_provider_id_camel",
        "config_provider_id",
    ] {
        if let Some(s) = get(key).and_then(Value::as_str) {
            if !s.is_empty() && s != pin {
                distinct.insert(s.to_owned());
            }
        }
    }
    if distinct.len() > 1 {
        result.insert(
            "reason".into(),
            Value::String("conflicting_provider_pins".into()),
        );
        return json!({"action": "return", "result": Value::Object(result)});
    }
    let config_model = get("config_model").and_then(Value::as_str).unwrap_or("");
    if !config_model.is_empty() && config_model != model {
        return json!({"action": "return", "result": Value::Object(result)});
    }
    json!({"action": "check_dispatcher", "result": Value::Object(result)})
}

// ---------------------------------------------------------------------------
// _auxiliary_route.py (2 coarse ops)
// ---------------------------------------------------------------------------

/// Combined parent revision check, auxiliary profile filter, and per-profile AA extraction.
pub fn routing_aux_filter_and_aa(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let profiles = get("profiles")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let owner = get("owner").unwrap_or(&Value::Null);
    let tenant = get("tenant").and_then(Value::as_str).unwrap_or("");
    let authority_revision = get("authority_revision").unwrap_or(&Value::Null);
    let parent_route_identities = get("parent_route_identities")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);

    for ident in parent_route_identities {
        if ident.as_object().and_then(|o| o.get("revision")) != Some(authority_revision) {
            return json!({
                "parentRouteChanged": true,
                "kept": [],
            });
        }
    }

    let parent_offering_ids: HashSet<String> = get("parent_offering_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let kept_indices = filter_auxiliary_profiles(
        profiles,
        owner,
        tenant,
        authority_revision,
        &parent_offering_ids,
    );

    let kept: Vec<Value> = kept_indices
        .into_iter()
        .map(|idx| {
            let prof = &profiles[idx];
            let pobj = prof.as_object();
            let provider_id = pobj
                .and_then(|o| o.get("providerId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let offering_id = pobj
                .and_then(|o| o.get("provenance"))
                .and_then(Value::as_object)
                .and_then(|pr| pr.get("offeringId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let aa_score = bucket_aa(std::slice::from_ref(prof))
                .and_then(|v| v.get("score").cloned())
                .unwrap_or(Value::Null);
            json!({
                "index": idx,
                "providerId": provider_id,
                "offeringId": offering_id,
                "aaScore": aa_score,
            })
        })
        .collect();

    json!({
        "parentRouteChanged": false,
        "kept": kept,
    })
}

/// Combined leader selection, `_requestRoute` attachment, usable selection, and result finalization.
pub fn routing_aux_select_and_finalize(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let mut result = get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let empty_vec: Vec<Value> = Vec::new();
    let candidates = get("candidates")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let authority_revision = get("authority_revision").cloned().unwrap_or(Value::Null);
    let parent_route_identities = get("parent_route_identities")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let input_tokens = get("input_tokens").and_then(Value::as_i64).unwrap_or(0);

    let exhaust = |mut res: Map<String, Value>| -> Value {
        res.insert(
            "reason".into(),
            Value::String("no_qualified_authorized_auxiliary_route".into()),
        );
        if !parent_route_identities.is_empty() {
            res.insert(
                "_exhaustedAuxiliarySupply".into(),
                json!([authority_revision.clone(), parent_route_identities.clone()]),
            );
        }
        json!({"result": Value::Object(res), "exhausted": true})
    };

    if candidates.is_empty() {
        return exhaust(result);
    }

    let all_rows: Vec<Value> = candidates
        .iter()
        .map(|c| {
            c.as_object()
                .and_then(|o| o.get("rankRow"))
                .cloned()
                .unwrap_or_else(|| json!({}))
        })
        .collect();
    let leader_idx = pick_best_auxiliary_index(&all_rows).unwrap_or(0);
    let leader = &candidates[leader_idx];
    let leader_usable = leader
        .as_object()
        .and_then(|o| o.get("usable"))
        .is_some_and(py_is_truthy);

    if !leader_usable {
        if let Some(lobj) = leader.as_object() {
            let lead_cost = lobj.get("cost").filter(|v| !v.is_null());
            let declared_pricing = if lead_cost.is_some() {
                lobj.get("actualPricing").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            result.insert(
                "_requestRoute".into(),
                json!({
                    "requestOwned": true,
                    "modelId": lobj.get("modelId").cloned().unwrap_or(Value::Null),
                    "providerId": lobj.get("providerId").cloned().unwrap_or(Value::Null),
                    "routeIdentity": lobj.get("identity").cloned().unwrap_or(Value::Null),
                    "declaredPricing": declared_pricing,
                    "capacityOutputTokens": lobj.get("actualCapacity").cloned().unwrap_or(json!(0)),
                }),
            );
        }
    }

    let usable: Vec<&Value> = candidates
        .iter()
        .filter(|c| {
            c.as_object()
                .and_then(|o| o.get("usable"))
                .is_some_and(py_is_truthy)
        })
        .collect();
    if usable.is_empty() {
        return exhaust(result);
    }

    let usable_rows: Vec<Value> = usable
        .iter()
        .map(|c| {
            c.as_object()
                .and_then(|o| o.get("rankRow"))
                .cloned()
                .unwrap_or_else(|| json!({}))
        })
        .collect();
    let best_idx = pick_best_auxiliary_index(&usable_rows).unwrap_or(0);
    let best = usable[best_idx];
    if let Some(bobj) = best.as_object() {
        let mut evidence = bobj
            .get("evidence")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        evidence.insert("eligibleRoutes".into(), Value::from(usable.len()));
        let cost = bobj.get("cost").cloned().unwrap_or(Value::Null);
        let declared_pricing = if !cost.is_null() {
            bobj.get("actualPricing").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        result.insert(
            "_auxiliaryWitnessCount".into(),
            Value::from(candidates.len()),
        );
        result.insert(
            "modelId".into(),
            bobj.get("modelId").cloned().unwrap_or(Value::Null),
        );
        result.insert(
            "providerId".into(),
            bobj.get("providerId").cloned().unwrap_or(Value::Null),
        );
        result.insert("requestOwned".into(), Value::Bool(true));
        result.insert(
            "routeIdentity".into(),
            bobj.get("identity").cloned().unwrap_or(Value::Null),
        );
        result.insert(
            "reason".into(),
            Value::String("authorized_auxiliary_resource_policy".into()),
        );
        result.insert("projectedCostUsd".into(), cost);
        result.insert(
            "costBasis".into(),
            bobj.get("basis").cloned().unwrap_or_else(|| json!({})),
        );
        result.insert("selectionBasis".into(), Value::Object(evidence));
        result.insert("declaredPricing".into(), declared_pricing);
        result.insert(
            "maximumCostUsd".into(),
            bobj.get("maximumCost").cloned().unwrap_or(Value::Null),
        );
        result.insert("inputTokens".into(), Value::from(input_tokens));
        result.insert(
            "capacityOutputTokens".into(),
            bobj.get("actualCapacity").cloned().unwrap_or(json!(0)),
        );
        result.insert(
            "_parentRouteIdentities".into(),
            Value::Array(parent_route_identities),
        );
    }

    json!({
        "result": Value::Object(result),
        "exhausted": false,
    })
}

// ---------------------------------------------------------------------------
// _layer2/_summary_input.py (3 ops)
// ---------------------------------------------------------------------------

struct ComposedSummaryInput {
    prompt: Vec<Value>,
    ledger: Value,
    formatted_ledger: String,
    history_budget: i64,
    rendered_chars: usize,
    full_chars: usize,
}

#[allow(clippy::too_many_arguments)]
fn compose_summary_input_internal(
    messages: &[Value],
    reconstructed_rounds: Option<&[Value]>,
    task: Option<&Value>,
    owner_key: &str,
    continuity_fold: &HashSet<String>,
    char_budget: i64,
    current_query: &str,
    anchor_text: &str,
    prior_receipt: &str,
    latest_assistant: &str,
    system_prompt: &str,
) -> Result<ComposedSummaryInput, String> {
    let full_state = build_continuity(messages, reconstructed_rounds, task, owner_key)?;
    let state = fold_continuity(&full_state, continuity_fold);
    let obs = state
        .get("observations")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ledger = summary_input_build_ledger(obs);
    let mut formatted_ledger = render_continuity(&state);
    if !continuity_fold.is_empty() {
        let folded_rows: Vec<Value> = full_state
            .get("observations")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|r| continuity_fold.contains(&observation_key(r)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !folded_rows.is_empty() {
            formatted_ledger.push_str("\n\n");
            formatted_ledger.push_str(&render_folded_observations(&folded_rows));
        }
    }
    let history_budget = summary_input_history_budget(
        char_budget,
        char_len(&formatted_ledger) as i64,
        char_len(current_query) as i64,
        char_len(anchor_text) as i64,
        char_len(prior_receipt) as i64,
        char_len(latest_assistant) as i64,
    );
    let (formatted, full_chars, rendered_chars) =
        format_messages_for_summary(messages, Some(history_budget.max(0) as usize));
    let user_content = build_summary_user_content(
        anchor_text,
        current_query,
        &formatted,
        &formatted_ledger,
        prior_receipt,
        latest_assistant,
    );
    let prompt = vec![
        json!({"role": "system", "content": system_prompt}),
        json!({"role": "user", "content": user_content}),
    ];
    Ok(ComposedSummaryInput {
        prompt,
        ledger,
        formatted_ledger,
        history_budget,
        rendered_chars,
        full_chars,
    })
}

/// Prepare continuity ledger, history budget, and optionally the entire composed prompt + logs.
pub fn summary_input_prepare_continuity_and_budget(payload: &Value) -> Result<Value, String> {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let messages = get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let reconstructed_rounds = get("reconstructed_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let task = get("task").filter(|v| !v.is_null());
    let owner_key = get("owner_key").and_then(Value::as_str).unwrap_or("");
    let continuity_fold: HashSet<String> = get("continuity_fold")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let char_budget = get("char_budget").and_then(Value::as_i64).unwrap_or(20_000);
    let current_query = get("current_query").and_then(Value::as_str).unwrap_or("");
    let anchor_text = get("anchor_text").and_then(Value::as_str).unwrap_or("");
    let prior_receipt = get("prior_receipt").and_then(Value::as_str).unwrap_or("");

    let compose_full = get("compose_full")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let latest_assistant = if let Some(la) = get("latest_assistant").and_then(Value::as_str) {
        la.to_owned()
    } else {
        let receipt_msgs = get("source_messages")
            .and_then(Value::as_array)
            .unwrap_or(messages);
        extract_latest_assistant_conclusions(receipt_msgs)
    };

    if compose_full {
        let system_prompt = get("system_prompt").and_then(Value::as_str).unwrap_or("");
        let log_prefix = get("log_prefix")
            .and_then(Value::as_str)
            .unwrap_or("[Summary]");
        let prior_receipt_archived = get("prior_receipt_archived").is_some_and(py_is_truthy);
        let ComposedSummaryInput {
            prompt,
            ledger,
            formatted_ledger,
            history_budget,
            rendered_chars: formatted_chars,
            full_chars,
        } = compose_summary_input_internal(
            messages,
            reconstructed_rounds,
            task,
            owner_key,
            &continuity_fold,
            char_budget,
            current_query,
            anchor_text,
            prior_receipt,
            &latest_assistant,
            system_prompt,
        )?;
        let prior_receipt_chars = char_len(prior_receipt);
        let latest_assistant_chars = char_len(&latest_assistant);
        let mut log_messages: Vec<String> = Vec::new();
        if prior_receipt_archived {
            log_messages.push(format!(
                "{log_prefix} Prior receipt recovered from compaction archive"
            ));
        }
        log_messages.push(format!(
            "{log_prefix} Formatting {} messages for summary ({}; prior_receipt={} latest_assistant={})",
            messages.len(),
            human_size(formatted_chars as i64),
            human_size(prior_receipt_chars as i64),
            human_size(latest_assistant_chars as i64),
        ));
        if formatted_chars < full_chars {
            log_messages.push(format!(
                "{log_prefix} Input elided to budget (message-aware, all user msgs kept): {} → {} (budget {})",
                human_size(full_chars as i64),
                human_size(formatted_chars as i64),
                human_size(history_budget),
            ));
        }
        return Ok(json!({
            "prompt": prompt,
            "ledger": ledger,
            "formattedLedger": formatted_ledger,
            "historyBudget": history_budget,
            "formattedChars": formatted_chars,
            "fullChars": full_chars,
            "priorReceiptChars": prior_receipt_chars,
            "latestAssistantChars": latest_assistant_chars,
            "logMessages": log_messages,
        }));
    }

    let full_state = build_continuity(messages, reconstructed_rounds, task, owner_key)?;
    let state = fold_continuity(&full_state, &continuity_fold);
    let obs = state
        .get("observations")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ledger = summary_input_build_ledger(obs);
    let mut formatted_ledger = render_continuity(&state);
    if !continuity_fold.is_empty() {
        let folded_rows: Vec<Value> = full_state
            .get("observations")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|r| continuity_fold.contains(&observation_key(r)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !folded_rows.is_empty() {
            formatted_ledger.push_str("\n\n");
            formatted_ledger.push_str(&render_folded_observations(&folded_rows));
        }
    }
    let history_budget = summary_input_history_budget(
        char_budget,
        char_len(&formatted_ledger) as i64,
        char_len(current_query) as i64,
        char_len(anchor_text) as i64,
        char_len(prior_receipt) as i64,
        char_len(&latest_assistant) as i64,
    );
    Ok(json!({
        "ledger": ledger,
        "formattedLedger": formatted_ledger,
        "historyBudget": history_budget,
        "latestAssistant": latest_assistant,
    }))
}

/// Pure-Rust rolling-pass binary search, pullback, and user-message split for `next_summary_pass`.
pub fn summary_input_next_pass(payload: &Value) -> Result<Value, String> {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let messages = get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    if messages.is_empty() {
        return Ok(json!({"found": true, "passMessages": [], "remaining": []}));
    }
    let reconstructed_rounds = get("reconstructed_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let task = get("task").filter(|v| !v.is_null());
    let owner_key = get("owner_key").and_then(Value::as_str).unwrap_or("");
    let continuity_fold: HashSet<String> = get("continuity_fold")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let char_budget = get("char_budget").and_then(Value::as_i64).unwrap_or(20_000);
    let current_query = get("current_query").and_then(Value::as_str).unwrap_or("");
    let anchor_text = get("anchor_text").and_then(Value::as_str).unwrap_or("");
    let prior_receipt = get("prior_receipt").and_then(Value::as_str).unwrap_or("");
    let system_prompt = get("system_prompt").and_then(Value::as_str).unwrap_or("");
    let capacity_tokens = get("capacity_tokens").and_then(Value::as_u64).unwrap_or(0) as usize;
    let source_messages = get("source_messages").and_then(Value::as_array);

    let fits = |candidate: &[Value]| -> Result<bool, String> {
        let receipt_msgs = source_messages.map(Vec::as_slice).unwrap_or(candidate);
        let latest_assistant = extract_latest_assistant_conclusions(receipt_msgs);
        let ComposedSummaryInput { prompt, .. } = compose_summary_input_internal(
            candidate,
            reconstructed_rounds,
            task,
            owner_key,
            &continuity_fold,
            char_budget,
            current_query,
            anchor_text,
            prior_receipt,
            &latest_assistant,
            system_prompt,
        )?;
        let est: usize = prompt.iter().map(estimate_msg_tokens).sum();
        Ok(est <= capacity_tokens)
    };

    if fits(messages)? {
        return Ok(json!({
            "found": true,
            "passMessages": messages,
            "remaining": [],
        }));
    }

    let mut low = 0usize;
    let mut high = messages.len().saturating_sub(1);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(&messages[..middle])? {
            low = middle;
        } else {
            high = middle - 1;
        }
    }

    let roles: Vec<String> = messages
        .iter()
        .map(|m| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        })
        .collect();
    let end = summary_input_pullback_boundary(&roles, low);
    if end > 0 {
        return Ok(json!({
            "found": true,
            "passMessages": messages[..end],
            "remaining": messages[end..],
        }));
    }

    // Try splitting messages[0] if it is a user message with >= 2 chars of text
    let Some(first_obj) = messages[0].as_object() else {
        return Ok(json!({"found": false}));
    };
    if first_obj.get("role").and_then(Value::as_str) != Some("user") {
        return Ok(json!({"found": false}));
    }
    let content_text: String = match first_obj.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                let bobj = b.as_object()?;
                if bobj.get("type").and_then(Value::as_str) == Some("text") {
                    bobj.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return Ok(json!({"found": false})),
    };
    let chars: Vec<char> = content_text.chars().collect();
    if chars.len() < 2 {
        return Ok(json!({"found": false}));
    }

    let mut c_low = 0usize;
    let mut c_high = chars.len() - 1;
    while c_low < c_high {
        let mid = (c_low + c_high).div_ceil(2);
        let head_probe: String = chars[..mid].iter().collect::<String>() + PASS_CONTINUES;
        let mut probe_msg = first_obj.clone();
        probe_msg.insert("content".into(), Value::String(head_probe));
        if fits(&[Value::Object(probe_msg)])? {
            c_low = mid;
        } else {
            c_high = mid - 1;
        }
    }

    let Some((head_text, tail_text)) = summary_input_split_user_cut(&content_text, c_low) else {
        return Ok(json!({"found": false}));
    };
    let mut head_msg = first_obj.clone();
    head_msg.insert("content".into(), Value::String(head_text));
    let mut tail_msg = first_obj.clone();
    tail_msg.insert("content".into(), Value::String(tail_text));
    let mut rem = Vec::with_capacity(messages.len());
    rem.push(Value::Object(tail_msg));
    rem.extend_from_slice(&messages[1..]);

    Ok(json!({
        "found": true,
        "passMessages": [Value::Object(head_msg)],
        "remaining": rem,
    }))
}

/// Params validation & archive summary body extraction for `_archived_prior_receipt`.
pub fn summary_input_archived_prior_receipt(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let phase = get("phase").and_then(Value::as_str).unwrap_or("params");
    if phase == "extract_ids" {
        let archives = get("archives")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let ids: Vec<Value> = archives
            .iter()
            .filter_map(|m| {
                let o = m.as_object()?;
                for k in ["id", "archiveId", "archive_id"] {
                    if let Some(v) = o.get(k).filter(|v| py_is_truthy(v)) {
                        return Some(v.clone());
                    }
                }
                None
            })
            .collect();
        return json!({"archiveIds": ids});
    }
    if phase == "extract_body" {
        let Some(pobj) = get("payload").and_then(Value::as_object) else {
            return json!({"body": ""});
        };
        let archive = pobj
            .get("archive")
            .and_then(Value::as_object)
            .unwrap_or(pobj);
        let summary = archive.get("summary").and_then(Value::as_str).unwrap_or("");
        return json!({"body": receipt_body_from_text(summary)});
    }

    // phase == "params"
    let Some(tobj) = get("task").and_then(Value::as_object) else {
        return json!({"eligible": false});
    };
    let conv_id = get("conv_id").and_then(Value::as_str).unwrap_or("");
    let user_id = tobj.get("_userId").and_then(strict_int).filter(|&u| u > 0);
    if conv_id.is_empty() || user_id.is_none() {
        return json!({"eligible": false});
    }
    let archive_scope = tobj
        .get("_archiveScope")
        .and_then(Value::as_str)
        .unwrap_or("");
    let archive_conv_id = if !archive_scope.is_empty() {
        tobj.get("convId").cloned().unwrap_or(Value::Null)
    } else {
        Value::String(conv_id.to_owned())
    };
    json!({
        "eligible": true,
        "archiveConvId": archive_conv_id,
        "userId": user_id.unwrap(),
        "archiveScope": archive_scope,
    })
}

// ---------------------------------------------------------------------------
// _layer2/_summary_transport.py (2 ops)
// ---------------------------------------------------------------------------

/// Prepare transport mode, provider pin check, strict admission, and stream body.
pub fn summary_transport_prepare_dispatch(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let has_on_delta = get("has_on_delta").is_some_and(py_is_truthy);
    let codex_provider = get("codex_provider").and_then(Value::as_str).unwrap_or("");
    let has_abort_check = get("has_abort_check").is_some_and(py_is_truthy);
    let robj = get("summary_route").and_then(Value::as_object);
    let request_owned = robj
        .and_then(|o| o.get("requestOwned"))
        .is_some_and(py_is_truthy);

    let use_stream = has_on_delta || !codex_provider.is_empty() || has_abort_check || request_owned;
    let auxiliary_pin = get("auxiliary_pin").and_then(Value::as_str).unwrap_or("");
    let route_prov = robj
        .and_then(|o| o.get("providerId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let selected_provider = if !auxiliary_pin.is_empty() {
        auxiliary_pin
    } else if !route_prov.is_empty() {
        route_prov
    } else {
        codex_provider
    };
    let existing_pin = get("existing_pin").and_then(Value::as_str).unwrap_or("");
    let pin_conflict = !selected_provider.is_empty()
        && !existing_pin.is_empty()
        && selected_provider != existing_pin;

    let summary_body = if use_stream && !pin_conflict {
        let mut body = Map::new();
        body.insert(
            "messages".into(),
            get("messages").cloned().unwrap_or_else(|| json!([])),
        );
        body.insert(
            "max_tokens".into(),
            get("dispatch_output_tokens").cloned().unwrap_or(json!(0)),
        );
        body.insert("temperature".into(), Value::from(0));
        body.insert("stream".into(), Value::Bool(true));
        if let Some(intent) = get("reasoning_intent") {
            body.insert("_reasoning_intent".into(), intent.clone());
        }
        let affinity_id = get("affinity_id").and_then(Value::as_str).unwrap_or("");
        if !affinity_id.is_empty() {
            body.insert("_conv_id".into(), Value::String(affinity_id.to_owned()));
        }
        Value::Object(body)
    } else {
        Value::Null
    };

    json!({
        "useStream": use_stream,
        "selectedProvider": selected_provider,
        "pinConflict": pin_conflict,
        "strictBillingStop": request_owned,
        "summaryBody": summary_body,
    })
}

/// Format stream attempt log, validate terminal finish_reason, and extract content.
pub fn summary_transport_finish_stream(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let log_prefix = get("log_prefix")
        .and_then(Value::as_str)
        .unwrap_or("[Summary]");
    let dispatch_meta = get("observed_usage")
        .and_then(Value::as_object)
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object);
    let model = dispatch_meta
        .and_then(|m| m.get("model"))
        .map(|v| val_to_py_str_or_empty(Some(v)))
        .unwrap_or_default();
    let provider_id = dispatch_meta
        .and_then(|m| m.get("provider_id"))
        .map(|v| val_to_py_str_or_empty(Some(v)))
        .unwrap_or_default();

    let obs_msg = get("observed_message");
    let thinking_chars = obs_msg
        .and_then(Value::as_object)
        .and_then(|m| m.get("reasoning_content"))
        .and_then(Value::as_str)
        .map_or(0, char_len);
    let first_text_str = py_str_opt(get("first_text_ms"));
    let log_message = format!(
        "{log_prefix} Summary attempt model={model} provider={provider_id} thinking_chars={thinking_chars} first_text_ms={first_text_str}"
    );

    let finish_val = get("provider_finish_reason")
        .filter(|v| py_is_truthy(v))
        .or_else(|| get("compatibility_finish_reason"));
    let finish_str = finish_val.and_then(Value::as_str).unwrap_or("");
    let chk = summary_transport_validate_finish(if finish_str.is_empty() {
        None
    } else {
        Some(finish_str)
    });
    if !chk.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let err_suffix = py_str_opt(finish_val);
        return json!({
            "ok": false,
            "error": format!("summary_not_complete:{err_suffix}"),
            "logMessage": log_message,
        });
    }

    let content = match obs_msg {
        Some(Value::Object(mobj)) => mobj
            .get("content")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
        Some(other) => other.clone(),
        None => Value::String(String::new()),
    };

    json!({
        "ok": true,
        "content": content,
        "logMessage": log_message,
    })
}

// ---------------------------------------------------------------------------
// _summary_budget.py (2 ops)
// ---------------------------------------------------------------------------

/// Validate `_SummaryAttemptState` public fields against snapshots and compute `project_usage` updates.
pub fn summary_budget_validate_and_project(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let has_state_attempts = get("has_state_attempts").is_some_and(py_is_truthy);
    let state_attempts_val = get("state_attempts").unwrap_or(&Value::Null);
    let snap_attempts = get("snap_attempts")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let state_failure_val = get("state_failure").unwrap_or(&Value::Null);
    let snap_failure = get("snap_failure").filter(|v| !v.is_null());
    let budget_failure = get("budget_failure").and_then(Value::as_str);
    let request_key = get("request_key").cloned().unwrap_or(Value::Null);

    let attempts = validate_summary_attempts(state_attempts_val);
    let mut failure: Option<Value> = None;
    let mut out_attempts: Vec<Value> = Vec::new();

    if !((has_state_attempts && attempts.is_empty())
        || attempts.as_slice() != snap_attempts.as_slice())
    {
        let validated_f = validate_summary_failure(state_failure_val);
        let f_matches_snap = validated_f.as_ref() == snap_failure;
        let f_matches_att = validated_f
            .as_ref()
            .is_none_or(|f| failure_matches_attempts(f, &attempts));
        out_attempts = attempts;
        if f_matches_snap && f_matches_att {
            failure = validated_f;
        }
    }

    let mut usage_updates = Map::new();
    usage_updates.insert("_summaryRequestKey".into(), request_key);

    let projected_failure = if let Some(ref f) = failure {
        let f_code = f.get("code").and_then(Value::as_str);
        if f_code.is_some() && f_code == budget_failure {
            usage_updates.insert("_summaryFailure".into(), f.clone());
            Some(f.clone())
        } else {
            None
        }
    } else {
        None
    };

    if !out_attempts.is_empty() {
        usage_updates.insert(
            "_summaryAttempts".into(),
            Value::Array(out_attempts.clone()),
        );
    }

    json!({
        "failure": failure.unwrap_or(Value::Null),
        "attempts": out_attempts,
        "projectedFailure": projected_failure.unwrap_or(Value::Null),
        "usageUpdates": Value::Object(usage_updates),
    })
}

/// Exact port of `_summary_budget.bounded_summary_task`.
pub fn summary_budget_is_bounded(task: Option<&Value>, is_child_invocation: bool) -> bool {
    let Some(tobj) = task.and_then(Value::as_object) else {
        return false;
    };
    tobj.get("_transientRuntime").is_some_and(py_is_truthy)
        || tobj.get("_invocationStorageFree").is_some_and(py_is_truthy)
        || is_child_invocation
        || (tobj.get("id").is_some_and(py_is_truthy)
            && tobj.get("convId").is_some_and(py_is_truthy))
        || tobj
            .get("config")
            .and_then(Value::as_object)
            .and_then(|c| c.get("disableModelFallback"))
            .is_some_and(py_is_truthy)
}

// ---------------------------------------------------------------------------
// _summary_cost.py (1 consolidated op)
// ---------------------------------------------------------------------------

/// Validate recorded costs and aggregate all summary call rows in a single call.
pub fn summary_cost_validate_and_aggregate(rows: &[Value]) -> Value {
    let mut call_rows: Vec<Value> = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(robj) = row.as_object() else {
            call_rows.push(json!({
                "model": "",
                "providerId": "",
                "cost": unknown_cost("usage_unavailable"),
            }));
            continue;
        };
        let model = robj.get("model").and_then(Value::as_str).unwrap_or("");
        let provider = robj.get("providerId").and_then(Value::as_str).unwrap_or("");
        let complete = robj.get("completeUsage").is_some_and(py_is_truthy);
        let has_cost = robj.get("hasCost").is_some_and(py_is_truthy);
        let cost = if !complete {
            unknown_cost("usage_unavailable")
        } else if has_cost {
            match (
                robj.get("expectedPromptTokens").and_then(strict_int),
                robj.get("expected1hTokens").and_then(strict_int),
            ) {
                (Some(ep), Some(e1h)) => validate_recorded_cost(
                    robj.get("cost").unwrap_or(&Value::Null),
                    model,
                    provider,
                    ep,
                    e1h,
                ),
                _ => unknown_cost("invalid_cost"),
            }
        } else {
            robj.get("computedCost")
                .cloned()
                .unwrap_or_else(|| unknown_cost("pricing_unavailable"))
        };
        call_rows.push(json!({
            "model": model,
            "providerId": provider,
            "cost": cost,
        }));
    }
    aggregate_summary_cost_calls(&call_rows)
}

// ---------------------------------------------------------------------------
// _summary_failure.py (1 op)
// ---------------------------------------------------------------------------

/// Validate all reconstruction invariants for `reconstructed_summary_failure`.
pub fn summary_failure_reconstruct_check(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let budget_failure = get("budget_failure").and_then(Value::as_str).unwrap_or("");
    if budget_failure != SUMMARY_FAILURE_CODE {
        return json!({"reconstruct": false});
    }
    if get("usage_request_key") != get("state_request_key") {
        return json!({"reconstruct": false});
    }
    if !get("same_projected_failure_identity").is_some_and(py_is_truthy) {
        return json!({"reconstruct": false});
    }

    let Some(state_failure) = get("state_failure").filter(|v| v.is_object()) else {
        return json!({"reconstruct": false});
    };
    if state_failure.get("code").and_then(Value::as_str) != Some(SUMMARY_FAILURE_CODE) {
        return json!({"reconstruct": false});
    }
    let validated_usage_failure =
        validate_summary_failure(get("usage_failure").unwrap_or(&Value::Null));
    if validated_usage_failure.as_ref() != Some(state_failure) {
        return json!({"reconstruct": false});
    }

    let empty_vec: Vec<Value> = Vec::new();
    let state_attempts = get("state_attempts")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let has_usage_attempts = get("has_usage_attempts").is_some_and(py_is_truthy);
    let projected_attempts =
        validate_summary_attempts(get("usage_attempts").unwrap_or(&Value::Null));
    if (has_usage_attempts && projected_attempts.is_empty())
        || projected_attempts.as_slice() != state_attempts.as_slice()
    {
        return json!({"reconstruct": false});
    }

    let auth_issue = state_failure
        .get("authIssue")
        .and_then(Value::as_str)
        .unwrap_or("");
    let credential_source = state_failure
        .get("credentialSource")
        .and_then(Value::as_str)
        .unwrap_or("");
    let transient = TRANSIENT_AUTH_ISSUES.contains(&auth_issue);

    json!({
        "reconstruct": true,
        "reason": auth_issue,
        "credentialSource": credential_source,
        "transient": transient,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::rpc::{dispatch_op, RpcState};

    #[test]
    fn summary_and_routing_wave2_ops_rpc() {
        let mut st = RpcState::new();

        // _layer2/_summary.py (5 ops)
        let gate = dispatch_op(
            &mut st,
            "summary_initial_route_gate",
            &json!({
                "summary_route": {"modelId": "gpt-4o-mini", "providerId": "openai", "policy": "aa-cheapest"},
                "bounded_task": true,
            }),
        )
        .unwrap();
        assert!(gate.is_object());

        let reroute = dispatch_op(
            &mut st,
            "summary_plan_reroute_decision",
            &json!({
                "summary_route": {"modelId": "gpt-4o-mini", "providerId": "openai", "policy": "aa-cheapest", "reason": "auxiliary_cheapest"},
                "failure_kind": "rate_limit",
                "main_model": "claude-sonnet-4-6",
                "main_provider": "anthropic",
            }),
        )
        .unwrap();
        assert!(reroute.is_object());

        let qualified = dispatch_op(
            &mut st,
            "summary_apply_qualified_main",
            &json!({
                "main_fallback_used": false,
                "main_model": "claude-sonnet-4-6",
                "main_pin": "anthropic",
                "may_requalify": true,
                "initial_policy": "aa-cheapest",
                "main_slots_oauth": ["none"],
                "excluded_resolvers": [],
                "original_output_allowance": 2200,
                "qualified": {
                    "modelId": "claude-sonnet-4-6",
                    "providerId": "anthropic",
                    "_mainRecoveryOutputTokens": 4096,
                },
            }),
        )
        .unwrap();
        assert_eq!(qualified["ok"], true);
        assert_eq!(qualified["route"]["modelId"], "claude-sonnet-4-6");
        assert_eq!(qualified["allowance"], 4096);

        let prep_err = dispatch_op(
            &mut st,
            "summary_handle_local_prep_error",
            &json!({
                "error_type": "ValueError",
                "error_message": "bad continuity",
                "bounded_task": true,
                "log_prefix": "[Summary]",
            }),
        )
        .unwrap();
        assert!(prep_err.is_object());

        let verdict = dispatch_op(
            &mut st,
            "summary_finalize_output_verdict",
            &json!({
                "phase": "post_strip",
                "content": "<analysis>scratch</analysis>\n### Objective\nFix bug\n### Current Working State\nDone",
            }),
        )
        .unwrap();
        assert_eq!(verdict["dispatchSucceeded"], true);
        assert!(!verdict["stripped"].as_str().unwrap().contains("<analysis>"));

        // _summary_routing.py (4 ops) + verified-rates routing_project_cost
        let main_b = dispatch_op(
            &mut st,
            "routing_evaluate_main_bucket",
            &json!({
                "result": {"modelId": "claude-sonnet-4-6", "policy": "aa-cheapest"},
                "main_key_provider": "anthropic",
            }),
        )
        .unwrap();
        assert_eq!(main_b["result"]["providerId"], "anthropic");

        let leg = dispatch_op(
            &mut st,
            "routing_resolve_legacy_fallback",
            &json!({
                "model": "gpt-4o",
                "pinned_provider": "openai",
                "policy": "aa-cheapest",
                "candidates": [],
                "main_cost": 0.05,
            }),
        )
        .unwrap();
        assert!(leg.is_object());

        let qex = dispatch_op(
            &mut st,
            "routing_qualify_exhausted_main",
            &json!({
                "model": "gpt-4o",
                "pinned_provider": "openai",
                "policy": "aa-cheapest",
                "members": [],
                "input_tokens": 1000,
                "output_tokens": 500,
            }),
        )
        .unwrap();
        assert!(qex.is_object());

        let abs = dispatch_op(
            &mut st,
            "routing_absent_legacy_main_check",
            &json!({
                "model": "gpt-4o",
                "pinned_provider": "openai",
                "slots": [],
            }),
        )
        .unwrap();
        assert!(abs.is_object());

        let proj_rates = dispatch_op(
            &mut st,
            "routing_project_cost",
            &json!({
                "provider_id": "openai",
                "rates": {"input": 3.0, "output": 15.0, "cacheReadMul": 0.1, "cacheWriteMul": 1.0, "currency": "USD", "source": "model_table"},
                "pricing_tier_id": "std",
                "input_tokens": 1_000_000,
                "output_tokens": 100_000,
            }),
        )
        .unwrap();
        assert_eq!(proj_rates["cost"], 4.5);
        assert_eq!(proj_rates["basis"]["source"], "model_table");
        assert_eq!(proj_rates["basis"]["tierId"], "std");

        // _auxiliary_route.py (2 ops)
        let aux_f = dispatch_op(
            &mut st,
            "routing_aux_filter_and_aa",
            &json!({
                "profiles": [],
                "owner": 1,
                "tenant": "t1",
                "authority_revision": 1,
                "parent_offering_ids": [],
            }),
        )
        .unwrap();
        assert!(aux_f.is_object());

        let aux_s = dispatch_op(
            &mut st,
            "routing_aux_select_and_finalize",
            &json!({
                "scored_rows": [],
                "policy": "aa-cheapest",
            }),
        )
        .unwrap();
        assert!(aux_s.is_object());

        // _layer2/_summary_input.py (3 ops)
        let si_prep = dispatch_op(
            &mut st,
            "summary_input_prepare_continuity_and_budget",
            &json!({
                "messages": [{"role": "user", "content": "hello"}],
                "owner_key": "conv-1",
                "char_budget": 20_000,
                "current_query": "hello",
                "anchor_text": "hello",
                "compose_full": true,
                "system_prompt": "sys",
            }),
        )
        .unwrap();
        assert_eq!(si_prep["prompt"].as_array().unwrap().len(), 2);

        let si_next = dispatch_op(
            &mut st,
            "summary_input_next_pass",
            &json!({
                "messages": [
                    {"role": "user", "content": "first"},
                    {"role": "assistant", "content": "second"},
                    {"role": "user", "content": "third"},
                ],
                "owner_key": "conv-1",
                "char_budget": 20_000,
                "current_query": "third",
                "anchor_text": "first",
                "system_prompt": "sys",
                "low": 1,
            }),
        )
        .unwrap();
        assert!(si_next.is_object());

        let si_arch_ids = dispatch_op(
            &mut st,
            "summary_input_archived_prior_receipt",
            &json!({
                "phase": "extract_ids",
                "archives": [{"id": "arch-1"}],
            }),
        )
        .unwrap();
        assert_eq!(si_arch_ids["archiveIds"], json!(["arch-1"]));

        let si_arch = dispatch_op(
            &mut st,
            "summary_input_archived_prior_receipt",
            &json!({
                "phase": "extract_body",
                "payload": {"archive": {"summary": "### Objective\nKeep going"}},
            }),
        )
        .unwrap();
        assert!(si_arch["body"].as_str().unwrap().contains("Keep going"));

        // _summary_transport.py (2 ops)
        let td = dispatch_op(
            &mut st,
            "summary_transport_prepare_dispatch",
            &json!({
                "summary_route": {"modelId": "gpt-4o-mini", "providerId": "openai"},
                "max_tokens": 2200,
                "conv_id": "conv-1",
            }),
        )
        .unwrap();
        assert!(td.is_object());

        let tf = dispatch_op(
            &mut st,
            "summary_transport_finish_stream",
            &json!({
                "provider_finish_reason": "stop",
                "dispatch_meta": {"model": "gpt-4o-mini", "provider_id": "openai"},
                "observed_message": {"content": "### Objective\nDone"},
            }),
        )
        .unwrap();
        assert_eq!(tf["ok"], true);
        assert_eq!(tf["content"], "### Objective\nDone");

        // _summary_budget.py (2 ops)
        let sb_vp = dispatch_op(
            &mut st,
            "summary_budget_validate_and_project",
            &json!({
                "state": {"limit": 1, "attempts": 0},
                "route": {"modelId": "gpt-4o-mini", "providerId": "openai"},
            }),
        )
        .unwrap();
        assert!(sb_vp.is_object());

        let is_b = dispatch_op(
            &mut st,
            "summary_budget_is_bounded",
            &json!({"task": {"id": "t1", "convId": "c1"}, "is_child_invocation": false}),
        )
        .unwrap();
        assert_eq!(is_b, true);

        // _summary_cost.py (1 op) & _summary_failure.py (1 op)
        let sc = dispatch_op(
            &mut st,
            "summary_cost_validate_and_aggregate",
            &json!({"rows": []}),
        )
        .unwrap();
        assert_eq!(sc["callCount"], 0);

        let sf = dispatch_op(
            &mut st,
            "summary_failure_reconstruct_check",
            &json!({"has_state_failure": false}),
        )
        .unwrap();
        assert_eq!(sf["reconstruct"], false);

        // Enhanced policy_evaluate_preflight & policy_evaluate_candidate with logs
        let pf = dispatch_op(
            &mut st,
            "policy_evaluate_preflight",
            &json!({
                "tokens_before": 50_000,
                "foldable_tokens": 0,
                "best_econ": {"pricing_known": true, "warm_prefix_tokens": 0, "payback_rounds": 1.0},
                "payback_limit": 2.0,
                "payback_policy": "one_round",
                "has_foldable": false,
                "compaction_trigger": "window",
                "allow_head_truncate_fallback": true,
                "is_bounded_task": false,
                "log_prefix": "[Task x]",
            }),
        )
        .unwrap();
        assert_eq!(pf["admitted"], false);
        assert_eq!(pf["reason"], "nothing_foldable");
        assert!(pf["logMessage"].as_str().unwrap().contains("[Task x]"));

        // Raw route dicts in summary_requalify_check (missing _parentRouteIdentities)
        let req = dispatch_op(
            &mut st,
            "summary_requalify_check",
            &json!({
                "initial": {"modelId": "m", "providerId": "p", "policy": "aa-cheapest"},
                "plan": {"modelId": "m", "providerId": "p", "policy": "aa-cheapest"},
            }),
        )
        .unwrap();
        assert_eq!(req, false);
    }
}
