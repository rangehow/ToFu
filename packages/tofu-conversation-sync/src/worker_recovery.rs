//! Physical-exit evidence, recovery state machine, recovery error envelopes,
//! and worker-execution claim/settlement validation. Ported from
//! `lib/conversation_sync/worker_recovery.py` and
//! `lib/conversation_sync/worker_execution.py`.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::resume_plan::canonical_compact_json;

/// Compute the deterministic worker execution exit receipt from a validated witness.
pub fn build_exit_receipt(witness: &Value, exit_format: &str, proof: &str, unknown: bool) -> Value {
    let encoded = canonical_compact_json(witness);
    let digest = format!("{:x}", Sha256::digest(encoded.as_bytes()));
    json!({
        "format": exit_format,
        "entryDigest": digest,
        "proof": proof,
        "settlement": if unknown { "unknown" } else { "confirmed" },
    })
}

/// Check whether `metadata` carries a valid exit receipt matching `witness`.
pub fn has_exit_receipt(
    witness: &Value,
    metadata: &Value,
    exit_key: &str,
    exit_format: &str,
    allowed_proofs: &[String],
    allowed_settlements: &[String],
) -> bool {
    let Some(receipt) = metadata
        .as_object()
        .and_then(|m| m.get(exit_key))
        .and_then(Value::as_object)
    else {
        return false;
    };
    let Some(proof) = receipt.get("proof").and_then(Value::as_str) else {
        return false;
    };
    let Some(settlement) = receipt.get("settlement").and_then(Value::as_str) else {
        return false;
    };
    if !allowed_proofs.iter().any(|p| p == proof)
        || !allowed_settlements.iter().any(|s| s == settlement)
        || (proof != "joined" && settlement != "unknown")
    {
        return false;
    }
    let expected = build_exit_receipt(witness, exit_format, proof, settlement == "unknown");
    expected == Value::Object(receipt.clone())
}

/// Validate ownership and identity of a stored `task_results` record.
pub fn validate_result_record(
    record: Option<&Value>,
    owner_user_id: i64,
    task_id: &str,
    conversation_id: &str,
    attempt_id: &str,
    turn_id: &str,
) -> Result<Value, String> {
    let Some(rec) = record.and_then(Value::as_object) else {
        return Ok(json!({"value": {}, "metadata": {}, "version": 0}));
    };
    let Some(value) = rec.get("value").and_then(Value::as_object) else {
        return Err("Conversation recovery result ownership differs".to_owned());
    };
    let owner_str = owner_user_id.to_string();
    let rec_uid = match value.get("user_id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    if rec_uid != owner_str
        || value.get("task_id").and_then(Value::as_str) != Some(task_id)
        || value.get("conv_id").and_then(Value::as_str) != Some(conversation_id)
    {
        return Err("Conversation recovery result ownership differs".to_owned());
    }
    let metadata_val = match value.get("metadata") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
            .map_err(|_| "Conversation recovery result identity differs".to_owned())?,
        Some(other) => other.clone(),
    };
    let Some(metadata) = metadata_val.as_object() else {
        return Err("Conversation recovery result identity differs".to_owned());
    };
    let att_ok = metadata
        .get("attemptId")
        .is_none_or(|v| v.as_str() == Some(attempt_id));
    let turn_ok = metadata
        .get("turnId")
        .is_none_or(|v| v.as_str() == Some(turn_id));
    if !att_ok || !turn_ok {
        return Err("Conversation recovery result identity differs".to_owned());
    }
    Ok(json!({
        "value": Value::Object(value.clone()),
        "metadata": Value::Object(metadata.clone()),
        "version": rec.get("version").cloned().unwrap_or(json!(0)),
    }))
}

/// Assemble the mutated `task_results.checkpoint` value for `_save_exit`.
#[allow(clippy::too_many_arguments)]
pub fn prepare_exit_checkpoint_value(
    value: &Map<String, Value>,
    metadata: &Map<String, Value>,
    attempt: &Map<String, Value>,
    turn: &Map<String, Value>,
    witness: &Value,
    task_id: &str,
    owner_user_id: i64,
    now_ms: i64,
    proof: &str,
    unknown: bool,
    known_terminal: bool,
    cut_calls: Option<&Value>,
    exit_key: &str,
    exit_format: &str,
    strip_cache_fields: &[String],
) -> Value {
    let mut val = value.clone();
    let mut meta = metadata.clone();
    let empty_proj = Map::new();
    let proj = turn
        .get("projection")
        .and_then(Value::as_object)
        .unwrap_or(&empty_proj);
    for key in ["content", "thinking"] {
        if !val.contains_key(key) {
            let v = proj
                .get(key)
                .filter(|x| !x.is_null())
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            val.insert(key.to_owned(), v);
        }
    }
    val.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    val.insert(
        "conv_id".to_owned(),
        attempt
            .get("conversationId")
            .cloned()
            .unwrap_or(Value::Null),
    );
    val.insert("user_id".to_owned(), Value::from(owner_user_id));
    if !val.contains_key("created_at") {
        val.insert(
            "created_at".to_owned(),
            attempt.get("createdAt").cloned().unwrap_or(Value::Null),
        );
    }
    if unknown {
        let status_str = match attempt.get("status").and_then(Value::as_str).unwrap_or("") {
            "completed" | "truncated" => "done",
            "interrupted" => "aborted",
            _ => "error",
        };
        val.insert("status".to_owned(), Value::String(status_str.to_owned()));
        val.insert("completed_at".to_owned(), Value::from(now_ms));
        if !known_terminal {
            meta.insert("usageComplete".to_owned(), Value::Bool(false));
        }
        if let Some(error) = turn
            .get("settlement")
            .and_then(Value::as_object)
            .and_then(|s| s.get("error"))
            .filter(|e| !e.is_null())
        {
            let encoded = serde_json::to_string(error).unwrap_or_default();
            val.insert("error".to_owned(), Value::String(encoded));
        }
    }
    meta.insert(
        "attemptId".to_owned(),
        attempt.get("attemptId").cloned().unwrap_or(Value::Null),
    );
    meta.insert(
        "turnId".to_owned(),
        attempt.get("turnId").cloned().unwrap_or(Value::Null),
    );
    if let Some(cc) = cut_calls {
        let non_empty = cc.as_array().is_some_and(|a| !a.is_empty());
        if non_empty {
            meta.insert("restartCutCalls".to_owned(), cc.clone());
        }
    }
    meta.insert(
        exit_key.to_owned(),
        build_exit_receipt(witness, exit_format, proof, unknown),
    );
    let meta_json = serde_json::to_string(&Value::Object(meta)).unwrap_or_else(|_| "{}".to_owned());
    val.insert("metadata".to_owned(), Value::String(meta_json));
    for field in strip_cache_fields {
        val.remove(field);
    }
    Value::Object(val)
}

/// Build the recovery error envelope arguments (or direct preparation error
/// override) for `_recovery_error` in `worker_recovery.py`.
#[allow(clippy::too_many_arguments)]
pub fn build_recovery_error_spec(
    preparation_error: Option<&Map<String, Value>>,
    task_status: Option<&str>,
    task_finish_reason: Option<&str>,
    preparation_exited: bool,
    ended_unjoined: bool,
    lease_lost: bool,
    fenced_debt: bool,
    classified_calls: &[Value],
    classification_complete: bool,
) -> Value {
    let retry_policy = json!({"mode": "manual", "automatic": false});
    let code = "worker_effect_outcome_unknown";

    if preparation_exited {
        if let Some(prep_err) = preparation_error {
            let mut err = prep_err.clone();
            err.insert("retryable".to_owned(), Value::Bool(false));
            err.insert("code".to_owned(), Value::String(code.to_owned()));
            err.insert("retryPolicy".to_owned(), retry_policy);
            err.remove("cutCallsClassifiedSafe");
            let prev_hint = err.get("hint").and_then(Value::as_str).unwrap_or("");
            err.insert(
                "hint".to_owned(),
                Value::String(format!(
                    "{prev_hint}\nInspect saved preparation/provider receipts before retrying / \
                     重试前请核对已保存的准备阶段与服务商回执"
                )),
            );
            return json!({"kind": "direct", "error": Value::Object(err)});
        }
    }

    let unknown_effects: Vec<Value> = classified_calls
        .iter()
        .filter_map(Value::as_object)
        .filter(|item| item.get("decision").and_then(Value::as_str) == Some("needs_decision"))
        .map(|item| {
            json!({
                "toolName": item.get("toolName").cloned().unwrap_or(Value::Null),
                "toolCallId": item.get("toolCallId").cloned().unwrap_or(Value::Null),
                "operationId": item.get("operationId").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    if !unknown_effects.is_empty() {
        let names: String = unknown_effects
            .iter()
            .map(|item| {
                format!(
                    "{} {}",
                    item["toolName"].as_str().unwrap_or(""),
                    item["toolCallId"].as_str().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let message = if ended_unjoined {
            format!(
                "A restart or storage outage cut off calls whose side effect is unknown: \
                 {names} / 重启或存储中断切断了副作用未知的调用：{names}"
            )
        } else {
            format!(
                "Execution ended with calls whose side effect is unknown: \
                 {names} / 执行结束时有副作用未知的调用：{names}"
            )
        };
        return json!({
            "kind": "envelope",
            "errorType": "internal",
            "kwargs": {
                "context": "conversation-worker-recovery",
                "source": "conversation-worker",
                "retryable": false,
                "message": message,
                "hint": "Check what each call changed (inspect_tool_effect, or the target it writes) before continuing; Continue does not repeat it automatically / 继续前请先核对这些调用的实际效果；继续不会自动重做它们",
                "extensions": {
                    "code": code,
                    "unknownEffects": unknown_effects,
                    "cutCalls": classified_calls,
                    "retryPolicy": retry_policy,
                }
            }
        });
    }

    if classification_complete && ended_unjoined {
        return json!({"kind": "none"});
    }

    let mut extensions = Map::new();
    extensions.insert("code".to_owned(), Value::String(code.to_owned()));
    extensions.insert("retryPolicy".to_owned(), retry_policy);
    if classification_complete {
        extensions.insert("cutCallsClassifiedSafe".to_owned(), Value::Bool(true));
    }
    let message = if lease_lost {
        "Execution's worker lease ended before its result was saved; external outcome is unknown / 执行租约在结果保存前已结束，外部效果尚未确认"
    } else {
        "Execution ended with an unknown external outcome / 执行已结束，外部效果尚未确认"
    };
    let detail = if fenced_debt {
        format!(
            "Unsaved terminal result: status={} finishReason={}",
            task_status.unwrap_or("None"),
            task_finish_reason.unwrap_or("None")
        )
    } else {
        String::new()
    };

    json!({
        "kind": "envelope",
        "errorType": if lease_lost { "storage_fence" } else { "internal" },
        "kwargs": {
            "context": "conversation-worker-recovery",
            "source": "conversation-worker",
            "retryable": false,
            "message": message,
            "detail": detail,
            "hint": "Inspect saved tool and provider receipts before continuing / 请先核对已保存的工具与服务回执",
            "extensions": Value::Object(extensions),
        }
    })
}

/// Build the paused automatic-resume error envelope spec.
pub fn build_paused_resume_error_spec(guard: &str, reason: &str) -> Value {
    json!({
        "errorType": "internal",
        "kwargs": {
            "context": "conversation-worker-recovery",
            "source": "conversation-worker",
            "retryable": false,
            "severity": "warning",
            "message": format!("Automatic resume is paused: {reason} / 自动续跑已暂停：服务器重启后未自动继续本轮，可点击“继续”从检查点恢复"),
            "hint": "Continue resumes it from its checkpoint / 点击“继续”从检查点恢复",
            "extensions": {
                "code": "automatic_resume_paused",
                "automaticResume": {
                    "state": "paused",
                    "guard": guard,
                    "reason": reason,
                },
                "retryPolicy": {"mode": "manual", "automatic": false},
            }
        }
    })
}

/// Pure state-machine decision for `recover_exited_attempt`.
#[allow(clippy::too_many_arguments)]
pub fn decide_recovery_state(
    joined: bool,
    preparation_exited: bool,
    claim_replaced: bool,
    terminal_persistence_pending: bool,
    entry_state: &str,
    entry_token: i64,
    current_token: i64,
    attempt_status: &str,
    attempt_id: &str,
    turn_id: &str,
    turn_current_attempt_id: Option<&str>,
    result_status: Option<&str>,
    meta_attempt_id: Option<&str>,
    meta_turn_id: Option<&str>,
    task_shutdown_set: bool,
    task_authority_lost: bool,
    cancellation_requested: bool,
    context_shutdown_set: bool,
) -> Result<Value, String> {
    let fenced_debt = claim_replaced && !preparation_exited && terminal_persistence_pending;
    if joined && terminal_persistence_pending && !preparation_exited && !fenced_debt {
        return Err("Conversation terminal persistence is still pending".to_owned());
    }
    let released = !joined && entry_state == "alive" && current_token > entry_token;
    let proof = if joined || released {
        "joined"
    } else if entry_state == "dead" {
        "process_dead"
    } else {
        return Err("Entered conversation requires physical-exit recovery evidence".to_owned());
    };
    let known_terminal = !matches!(attempt_status, "pending" | "running")
        && matches!(
            result_status,
            Some("done" | "error" | "aborted" | "interrupted")
        )
        && meta_attempt_id == Some(attempt_id)
        && meta_turn_id == Some(turn_id);

    let needs_settlement = matches!(attempt_status, "pending" | "running");
    let stopped_by_shutdown = joined && !preparation_exited && task_shutdown_set;
    let lease_lost = joined
        && !preparation_exited
        && !stopped_by_shutdown
        && (fenced_debt || task_authority_lost);
    let ended_unjoined = proof == "process_dead" || released || stopped_by_shutdown || lease_lost;
    let restarted = ended_unjoined && !cancellation_requested;
    let stopped_after_exit = ended_unjoined && !lease_lost && cancellation_requested;
    let joined_failure = joined
        && !preparation_exited
        && !cancellation_requested
        && turn_current_attempt_id == Some(attempt_id);
    let stopping = stopped_by_shutdown || context_shutdown_set;
    let unknown = !known_terminal || proof == "process_dead" || fenced_debt;

    Ok(json!({
        "fencedDebt": fenced_debt,
        "released": released,
        "proof": proof,
        "knownTerminal": known_terminal,
        "needsSettlement": needs_settlement,
        "stoppedByShutdown": stopped_by_shutdown,
        "leaseLost": lease_lost,
        "endedUnjoined": ended_unjoined,
        "restarted": restarted,
        "stoppedAfterExit": stopped_after_exit,
        "joinedFailure": joined_failure,
        "stopping": stopping,
        "unknown": unknown,
    }))
}

/// Validate worker claim payload and accepted attempt binding (`worker_execution._accepted`).
pub fn validate_worker_accepted(
    task_kind: &str,
    task_id: &str,
    claim_payload: &Value,
    payload: &Value,
    attempt: Option<&Value>,
) -> Result<(), String> {
    if payload != claim_payload || !payload.is_object() {
        return Err("conversation payload differs from the owned claim".to_owned());
    }
    let po = payload.as_object().unwrap();
    if task_kind != "conversation-attempt"
        || po.get("contract").and_then(Value::as_str) != Some("tofu.conversation-attempt-job/v1")
    {
        return Err("unsupported conversation worker contract".to_owned());
    }
    let Some(att) = attempt.and_then(Value::as_object) else {
        return Err("conversation worker binding differs from accepted authority".to_owned());
    };
    let att_id = att.get("attemptId").and_then(Value::as_str).unwrap_or("");
    let expected_task_id = format!("conversation-attempt:{att_id}");
    let fields_match = [
        "attemptId",
        "turnId",
        "conversationId",
        "operation",
        "baseProjectionRevision",
    ]
    .iter()
    .all(|k| att.get(*k) == po.get(*k));
    if att.get("taskId").and_then(Value::as_str) != Some(task_id)
        || task_id != expected_task_id
        || !fields_match
    {
        return Err("conversation worker binding differs from accepted authority".to_owned());
    }
    Ok(())
}

/// Evaluate the settled `WorkerJobOutcome` fields for `worker_execution._settled_outcome`.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_settled_outcome_unentered(
    attempt_status: &str,
    has_execution_config_key: bool,
    has_task_or_runtime: bool,
    task_id: &str,
) -> Result<Value, String> {
    if !matches!(attempt_status, "failed" | "interrupted")
        || has_execution_config_key
        || has_task_or_runtime
    {
        return Err("Unentered conversation has inconsistent execution evidence".to_owned());
    }
    let is_interrupted = attempt_status == "interrupted";
    Ok(json!({
        "status": if is_interrupted { "cancelled" } else { "failed" },
        "resultRef": task_id,
        "error": if is_interrupted { json!({}) } else { json!({"code": "task_start_failed", "retryable": false}) },
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_settled_outcome_entered(
    attempt_status: &str,
    attempt_id: &str,
    turn_id: &str,
    result: Option<&Value>,
    exit_key: &str,
    cancellation_requested: bool,
) -> Result<Value, String> {
    let Some(res_obj) = result.and_then(Value::as_object) else {
        return Err("Conversation task result has no matching terminal receipt".to_owned());
    };
    let Some(meta) = res_obj.get("metadata").and_then(Value::as_object) else {
        // When metadata is None/absent, empty dict will fail attemptId check anyway.
        return Err("Conversation task result has no matching terminal receipt".to_owned());
    };
    let res_status = res_obj.get("status").and_then(Value::as_str).unwrap_or("");
    let status_matches = match attempt_status {
        "completed" | "truncated" => res_status == "done",
        "failed" => matches!(res_status, "error" | "done"),
        "interrupted" => matches!(res_status, "aborted" | "done" | "error" | "interrupted"),
        _ => false,
    };
    if !status_matches
        || meta.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
        || meta.get("turnId").and_then(Value::as_str) != Some(turn_id)
    {
        return Err("Conversation task result has no matching terminal receipt".to_owned());
    }
    let unknown = meta
        .get(exit_key)
        .and_then(Value::as_object)
        .and_then(|e| e.get("settlement"))
        .and_then(Value::as_str)
        == Some("unknown");
    let outcome_status = if cancellation_requested {
        "cancelled"
    } else if unknown {
        "failed"
    } else if matches!(attempt_status, "completed" | "truncated") {
        "succeeded"
    } else {
        "failed"
    };
    Ok(json!({
        "status": outcome_status,
        "resultRef": format!("conversation-attempt:{attempt_id}"),
        "error": if unknown {
            json!({"code": "worker_effect_outcome_unknown", "retryable": false})
        } else {
            json!({})
        },
        "unknown": unknown,
    }))
}

/// Extract unconfirmed cut-call candidate indices and completeness flag for
/// `worker_recovery.classify_cut_calls`.
pub fn extract_cut_call_candidates(turn: &Value, attempt_id: &str) -> Value {
    let Some(rounds) = turn
        .as_object()
        .and_then(|t| t.get("projection"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("toolRounds"))
        .and_then(Value::as_array)
    else {
        return json!({"candidates": [], "complete": false});
    };
    let mut candidates = Vec::new();
    let mut complete = true;
    for (idx, row) in rounds.iter().enumerate() {
        let Some(ro) = row.as_object() else {
            complete = false;
            continue;
        };
        let row_attempt = match ro.get("attemptId") {
            None => "",
            Some(Value::String(s)) => s.as_str(),
            Some(_) => {
                complete = false;
                continue;
            }
        };
        let effective_attempt = if row_attempt.is_empty() {
            attempt_id
        } else {
            row_attempt
        };
        if effective_attempt != attempt_id || !ro.contains_key("executionEffect") {
            continue;
        }
        let effect = ro.get("executionEffect").and_then(Value::as_object);
        let state = effect.and_then(|e| e.get("state")).and_then(Value::as_str);
        if matches!(state, Some("returned" | "not_started")) {
            continue;
        }
        if !matches!(state, Some("entered" | "unknown")) {
            complete = false;
            continue;
        }
        let eff = effect.unwrap();
        let recovery = eff.get("recovery").and_then(Value::as_str);
        let blocks_ok = match ro.get("toolModelContent") {
            None => true,
            Some(Value::Array(arr)) => arr.iter().all(Value::is_object),
            Some(_) => false,
        };
        if !matches!(recovery, Some("read_only" | "idempotent" | "reconcile")) || !blocks_ok {
            complete = false;
            continue;
        }
        let tool_name = ro
            .get("toolName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let call_id = ro
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let op_id = eff
            .get("operationId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let (Some(tn), Some(cid), Some(oid)) = (tool_name, call_id, op_id) else {
            complete = false;
            continue;
        };
        candidates.push(json!({
            "index": idx,
            "toolName": tn,
            "toolCallId": cid,
            "operationId": oid,
            "recovery": recovery.unwrap(),
        }));
    }
    json!({"candidates": candidates, "complete": complete})
}

/// Build the carrier status/abort updates and event type for `recover_exited_attempt`.
pub fn build_recovery_carrier_patch(
    state: &Map<String, Value>,
    cancellation_reason: &str,
    cancellation_detail: &str,
    restart_recovery_reason: &str,
) -> Value {
    let lease_lost = state
        .get("leaseLost")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let restarted = state
        .get("restarted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stopped_after_exit = state
        .get("stoppedAfterExit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stopping = state
        .get("stopping")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut updates = Map::new();
    updates.insert("status".to_owned(), Value::String("error".to_owned()));
    updates.insert("finishReason".to_owned(), Value::String("error".to_owned()));
    updates.insert("_executionActualsComplete".to_owned(), Value::Bool(false));
    let mut event_type = "error";

    if lease_lost && !restarted {
        updates.insert(
            "_abort_reason".to_owned(),
            Value::String("worker_lease_lost".to_owned()),
        );
    }
    if stopped_after_exit {
        updates.insert("status".to_owned(), Value::String("aborted".to_owned()));
        updates.insert("aborted".to_owned(), Value::Bool(true));
        updates.insert(
            "finishReason".to_owned(),
            Value::String("aborted".to_owned()),
        );
        if !cancellation_reason.is_empty() {
            updates.insert(
                "_abort_reason".to_owned(),
                Value::String(cancellation_reason.to_owned()),
            );
            updates.insert(
                "_abortReasonDetail".to_owned(),
                Value::String(cancellation_detail.to_owned()),
            );
        }
        event_type = "aborted";
    }
    if restarted {
        updates.insert("status".to_owned(), Value::String("aborted".to_owned()));
        updates.insert(
            "finishReason".to_owned(),
            Value::String("interrupted".to_owned()),
        );
        updates.insert(
            "_abort_reason".to_owned(),
            Value::String(if stopping {
                "server_shutdown".to_owned()
            } else {
                restart_recovery_reason.to_owned()
            }),
        );
        event_type = "aborted";
    }
    json!({
        "carrierUpdates": Value::Object(updates),
        "eventType": event_type,
        "needsPausedResumeError": restarted && !stopping,
        "requeueOrphanedSteers": !restarted,
    })
}

/// Validate a guarded `task_results.checkpoint` acknowledgement.
pub fn validate_exit_checkpoint_ack(
    result: &Value,
    expected_guard_contract: &str,
) -> Result<(), String> {
    let Some(obj) = result.as_object() else {
        return Err(
            "Conversation exit receipt acknowledgement is not a guarded checkpoint".to_owned(),
        );
    };
    if obj.get("guard_contract").and_then(Value::as_str) != Some(expected_guard_contract) {
        return Err(
            "Conversation exit receipt acknowledgement is not a guarded checkpoint".to_owned(),
        );
    }
    if obj.get("owned") != Some(&Value::Bool(true)) {
        return Err("Conversation exit receipt was disowned by its task result record".to_owned());
    }
    Ok(())
}

/// Validate preparation carrier ownership and build task updates for `retain_preparation_exit`.
pub fn plan_preparation_exit(
    witness: &Value,
    exit_format: &str,
    attempt: &Map<String, Value>,
    task_user_id: Option<&Value>,
    expected_user_id: &Value,
    task_context_ok: bool,
) -> Result<Value, String> {
    if task_user_id != Some(expected_user_id) || !task_context_ok {
        return Err("Preparation carrier belongs to another execution".to_owned());
    }
    Ok(json!({
        "convId": attempt.get("conversationId").cloned().unwrap_or(Value::Null),
        "_attemptId": attempt.get("attemptId").cloned().unwrap_or(Value::Null),
        "_turnId": attempt.get("turnId").cloned().unwrap_or(Value::Null),
        "_conversationPreparationExit": build_exit_receipt(witness, exit_format, "joined", true),
        "_terminalPersistencePending": true,
        "status": "error",
    }))
}

/// Evaluate joined/preparation/claim-replaced status and full recovery state in one pass.
pub fn evaluate_recovery_entry_and_state(req: &Map<String, Value>) -> Result<Value, String> {
    let witness = req.get("witness").unwrap_or(&Value::Null);
    let exit_format = req.get("exit_format").and_then(Value::as_str).unwrap_or("");
    let task_present = req
        .get("task_present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expected_prep_receipt = build_exit_receipt(witness, exit_format, "joined", true);
    let preparation_exited =
        task_present && req.get("task_prep_exit") == Some(&expected_prep_receipt);
    let active_zero = req.get("task_active_worker_count").and_then(Value::as_i64) == Some(0);
    let witness_claim = witness.get("claim").unwrap_or(&Value::Null);
    let task_claim = json!({
        "worker_id": req.get("task_claim_worker_id").cloned().unwrap_or(Value::Null),
        "fencing_token": req.get("task_claim_fencing_token").cloned().unwrap_or(Value::Null),
    });
    let witness_proc = witness.get("process").unwrap_or(&Value::Null);
    let current_proc = req.get("current_process_owner").unwrap_or(&Value::Null);
    let proc_matches = witness_proc.is_null() || witness_proc == current_proc;
    let joined = task_present
        && (active_zero || preparation_exited)
        && req.get("task_id") == req.get("ctx_task_id")
        && req.get("task_user_id") == req.get("ctx_owner_user_id")
        && witness_claim == &task_claim
        && proc_matches;
    let ctx_claim = json!({
        "worker_id": req.get("ctx_worker_id").cloned().unwrap_or(Value::Null),
        "fencing_token": req.get("ctx_fencing_token").cloned().unwrap_or(Value::Null),
    });
    let claim_replaced = joined && witness_claim != &ctx_claim;
    let entry_token = witness_claim
        .get("fencing_token")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let current_token = req
        .get("ctx_fencing_token")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let st = decide_recovery_state(
        joined,
        preparation_exited,
        claim_replaced,
        req.get("terminal_persistence_pending")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        req.get("entry_state").and_then(Value::as_str).unwrap_or(""),
        entry_token,
        current_token,
        req.get("attempt_status")
            .and_then(Value::as_str)
            .unwrap_or(""),
        req.get("attempt_id").and_then(Value::as_str).unwrap_or(""),
        req.get("turn_id").and_then(Value::as_str).unwrap_or(""),
        req.get("turn_current_attempt_id").and_then(Value::as_str),
        req.get("result_status").and_then(Value::as_str),
        req.get("meta_attempt_id").and_then(Value::as_str),
        req.get("meta_turn_id").and_then(Value::as_str),
        req.get("task_shutdown_set")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        req.get("task_authority_lost")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        req.get("cancellation_requested")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        req.get("context_shutdown_set")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    )?;
    let proof = st.get("proof").and_then(Value::as_str).unwrap_or("joined");
    let unknown = st.get("unknown").and_then(Value::as_bool).unwrap_or(false);
    let joined_receipt = if joined {
        build_exit_receipt(witness, exit_format, proof, unknown)
    } else {
        Value::Null
    };
    Ok(json!({
        "preparationExited": preparation_exited,
        "joined": joined,
        "claimReplaced": claim_replaced,
        "state": st,
        "joinedReceipt": joined_receipt,
    }))
}

/// Plan `worker_dispatch.dispatch_accepted_attempt`.
pub fn plan_worker_dispatch(attempt: Option<&Value>, attempt_id: &str) -> Result<Value, String> {
    let Some(att) = attempt.and_then(Value::as_object) else {
        return Ok(json!({"action": "noop"}));
    };
    if att.get("status").and_then(Value::as_str) != Some("pending") {
        return Ok(json!({"action": "noop"}));
    }
    let expected_task = format!("conversation-attempt:{attempt_id}");
    if att.get("taskId").and_then(Value::as_str) == Some(expected_task.as_str()) {
        return Ok(json!({"action": "noop"}));
    }
    if !att.get("config").is_some_and(Value::is_object) {
        return Err("Accepted attempt config must be an object".to_owned());
    }
    Ok(json!({
        "action": "dispatch",
        "turnId": att.get("turnId").cloned().unwrap_or(Value::Null),
        "conversationId": att.get("conversationId").cloned().unwrap_or(Value::Null),
    }))
}

/// Compute `abort_after_ts` for `_run_claimed_attempt`.
pub fn compute_claimed_abort_after_ts(
    attempt_dispatch_started_ms: Option<f64>,
    attempt_created_at: f64,
    goal_source_run_present: bool,
    goal_abort_after_ts: Option<f64>,
) -> f64 {
    let accepted_at = attempt_dispatch_started_ms.unwrap_or(attempt_created_at);
    let mut abort_after_ts = accepted_at / 1000.0;
    if goal_source_run_present {
        if let Some(ts) = goal_abort_after_ts.filter(|v| *v != 0.0) {
            abort_after_ts = abort_after_ts.min(ts);
        }
    }
    abort_after_ts
}

/// Build the projection + abort fields for `cancel_claimed_attempt` when unentered.
pub fn build_unentered_cancel_carrier_patch(
    projection: &Map<String, Value>,
    cancellation_reason: &str,
    cancellation_detail: &str,
) -> Value {
    let mut out = Map::new();
    for key in [
        "content",
        "thinking",
        "toolRounds",
        "segments",
        "model",
        "usage",
        "usageComplete",
    ] {
        if let Some(v) = projection.get(key) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    out.insert("status".to_owned(), Value::String("aborted".to_owned()));
    out.insert("aborted".to_owned(), Value::Bool(true));
    out.insert(
        "finishReason".to_owned(),
        Value::String("aborted".to_owned()),
    );
    if !cancellation_reason.is_empty() {
        out.insert(
            "_abort_reason".to_owned(),
            Value::String(cancellation_reason.to_owned()),
        );
        out.insert(
            "_abortReasonDetail".to_owned(),
            Value::String(cancellation_detail.to_owned()),
        );
    }
    Value::Object(out)
}

pub fn validate_unentered_cancel_receipt(
    attempt_status: &str,
    has_started_at: bool,
) -> Result<(), String> {
    if !matches!(attempt_status, "interrupted" | "failed") || has_started_at {
        return Err("Unentered cancellation has no terminal receipt".to_owned());
    }
    Ok(())
}

pub fn validate_settled_preconditions(
    attempt_status: &str,
    terminal_persistence_pending: bool,
) -> Result<(), String> {
    if !matches!(
        attempt_status,
        "completed" | "truncated" | "failed" | "interrupted"
    ) {
        return Err("Conversation invocation has no terminal Turn receipt".to_owned());
    }
    if terminal_persistence_pending {
        return Err("Conversation terminal persistence is still pending".to_owned());
    }
    Ok(())
}

/// Consolidated recovery settlement planner combining `build_recovery_error_spec`
/// and `build_recovery_carrier_patch` in a single RPC call.
pub fn plan_recovery_settlement(p: &Map<String, Value>) -> Result<Value, String> {
    let state = p
        .get("state")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing state".to_owned())?;
    let error_spec = build_recovery_error_spec(
        p.get("preparation_error").and_then(Value::as_object),
        p.get("task_status").and_then(Value::as_str),
        p.get("task_finish_reason").and_then(Value::as_str),
        p.get("preparation_exited")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        state
            .get("endedUnjoined")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        state
            .get("leaseLost")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        state
            .get("fencedDebt")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        p.get("classified_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        p.get("classification_complete")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    );
    let patch = build_recovery_carrier_patch(
        state,
        p.get("cancellation_reason")
            .and_then(Value::as_str)
            .unwrap_or(""),
        p.get("cancellation_detail")
            .and_then(Value::as_str)
            .unwrap_or(""),
        p.get("restart_recovery_reason")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    Ok(json!({
        "errorSpec": error_spec,
        "carrierUpdates": patch["carrierUpdates"],
        "eventType": patch["eventType"],
        "needsPausedResumeError": patch["needsPausedResumeError"],
        "requeueOrphanedSteers": patch["requeueOrphanedSteers"],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_receipt_matches_canonical_sha256() {
        let w = json!({"process": {"pid": 1}, "claim": {"worker_id": "w1", "fencing_token": 2}});
        let r = build_exit_receipt(&w, "tofu.worker-exit/v1", "joined", false);
        assert_eq!(r["proof"], "joined");
        assert_eq!(r["settlement"], "confirmed");
        let meta = json!({"_exit": r});
        assert!(has_exit_receipt(
            &w,
            &meta,
            "_exit",
            "tofu.worker-exit/v1",
            &["joined".into(), "process_dead".into()],
            &["confirmed".into(), "unknown".into()]
        ));
    }

    #[test]
    fn recovery_state_handles_process_dead_restart() {
        let st = decide_recovery_state(
            false,
            false,
            false,
            false,
            "dead",
            1,
            2,
            "running",
            "a1",
            "t1",
            Some("a1"),
            None,
            None,
            None,
            false,
            false,
            false,
            false,
        )
        .unwrap();
        assert_eq!(st["proof"], "process_dead");
        assert_eq!(st["endedUnjoined"], true);
        assert_eq!(st["restarted"], true);
        assert_eq!(st["unknown"], true);
        let patch =
            build_recovery_carrier_patch(st.as_object().unwrap(), "", "", "restart_recovery");
        assert_eq!(patch["eventType"], "aborted");
        assert_eq!(patch["carrierUpdates"]["_abort_reason"], "restart_recovery");
        assert_eq!(patch["needsPausedResumeError"], true);
        assert_eq!(patch["requeueOrphanedSteers"], false);
    }

    #[test]
    fn extract_cut_call_candidates_filters_and_flags_incomplete() {
        let turn = json!({
            "projection": {
                "toolRounds": [
                    {"attemptId": "a1", "toolName": "read_file", "toolCallId": "c1", "executionEffect": {"state": "returned", "recovery": "read_only", "operationId": "op0"}},
                    {"attemptId": "a1", "toolName": "write_file", "toolCallId": "c2", "executionEffect": {"state": "unknown", "recovery": "reconcile", "operationId": "op1"}}
                ]
            }
        });
        let res = extract_cut_call_candidates(&turn, "a1");
        assert_eq!(res["complete"], true);
        assert_eq!(res["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(res["candidates"][0]["operationId"], "op1");
    }

    #[test]
    fn exit_ack_dispatch_and_cancel_planners_enforce_invariants() {
        assert!(validate_exit_checkpoint_ack(
            &json!({"guard_contract": "g1", "owned": true}),
            "g1"
        )
        .is_ok());
        assert!(validate_exit_checkpoint_ack(
            &json!({"guard_contract": "g1", "owned": false}),
            "g1"
        )
        .is_err());

        let disp = plan_worker_dispatch(
            Some(&json!({"status": "pending", "taskId": "", "turnId": "t1", "conversationId": "c1", "config": {}})),
            "a1",
        )
        .unwrap();
        assert_eq!(disp["action"], "dispatch");
        let noop = plan_worker_dispatch(
            Some(&json!({"status": "pending", "taskId": "conversation-attempt:a1", "config": {}})),
            "a1",
        )
        .unwrap();
        assert_eq!(noop["action"], "noop");

        assert_eq!(
            compute_claimed_abort_after_ts(Some(100_000.0), 50_000.0, true, Some(40.0)),
            40.0
        );
        let cancel = build_unentered_cancel_carrier_patch(
            json!({"content": "hi", "extra": 1}).as_object().unwrap(),
            "user_stop",
            "clicked",
        );
        assert_eq!(cancel["content"], "hi");
        assert!(cancel.get("extra").is_none());
        assert_eq!(cancel["_abort_reason"], "user_stop");
        assert!(validate_unentered_cancel_receipt("interrupted", false).is_ok());
        assert!(validate_unentered_cancel_receipt("running", false).is_err());
        assert!(validate_settled_preconditions("completed", false).is_ok());
        assert!(validate_settled_preconditions("completed", true).is_err());

        let settled = plan_recovery_settlement(
            json!({
                "state": {
                    "endedUnjoined": true,
                    "leaseLost": false,
                    "fencedDebt": false,
                    "restarted": true,
                    "stoppedAfterExit": false,
                    "stopping": false
                },
                "preparation_exited": false,
                "classified_calls": [],
                "classification_complete": true,
                "restart_recovery_reason": "restart_recovery"
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(settled["eventType"], "aborted");
        assert_eq!(settled["needsPausedResumeError"], true);
        assert_eq!(settled["requeueOrphanedSteers"], false);
        assert_eq!(
            settled["carrierUpdates"]["_abort_reason"],
            "restart_recovery"
        );
    }
}
