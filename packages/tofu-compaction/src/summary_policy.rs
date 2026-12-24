//! L2 candidate policy, summary input shaping, projection planning & compact state decisions.

use serde_json::{json, Map, Value};

use crate::common::{canonical_json_spaced, format_commas, py_is_truthy, strict_int};
use crate::history::make_history_carrier;
use crate::layer2_helpers::proactive_retry_growth_tokens;
use crate::summary_failure::{
    failure_matches_attempts, validate_summary_attempts, validate_summary_failure,
    SUMMARY_FAILURE_CODES,
};

pub const PASS_CONTINUES: &str = "\n[... this message continues in the next summary pass]";
pub const PASS_CONTINUED: &str = "[... continued from the previous summary pass]\n";

pub fn proactive_economic_attempt(proactive_flag: bool, tokens_before: i64, usable: i64) -> bool {
    proactive_flag && tokens_before < usable
}

fn py_bool_or_none(v: Option<&Value>) -> &'static str {
    match v {
        Some(Value::Bool(true)) => "True",
        Some(Value::Bool(false)) => "False",
        _ => "None",
    }
}

fn fmt_f64_2(v: f64) -> String {
    if v.is_finite() {
        format!("{v:.2}")
    } else if v.is_sign_negative() {
        "-inf".to_owned()
    } else {
        "inf".to_owned()
    }
}

pub fn evaluate_preflight(
    tokens_before: i64,
    foldable_tokens: i64,
    best_econ: &Value,
    payback_limit: f64,
    payback_policy: &Value,
    restored_reserve: i64,
    projected_summary_cost: i64,
    projected_route: &Value,
    unverified_pricing_deferral: bool,
    min_reduction_ratio: f64,
) -> Value {
    evaluate_preflight_full(
        tokens_before,
        foldable_tokens,
        best_econ,
        payback_limit,
        payback_policy,
        restored_reserve,
        projected_summary_cost,
        projected_route,
        unverified_pricing_deferral,
        min_reduction_ratio,
        "",
        None,
        "",
        false,
        false,
    )
}

pub fn evaluate_preflight_full(
    tokens_before: i64,
    foldable_tokens: i64,
    best_econ: &Value,
    payback_limit: f64,
    payback_policy: &Value,
    restored_reserve: i64,
    projected_summary_cost: i64,
    projected_route: &Value,
    unverified_pricing_deferral: bool,
    min_reduction_ratio: f64,
    log_prefix: &str,
    has_foldable: Option<bool>,
    compaction_trigger: &str,
    allow_head_truncate_fallback: bool,
    is_bounded_task: bool,
) -> Value {
    if has_foldable == Some(false) {
        if compaction_trigger == "dispatch_guard"
            && allow_head_truncate_fallback
            && !is_bounded_task
        {
            return json!({
                "admitted": false,
                "reason": "dispatch_guard_head_truncate",
                "reasonCode": "dispatch_guard",
                "deferRetry": false,
                "resultMeta": {},
                "message": "",
                "logMessage": format!(
                    "{log_prefix} [Compact] dispatch_guard: nothing foldable — deferring to the over-window deterministic head truncate (context must be bounded)"
                ),
            });
        }
        return json!({
            "admitted": false,
            "reason": "nothing_foldable",
            "reasonCode": "nothing_foldable",
            "deferRetry": true,
            "resultMeta": {
                "compacted": false,
                "reason": "nothing_foldable",
                "reasonCode": "nothing_foldable",
            },
            "message": "Context compaction skipped — no foldable history (preserved turn within the hot-round tail). Messages preserved as-is.",
            "logMessage": format!(
                "{log_prefix} [Compact] Nothing foldable — no old region and preserved turn has <= hot-tail tool rounds; skipping"
            ),
        });
    }

    let mut econ = best_econ.as_object().cloned().unwrap_or_default();
    econ.insert("payback_limit_rounds".into(), json!(payback_limit));
    econ.insert(
        "restored_context_reserve_tokens".into(),
        Value::from(restored_reserve),
    );
    econ.insert(
        "candidate_measurement_scope".into(),
        Value::String("compaction_result_plus_restore_reserve".into()),
    );
    econ.insert("payback_policy".into(), payback_policy.clone());

    let dropped = econ
        .get("dropped_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let best_reduction = (dropped as f64) / (tokens_before.max(1) as f64);
    let econ_val = Value::Object(econ.clone());

    if best_reduction < min_reduction_ratio {
        let log_message = format!(
            "{log_prefix} [Compact] Proactive low-yield decline before summary: foldable={foldable_tokens} total={tokens_before} projected_reduction={:.1}% < {:.1}%",
            best_reduction * 100.0,
            min_reduction_ratio * 100.0,
        );
        return json!({
            "admitted": false,
            "reason": "low_yield",
            "reasonCode": "low_yield",
            "deferRetry": true,
            "bestReduction": best_reduction,
            "economics": econ_val,
            "resultMeta": {
                "compacted": false,
                "reason": "low_yield",
                "reasonCode": "low_yield",
                "foldable_tokens": foldable_tokens,
                "projected_reduction_ratio": best_reduction,
            },
            "message": "Context compaction skipped — foldable history is below the automatic minimum reduction. Messages preserved as-is.",
            "logMessage": log_message,
        });
    }

    let payback_rounds = match econ.get("payback_rounds") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::INFINITY),
        _ => f64::INFINITY,
    };
    if unverified_pricing_deferral || payback_rounds > payback_limit {
        let pricing_known_false = econ.get("pricing_known") == Some(&Value::Bool(false));
        let summary_cost_known_false = econ.get("summary_cost_known") == Some(&Value::Bool(false));
        let msg = if pricing_known_false || summary_cost_known_false {
            "Context compaction deferred — verified pricing evidence is incomplete for the input or summary route. Messages preserved as-is."
        } else {
            "Context compaction skipped — foldable history cannot repay the warm-cache rewrite. Messages preserved as-is."
        };
        let route_reason = projected_route
            .as_object()
            .and_then(|o| o.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let cache_read = econ
            .get("cache_read_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let cache_rewrite = econ
            .get("cache_rewrite_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let log_message = format!(
            "{log_prefix} [Compact] Proactive uneconomic decline before summary: foldable={foldable_tokens} total={tokens_before} cache_read={cache_read} projected_rewrite={cache_rewrite} summary_estimate={projected_summary_cost} payback={} rounds > {payback_limit:.2} pricing_known={} summary_cost_known={} route_reason={route_reason} — deferring optional summary",
            fmt_f64_2(payback_rounds),
            py_bool_or_none(econ.get("pricing_known")),
            py_bool_or_none(econ.get("summary_cost_known")),
        );
        let reason_code = if pricing_known_false || summary_cost_known_false {
            "pricing_unverified"
        } else {
            "cache_negative"
        };
        return json!({
            "admitted": false,
            "reason": "cache_negative",
            "reasonCode": reason_code,
            "deferRetry": true,
            "bestReduction": best_reduction,
            "paybackRounds": if payback_rounds.is_finite() { json!(payback_rounds) } else { Value::Null },
            "routeReason": route_reason,
            "economics": econ_val,
            "resultMeta": {
                "compacted": false,
                "reason": "cache_negative",
                "reasonCode": reason_code,
                "foldable_tokens": foldable_tokens,
                "projected_summary_cost_tokens": projected_summary_cost,
                "economics": econ,
            },
            "message": msg,
            "logMessage": log_message,
        });
    }

    json!({
        "admitted": true,
        "bestReduction": best_reduction,
        "economics": econ_val,
        "logMessage": Value::Null,
    })
}

pub fn evaluate_candidate(
    tokens_before: i64,
    candidate_tokens: i64,
    restored_reserve: i64,
    accounting_econ: &Value,
    adoption_econ: &Value,
    payback_limit: f64,
    payback_policy: &Value,
    summary_cost_tokens: i64,
    min_reduction_ratio: f64,
) -> Value {
    evaluate_candidate_with_log(
        tokens_before,
        candidate_tokens,
        restored_reserve,
        accounting_econ,
        adoption_econ,
        payback_limit,
        payback_policy,
        summary_cost_tokens,
        min_reduction_ratio,
        "",
    )
}

pub fn evaluate_candidate_with_log(
    tokens_before: i64,
    candidate_tokens: i64,
    restored_reserve: i64,
    accounting_econ: &Value,
    adoption_econ: &Value,
    payback_limit: f64,
    payback_policy: &Value,
    summary_cost_tokens: i64,
    min_reduction_ratio: f64,
    log_prefix: &str,
) -> Value {
    let decorate = |v: &Value| -> Map<String, Value> {
        let mut m = v.as_object().cloned().unwrap_or_default();
        m.insert(
            "restored_context_reserve_tokens".into(),
            Value::from(restored_reserve),
        );
        m.insert(
            "candidate_measurement_scope".into(),
            Value::String("compaction_result_plus_restore_reserve".into()),
        );
        m.insert("payback_limit_rounds".into(), json!(payback_limit));
        m.insert("payback_policy".into(), payback_policy.clone());
        m
    };

    let acc = decorate(accounting_econ);
    let ado = decorate(adoption_econ);
    let dropped = acc
        .get("dropped_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let realized_reduction = (dropped as f64) / (tokens_before.max(1) as f64);

    if realized_reduction < min_reduction_ratio {
        let log_message = format!(
            "{log_prefix} [Compact] Proactive candidate rejected: projected={candidate_tokens} before={tokens_before} realized_reduction={:.1}% < {:.1}% — preserving messages and cache prefix",
            realized_reduction * 100.0,
            min_reduction_ratio * 100.0,
        );
        return json!({
            "admitted": false,
            "reason": "low_yield",
            "reasonCode": "low_yield",
            "realizedReduction": realized_reduction,
            "accounting": Value::Object(acc.clone()),
            "adoption": Value::Object(ado.clone()),
            "resultMeta": {
                "compacted": false,
                "reason": "low_yield",
                "reasonCode": "low_yield",
                "candidate_tokens": candidate_tokens,
                "realized_reduction_ratio": realized_reduction,
                "economics": acc,
                "adoptionEconomics": ado,
            },
            "message": "Context compaction skipped — generated summary is below the automatic minimum reduction. Messages preserved as-is.",
            "logMessage": log_message,
        });
    }

    let warm_prefix = ado
        .get("warm_prefix_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ado_payback = match ado.get("payback_rounds") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::INFINITY),
        _ => f64::INFINITY,
    };
    if warm_prefix > 0 && ado_payback > payback_limit {
        let ado_dropped = ado
            .get("dropped_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let ado_cache_read = ado
            .get("cache_read_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let ado_rewrite = ado
            .get("cache_rewrite_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let log_message = format!(
            "{log_prefix} [Compact] Proactive candidate rejected: projected={candidate_tokens} before={tokens_before} dropped={ado_dropped} cache_read={ado_cache_read} rewrite={ado_rewrite} summary_cost_sunk={summary_cost_tokens} future_payback={} rounds > {payback_limit:.2} — preserving cache prefix",
            fmt_f64_2(ado_payback),
        );
        return json!({
            "admitted": false,
            "reason": "cache_negative",
            "reasonCode": "cache_negative",
            "realizedReduction": realized_reduction,
            "summaryCostTokens": summary_cost_tokens,
            "accounting": Value::Object(acc.clone()),
            "adoption": Value::Object(ado.clone()),
            "resultMeta": {
                "compacted": false,
                "reason": "cache_negative",
                "reasonCode": "cache_negative",
                "candidate_tokens": candidate_tokens,
                "economics": acc,
                "adoptionEconomics": ado,
            },
            "message": "Context compaction skipped — generated summary would not repay the warm-cache rewrite. Messages preserved as-is.",
            "logMessage": log_message,
        });
    }

    json!({
        "admitted": true,
        "summaryCostTokens": summary_cost_tokens,
        "accounting": Value::Object(acc),
        "adoption": Value::Object(ado),
        "logMessage": Value::Null,
    })
}

pub fn summary_input_history_budget(
    char_budget: i64,
    formatted_ledger_len: i64,
    current_query_len: i64,
    anchor_len: i64,
    prior_receipt_len: i64,
    latest_assistant_len: i64,
) -> i64 {
    (char_budget
        - formatted_ledger_len
        - current_query_len
        - anchor_len
        - prior_receipt_len
        - latest_assistant_len
        - 900)
        .max(4_000)
}

pub fn summary_input_build_ledger(observations: &[Value]) -> Value {
    let ids: Vec<Value> = observations
        .iter()
        .filter_map(|r| r.as_object().and_then(|o| o.get("id")).cloned())
        .collect();
    json!({
        "version": 1,
        "entries": observations,
        "evidenceIds": ids,
        "truncated": false,
    })
}

pub fn summary_input_pullback_boundary(roles: &[String], low: usize) -> usize {
    let mut end = low;
    while end > 0 && end < roles.len() && roles[end] == "tool" {
        end -= 1;
    }
    if end == 0 {
        low
    } else {
        end
    }
}

pub fn summary_input_split_user_cut(content: &str, low_chars: usize) -> Option<(String, String)> {
    if low_chars == 0 {
        return None;
    }
    let chars: Vec<char> = content.chars().collect();
    let bounded_low = low_chars.min(chars.len());
    let mut last_ws: Option<usize> = None;
    for (idx, &ch) in chars.iter().enumerate().take(bounded_low) {
        if ch == ' ' || ch == '\n' {
            last_ws = Some(idx);
        }
    }
    let cut = last_ws.map(|idx| idx + 1).unwrap_or(bounded_low);
    let head: String = chars[..cut].iter().collect();
    let tail: String = chars[cut..].iter().collect();
    Some((
        format!("{head}{PASS_CONTINUES}"),
        format!("{PASS_CONTINUED}{tail}"),
    ))
}

pub fn projection_retained_plan(
    old_roles: &[String],
    recent_is_request: &[bool],
    recent_is_anchor: &[bool],
    recent_contents: &[Value],
    retained_entries: &[Value],
) -> Vec<Value> {
    let mut ops: Vec<Value> = Vec::new();
    for (idx, role) in old_roles.iter().enumerate() {
        if role == "system" || role == "developer" {
            ops.push(json!({"kind": "old", "index": idx}));
        }
    }
    if let Some(wrapper) = make_history_carrier(retained_entries, true) {
        ops.push(json!({"kind": "carrier", "message": wrapper}));
    }
    let current_idx = recent_is_request.iter().rposition(|&b| b);
    for (idx, &is_req) in recent_is_request.iter().enumerate() {
        if is_req && Some(idx) != current_idx {
            let kind = if recent_is_anchor.get(idx).copied().unwrap_or(false) {
                "opening_request"
            } else {
                "earlier_request"
            };
            let content = recent_contents
                .get(idx)
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let entry = json!({"kind": kind, "content": content});
            if let Some(carrier) = make_history_carrier(&[entry], true) {
                ops.push(json!({"kind": "carrier", "message": carrier}));
            } else {
                ops.push(json!({"kind": "carrier", "message": Value::Null}));
            }
        } else {
            ops.push(json!({"kind": "recent", "index": idx}));
        }
    }
    ops
}

pub fn projection_convergence_ceiling(
    usable: i64,
    summary_trigger_ratio: f64,
    effective_trigger: i64,
    proactive: bool,
    admission_target: Option<i64>,
) -> Value {
    let window_ceiling = ((usable as f64) * summary_trigger_ratio) as i64;
    let mut ceiling = if proactive {
        window_ceiling.min(effective_trigger)
    } else {
        window_ceiling
    };
    if let Some(at) = admission_target {
        ceiling = ceiling.min(at);
    }
    json!({
        "ceiling": ceiling,
        "ceilingKind": if proactive { "effective automatic target" } else { "window safety" },
    })
}

pub fn deterministic_recovery_assemble(
    snapshot_text: Option<&str>,
    evidence_text: Option<&str>,
    max_chars: usize,
) -> String {
    let mut sections: Vec<String> = vec!["## Deterministic Compaction Recovery\n\
A model-written summary was unavailable. This receipt contains only \
bounded projections from the current transcript and task records; it \
does not claim that mutable files or tests are still current. The \
opening request, a bounded set of earlier user messages, and recent \
complete rounds remain separately preserved in the compacted request."
        .to_owned()];
    match snapshot_text {
        Some(st) => sections.push(format!("## TaskStateSnapshotV1\n{st}")),
        None => sections.push(
            "## TaskStateSnapshotV1\n\
Projection unavailable because local extraction failed; no \
model-generated replacement claims were inserted."
                .to_owned(),
        ),
    }
    if let Some(ev) = evidence_text {
        let trimmed = ev.trim();
        if !trimmed.is_empty() {
            sections.push(trimmed.to_owned());
        }
    }
    let rendered = sections.join("\n\n").trim().to_owned();
    if rendered.chars().count() <= max_chars {
        return rendered;
    }
    let without_evidence = sections[..2.min(sections.len())]
        .join("\n\n")
        .trim()
        .to_owned();
    if without_evidence.chars().count() <= max_chars {
        return without_evidence;
    }
    sections.into_iter().next().unwrap_or_default()
}

pub fn defer_retry_plan(
    previous_floor: i64,
    tokens_before: i64,
    reason: &str,
    economics: Option<&Value>,
    min_reduction_ratio: f64,
    min_payback_rounds: f64,
) -> Value {
    let growth = proactive_retry_growth_tokens(
        tokens_before,
        reason,
        economics,
        min_reduction_ratio,
        min_payback_rounds,
    );
    let floor = tokens_before.max(0) + growth;
    let new_floor = floor.max(previous_floor);
    if floor >= previous_floor {
        let econ = economics.and_then(Value::as_object);
        let warm_prefix = econ
            .and_then(|e| e.get("warm_prefix_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if reason == "cache_negative" && warm_prefix > 0 {
            let payback_limit = econ
                .and_then(|e| e.get("payback_limit_rounds"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .unwrap_or(min_payback_rounds);
            return json!({
                "floor": new_floor,
                "setWitness": true,
                "clearWitness": false,
                "witness": {
                    "reason": reason,
                    "warmPrefixTokens": warm_prefix,
                    "paybackLimitRounds": payback_limit,
                },
            });
        }
        return json!({
            "floor": new_floor,
            "setWitness": false,
            "clearWitness": true,
        });
    }
    json!({
        "floor": new_floor,
        "setWitness": false,
        "clearWitness": false,
    })
}

pub fn force_trigger_plan(
    explicit_trigger: Option<&str>,
    explicit_reason: Option<&str>,
    force: bool,
    effective: i64,
    window_threshold: i64,
    working_set: i64,
    gate_tokens: i64,
    preserve_budget_tokens: Option<i64>,
    preserve_budget_ratio: f64,
) -> Value {
    let preserve = if preserve_budget_tokens.is_none() && !force && effective < window_threshold {
        Some(((effective as f64) * preserve_budget_ratio) as i64).map(|v| v.max(8_000))
    } else {
        preserve_budget_tokens
    };
    let trigger = if let Some(et) = explicit_trigger.filter(|s| !s.is_empty()) {
        et.to_owned()
    } else if force {
        "force".to_owned()
    } else if working_set > 0 && working_set <= window_threshold {
        "working_set".to_owned()
    } else {
        "window".to_owned()
    };
    let reason = match explicit_reason {
        Some(er) if !er.is_empty() => er.to_owned(),
        _ if !force => format!(
            "estimated input crossed {}-token {trigger} threshold",
            format_commas(effective)
        ),
        _ => String::new(),
    };
    let proactive_economic = !force && working_set <= 0 && gate_tokens <= window_threshold;
    let reason_code = crate::receipt::canonicalize_reason_code(&trigger).unwrap_or("force");
    json!({
        "preserveBudgetTokens": preserve,
        "trigger": trigger,
        "reason": reason,
        "reasonCode": reason_code,
        "proactiveEconomic": proactive_economic,
    })
}

pub fn unadopted_settlement_plan(
    decline_reason: &str,
    summary_announced: bool,
    trigger: &str,
    summary_failure_reason: &str,
    summary_rejection_reason: &str,
) -> Value {
    if matches!(
        decline_reason,
        "cache_negative" | "low_yield" | "nothing_foldable"
    ) {
        return json!({
            "isExpectedDecline": true,
            "shouldSettle": summary_announced,
            "status": "declined",
            "outcomeReason": decline_reason,
            "reasonCode": decline_reason,
        });
    }
    let settle_trigger = matches!(
        trigger,
        "working_set" | "window" | "dispatch_guard" | "pricing_tier"
    );
    let outcome = if !summary_failure_reason.is_empty() {
        summary_failure_reason
    } else if !summary_rejection_reason.is_empty() {
        summary_rejection_reason
    } else if !decline_reason.is_empty() {
        decline_reason
    } else {
        "summary_failed"
    };
    let reason_code = crate::receipt::canonicalize_reason_code(outcome).unwrap_or("summary_failed");
    json!({
        "isExpectedDecline": false,
        "shouldSettle": settle_trigger,
        "status": "failed",
        "outcomeReason": outcome,
        "reasonCode": reason_code,
    })
}

pub fn head_truncate_outcome_reason(meta_reason: &str) -> &'static str {
    match meta_reason {
        "cache_negative" | "low_yield" => "economic_declined_over_window",
        "nothing_foldable" => "nothing_foldable_over_window",
        _ => "summary_failed_over_window",
    }
}

pub fn compaction_mode(has_cold_rounds: bool, old_has_non_system: bool) -> &'static str {
    if has_cold_rounds && old_has_non_system {
        "turns_and_intra_turn"
    } else if has_cold_rounds {
        "intra_turn"
    } else {
        "turns"
    }
}

pub fn summary_authority_evidence_json(
    view: &Value,
    config: &Value,
    native_evidence: &Value,
) -> String {
    let vobj = view.as_object();
    let cobj = config.as_object();
    let mut fields: Vec<Value> = Vec::with_capacity(9);
    for key in [
        "_userId",
        "_principalContext",
        "_tenant_id",
        "model",
        "_pinned_provider_id",
        "provider_id",
        "disableModelFallback",
    ] {
        fields.push(
            vobj.and_then(|o| o.get(key))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    let mut cfg_map = Map::new();
    for key in [
        "model",
        "preset",
        "_pinned_provider_id",
        "providerId",
        "provider_id",
        "disableModelFallback",
        "compaction",
    ] {
        cfg_map.insert(
            key.into(),
            cobj.and_then(|o| o.get(key))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    fields.push(Value::Object(cfg_map));
    fields.push(native_evidence.clone());
    canonical_json_spaced(&Value::Array(fields))
}

pub fn summary_requalify_check(initial: &Value, plan: &Value) -> bool {
    let (Some(iobj), Some(pobj)) = (initial.as_object(), plan.as_object()) else {
        return false;
    };
    if pobj.get("policy") != iobj.get("policy") {
        return false;
    }
    let Some(revision) = iobj
        .get("routeIdentity")
        .and_then(Value::as_object)
        .and_then(|r| r.get("revision"))
    else {
        return false;
    };
    let empty_vec: Vec<Value> = Vec::new();
    let parents: &[Value] = iobj
        .get("_parentRouteIdentities")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    if pobj.get("requestOwned").is_some_and(py_is_truthy) {
        let plan_rev = pobj
            .get("routeIdentity")
            .and_then(Value::as_object)
            .and_then(|r| r.get("revision"));
        let plan_parents: &[Value] = pobj
            .get("_parentRouteIdentities")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec);
        return plan_rev == Some(revision) && plan_parents == parents;
    }
    if !parents.is_empty() {
        if let Some(arr) = pobj
            .get("_exhaustedAuxiliarySupply")
            .and_then(Value::as_array)
        {
            if arr.len() == 2 {
                let supply_parents: &[Value] = arr[1].as_array().unwrap_or(&empty_vec);
                return &arr[0] == revision && supply_parents == parents;
            }
        }
    }
    false
}

pub fn summary_main_fallback_route(
    model: &str,
    pin: &str,
    policy: &str,
    main_slots_oauth: &[String],
    excluded_resolvers: &[String],
) -> Option<Value> {
    if main_slots_oauth.is_empty() {
        return None;
    }
    let codex_excluded = excluded_resolvers.iter().any(|r| r == "codex");
    if codex_excluded && main_slots_oauth.iter().all(|o| o == "codex") {
        return None;
    }
    Some(json!({
        "modelId": model,
        "providerId": pin,
        "policy": policy,
        "reason": "main_after_auxiliary_credential_outage",
        "projectedCostUsd": Value::Null,
        "costBasis": {"source": "unknown"},
        "selectionBasis": {},
    }))
}

pub fn summary_dispatch_output_budget(
    output_budget_tokens: Option<&Value>,
    default_max: i64,
) -> Result<i64, String> {
    let Some(val) = output_budget_tokens else {
        return Ok(default_max);
    };
    if val.is_null() {
        return Ok(default_max);
    }
    match strict_int(val) {
        Some(n) if n > 0 => Ok(default_max.min(n)),
        _ => Err("summary output budget must be a positive integer".to_owned()),
    }
}

pub fn summary_budget_settle(
    failure_reason: Option<&Value>,
    cancelled: bool,
    success: bool,
    prior_budget_failure: Option<&str>,
    prior_failure: Option<&Value>,
    prior_attempts: &[Value],
    failure_evidence: Option<&Value>,
    has_failure_evidence_arg: bool,
    attempts_arg: Option<&Value>,
    has_attempts_arg: bool,
    is_keyed: bool,
) -> Value {
    let reason = failure_reason
        .and_then(Value::as_str)
        .filter(|s| SUMMARY_FAILURE_CODES.contains(s))
        .unwrap_or("summary_dispatch_failed");

    let next_budget_failure: Option<String> = if cancelled {
        Some("summary_cancelled".to_owned())
    } else if success {
        None
    } else {
        Some(
            prior_budget_failure
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| reason.to_owned()),
        )
    };

    if !is_keyed {
        return json!({
            "budgetFailure": next_budget_failure,
            "recordMetadata": false,
        });
    }

    let safe_attempts: Vec<Value> = if !has_attempts_arg {
        prior_attempts.to_vec()
    } else {
        validate_summary_attempts(attempts_arg.unwrap_or(&Value::Null))
    };
    let attempts_valid = !has_attempts_arg
        || attempts_arg
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.is_empty() || !safe_attempts.is_empty());

    let mut safe_failure: Option<Value> = if !has_failure_evidence_arg {
        prior_failure.filter(|v| !v.is_null()).cloned()
    } else {
        validate_summary_failure(failure_evidence.unwrap_or(&Value::Null))
    };

    if safe_failure.is_none() && !has_failure_evidence_arg {
        if let Some(ref code) = next_budget_failure {
            safe_failure = validate_summary_failure(&json!({"code": code}));
        }
    }

    if success
        || cancelled
        || !attempts_valid
        || safe_failure.as_ref().is_some_and(|sf| {
            sf.get("code").and_then(Value::as_str) != next_budget_failure.as_deref()
                || !failure_matches_attempts(sf, &safe_attempts)
        })
    {
        safe_failure = None;
    }

    json!({
        "budgetFailure": next_budget_failure,
        "recordMetadata": true,
        "safeFailure": safe_failure.unwrap_or(Value::Null),
        "safeAttempts": safe_attempts,
    })
}
