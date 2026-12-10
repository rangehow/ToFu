//! Pure-domain compaction helpers across L2, archive, resume projection, admission, usage & routing.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::common::{
    canonical_json_compact, canonical_json_spaced, char_len, char_prefix, format_commas,
    json_dumps_spaced, nonneg_finite, py_is_truthy, sha256_hex, strict_int, strict_nonneg_finite,
    JS_MAX_SAFE_INT,
};
use crate::handoff::{is_compaction_handoff, HANDOFF_FIELD};
use crate::tokens::compaction_trigger_threshold;

/// Exact port of `_layer2/_compact._bounded_task_state_text`.
pub fn bounded_task_state_text(raw: &Value, max_chars: i64) -> String {
    let limit = max_chars.max(1_000) as usize;
    let Some(robj) = raw.as_object() else {
        return canonical_json_compact(raw);
    };
    let mut payload = Map::new();
    let mut seq_keys: Vec<String> = Vec::new();
    let mut sequences: HashMap<String, Vec<Value>> = HashMap::new();

    for (key, value) in robj {
        if let Some(arr) = value.as_array() {
            payload.insert(key.clone(), Value::Array(Vec::new()));
            seq_keys.push(key.clone());
            sequences.insert(key.clone(), arr.clone());
        } else if let Some(s) = value.as_str() {
            let scalar_limit = if key == "goal" { 4_000 } else { 1_000 };
            payload.insert(
                key.clone(),
                Value::String(char_prefix(s, scalar_limit).to_owned()),
            );
        } else {
            payload.insert(key.clone(), value.clone());
        }
    }

    let render = |p: &Map<String, Value>| canonical_json_compact(&Value::Object(p.clone()));
    let mut rendered = render(&payload);
    while char_len(&rendered) > limit {
        let longest_key = payload
            .iter()
            .filter_map(|(k, v)| {
                let s = v.as_str()?;
                if s.is_empty() {
                    None
                } else {
                    Some((k.clone(), char_len(s)))
                }
            })
            .max_by_key(|(_, len)| *len)
            .map(|(k, _)| k);
        let Some(key) = longest_key else {
            break;
        };
        let overflow = char_len(&rendered) - limit;
        if let Some(Value::String(s)) = payload.get_mut(&key) {
            let cur_len = char_len(s);
            let keep = cur_len.saturating_sub(overflow.max(1));
            *s = char_prefix(s, keep).to_owned();
        }
        rendered = render(&payload);
    }

    let longest = sequences.values().map(Vec::len).max().unwrap_or(0);
    for index in 0..longest {
        for key in &seq_keys {
            let values = &sequences[key];
            if index >= values.len() {
                continue;
            }
            let item_str = match &values[index] {
                Value::String(s) => s.clone(),
                Value::Bool(true) => "True".to_owned(),
                Value::Bool(false) => "False".to_owned(),
                Value::Null => "None".to_owned(),
                other => other.to_string(),
            };
            let clipped = char_prefix(&item_str, 600).to_owned();
            if let Some(Value::Array(arr)) = payload.get_mut(key) {
                arr.push(Value::String(clipped));
            }
            rendered = render(&payload);
            if char_len(&rendered) > limit {
                if let Some(Value::Array(arr)) = payload.get_mut(key) {
                    arr.pop();
                }
                rendered = render(&payload);
            }
        }
    }
    rendered
}

/// Exact port of `_layer2/_compact._summary_covers_state_value`.
fn state_terms_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[a-z0-9_./:-]{3,}|[\u{3400}-\u{9fff}]").expect("valid regex")
    })
}

pub fn summary_covers_state_value(summary: &str, value: &str) -> bool {
    let candidate = value
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let rendered = summary
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if candidate.is_empty() || rendered.contains(char_prefix(&candidate, 120)) {
        return true;
    }
    let mut terms: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for m in state_terms_re().find_iter(&candidate) {
        let t = m.as_str();
        if seen.insert(t) {
            terms.push(t);
        }
    }
    if terms.is_empty() {
        return false;
    }
    let required = if terms.len() <= 3 {
        1
    } else {
        (terms.len() / 4).clamp(2, 4)
    };
    let hits = terms.iter().filter(|&&t| rendered.contains(t)).count();
    hits >= required
}

/// Exact port of `_layer2/_compact._proactive_retry_growth_tokens`.
pub fn proactive_retry_growth_tokens(
    tokens_before: i64,
    reason: &str,
    economics: Option<&Value>,
    min_reduction_ratio: f64,
    min_payback_rounds: f64,
) -> i64 {
    let total = tokens_before.max(0);
    let growth = 8_192_i64.max(((total as f64) * 0.05) as i64);
    let Some(econ) = economics.and_then(Value::as_object) else {
        return growth;
    };
    let dropped = econ
        .get("dropped_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let mut proof_growth: i64 = 0;
    if reason == "low_yield" {
        let target = min_reduction_ratio.clamp(0.0, 0.99);
        let deficit = target * (total as f64) - (dropped as f64);
        if deficit > 0.0 && target < 1.0 {
            proof_growth = (deficit / (1.0 - target)).ceil() as i64;
        }
    } else if reason == "cache_negative" {
        let marginal_savings = econ
            .get("marginal_savings_per_dropped_token")
            .and_then(Value::as_f64)
            .or_else(|| econ.get("cache_read_mul").and_then(Value::as_f64))
            .unwrap_or(0.0)
            .max(0.0);
        let mut target_rounds = econ
            .get("payback_limit_rounds")
            .and_then(Value::as_f64)
            .unwrap_or(min_payback_rounds);
        if !target_rounds.is_finite() {
            target_rounds = min_payback_rounds;
        }
        target_rounds = target_rounds.max(0.0);
        let rewrite_cost = econ
            .get("rewrite_cost_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0);
        let summary_cost = econ
            .get("summary_cost_tokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0);
        let denom = marginal_savings * target_rounds;
        let total_cost = rewrite_cost + summary_cost;
        if denom > 0.0 && total_cost.is_finite() {
            let required_dropped = (total_cost / denom).ceil() as i64;
            proof_growth = (required_dropped - dropped).max(0);
        }
    }
    growth.max(proof_growth)
}

/// Exact port of `_layer2/_summary._strip_analysis`.
fn analysis_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<analysis>.*?</analysis>\s*").expect("valid regex"))
}

pub fn strip_analysis(content: &str) -> String {
    analysis_tag_re().replace_all(content, "").into_owned()
}

/// Exact port of `_layer2/_summary._summary_cache_affinity_id`.
pub fn summary_cache_affinity_id(owner_scope: &str, effective_conv_id: &str) -> String {
    let trimmed = effective_conv_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let payload = format!("tofu-l2-summary\0{owner_scope}\0{trimmed}");
    let digest = sha256_hex(payload.as_bytes());
    format!("l2s-{}", &digest[..24])
}

/// Exact port of `_layer2/_summary._summary_route_matches_quote`.
pub fn summary_route_matches_quote(summary_route: &Value, expected_route: &Value) -> bool {
    let (Some(sr), Some(er)) = (summary_route.as_object(), expected_route.as_object()) else {
        return false;
    };
    let expected_cost = er.get("projectedCostUsd").and_then(Value::as_f64);
    let actual_cost = sr.get("projectedCostUsd").and_then(Value::as_f64);
    let mut same_route = [
        "modelId",
        "providerId",
        "policy",
        "requestOwned",
        "routeIdentity",
        "_parentRouteIdentities",
    ]
    .iter()
    .all(|k| sr.get(*k) == er.get(*k));

    for route in [sr, er] {
        if let Some(ri) = route.get("routeIdentity").and_then(Value::as_object) {
            if ri.contains_key("owner_user_id")
                && !route
                    .get("_parentRouteIdentities")
                    .is_some_and(py_is_truthy)
            {
                same_route = false;
            }
        }
    }
    let req_owned = sr.get("requestOwned").is_some_and(py_is_truthy);
    let subscription_quote = req_owned
        && expected_cost.is_none()
        && actual_cost.is_none()
        && sr.get("costBasis") == er.get("costBasis");

    if req_owned {
        if let Some(emax) = er.get("maximumCostUsd").and_then(Value::as_f64) {
            let amax = sr.get("maximumCostUsd").and_then(Value::as_f64);
            if amax.is_none() || amax.unwrap() > emax {
                same_route = false;
            }
        }
        let s_cap = sr
            .get("capacityOutputTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let e_cap = er
            .get("capacityOutputTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if s_cap > e_cap {
            same_route = false;
        }
    }

    if !same_route {
        return false;
    }
    if !subscription_quote {
        match (expected_cost, actual_cost) {
            (Some(ec), Some(ac)) if ac <= ec => {}
            _ => return false,
        }
    }
    true
}

/// Exact port of `_layer2/_summary._summary_request_key` hashing.
pub fn summary_request_key_from_identity(identity: &Value) -> String {
    sha256_hex(canonical_json_spaced(identity).as_bytes())
}

/// Exact port of `_layer2/_summary_acceptance.accept_summary` decoration step.
pub fn decorate_accepted_summary(
    summary_text: &str,
    fallback: bool,
    recent_files_block: &str,
    turn_diff_block: &str,
    turn_diff_included: bool,
    recovery_max_chars: usize,
) -> Value {
    let mut text = format!("{summary_text}{recent_files_block}");
    if !turn_diff_block.is_empty() {
        text.push_str("\n\n");
        text.push_str(turn_diff_block);
    }
    let mut diff_inc = turn_diff_included;
    let mut dropped_extras = false;
    if fallback && char_len(&text) > recovery_max_chars {
        dropped_extras = true;
        text = summary_text.to_owned();
        diff_inc = false;
        if !recent_files_block.is_empty()
            && char_len(summary_text) + char_len(recent_files_block) <= recovery_max_chars
        {
            text.push_str(recent_files_block);
        }
    }
    json!({
        "text": text,
        "turnDiffIncluded": diff_inc,
        "droppedExtras": dropped_extras,
    })
}

/// Exact port of `_archive.summary_dispatch_calls`.
pub fn summary_dispatch_calls(usage: Option<&Value>) -> Vec<Value> {
    let Some(uobj) = usage.and_then(Value::as_object) else {
        return Vec::new();
    };
    let calls: Vec<Value> = match uobj.get("_summaryCalls").and_then(Value::as_array) {
        Some(arr) => arr.clone(),
        None => vec![json!({"usage": usage.unwrap()})],
    };
    let mut result = Vec::new();
    for call in calls.into_iter().take(16) {
        let meta = call
            .as_object()
            .and_then(|c| c.get("usage"))
            .and_then(Value::as_object)
            .and_then(|u| u.get("_dispatch"))
            .and_then(Value::as_object);
        let mut entry = Map::new();
        if let Some(m) = meta {
            if let Some(model) = m.get("model").and_then(Value::as_str) {
                if !model.is_empty() {
                    entry.insert(
                        "model".into(),
                        Value::String(char_prefix(model, 160).to_owned()),
                    );
                }
            }
            if let Some(pid) = m.get("provider_id").and_then(Value::as_str) {
                if !pid.is_empty() {
                    entry.insert(
                        "providerId".into(),
                        Value::String(char_prefix(pid, 160).to_owned()),
                    );
                }
            }
        }
        result.push(Value::Object(entry));
    }
    result
}

/// Exact port of `_archive._archive_boundary_notice`.
pub fn archive_boundary_notice(
    total: usize,
    omitted: usize,
    kept: usize,
    omitted_bytes: usize,
    snapshot_bytes: usize,
    budget: usize,
) -> Value {
    json!({
        "role": "system",
        "content": format!(
            "[Compaction archive boundary] This pre-compaction snapshot has {} messages ({} bytes); \
    one archive keeps at most {} bytes of messages. Its oldest {} messages ({} bytes) are omitted here; \
    the {} messages after this notice are its exact newest suffix.",
            format_commas(total as i64),
            format_commas(snapshot_bytes as i64),
            format_commas(budget as i64),
            format_commas(omitted as i64),
            format_commas(omitted_bytes as i64),
            format_commas(kept as i64),
        ),
        "_compactionArchiveBoundary": {
            "totalMessages": total,
            "omittedMessages": omitted,
            "archivedMessages": kept,
            "omittedBytes": omitted_bytes,
            "snapshotBytes": snapshot_bytes,
            "messagesBudgetBytes": budget,
        },
    })
}

/// Exact port of `_archive._bounded_archive_messages` planning from per-message encoded byte sizes.
pub fn bounded_archive_plan(sizes: &[usize], budget: usize) -> Value {
    let sum_sizes: usize = sizes.iter().sum();
    let snapshot_bytes = 2 + sum_sizes + sizes.len().saturating_sub(1);
    if snapshot_bytes <= budget {
        return json!({"fits": true, "start": 0, "notice": null});
    }
    let total = sizes.len();
    let max_notice =
        archive_boundary_notice(total, total, total, snapshot_bytes, snapshot_bytes, budget);
    let reserved = serde_json::to_string(&max_notice).map_or(0, |s| s.len());
    let room = budget.saturating_sub(2 + reserved);
    let mut start = total;
    let mut kept_bytes = 0usize;
    while start > 0 && kept_bytes + 1 + sizes[start - 1] <= room {
        start -= 1;
        kept_bytes += 1 + sizes[start];
    }
    let omitted_bytes: usize = sizes[..start].iter().sum();
    let notice = archive_boundary_notice(
        total,
        start,
        total - start,
        omitted_bytes,
        snapshot_bytes,
        budget,
    );
    json!({
        "fits": false,
        "start": start,
        "notice": notice,
    })
}

/// Exact port of `_resume_projection._digest`.
pub fn canonical_digest(value: &Value) -> String {
    sha256_hex(canonical_json_compact(value).as_bytes())
}

pub fn history_digest(config: &Value) -> Option<String> {
    let cobj = config.as_object()?;
    if let Some(proof) = cobj
        .get("_modelReplayHistoryProof")
        .filter(|v| v.is_object())
    {
        return Some(canonical_digest(&json!({"proof": proof})));
    }
    if let Some(base) = cobj.get("_modelReplayBase").filter(|v| v.is_array()) {
        return Some(canonical_digest(&json!({"turns": base})));
    }
    None
}

pub fn is_compaction_receipt(receipt: &Value) -> bool {
    let Some(robj) = receipt.as_object() else {
        return true;
    };
    robj.contains_key("summary")
        || robj.get("implementation").and_then(Value::as_str) != Some("suspended_working_context")
}

#[allow(clippy::too_many_arguments)]
pub fn witness_mismatch(
    witness: &Value,
    receipt: &Value,
    policy_digest: &str,
    history_digest_val: &str,
    expected_bg_digest: &str,
    expected_exec_digest: Option<&Value>,
    rounds_len: usize,
    actual_tool_prefix_digest: Option<&str>,
) -> Option<&'static str> {
    // A non-object witness can never prove a match: fail closed as
    // unavailable instead of reporting "no mismatch" to the caller.
    let Some(wobj) = witness.as_object() else {
        return Some("unavailable");
    };
    if wobj.get("policyDigest").and_then(Value::as_str) != Some(policy_digest) {
        return Some("settings_changed");
    }
    if wobj.get("historyDigest").and_then(Value::as_str) != Some(history_digest_val) {
        return Some("history_changed");
    }
    let summary = receipt
        .as_object()
        .and_then(|r| r.get("summary"))
        .and_then(Value::as_object);
    if is_compaction_receipt(receipt) {
        let accepted = summary.and_then(|s| s.get("accepted")) == Some(&Value::Bool(true));
        let complete = summary.and_then(|s| s.get("complete")) == Some(&Value::Bool(true));
        if !accepted || !complete {
            return Some("unavailable");
        }
    }
    if wobj.get("backgroundDigest").and_then(Value::as_str) != Some(expected_bg_digest) {
        return Some("progress_changed");
    }
    if let Some(exec_d) = wobj.get("executionDigest") {
        if !exec_d.is_null() && Some(exec_d) != expected_exec_digest {
            return Some("progress_changed");
        }
    }
    let count = wobj.get("toolRoundCount").and_then(strict_int);
    match count {
        Some(c) if c >= 0 && (c as usize) <= rounds_len => {}
        _ => return Some("progress_changed"),
    }
    if wobj.get("toolPrefixDigest").and_then(Value::as_str) != actual_tool_prefix_digest {
        return Some("progress_changed");
    }
    None
}

pub fn validated_archive_post_messages_check(
    item: &Value,
    expected_receipt: &Value,
    max_messages: usize,
    max_entry_bytes: usize,
) -> bool {
    if !py_is_truthy(expected_receipt) {
        return false;
    }
    let Some(iobj) = item.as_object() else {
        return false;
    };
    let arch_receipt = iobj
        .get("archive")
        .and_then(Value::as_object)
        .and_then(|a| a.get("receipt"));
    if arch_receipt != Some(expected_receipt) {
        return false;
    }
    let Some(post) = iobj.get("postMessages").and_then(Value::as_array) else {
        return false;
    };
    if post.is_empty() || post.len() > max_messages || !post.iter().all(Value::is_object) {
        return false;
    }
    let encoded_bytes = json_dumps_spaced(&Value::Array(post.clone())).len();
    if encoded_bytes > max_entry_bytes {
        return false;
    }
    if is_compaction_receipt(expected_receipt) && !post.iter().any(is_compaction_handoff) {
        return false;
    }
    true
}

pub fn detached_archive_records_check(
    items: &Value,
    conversation_id: &str,
    max_candidates: usize,
    max_entry_bytes: usize,
) -> Option<Map<String, Value>> {
    let arr = items.as_array()?;
    if arr.len() > max_candidates {
        return None;
    }
    if json_dumps_spaced(items).len() > max_entry_bytes {
        return None;
    }
    let mut records = Map::new();
    let mut order: Vec<(i64, usize, Vec<u8>)> = Vec::with_capacity(arr.len());
    for item in arr {
        let iobj = item.as_object()?;
        if iobj.len() != 2 || !iobj.contains_key("archive") || !iobj.contains_key("postMessages") {
            return None;
        }
        let row = iobj.get("archive")?.as_object()?;
        let post = iobj.get("postMessages")?;
        let receipt = row.get("receipt")?.as_object()?;
        let id = row.get("id")?.as_str()?;
        let created_at = row.get("createdAt").and_then(strict_int)?;
        if row.get("convId").and_then(Value::as_str) != Some(conversation_id)
            || row.get("resultStatus").and_then(Value::as_str) != Some("completed")
            || receipt.get("status").and_then(Value::as_str) != Some("completed")
            || id.is_empty()
            || char_len(id) > 128
            || created_at < 0
            || records.contains_key(id)
            || (!post.is_null() && !post.is_array())
        {
            return None;
        }
        if let Some(w) = receipt.get("resumeWitness") {
            if !w.is_null() {
                let wobj = w.as_object()?;
                strict_int(wobj.get("version")?)?;
            }
        }
        let key = id.as_bytes().to_vec();
        order.push((created_at, key.len(), key));
        records.insert(id.to_owned(), item.clone());
    }
    let mut sorted = order.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    if order == sorted {
        Some(records)
    } else {
        None
    }
}

/// Exact port of `_admission_budget.admission_ceiling_for_resolved_output`.
pub fn admission_ceiling_for_resolved_output(window: i64, window_safety: i64, output: i64) -> i64 {
    window_safety.max(1).min((window - output).max(1))
}

/// Exact port of `_prompt_admission.plan_dispatch_prompt_limit`.
pub fn plan_dispatch_prompt_limit(
    total: Option<&Value>,
    window: Option<&Value>,
    output: Option<&Value>,
    output_reserve: i64,
    compaction_reserve: i64,
    summary_trigger_ratio: f64,
) -> &'static str {
    let (Some(t), Some(w), Some(o)) = (
        total.and_then(strict_int),
        window.and_then(strict_int),
        output.and_then(strict_int),
    ) else {
        return "unknown";
    };
    if t <= 0 || t > JS_MAX_SAFE_INT || w <= 0 || w > JS_MAX_SAFE_INT || o <= 0 || o >= w {
        return "unknown";
    }
    let (_, window_safety, _) = compaction_trigger_threshold(
        w,
        output_reserve,
        compaction_reserve,
        summary_trigger_ratio,
        0,
        0,
    );
    let ceiling = admission_ceiling_for_resolved_output(w, window_safety, o);
    if t <= ceiling {
        "fits"
    } else {
        "needs_compaction"
    }
}

/// Exact port of `_prompt_admission.sent_prompt_admission`.
pub fn sent_prompt_admission(
    admission: &Value,
    admitted_local_schema: Option<&Value>,
    sent_local_schema: i64,
) -> Value {
    let mut restated = admission.as_object().cloned().unwrap_or_default();
    let serving_schema = restated
        .get("toolSchemaTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let local_schema = admitted_local_schema.and_then(strict_int).unwrap_or(0);
    let sent_serving = if local_schema > 0 {
        // JSON-supplied counts can overflow i64 multiplication in debug
        // (panic) or wrap in release; widen before scaling, then clamp.
        let num = i128::from(sent_local_schema) * i128::from(serving_schema);
        let local = i128::from(local_schema);
        let scaled = if num >= 0 {
            (num + local - 1) / local
        } else {
            num / local
        };
        i64::try_from(scaled).unwrap_or(if scaled < 0 { i64::MIN } else { i64::MAX })
    } else {
        sent_local_schema
    };
    let prev_total = restated
        .get("totalTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let msg_tokens = restated
        .get("messageTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    restated.insert(
        "admittedToolSchemaTokens".into(),
        Value::from(serving_schema),
    );
    restated.insert("admittedTotalTokens".into(), Value::from(prev_total));
    restated.insert("toolSchemaTokens".into(), Value::from(sent_serving));
    restated.insert(
        "totalTokens".into(),
        Value::from(msg_tokens.saturating_add(sent_serving)),
    );
    Value::Object(restated)
}

/// Exact port of `_idle.activity_timestamp_ms`.
pub fn activity_timestamp_ms(value: Option<&Value>) -> i64 {
    match value.and_then(strict_int) {
        Some(v) if v > 0 && v <= JS_MAX_SAFE_INT => v,
        _ => 0,
    }
}

/// Exact port of `_coverage.summary_coverage` pure scan (returns None or base dict + anchor role).
pub fn compute_summary_coverage_base(
    messages: &[Value],
    folded_indices: &[usize],
    conv_id: &str,
) -> Option<Value> {
    if folded_indices.is_empty() {
        return None;
    }
    let identified = |msg: &Value| -> String {
        msg.as_object()
            .and_then(|o| o.get("_turnId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let live_execution = |msg: &Value| -> bool {
        let Some(mobj) = msg.as_object() else {
            return false;
        };
        if !identified(msg).is_empty() {
            return false;
        }
        if crate::common::obj_truthy(mobj, "_contextComposer") || is_compaction_handoff(msg) {
            return false;
        }
        let role = mobj.get("role").and_then(Value::as_str).unwrap_or("");
        role == "assistant" || role == "tool" || crate::common::obj_truthy(mobj, "_isInboxInject")
    };

    let mut first = String::new();
    for &idx in folded_indices {
        if idx >= messages.len() {
            continue;
        }
        let msg = &messages[idx];
        let prior_first = if is_compaction_handoff(msg) {
            msg.as_object()
                .and_then(|m| m.get(HANDOFF_FIELD))
                .and_then(Value::as_object)
                .and_then(|h| h.get("coverage"))
                .and_then(Value::as_object)
                .and_then(|c| c.get("firstTurnId"))
                .and_then(Value::as_str)
                .unwrap_or("")
        } else {
            ""
        };
        first = if !prior_first.is_empty() {
            prior_first.to_owned()
        } else {
            identified(msg)
        };
        if !first.is_empty() {
            break;
        }
    }
    let end = *folded_indices.iter().max()?;
    if end >= messages.len() {
        return None;
    }
    let anchor = (0..=end)
        .rev()
        .find(|&i| !identified(&messages[i]).is_empty())?;
    if first.is_empty() {
        return None;
    }
    let last = identified(&messages[anchor]);
    let through_reply = messages[anchor + 1..=end].iter().any(live_execution);
    let anchor_is_user = messages[anchor]
        .as_object()
        .and_then(|o| o.get("role"))
        .and_then(Value::as_str)
        == Some("user");

    Some(json!({
        "coverage": {
            "conversationId": conv_id,
            "firstTurnId": first,
            "lastTurnId": last,
            "throughReply": through_reply,
        },
        "lastTurnId": last,
        "throughReply": through_reply,
        "anchorIsUser": anchor_is_user,
    }))
}

/// Exact port of `_summary_routing._bucket_aa`.
pub fn bucket_aa(profiles: &[Value]) -> Option<Value> {
    let mut best: Option<(f64, f64, String, Value)> = None;
    for profile in profiles {
        let scores = profile
            .as_object()
            .and_then(|p| p.get("aaScores"))
            .and_then(Value::as_object)?;
        let score = strict_nonneg_finite(scores.get("intelligence"))?;
        if scores.get("source").and_then(Value::as_str) != Some("Artificial Analysis")
            || scores.get("match").and_then(Value::as_str) != Some("exact")
        {
            return None;
        }
        let fetched_at = strict_nonneg_finite(scores.get("fetched_at")).unwrap_or(0.0);
        let slug = scores
            .get("aa_slug")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let cand = (score, fetched_at, slug, Value::Object(scores.clone()));
        let replace = match &best {
            None => true,
            Some(cur) => cand
                .0
                .total_cmp(&cur.0)
                .then_with(|| cand.1.total_cmp(&cur.1))
                .then_with(|| cand.2.cmp(&cur.2))
                .is_lt(),
        };
        if replace {
            best = Some(cand);
        }
    }
    best.map(|(score, _, _, scores)| json!({"score": score, "scores": scores}))
}

/// Pure-Rust validation & arithmetic for `_summary_routing._project_cost`.
#[allow(clippy::too_many_arguments)]
pub fn project_cost_compute(
    provider_id: &str,
    raw: &Value,
    resolved_input: f64,
    resolved_output: f64,
    resolved_currency: &str,
    selected_tier_id: Option<&Value>,
    input_tokens: i64,
    output_tokens: i64,
    usd_to_cny: Option<&Value>,
    exchange_rate_source: Option<&str>,
) -> Option<Value> {
    if input_tokens < 0 || output_tokens < 0 {
        return None;
    }
    let raw_obj = raw.as_object()?;
    if raw_obj.is_empty()
        || raw_obj
            .get("unit")
            .and_then(Value::as_str)
            .unwrap_or("per_million_tokens")
            != "per_million_tokens"
        || ["peak", "peakMul", "peakSchedule"]
            .iter()
            .any(|k| raw_obj.contains_key(*k))
    {
        return None;
    }

    let tiers_vec: Vec<&Map<String, Value>> = match raw_obj.get("contextTiers") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for t in arr {
                out.push(t.as_object()?);
            }
            out
        }
        _ => return None,
    };
    if !tiers_vec.is_empty() {
        let mut limits: Vec<i64> = Vec::with_capacity(tiers_vec.len());
        for t in &tiers_vec {
            let lim = t.get("maxPromptTokens").and_then(strict_int)?;
            if lim <= 0 {
                return None;
            }
            limits.push(lim);
        }
        let mut uniq = limits.clone();
        uniq.sort_unstable();
        uniq.dedup();
        if uniq.len() != limits.len() || input_tokens > *limits.iter().max()? {
            return None;
        }
    }

    let raw_unit = raw_obj
        .get("unit")
        .and_then(Value::as_str)
        .unwrap_or("per_million_tokens");
    let raw_cur = raw_obj
        .get("currency")
        .and_then(Value::as_str)
        .unwrap_or("");

    let rows_to_check: Vec<&Map<String, Value>> = if tiers_vec.is_empty() {
        vec![raw_obj]
    } else {
        tiers_vec.clone()
    };
    for row in &rows_to_check {
        if row.get("unit").and_then(Value::as_str).unwrap_or(raw_unit) != "per_million_tokens"
            || ["peak", "peakMul", "peakSchedule"]
                .iter()
                .any(|k| row.contains_key(*k))
        {
            return None;
        }
        if strict_nonneg_finite(row.get("input")).is_none()
            || strict_nonneg_finite(row.get("output")).is_none()
        {
            return None;
        }
        let cur = row
            .get("currency")
            .and_then(Value::as_str)
            .unwrap_or(raw_cur)
            .to_uppercase();
        if cur != "USD" && cur != "CNY" {
            return None;
        }
        if !tiers_vec.is_empty() {
            let lim = row.get("maxPromptTokens").and_then(strict_int)?;
            if lim <= 0 {
                return None;
            }
        }
        for key in ["cache_read", "cache_write", "cacheReadMul", "cacheWriteMul"] {
            if let Some(v) = row.get(key) {
                strict_nonneg_finite(Some(v))?;
            }
        }
    }
    for key in ["cache_read", "cache_write", "cacheReadMul", "cacheWriteMul"] {
        if let Some(v) = raw_obj.get(key) {
            strict_nonneg_finite(Some(v))?;
        }
    }

    let row: &Map<String, Value> = if !tiers_vec.is_empty() {
        let mut ordered = tiers_vec;
        ordered.sort_by_key(|t| t.get("maxPromptTokens").and_then(strict_int).unwrap_or(0));
        ordered
            .iter()
            .copied()
            .find(|t| input_tokens <= t.get("maxPromptTokens").and_then(strict_int).unwrap_or(0))
            .unwrap_or_else(|| *ordered.last().unwrap())
    } else {
        raw_obj
    };

    let cache_rate = |abs_k: &str, mul_k: &str| -> Option<f64> {
        if let Some(v) = row.get(abs_k).and_then(Value::as_f64) {
            return Some(v);
        }
        if let Some(v) = row.get(mul_k).and_then(Value::as_f64) {
            return Some(resolved_input * v);
        }
        if let Some(v) = raw_obj.get(abs_k).and_then(Value::as_f64) {
            return Some(v);
        }
        if let Some(v) = raw_obj.get(mul_k).and_then(Value::as_f64) {
            return Some(resolved_input * v);
        }
        None
    };

    let write_rate = cache_rate("cache_write", "cacheWriteMul");
    let read_rate = cache_rate("cache_read", "cacheReadMul");
    for r in [
        Some(resolved_input),
        Some(resolved_output),
        read_rate,
        write_rate,
    ]
    .into_iter()
    .flatten()
    {
        if !r.is_finite() || r < 0.0 {
            return None;
        }
    }

    let currency = if !resolved_currency.is_empty() {
        resolved_currency.to_uppercase()
    } else {
        raw_cur.to_uppercase()
    };
    let mut exchange_rate: Option<f64> = None;
    let mut exchange_source = "identity".to_owned();
    if currency == "CNY" {
        let fx = strict_nonneg_finite(usd_to_cny)?;
        if fx <= 0.0 {
            return None;
        }
        exchange_rate = Some(fx);
        exchange_source = match exchange_rate_source {
            Some("api") => "pricing_api".to_owned(),
            Some("default") => "pricing_default".to_owned(),
            _ => "shared_pricing_state".to_owned(),
        };
    }
    let conversion = if currency == "CNY" {
        1.0 / exchange_rate?
    } else {
        1.0
    };
    let use_write = write_rate.is_some_and(|w| w > resolved_input);
    let prompt_rate = if use_write {
        write_rate.unwrap()
    } else {
        resolved_input
    };
    let projected = ((input_tokens as f64) * prompt_rate
        + (output_tokens as f64) * resolved_output)
        * conversion
        / 1e6;
    if !projected.is_finite() {
        return None;
    }

    Some(json!({
        "cost": projected,
        "basis": {
            "source": "declared_offering_pricing",
            "estimated": true,
            "providerId": provider_id,
            "currency": currency,
            "unit": "per_million_tokens",
            "usdToCny": exchange_rate,
            "currencyRateSource": exchange_source,
            "tierId": selected_tier_id.cloned().unwrap_or(Value::Null),
            "promptTokens": input_tokens,
            "outputTokens": output_tokens,
            "uncachedInputTokens": if use_write { 0 } else { input_tokens },
            "cacheReadTokens": 0,
            "cacheWriteTokens": if use_write { input_tokens } else { 0 },
            "cacheAssumption": "cold_no_reuse_upper_bound",
            "rates": {
                "input": resolved_input,
                "output": resolved_output,
                "cacheRead": read_rate,
                "cacheWrite": write_rate,
            },
        },
    }))
}

/// Project route cost directly from verified `_verified_rates` output (folds `_project_route_cost` rate-card assembly).
#[allow(clippy::too_many_arguments)]
pub fn project_cost_from_verified_rates(
    provider_id: &str,
    rates: &Value,
    pricing_tier_id: Option<&Value>,
    input_tokens: i64,
    output_tokens: i64,
    usd_to_cny: Option<&Value>,
    exchange_rate_source: Option<&str>,
) -> Option<Value> {
    let robj = rates.as_object()?;
    let currency = robj.get("currency")?.as_str()?;
    let resolved_input = strict_nonneg_finite(robj.get("input"))?;
    let resolved_output = strict_nonneg_finite(robj.get("output"))?;
    let mut raw = Map::new();
    raw.insert("unit".into(), Value::String("per_million_tokens".into()));
    raw.insert("currency".into(), Value::String(currency.to_owned()));
    for key in ["input", "output", "cacheReadMul", "cacheWriteMul"] {
        if let Some(v) = robj.get(key) {
            raw.insert(key.into(), v.clone());
        }
    }
    let mut res = project_cost_compute(
        provider_id,
        &Value::Object(raw),
        resolved_input,
        resolved_output,
        currency,
        None,
        input_tokens,
        output_tokens,
        usd_to_cny,
        exchange_rate_source,
    )?;
    if let Some(basis) = res.get_mut("basis").and_then(Value::as_object_mut) {
        if let Some(src) = robj.get("source") {
            basis.insert("source".into(), src.clone());
        }
        basis.insert(
            "tierId".into(),
            pricing_tier_id.cloned().unwrap_or(Value::Null),
        );
    }
    Some(res)
}

/// Stateful per-conversation compaction usage accumulator (`_compaction_usage.py`).
#[derive(Default)]
pub struct CompactionUsageStore {
    by_conv: HashMap<String, Map<String, Value>>,
}

const MAX_CALL_ROWS: usize = 16;

impl CompactionUsageStore {
    pub fn record(&mut self, conv_id: &str, usage: &Value, merged_totals: &Value, kind: &str) {
        if conv_id.is_empty() {
            return;
        }
        let Some(uobj) = usage.as_object() else {
            return;
        };
        let acc = self.by_conv.entry(conv_id.to_owned()).or_insert_with(|| {
            let mut m = Map::new();
            m.insert("n_calls".into(), Value::from(0));
            m.insert("calls".into(), Value::Array(Vec::new()));
            m
        });
        let n_calls = acc.get("n_calls").and_then(Value::as_i64).unwrap_or(0) + 1;
        acc.insert("n_calls".into(), Value::from(n_calls));

        if let Some(mobj) = merged_totals.as_object() {
            for (k, v) in mobj {
                if k != "n_calls" && k != "calls" && k != "timing" {
                    acc.insert(k.clone(), v.clone());
                }
            }
        }

        let dispatch = uobj.get("_dispatch").and_then(Value::as_object);
        let mut call_row = Map::new();
        call_row.insert(
            "kind".into(),
            Value::String(if kind.is_empty() {
                "summary".into()
            } else {
                kind.to_owned()
            }),
        );
        call_row.insert("usage".into(), Value::Object(uobj.clone()));
        if let Some(d) = dispatch {
            let m_val = d
                .get("logical_model")
                .filter(|v| py_is_truthy(v))
                .or_else(|| d.get("model").filter(|v| py_is_truthy(v)));
            if let Some(mv) = m_val {
                let s = match mv {
                    Value::String(st) => st.clone(),
                    other => other.to_string(),
                };
                call_row.insert("model".into(), Value::String(s));
            }
            if let Some(pv) = d.get("provider_id").filter(|v| py_is_truthy(v)) {
                let s = match pv {
                    Value::String(st) => st.clone(),
                    other => other.to_string(),
                };
                call_row.insert("provider_id".into(), Value::String(s));
            }
        }

        let calls = acc
            .entry("calls".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = calls.as_array_mut() {
            arr.push(Value::Object(call_row));
            if arr.len() > MAX_CALL_ROWS {
                let drop_n = arr.len() - MAX_CALL_ROWS;
                arr.drain(0..drop_n);
            }
        }

        if let Some(d) = dispatch {
            let timing_val = acc
                .entry("timing".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(timing) = timing_val.as_object_mut() {
                if let Some(lat) = nonneg_finite(d.get("latency_ms")) {
                    let prev = timing
                        .get("modelWallMs")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    timing.insert("modelWallMs".into(), json!(prev + lat));
                }
                if let Some(qw) = nonneg_finite(d.get("queue_wait_ms")) {
                    let prev = timing
                        .get("queueWaitMs")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    timing.insert("queueWaitMs".into(), json!(prev + qw));
                }
                if let Some(qm) = d.get("queue_wait_measurement").and_then(Value::as_str) {
                    if !qm.is_empty() {
                        let prev = timing.get("queueMeasurement").and_then(Value::as_str);
                        let next_qm = match prev {
                            None => qm.to_owned(),
                            Some(p) if p == qm => qm.to_owned(),
                            Some(_) => "mixed".to_owned(),
                        };
                        timing.insert("queueMeasurement".into(), Value::String(next_qm));
                    }
                }
                if let Some(fo) = d.get("first_content_at_unix_ns").and_then(strict_int) {
                    if fo > 0 {
                        let prev = timing
                            .get("firstModelOutputAtUnixNs")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let next_fo = if prev > 0 { prev.min(fo) } else { fo };
                        timing.insert("firstModelOutputAtUnixNs".into(), Value::from(next_fo));
                    }
                }
                if let Some(m) = d.get("ttft_measurement").and_then(Value::as_str) {
                    if !m.is_empty() {
                        timing.insert("ttftMeasurement".into(), Value::String(m.to_owned()));
                    }
                } else if timing
                    .get("firstModelOutputAtUnixNs")
                    .is_some_and(py_is_truthy)
                    && d.get("ttft_ms").is_some_and(|v| v.is_number())
                {
                    timing.insert(
                        "ttftMeasurement".into(),
                        Value::String("streaming_first_content_measured".into()),
                    );
                }
            }
        }
    }

    pub fn get(&self, conv_id: &str) -> Value {
        if conv_id.is_empty() {
            return json!({});
        }
        self.by_conv
            .get(conv_id)
            .map(|m| Value::Object(m.clone()))
            .unwrap_or_else(|| json!({}))
    }

    pub fn pop(&mut self, conv_id: &str) -> Value {
        if conv_id.is_empty() {
            return json!({});
        }
        self.by_conv
            .remove(conv_id)
            .map(Value::Object)
            .unwrap_or_else(|| json!({}))
    }

    pub fn reset(&mut self, conv_id: &str) {
        if !conv_id.is_empty() {
            self.by_conv.remove(conv_id);
        }
    }

    pub fn len(&self) -> usize {
        self.by_conv.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_conv.is_empty()
    }

    pub fn keys(&self) -> Vec<String> {
        self.by_conv.keys().cloned().collect()
    }
}
