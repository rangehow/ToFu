//! Resume projection, prompt admission, pressure L1, pipeline, manual & reactive pure logic.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::common::{
    estimate_total_tokens, format_commas, py_is_truthy, reduction_pct, strict_int,
};
use crate::handoff::{apiform_tool_rounds, has_open_tool_batch};

fn artifact_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^tool-result:[0-9a-f]{64}$").expect("valid regex"))
}

pub fn resume_closed_view_plan(
    messages: &[Value],
    round_call_ids: &[Option<String>],
    blocked_pos: Option<usize>,
    prefix_positions: &[usize],
    prefix_call_ids: &[Option<String>],
    prefix_delegated: &[bool],
    compacted: bool,
) -> Value {
    let mut count = blocked_pos.unwrap_or(round_call_ids.len());
    let mut view_end = messages.len();
    if has_open_tool_batch(messages) {
        let spans = apiform_tool_rounds(messages);
        let Some(&(start, end)) = spans.last() else {
            return json!({"valid": false});
        };
        if end != messages.len() {
            return json!({"valid": false});
        }
        let open_ids: HashSet<String> = messages[start]
            .as_object()
            .and_then(|o| o.get("tool_calls"))
            .and_then(Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .filter_map(|c| {
                        c.as_object()
                            .and_then(|co| co.get("id"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        view_end = start;
        if has_open_tool_batch(&messages[..view_end]) {
            return json!({"valid": false});
        }
        let first_open = round_call_ids
            .iter()
            .position(|cid| cid.as_ref().is_some_and(|s| open_ids.contains(s)))
            .unwrap_or(round_call_ids.len());
        count = count.min(first_open);
    }

    let mut held: HashSet<String> = HashSet::new();
    for msg in &messages[..view_end] {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        if mobj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(calls) = mobj.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                if let Some(id) = call
                    .as_object()
                    .and_then(|c| c.get("id"))
                    .and_then(Value::as_str)
                {
                    held.insert(id.to_owned());
                }
            }
        }
    }

    if round_call_ids
        .get(count..)
        .unwrap_or(&[])
        .iter()
        .any(|cid| {
            cid.as_ref()
                .is_some_and(|s| !s.is_empty() && held.contains(s))
        })
    {
        return json!({"valid": false});
    }

    if !compacted {
        for (idx, &pos) in prefix_positions.iter().enumerate() {
            if pos >= count {
                continue;
            }
            if prefix_delegated.get(idx).copied().unwrap_or(false) {
                continue;
            }
            let cid = prefix_call_ids.get(idx).and_then(|o| o.as_deref());
            if !cid.is_some_and(|s| held.contains(s)) {
                return json!({"valid": false});
            }
        }
    }

    json!({
        "valid": true,
        "viewEnd": view_end,
        "count": count,
    })
}

pub fn resume_without_repeatable_cut_check(
    messages: &[Value],
    batch_call_ids: &[String],
) -> Option<usize> {
    let spans = apiform_tool_rounds(messages);
    let &(start, end) = spans.last()?;
    if end != messages.len() {
        return None;
    }
    let announced: HashSet<Option<String>> = messages[start]
        .as_object()
        .and_then(|o| o.get("tool_calls"))
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .filter_map(Value::as_object)
                .map(|c| c.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let expected: HashSet<Option<String>> =
        batch_call_ids.iter().map(|s| Some(s.clone())).collect();
    if announced == expected {
        Some(start)
    } else {
        None
    }
}

pub fn resume_is_pure_text_post(post: &[Value]) -> bool {
    post.iter().all(|m| {
        m.as_object().is_some_and(|o| {
            !o.get("_modelImageSources").is_some_and(py_is_truthy)
                && !o.get("attachments").is_some_and(py_is_truthy)
                && matches!(
                    o.get("content"),
                    None | Some(Value::Null) | Some(Value::String(_))
                )
        })
    })
}

pub fn admission_decompose_measurement(
    prompt_tokens: i64,
    local_total: i64,
    schema_local: i64,
    method: &str,
    message_count: usize,
    version: &str,
) -> Value {
    let pt = prompt_tokens.max(0);
    let schema_tokens = if local_total > 0 {
        // Match Python: min(prompt_tokens, -(-prompt_tokens * schema_local // local_total))
        let prod = (pt as i128) * (schema_local as i128);
        let ceil_div = if prod <= 0 {
            0i64
        } else {
            ((prod + (local_total as i128) - 1) / (local_total as i128)) as i64
        };
        pt.min(ceil_div)
    } else {
        // No local denominator to scale by: the local schema count is the
        // estimate, but components must still sum to the total and stay
        // non-negative, so clamp into [0, pt] like the scaled branch.
        schema_local.clamp(0, pt)
    };
    let message_tokens = (pt - schema_tokens).max(0);
    json!({
        "measurementVersion": version,
        "messageTokens": message_tokens,
        "toolSchemaTokens": schema_tokens,
        "totalTokens": pt,
        "method": if method.is_empty() { "unknown" } else { method },
        "messageCount": message_count,
        "_toolSchemaLocalTokens": schema_local,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn admission_build_evidence(
    budget_decision: Option<&Value>,
    round_num: i64,
    stage: &str,
    action: &str,
    hard_ceiling: i64,
    target: i64,
    measurement: &Value,
    extra: Option<&Value>,
) -> Value {
    let mut ev = budget_decision
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    ev.insert("round".into(), Value::from(round_num + 1));
    ev.insert("stage".into(), Value::String(stage.to_owned()));
    ev.insert("action".into(), Value::String(action.to_owned()));
    ev.insert("hardCeilingTokens".into(), Value::from(hard_ceiling));
    ev.insert("targetTokens".into(), Value::from(target));
    if let Some(mobj) = measurement.as_object() {
        for (k, v) in mobj {
            if !k.starts_with('_') {
                ev.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(eobj) = extra.and_then(Value::as_object) {
        for (k, v) in eobj {
            ev.insert(k.clone(), v.clone());
        }
    }
    Value::Object(ev)
}

#[allow(clippy::too_many_arguments)]
pub fn admission_post_summary_decision(
    compacted: bool,
    local_failure: &str,
    has_credential_cause: bool,
    total_tokens: i64,
    message_tokens: i64,
    schema_tokens: i64,
    hard_ceiling: i64,
    decision: Option<&Value>,
) -> Value {
    if !compacted && !local_failure.is_empty() {
        let dobj = decision.and_then(Value::as_object);
        let ctx_limit = dobj
            .and_then(|d| d.get("contextWindowTokens"))
            .and_then(strict_int);
        let round_max = dobj
            .and_then(|d| d.get("resolvedOutputTokens"))
            .and_then(strict_int);
        let safety = dobj
            .and_then(|d| d.get("windowSafetyTokens"))
            .and_then(strict_int);
        let fits = match (ctx_limit, round_max, safety) {
            (Some(cl), Some(rm), Some(sf)) if cl > 0 && rm > 0 => {
                total_tokens <= hard_ceiling.min(sf) && total_tokens + rm <= cl
            }
            _ => false,
        };
        if fits {
            return json!({
                "outcome": "defer_physical_fit",
                "action": "defer_compaction_physical_fit",
                "contextLimit": ctx_limit.unwrap_or(0),
                "roundMaxTokens": round_max.unwrap_or(0),
            });
        }
        if has_credential_cause && local_failure == "summary_credentials_unavailable" {
            return json!({
                "outcome": "refuse_credentials",
                "action": "refuse_summary_credentials",
                "message": "Local prompt admission refused: summary credentials are unavailable and required context remains over the prompt ceiling. No main-provider request was sent.",
            });
        }
        return json!({
            "outcome": "refuse_compaction_error",
            "action": "refuse_compaction_error",
            "reason": local_failure,
            "message": format!(
                "Automatic context compaction failed locally before provider dispatch ({local_failure}); the prompt remains {} tokens. No main-provider request was sent.",
                format_commas(total_tokens)
            ),
        });
    }
    json!({
        "outcome": "refuse_summary_failed",
        "action": "refuse_summary_failed",
        "reason": "insufficient_reduction",
        "message": format!(
            "Local prompt admission refused before dispatch: bounded semantic compaction did not reduce required context below the local admission ceiling ({} > {} tokens; messages {}, tools {}). No main-provider request was sent.",
            format_commas(total_tokens),
            format_commas(hard_ceiling),
            format_commas(message_tokens),
            format_commas(schema_tokens),
        ),
    })
}

pub fn admission_format_reason(
    kind: &str,
    total_tokens: i64,
    message_tokens: i64,
    schema_tokens: i64,
    target: i64,
    window: Option<i64>,
) -> String {
    if kind == "pricing_tier" {
        return format!(
            "final rendered prompt {} tokens exceeds {}-token provider pricing tier (messages {} + tool schemas {}); compacting before dispatch",
            format_commas(total_tokens),
            format_commas(target),
            format_commas(message_tokens),
            format_commas(schema_tokens),
        );
    }
    let mut reason = format!(
        "final rendered prompt {} tokens exceeds {}-token admission target (messages {} + tool schemas {})",
        format_commas(total_tokens),
        format_commas(target),
        format_commas(message_tokens),
        format_commas(schema_tokens),
    );
    if let Some(w) = window.filter(|&w| w > 0) {
        reason.push_str(&format!(
            "; route window {}, output/safety headroom {}",
            format_commas(w),
            format_commas((w - target).max(0)),
        ));
    }
    reason.push_str("; local pre-dispatch safeguard. Row totals estimate the full request; the archived snapshot counts messages only.");
    reason
}

pub fn pressure_first_change_index(before: &[Value], after: &[Value]) -> usize {
    let min_len = before.len().min(after.len());
    for i in 0..min_len {
        if before[i] != after[i] {
            return i;
        }
    }
    min_len
}

pub fn pressure_first_change_with_prefix(before: &[Value], after: &[Value]) -> Value {
    let index = pressure_first_change_index(before, after);
    let stable_prefix = estimate_total_tokens(&before[..index]);
    json!({
        "index": index,
        "stablePrefix": stable_prefix,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn pressure_accept_decision(
    total_tokens: i64,
    after: i64,
    target_tokens: i64,
    mandatory: bool,
    reduction_floor: bool,
    min_reduction_ratio: f64,
    warm_prefix_tokens: i64,
    payback_rounds: Option<f64>,
    horizon: f64,
) -> Value {
    if after > target_tokens || after >= total_tokens {
        return json!({"accepted": false, "payback": Value::Null});
    }
    if reduction_floor
        && ((total_tokens - after) as f64) / (total_tokens.max(1) as f64) < min_reduction_ratio
    {
        return json!({"accepted": false, "payback": Value::Null});
    }
    if !mandatory {
        let pb = payback_rounds.unwrap_or(f64::INFINITY);
        if warm_prefix_tokens > 0 && pb > horizon {
            return json!({
                "accepted": false,
                "payback": if pb.is_finite() { json!(pb) } else { Value::Null },
            });
        }
        return json!({
            "accepted": true,
            "payback": if pb.is_finite() { json!(pb) } else { Value::Null },
        });
    }
    json!({"accepted": true, "payback": Value::Null})
}

#[allow(clippy::too_many_arguments)]
pub fn pressure_build_evidence(
    round_num: i64,
    mandatory: bool,
    total_tokens: i64,
    after: i64,
    target_tokens: i64,
    accepted: bool,
    mode: &str,
    first_change: usize,
    stable_prefix: Option<i64>,
    payback: Option<f64>,
) -> Value {
    let mut ev = Map::new();
    ev.insert("round".into(), Value::from(round_num));
    ev.insert("mandatory".into(), Value::Bool(mandatory));
    ev.insert("beforeTokens".into(), Value::from(total_tokens));
    ev.insert("candidateTokens".into(), Value::from(after));
    ev.insert("targetTokens".into(), Value::from(target_tokens));
    ev.insert("accepted".into(), Value::Bool(accepted));
    ev.insert("mode".into(), Value::String(mode.to_owned()));
    ev.insert("rewriteFromIndex".into(), Value::from(first_change));
    if let Some(sp) = stable_prefix {
        ev.insert("stablePrefixTokens".into(), Value::from(sp));
        ev.insert("rewriteTokens".into(), Value::from((after - sp).max(0)));
    }
    if let Some(pb) = payback.filter(|v| v.is_finite()) {
        ev.insert("paybackRounds".into(), json!(pb));
    }
    Value::Object(ev)
}

#[allow(clippy::too_many_arguments)]
pub fn pressure_build_evidence_with_log(
    round_num: i64,
    mandatory: bool,
    total_tokens: i64,
    after: i64,
    target_tokens: i64,
    accepted: bool,
    mode: &str,
    first_change: usize,
    stable_prefix: Option<i64>,
    payback: Option<f64>,
    conv_id: &str,
) -> Value {
    let ev = pressure_build_evidence(
        round_num,
        mandatory,
        total_tokens,
        after,
        target_tokens,
        accepted,
        mode,
        first_change,
        stable_prefix,
        payback,
    );
    let sp = stable_prefix.unwrap_or(0);
    let rewrite = (after - sp).max(0);
    let owner = if conv_id.is_empty() { "?" } else { conv_id };
    let log_message = format!(
        "[PressureL1] conv={owner} mode={mode} before={total_tokens} after={after} \
         stable={sp} rewrite={rewrite} target={target_tokens}"
    );
    json!({
        "evidence": ev,
        "logMessage": log_message,
    })
}

pub fn pressure_match_batch_envelopes(
    batch_messages: &[Value],
    start: usize,
    calls: &[Value],
    rows: &[Value],
) -> Value {
    let mut functions: Map<String, Value> = Map::new();
    for call in calls {
        if let Some(cobj) = call.as_object() {
            if let Some(id) = cobj.get("id").and_then(Value::as_str) {
                let name = cobj
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                functions.insert(id.to_owned(), Value::String(name.to_owned()));
            }
        }
    }

    let mut entries = Vec::with_capacity(batch_messages.len());
    for (offset, message) in batch_messages.iter().enumerate() {
        let Some(mobj) = message.as_object() else {
            return json!({"valid": false});
        };
        let Some(content) = mobj.get("content").and_then(Value::as_str) else {
            return json!({"valid": false});
        };
        let call_id = mobj
            .get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let matched_row = rows.iter().rev().find(|row| {
            row.as_object().is_some_and(|ro| {
                ro.get("toolCallId").and_then(Value::as_str) == Some(call_id)
                    && (ro.get("toolContent").and_then(Value::as_str) == Some(content)
                        || ro.get("toolModelContent").and_then(Value::as_str) == Some(content))
            })
        });
        let row_status = matched_row
            .and_then(Value::as_object)
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut is_trusted_envelope = false;
        if let Some(evidence) = matched_row
            .and_then(Value::as_object)
            .and_then(|r| r.get("toolResultEvidence"))
            .and_then(Value::as_object)
        {
            if evidence
                .get("resultContractVersion")
                .and_then(Value::as_str)
                == Some("tofu.tool-result/v2")
            {
                if let Some(ref_str) = evidence.get("artifactRef").and_then(Value::as_str) {
                    if artifact_ref_re().is_match(ref_str) {
                        if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(content) {
                            if parsed.get("artifactRef").and_then(Value::as_str) == Some(ref_str) {
                                is_trusted_envelope = true;
                            }
                        }
                    }
                }
            }
        }
        let fn_name = functions.get(call_id).and_then(Value::as_str).unwrap_or("");
        entries.push(json!({
            "key": (start + 1 + offset).to_string(),
            "toolName": fn_name,
            "callId": call_id,
            "isTrustedEnvelope": is_trusted_envelope,
            "rowStatus": row_status,
        }));
    }
    json!({"valid": true, "entries": entries})
}

pub fn pipeline_extract_l1_config(comp_cfg: Option<&Value>) -> Value {
    let Some(obj) = comp_cfg.and_then(Value::as_object) else {
        return json!({
            "disableL1": false,
            "disableForce": false,
            "l1Kwargs": {},
            "ignorePrefix": false,
        });
    };
    let disable_l1 = obj.get("disableDefaultL1").is_some_and(py_is_truthy);
    let disable_force = obj.get("disableForceCompact").is_some_and(py_is_truthy);
    let ignore_prefix = obj.get("ignore_cache_prefix").is_some_and(py_is_truthy);
    let mut kwargs = Map::new();
    for key in [
        "steps",
        "ignore_cache_prefix",
        "constant_overrides",
        "enable_paired_assistant_compact",
        "enable_assistant_compact",
    ] {
        if let Some(v) = obj.get(key) {
            kwargs.insert(key.into(), v.clone());
        }
    }
    json!({
        "disableL1": disable_l1,
        "disableForce": disable_force,
        "l1Kwargs": Value::Object(kwargs),
        "ignorePrefix": ignore_prefix,
    })
}

pub fn pipeline_budget_diagnostic(
    used: i64,
    context_limit: i64,
    usable: i64,
    diagnostic_ratio: f64,
    current_round: Option<&Value>,
) -> Value {
    if usable <= 0 || used < ((usable as f64) * diagnostic_ratio) as i64 {
        return json!({"record": false});
    }
    let remaining = usable - used;
    let round_val = current_round.and_then(strict_int).filter(|&r| r > 0);
    let remaining_pct = ((remaining as f64) * 100.0 / (usable as f64)).round() as i64;
    json!({
        "record": true,
        "metrics": {
            "contextLimitTokens": context_limit,
            "usableTokens": usable,
            "usedTokens": used,
            "remainingTokens": remaining.max(0),
            "overBudgetTokens": (-remaining).max(0),
            "diagnosticRatio": diagnostic_ratio,
        },
        "audit": {
            "round": round_val,
            "context_limit_tokens": context_limit,
            "usable_tokens": usable,
            "used_tokens": used,
            "remaining_tokens": remaining.max(0),
            "over_budget_tokens": (-remaining).max(0),
            "remaining_usable_pct": remaining_pct.max(0),
            "diagnostic_ratio": diagnostic_ratio,
            "token_count_kind": "estimated",
            "measurement_scope": "working_messages",
            "capacity_owner": "automatic_compaction",
        },
    })
}

pub fn pipeline_analytics_info(
    conv_id: &str,
    current_round: i64,
    tokens_before: i64,
    tokens_after: i64,
    msgs_before: usize,
    msgs_after: usize,
    trigger: &str,
) -> Value {
    let red = crate::common::reduction_pct(tokens_before, tokens_after);
    json!({
        "conv_id": conv_id,
        "round": current_round,
        "layer": "L2",
        "trigger": trigger,
        "tokens_before": tokens_before,
        "tokens_after": tokens_after,
        "token_count_kind": "estimated",
        "messages_before": msgs_before,
        "messages_after": msgs_after,
        "reduction_pct": red,
    })
}

pub fn manual_stamp_summary_stats(
    messages: &[Value],
    tokens_before: i64,
    tokens_after: i64,
    msgs_before: usize,
    msgs_after: usize,
    folded_rounds: usize,
) -> Value {
    let reduction_pct = reduction_pct(tokens_before, tokens_after);
    let mut out = Vec::with_capacity(messages.len());
    for m in messages {
        if let Some(mobj) = m.as_object() {
            if mobj.get("_isCompactionSummary").is_some_and(py_is_truthy) {
                let mut cloned = mobj.clone();
                cloned.insert("_estimatedPromptTokens".into(), Value::from(tokens_after));
                if folded_rounds > 0 {
                    cloned.insert("_foldedToolRounds".into(), Value::from(folded_rounds));
                }
                if let Some(compactions) =
                    cloned.get_mut("_compactions").and_then(Value::as_array_mut)
                {
                    for mk in compactions {
                        if let Some(mkobj) = mk.as_object_mut() {
                            mkobj.insert("tokensBefore".into(), Value::from(tokens_before));
                            mkobj.insert("tokensAfter".into(), Value::from(tokens_after));
                            mkobj.insert("msgsBefore".into(), Value::from(msgs_before));
                            mkobj.insert("msgsAfter".into(), Value::from(msgs_after));
                            mkobj.insert("reductionPct".into(), json!(reduction_pct));
                            if folded_rounds > 0 {
                                mkobj.insert("foldedToolRounds".into(), Value::from(folded_rounds));
                            }
                        }
                    }
                }
                out.push(Value::Object(cloned));
                continue;
            }
        }
        out.push(m.clone());
    }
    json!({
        "messages": out,
        "reductionPct": reduction_pct,
    })
}

pub fn reactive_pre_reason(
    reported_tokens: Option<i64>,
    wire_before: i64,
    wire_soft_limit: i64,
) -> String {
    if let Some(rt) = reported_tokens.filter(|&n| n != 0) {
        format!("prompt too long: {} tokens", format_commas(rt))
    } else if wire_before > wire_soft_limit {
        format!(
            "request body too large: {:.1} MB",
            (wire_before as f64) / 1_048_576.0
        )
    } else {
        "API rejected request as too long".to_owned()
    }
}

pub fn reactive_phase0_decision(
    tokens_before: i64,
    context_limit_hint: i64,
    wire_before: i64,
    wire_soft_limit: i64,
    preserve_source: bool,
) -> Value {
    let token_over = tokens_before > ((context_limit_hint as f64) * 0.95) as i64;
    let over_wire = wire_before > wire_soft_limit;
    let trigger = if over_wire && token_over {
        "wire+tokens"
    } else if over_wire {
        "wire"
    } else {
        "tokens"
    };
    json!({
        "tokenOver": token_over,
        "overWire": over_wire,
        "shouldStrip": !preserve_source && (over_wire || token_over),
        "trigger": trigger,
    })
}

pub fn layer1_default_steps(
    explicit_steps: Option<&Value>,
    enable_paired: bool,
    enable_assistant: bool,
) -> Value {
    if let Some(v) = explicit_steps.filter(|v| !v.is_null()) {
        return v.clone();
    }
    let mut steps = vec![
        Value::String("strip_thinking".into()),
        Value::String("compact_tool_results".into()),
    ];
    if enable_paired {
        steps.push(Value::String("fold_paired_interstitial".into()));
    }
    steps.push(Value::String("strip_cold_images".into()));
    if enable_assistant {
        steps.push(Value::String("compact_cold_assistant".into()));
    }
    Value::Array(steps)
}

pub fn layer1_sent_step_start(roles: &[String], sent_count: usize) -> Option<usize> {
    let limit = sent_count.min(roles.len());
    (0..limit).rev().find(|&i| roles[i] == "assistant")
}

pub fn layer1_format_verdict(verdict: &Value) -> String {
    let Some(v) = verdict.as_object() else {
        return "pricing unverified".to_owned();
    };
    if v.get("pricing_known").is_some_and(py_is_truthy) {
        let rw = v
            .get("rewrite_cost_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let wm = v
            .get("cache_write_mul")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let kc = v
            .get("keep_cost_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let rm = v
            .get("cache_read_mul")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let cmp = if v.get("admitted").is_some_and(py_is_truthy) {
            "<"
        } else {
            ">="
        };
        format!("rewrite {rw:.0} (write x{wm:.2}) {cmp} keep {kc:.0} (read x{rm:.2})")
    } else {
        "pricing unverified".to_owned()
    }
}
