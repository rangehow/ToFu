//! Wave 2 pure-Rust ops for `_layer2/_compact.py`, `_manual.py`, and `_tokens.py`.

use serde_json::{json, Map, Value};

use crate::anchor::{
    extract_current_query, extract_objective_anchor_text, extract_recently_accessed_files,
};
use crate::common::{
    char_prefix, coerce_count, estimate_msg_tokens, is_request_message, py_is_truthy, py_round,
    strict_int, val_to_py_str_or_empty,
};
use crate::continuity::{narrative_without_continuity, read_continuity};
use crate::handoff::{
    compaction_phase, has_open_tool_batch, is_compaction_handoff, make_compaction_handoff,
    HANDOFF_FIELD, HANDOFF_FORMAT,
};
use crate::history::{coalesce_history_carriers, history_entries};
use crate::layer2_helpers::summary_dispatch_calls;
use crate::manual::{build_summary_message, fold_watermark, msgs_fingerprint};
use crate::orchestration_helpers::compact_persist_meta_prep;
use crate::pipeline_resume::manual_stamp_summary_stats;
use crate::prompt::extract_summary_objective;
use crate::receipt::build_compaction_receipt;
use crate::summary_policy::{compaction_mode, head_truncate_outcome_reason};
use crate::tokens::{compaction_trigger_threshold, usable_context};

fn log_id(conv_id: &str) -> &str {
    if conv_id.is_empty() {
        "?"
    } else {
        conv_id
    }
}

fn py_fmt_val(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn estimate_total(messages: &[Value]) -> i64 {
    messages.iter().map(|m| estimate_msg_tokens(m) as i64).sum()
}

fn format_py_round0(v: f64) -> String {
    let r = py_round(v, 0);
    if r == 0.0 {
        "0".to_owned()
    } else {
        format!("{r:.0}")
    }
}

// ---------------------------------------------------------------------------
// _layer2/_compact.py (7 ops)
// ---------------------------------------------------------------------------

/// Initialize Layer-2 compaction context, deferring if an execution batch is open.
#[allow(clippy::too_many_arguments)]
pub fn compact_init_context(
    messages: &[Value],
    conv_id: &str,
    pfx: &str,
    context_limit: i64,
    output_reserve: i64,
    compaction_reserve: i64,
    preserve_budget_ratio: f64,
    max_preserve_turns: i64,
    premeasured_tokens: Option<&Value>,
    preserve_budget_override: Option<&Value>,
    keep_recent_pairs: Option<&Value>,
    persist_dir_base: &str,
    max_recent_files: i64,
) -> Value {
    let handoff_phase = compaction_phase(messages);
    if has_open_tool_batch(messages) {
        return json!({
            "deferred": true,
            "handoffPhase": handoff_phase,
            "reason": "open_tool_batch",
            "message": "Context compaction deferred — an execution batch is still open.",
        });
    }

    let tokens_before = match premeasured_tokens.and_then(strict_int) {
        Some(n) if n >= 0 => n,
        _ => estimate_total(messages),
    };
    let msgs_before = messages.len() as i64;
    let usable = usable_context(context_limit, output_reserve, compaction_reserve);

    let budget_tokens = match preserve_budget_override {
        Some(v) if !v.is_null() => coerce_count(Some(v)).max(1),
        _ => (((usable as f64) * preserve_budget_ratio) as i64).max(1),
    };
    let max_turns = match keep_recent_pairs {
        Some(v) if !v.is_null() => coerce_count(Some(v)).max(1),
        _ => max_preserve_turns.max(1),
    };

    let current_query = extract_current_query(messages);
    let anchor_text = extract_objective_anchor_text(messages);
    let recent_files =
        extract_recently_accessed_files(messages, max_recent_files, persist_dir_base);
    let recent_files_block = if recent_files.is_empty() {
        String::new()
    } else {
        let items: Vec<String> = recent_files.iter().map(|f| format!("  - {f}")).collect();
        format!(
            "\n\n### Recently Accessed Files\nUse read_files to review current state if needed:\n{}",
            items.join("\n")
        )
    };

    let lid = log_id(conv_id);
    let log_message = format!(
        "{pfx} [Compact] Starting  conv={lid}  tokens={tokens_before}  usable={usable}  messages={msgs_before}  budget={budget_tokens}  max_turns={max_turns}"
    );

    json!({
        "deferred": false,
        "handoffPhase": handoff_phase,
        "tokensBefore": tokens_before,
        "msgsBefore": msgs_before,
        "usable": usable,
        "budgetTokens": budget_tokens,
        "maxTurns": max_turns,
        "currentQuery": current_query,
        "anchorText": anchor_text,
        "recentFiles": recent_files,
        "recentFilesBlock": recent_files_block,
        "logMessage": log_message,
        "initialMeta": {
            "compacted": false,
            "tokens_before": tokens_before,
            "msgs_before": msgs_before,
        },
    })
}

/// Build a compaction handoff message, inheriting `scheduledRequestId` from `summary_input` when needed.
pub fn compact_build_handoff(
    compact_result: &str,
    phase: &str,
    coverage: Option<&Value>,
    summary_input: &[Value],
    explicit_scheduled_request_id: &str,
    continuity_digest: &str,
) -> Result<Value, String> {
    let scheduled_request = if !explicit_scheduled_request_id.is_empty() {
        explicit_scheduled_request_id.to_owned()
    } else {
        summary_input
            .iter()
            .rev()
            .find_map(|m| {
                if !is_compaction_handoff(m) {
                    return None;
                }
                m.as_object()
                    .and_then(|o| o.get(HANDOFF_FIELD))
                    .and_then(Value::as_object)
                    .and_then(|h| h.get("scheduledRequestId"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_default()
    };
    let cov_map = coverage.and_then(Value::as_object);
    make_compaction_handoff(
        compact_result,
        phase,
        cov_map,
        &scheduled_request,
        continuity_digest,
    )
}

/// Assemble the adopted compaction `_result_meta` dictionary and derived history counts.
pub fn compact_build_adopted_meta(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let new_messages = get("new_messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let should_coalesce = get("coalesce").and_then(Value::as_bool).unwrap_or(false);
    let coalesced_owned: Vec<Value>;
    let final_messages: &[Value] = if should_coalesce {
        coalesced_owned = coalesce_history_carriers(new_messages);
        &coalesced_owned
    } else {
        new_messages
    };

    let retained_entries_len = get("retained_entries_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    let all_history_carriers: Vec<Value> = final_messages
        .iter()
        .filter(|m| !history_entries(m).is_empty())
        .cloned()
        .collect();
    let retained_history_count: usize = all_history_carriers
        .iter()
        .map(|m| history_entries(m).len())
        .sum();
    let protected_history_count = retained_history_count as i64 - retained_entries_len as i64;
    let retained_history_estimated_tokens = estimate_total(&all_history_carriers);

    let summary_input = get("summary_input")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let old_messages = get("old_messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let recent_messages = get("recent_messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let cold_round_msgs = get("cold_round_msgs")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);

    let compacted_message_count = summary_input
        .iter()
        .filter(|m| {
            let role = m
                .as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("");
            role != "system" && role != "developer"
        })
        .count() as i64;

    let preserved_turns = match get("preserved_turns").and_then(strict_int) {
        Some(v) => v,
        None => recent_messages
            .iter()
            .filter(|m| is_request_message(m))
            .count() as i64,
    };

    let folded_tool_rounds = cold_round_msgs
        .iter()
        .filter(|m| {
            m.as_object().is_some_and(|o| {
                o.get("role").and_then(Value::as_str) == Some("assistant")
                    && o.get("tool_calls").is_some_and(py_is_truthy)
            })
        })
        .count() as i64;

    let summary_text = get("summary_text").and_then(Value::as_str).unwrap_or("");
    let durable_objective = extract_summary_objective(summary_text);
    let durable_objective_applied = !durable_objective.is_empty();

    let old_has_non_system = old_messages.iter().any(|m| {
        m.as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            != Some("system")
    });
    let mode = compaction_mode(!cold_round_msgs.is_empty(), old_has_non_system);

    let tokens_before = coerce_count(get("tokens_before"));
    let candidate_tokens = match get("candidate_tokens").and_then(strict_int) {
        Some(v) => v,
        None => estimate_total(final_messages),
    };
    let msgs_before = coerce_count(get("msgs_before"));
    let archive_id = get("archive_id").cloned().unwrap_or(Value::Null);
    let handoff_phase = get("handoff_phase").and_then(Value::as_str).unwrap_or("");
    let trigger = get("trigger")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("force");
    let reason = get("reason").and_then(Value::as_str).unwrap_or("");
    let round_num = get("round_num").and_then(Value::as_i64).unwrap_or(0);
    let summary_cost_tokens = coerce_count(get("summary_cost_tokens"));
    let projected_summary_cost = coerce_count(get("projected_summary_cost"));
    let summary_usage = get("summary_usage")
        .and_then(Value::as_object)
        .map(|o| Value::Object(o.clone()))
        .unwrap_or_else(|| json!({}));
    let summary_duration_ms = coerce_count(get("summary_duration_ms"));
    let summary_fallback = get("summary_fallback").is_some_and(py_is_truthy);
    let summary_fallback_reason = get("summary_fallback_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let objective_anchored = get("objective_anchored").is_some_and(py_is_truthy);
    let recent_files = get("recent_files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let turn_diff_included = get("turn_diff_included").is_some_and(py_is_truthy);
    let accounting = get("accounting").cloned().unwrap_or(Value::Null);
    let adoption = get("adoption").cloned().unwrap_or(Value::Null);

    let result_meta = json!({
        "compacted": true,
        "tokens_before": tokens_before,
        "tokens_after_estimated": candidate_tokens,
        "token_count_kind": "estimated",
        "msgs_before": msgs_before,
        "archive_id": archive_id,
        "summary_text": summary_text,
        "handoff_phase": handoff_phase,
        "continuation_format": HANDOFF_FORMAT,
        "trigger": trigger,
        "reason": reason,
        "round_num": round_num,
        "summary_usage_tokens": summary_cost_tokens,
        "projected_summary_usage_tokens": projected_summary_cost,
        "summary_usage": summary_usage,
        "summary_duration_ms": summary_duration_ms,
        "summaryFallback": summary_fallback,
        "summaryFallbackReason": summary_fallback_reason,
        "summarized_messages": compacted_message_count,
        "preserved_turns": preserved_turns,
        "folded_tool_rounds": folded_tool_rounds,
        "objective_anchored": objective_anchored,
        "durable_objective_applied": durable_objective_applied,
        "retained_user_messages": retained_history_count as i64,
        "selected_history_messages": retained_entries_len as i64,
        "protected_shell_history_messages": protected_history_count,
        "retained_history_estimated_tokens": retained_history_estimated_tokens,
        "recent_files": recent_files,
        "turn_diff_included": turn_diff_included,
        "mode": mode,
        "economics": accounting,
        "adoptionEconomics": adoption,
    });

    let mut out = json!({
        "resultMeta": result_meta,
        "durableObjective": durable_objective,
        "mode": mode,
        "compactedMessageCount": compacted_message_count,
        "preservedTurns": preserved_turns,
        "foldedToolRounds": folded_tool_rounds,
        "retainedHistoryCount": retained_history_count as i64,
        "protectedHistoryCount": protected_history_count,
        "retainedHistoryEstimatedTokens": retained_history_estimated_tokens,
    });
    if should_coalesce {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("messages".into(), Value::Array(final_messages.to_vec()));
        }
    }
    out
}

/// Pure computation for `_persist_compaction_candidate`: archive summary text, tokens/msgs after,
/// retained continuity IDs, context budget prep, and bounded compaction receipt.
pub fn compact_build_persist_receipt(payload: &Value) -> Result<Value, String> {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let messages = get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let empty_map = Map::new();
    let meta = get("meta").and_then(Value::as_object).unwrap_or(&empty_map);
    let owner_key = get("owner_key").and_then(Value::as_str).unwrap_or("");

    let summary_text = meta
        .get("summary_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let archive_summary_text = match meta.get("archive_summary_text") {
        Some(Value::String(s)) => s.clone(),
        Some(v) if !v.is_null() => py_fmt_val(Some(v)),
        _ => {
            let mut text = summary_text.to_owned();
            if meta.get("continuityDigest").is_some_and(py_is_truthy) {
                if let Some(handoff) = messages.iter().rev().find(|m| is_compaction_handoff(m)) {
                    if let Some(hc) = handoff
                        .as_object()
                        .and_then(|o| o.get("content"))
                        .and_then(Value::as_str)
                    {
                        text = narrative_without_continuity(handoff, hc)?;
                    }
                }
            }
            text
        }
    };

    let tokens_after = estimate_total(messages);
    let msgs_after = messages.len() as i64;
    let continuity = read_continuity(messages, owner_key)?;
    let retained_ids: Vec<Value> = continuity
        .as_ref()
        .and_then(|c| c.get("observations"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| e.as_object().and_then(|o| o.get("id")).cloned())
                .collect()
        })
        .unwrap_or_default();

    let trigger = meta
        .get("trigger")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("force");
    let prep = compact_persist_meta_prep(
        get("budget_decision"),
        get("prompt_evidence"),
        meta.get("economics").is_some_and(py_is_truthy),
        meta.get("trigger").and_then(Value::as_str).unwrap_or(""),
        meta.get("summaryFallback").is_some_and(py_is_truthy),
        meta.get("summaryRejected").is_some_and(py_is_truthy),
    );

    let receipt_payload = json!({
        "trigger": trigger,
        "status": "completed",
        "strategy": "selective_summary",
        "implementation": prep.get("implementation").and_then(Value::as_str).unwrap_or("model_summary"),
        "mode": meta.get("mode").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("turns"),
        "continuation_format": HANDOFF_FORMAT,
        "continuation_phase": meta.get("handoff_phase").and_then(Value::as_str).unwrap_or(""),
        "continuity_digest": meta.get("continuityDigest").and_then(Value::as_str).unwrap_or(""),
        "summary_generated": !meta.get("summaryFallback").is_some_and(py_is_truthy),
        "summary_text": summary_text,
        "summary_usage": meta.get("summary_usage").cloned().unwrap_or(Value::Null),
        "usage_details": get("usage_details").cloned().unwrap_or(Value::Null),
        "cost_details": get("cost_details").cloned().unwrap_or(Value::Null),
        "summary_duration_ms": meta.get("summary_duration_ms").cloned().unwrap_or(json!(0)),
        "projected_summary_usage_tokens": meta.get("projected_summary_usage_tokens").cloned().unwrap_or(json!(0)),
        "summary_rejected": meta.get("summaryRejected").is_some_and(py_is_truthy),
        "summary_rejection_reason": meta.get("summaryRejectionReason").and_then(Value::as_str).unwrap_or(""),
        "outcome_reason": meta.get("summaryFallbackReason").and_then(Value::as_str).unwrap_or(""),
        "summarized_messages": meta.get("summarized_messages").cloned().unwrap_or(json!(0)),
        "preserved_turns": meta.get("preserved_turns").cloned().unwrap_or(json!(0)),
        "folded_tool_rounds": meta.get("folded_tool_rounds").cloned().unwrap_or(json!(0)),
        "objective_anchored": meta.get("objective_anchored").is_some_and(py_is_truthy),
        "durable_objective_applied": meta.get("durable_objective_applied").is_some_and(py_is_truthy),
        "retained_user_messages": meta.get("retained_user_messages").cloned().unwrap_or(json!(0)),
        "recent_files": meta.get("recent_files").cloned().unwrap_or_else(|| json!([])),
        "turn_diff_included": meta.get("turn_diff_included").is_some_and(py_is_truthy),
        "economics": meta.get("economics").cloned().unwrap_or(Value::Null),
        "economics_normalized_cache_read": get("economics_normalized_cache_read").cloned().unwrap_or(json!(0)),
        "context_budget": prep.get("contextBudget").cloned().unwrap_or_else(|| json!({})),
        "evidence_retained_count": retained_ids.len(),
        "evidence_lost_count": 0,
    });
    let receipt = build_compaction_receipt(&receipt_payload);
    let summary_accepted = receipt
        .get("summary")
        .and_then(Value::as_object)
        .and_then(|s| s.get("accepted"))
        .is_some_and(py_is_truthy);

    Ok(json!({
        "archiveSummaryText": archive_summary_text,
        "tokensAfter": tokens_after,
        "msgsAfter": msgs_after,
        "retainedIds": retained_ids,
        "summaryAccepted": summary_accepted,
        "receipt": receipt,
    }))
}

/// Pure computation for `_settle_unadopted_compaction_attempt`.
pub fn compact_unadopted_event_plan(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let messages = get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let tokens_before = coerce_count(get("tokens_before"));
    let msgs_before = coerce_count(get("msgs_before"));
    let est = estimate_total(messages);
    let tokens_after = if est > 0 { est } else { tokens_before };

    let trigger = get("trigger")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("force");
    let status = get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("failed");
    let implementation = get("implementation")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("summary_dispatch");
    let outcome_reason = get("outcome_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("summary_failed");
    let round_num = get("round_num").and_then(Value::as_i64).unwrap_or(0);
    let task_id = get("task_id").and_then(Value::as_str).unwrap_or("");
    let conv_id = get("conv_id").and_then(Value::as_str).unwrap_or("");
    let summary_usage = get("summary_usage");

    let receipt = build_compaction_receipt(&json!({
        "trigger": trigger,
        "status": status,
        "strategy": "unchanged",
        "implementation": implementation,
        "continuation_format": "none",
        "summary_usage": summary_usage.cloned().unwrap_or(Value::Null),
        "usage_details": get("usage_details").cloned().unwrap_or(Value::Null),
        "cost_details": get("cost_details").cloned().unwrap_or(Value::Null),
        "summary_duration_ms": get("summary_duration_ms").cloned().unwrap_or(json!(0)),
        "outcome_reason": outcome_reason,
    }));

    let bridge_id = format!("summary-{status}:{}:{round_num}", char_prefix(task_id, 8));
    let reactive_entry = json!({
        "trigger": trigger,
        "roundNum": round_num,
        "tokensBefore": tokens_before,
        "msgsBefore": msgs_before,
    });
    let reduction_pct = py_round(
        (1.0 - (tokens_after as f64) / (tokens_before.max(1) as f64)) * 100.0,
        1,
    );
    let dispatch_calls = summary_dispatch_calls(summary_usage);

    let mut event_kwargs = Map::new();
    event_kwargs.insert("archiveId".into(), Value::String(bridge_id.clone()));
    event_kwargs.insert("convId".into(), Value::String(conv_id.to_owned()));
    event_kwargs.insert("trigger".into(), Value::String(trigger.to_owned()));
    event_kwargs.insert("tokensBefore".into(), Value::from(tokens_before));
    event_kwargs.insert("tokensAfter".into(), Value::from(tokens_after));
    event_kwargs.insert("tokenCountKind".into(), Value::String("estimated".into()));
    event_kwargs.insert("msgsBefore".into(), Value::from(msgs_before));
    event_kwargs.insert("msgsAfter".into(), Value::from(msgs_before));
    event_kwargs.insert("reductionPct".into(), json!(reduction_pct));
    event_kwargs.insert("roundNum".into(), Value::from(round_num));
    event_kwargs.insert("receipt".into(), receipt.clone());
    event_kwargs.insert("summaryDispatchCalls".into(), Value::Array(dispatch_calls));
    if let Some(ab) = get("activity_boundary").and_then(Value::as_object) {
        for (k, v) in ab {
            event_kwargs.insert(k.clone(), v.clone());
        }
    }

    json!({
        "tokensAfter": tokens_after,
        "receipt": receipt,
        "bridgeId": bridge_id,
        "reactiveEntry": reactive_entry,
        "reductionPct": reduction_pct,
        "eventKwargs": Value::Object(event_kwargs),
    })
}

/// Pure computation for head-truncate recovery receipt & settlement payload.
pub fn compact_head_truncate_settlement(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let messages = get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let adopted = get("adopted").is_some_and(py_is_truthy);
    let tokens_before = coerce_count(get("tokens_before"));
    let msgs_before = coerce_count(get("msgs_before"));
    let tokens_after = if adopted {
        estimate_total(messages)
    } else {
        tokens_before
    };
    let msgs_after = messages.len() as i64;
    let trigger = get("trigger")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("force");
    let conv_id = get("conv_id").and_then(Value::as_str).unwrap_or("");
    let round_num = get("round_num").and_then(Value::as_i64).unwrap_or(0);
    let meta_reason = get("meta_reason").and_then(Value::as_str).unwrap_or("");
    let dropped_messages = if adopted {
        coerce_count(get("dropped_messages"))
    } else {
        0
    };
    let outcome_reason = if adopted {
        head_truncate_outcome_reason(meta_reason)
    } else {
        "no_safe_messages_to_drop"
    };
    let summary_usage = get("summary_usage");

    let receipt = build_compaction_receipt(&json!({
        "trigger": trigger,
        "status": if adopted { "completed" } else { "failed" },
        "strategy": "deterministic_recovery",
        "implementation": "pairing_safe_head_truncate",
        "mode": "compaction_unavailable_over_window",
        "continuation_format": "none",
        "summary_generated": false,
        "summary_usage": summary_usage.cloned().unwrap_or(Value::Null),
        "usage_details": get("usage_details").cloned().unwrap_or(Value::Null),
        "cost_details": get("cost_details").cloned().unwrap_or(Value::Null),
        "summary_duration_ms": get("summary_duration_ms").cloned().unwrap_or(json!(0)),
        "dropped_messages": dropped_messages,
        "outcome_reason": outcome_reason,
    }));

    let reduction_pct = if adopted {
        py_round(
            (1.0 - (tokens_after as f64) / (tokens_before.max(1) as f64)) * 100.0,
            1,
        )
    } else {
        0.0
    };

    let archive_id = get("archive_id").filter(|v| !v.is_null());
    let archive_id_str = archive_id.map(|v| py_fmt_val(Some(v))).unwrap_or_default();
    let event_kwargs = json!({
        "archiveId": archive_id_str,
        "convId": conv_id,
        "trigger": trigger,
        "tokensBefore": tokens_before,
        "tokensAfter": tokens_after,
        "tokenCountKind": "estimated",
        "msgsBefore": msgs_before,
        "msgsAfter": msgs_after,
        "reductionPct": reduction_pct,
        "roundNum": round_num,
        "receipt": receipt.clone(),
        "summaryDispatchCalls": summary_dispatch_calls(summary_usage),
    });
    let request_size_entry = if adopted && archive_id.is_some() {
        json!({
            "archiveId": archive_id_str,
            "tokensBefore": tokens_before,
        })
    } else {
        Value::Null
    };

    json!({
        "tokensAfter": tokens_after,
        "msgsAfter": msgs_after,
        "outcomeReason": outcome_reason,
        "reductionPct": reduction_pct,
        "receipt": receipt,
        "eventKwargs": event_kwargs,
        "requestSizeEntry": request_size_entry,
    })
}

/// Pure computation for the completion tail of `force_compact_if_needed`.
pub fn compact_done_event_payload(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let messages = get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let empty_map = Map::new();
    let meta = get("meta").and_then(Value::as_object).unwrap_or(&empty_map);
    let conv_id = get("conv_id").and_then(Value::as_str).unwrap_or("");
    let pfx = get("pfx").and_then(Value::as_str).unwrap_or("");
    let owner_key = get("owner_key").and_then(Value::as_str).unwrap_or("");
    let request_tokens_before = coerce_count(get("request_tokens_before"));

    let tokens_before = coerce_count(meta.get("tokens_before"));
    let msgs_before = coerce_count(meta.get("msgs_before"));
    let tokens_after = estimate_total(messages);
    let msgs_after = messages.len() as i64;
    let reduction_raw = (1.0 - (tokens_after as f64) / (tokens_before.max(1) as f64)) * 100.0;
    let reduction_pct = py_round(reduction_raw, 1);

    let lid = log_id(conv_id);
    let log_message = format!(
        "{pfx} [Compact] Complete  conv={lid}  tokens: {tokens_before} → {tokens_after} ({}% reduction)  messages: {msgs_before} → {msgs_after}",
        format_py_round0(reduction_raw),
    );

    let trigger = meta
        .get("trigger")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("force");
    let reason = meta.get("reason").and_then(Value::as_str).unwrap_or("");
    let round_num = meta.get("round_num").and_then(Value::as_i64).unwrap_or(0);
    let archive_id = meta.get("archive_id").filter(|v| !v.is_null());
    let receipt = get("receipt").cloned().unwrap_or(Value::Null);
    let summary_usage = meta.get("summary_usage");

    let event_kwargs = if let Some(aid) = archive_id {
        let aid_str = py_fmt_val(Some(aid));
        json!({
            "archiveId": aid_str,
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
            "summaryDispatchCalls": summary_dispatch_calls(summary_usage),
        })
    } else {
        Value::Null
    };

    let request_size_entry = if let Some(aid) = archive_id {
        if request_tokens_before > 0 {
            json!({
                "archiveId": py_fmt_val(Some(aid)),
                "tokensBefore": request_tokens_before,
            })
        } else {
            Value::Null
        }
    } else {
        Value::Null
    };

    let (retained_ids, continuity_err) = match read_continuity(messages, owner_key) {
        Ok(Some(state)) => {
            let ids: Vec<Value> = state
                .get("observations")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|e| e.as_object().and_then(|o| o.get("id")).cloned())
                        .collect()
                })
                .unwrap_or_default();
            (ids, Value::Null)
        }
        Ok(None) => (Vec::new(), Value::Null),
        Err(e) => (Vec::new(), Value::String(e)),
    };

    json!({
        "tokensBefore": tokens_before,
        "tokensAfter": tokens_after,
        "msgsBefore": msgs_before,
        "msgsAfter": msgs_after,
        "reductionPct": reduction_pct,
        "logMessage": log_message,
        "trigger": trigger,
        "reason": reason,
        "eventKwargs": event_kwargs,
        "requestSizeEntry": request_size_entry,
        "retainedIds": retained_ids,
        "continuityError": continuity_err,
    })
}

// ---------------------------------------------------------------------------
// _manual.py (4 ops)
// ---------------------------------------------------------------------------

/// Pure rebuild for `apply_manual_compaction`, with optional summary stats stamping.
pub fn manual_apply_plan(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let summary_text = get("summary_text").and_then(Value::as_str).unwrap_or("");
    let summary_header = get("summary_header")
        .and_then(Value::as_str)
        .unwrap_or("## 上下文已压缩（主动 /compact）");
    let archive_id = get("archive_id");
    let tokens_after = get("tokens_after").and_then(Value::as_i64).unwrap_or(0);
    let ts_sec = get("ts_sec").and_then(Value::as_i64).unwrap_or(0);
    let ts_ms = get("ts_ms").and_then(Value::as_i64).unwrap_or(0);

    let summary_msg = build_summary_message(
        summary_text,
        summary_header,
        archive_id,
        tokens_after,
        ts_sec,
        ts_ms,
    );

    let reserve_raw = get("reserve_raw")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let mut reserve: Vec<Value> = reserve_raw
        .iter()
        .map(|m| {
            m.as_object()
                .map(|o| Value::Object(o.clone()))
                .unwrap_or_else(|| m.clone())
        })
        .collect();

    let intra_folds = get("intra_folds")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    for fold in intra_folds {
        let Some(fobj) = fold.as_object() else {
            continue;
        };
        let Some(asst_idx) = fobj.get("asst_idx").and_then(Value::as_u64) else {
            continue;
        };
        if let Some(heavy) = reserve
            .get_mut(asst_idx as usize)
            .and_then(Value::as_object_mut)
        {
            let hot_rounds = fobj
                .get("hot_rounds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let cold_len = fobj
                .get("cold_rounds")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            heavy.insert("toolRounds".into(), Value::Array(hot_rounds));
            heavy.insert("_intraTurnFolded".into(), Value::from(cold_len));
        }
    }

    let retained_prefix: Vec<Value> =
        if let Some(rp) = get("retained_prefix").and_then(Value::as_array) {
            rp.clone()
        } else if let Some(indices) = get("retained_prefix_indices").and_then(Value::as_array) {
            let raw_messages = get("raw_messages")
                .and_then(Value::as_array)
                .unwrap_or(&empty_vec);
            indices
                .iter()
                .filter_map(|v| {
                    v.as_u64()
                        .and_then(|i| raw_messages.get(i as usize))
                        .cloned()
                })
                .collect()
        } else {
            Vec::new()
        };

    let mut out = Vec::with_capacity(retained_prefix.len() + 1 + reserve.len());
    out.extend(retained_prefix);
    out.push(summary_msg.clone());
    out.extend(reserve);

    if let Some(stamp) = get("stamp_stats").and_then(Value::as_object) {
        let tb = coerce_count(stamp.get("tokens_before"));
        let ta = coerce_count(stamp.get("tokens_after"));
        let mb = coerce_count(stamp.get("msgs_before")) as usize;
        let ma = coerce_count(stamp.get("msgs_after")) as usize;
        let fr = coerce_count(stamp.get("folded_rounds")) as usize;
        let stamped = manual_stamp_summary_stats(&out, tb, ta, mb, ma, fr);
        return json!({
            "messages": stamped["messages"],
            "summaryMessage": summary_msg,
            "reductionPct": stamped["reductionPct"],
        });
    }

    json!({
        "messages": out,
        "summaryMessage": summary_msg,
    })
}

/// Prepare watermark, fingerprints, fold_input, round/turn counts, and query/anchor/files for manual compaction.
pub fn manual_prepare_fold_context(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let raw_messages = get("raw_messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let boundary = get("boundary").and_then(Value::as_u64).unwrap_or(0) as usize;
    let old_raw = get("old_raw")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let reserve_raw = get("reserve_raw")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let intra_folds = get("intra_folds")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);

    let all_have_turn_id = raw_messages.is_empty()
        || raw_messages.iter().all(|m| {
            m.as_object()
                .and_then(|o| o.get("_turnId"))
                .is_some_and(py_is_truthy)
        });

    let watermark = fold_watermark(boundary, intra_folds);
    let prefix_end = watermark.min(raw_messages.len());
    let folded_prefix_fp = msgs_fingerprint(&raw_messages[..prefix_end]);
    let steering: Vec<Value> = raw_messages
        .iter()
        .filter(|m| is_request_message(m))
        .cloned()
        .collect();
    let human_steering_fp = msgs_fingerprint(&steering);

    let mut fold_input: Vec<Value> = old_raw.clone();
    let mut folded_rounds: usize = 0;
    for fold in intra_folds {
        if let Some(cold) = fold
            .as_object()
            .and_then(|o| o.get("cold_rounds"))
            .and_then(Value::as_array)
        {
            folded_rounds += cold.len();
            fold_input.push(json!({
                "role": "assistant",
                "content": "",
                "toolRounds": cold.clone(),
            }));
        }
    }

    let preserved_turns = reserve_raw
        .iter()
        .filter(|m| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("user")
        })
        .count();

    let mut out = json!({
        "allHaveTurnId": all_have_turn_id,
        "watermark": watermark,
        "foldedPrefixFp": folded_prefix_fp,
        "humanSteeringFp": human_steering_fp,
        "foldInput": fold_input,
        "foldedRounds": folded_rounds,
        "preservedTurns": preserved_turns,
        "msgsBefore": raw_messages.len(),
    });

    if let Some(full_api) = get("full_api").and_then(Value::as_array) {
        let persist_dir_base = get("persist_dir_base")
            .and_then(Value::as_str)
            .unwrap_or("");
        let max_recent_files = get("max_recent_files").and_then(Value::as_i64).unwrap_or(8);
        let anchor_text = extract_objective_anchor_text(full_api);
        let recent_files =
            extract_recently_accessed_files(full_api, max_recent_files, persist_dir_base);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("anchorText".into(), Value::String(anchor_text));
            obj.insert("recentFiles".into(), json!(recent_files));
        }
    }
    if let Some(reserve_api) = get("reserve_api").and_then(Value::as_array) {
        let current_query = extract_current_query(reserve_api);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("currentQuery".into(), Value::String(current_query));
        }
    }

    out
}

/// Evaluate pre-CAS or post-CAS step verdicts in `compact_conversation_now`.
pub fn manual_cas_step_verdict(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let phase = get("phase").and_then(Value::as_str).unwrap_or("pre_cas");
    let lid = log_id(get("conv_id").and_then(Value::as_str).unwrap_or(""));
    let arch_str = py_fmt_val(get("archive_id"));

    if phase == "post_cas" {
        let affected = get("affected").is_some_and(py_is_truthy);
        if affected {
            return json!({
                "action": "commit",
                "logMessage": Value::Null,
                "logLevel": Value::Null,
            });
        }
        let attempts = get("attempts").and_then(Value::as_i64).unwrap_or(0);
        let elapsed_exceeded = get("elapsed_exceeded").is_some_and(py_is_truthy);
        let hard_iter_cap = get("hard_iter_cap").and_then(Value::as_i64).unwrap_or(64);
        let budget_sec = get("budget_sec").and_then(Value::as_f64).unwrap_or(0.0);
        let remaining_sec = get("remaining_sec")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0);

        if elapsed_exceeded || attempts >= hard_iter_cap {
            return json!({
                "action": "abort",
                "error": "stale",
                "outcomeReason": "reconcile_budget_exhausted",
                "logMessage": format!(
                    "[ManualCompact] conv={lid} CAS lost {attempts}× within {budget_sec:.1}s budget — aborting stale (archive {arch_str} kept)"
                ),
                "logLevel": "warning",
            });
        }
        return json!({
            "action": "retry",
            "logMessage": format!(
                "[ManualCompact] conv={lid} reload→CAS raced (attempt {attempts}, {remaining_sec:.2}s left)"
            ),
            "logLevel": "info",
        });
    }

    // pre_cas
    if get("aborted").is_some_and(py_is_truthy) {
        return json!({
            "action": "abort",
            "error": "aborted",
            "outcomeReason": "aborted",
            "logMessage": Value::Null,
            "logLevel": Value::Null,
        });
    }
    if get("reloaded_is_none").is_some_and(py_is_truthy) {
        return json!({
            "action": "abort",
            "error": "not_found",
            "outcomeReason": "conversation_not_found",
            "logMessage": format!(
                "[ManualCompact] conv={lid} vanished during compaction (archive {arch_str} kept)"
            ),
            "logLevel": "warning",
        });
    }
    let folded_prefix_fp = get("folded_prefix_fp")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cur_fp = if let Some(fp) = get("cur_prefix_fp").and_then(Value::as_str) {
        fp.to_owned()
    } else if let Some(prefix_msgs) = get("cur_prefix_messages").and_then(Value::as_array) {
        msgs_fingerprint(prefix_msgs)
    } else if let Some(cur_msgs) = get("cur_messages").and_then(Value::as_array) {
        let wm = get("watermark").and_then(Value::as_u64).unwrap_or(0) as usize;
        msgs_fingerprint(&cur_msgs[..wm.min(cur_msgs.len())])
    } else {
        String::new()
    };
    if cur_fp != folded_prefix_fp {
        return json!({
            "action": "abort",
            "error": "stale",
            "outcomeReason": "folded_region_changed",
            "logMessage": format!(
                "[ManualCompact] conv={lid} folded region changed — aborting stale (archive {arch_str} kept)"
            ),
            "logLevel": "warning",
        });
    }
    json!({
        "action": "proceed",
        "logMessage": Value::Null,
        "logLevel": Value::Null,
    })
}

/// Finalize steering match, objective extraction, stats, push payload, audit fields, log, and response.
pub fn manual_finalize_result(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let empty_vec: Vec<Value> = Vec::new();
    let cur_messages = get("cur_messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let human_steering_fp = get("human_steering_fp")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cur_steering: Vec<Value> = cur_messages
        .iter()
        .filter(|m| is_request_message(m))
        .cloned()
        .collect();
    let steering_matches = msgs_fingerprint(&cur_steering) == human_steering_fp;

    let summary_text = get("summary_text").and_then(Value::as_str).unwrap_or("");
    let objective = extract_summary_objective(summary_text);

    let conv_id = get("conv_id").and_then(Value::as_str).unwrap_or("");
    let lid = log_id(conv_id);
    let archive_id = get("archive_id").cloned().unwrap_or(Value::Null);
    let arch_str = py_fmt_val(Some(&archive_id));
    let tokens_before = coerce_count(get("tokens_before"));
    let tokens_after = coerce_count(get("tokens_after"));
    let msgs_before = coerce_count(get("msgs_before"));
    let msgs_after = coerce_count(get("msgs_after"));
    let reduction_pct = get("reduction_pct").and_then(Value::as_f64).unwrap_or(0.0);
    let receipt = get("receipt").cloned().unwrap_or(Value::Null);

    let stats = json!({
        "archiveId": archive_id.clone(),
        "tokensBefore": tokens_before,
        "tokensAfter": tokens_after,
        "tokenCountKind": "estimated",
        "msgsBefore": msgs_before,
        "msgsAfter": msgs_after,
        "reductionPct": reduction_pct,
        "receipt": receipt.clone(),
    });
    let push_payload = json!({
        "type": "summary_done",
        "archiveId": archive_id.clone(),
        "tokensBefore": tokens_before,
        "tokensAfter": tokens_after,
        "tokenCountKind": "estimated",
        "msgsBefore": msgs_before,
        "msgsAfter": msgs_after,
        "reductionPct": reduction_pct,
        "receipt": receipt.clone(),
    });
    let response = json!({
        "ok": true,
        "archiveId": archive_id.clone(),
        "tokensBefore": tokens_before,
        "tokensAfter": tokens_after,
        "tokenCountKind": "estimated",
        "msgsBefore": msgs_before,
        "msgsAfter": msgs_after,
        "reductionPct": reduction_pct,
        "receipt": receipt,
        "summaryPreview": char_prefix(summary_text, 500),
    });
    let audit_fields = json!({
        "conv_id": conv_id,
        "archive_id": archive_id,
        "tokens_before": tokens_before,
        "tokens_after": tokens_after,
        "msgs_before": msgs_before,
        "msgs_after": msgs_after,
    });
    let log_message = format!(
        "[ManualCompact] conv={lid} DONE  tokens: {tokens_before} → {tokens_after} ({}%)  msgs: {msgs_before} → {msgs_after}  archive={arch_str}",
        format_py_round0(reduction_pct),
    );

    json!({
        "steeringMatches": steering_matches,
        "objective": objective,
        "stats": stats,
        "pushPayload": push_payload,
        "response": response,
        "auditFields": audit_fields,
        "logMessage": log_message,
    })
}

// ---------------------------------------------------------------------------
// _tokens.py (3 ops)
// ---------------------------------------------------------------------------

/// Cooldown or trigger-threshold evaluation for `_should_force_compact`.
pub fn tokens_should_force_compact_plan(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let conv_id = get("conv_id").and_then(Value::as_str).unwrap_or("");
    let lid = log_id(conv_id);
    let phase = get("phase").and_then(Value::as_str).unwrap_or("threshold");

    if phase == "cooldown" {
        let elapsed = get("elapsed").and_then(Value::as_f64).unwrap_or(0.0);
        let cooldown = get("cooldown").and_then(Value::as_f64).unwrap_or(60.0);
        if elapsed < cooldown {
            let rem = cooldown - elapsed;
            return json!({
                "active": true,
                "logMessage": format!("[Compact] conv={lid}  cooldown active ({}s remaining)", format_py_round0(rem)),
                "logLevel": "debug",
            });
        }
        return json!({
            "active": false,
            "logMessage": Value::Null,
            "logLevel": Value::Null,
        });
    }

    let total_tokens = get("total_tokens").and_then(Value::as_i64).unwrap_or(0);
    let method = get("method").and_then(Value::as_str).unwrap_or("");
    let context_limit = get("context_limit").and_then(Value::as_i64).unwrap_or(0);
    let output_reserve = get("output_reserve")
        .and_then(Value::as_i64)
        .unwrap_or(128_000);
    let compaction_reserve = get("compaction_reserve")
        .and_then(Value::as_i64)
        .unwrap_or(8_000);
    let summary_trigger_ratio = get("summary_trigger_ratio")
        .and_then(Value::as_f64)
        .unwrap_or(0.90);
    let coordinator_working_set = get("coordinator_working_set")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let pricing_tier_ceiling = get("pricing_tier_ceiling")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let usable = usable_context(context_limit, output_reserve, compaction_reserve);
    let (trigger_threshold, window_threshold, working_set) = compaction_trigger_threshold(
        context_limit,
        output_reserve,
        compaction_reserve,
        summary_trigger_ratio,
        coordinator_working_set,
        pricing_tier_ceiling,
    );
    let trigger = total_tokens > trigger_threshold;
    let log_message = if trigger {
        Value::String(format!(
            "[Compact] Force-compact TRIGGERED  conv={lid}  tokens={total_tokens} (via {method}) > threshold={trigger_threshold}  \
(limit={context_limit}, usable={usable}, window_threshold={window_threshold}, working_set={working_set}, ratio={}%)",
            format_py_round0(summary_trigger_ratio * 100.0),
        ))
    } else {
        Value::Null
    };

    json!({
        "trigger": trigger,
        "usable": usable,
        "triggerThreshold": trigger_threshold,
        "windowThreshold": window_threshold,
        "workingSet": working_set,
        "logMessage": log_message,
        "logLevel": if trigger { json!("info") } else { Value::Null },
    })
}

/// Finalize authoritative token measurement update dict for `_count_tokens_in_view`.
pub fn tokens_finalize_measurement(
    tokens: i64,
    local: i64,
    tools_local: i64,
    method: &str,
    measured_source: &str,
    message_count: usize,
    token_units: &Value,
) -> Value {
    let message_local = (local - tools_local).max(0);
    let message_tokens = if local != 0 {
        ((tokens as i128) * (message_local as i128)).div_euclid(local as i128) as i64
    } else {
        0
    };
    let full_method = format!("{method}+{measured_source}");
    json!({
        "tokens": tokens,
        "method": full_method.clone(),
        "messageLocal": message_local,
        "messageTokens": message_tokens,
        "measurementUpdate": {
            "message_tokens": message_tokens,
            "message_count": message_count,
            "gate_tokens": tokens,
            "local_tokens": local,
            "method": full_method,
            "token_units": token_units,
        },
    })
}

/// Extract `(model, providerId)` and evaluate pricing-tier ceiling for `_pricing_tier_compaction_ceiling`.
pub fn tokens_extract_pricing_route(
    task: Option<&Value>,
    model_arg: Option<&str>,
    provider_id_arg: Option<&str>,
    boundary: Option<&Value>,
    micro_hot_tail_tokens: i64,
) -> Value {
    let tobj = task.and_then(Value::as_object);
    let cobj = tobj
        .and_then(|t| t.get("config"))
        .and_then(Value::as_object);

    let pick_str = |cands: &[Option<&Value>]| -> String {
        for cand in cands.iter().flatten() {
            if py_is_truthy(cand) {
                return val_to_py_str_or_empty(Some(cand));
            }
        }
        String::new()
    };

    let model = if let Some(m) = model_arg.filter(|s| !s.is_empty()) {
        m.trim().to_owned()
    } else {
        pick_str(&[
            tobj.and_then(|t| t.get("model")),
            cobj.and_then(|c| c.get("model")),
        ])
        .trim()
        .to_owned()
    };

    let provider_id = if let Some(p) = provider_id_arg.filter(|s| !s.is_empty()) {
        Value::String(p.to_owned())
    } else {
        let p = pick_str(&[
            tobj.and_then(|t| t.get("provider_id")),
            cobj.and_then(|c| c.get("provider_id")),
            cobj.and_then(|c| c.get("providerId")),
        ]);
        if p.is_empty() {
            Value::Null
        } else {
            Value::String(p)
        }
    };

    let ceiling = boundary
        .and_then(Value::as_object)
        .map(|b| coerce_count(b.get("maxPromptTokens")))
        .filter(|&lim| lim > micro_hot_tail_tokens)
        .unwrap_or(0);

    json!({
        "model": model,
        "providerId": provider_id,
        "ceiling": ceiling,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::rpc::{dispatch_op, RpcState};

    #[test]
    fn compact_ops_rpc_roundtrip() {
        let mut st = RpcState::new();
        let msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "build widget"}),
            json!({"role": "assistant", "content": "working on it"}),
        ];

        let init = dispatch_op(
            &mut st,
            "compact_init_context",
            &json!({
                "messages": msgs,
                "conv_id": "conv-123",
                "pfx": "[Task abc]",
                "context_limit": 200_000,
                "output_reserve": 16_000,
                "compaction_reserve": 8_000,
                "preserve_budget_ratio": 0.30,
                "max_preserve_turns": 16,
                "persist_dir_base": "/tmp/persist",
            }),
        )
        .unwrap();
        assert_eq!(init["usable"], 176_000);
        assert!(init["tokensBefore"].as_i64().unwrap() > 0);
        assert_eq!(init["currentQuery"], "build widget");

        let handoff = dispatch_op(
            &mut st,
            "compact_build_handoff",
            &json!({
                "compact_result": "### Objective\nBuild widget",
                "phase": "mid_turn",
                "summary_input": [],
                "explicit_scheduled_request_id": "req-1",
                "continuity_digest": "a".repeat(64),
            }),
        )
        .unwrap();
        assert_eq!(handoff["role"], "user");
        assert_eq!(handoff["_compactionHandoff"]["scheduledRequestId"], "req-1");

        let adopted = dispatch_op(
            &mut st,
            "compact_build_adopted_meta",
            &json!({
                "tokens_before": 100_000,
                "tokens_after": 20_000,
                "msgs_before": 40,
                "msgs_after": 8,
                "old_messages": [{"role": "user", "content": "old"}],
                "recent_messages": [{"role": "user", "content": "new"}],
                "cold_round_msgs": [],
                "retained_entries": [],
                "recent_files": ["src/app.rs"],
                "turn_diff_included": false,
                "summary_text": "### Objective\nBuild widget",
                "summary_fallback": false,
                "summary_rejected": false,
                "summary_usage": {"input_tokens": 500, "output_tokens": 200},
                "summary_duration_ms": 120,
                "handoff_phase": "mid_turn",
                "continuity_digest": "b".repeat(64),
                "conv_id": "conv-123",
                "pfx": "[Task abc]",
                "trigger": "window",
            }),
        )
        .unwrap();
        assert_eq!(adopted["resultMeta"]["compacted"], true);
        assert_eq!(adopted["resultMeta"]["tokens_before"], 100_000);

        let persist = dispatch_op(
            &mut st,
            "compact_build_persist_receipt",
            &json!({
                "trigger": "window",
                "status": "completed",
                "strategy": "selective_summary",
                "mode": "cross_turn",
                "handoff_phase": "mid_turn",
                "continuity_digest": "b".repeat(64),
                "summary_fallback": false,
                "summary_rejected": false,
                "summary_text": "### Objective\nBuild widget",
                "usage_details": {"inputTokens": 500, "outputTokens": 200, "totalTokens": 700, "cacheReadTokens": 0, "cacheWriteTokens": 0},
                "cost_details": {"costUsd": null, "knownCostUsd": null, "costBasis": "metered_api_equivalent", "calls": [], "known": false, "callCount": 0, "unknownCallCount": 0},
                "summarized_messages": 10,
                "preserved_turns": 2,
                "folded_tool_rounds": 0,
                "objective_anchored": true,
                "durable_objective_applied": false,
                "retained_user_messages": 1,
                "recent_files": ["src/app.rs"],
                "turn_diff_included": false,
                "has_economics": false,
            }),
        )
        .unwrap();
        assert_eq!(persist["receipt"]["status"], "completed");
        assert_eq!(persist["receipt"]["implementation"], "model_summary");

        let unadopted = dispatch_op(
            &mut st,
            "compact_unadopted_event_plan",
            &json!({
                "decline_reason": "payback_exceeds_horizon",
                "summary_announced": false,
                "trigger": "window",
                "task_id": "task-1234",
                "conv_id": "conv-123",
                "tokens_before": 50_000,
                "msgs_before": 20,
                "round_num": 5,
            }),
        )
        .unwrap();
        assert_eq!(
            unadopted["eventKwargs"]["archiveId"],
            "summary-failed:task-123:5"
        );
        assert_eq!(unadopted["receipt"]["status"], "failed");

        let ht = dispatch_op(
            &mut st,
            "compact_head_truncate_settlement",
            &json!({
                "adopted": true,
                "dropped_messages": 4,
                "messages": [{"role": "user", "content": "kept"}],
                "archive_id": "arch-2",
                "conv_id": "conv-123",
                "trigger": "window",
                "tokens_before": 100_000,
                "msgs_before": 20,
                "round_num": 7,
                "meta_reason": "summary_failed",
            }),
        )
        .unwrap();
        assert!(ht["eventKwargs"]["tokensAfter"].as_i64().unwrap() < 100_000);
        assert_eq!(ht["receipt"]["recovery"]["droppedMessages"], 4);

        let done = dispatch_op(
            &mut st,
            "compact_done_event_payload",
            &json!({
                "meta": {
                    "archive_id": "arch-3",
                    "trigger": "window",
                    "tokens_before": 100_000,
                    "msgs_before": 30,
                    "round_num": 9,
                },
                "conv_id": "conv-123",
                "pfx": "[Task abc]",
                "messages": [{"role": "user", "content": "hello"}],
                "receipt": persist["receipt"],
            }),
        )
        .unwrap();
        assert!(done["reductionPct"].as_f64().unwrap() > 99.0);
        assert_eq!(done["eventKwargs"]["reductionPct"], done["reductionPct"]);
    }

    #[test]
    fn manual_and_tokens_ops_rpc_roundtrip() {
        let mut st = RpcState::new();
        let raw_msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "turn 1"}),
            json!({"role": "assistant", "content": "reply 1"}),
            json!({"role": "user", "content": "turn 2"}),
            json!({"role": "assistant", "content": "reply 2"}),
        ];

        let plan = dispatch_op(
            &mut st,
            "manual_apply_plan",
            &json!({
                "summary_text": "### Objective\nDone",
                "summary_header": "## Context Compacted",
                "archive_id": "arch-m1",
                "tokens_after": 3_000,
                "ts_sec": 1_700_000_000,
                "ts_ms": 1_700_000_000_000i64,
                "retained_prefix": [raw_msgs[0].clone()],
                "reserve_raw": [raw_msgs[3].clone(), raw_msgs[4].clone()],
                "intra_folds": [],
                "stamp_stats": {
                    "tokens_before": 10_000,
                    "tokens_after": 3_000,
                    "msgs_before": 5,
                    "msgs_after": 4,
                    "folded_rounds": 0,
                },
            }),
        )
        .unwrap();
        assert_eq!(plan["messages"].as_array().unwrap().len(), 4);
        assert_eq!(plan["reductionPct"], 70.0);

        let fold = dispatch_op(
            &mut st,
            "manual_prepare_fold_context",
            &json!({
                "raw_messages": raw_msgs,
                "boundary": 3,
                "intra_folds": [],
                "context_limit": 200_000,
                "output_reserve": 16_000,
                "compaction_reserve": 8_000,
                "persist_dir_base": "/tmp/persist",
            }),
        )
        .unwrap();
        assert_eq!(fold["watermark"], 3);
        assert_eq!(fold["msgsBefore"], 5);

        let cas = dispatch_op(
            &mut st,
            "manual_cas_step_verdict",
            &json!({
                "fresh_messages": raw_msgs,
                "original_fingerprint": "fp-a",
                "fresh_fingerprint": "fp-a",
                "boundary": 3,
                "intra_folds": [],
            }),
        )
        .unwrap();
        assert_eq!(cas["action"], "proceed");

        let fin = dispatch_op(
            &mut st,
            "manual_finalize_result",
            &json!({
                "conv_id": "conv-1",
                "archive_id": "arch-m1",
                "tokens_before": 10_000,
                "tokens_after": 3_000,
                "msgs_before": 10,
                "msgs_after": 4,
                "reduction_pct": 70.0,
                "summary_text": "### Objective\nDone",
                "cur_messages": [],
                "human_steering_fp": "",
            }),
        )
        .unwrap();
        assert_eq!(fin["response"]["ok"], true);
        assert_eq!(fin["response"]["reductionPct"], 70.0);
        assert_eq!(fin["objective"], "Done");

        let fc = dispatch_op(
            &mut st,
            "tokens_should_force_compact_plan",
            &json!({
                "total_tokens": 180_000,
                "context_limit": 200_000,
                "output_reserve": 16_000,
                "compaction_reserve": 8_000,
                "summary_trigger_ratio": 0.90,
                "coordinator_working_set": 0,
                "pricing_tier_ceiling": 0,
                "conv_id": "conv-1",
                "method": "tiktoken",
            }),
        )
        .unwrap();
        assert_eq!(fc["trigger"], true);
        assert!(fc["logMessage"].as_str().unwrap().contains("TRIGGERED"));

        let meas = dispatch_op(
            &mut st,
            "tokens_finalize_measurement",
            &json!({
                "tokens": 5000,
                "local": 4500,
                "tools_local": 500,
                "method": "estimate",
                "measured_source": "local",
                "message_count": 4,
                "token_units": {"message_tokens": 4500},
            }),
        )
        .unwrap();
        assert_eq!(meas["tokens"], 5000);
        assert_eq!(meas["measurementUpdate"]["message_count"], 4);

        let route = dispatch_op(
            &mut st,
            "tokens_extract_pricing_route",
            &json!({
                "task": {"model": "claude-sonnet-4-6", "provider_id": "anthropic"},
                "boundary": {"maxPromptTokens": 200_000},
                "micro_hot_tail_tokens": 48_000,
            }),
        )
        .unwrap();
        assert_eq!(route["model"], "claude-sonnet-4-6");
        assert_eq!(route["providerId"], "anthropic");
        assert_eq!(route["ceiling"], 200_000);
    }
}
