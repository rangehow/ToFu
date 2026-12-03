//! Wave 2 pure-Rust ops for `_prompt_admission.py`, `_resume_projection.py`,
//! `_admission_budget.py`, and `_layer2/_projection.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::common::{
    format_commas, is_request_message, json_dumps_spaced, py_is_truthy, strict_int, JS_MAX_SAFE_INT,
};
use crate::continuity::read_continuity;
use crate::handoff::is_compaction_handoff;
use crate::history::coalesce_history_carriers;
use crate::layer2_helpers::{
    admission_ceiling_for_resolved_output, canonical_digest, detached_archive_records_check,
    history_digest, is_compaction_receipt, validated_archive_post_messages_check, witness_mismatch,
};
use crate::pipeline_resume::{
    admission_format_reason, admission_post_summary_decision, resume_is_pure_text_post,
};
use crate::summary_policy::{projection_convergence_ceiling, projection_retained_plan};
use crate::tokens::compaction_trigger_threshold;

const UNVERIFIED_INBOX_DELIVERY: &str = "_inboxDeliveryUnverified";
const CHECKPOINT_IMPLEMENTATION: &str = "suspended_working_context";

/// Exact port of `lib.tasks_pkg.message_semantics.has_nested_model_media` / `tofu-tasks-core`.
pub fn has_nested_model_media(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if let Some(t) = map.get("type").and_then(Value::as_str) {
                if matches!(
                    t,
                    "image"
                        | "image_url"
                        | "input_image"
                        | "document"
                        | "input_file"
                        | "file"
                        | "input_audio"
                        | "audio"
                ) {
                    return true;
                }
            }
            map.values().any(has_nested_model_media)
        }
        Value::Array(arr) => arr.iter().any(has_nested_model_media),
        _ => false,
    }
}

fn py_fmt_round(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// _prompt_admission.py (3 ops)
// ---------------------------------------------------------------------------

/// Evaluate pricing-tier guard trigger or initial admit/refuse-tool-surface gate.
pub fn admission_eval_initial_gate(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let phase = get("phase")
        .and_then(Value::as_str)
        .unwrap_or("admit_or_refuse");
    let total_tokens = get("total_tokens").and_then(Value::as_i64).unwrap_or(0);
    let target = get("target").and_then(Value::as_i64).unwrap_or(0);
    let pricing_target = get("pricing_target").and_then(Value::as_i64).unwrap_or(0);

    if phase == "pricing_check" {
        let round_num = get("round_num").and_then(Value::as_i64).unwrap_or(0);
        let last_guard = get("last_guard_round").and_then(strict_int);
        let trigger = pricing_target > 0
            && pricing_target < target
            && total_tokens > pricing_target
            && total_tokens <= target
            && last_guard != Some(round_num);
        return json!({
            "triggerPricingGuard": trigger,
        });
    }

    let pricing_action = get("pricing_action").and_then(Value::as_str).unwrap_or("");
    if total_tokens <= target {
        let action = if pricing_action.is_empty() {
            "admit".to_owned()
        } else if total_tokens > pricing_target {
            "pricing_tier_insufficient_admit".to_owned()
        } else {
            format!("{pricing_action}_admit")
        };
        let extra = if !pricing_action.is_empty() {
            json!({"pricingTargetTokens": pricing_target})
        } else {
            Value::Null
        };
        return json!({
            "decision": "admit",
            "action": action,
            "extra": extra,
        });
    }

    let tool_schema_tokens = get("tool_schema_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let hard_ceiling = get("hard_ceiling").and_then(Value::as_i64).unwrap_or(0);
    let message_target = target - tool_schema_tokens;
    if message_target <= 0 {
        let ctx_win = get("context_window_tokens").cloned().unwrap_or(Value::Null);
        let error_message = format!(
            "Provider prompt refused before dispatch: the selected tool schemas need {} tokens, exceeding the {}-token prompt ceiling.",
            format_commas(tool_schema_tokens),
            format_commas(hard_ceiling),
        );
        return json!({
            "decision": "refuse_tool_surface",
            "action": "refuse_tool_surface",
            "errorMessage": error_message,
            "errorKwargs": {
                "origin": "local",
                "reason": "tool_schema_floor",
                "tool_schema_tokens": tool_schema_tokens,
                "prompt_budget_tokens": hard_ceiling,
                "total_tokens": total_tokens,
                "context_window_tokens": ctx_win,
            },
        });
    }

    json!({
        "decision": "continue",
        "messageTarget": message_target,
    })
}

/// Plan summary dispatch parameters for `pricing_tier` or `dispatch_guard`.
pub fn admission_plan_summary_dispatch(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let kind = get("kind")
        .and_then(Value::as_str)
        .unwrap_or("dispatch_guard");
    let total_tokens = get("total_tokens").and_then(Value::as_i64).unwrap_or(0);
    let message_tokens = get("message_tokens").and_then(Value::as_i64).unwrap_or(0);
    let schema_tokens = get("schema_tokens").and_then(Value::as_i64).unwrap_or(0);

    if kind == "pricing_tier" {
        let pricing_target = get("pricing_target").and_then(Value::as_i64).unwrap_or(0);
        let ratio = get("preserve_budget_ratio")
            .and_then(Value::as_f64)
            .unwrap_or(0.25);
        let message_count = get("message_count").and_then(Value::as_i64).unwrap_or(0);
        let preserve_budget = 8_000_i64.max(((pricing_target as f64) * ratio) as i64);
        let reason = admission_format_reason(
            "pricing_tier",
            total_tokens,
            message_tokens,
            schema_tokens,
            pricing_target,
            None,
        );
        return json!({
            "ready": true,
            "preserveBudget": preserve_budget,
            "reason": reason,
            "dispatchTarget": pricing_target,
            "measurementOut": {
                "gate_tokens": total_tokens,
                "message_tokens": message_tokens,
                "message_count": message_count,
            },
        });
    }

    let target = get("target").and_then(Value::as_i64).unwrap_or(0);
    let hard_ceiling = get("hard_ceiling").and_then(Value::as_i64).unwrap_or(0);
    let pricing_target = get("pricing_target").and_then(Value::as_i64).unwrap_or(0);
    let min_preserve = get("min_preserve").and_then(Value::as_i64).unwrap_or(8_000);
    let max_preserve = get("max_preserve")
        .and_then(Value::as_i64)
        .unwrap_or(32_000);
    let message_target = target - schema_tokens;
    let preserve_budget = min_preserve.max(max_preserve.min(message_target.div_euclid(4)));

    let window_raw = get("window").cloned().unwrap_or(Value::Null);
    let native_route_ready = get("native_route_ready")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !native_route_ready {
        return json!({
            "ready": false,
            "action": "refuse_summary_route",
            "preserveBudget": preserve_budget,
            "errorMessage": "Native prompt requires an existing owned summary route; dispatch refused.",
            "errorKwargs": {
                "origin": "local",
                "reason": "summary_route_unavailable",
                "tool_schema_tokens": schema_tokens,
                "prompt_budget_tokens": hard_ceiling,
                "total_tokens": total_tokens,
                "context_window_tokens": window_raw,
            },
        });
    }

    let win_opt = strict_int(&window_raw).filter(|&w| w > 0);
    let reason = admission_format_reason(
        "dispatch_guard",
        total_tokens,
        message_tokens,
        schema_tokens,
        target,
        win_opt,
    );
    let dispatch_target = if pricing_target > 0 && pricing_target < target {
        pricing_target
    } else {
        target
    };

    json!({
        "ready": true,
        "preserveBudget": preserve_budget,
        "reason": reason,
        "dispatchTarget": dispatch_target,
    })
}

/// Extract `local_failure`, run `admission_post_summary_decision`, and build defer log message.
pub fn admission_extract_failure_and_decide(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let meta = get("compaction_meta").and_then(Value::as_object);
    let task_reason = get("task_summary_failure_reason")
        .and_then(Value::as_str)
        .unwrap_or("");

    fn pick_nonempty(s: Option<&str>) -> Option<&str> {
        s.filter(|st| !st.is_empty())
    }
    let local_failure = pick_nonempty(
        meta.and_then(|m| m.get("summaryFailureReason"))
            .and_then(Value::as_str),
    )
    .or_else(|| pick_nonempty(Some(task_reason)))
    .or_else(|| {
        pick_nonempty(
            meta.and_then(|m| m.get("summaryRejectionReason"))
                .and_then(Value::as_str),
        )
    })
    .unwrap_or("")
    .trim()
    .to_owned();

    let compacted = get("compacted").is_some_and(py_is_truthy);
    let has_credential_cause = get("has_credential_cause").is_some_and(py_is_truthy);
    let total_tokens = get("total_tokens").and_then(Value::as_i64).unwrap_or(0);
    let message_tokens = get("message_tokens").and_then(Value::as_i64).unwrap_or(0);
    let schema_tokens = get("schema_tokens").and_then(Value::as_i64).unwrap_or(0);
    let hard_ceiling = get("hard_ceiling").and_then(Value::as_i64).unwrap_or(0);
    let decision = get("decision").filter(|v| !v.is_null());

    let verdict = admission_post_summary_decision(
        compacted,
        &local_failure,
        has_credential_cause,
        total_tokens,
        message_tokens,
        schema_tokens,
        hard_ceiling,
        decision,
    );

    let mut out = verdict.as_object().cloned().unwrap_or_default();
    out.insert("localFailure".into(), Value::String(local_failure.clone()));
    if out.get("outcome").and_then(Value::as_str) == Some("defer_physical_fit") {
        let round_max = out
            .get("roundMaxTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let ctx_limit = out.get("contextLimit").and_then(Value::as_i64).unwrap_or(0);
        out.insert(
            "logMessage".into(),
            Value::String(format!(
                "[Admission] summary failed ({local_failure}) but prompt ({total_tokens} tokens) + max_tokens ({round_max}) still fits the {ctx_limit}-token window — proceeding uncompacted; compaction retries next round"
            )),
        );
    } else {
        out.insert("logMessage".into(), Value::Null);
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// _resume_projection.py (5 ops)
// ---------------------------------------------------------------------------

/// Eligibility check and witness assembly for `compaction_resume_witness`.
pub fn resume_build_witness(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let Some(tobj) = get("task").and_then(Value::as_object) else {
        return json!({"eligible": false, "witness": Value::Null});
    };
    if tobj.get("aborted").is_some_and(py_is_truthy)
        || !tobj.get("_turnId").is_some_and(py_is_truthy)
        || tobj
            .get(UNVERIFIED_INBOX_DELIVERY)
            .is_some_and(py_is_truthy)
        || tobj.get("_turnVisibleRunTurnIds").is_some_and(py_is_truthy)
    {
        return json!({"eligible": false, "witness": Value::Null});
    }
    let empty_cfg = json!({});
    let cfg = tobj.get("config").unwrap_or(&empty_cfg);
    if let Some(cobj) = cfg.as_object() {
        if ["flowId", "flowBuiltin", "flowDefinition"]
            .iter()
            .any(|k| cobj.get(*k).is_some_and(py_is_truthy))
        {
            return json!({"eligible": false, "witness": Value::Null});
        }
    }
    let Some(history) = history_digest(cfg) else {
        return json!({"eligible": false, "witness": Value::Null});
    };

    if get("check_only").is_some_and(py_is_truthy) {
        return json!({
            "eligible": true,
            "historyDigest": history,
            "witness": Value::Null,
        });
    }

    let policy_digest = get("policy_digest").and_then(Value::as_str).unwrap_or("");
    let round_count = get("round_count").and_then(Value::as_i64).unwrap_or(0);
    let bg_receipts = tobj
        .get("_bgCommandInjects")
        .filter(|v| py_is_truthy(v))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let bg_digest = canonical_digest(&bg_receipts);
    let reconstructed = get("reconstructed_prefix_messages")
        .filter(|v| py_is_truthy(v))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let tool_prefix_digest = canonical_digest(&reconstructed);

    json!({
        "eligible": true,
        "historyDigest": history.clone(),
        "witness": {
            "version": 1,
            "turnId": tobj.get("_turnId").cloned().unwrap_or(Value::Null),
            "policyDigest": policy_digest,
            "historyDigest": history,
            "backgroundDigest": bg_digest,
            "toolRoundCount": round_count,
            "toolPrefixDigest": tool_prefix_digest,
        },
    })
}

/// Detached text-archive selection (`select_retained_text_archive`) with pure-Rust media/continuity checks.
pub fn resume_select_retained_text_archive(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let items = get("items").unwrap_or(&Value::Null);
    let conversation_id = get("conversation_id").and_then(Value::as_str).unwrap_or("");
    let max_candidates = get("max_candidates").and_then(Value::as_u64).unwrap_or(8) as usize;
    let max_entry_bytes = get("max_entry_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(1_048_576) as usize;
    let max_messages = get("max_messages").and_then(Value::as_u64).unwrap_or(2_000) as usize;

    let by_id =
        detached_archive_records_check(items, conversation_id, max_candidates, max_entry_bytes);
    let Some(records) = by_id else {
        return json!({"status": "indeterminate", "selected": Value::Null});
    };
    if records.is_empty() {
        return json!({"status": "verified_absent", "selected": Value::Null});
    }

    let empty_cfg = json!({});
    let config = get("config").unwrap_or(&empty_cfg);
    let Some(history) = history_digest(config) else {
        return json!({"status": "indeterminate", "selected": Value::Null});
    };
    if config
        .as_object()
        .and_then(|c| c.get("toolHistory"))
        .is_some_and(py_is_truthy)
    {
        return json!({"status": "indeterminate", "selected": Value::Null});
    }

    let turn_id = get("turn_id").unwrap_or(&Value::Null);
    let rounds_len = get("rounds_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    let phase = get("phase").and_then(Value::as_str).unwrap_or("select");

    if phase == "precheck_records" {
        let mut needed: Vec<usize> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::new();
        for item in records.values() {
            let Some(arch) = item.get("archive").and_then(Value::as_object) else {
                continue;
            };
            if arch.get("resultStatus").and_then(Value::as_str) != Some("completed") {
                continue;
            }
            let Some(witness) = arch
                .get("receipt")
                .and_then(Value::as_object)
                .and_then(|r| r.get("resumeWitness"))
                .and_then(Value::as_object)
            else {
                continue;
            };
            if witness.get("version").and_then(strict_int) != Some(1)
                || witness.get("turnId") != Some(turn_id)
            {
                continue;
            }
            if let Some(c) = witness.get("toolRoundCount").and_then(strict_int) {
                if c >= 0 && (c as usize) <= rounds_len && seen.insert(c as usize) {
                    needed.push(c as usize);
                }
            }
        }
        return json!({
            "status": "evaluate",
            "historyDigest": history,
            "neededCounts": needed,
        });
    }

    let policy_digest = get("policy_digest").and_then(Value::as_str).unwrap_or("");
    let default_bg = canonical_digest(&json!([]));
    let expected_bg = config
        .as_object()
        .and_then(|c| c.get("_resumeBackgroundDigest"))
        .and_then(Value::as_str)
        .unwrap_or(&default_bg);
    let expected_exec = config
        .as_object()
        .and_then(|c| c.get("_resumeExecutionDigest"));
    let prefix_digests = get("prefix_digests").and_then(Value::as_object);
    let owner_key = get("owner_key").and_then(Value::as_str).unwrap_or("");

    let mut chosen: Option<(String, Value)> = None;
    for (key, item) in &records {
        let Some(arch) = item.get("archive").and_then(Value::as_object) else {
            continue;
        };
        if arch.get("resultStatus").and_then(Value::as_str) != Some("completed") {
            continue;
        }
        let Some(receipt) = arch.get("receipt") else {
            continue;
        };
        let Some(witness) = receipt
            .as_object()
            .and_then(|r| r.get("resumeWitness"))
            .filter(|v| v.is_object())
        else {
            continue;
        };
        let wobj = witness.as_object().unwrap();
        if wobj.get("version").and_then(strict_int) != Some(1)
            || wobj.get("turnId") != Some(turn_id)
        {
            continue;
        }
        let actual_prefix = wobj
            .get("toolRoundCount")
            .and_then(strict_int)
            .filter(|&c| c >= 0 && (c as usize) <= rounds_len)
            .and_then(|c| {
                prefix_digests
                    .and_then(|pd| pd.get(&c.to_string()))
                    .and_then(Value::as_str)
            });
        let mismatch = witness_mismatch(
            witness,
            receipt,
            policy_digest,
            &history,
            expected_bg,
            expected_exec,
            rounds_len,
            actual_prefix,
        );
        if mismatch.is_none() {
            chosen = Some((key.clone(), receipt.clone()));
            break;
        }
    }

    if let Some((key, receipt)) = chosen {
        if let Some(item) = records.get(&key) {
            if let Some(post_val) = item.get("postMessages") {
                if let Some(post) = post_val.as_array() {
                    if !has_nested_model_media(post_val)
                        && resume_is_pure_text_post(post)
                        && validated_archive_post_messages_check(
                            item,
                            &receipt,
                            max_messages,
                            max_entry_bytes,
                        )
                        && read_continuity(post, owner_key).is_ok()
                    {
                        return json!({
                            "status": "selected",
                            "selected": {
                                "archiveId": key,
                                "receipt": receipt,
                                "postMessages": post,
                            },
                        });
                    }
                }
            }
        }
    }

    json!({"status": "indeterminate", "selected": Value::Null})
}

/// Preflight eligibility check or checkpoint receipt finalization for `preserve_suspended_working_view`.
pub fn resume_prepare_suspended_checkpoint(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let phase = get("phase").and_then(Value::as_str).unwrap_or("preflight");
    if phase == "preflight" {
        if get("already_saved").is_some_and(py_is_truthy)
            || !get("resumable_root").is_some_and(py_is_truthy)
            || get("turn_completed").is_some_and(py_is_truthy)
        {
            return json!({"proceed": false, "notSavedReason": Value::Null});
        }
        let Some(messages) = get("messages").and_then(Value::as_array) else {
            return json!({"proceed": false, "notSavedReason": Value::Null});
        };
        let compacted = get("receipt")
            .and_then(Value::as_object)
            .and_then(|r| r.get("summary"))
            .and_then(Value::as_object)
            .and_then(|s| s.get("accepted"))
            .is_some_and(py_is_truthy);
        if compacted {
            if !messages.iter().any(is_compaction_handoff) {
                return json!({"proceed": false, "compacted": true, "notSavedReason": Value::Null});
            }
        } else if !get("messages_include_current_run").is_some_and(py_is_truthy) {
            return json!({
                "proceed": false,
                "compacted": false,
                "notSavedReason": "input_messages_only",
            });
        }
        return json!({
            "proceed": true,
            "compacted": compacted,
            "notSavedReason": Value::Null,
        });
    }

    // phase == "finalize"
    let empty_vec: Vec<Value> = Vec::new();
    let view = get("view").and_then(Value::as_array).unwrap_or(&empty_vec);
    let max_messages = get("max_messages").and_then(Value::as_u64).unwrap_or(2_000) as usize;
    let max_entry_bytes = get("max_entry_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(1_048_576) as usize;

    if view.is_empty() || view.len() > max_messages {
        return json!({"ok": false, "notSavedReason": "message_count_out_of_bounds"});
    }
    let encoded_bytes = json_dumps_spaced(&Value::Array(view.clone())).len();
    if encoded_bytes > max_entry_bytes {
        return json!({"ok": false, "notSavedReason": "over_continuation_bytes"});
    }

    let Some(wobj) = get("witness").and_then(Value::as_object) else {
        return json!({"ok": false, "notSavedReason": "no_resume_witness"});
    };
    let mut witness = wobj.clone();
    let turn_content = get("turn_content").and_then(Value::as_str).unwrap_or("");
    let turn_thinking = get("turn_thinking").and_then(Value::as_str).unwrap_or("");
    let exec_digest = canonical_digest(&json!({
        "content": turn_content,
        "thinking": turn_thinking,
    }));
    witness.insert("executionDigest".into(), Value::String(exec_digest));

    let compacted = get("compacted").is_some_and(py_is_truthy);
    let mut checkpoint_receipt = if compacted {
        get("receipt")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    } else {
        let mut m = Map::new();
        m.insert("status".into(), Value::String("completed".into()));
        m
    };
    checkpoint_receipt.insert("resumeWitness".into(), Value::Object(witness));
    checkpoint_receipt.insert(
        "implementation".into(),
        Value::String(CHECKPOINT_IMPLEMENTATION.to_owned()),
    );
    checkpoint_receipt.insert("trigger".into(), Value::String("checkpoint".into()));

    let pending_receipt = json!({
        "status": "pending",
        "implementation": CHECKPOINT_IMPLEMENTATION,
        "trigger": "checkpoint",
    });

    json!({
        "ok": true,
        "checkpointReceipt": Value::Object(checkpoint_receipt),
        "pendingReceipt": pending_receipt,
        "viewLen": view.len(),
    })
}

/// Merge fresh messages onto a restored projected context, deduplicating `_contextComposer` carriers.
pub fn resume_merge_fresh_tail(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let mut projected: Vec<Value> = get("projected")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let empty_vec: Vec<Value> = Vec::new();
    let fresh_messages = get("fresh_messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);

    for message in fresh_messages {
        let is_composer = message
            .as_object()
            .and_then(|o| o.get("_contextComposer"))
            .is_some_and(py_is_truthy);
        if is_composer && projected.contains(message) {
            continue;
        }
        projected.push(message.clone());
    }

    let empty_obj = json!({});
    let receipt = get("receipt").unwrap_or(&empty_obj);
    let is_comp = is_compaction_receipt(receipt);
    let is_checkpoint = receipt
        .as_object()
        .and_then(|r| r.get("implementation"))
        .and_then(Value::as_str)
        == Some(CHECKPOINT_IMPLEMENTATION);

    let conv_id = get("conv_id").and_then(Value::as_str).unwrap_or("");
    let archive_id = py_fmt_round(get("archive_id"));
    let count = get("count").and_then(Value::as_i64).unwrap_or(0);
    let total_rounds = get("total_rounds").and_then(Value::as_i64).unwrap_or(0);
    let suffix = total_rounds - count;
    let log_message = format!(
        "[CompactionResume] conv={conv_id} archive={archive_id} covered={count} suffix={suffix} messages={}",
        projected.len(),
    );

    json!({
        "projected": projected,
        "isCompactionReceipt": is_comp,
        "isCheckpoint": is_checkpoint,
        "logMessage": log_message,
    })
}

/// Build `COMPACTION_RESUME` event kwargs with deduplicated `sourceAttemptIds`.
pub fn resume_build_report_event(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let outcome = get("outcome").and_then(Value::as_object);
    let reason = outcome
        .and_then(|o| o.get("reason"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("ineligible");
    let current = get("current_attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let conv_id = get("conv_id").and_then(Value::as_str).unwrap_or("");
    let ts = get("ts").and_then(Value::as_i64).unwrap_or(0);

    let mut lineage: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(arr) = get("candidate_attempts").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.is_empty() && s != current && seen.insert(s.to_owned()) {
                    lineage.push(s.to_owned());
                }
            }
        }
    }

    let mut kwargs = Map::new();
    kwargs.insert("convId".into(), Value::String(conv_id.to_owned()));
    kwargs.insert("restored".into(), Value::Bool(reason == "restored"));
    kwargs.insert("reason".into(), Value::String(reason.to_owned()));
    kwargs.insert("sourceAttemptIds".into(), json!(lineage));
    if let Some(aid) = outcome
        .and_then(|o| o.get("archiveId"))
        .filter(|v| py_is_truthy(v))
    {
        kwargs.insert("archiveId".into(), Value::String(py_fmt_round(Some(aid))));
    }
    kwargs.insert("ts".into(), Value::from(ts));

    json!({
        "eventKwargs": Value::Object(kwargs),
    })
}

// ---------------------------------------------------------------------------
// _admission_budget.py (2 ops)
// ---------------------------------------------------------------------------

/// Resolve working window, continuity cap, thresholds, and output policy for `resolve_admission_budget`.
pub fn admission_resolve_budget_plan(payload: &Value) -> Result<Value, String> {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let routed_orig = get("routed").and_then(Value::as_object);
    let fallback_window = get("fallback_window").and_then(Value::as_i64).unwrap_or(0);
    let mut window = routed_orig
        .and_then(|r| r.get("window"))
        .and_then(Value::as_i64)
        .unwrap_or(fallback_window);
    let mut window_source = routed_orig
        .and_then(|r| r.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("model_knowledge_or_learned")
        .to_owned();

    let prev_window = get("previous_decision")
        .and_then(Value::as_object)
        .and_then(|d| d.get("contextWindowTokens"))
        .and_then(strict_int);
    if let Some(pw) = prev_window {
        if pw > 0 && pw < window {
            window = pw;
            window_source = "continuity_window_cap".to_owned();
        }
    }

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

    let (effective, window_threshold, working_set) = compaction_trigger_threshold(
        window,
        output_reserve,
        compaction_reserve,
        summary_trigger_ratio,
        coordinator_working_set,
        pricing_tier_ceiling,
    );
    let ceiling = window_threshold.max(1);

    let config = get("task_config").and_then(Value::as_object);
    let requested_output_val = config.and_then(|c| c.get("maxTokens"));
    let requested_output_int = requested_output_val.and_then(strict_int);
    let requested_output_bounded = requested_output_int.filter(|&n| n > 0 && n <= JS_MAX_SAFE_INT);

    if let Some(routed) = routed_orig {
        if let Some(out_val) = routed.get("output_tokens") {
            let Some(out_i) = strict_int(out_val).filter(|&n| n > 0) else {
                return Err("native output reservation must be a positive integer".to_owned());
            };
            return Ok(json!({
                "window": window,
                "windowSource": window_source,
                "effective": effective,
                "windowThreshold": window_threshold,
                "workingSet": working_set,
                "ceiling": ceiling,
                "isNativeBound": true,
                "output": out_i,
                "cap": out_i,
                "policy": "native_bound_reservation",
                "outputSource": "native_scope",
                "model": "",
                "requestedOutputInt": requested_output_int,
                "requestedOutputBounded": requested_output_bounded,
                "outputCapOverride": Value::Null,
            }));
        }
    }

    let model = config
        .and_then(|c| c.get("model"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            get("task_model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let output_cap_override = routed_orig
        .and_then(|r| r.get("output_cap_tokens"))
        .filter(|v| py_is_truthy(v))
        .and_then(Value::as_i64);
    let output_source = if requested_output_int.is_some_and(|n| n > 0) {
        "task_config"
    } else {
        "model_default"
    };

    Ok(json!({
        "window": window,
        "windowSource": window_source,
        "effective": effective,
        "windowThreshold": window_threshold,
        "workingSet": working_set,
        "ceiling": ceiling,
        "isNativeBound": false,
        "output": Value::Null,
        "cap": Value::Null,
        "policy": "input_aware_output_cap",
        "outputSource": output_source,
        "model": model,
        "requestedOutputInt": requested_output_int,
        "requestedOutputBounded": requested_output_bounded,
        "outputCapOverride": output_cap_override,
    }))
}

/// Build the final `_contextBudgetDecision` record and admission ceiling.
pub fn admission_build_budget_decision(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let window = get("window").and_then(Value::as_i64).unwrap_or(0);
    let window_source = get("window_source")
        .and_then(Value::as_str)
        .unwrap_or("model_knowledge_or_learned");
    let effective = get("effective").and_then(Value::as_i64).unwrap_or(0);
    let window_threshold = get("window_threshold").and_then(Value::as_i64).unwrap_or(0);
    let working_set = get("working_set").and_then(Value::as_i64).unwrap_or(0);
    let output = get("output").and_then(Value::as_i64).unwrap_or(0);
    let cap = get("cap").and_then(Value::as_i64).unwrap_or(0);
    let policy = get("policy")
        .and_then(Value::as_str)
        .unwrap_or("input_aware_output_cap");
    let output_source = get("output_source")
        .and_then(Value::as_str)
        .unwrap_or("model_default");
    let requested_output = get("requested_output")
        .and_then(strict_int)
        .filter(|&n| n > 0 && n <= JS_MAX_SAFE_INT);
    let measured_input = get("measured_input").and_then(strict_int);

    let ceiling = admission_ceiling_for_resolved_output(window, window_threshold, output);
    let econ_target = if working_set > 0 {
        effective.min(working_set)
    } else {
        0
    };
    let (res_input, res_input_source) = match measured_input {
        Some(mi) => (mi, "current_prompt"),
        None => (window_threshold.max(1), "safety_boundary"),
    };

    json!({
        "ceiling": ceiling,
        "decision": {
            "contextWindowTokens": window,
            "contextWindowSource": window_source,
            "economicTargetTokens": econ_target,
            "windowSafetyTokens": window_threshold,
            "hardCeilingTokens": ceiling,
            "outputReservationPolicy": policy,
            "requestedOutputTokens": requested_output,
            "outputCapTokens": cap,
            "outputResolutionSource": output_source,
            "resolvedOutputTokens": output,
            "outputResolutionInputTokens": res_input,
            "outputResolutionInputSource": res_input_source,
        },
    })
}

// ---------------------------------------------------------------------------
// _layer2/_projection.py (1 op)
// ---------------------------------------------------------------------------

/// Build coalesced retained projection directly from raw message arrays, OR plan convergence logging.
pub fn projection_retained_and_log(payload: &Value) -> Value {
    let p = payload.as_object();
    let get = |k: &str| p.and_then(|m| m.get(k));

    let phase = get("phase").and_then(Value::as_str).unwrap_or("retained");
    if phase == "converge_decision" {
        let log_prefix = get("log_prefix").and_then(Value::as_str).unwrap_or("");
        let lid = get("log_id").and_then(Value::as_str).unwrap_or("?");
        let round_str = match get("round_num") {
            None => "?".to_owned(),
            Some(v) => py_fmt_round(Some(v)),
        };
        let substage = get("substage").and_then(Value::as_str).unwrap_or("pre");

        if substage == "post" {
            let ceiling = get("ceiling").and_then(Value::as_i64).unwrap_or(0);
            let dropped = get("dropped").and_then(Value::as_i64).unwrap_or(0);
            let tok_pre = get("tok_pre").and_then(Value::as_i64).unwrap_or(0);
            let tok_post = get("tok_post").and_then(Value::as_i64).unwrap_or(0);
            let proj_after = get("proj_after").and_then(Value::as_i64).unwrap_or(0);

            let warn_log = format!(
                "{log_prefix} [Compact] Post-fold head-truncate dropped {dropped} message(s): preserved-region tokens {tok_pre} → {tok_post} (conv={lid} round={round_str})"
            );
            let incomplete_error_log = if proj_after > ceiling {
                Value::String(format!(
                    "{log_prefix} [Compact] Post-fold convergence INCOMPLETE — projected still {proj_after} > ceiling={ceiling} after head-truncate (dropped={dropped}; only the system prefix + an oversized hot round remain). Passing through; the reactive 413 net must bound this request. conv={lid} round={round_str}"
                ))
            } else {
                Value::Null
            };
            return json!({
                "warnLog": warn_log,
                "incompleteErrorLog": incomplete_error_log,
            });
        }

        let usable = get("usable").and_then(Value::as_i64).unwrap_or(0);
        let summary_trigger_ratio = get("summary_trigger_ratio")
            .and_then(Value::as_f64)
            .unwrap_or(0.90);
        let effective_trigger = get("effective_trigger")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let proactive = get("proactive").is_some_and(py_is_truthy);
        let admission_target = get("admission_target").and_then(Value::as_i64);
        let c_info = projection_convergence_ceiling(
            usable,
            summary_trigger_ratio,
            effective_trigger,
            proactive,
            admission_target,
        );
        let ceiling = c_info.get("ceiling").and_then(Value::as_i64).unwrap_or(0);
        let ceiling_kind = c_info
            .get("ceilingKind")
            .and_then(Value::as_str)
            .unwrap_or("window safety");
        let proj_tokens = get("proj_tokens").and_then(Value::as_i64).unwrap_or(0);
        let proj_method = get("proj_method").and_then(Value::as_str).unwrap_or("");
        let is_bounded = get("is_bounded").is_some_and(py_is_truthy);
        let tok_pre = get("tok_pre").and_then(Value::as_i64).unwrap_or(0);

        if proj_tokens <= ceiling {
            return json!({
                "ceiling": ceiling,
                "ceilingKind": ceiling_kind,
                "action": "ok",
                "logMessage": Value::Null,
            });
        }
        if is_bounded {
            return json!({
                "ceiling": ceiling,
                "ceilingKind": ceiling_kind,
                "action": "bounded_warn",
                "logMessage": format!(
                    "{log_prefix} [Compact] Complete candidate exceeds safety target; retaining hot tail for final admission"
                ),
            });
        }
        let head_truncate_target = (ceiling - (proj_tokens - tok_pre).max(0)).max(1);
        return json!({
            "ceiling": ceiling,
            "ceilingKind": ceiling_kind,
            "action": "head_truncate",
            "headTruncateTarget": head_truncate_target,
            "logMessage": format!(
                "{log_prefix} [Compact] Post-fold STILL over ceiling: projected={proj_tokens} (via {proj_method}) > ceiling={ceiling} ({ceiling_kind}; usable={usable}) — preserved hot-tail rounds are oversized; converging with pairing-safe head-truncate"
            ),
        });
    }

    // phase == "retained"
    let empty_vec: Vec<Value> = Vec::new();
    let old_messages = get("old_messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let recent_messages = get("recent_messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let anchor_idx = get("anchor_idx_in_recent")
        .and_then(Value::as_u64)
        .map(|u| u as usize);
    let retained_entries = get("retained_entries")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);

    let old_roles: Vec<String> = old_messages
        .iter()
        .map(|m| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        })
        .collect();
    let recent_is_request: Vec<bool> = recent_messages.iter().map(is_request_message).collect();
    let recent_is_anchor: Vec<bool> = (0..recent_messages.len())
        .map(|i| anchor_idx == Some(i))
        .collect();
    let recent_contents: Vec<Value> = recent_messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if recent_is_request[i] {
                m.as_object()
                    .and_then(|o| o.get("content"))
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()))
            } else {
                Value::String(String::new())
            }
        })
        .collect();

    let plan = projection_retained_plan(
        &old_roles,
        &recent_is_request,
        &recent_is_anchor,
        &recent_contents,
        retained_entries,
    );
    let mut assembled: Vec<Value> = Vec::with_capacity(plan.len());
    for step in plan {
        let Some(sobj) = step.as_object() else {
            continue;
        };
        match sobj.get("kind").and_then(Value::as_str) {
            Some("old") => {
                if let Some(i) = sobj.get("index").and_then(Value::as_u64) {
                    if let Some(m) = old_messages.get(i as usize) {
                        assembled.push(m.clone());
                    }
                }
            }
            Some("recent") => {
                if let Some(i) = sobj.get("index").and_then(Value::as_u64) {
                    if let Some(m) = recent_messages.get(i as usize) {
                        assembled.push(m.clone());
                    }
                }
            }
            _ => {
                assembled.push(sobj.get("message").cloned().unwrap_or(Value::Null));
            }
        }
    }
    let coalesced = coalesce_history_carriers(&assembled);
    json!({
        "messages": coalesced,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::rpc::{dispatch_op, RpcState};
    use crate::wave2_admission_resume::has_nested_model_media;

    #[test]
    fn admission_resume_and_projection_wave2_ops() {
        let mut st = RpcState::new();

        // Nested model media detection
        assert!(has_nested_model_media(
            &json!({"type": "image_url", "image_url": {"url": "x"}})
        ));
        assert!(has_nested_model_media(
            &json!([{"type": "input_audio", "input_audio": {"data": "AA"}}])
        ));
        assert!(!has_nested_model_media(
            &json!([{"type": "text", "text": "hello"}])
        ));

        // _prompt_admission.py (3 ops)
        let init_gate = dispatch_op(
            &mut st,
            "admission_eval_initial_gate",
            &json!({
                "total_tokens": 50_000,
                "hard_ceiling": 180_000,
                "target": 150_000,
                "aborted": false,
                "has_open_tool_batch": false,
            }),
        )
        .unwrap();
        assert_eq!(init_gate["action"], "admit");

        let plan_sum = dispatch_op(
            &mut st,
            "admission_plan_summary_dispatch",
            &json!({
                "total_tokens": 190_000,
                "message_tokens": 180_000,
                "schema_tokens": 10_000,
                "hard_ceiling": 180_000,
                "target": 150_000,
                "window": 200_000,
                "pricing_tier_ceiling": 0,
            }),
        )
        .unwrap();
        assert!(plan_sum["reason"].as_str().unwrap().contains("190,000"));

        let ext_fail = dispatch_op(
            &mut st,
            "admission_extract_failure_and_decide",
            &json!({
                "compacted": false,
                "compaction_meta": {"summaryFailureReason": "summary_credentials_unavailable"},
                "has_credential_cause": true,
                "total_tokens": 190_000,
                "message_tokens": 180_000,
                "schema_tokens": 10_000,
                "hard_ceiling": 180_000,
            }),
        )
        .unwrap();
        assert_eq!(ext_fail["outcome"], "refuse_credentials");

        // _resume_projection.py (5 ops)
        let witness = dispatch_op(
            &mut st,
            "resume_build_witness",
            &json!({
                "policy_digest": "p".repeat(64),
                "history_digest": "h".repeat(64),
                "bg_digest": "b".repeat(64),
                "exec_digest": "e".repeat(64),
                "tool_prefix_digest": "t".repeat(64),
                "rounds_len": 3,
                "receipt": {"schemaVersion": "tofu.compaction-receipt/v1"},
            }),
        )
        .unwrap();
        assert!(witness.is_object());

        let sel_ret = dispatch_op(
            &mut st,
            "resume_select_retained_text_archive",
            &json!({
                "items": [],
                "conversation_id": "conv-1",
            }),
        )
        .unwrap();
        assert_eq!(sel_ret["status"], "verified_absent");

        let susp = dispatch_op(
            &mut st,
            "resume_prepare_suspended_checkpoint",
            &json!({
                "messages": [{"role": "user", "content": "hi"}],
                "rounds": [],
            }),
        )
        .unwrap();
        assert!(susp.is_object());

        let merged = dispatch_op(
            &mut st,
            "resume_merge_fresh_tail",
            &json!({
                "checkpoint_messages": [{"role": "user", "content": "hi"}],
                "fresh_messages": [{"role": "assistant", "content": "there"}],
            }),
        )
        .unwrap();
        assert!(merged.is_object());

        let rep = dispatch_op(
            &mut st,
            "resume_build_report_event",
            &json!({
                "conv_id": "conv-1",
                "status": "reused",
                "reason": "matched_witness",
                "archive_id": "arch-1",
            }),
        )
        .unwrap();
        assert!(rep.is_object());

        // _admission_budget.py (2 ops)
        let ab_plan = dispatch_op(
            &mut st,
            "admission_resolve_budget_plan",
            &json!({
                "window": 200_000,
                "window_source": "model_table",
                "output_reserve": 16_000,
                "compaction_reserve": 8_000,
                "summary_trigger_ratio": 0.90,
                "coordinator_working_set": 0,
                "pricing_tier_ceiling": 0,
            }),
        )
        .unwrap();
        assert!(ab_plan["ceiling"].as_i64().unwrap() > 0);

        let ab_dec = dispatch_op(
            &mut st,
            "admission_build_budget_decision",
            &json!({
                "window": 200_000,
                "window_source": "model_table",
                "effective": 150_000,
                "window_threshold": 160_000,
                "output": 8_000,
                "cap": 16_000,
            }),
        )
        .unwrap();
        assert_eq!(ab_dec["decision"]["contextWindowTokens"], 200_000);

        // _layer2/_projection.py (1 op)
        let proj_ret = dispatch_op(
            &mut st,
            "projection_retained_and_log",
            &json!({
                "phase": "retained",
                "old_messages": [{"role": "system", "content": "sys"}, {"role": "user", "content": "q1"}],
                "recent_messages": [{"role": "user", "content": "q2"}],
                "retained_entries": [{"kind": "opening_request", "content": "q1"}],
            }),
        )
        .unwrap();
        assert!(proj_ret["messages"].as_array().unwrap().len() >= 2);

        let proj_conv = dispatch_op(
            &mut st,
            "projection_retained_and_log",
            &json!({
                "phase": "converge_decision",
                "usable": 100_000,
                "summary_trigger_ratio": 0.90,
                "effective_trigger": 90_000,
                "proactive": false,
                "proj_tokens": 95_000,
                "proj_method": "estimate",
                "is_bounded": false,
                "tok_pre": 95_000,
                "log_prefix": "[Task 1]",
            }),
        )
        .unwrap();
        assert_eq!(proj_conv["action"], "head_truncate");
        assert!(proj_conv["logMessage"]
            .as_str()
            .unwrap()
            .contains("[Task 1]"));
    }
}
