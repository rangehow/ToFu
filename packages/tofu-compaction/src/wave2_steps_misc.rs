//! Wave 2 Rust ops for pressure L1, source planning, pipeline, tool-results archive,
//! receipt usage, archive payloads, anchor split, reactive recovery, faithful methods,
//! persist dispatch, layer 1, steps grants, advanced host, L2 prep, lifecycle & coverage.

use std::collections::HashSet;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::anchor::split_cold_rounds_counts;
use crate::common::{
    adjacent_tool_call_result_pairs, canonical_json_spaced, char_len, char_prefix, coerce_count,
    estimate_total_tokens, format_commas, human_size, json_dumps_spaced, py_is_truthy, py_round,
    strict_int, val_to_py_str_or_empty,
};
use crate::continuity::observations_to_fold_by_tokens;
use crate::handoff::{apiform_tool_rounds, is_compaction_handoff, make_compaction_handoff};
use crate::history::{collect_history_entries, history_entries};
use crate::layer2_helpers::summary_dispatch_calls;
use crate::methods::select_middle_turns;
use crate::orchestration_helpers::steps_check_grant;
use crate::persist::{
    first_meaningful_line, format_single_persist_result, plan_fetch_url_split,
    plan_find_files_split, plan_search_files_split, plan_web_search_split, short_id,
    truncate_head_tail,
};
use crate::pipeline_resume::{
    layer1_default_steps, layer1_format_verdict, pressure_match_batch_envelopes,
};
use crate::receipt::build_compaction_receipt;
use crate::summary_cost::aggregate_summary_cost_calls;

// ─────────────────────────────────────────────────────────────────────────────
// Formatting helpers matching Python repr / %s / %r conventions
// ─────────────────────────────────────────────────────────────────────────────

fn log_id(conv_id: &str) -> String {
    if conv_id.is_empty() {
        "?".to_owned()
    } else {
        char_prefix(conv_id, 12).to_owned()
    }
}

fn py_repr_str(s: &str) -> String {
    // Python single-quoted repr for ASCII/UTF-8 identifiers and step names.
    if s.contains('\'') && !s.contains('"') {
        let escaped = s.replace('\\', "\\\\");
        format!("\"{escaped}\"")
    } else {
        let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
        format!("'{escaped}'")
    }
}

fn py_repr_str_list(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| py_repr_str(s)).collect();
    format!("[{}]", inner.join(", "))
}

fn py_bool_str(b: bool) -> &'static str {
    if b {
        "True"
    } else {
        "False"
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. Pressure L1 (`_pressure.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Plan `retain_oversized_tool_batch` directly from raw messages and raw toolRound rows.
pub fn pressure_plan_retain_batch(
    messages: &[Value],
    aborted: bool,
    rows: &[Value],
    target_tokens: i64,
    schema_tokens: i64,
) -> Value {
    if aborted {
        return json!({"valid": false});
    }
    let spans = apiform_tool_rounds(messages);
    let Some(&(start, end)) = spans.last() else {
        return json!({"valid": false});
    };
    let calls = messages[start]
        .as_object()
        .and_then(|o| o.get("tool_calls"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if adjacent_tool_call_result_pairs(&messages[start..end]).len() != calls.len() {
        return json!({"valid": false});
    }
    let matched = pressure_match_batch_envelopes(&messages[start + 1..end], start, calls, rows);
    if !matched
        .get("valid")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({"valid": false});
    }
    let budget = (target_tokens - schema_tokens).div_euclid(4).max(1);
    json!({
        "valid": true,
        "start": start,
        "end": end,
        "resultsCount": end.saturating_sub(start + 1),
        "budget": budget,
        "entries": matched.get("entries").cloned().unwrap_or_else(|| json!([])),
    })
}

/// Apply reduced batch contents onto a candidate message list, patching error status envelopes.
pub fn pressure_apply_retained_batch(
    messages: &[Value],
    reduced_contents: &Map<String, Value>,
    origin_status: &Map<String, Value>,
) -> Result<Value, String> {
    let mut candidate = messages.to_vec();
    for (key, new_val) in reduced_contents {
        let Ok(idx) = key.parse::<usize>() else {
            continue;
        };
        let Some(orig_msg) = messages.get(idx) else {
            continue;
        };
        let mut final_content = new_val.clone();
        let orig_content = orig_msg
            .as_object()
            .and_then(|o| o.get("content"))
            .unwrap_or(&Value::Null);
        let status = origin_status.get(key).and_then(Value::as_str).unwrap_or("");
        if matches!(status, "error" | "failed") && &final_content != orig_content {
            if let Some(s) = final_content.as_str() {
                let mut parsed: Value =
                    serde_json::from_str(s).map_err(|e| format!("invalid JSON: {e}"))?;
                if let Some(obj) = parsed.as_object_mut() {
                    obj.insert("status".into(), Value::String("error".into()));
                    obj.insert("executionStatus".into(), Value::String("error".into()));
                }
                final_content = Value::String(json_dumps_spaced(&parsed));
            }
        }
        if let Some(mobj) = candidate[idx].as_object_mut() {
            mobj.insert("content".into(), final_content);
        }
    }
    let changed = candidate != messages;
    Ok(json!({
        "changed": changed,
        "candidate": candidate,
    }))
}

/// Evaluate `try_pressure_l1` eligibility and build deterministic L1 options.
#[allow(clippy::too_many_arguments)]
pub fn pressure_plan_l1_options(
    messages: &[Value],
    total_tokens: i64,
    target_tokens: i64,
    schema_tokens: i64,
    aborted: bool,
    mandatory: bool,
    micro_hot_tail_tokens: i64,
) -> Value {
    if total_tokens <= target_tokens || aborted {
        return json!({"eligible": false, "hasTools": false, "hasComposer": false});
    }
    let has_tools = messages.iter().any(|m| {
        m.as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            == Some("tool")
    });
    let has_composer = messages.iter().any(|m| {
        m.as_object()
            .and_then(|o| o.get("_contextComposer"))
            .is_some_and(py_is_truthy)
    });
    if !has_tools && !has_composer {
        return json!({"eligible": false, "hasTools": false, "hasComposer": false});
    }
    let hot_budget =
        micro_hot_tail_tokens.min((target_tokens - schema_tokens).div_euclid(4).max(0));
    json!({
        "eligible": true,
        "hasTools": has_tools,
        "hasComposer": has_composer,
        "hotBudget": hot_budget,
        "options": {
            "steps": [
                "strip_thinking",
                "compact_tool_results",
                "strip_cold_images",
                "compact_cold_assistant",
            ],
            "ignore_cache_prefix": true,
            "keep_refetched_results": !mandatory,
            "constant_overrides": {
                "MICRO_HOT_TAIL_TOKENS": hot_budget,
            },
        },
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. Source planning (`_layer2/_source_plan.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Partition messages into `old`, `recent`, `cold`, `retainedEntries`, `selectedSourceIndices`,
/// and optionally build `continuationReserve` & `continuityHandoff`.
#[allow(clippy::too_many_arguments)]
pub fn source_plan_partition(
    messages: &[Value],
    boundary: usize,
    recent_indices: &[usize],
    cold_indices: &[usize],
    protected_skill_indices: &[usize],
    anchor_idx: Option<usize>,
    handoff_phase: &str,
    recent_files_block: &str,
    turn_diff_block: &str,
    task_model: &str,
    tokens_before: i64,
    log_prefix: &str,
    dispatch_target: Option<i64>,
    summary_max_tokens: i64,
    summary_dispatch_max_tokens: i64,
    continuity_text: Option<&str>,
) -> Result<Value, String> {
    let protected: HashSet<usize> = protected_skill_indices.iter().copied().collect();
    let mut recent_set: HashSet<usize> = recent_indices.iter().copied().collect();
    recent_set.extend(protected.iter().copied());

    let recent_after_skill: Vec<usize> = (0..messages.len())
        .filter(|i| recent_set.contains(i))
        .collect();
    let cold_after_skill: Vec<usize> = cold_indices
        .iter()
        .copied()
        .filter(|i| !protected.contains(i))
        .collect();

    let mut folded_handoff_indices: Vec<usize> = Vec::new();
    let mut final_recent_indices: Vec<usize> = Vec::new();
    for i in recent_after_skill {
        if is_compaction_handoff(&messages[i]) {
            folded_handoff_indices.push(i);
        } else {
            final_recent_indices.push(i);
        }
    }

    if boundary >= messages.len() {
        let model = if task_model.is_empty() {
            "?"
        } else {
            task_model
        };
        let err_log = format!(
            "{log_prefix} [Compact] REFUSING — no user message found to anchor preservation. \
             msg_count={}  tokens={tokens_before}  model={model}",
            messages.len()
        );
        return Ok(json!({
            "refused": true,
            "errorLog": err_log,
            "refusalMessage": "Context compaction skipped — no user message found to anchor preservation. Messages preserved as-is.",
        }));
    }

    let old_indices: Vec<usize> = (0..boundary).filter(|i| !protected.contains(i)).collect();
    let old_messages: Vec<Value> = old_indices.iter().map(|&i| messages[i].clone()).collect();
    let anchor_in_old = anchor_idx.and_then(|ai| old_indices.iter().position(|&i| i == ai));
    let retained_entries = collect_history_entries(&old_messages, anchor_in_old, 4096, 8);

    let mut folded_set: HashSet<usize> = HashSet::new();
    for &i in &old_indices {
        let role = messages[i]
            .as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(role, "system" | "developer") {
            continue;
        }
        if anchor_idx != Some(i) || !history_entries(&messages[i]).is_empty() {
            folded_set.insert(i);
        }
    }
    for &i in &cold_after_skill {
        folded_set.insert(i);
    }
    for &i in &folded_handoff_indices {
        folded_set.insert(i);
    }
    let selected_source_indices: Vec<usize> = (0..messages.len())
        .filter(|i| folded_set.contains(i))
        .collect();

    let summary_output_budget = dispatch_target
        .map(|dt| summary_dispatch_max_tokens.min(summary_max_tokens.max(dt.div_euclid(4))));

    let mut continuation_reserve = Value::Null;
    let mut continuity_handoff = Value::Null;
    if let Some(ct) = continuity_text {
        let mut reserve_body = String::from("## Context Compacted — Selective Summary\n\n");
        reserve_body.push_str(recent_files_block);
        if !turn_diff_block.is_empty() {
            reserve_body.push_str("\n\n");
            reserve_body.push_str(turn_diff_block);
        }
        reserve_body.push_str("\n\n");
        reserve_body.push_str(ct);
        continuation_reserve = make_compaction_handoff(&reserve_body, handoff_phase, None, "", "")?;
        continuity_handoff = make_compaction_handoff(ct, handoff_phase, None, "", "")?;
    }

    Ok(json!({
        "refused": false,
        "oldIndices": old_indices,
        "recentIndices": final_recent_indices,
        "coldIndices": cold_after_skill,
        "foldedHandoffIndices": folded_handoff_indices,
        "retainedEntries": retained_entries,
        "selectedSourceIndices": selected_source_indices,
        "summaryOutputBudget": summary_output_budget,
        "continuationReserve": continuation_reserve,
        "continuityHandoff": continuity_handoff,
    }))
}

/// Fold oldest continuity observations to fit `allowance` tokens and format exact warning log.
pub fn source_plan_fold_continuity(state: &Value, allowance: usize, log_prefix: &str) -> Value {
    let folded = observations_to_fold_by_tokens(state, allowance);
    let total_obs = state
        .get("observations")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let warn_log = if !folded.is_empty() {
        Some(format!(
            "{log_prefix} [Compact] Continuity packet of {total_obs} observations cannot fit beside the \
             smallest execution tail; folding the oldest {} into the narrative so the \
             newest fit the {allowance}-token preservation allowance",
            folded.len()
        ))
    } else {
        None
    };
    json!({
        "folded": folded,
        "count": folded.len(),
        "warnLog": warn_log,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. Pipeline (`_pipeline.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Post-stage pipeline bookkeeping: cost experiment delta, cache notification,
/// diagnostic token selection, advanced step extraction, and override log.
#[allow(clippy::too_many_arguments)]
pub fn pipeline_post_stage_plan(
    task: Option<&Value>,
    saved: i64,
    compacted: bool,
    adv_saved: i64,
    conv_id: &str,
    post_l2_tokens: Option<i64>,
    l2_measurement: Option<&Value>,
    l1_cfg: Option<&Value>,
) -> Value {
    let task_obj = task.and_then(Value::as_object);
    let comp_cfg = task_obj
        .and_then(|t| t.get("config"))
        .and_then(Value::as_object)
        .and_then(|c| c.get("compaction"))
        .and_then(Value::as_object);

    // Override log from l1_cfg if provided
    let override_log = l1_cfg.and_then(Value::as_object).and_then(|cfg| {
        let disable_l1 = cfg.get("disableL1").is_some_and(py_is_truthy);
        let disable_force = cfg.get("disableForce").is_some_and(py_is_truthy);
        let l1_kwargs = cfg.get("l1Kwargs").and_then(Value::as_object);
        let mut keys: Vec<String> = l1_kwargs
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        if !keys.is_empty() || disable_l1 || disable_force {
            Some(format!(
                "[Pipeline] conv={}  compaction override: {} disableL1={} disableForce={}",
                if conv_id.is_empty() { "?" } else { conv_id },
                py_repr_str_list(&keys),
                py_bool_str(disable_l1),
                py_bool_str(disable_force),
            ))
        } else {
            None
        }
    });

    // Advanced steps check
    let adv_steps_arr = comp_cfg
        .and_then(|c| c.get("advanced_steps"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    let has_advanced_steps = adv_steps_arr.is_some();
    let ignore_prefix = comp_cfg
        .and_then(|c| c.get("ignore_cache_prefix"))
        .is_some_and(py_is_truthy);

    // Cost experiment counter
    let assignment_assigned = task_obj
        .and_then(|t| t.get("_costExperiment"))
        .and_then(Value::as_object)
        .and_then(|a| a.get("status"))
        .and_then(Value::as_str)
        == Some("assigned");
    let mutations = i64::from(saved > 0) + i64::from(compacted) + i64::from(adv_saved > 0);
    let cost_experiment_delta = if assignment_assigned { mutations } else { 0 };
    let existing_exp = task_obj
        .and_then(|t| t.get("_costExperimentCompactions"))
        .map(|v| coerce_count(Some(v)))
        .unwrap_or(0);
    let new_cost_experiment_compactions = existing_exp + cost_experiment_delta;

    // Cache ROI notification
    let should_notify_compaction =
        (compacted || adv_saved > 0 || (saved > 0 && ignore_prefix)) && !conv_id.is_empty();

    // Context budget diagnostic tokens
    let diagnostic_tokens: Option<i64> = if adv_saved > 0 {
        None
    } else if compacted {
        post_l2_tokens
    } else {
        l2_measurement
            .and_then(Value::as_object)
            .and_then(|m| m.get("message_tokens"))
            .filter(|v| !v.is_null())
            .map(|v| coerce_count(Some(v)))
    };

    json!({
        "overrideLog": override_log,
        "hasAdvancedSteps": has_advanced_steps,
        "advancedSteps": adv_steps_arr.cloned().unwrap_or_default(),
        "constantOverrides": comp_cfg.and_then(|c| c.get("constant_overrides")).cloned().unwrap_or(Value::Null),
        "ignoreCachePrefix": ignore_prefix,
        "costExperimentDelta": cost_experiment_delta,
        "newCostExperimentCompactions": new_cost_experiment_compactions,
        "shouldNotifyCompaction": should_notify_compaction,
        "diagnosticTokens": diagnostic_tokens,
    })
}

/// Pure calculation for `settle_compaction_request_size`.
pub fn pipeline_request_size_event(
    pending: &Value,
    conv_id: &str,
    tokens_after: i64,
    method: &str,
    msgs_after: usize,
    ts: i64,
) -> Value {
    let pobj = pending.as_object();
    let tokens_before = pobj
        .and_then(|p| p.get("tokensBefore"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let archive_id = val_to_py_str_or_empty(pobj.and_then(|p| p.get("archiveId")));
    let reduction = (1.0 - (tokens_after as f64) / (tokens_before.max(1) as f64)) * 100.0;
    let reduction_rounded_0 = py_round(reduction, 0) as i64;
    let reduction_pct = py_round(reduction, 1);
    let conv_label = if conv_id.is_empty() { "?" } else { conv_id };
    let log_message = format!(
        "[PostCompact] conv={conv_label} archive={} request tokens: {tokens_before} → {tokens_after} ({reduction_rounded_0}% reduction, via {method})",
        char_prefix(&archive_id, 12),
    );
    json!({
        "tokensBefore": tokens_before,
        "tokensAfter": tokens_after,
        "reductionPct": reduction_pct,
        "logMessage": log_message,
        "eventKwargs": {
            "archiveId": archive_id,
            "convId": conv_id,
            "tokensBefore": tokens_before,
            "tokensAfter": tokens_after,
            "tokenCountKind": "estimated",
            "reductionPct": reduction_pct,
            "msgsAfter": msgs_after,
            "ts": ts,
        },
    })
}

/// Extract normalized `compose_task_context` kwargs for `recompose_context_after_compaction`.
pub fn pipeline_recompose_args(task: Option<&Value>) -> Value {
    let Some(tobj) = task.and_then(Value::as_object) else {
        return json!({"skip": true});
    };
    if tobj.get("aborted").is_some_and(py_is_truthy) {
        return json!({"skip": true});
    }
    let cfg = tobj.get("config").and_then(Value::as_object);
    let project_path = cfg
        .and_then(|c| c.get("projectPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let memory_enabled = cfg
        .and_then(|c| c.get("memoryEnabled"))
        .cloned()
        .unwrap_or(Value::Bool(true));
    let search_mode = cfg
        .and_then(|c| c.get("searchMode"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let search_enabled = matches!(search_mode, "single" | "multi");
    let has_real_tools = tobj
        .get("_contextHasRealTools")
        .map(py_is_truthy)
        .unwrap_or(true);
    let conv_id = tobj.get("convId").and_then(Value::as_str).unwrap_or("");
    let model = cfg
        .and_then(|c| c.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let system_prompt_mode = cfg
        .and_then(|c| c.get("systemPromptMode"))
        .and_then(Value::as_str)
        .unwrap_or("append");
    let mut tool_names: Vec<String> = tobj
        .get("_contextToolNames")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    tool_names.sort();
    tool_names.dedup();
    json!({
        "skip": false,
        "projectPath": project_path,
        "projectEnabled": !project_path.is_empty(),
        "memoryEnabled": memory_enabled,
        "searchEnabled": search_enabled,
        "hasRealTools": has_real_tools,
        "convId": conv_id,
        "model": model,
        "systemPromptMode": system_prompt_mode,
        "toolNames": tool_names,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. Builtin step toolresults helpers (`_builtin_steps/_toolresults.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Prescan messages, prepare raw disk archive text, or finalize archive record + savings.
pub fn step_toolresults_disk_archive_record(payload: &Value) -> Value {
    let phase = payload.get("phase").and_then(Value::as_str).unwrap_or("");
    match phase {
        "prescan" => {
            let messages = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut has_skill_msg = false;
            let mut has_uncompacted_tool = false;
            for m in messages {
                let Some(mobj) = m.as_object() else {
                    continue;
                };
                if mobj.get("role").and_then(Value::as_str) != Some("tool") {
                    continue;
                }
                match mobj.get("content") {
                    Some(Value::String(c)) => {
                        if c.starts_with("Skill loaded:") {
                            has_skill_msg = true;
                        }
                        let already = (c.starts_with('[')
                            && char_prefix(c, 80).contains("compacted"))
                            || c.starts_with("[Persisted to:");
                        if !already {
                            has_uncompacted_tool = true;
                        }
                    }
                    Some(Value::Array(_)) => {
                        has_uncompacted_tool = true;
                    }
                    _ => {}
                }
            }
            json!({
                "hasSkillMsg": has_skill_msg,
                "hasUncompactedTool": has_uncompacted_tool,
            })
        }
        "prepare_raw" => {
            let content = payload.get("content").unwrap_or(&Value::Null);
            let raw = match content {
                Value::String(s) => s.clone(),
                other => canonical_json_spaced(other),
            };
            let tool_call_id = val_to_py_str_or_empty(
                payload
                    .get("msg")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("tool_call_id")),
            );
            json!({
                "raw": raw,
                "rawChars": char_len(&raw),
                "toolCallId": tool_call_id,
            })
        }
        "finalize_archive" => {
            let tool_name = payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tool_call_id = payload
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw_chars = payload
                .get("raw_chars")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let recovery_suffix = payload
                .get("recovery_suffix")
                .and_then(Value::as_str)
                .unwrap_or("");
            let base_text_len = payload
                .get("base_text_len")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let extra_image_tokens = payload
                .get("extra_image_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let placeholder = payload.get("placeholder").and_then(Value::as_str);
            let Some(ph) = placeholder.filter(|p| p.contains("[Persisted to:")) else {
                return json!({
                    "valid": false,
                    "warnMessage": format!(
                        "[L1] evidence archive for {tool_name} returned no durable \
                         reference; using the normal compact placeholder"
                    ),
                });
            };
            let reference = ph.lines().next().unwrap_or("");
            let new_content = format!("{ph}{recovery_suffix}");
            let new_len = char_len(&new_content) as i64;
            let recomputed_saved = (base_text_len - new_len).max(0) / 4 + extra_image_tokens;
            json!({
                "valid": true,
                "newContent": new_content,
                "afterChars": new_len,
                "recomputedTokensSaved": recomputed_saved,
                "archiveRecord": {
                    "toolName": tool_name,
                    "toolCallId": tool_call_id,
                    "contentChars": raw_chars,
                    "reference": reference,
                },
            })
        }
        _ => json!({"valid": false}),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. Receipt usage details (`_receipt.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Pure math for `summary_usage_details` once Python normalizes provider usage aliases.
pub fn receipt_summary_usage_details(
    normalized: Option<&Value>,
    input_tokens: Option<&Value>,
) -> Value {
    let nobj = normalized.and_then(Value::as_object);
    let inp = coerce_count(input_tokens);
    let out = coerce_count(nobj.and_then(|o| o.get("output")));
    let cache_read = coerce_count(nobj.and_then(|o| o.get("cache_read")));
    let cache_write = coerce_count(nobj.and_then(|o| o.get("cache_write")));
    json!({
        "inputTokens": inp,
        "outputTokens": out,
        "totalTokens": inp + out,
        "cacheReadTokens": cache_read,
        "cacheWriteTokens": cache_write,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 6. Archive payloads (`_archive.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Build cancellation archive receipt + `COMPACTION_DONE` event kwargs.
#[allow(clippy::too_many_arguments)]
pub fn archive_build_cancel_payload(
    archive_id: &str,
    messages: &[Value],
    conv_id: &str,
    trigger: &str,
    round_num: i64,
    tokens_before: i64,
    msgs_before: usize,
    summary_usage: Option<&Value>,
    summary_duration_ms: Option<&Value>,
    usage_details: Option<&Value>,
    cost_details: Option<&Value>,
) -> Value {
    let tokens_after = estimate_total_tokens(messages) as i64;
    let msgs_after = messages.len();
    let reduction_pct = py_round(
        (1.0 - (tokens_after as f64) / (tokens_before.max(1) as f64)) * 100.0,
        1,
    );
    let dispatch_calls = summary_dispatch_calls(summary_usage);
    let effective_usage = usage_details
        .cloned()
        .unwrap_or_else(|| receipt_summary_usage_details(None, None));
    let effective_cost = cost_details
        .cloned()
        .unwrap_or_else(|| aggregate_summary_cost_calls(&[]));
    let receipt_input = json!({
        "trigger": trigger,
        "status": "cancelled",
        "strategy": "cancelled",
        "implementation": "owner_cancellation",
        "continuation_format": "none",
        "summary_usage": summary_usage.cloned().unwrap_or(Value::Null),
        "usage_details": effective_usage,
        "cost_details": effective_cost,
        "summary_duration_ms": summary_duration_ms.cloned().unwrap_or_else(|| json!(0)),
        "outcome_reason": "owner_cancelled_before_adoption",
    });
    let receipt = build_compaction_receipt(&receipt_input);
    json!({
        "tokensAfter": tokens_after,
        "msgsAfter": msgs_after,
        "reductionPct": reduction_pct,
        "receipt": receipt,
        "eventKwargs": {
            "archiveId": archive_id,
            "convId": conv_id,
            "trigger": trigger,
            "tokensBefore": tokens_before,
            "tokensAfter": tokens_after,
            "tokenCountKind": "estimated",
            "msgsBefore": msgs_before,
            "msgsAfter": msgs_after,
            "reductionPct": reduction_pct,
            "roundNum": round_num,
            "receipt": receipt,
            "summaryDispatchCalls": dispatch_calls,
        },
    })
}

/// Build failed-archive receipt + `COMPACTION_DONE` event kwargs.
pub fn archive_build_fail_payload(
    archive_id: Option<&Value>,
    conv_id: &str,
    meta: Option<&Value>,
) -> Value {
    let mobj = meta.and_then(Value::as_object);
    let trigger = mobj
        .and_then(|m| m.get("trigger"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("window");
    let round_num = mobj
        .and_then(|m| m.get("round_num"))
        .map(|v| coerce_count(Some(v)))
        .unwrap_or(0);
    let tokens_before = mobj
        .and_then(|m| m.get("tokens_before"))
        .map(|v| coerce_count(Some(v)))
        .unwrap_or(0);
    let msgs_before = mobj
        .and_then(|m| m.get("msgs_before"))
        .map(|v| coerce_count(Some(v)))
        .unwrap_or(0);
    let receipt = build_compaction_receipt(&json!({
        "trigger": trigger,
        "status": "failed",
        "strategy": "unchanged",
        "implementation": "archive_commit_failed",
        "usage_details": receipt_summary_usage_details(None, None),
        "cost_details": aggregate_summary_cost_calls(&[]),
        "outcome_reason": "compaction_archive_unavailable",
    }));
    let arch_str = val_to_py_str_or_empty(archive_id);
    json!({
        "receipt": receipt,
        "eventKwargs": {
            "archiveId": arch_str,
            "convId": conv_id,
            "trigger": trigger,
            "roundNum": round_num,
            "tokensBefore": tokens_before,
            "tokensAfter": tokens_before,
            "tokenCountKind": "estimated",
            "msgsBefore": msgs_before,
            "msgsAfter": msgs_before,
            "reductionPct": 0.0,
            "receipt": receipt,
        },
    })
}

/// Prepare pure metadata, logs, and event kwargs for `_archive_transcript`.
#[allow(clippy::too_many_arguments)]
pub fn archive_prepare_transcript_meta(
    task: Option<&Value>,
    conv_id: &str,
    messages_len: usize,
    trigger: &str,
    round_num: i64,
    tokens_before: i64,
    tokens_after: i64,
    msgs_before: i64,
    msgs_after: i64,
    reason: &str,
    receipt: Option<&Value>,
    archive_id: Option<&Value>,
    boundary: Option<&Value>,
    ts: i64,
) -> Value {
    let tobj = task.and_then(Value::as_object);
    let task_id = val_to_py_str_or_empty(tobj.and_then(|t| t.get("id")));
    let model = tobj
        .and_then(|t| {
            let m = t
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            m.or_else(|| {
                t.get("config")
                    .and_then(Value::as_object)
                    .and_then(|c| c.get("model"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
        })
        .unwrap_or("");
    let archive_scope = tobj
        .and_then(|t| t.get("_archiveScope"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let archive_conv_id = if !archive_scope.is_empty() {
        tobj.and_then(|t| t.get("convId"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::String(conv_id.to_owned())
    };
    let effective_msgs_before = if msgs_before != 0 {
        msgs_before
    } else {
        messages_len as i64
    };
    let conv_label = if conv_id.is_empty() { "?" } else { conv_id };

    let boundary_warn_log = boundary.and_then(Value::as_object).map(|b| {
        format!(
            "[Compact] Transcript exceeds the archive messages budget conv={conv_label} \
             messages={} bytes={} budget={}: archiving newest {} messages",
            b.get("totalMessages").and_then(Value::as_i64).unwrap_or(0),
            b.get("snapshotBytes").and_then(Value::as_i64).unwrap_or(0),
            b.get("messagesBudgetBytes")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            b.get("archivedMessages")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        )
    });

    let archived_log = archive_id.filter(|v| !v.is_null()).map(|aid| {
        let aid_str = val_to_py_str_or_empty(Some(aid));
        format!(
            "[Compact] Transcript archived conv={conv_label}  id={aid_str}  \
             trigger={trigger}  messages={messages_len}  tokens={tokens_before}→{tokens_after}"
        )
    });

    let compaction_event_kwargs = archive_id.filter(|v| !v.is_null()).map(|aid| {
        let mut ev = Map::new();
        ev.insert("archiveId".into(), aid.clone());
        ev.insert("convId".into(), Value::String(conv_id.to_owned()));
        ev.insert("trigger".into(), Value::String(trigger.to_owned()));
        ev.insert("roundNum".into(), Value::from(round_num));
        ev.insert("tokensBefore".into(), Value::from(tokens_before));
        ev.insert("tokensAfter".into(), Value::from(tokens_after));
        ev.insert("tokenCountKind".into(), Value::String("estimated".into()));
        ev.insert("msgsBefore".into(), Value::from(msgs_before));
        ev.insert("msgsAfter".into(), Value::from(msgs_after));
        ev.insert("model".into(), Value::String(model.to_owned()));
        ev.insert("taskModel".into(), Value::String(model.to_owned()));
        if let Some(rec) = receipt.filter(|v| !v.is_null()) {
            ev.insert("receipt".into(), rec.clone());
        }
        ev.insert(
            "reason".into(),
            Value::String(char_prefix(reason, 300).to_owned()),
        );
        ev.insert(
            "snapshotKind".into(),
            Value::String("pre_compaction_transcript".into()),
        );
        ev.insert("ts".into(), Value::from(ts));
        Value::Object(ev)
    });

    let pending_receipt = build_compaction_receipt(&json!({
        "trigger": trigger,
        "status": "pending",
        "strategy": "pending",
        "implementation": "pending",
        "usage_details": receipt_summary_usage_details(None, None),
        "cost_details": aggregate_summary_cost_calls(&[]),
    }));

    json!({
        "taskId": task_id,
        "model": model,
        "archiveScope": archive_scope,
        "archiveConvId": archive_conv_id,
        "effectiveMsgsBefore": effective_msgs_before,
        "pendingReceipt": pending_receipt,
        "boundaryWarnLog": boundary_warn_log,
        "archivedLog": archived_log,
        "compactionEventKwargs": compaction_event_kwargs,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 7. Anchor unified cold-rounds split (`_layer2/_anchor.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Split a `rounds` array into `(cold, hot)` using count and optional token budget.
pub fn anchor_split_cold_rounds(
    rounds: &[Value],
    hot_rounds: usize,
    hot_budget_tokens: Option<i64>,
    base_tokens: i64,
    round_costs: Option<&[i64]>,
) -> Value {
    let (cold_count, hot_count) = split_cold_rounds_counts(
        rounds.len(),
        hot_rounds,
        hot_budget_tokens,
        base_tokens,
        round_costs,
    );
    json!({
        "coldCount": cold_count,
        "hotCount": hot_count,
        "cold": rounds[..cold_count],
        "hot": rounds[cold_count..],
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 8. Reactive compaction orchestration (`_reactive/__init__.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Plan post-Phase-3 reactive recovery decisions (tight budget, head truncate, byte trim).
#[allow(clippy::too_many_arguments)]
pub fn reactive_post_phase3_plan(
    usable_context: i64,
    preserve_source: bool,
    over_wire: bool,
    compacted: bool,
    wire_after_phases: i64,
    wire_soft_limit: i64,
    reported_tokens: Option<i64>,
    pfx: &str,
) -> Value {
    let tight_budget = (((usable_context as f64) * 0.10) as i64).max(1);
    let need_byte_trim = !preserve_source && over_wire && wire_after_phases > wire_soft_limit;
    let should_head_truncate_tokens = !preserve_source && !compacted && !need_byte_trim;
    let rep_str = match reported_tokens.filter(|&r| r != 0) {
        Some(r) => format_commas(r),
        None => "?".to_owned(),
    };
    let token_trunc_warn = format!(
        "{pfx} [ReactiveCompact] Force compact did not trigger — attempting head truncation (reported={rep_str})"
    );
    let byte_trim_warn = format!(
        "{pfx} [ReactiveCompact] Wire bytes still over limit ({:.1}MB > {:.1}MB) — byte-aware head truncate",
        (wire_after_phases as f64) / 1_048_576.0,
        (wire_soft_limit as f64) / 1_048_576.0,
    );
    json!({
        "tightBudget": tight_budget,
        "needByteTrim": need_byte_trim,
        "shouldHeadTruncateTokens": should_head_truncate_tokens,
        "tokenTruncWarnLog": token_trunc_warn,
        "byteTrimWarnLog": byte_trim_warn,
    })
}

/// Build final reactive compaction settlement receipt, optional accepted-receipt merge,
/// `COMPACTION_DONE` event kwargs, and completion log message.
#[allow(clippy::too_many_arguments)]
pub fn reactive_build_settlement_payload(
    archive_id: Option<&Value>,
    phase3_updated_archive: bool,
    preserve_source: bool,
    compacted_in: bool,
    conv_id: &str,
    archive_scope: &str,
    task_conv_id: &str,
    round_num: i64,
    tokens_before: i64,
    tokens_after: i64,
    msgs_before: usize,
    msgs_after: usize,
    wire_before: i64,
    wire_after: i64,
    stripped_images: i64,
    truncated_chars: i64,
    dropped_messages: i64,
    pre_reason: &str,
    summary_meta: Option<&Value>,
    usage_details: Option<&Value>,
    cost_details: Option<&Value>,
    accepted_receipt: Option<&Value>,
    pfx: &str,
) -> Value {
    let final_compacted = if !preserve_source {
        compacted_in || wire_after < wire_before
    } else {
        compacted_in
    };
    let has_archive = archive_id.is_some_and(|v| !v.is_null());
    let should_backfill = has_archive && (!phase3_updated_archive || dropped_messages > 0);
    let archive_conv_id = if !archive_scope.is_empty() {
        task_conv_id
    } else {
        conv_id
    };

    let sm = summary_meta.and_then(Value::as_object);
    let summary_usage = sm.and_then(|m| m.get("summary_usage"));
    let summary_duration_ms = sm.and_then(|m| m.get("summary_duration_ms"));
    let summary_rejected = sm
        .and_then(|m| m.get("summaryRejected"))
        .is_some_and(py_is_truthy);
    let summary_rejection_reason = sm
        .and_then(|m| m.get("summaryRejectionReason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let outcome_reason = if preserve_source {
        sm.and_then(|m| {
            m.get("summaryFailureReason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    m.get("reason")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
        })
        .unwrap_or("summary_not_adopted")
    } else {
        pre_reason
    };

    let effective_usage = usage_details
        .cloned()
        .unwrap_or_else(|| receipt_summary_usage_details(None, None));
    let effective_cost = cost_details
        .cloned()
        .unwrap_or_else(|| aggregate_summary_cost_calls(&[]));

    let mut receipt = build_compaction_receipt(&json!({
        "trigger": "reactive",
        "status": if final_compacted { "completed" } else { "failed" },
        "strategy": if preserve_source { "preserve_source" } else { "deterministic_recovery" },
        "implementation": if preserve_source { "atomic_summary_recovery" } else { "bounded_recovery_pipeline" },
        "mode": "provider_rejection",
        "continuation_format": "none",
        "summary_generated": false,
        "summary_usage": summary_usage.cloned().unwrap_or(Value::Null),
        "usage_details": effective_usage,
        "cost_details": effective_cost,
        "summary_duration_ms": summary_duration_ms.cloned().unwrap_or_else(|| json!(0)),
        "summary_rejected": summary_rejected,
        "summary_rejection_reason": summary_rejection_reason,
        "stripped_images": stripped_images,
        "truncated_chars": truncated_chars,
        "dropped_messages": dropped_messages,
        "wire_bytes_before": wire_before,
        "wire_bytes_after": wire_after,
        "outcome_reason": outcome_reason,
    }));

    if let Some(acc_obj) = accepted_receipt.and_then(Value::as_object) {
        let recovery = receipt
            .as_object()
            .and_then(|r| r.get("recovery"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let mut merged = acc_obj.clone();
        merged.insert("recovery".into(), recovery);
        receipt = Value::Object(merged);
    }

    let reduction_pct = py_round(
        (1.0 - (tokens_after as f64) / (tokens_before.max(1) as f64)) * 100.0,
        1,
    );
    let dispatch_calls = summary_dispatch_calls(summary_usage);
    let arch_str = val_to_py_str_or_empty(archive_id);

    let complete_log = format!(
        "{pfx} [ReactiveCompact] Complete — {msgs_after} messages, ~{tokens_after} tokens, {:.1}MB wire (was {:.1}MB)",
        (wire_after as f64) / 1_048_576.0,
        (wire_before as f64) / 1_048_576.0,
    );

    json!({
        "finalCompacted": final_compacted,
        "shouldBackfill": should_backfill,
        "archiveConvId": archive_conv_id,
        "receipt": receipt,
        "eventKwargs": {
            "archiveId": arch_str,
            "convId": conv_id,
            "trigger": "reactive",
            "tokensBefore": tokens_before,
            "tokensAfter": tokens_after,
            "tokenCountKind": "estimated",
            "msgsBefore": msgs_before,
            "msgsAfter": msgs_after,
            "reductionPct": reduction_pct,
            "roundNum": round_num,
            "receipt": receipt,
            "summaryDispatchCalls": dispatch_calls,
        },
        "completeLogMessage": complete_log,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 9. Faithful compaction methods (`_faithful_methods/_hermes.py`, `_opencode.py`)
// ─────────────────────────────────────────────────────────────────────────────

const HERMES_SECTIONS: &str =
    "## Active Task\n## In Progress\n## Pending User Asks\n## Remaining Work";

const OC_SUMMARY_PROMPT: &str =
    "You are compacting an AI coding agent session. Produce a structured \
summary of the work below so the agent can continue seamlessly. \
PRESERVE verbatim: file paths, exact identifiers/symbols, error \
messages. Use EXACTLY these sections:\n\
## Goal\n## Constraints\n## Progress\n### Done\n### In Progress\n\
### Blocked\n## Key Decisions\n## Next Steps\n## Critical Context\n\
## Relevant Files\nOutput only the summary.";

/// Plan `summarize_hermes` threshold, middle turn selection, prompt instruction, and blob.
#[allow(clippy::too_many_arguments)]
pub fn faithful_hermes_plan(
    messages: &[Value],
    ctx_len: i64,
    total: i64,
    prev_summary: &str,
    conv_id: &str,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    let threshold = ((ctx_len as f64) * 0.50) as i64;
    let lid = log_id(conv_id);
    if total < threshold {
        return json!({
            "trigger": false,
            "threshold": threshold,
            "usable": false,
            "skipLog": format!("[Hermes] conv={lid} under threshold ({total}<{threshold}) — skip"),
        });
    }
    let tail_budget = (((threshold as f64) * 0.20) as i64).max(0) as usize;
    let sel = select_middle_turns(
        messages,
        tail_budget,
        3,
        20,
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
    let (instruction, blob, mode_label) = if !prev_summary.is_empty() {
        (
            format!(
                "You maintain a RUNNING summary of an AI coding agent session. \
                 Below is the CURRENT running summary then NEW transcript. UPDATE \
                 the running summary: migrate completed items out of \"In Progress\", \
                 fold finished work into \"Active Task\", add new pending items. \
                 PRESERVE file paths, identifiers, error messages verbatim. Keep \
                 EXACTLY these sections:\n{HERMES_SECTIONS}\nOutput ONLY the updated summary."
            ),
            format!(
                "=== CURRENT RUNNING SUMMARY ===\n{prev_summary}\n\n=== NEW TRANSCRIPT ===\n{text}"
            ),
            "updated",
        )
    } else {
        (
            format!(
                "Summarize this AI coding agent session into a running summary. \
                 PRESERVE file paths, identifiers, error messages verbatim. Use \
                 EXACTLY these sections:\n{HERMES_SECTIONS}\nOutput ONLY the summary."
            ),
            text.to_owned(),
            "initial",
        )
    };
    json!({
        "trigger": true,
        "threshold": threshold,
        "tailBudget": tail_budget,
        "turns": turns,
        "renderedText": text,
        "usable": usable,
        "instruction": instruction,
        "blob": blob,
        "header": "[Running summary of session so far]",
        "modeLabel": mode_label,
    })
}

/// Plan `summarize_opencode` usable budget, middle turn selection, prompt, and blob.
#[allow(clippy::too_many_arguments)]
pub fn faithful_opencode_plan(
    messages: &[Value],
    ctx_len: i64,
    max_output_tokens: i64,
    total: i64,
    prev_summary: &str,
    conv_id: &str,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    let reserved = 20_000_i64.min(max_output_tokens);
    let usable_budget = (ctx_len - reserved).max(0);
    let lid = log_id(conv_id);
    if total < usable_budget {
        return json!({
            "trigger": false,
            "usableBudget": usable_budget,
            "usable": false,
            "skipLog": format!("[OCsum] conv={lid} under usable ({total}<{usable_budget}) — skip"),
        });
    }
    let tail_budget = ((((usable_budget as f64) * 0.25) as i64).clamp(2000, 8000)) as usize;
    let sel = select_middle_turns(
        messages,
        tail_budget,
        1,
        2,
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
    let blob = if !prev_summary.is_empty() {
        format!("=== PREVIOUS SUMMARY ===\n{prev_summary}\n\n=== NEW WORK ===\n{text}")
    } else {
        text.to_owned()
    };
    json!({
        "trigger": true,
        "usableBudget": usable_budget,
        "tailBudget": tail_budget,
        "turns": turns,
        "renderedText": text,
        "usable": usable,
        "instruction": OC_SUMMARY_PROMPT,
        "blob": blob,
        "header": "[Context compacted — earlier work summarized]",
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 10. Unified persist dispatch (`_persist/__init__.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Plan disk persistence for an oversized tool result (splitters or single-file fallback).
pub fn persist_plan_dispatch(
    content: &str,
    tool_name: &str,
    tool_use_id: &str,
    conv_id: &str,
    persist_dir_base: &str,
    preview_chars: usize,
    max_chars_for_tool: usize,
) -> Value {
    let dir_name = if conv_id.is_empty() {
        "default"
    } else {
        char_prefix(conv_id, 12)
    };
    let persist_dir = Path::new(persist_dir_base)
        .join(dir_name)
        .to_string_lossy()
        .into_owned();
    let safe_id = short_id(tool_use_id);

    let split_candidate: Option<(&str, Value)> = match tool_name {
        "web_search" => {
            plan_web_search_split(content, &persist_dir, &safe_id, true).map(|p| ("web_search", p))
        }
        "search_files" | "grep_search" => {
            plan_search_files_split(content, &persist_dir, &safe_id).map(|p| ("search_files", p))
        }
        "fetch_url" => {
            plan_fetch_url_split(content, &persist_dir, &safe_id).map(|p| ("fetch_url", p))
        }
        "find_files" => {
            plan_find_files_split(content, &persist_dir, &safe_id).map(|p| ("find_files", p))
        }
        _ => None,
    };

    let filename = format!("{tool_name}_{safe_id}.txt");
    let filepath = Path::new(&persist_dir)
        .join(&filename)
        .to_string_lossy()
        .into_owned();
    let single_result = format_single_persist_result(content, &filepath, preview_chars);
    let single_label = first_meaningful_line(content);
    let fallback_truncated = truncate_head_tail(content, max_chars_for_tool);
    let single_info_log = format!(
        "[Persist] {tool_name} result persisted to disk: {filepath} ({})",
        human_size(char_len(content) as i64)
    );

    if let Some((tool_label, split_plan)) = split_candidate {
        json!({
            "mode": "split",
            "persistDir": persist_dir,
            "safeId": safe_id,
            "toolLabel": tool_label,
            "splitPlan": split_plan,
            "single": {
                "filepath": filepath,
                "label": single_label,
                "formattedResult": single_result,
                "fallbackTruncated": fallback_truncated,
                "infoLog": single_info_log,
            },
        })
    } else {
        json!({
            "mode": "single",
            "persistDir": persist_dir,
            "safeId": safe_id,
            "filepath": filepath,
            "label": single_label,
            "formattedResult": single_result,
            "fallbackTruncated": fallback_truncated,
            "infoLog": single_info_log,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 11. Layer 1 orchestration (`_layer1.py`)
// ─────────────────────────────────────────────────────────────────────────────

/// Build `EventType.TOOL_COMPACTED` kwargs and exact debug/warning log metadata for `_stamp_l1`.
pub fn layer1_build_stamp_event(
    msg: &Value,
    before_chars: i64,
    after_chars: i64,
    round_entry: Option<&Value>,
    tool_tokens_opt: Option<i64>,
) -> Value {
    let mobj = msg.as_object();
    let tc_id = val_to_py_str_or_empty(mobj.and_then(|m| m.get("tool_call_id")));
    let robj = round_entry.and_then(Value::as_object);
    let round_num = robj
        .and_then(|r| r.get("roundNum"))
        .cloned()
        .unwrap_or(Value::Null);
    let tool_name_event = robj
        .and_then(|r| r.get("toolName"))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let tool_name_log = robj
        .and_then(|r| r.get("toolName"))
        .map(|v| val_to_py_str_or_empty(Some(v)))
        .unwrap_or_else(|| "?".to_owned());
    let round_num_log = match &round_num {
        Value::Null => "None".to_owned(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let tool_tokens = tool_tokens_opt.unwrap_or_else(|| (after_chars.div_euclid(4)).max(1));
    let placeholder = mobj
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let pct = if before_chars != 0 {
        py_round(
            (1.0 - (after_chars as f64) / (before_chars as f64)) * 100.0,
            0,
        ) as i64
    } else {
        0
    };
    let tc_label = if tc_id.is_empty() {
        "?"
    } else {
        tc_id.as_str()
    };
    let debug_log = format!(
        "[L1] tool_compacted emitted: tc_id={tc_label} tool={tool_name_log} round={round_num_log} {before_chars}ch→{after_chars}ch (-{pct}%)"
    );
    let warn_prefix = format!(
        "[L1] tool_compacted SSE emit failed: tc_id={tc_label} tool={tool_name_log} round={round_num_log}"
    );
    json!({
        "toolTokens": tool_tokens,
        "eventKwargs": {
            "roundNum": round_num,
            "toolCallId": tc_id,
            "toolName": tool_name_event,
            "compactionLayer": "L1",
            "compactedFromChars": before_chars,
            "compactedToChars": after_chars,
            "toolTokens": tool_tokens,
            "compactedContent": placeholder,
        },
        "debugLog": debug_log,
        "warnPrefix": warn_prefix,
    })
}

/// Resolve L1 cache-prefix boundary, default steps, and optional sent-step verdict guard.
#[allow(clippy::too_many_arguments)]
pub fn layer1_resolve_prefix_plan(
    task_config: Option<&Value>,
    messages_len: usize,
    conv_id: &str,
    ignore_cache_prefix_in: bool,
    dry_run: bool,
    idle_activity: i64,
    route_cache_cold: bool,
    sent_count_in: usize,
    explicit_steps: Option<&Value>,
    enable_paired: bool,
    enable_assistant: bool,
    sent_step_verdict: Option<&Value>,
    step_start: Option<usize>,
    before_tokens: Option<i64>,
    after_tokens: Option<i64>,
) -> Value {
    let mut ignore_cache_prefix = ignore_cache_prefix_in;
    let mut cold_route = false;
    if !ignore_cache_prefix && !dry_run {
        if idle_activity != 0 {
            ignore_cache_prefix = true;
        } else if route_cache_cold {
            cold_route = true;
            ignore_cache_prefix = true;
        }
    }
    let restored_raw = task_config
        .and_then(Value::as_object)
        .and_then(|c| c.get("_modelReplayProtectedCount"))
        .and_then(strict_int);
    let restored_count = if !ignore_cache_prefix {
        restored_raw
            .map(|r| r.max(0).min(messages_len as i64) as usize)
            .unwrap_or(0)
    } else {
        0
    };
    let sent_count = if ignore_cache_prefix {
        0
    } else {
        sent_count_in.min(messages_len)
    };
    let step_names = layer1_default_steps(explicit_steps, enable_paired, enable_assistant);
    let mut cache_prefix_count = sent_count.max(restored_count);
    let mut rewrite_from: Option<usize> = None;
    let needs_sent_step_boundary = sent_count > restored_count && !dry_run;

    let mut sent_step_log: Option<String> = None;
    if let (Some(verdict), Some(ss)) = (sent_step_verdict, step_start) {
        let admitted = verdict
            .as_object()
            .and_then(|v| v.get("admitted"))
            .is_some_and(py_is_truthy);
        let priced = layer1_format_verdict(verdict);
        sent_step_log = Some(format!(
            "[L1] conv={} sent-step edit {}: msgs[{ss}:{sent_count}] ~{} -> ~{} tokens; {priced}",
            log_id(conv_id),
            if admitted { "admitted" } else { "refused" },
            before_tokens.unwrap_or(0),
            after_tokens.unwrap_or(0),
        ));
        if admitted && ss >= restored_count {
            cache_prefix_count = ss;
            rewrite_from = Some(ss);
        } else {
            cache_prefix_count = sent_count;
            rewrite_from = None;
        }
    }

    json!({
        "ignoreCachePrefix": ignore_cache_prefix,
        "coldRoute": cold_route,
        "sentCount": sent_count,
        "restoredCount": restored_count,
        "stepNames": step_names,
        "cachePrefixCount": cache_prefix_count,
        "rewriteFrom": rewrite_from,
        "needsSentStepBoundary": needs_sent_step_boundary,
        "sentStepLog": sent_step_log,
    })
}

/// Post-run L1 settlement: idle/cold-route policy flags, notifications, and evidence summary log.
#[allow(clippy::too_many_arguments)]
pub fn layer1_post_compact_plan(
    task_id: &str,
    conv_id: &str,
    aborted: bool,
    idle_activity: i64,
    cold_route: bool,
    tokens_saved: i64,
    emitted_count: i64,
    failed_count: i64,
    event_ms: f64,
    total_ms: f64,
) -> Value {
    let mut set_last_idle_ms: Option<i64> = None;
    let mut clear_cache_obs = false;
    let mut notify_kind: Option<&str> = None;
    let mut policy_log: Option<String> = None;

    if idle_activity != 0 && !aborted {
        set_last_idle_ms = Some(idle_activity);
        if tokens_saved > 0 {
            clear_cache_obs = true;
            notify_kind = Some("idle");
            policy_log = Some(format!(
                "[L1] conv={conv_id} cloud idle policy saved ~{tokens_saved} tokens"
            ));
        }
    } else if cold_route && tokens_saved > 0 && !aborted {
        notify_kind = Some("cold_route");
        policy_log = Some(format!(
            "[L1] conv={conv_id} cold-route cleanup saved ~{tokens_saved} tokens"
        ));
    }

    let evidence_log = if emitted_count != 0 || failed_count != 0 {
        let tid = if task_id.is_empty() { "?" } else { task_id };
        Some(format!(
            "[L1] evidence task={tid} emitted={emitted_count} failed={failed_count} event_ms={event_ms:.1} total_ms={total_ms:.1}"
        ))
    } else {
        None
    };

    json!({
        "setLastIdleMs": set_last_idle_ms,
        "clearCacheObs": clear_cache_obs,
        "notifyKind": notify_kind,
        "policyLog": policy_log,
        "evidenceLog": evidence_log,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 12. Steps grants, Advanced host, L2 prep, Context lifecycle, Coverage
// ─────────────────────────────────────────────────────────────────────────────

/// Evaluate grant verdicts and exact warning logs for a batch of compaction step names.
pub fn steps_plan_grants(
    step_names: &[String],
    registry: &Map<String, Value>,
    allow_kinds: &[String],
    allow_llm: bool,
) -> Vec<Value> {
    let mut registered: Vec<String> = registry.keys().cloned().collect();
    registered.sort();
    let reg_repr = py_repr_str_list(&registered);
    let mut sorted_kinds = allow_kinds.to_vec();
    sorted_kinds.sort();
    let kinds_repr = py_repr_str_list(&sorted_kinds);

    let mut out = Vec::with_capacity(step_names.len());
    for name in step_names {
        let spec = registry.get(name).and_then(Value::as_object);
        let step_exists = spec.is_some();
        let step_kind = spec
            .and_then(|s| s.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let step_needs_llm = spec
            .and_then(|s| s.get("needsLlm"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let verdict = steps_check_grant(
            step_exists,
            step_kind,
            step_needs_llm,
            allow_kinds,
            allow_llm,
        );
        let warn_log = match verdict {
            "unknown" => Some(format!(
                "[Steps] Unknown compaction step {} — skipping (registered: {reg_repr})",
                py_repr_str(name)
            )),
            "disallowed_kind" => Some(format!(
                "[Steps] step {} is kind={step_kind} but this host allows {kinds_repr} — skipping \
                 (use the advanced host for structural methods)",
                py_repr_str(name)
            )),
            "disallowed_llm" => Some(format!(
                "[Steps] step {} needs llm but this host is LLM-free — skipping",
                py_repr_str(name)
            )),
            _ => None,
        };
        out.push(json!({
            "name": name,
            "verdict": verdict,
            "warnLog": warn_log,
        }));
    }
    out
}

/// Prepare `dispatch_chat` request payload and completion log for `_advanced.py`.
pub fn advanced_prepare_summarize_call(payload: &Value) -> Value {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("summarize");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let conv_label = if conv_id.is_empty() { "?" } else { conv_id };

    if phase == "done_log" {
        let saved = payload.get("saved").and_then(Value::as_i64).unwrap_or(0);
        let removed_messages = payload
            .get("removed_messages")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let steps: Vec<String> = payload
            .get("advanced_steps")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let done_log = if saved > 0 || removed_messages != 0 {
            Some(format!(
                "[AdvCompact] conv={conv_label}  steps={}  ~{saved} tokens saved, \
                 {removed_messages} message(s) structurally removed",
                py_repr_str_list(&steps),
            ))
        } else {
            None
        };
        return json!({"doneLog": done_log});
    }

    let task_cfg = payload
        .get("task")
        .and_then(Value::as_object)
        .and_then(|t| t.get("config"))
        .and_then(Value::as_object);
    let summary_model = task_cfg
        .and_then(|c| c.get("compaction"))
        .and_then(Value::as_object)
        .and_then(|cc| cc.get("summaryModel"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let cfg_model = task_cfg
        .and_then(|c| c.get("model"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let agent_model = summary_model.or(cfg_model).unwrap_or("");

    let instruction = payload
        .get("instruction")
        .and_then(Value::as_str)
        .unwrap_or("");
    let sys_prompt = if instruction.is_empty() {
        "Summarize the following content concisely, preserving \
         file paths, identifiers, error messages, and concrete \
         conclusions. Drop filler. Output only the summary."
    } else {
        instruction
    };
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let tag = format!("[AdvSummary conv={conv_label}]");
    let capability = if agent_model.is_empty() {
        "cheap"
    } else {
        "text"
    };
    json!({
        "agentModel": agent_model,
        "preferModel": if agent_model.is_empty() { Value::Null } else { Value::String(agent_model.to_owned()) },
        "sysPrompt": sys_prompt,
        "tag": tag,
        "capability": capability,
        "messages": [
            {"role": "system", "content": sys_prompt},
            {"role": "user", "content": char_prefix(text, 200_000)},
        ],
    })
}

/// Filter builtin L1 preparation steps for `_layer2/_preparation.py`.
pub fn l2_preparation_steps(task: Option<&Value>) -> Value {
    let tobj = task.and_then(Value::as_object);
    let aborted = tobj
        .and_then(|t| t.get("aborted"))
        .is_some_and(py_is_truthy);
    let config = tobj
        .and_then(|t| t.get("config"))
        .and_then(Value::as_object)
        .and_then(|c| c.get("compaction"))
        .and_then(Value::as_object);
    let disable_l1 = config
        .and_then(|c| c.get("disableDefaultL1"))
        .is_some_and(py_is_truthy);
    if disable_l1 || aborted {
        return json!({"skip": true, "steps": [], "constantOverrides": Value::Null});
    }
    let default_steps = [
        "strip_thinking",
        "compact_tool_results",
        "strip_cold_images",
    ];
    let steps: Vec<&str> = match config
        .and_then(|c| c.get("steps"))
        .and_then(Value::as_array)
    {
        Some(configured) => default_steps
            .iter()
            .copied()
            .filter(|s| configured.iter().any(|v| v.as_str() == Some(*s)))
            .collect(),
        None => default_steps.to_vec(),
    };
    if steps.is_empty() {
        return json!({"skip": true, "steps": [], "constantOverrides": Value::Null});
    }
    json!({
        "skip": false,
        "steps": steps,
        "constantOverrides": config.and_then(|c| c.get("constant_overrides")).cloned().unwrap_or(Value::Null),
    })
}

/// Validate store admission rejection and scheduled compaction markers (`_context_lifecycle.py`).
pub fn lifecycle_validate_marker(kind: &str, value: &Value) -> Value {
    match kind {
        "rejection" => {
            if value.is_null() {
                return json!({"ok": true});
            }
            if let Some(s) = value.as_str() {
                if !s.trim().is_empty() {
                    return json!({"ok": true});
                }
            }
            json!({
                "ok": false,
                "errorType": "TypeError",
                "error": "ConversationStore.manual_compaction_rejection must return None or a non-empty rejection reason",
            })
        }
        "read_marker" => {
            if value.is_null() {
                return json!({"ok": true});
            }
            let valid = value.as_object().is_some_and(|m| {
                m.get("requestId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    && m.get("requestedAt").and_then(strict_int).is_some()
            });
            if valid {
                json!({"ok": true})
            } else {
                json!({
                    "ok": false,
                    "errorType": "TypeError",
                    "error": "ConversationStore returned a malformed scheduled compaction marker",
                })
            }
        }
        "schedule_marker" => {
            if value.is_null() {
                return json!({
                    "ok": false,
                    "errorType": "TypeError",
                    "error": "ConversationStore must report whether it created the marker",
                });
            }
            let marker_ok = value.as_object().is_some_and(|m| {
                m.get("requestId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    && m.get("requestedAt").and_then(strict_int).is_some()
            });
            if !marker_ok {
                return json!({
                    "ok": false,
                    "errorType": "TypeError",
                    "error": "ConversationStore returned a malformed scheduled compaction marker",
                });
            }
            let has_created_bool = value
                .as_object()
                .and_then(|m| m.get("created"))
                .is_some_and(Value::is_boolean);
            if !has_created_bool {
                return json!({
                    "ok": false,
                    "errorType": "TypeError",
                    "error": "ConversationStore must report whether it created the marker",
                });
            }
            json!({"ok": true})
        }
        _ => json!({"ok": false, "errorType": "ValueError", "error": "unknown marker kind"}),
    }
}

/// Compute `before` cursor for summary coverage (`_coverage.py`).
pub fn coverage_compute_cursor(
    coverage: &Value,
    anchor_is_user: bool,
    turn_row: Option<&Value>,
) -> Value {
    let mut updated = coverage.as_object().cloned().unwrap_or_default();
    let Some(row) = turn_row.and_then(Value::as_object) else {
        return json!({"hasBefore": false, "before": Value::Null, "coverage": Value::Object(updated)});
    };
    let lane_id = row
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let ordinal = row.get("ordinal").and_then(strict_int);
    if lane_id == "main" {
        if let Some(ord) = ordinal.filter(|&o| o >= 0) {
            let through_reply = updated.get("throughReply").is_some_and(py_is_truthy);
            let reply = i64::from(through_reply && anchor_is_user);
            let before = ord + reply + 2;
            updated.insert("before".into(), Value::from(before));
            return json!({
                "hasBefore": true,
                "before": before,
                "coverage": Value::Object(updated),
            });
        }
    }
    json!({
        "hasBefore": false,
        "before": Value::Null,
        "coverage": Value::Object(updated),
    })
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use serde_json::json;

    use crate::rpc::{dispatch_op, RpcState};

    fn make_wav_b64(seconds: usize, sample_rate: u32) -> String {
        let num_samples = seconds * sample_rate as usize;
        let data_size = (num_samples * 2) as u32;
        let mut buf = Vec::with_capacity(44 + data_size as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_size).to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&1u16.to_le_bytes()); // mono
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.resize(44 + data_size as usize, 0);
        base64::engine::general_purpose::STANDARD.encode(buf)
    }

    #[test]
    fn tier0_audio_lru_and_canonical_recovery_note() {
        let mut st = RpcState::new();

        // Empty payload -> 0, not cached
        let empty = dispatch_op(
            &mut st,
            "tokens_estimate_audio",
            &json!({"block": {"input_audio": {"data": "", "format": "wav"}}}),
        )
        .unwrap();
        assert_eq!(empty, 0);
        assert_eq!(
            dispatch_op(&mut st, "tokens_audio_cache_len", &json!({})).unwrap(),
            0
        );

        // WAV duration-based: 3s * 10 tok/s = 30
        let wav_b64 = make_wav_b64(3, 8000);
        let tok = dispatch_op(
            &mut st,
            "tokens_estimate_audio",
            &json!({"block": {"type": "input_audio", "input_audio": {"data": wav_b64, "format": "wav"}}}),
        )
        .unwrap();
        assert_eq!(tok, 30);
        assert_eq!(
            dispatch_op(&mut st, "tokens_audio_cache_len", &json!({})).unwrap(),
            1
        );

        // data:audio/wav URL shape
        let wav1 = make_wav_b64(1, 8000);
        let tok_url = dispatch_op(
            &mut st,
            "tokens_estimate_audio",
            &json!({"block": {"type": "input_audio", "audio_url": format!("data:audio/wav;base64,{wav1}")}}),
        )
        .unwrap();
        assert_eq!(tok_url, 10);

        // LRU cap at 32 entries
        for k in 0u8..40 {
            let payload = base64::engine::general_purpose::STANDARD.encode([k; 64]);
            let _ = dispatch_op(
                &mut st,
                "tokens_estimate_audio",
                &json!({"block": {"input_audio": {"data": payload, "format": "bin"}}}),
            )
            .unwrap();
        }
        assert_eq!(
            dispatch_op(&mut st, "tokens_audio_cache_len", &json!({})).unwrap(),
            32
        );
        dispatch_op(&mut st, "tokens_audio_cache_clear", &json!({})).unwrap();
        assert_eq!(
            dispatch_op(&mut st, "tokens_audio_cache_len", &json!({})).unwrap(),
            0
        );

        // step_canonical_recovery_note
        let ref_id = format!("tool-result:{}", "b".repeat(64));
        let task = json!({
            "toolRounds": [{
                "toolCallId": "call-1",
                "toolContent": "old partial view",
                "toolResultEvidence": {
                    "resultContractVersion": "tofu.tool-result/v2",
                    "artifactRef": ref_id,
                }
            }]
        });
        let msg = json!({"role": "tool", "tool_call_id": "call-1", "content": "old partial view"});
        let note_callable = dispatch_op(
            &mut st,
            "step_canonical_recovery_note",
            &json!({"task": task, "message": msg, "artifact_reader_callable": true}),
        )
        .unwrap();
        assert!(note_callable
            .as_str()
            .unwrap()
            .contains("read_tool_artifact"));
        let note_blocked = dispatch_op(
            &mut st,
            "step_canonical_recovery_note",
            &json!({"task": task, "message": msg, "artifact_reader_callable": false}),
        )
        .unwrap();
        assert!(note_blocked.is_null());
    }

    #[test]
    fn pressure_source_plan_pipeline_and_toolresults_ops() {
        let mut st = RpcState::new();

        // Pressure batch plan & apply
        let msgs = vec![
            json!({"role": "user", "content": "run"}),
            json!({"role": "assistant", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "run_command", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "raw error text"}),
        ];
        let p_batch = dispatch_op(
            &mut st,
            "pressure_plan_retain_batch",
            &json!({
                "messages": msgs,
                "aborted": false,
                "rows": [{"toolCallId": "c1", "toolContent": "raw error text", "status": "error"}],
                "target_tokens": 1000,
                "schema_tokens": 200,
            }),
        )
        .unwrap();
        assert_eq!(p_batch["valid"], true);
        assert_eq!(p_batch["budget"], 200);
        assert_eq!(p_batch["entries"][0]["rowStatus"], "error");

        let applied = dispatch_op(
            &mut st,
            "pressure_apply_retained_batch",
            &json!({
                "messages": msgs,
                "reduced_contents": {"2": "{\"summary\":\"short\"}"},
                "origin_status": {"2": "error"},
            }),
        )
        .unwrap();
        assert_eq!(applied["changed"], true);
        assert!(applied["candidate"][2]["content"]
            .as_str()
            .unwrap()
            .contains("\"executionStatus\": \"error\""));

        let l1_opts = dispatch_op(
            &mut st,
            "pressure_plan_l1_options",
            &json!({
                "messages": msgs,
                "total_tokens": 5000,
                "target_tokens": 4000,
                "schema_tokens": 400,
                "aborted": false,
                "mandatory": false,
                "micro_hot_tail_tokens": 48_000,
            }),
        )
        .unwrap();
        assert_eq!(l1_opts["eligible"], true);
        assert_eq!(l1_opts["hotBudget"], 900);
        assert_eq!(l1_opts["options"]["keep_refetched_results"], true);

        // Enhanced pressure_first_change & pressure_build_evidence
        let pfc = dispatch_op(
            &mut st,
            "pressure_first_change",
            &json!({
                "before": [{"role": "user", "content": "a"}, {"role": "assistant", "content": "b"}],
                "after": [{"role": "user", "content": "a"}, {"role": "assistant", "content": "c"}],
                "include_prefix": true,
            }),
        )
        .unwrap();
        assert_eq!(pfc["index"], 1);
        assert!(pfc["stablePrefix"].as_u64().unwrap() > 0);

        let pev = dispatch_op(
            &mut st,
            "pressure_build_evidence",
            &json!({
                "round_num": 3,
                "mandatory": false,
                "total_tokens": 10_000,
                "after": 6_000,
                "target_tokens": 8_000,
                "accepted": true,
                "mode": "snapshots",
                "first_change": 2,
                "stable_prefix": 2_000,
                "conv_id": "conv-1",
                "with_log": true,
            }),
        )
        .unwrap();
        assert!(pev["logMessage"]
            .as_str()
            .unwrap()
            .contains("[PressureL1] conv=conv-1 mode=snapshots"));

        // Source plan partition + fold continuity
        let sp = dispatch_op(
            &mut st,
            "source_plan_partition",
            &json!({
                "messages": [
                    {"role": "system", "content": "sys"},
                    {"role": "user", "content": "open"},
                    {"role": "assistant", "content": "mid"},
                    {"role": "user", "content": "latest"},
                ],
                "boundary": 3,
                "recent_indices": [3],
                "cold_indices": [],
                "protected_skill_indices": [],
                "anchor_idx": 1,
                "handoff_phase": "pre_turn",
                "recent_files_block": "",
                "turn_diff_block": "",
                "task_model": "gpt-4o",
                "tokens_before": 5000,
                "log_prefix": "[Task 1]",
                "dispatch_target": 20_000,
                "continuity_text": "<compaction_continuity>{}</compaction_continuity>",
            }),
        )
        .unwrap();
        assert_eq!(sp["refused"], false);
        assert_eq!(sp["selectedSourceIndices"], json!([2]));
        assert_eq!(sp["summaryOutputBudget"], 4096);
        assert!(sp["continuationReserve"].is_object());

        let sp_refuse = dispatch_op(
            &mut st,
            "source_plan_partition",
            &json!({
                "messages": [{"role": "system", "content": "sys"}],
                "boundary": 1,
                "recent_indices": [],
                "cold_indices": [],
                "protected_skill_indices": [],
                "task_model": "gpt-4o",
                "tokens_before": 100,
                "log_prefix": "[Task 1]",
            }),
        )
        .unwrap();
        assert_eq!(sp_refuse["refused"], true);
        assert!(sp_refuse["errorLog"].as_str().unwrap().contains("REFUSING"));

        let sp_fold = dispatch_op(
            &mut st,
            "source_plan_fold_continuity",
            &json!({
                "state": {"version": "1", "observations": []},
                "allowance": 100,
                "log_prefix": "[Task 1]",
            }),
        )
        .unwrap();
        assert_eq!(sp_fold["count"], 0);

        // Pipeline ops
        let post = dispatch_op(
            &mut st,
            "pipeline_post_stage_plan",
            &json!({
                "task": {
                    "config": {"compaction": {"ignore_cache_prefix": true, "advanced_steps": ["drop_superseded_turns"]}},
                    "_costExperiment": {"status": "assigned"},
                    "_costExperimentCompactions": 2,
                },
                "saved": 100,
                "compacted": true,
                "adv_saved": 0,
                "conv_id": "conv-9",
                "post_l2_tokens": 1234,
                "l1_cfg": {"disableL1": false, "disableForce": true, "l1Kwargs": {"steps": ["strip_thinking"]}},
            }),
        )
        .unwrap();
        assert_eq!(post["costExperimentDelta"], 2);
        assert_eq!(post["newCostExperimentCompactions"], 4);
        assert_eq!(post["shouldNotifyCompaction"], true);
        assert_eq!(post["diagnosticTokens"], 1234);
        assert!(post["overrideLog"]
            .as_str()
            .unwrap()
            .contains("['steps'] disableL1=False disableForce=True"));

        let req_sz = dispatch_op(
            &mut st,
            "pipeline_request_size_event",
            &json!({
                "pending": {"archiveId": "arch-1234567890123", "tokensBefore": 1000},
                "conv_id": "conv-9",
                "tokens_after": 400,
                "method": "tiktoken",
                "msgs_after": 6,
                "ts": 1_700_000_000,
            }),
        )
        .unwrap();
        assert_eq!(req_sz["reductionPct"], 60.0);
        assert!(req_sz["logMessage"]
            .as_str()
            .unwrap()
            .contains("60% reduction"));

        let recomp = dispatch_op(
            &mut st,
            "pipeline_recompose_args",
            &json!({
                "task": {
                    "convId": "conv-9",
                    "config": {"projectPath": "/repo", "searchMode": "multi", "model": "gpt-4o"},
                    "_contextToolNames": ["b", "a", "a"],
                }
            }),
        )
        .unwrap();
        assert_eq!(recomp["skip"], false);
        assert_eq!(recomp["projectEnabled"], true);
        assert_eq!(recomp["searchEnabled"], true);
        assert_eq!(recomp["toolNames"], json!(["a", "b"]));

        // Toolresults prescan / prepare_raw / finalize_archive
        let pre = dispatch_op(
            &mut st,
            "step_toolresults_disk_archive_record",
            &json!({
                "phase": "prescan",
                "messages": [{"role": "tool", "content": "Skill loaded: foo"}],
            }),
        )
        .unwrap();
        assert_eq!(pre["hasSkillMsg"], true);
        assert_eq!(pre["hasUncompactedTool"], true);

        let raw = dispatch_op(
            &mut st,
            "step_toolresults_disk_archive_record",
            &json!({"phase": "prepare_raw", "content": {"b": 1, "a": 2}, "msg": {"tool_call_id": "tc1"}}),
        )
        .unwrap();
        assert_eq!(raw["raw"], "{\"a\": 2, \"b\": 1}");
        assert_eq!(raw["toolCallId"], "tc1");

        let fin = dispatch_op(
            &mut st,
            "step_toolresults_disk_archive_record",
            &json!({
                "phase": "finalize_archive",
                "tool_name": "run_command",
                "tool_call_id": "tc1",
                "raw_chars": 5000,
                "placeholder": "[Persisted to: /tmp/a.txt]\nPreview",
                "recovery_suffix": "\nrec",
                "base_text_len": 5000,
                "extra_image_tokens": 0,
            }),
        )
        .unwrap();
        assert_eq!(fin["valid"], true);
        assert_eq!(
            fin["archiveRecord"]["reference"],
            "[Persisted to: /tmp/a.txt]"
        );
        assert!(fin["recomputedTokensSaved"].as_i64().unwrap() > 1000);
    }

    #[test]
    fn receipt_archive_anchor_reactive_faithful_persist_layer1_and_misc_ops() {
        let mut st = RpcState::new();

        // Receipt usage details
        let ru = dispatch_op(
            &mut st,
            "receipt_summary_usage_details",
            &json!({
                "normalized": {"output": 120, "cache_read": 50, "cache_write": 10},
                "input_tokens": 880,
            }),
        )
        .unwrap();
        assert_eq!(ru["totalTokens"], 1000);

        // Archive cancel, fail, prepare_transcript_meta
        let canc = dispatch_op(
            &mut st,
            "archive_build_cancel_payload",
            &json!({
                "archive_id": "a1",
                "messages": [{"role": "user", "content": "hello"}],
                "conv_id": "c1",
                "trigger": "reactive",
                "round_num": 2,
                "tokens_before": 1000,
                "msgs_before": 5,
            }),
        )
        .unwrap();
        assert_eq!(canc["receipt"]["status"], "cancelled");

        let fail = dispatch_op(
            &mut st,
            "archive_build_fail_payload",
            &json!({
                "archive_id": "a2",
                "conv_id": "c1",
                "meta": {"trigger": "window", "round_num": 3, "tokens_before": 4000, "msgs_before": 12},
            }),
        )
        .unwrap();
        assert_eq!(fail["receipt"]["status"], "failed");
        assert_eq!(fail["eventKwargs"]["tokensAfter"], 4000);

        let meta = dispatch_op(
            &mut st,
            "archive_prepare_transcript_meta",
            &json!({
                "task": {"id": "t1", "model": "gpt-4o", "_archiveScope": "worker", "convId": "root-c"},
                "conv_id": "c1",
                "messages_len": 10,
                "trigger": "window",
                "round_num": 4,
                "tokens_before": 5000,
                "tokens_after": 1000,
                "msgs_before": 10,
                "msgs_after": 3,
                "reason": "context full",
                "archive_id": "a3",
                "ts": 1_700_000_000,
            }),
        )
        .unwrap();
        assert_eq!(meta["archiveConvId"], "root-c");
        assert!(meta["archivedLog"].as_str().unwrap().contains("id=a3"));
        assert_eq!(
            meta["compactionEventKwargs"]["snapshotKind"],
            "pre_compaction_transcript"
        );

        // Anchor split cold rounds
        let sp = dispatch_op(
            &mut st,
            "anchor_split_cold_rounds",
            &json!({"rounds": ["r1", "r2", "r3", "r4"], "hot_rounds": 2}),
        )
        .unwrap();
        assert_eq!(sp["cold"], json!(["r1", "r2"]));
        assert_eq!(sp["hot"], json!(["r3", "r4"]));

        // Reactive post phase3 & settlement
        let rp3 = dispatch_op(
            &mut st,
            "reactive_post_phase3_plan",
            &json!({
                "usable_context": 100_000,
                "preserve_source": false,
                "over_wire": true,
                "compacted": false,
                "wire_after_phases": 20_000_000,
                "wire_soft_limit": 10_000_000,
                "reported_tokens": 210_000,
                "pfx": "[Task 1]",
            }),
        )
        .unwrap();
        assert_eq!(rp3["tightBudget"], 10_000);
        assert_eq!(rp3["needByteTrim"], true);
        assert_eq!(rp3["shouldHeadTruncateTokens"], false);

        let rset = dispatch_op(
            &mut st,
            "reactive_build_settlement_payload",
            &json!({
                "archive_id": "arch-r",
                "phase3_updated_archive": false,
                "preserve_source": false,
                "compacted": false,
                "conv_id": "c1",
                "round_num": 2,
                "tokens_before": 200_000,
                "tokens_after": 100_000,
                "msgs_before": 20,
                "msgs_after": 10,
                "wire_before": 15_000_000,
                "wire_after": 8_000_000,
                "dropped_messages": 10,
                "pre_reason": "too long",
                "pfx": "[Task 1]",
            }),
        )
        .unwrap();
        assert_eq!(rset["finalCompacted"], true);
        assert_eq!(rset["shouldBackfill"], true);
        assert!(rset["completeLogMessage"]
            .as_str()
            .unwrap()
            .contains("[ReactiveCompact] Complete"));

        // Faithful methods: hermes, opencode, openclaw
        let fh = dispatch_op(
            &mut st,
            "faithful_hermes_plan",
            &json!({"messages": [], "ctx_len": 100_000, "total": 40_000, "conv_id": "c1"}),
        )
        .unwrap();
        assert_eq!(fh["trigger"], false);
        assert!(fh["skipLog"].as_str().unwrap().contains("40000<50000"));

        let fo = dispatch_op(
            &mut st,
            "faithful_opencode_plan",
            &json!({"messages": [], "ctx_len": 100_000, "max_output_tokens": 16_000, "total": 90_000, "conv_id": "c1"}),
        )
        .unwrap();
        assert_eq!(fo["trigger"], true);
        assert_eq!(fo["usableBudget"], 84_000);

        let foc = dispatch_op(
            &mut st,
            "faithful_openclaw_plan",
            &json!({"ctx_window": 100_000, "reserve": 20_000, "total": 50_000, "conv_id": "c1"}),
        )
        .unwrap();
        assert_eq!(foc["trigger"], false);
        assert!(foc["skipLog"].as_str().unwrap().contains("50000≤80000"));

        // Persist dispatch
        let pd = dispatch_op(
            &mut st,
            "persist_plan_dispatch",
            &json!({
                "content": "line 1\nline 2\nline 3",
                "tool_name": "run_command",
                "tool_use_id": "call_1234567890",
                "conv_id": "conv-abc",
                "persist_dir_base": "/tmp/persist",
                "preview_chars": 200,
                "max_chars_for_tool": 1000,
            }),
        )
        .unwrap();
        assert_eq!(pd["mode"], "single");
        assert!(pd["filepath"]
            .as_str()
            .unwrap()
            .contains("run_command_1234567890.txt"));

        // Layer 1 stamp, prefix, post
        let l1s = dispatch_op(
            &mut st,
            "layer1_build_stamp_event",
            &json!({
                "msg": {"tool_call_id": "tc9", "content": "[compacted]"},
                "before_chars": 4000,
                "after_chars": 400,
                "round_entry": {"roundNum": 2, "toolName": "read_files"},
            }),
        )
        .unwrap();
        assert_eq!(l1s["toolTokens"], 100);
        assert!(l1s["debugLog"].as_str().unwrap().contains("-90%"));

        let l1p = dispatch_op(
            &mut st,
            "layer1_resolve_prefix_plan",
            &json!({
                "task_config": {"_modelReplayProtectedCount": 2},
                "messages_len": 10,
                "conv_id": "c1",
                "ignore_cache_prefix": false,
                "dry_run": false,
                "sent_count": 6,
                "enable_paired": true,
                "enable_assistant": true,
            }),
        )
        .unwrap();
        assert_eq!(l1p["cachePrefixCount"], 6);
        assert_eq!(l1p["needsSentStepBoundary"], true);
        assert_eq!(l1p["stepNames"].as_array().unwrap().len(), 5);

        let l1post = dispatch_op(
            &mut st,
            "layer1_post_compact_plan",
            &json!({
                "task_id": "t1",
                "conv_id": "c1",
                "aborted": false,
                "idle_activity": 1_700_000_000_000i64,
                "cold_route": false,
                "tokens_saved": 500,
                "emitted_count": 2,
                "failed_count": 0,
                "event_ms": 1.2,
                "total_ms": 5.4,
            }),
        )
        .unwrap();
        assert_eq!(l1post["clearCacheObs"], true);
        assert_eq!(l1post["notifyKind"], "idle");
        assert!(l1post["evidenceLog"]
            .as_str()
            .unwrap()
            .contains("emitted=2"));

        // Steps grants, Advanced host, L2 prep, Lifecycle, Coverage
        let grants = dispatch_op(
            &mut st,
            "steps_plan_grants",
            &json!({
                "step_names": ["strip_thinking", "unknown_step", "summarize_hermes"],
                "registry": {
                    "strip_thinking": {"kind": "transform", "needsLlm": false},
                    "summarize_hermes": {"kind": "structural", "needsLlm": true},
                },
                "allow_kinds": ["transform"],
                "allow_llm": false,
            }),
        )
        .unwrap();
        assert_eq!(grants[0]["verdict"], "run");
        assert_eq!(grants[1]["verdict"], "unknown");
        assert_eq!(grants[2]["verdict"], "disallowed_kind");

        let adv = dispatch_op(
            &mut st,
            "advanced_prepare_summarize_call",
            &json!({
                "task": {"config": {"model": "deepseek-chat"}},
                "conv_id": "c1",
                "text": "hello world",
            }),
        )
        .unwrap();
        assert_eq!(adv["capability"], "text");
        assert_eq!(adv["preferModel"], "deepseek-chat");

        let l2p = dispatch_op(
            &mut st,
            "l2_preparation_steps",
            &json!({"task": {"config": {"compaction": {"steps": ["strip_thinking", "custom"]}}}}),
        )
        .unwrap();
        assert_eq!(l2p["skip"], false);
        assert_eq!(l2p["steps"], json!(["strip_thinking"]));

        let lc_ok = dispatch_op(
            &mut st,
            "lifecycle_validate_marker",
            &json!({"kind": "schedule_marker", "value": {"requestId": "r1", "requestedAt": 123, "created": true}}),
        )
        .unwrap();
        assert_eq!(lc_ok["ok"], true);
        let lc_bad = dispatch_op(
            &mut st,
            "lifecycle_validate_marker",
            &json!({"kind": "rejection", "value": "   "}),
        )
        .unwrap();
        assert_eq!(lc_bad["ok"], false);
        assert_eq!(lc_bad["errorType"], "TypeError");

        let cov = dispatch_op(
            &mut st,
            "coverage_compute_cursor",
            &json!({
                "coverage": {"conversationId": "c1", "firstTurnId": "t1", "lastTurnId": "t2", "throughReply": true},
                "anchor_is_user": true,
                "turn_row": {"laneId": "main", "ordinal": 5},
            }),
        )
        .unwrap();
        assert_eq!(cov["hasBefore"], true);
        assert_eq!(cov["before"], 8);

        // Enhanced reactive_plan_head_truncate with required_block_ids + logs/audit
        let ht = dispatch_op(
            &mut st,
            "reactive_plan_head_truncate",
            &json!({
                "messages": [
                    {"role": "system", "content": "sys"},
                    {"role": "user", "content": "anchor"},
                    {"role": "assistant", "content": "a".repeat(2000)},
                    {"role": "assistant", "content": "b".repeat(2000)},
                    {"role": "assistant", "content": "c".repeat(2000)},
                    {"role": "assistant", "content": "d".repeat(2000)},
                    {"role": "user", "content": "current"},
                ],
                "required_block_ids": ["req_block"],
                "token_target": 100,
                "conv_id": "conv-ht",
            }),
        )
        .unwrap();
        assert!(ht["dropped"].as_u64().unwrap() > 0);
        assert!(ht["logMessage"]
            .as_str()
            .unwrap()
            .contains("[HeadTruncate] Dropped"));
        assert_eq!(ht["auditFields"]["conv"], "conv-ht");

        // Enhanced cache_econ_proactive with summary_usage_tokens fallback
        let ce0 = dispatch_op(
            &mut st,
            "cache_econ_proactive",
            &json!({
                "task": {"model": "gpt-4o"},
                "tokens_before": 10_000,
                "candidate_tokens": 5_000,
                "summary_usage_tokens": 0,
            }),
        )
        .unwrap();
        assert_eq!(ce0["summary_cost_usd"], 0.0);
        assert_eq!(ce0["summary_cost_known"], true);

        let ce1 = dispatch_op(
            &mut st,
            "cache_econ_proactive",
            &json!({
                "task": {"model": "gpt-4o"},
                "tokens_before": 10_000,
                "candidate_tokens": 5_000,
                "summary_usage_tokens": 500,
            }),
        )
        .unwrap();
        assert!(ce1["summary_cost_usd"].is_null());
        assert_eq!(ce1["summary_cost_known"], false);

        // Enhanced summary_evidence_parts internal guarding
        let ev_parts = dispatch_op(
            &mut st,
            "summary_evidence_parts",
            &json!({
                "messages": [
                    {"role": "tool", "tool_call_id": "x".repeat(600), "name": "run_command", "content": "y".repeat(40_000)}
                ]
            }),
        )
        .unwrap();
        assert!(ev_parts["0"][0]
            .as_str()
            .unwrap()
            .contains("oversized_identity_evidence_omitted"));
    }
}
