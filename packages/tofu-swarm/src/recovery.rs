//! Restart checkpoint safety, interrupted tool-round settlement, continuation
//! chain policy, recovered result projection, workspace execution context
//! validation, delivery dependency calculation, and delivery hint filtering.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::snapshot::{checkpoint_outcome, last_assistant_text};

const RESTART_REASONS: &[&str] = &[
    "server_restart",
    "server_shutdown",
    "process_restart",
    "process_killed",
    "manual_restart",
    "boot_recovery",
];

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Refuse a checkpoint whose transcript cannot show what was in flight
/// (matches `lib/swarm/restart_recovery.py:checkpoint_recovery_error`).
pub fn checkpoint_recovery_error(agent: &Value) -> &'static str {
    let Some(obj) = agent.as_object() else {
        return "restart_checkpoint_invalid";
    };
    let messages_val = obj.get("messages");
    let messages: Vec<&Value> = match messages_val {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.iter().collect(),
        _ => return "restart_checkpoint_invalid",
    };
    let rounds_nonzero = obj
        .get("rounds_used")
        .map(|v| match v {
            Value::Null | Value::Bool(false) => false,
            Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
            _ => true,
        })
        .unwrap_or(false);
    if messages.is_empty() && rounds_nonzero {
        return "restart_checkpoint_invalid";
    }

    let mut pending: HashSet<String> = HashSet::new();
    let mut last_calls_nonempty = false;

    for message in &messages {
        let Some(m) = message.as_object() else {
            return "restart_checkpoint_invalid";
        };
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant" {
            if !pending.is_empty() {
                return "restart_checkpoint_invalid";
            }
            let calls: Vec<&Value> = match m.get("tool_calls") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => arr.iter().collect(),
                _ => return "restart_checkpoint_invalid",
            };
            let mut seen: HashSet<String> = HashSet::new();
            for call in &calls {
                let call_id = call
                    .as_object()
                    .and_then(|c| c.get("id"))
                    .and_then(Value::as_str);
                let Some(cid) = call_id else {
                    return "restart_checkpoint_invalid";
                };
                if cid.is_empty() || !seen.insert(cid.to_owned()) {
                    return "restart_checkpoint_invalid";
                }
                pending.insert(cid.to_owned());
            }
            last_calls_nonempty = !calls.is_empty();
        } else if role == "tool" {
            let Some(cid) = m.get("tool_call_id").and_then(Value::as_str) else {
                return "restart_checkpoint_invalid";
            };
            if !pending.remove(cid) {
                return "restart_checkpoint_invalid";
            }
        }
    }

    let phase = obj
        .get("result")
        .and_then(Value::as_object)
        .and_then(|r| r.get("checkpoint_phase"))
        .and_then(Value::as_str);
    if phase == Some("tools_in_flight") && !last_calls_nonempty {
        return "restart_checkpoint_invalid";
    }
    ""
}

/// Return the calls of a valid checkpoint's open tool round, else empty vec.
pub fn interrupted_tool_calls(agent: &Value) -> Vec<Value> {
    let Some(messages) = agent.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let last = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"));
    let Some(last_idx) = last else {
        return Vec::new();
    };
    let calls: Vec<Value> = messages[last_idx]
        .get("tool_calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if calls.is_empty() {
        return Vec::new();
    }
    let answered: HashSet<&str> = messages[last_idx + 1..]
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .filter_map(|m| m.get("tool_call_id").and_then(Value::as_str))
        .collect();
    let in_flight = agent
        .get("result")
        .and_then(Value::as_object)
        .and_then(|r| r.get("checkpoint_phase"))
        .and_then(Value::as_str)
        == Some("tools_in_flight");
    let has_unanswered = calls.iter().any(|c| {
        c.get("id")
            .and_then(Value::as_str)
            .map(|id| !answered.contains(id))
            .unwrap_or(true)
    });
    if !(in_flight || has_unanswered) {
        return Vec::new();
    }
    calls
}

/// Close an open tool round for resume without re-running any call
/// (matches `lib/swarm/restart_recovery.py:settle_interrupted_tool_round`).
pub fn settle_interrupted_tool_round(agent: &Value) -> Option<Vec<Value>> {
    let calls = interrupted_tool_calls(agent);
    if calls.is_empty() {
        return None;
    }
    let reason = agent
        .get("result")
        .and_then(Value::as_object)
        .and_then(|r| r.get("recovery_reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let (cause, attribution) = match reason {
        "server_shutdown" => (
            "A server restart",
            "Any abort shown in this round came from that restart, not from a user decision.",
        ),
        "parent_stop" => ("A Stop", "The user has since chosen to continue this run."),
        _ => (
            "A server restart or crash",
            "Any abort shown in this round came from that interruption, not from a user decision.",
        ),
    };
    let recorded_notice = format!(
        "[Tofu recovery notice: {cause} stopped this agent while this tool round \
was open. Tofu did not run this call again. {attribution} If the result \
above is complete, it stands. If it shows an abort, interruption, timeout \
or missing output, the call may not have run, or may have run partially \
or completely: check the actual state before relying on it or repeating it.]"
    );
    let missing_notice = format!(
        "[Tofu recovery notice: {cause} stopped this agent before the result of \
this call was recorded. Tofu did not run it again. The call may not have \
run, or may have run partially or completely: check the actual state \
before relying on it or repeating it.]"
    );

    let messages = agent.get("messages").and_then(Value::as_array)?;
    let last_idx = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))?;

    let tail = &messages[last_idx + 1..];
    let mut results: HashMap<String, Value> = HashMap::new();
    for msg in tail {
        if msg.get("role").and_then(Value::as_str) == Some("tool") {
            if let Some(cid) = msg.get("tool_call_id").and_then(Value::as_str) {
                results.insert(cid.to_owned(), msg.clone());
            }
        }
    }

    let mut settled: Vec<Value> = messages[..=last_idx].to_vec();
    for call in &calls {
        let cid = call.get("id").and_then(Value::as_str).unwrap_or("");
        if let Some(mut msg) = results.remove(cid) {
            if let Some(m_obj) = msg.as_object_mut() {
                let updated_content = match m_obj.get("content") {
                    Some(Value::Array(arr)) => {
                        let mut next = arr.clone();
                        next.push(json!({"type": "text", "text": recorded_notice}));
                        Value::Array(next)
                    }
                    None | Some(Value::Null) => Value::String(recorded_notice.clone()),
                    Some(Value::String(s)) if s.is_empty() => {
                        Value::String(recorded_notice.clone())
                    }
                    Some(Value::String(s)) => Value::String(format!("{s}\n\n{recorded_notice}")),
                    Some(other) => Value::String(format!("{other}\n\n{recorded_notice}")),
                };
                m_obj.insert("content".to_owned(), updated_content);
            }
            settled.push(msg);
        } else {
            settled.push(json!({
                "role": "tool",
                "tool_call_id": cid,
                "content": missing_notice,
            }));
        }
    }
    for msg in tail {
        if msg.get("role").and_then(Value::as_str) != Some("tool") {
            settled.push(msg.clone());
        }
    }
    Some(settled)
}

/// Evaluate `restart_recovery.py:restart_source_attempt` pure rules given fetched
/// `source` attempt and `receipt`.
pub fn check_restart_source_attempt(
    sess: &Value,
    source: &Value,
    receipt: &Value,
    user_id: i64,
    allow_manual_stop: bool,
) -> bool {
    let config = sess.get("config").and_then(Value::as_object);
    let parent = config
        .and_then(|c| c.get("parent_cfg"))
        .and_then(Value::as_object);
    let (Some(cfg), Some(par)) = (config, parent) else {
        return false;
    };
    let status = sess.get("status").and_then(Value::as_str).unwrap_or("");
    let status_ok = if allow_manual_stop {
        status == "running" || status == "terminated"
    } else {
        status == "running"
    };
    let turn_id = par
        .get("_swarmParentTurnId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let attempt_id = par
        .get("_swarmParentAttemptId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if cfg.get("user_id").and_then(Value::as_i64) != Some(user_id)
        || !status_ok
        || turn_id.is_empty()
        || attempt_id.is_empty()
    {
        return false;
    }
    let task_id = par
        .get("_swarmParentTaskId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| sess.get("task_id").and_then(Value::as_str))
        .unwrap_or("");

    if source.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || source.get("taskId").and_then(Value::as_str) != Some(task_id)
    {
        return false;
    }
    let Some(rec) = receipt.as_object() else {
        return false;
    };
    if rec.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
        || rec.get("taskId").and_then(Value::as_str) != Some(task_id)
        || rec.get("status") != source.get("status")
    {
        return false;
    }

    let failed = par
        .get("_swarmRecoveryFailedAttempt")
        .and_then(Value::as_object);
    let has_failed = failed.map(|m| !m.is_empty()).unwrap_or(false);
    let src_status = source.get("status").and_then(Value::as_str).unwrap_or("");
    let cause = rec.get("cause").and_then(Value::as_str).unwrap_or("");

    if allow_manual_stop
        && !has_failed
        && cause == "user_abort"
        && matches!(src_status, "interrupted" | "cancelled")
    {
        return true;
    }
    if !has_failed
        && status == "running"
        && src_status == "interrupted"
        && RESTART_REASONS.contains(&cause)
    {
        return true;
    }
    if (allow_manual_stop || status == "running") && src_status == "failed" && !cause.is_empty() {
        let expected_failed = json!({"attemptId": attempt_id, "taskId": task_id});
        if par.get("_swarmRecoveryFailedAttempt") == Some(&expected_failed) {
            return true;
        }
    }
    false
}

/// Deterministic command ID for `integration/_autocontinue.py:_continuation_command_id`.
pub fn continuation_command_id(specs: &[(String, bool)], source_id: &str) -> String {
    if specs.iter().any(|(_, req)| !*req) {
        let mut required_ids: Vec<&str> = specs
            .iter()
            .filter(|(_, req)| *req)
            .map(|(id, _)| id.as_str())
            .collect();
        required_ids.sort();
        let digest = &sha256_hex(required_ids.join("\0").as_bytes())[..16];
        format!("swarm-autocontinue:{source_id}:required:{digest}")
    } else {
        format!("swarm-autocontinue:{source_id}")
    }
}

/// Evaluate the durable auto-continue chain gate (`integration/_autocontinue.py:_durable_chain_allows`).
///
/// Expects each turn in `turns` to already carry resolved `_isHumanInitiator: bool`,
/// `_hasRecoveryBlocker: bool` (pre-evaluated from `automatic_recovery_blocker` and
/// `known_external_blocker`).
pub fn durable_chain_allows(
    turns: &[Value],
    command_id: &str,
    failure: bool,
    live_parent_turn_id: Option<&str>,
) -> bool {
    let human_index = turns.iter().rposition(|t| {
        t.get("actor").and_then(Value::as_str) == Some("human")
            && t.get("_isHumanInitiator").and_then(Value::as_bool) == Some(true)
    });
    let Some(h_idx) = human_index else {
        return false;
    };
    let chain = &turns[h_idx + 1..];
    if chain.iter().any(|t| {
        matches!(
            t.get("status").and_then(Value::as_str),
            Some("cancelled" | "aborted" | "interrupted")
        )
    }) {
        return false;
    }
    if let Some(last) = turns.last() {
        let last_status = last.get("status").and_then(Value::as_str).unwrap_or("");
        if last_status == "pending" || last_status == "running" {
            let live_ok = live_parent_turn_id
                .map(|lpid| {
                    !lpid.is_empty()
                        && last.get("turnId").and_then(Value::as_str) == Some(lpid)
                        && last_status == "running"
                })
                .unwrap_or(false);
            if !live_ok {
                return false;
            }
        }
    }

    for parent in chain.iter().rev() {
        if parent.get("actor").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let projection = parent.get("projection").and_then(Value::as_object);
        let settlement = parent.get("settlement").and_then(Value::as_object);
        let error = settlement
            .and_then(|s| s.get("error"))
            .filter(|v| !v.is_null())
            .or_else(|| {
                projection
                    .and_then(|p| p.get("error"))
                    .filter(|v| !v.is_null())
            });
        if error
            .and_then(Value::as_object)
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            == Some("task_start_failed")
        {
            continue;
        }
        if parent.get("_hasRecoveryBlocker").and_then(Value::as_bool) == Some(true) {
            return false;
        }
        break;
    }

    let mut paired_outputs: HashMap<String, &Value> = HashMap::new();
    for row in chain {
        if row.get("kind").and_then(Value::as_str) == Some("swarm_autocontinue_reply") {
            if let Some(pid) = row.get("parentTurnId").and_then(Value::as_str) {
                paired_outputs.entry(pid.to_owned()).or_insert(row);
            }
        }
    }

    let mut receipts: Vec<&Map<String, Value>> = Vec::new();
    for turn in chain {
        if turn.get("kind").and_then(Value::as_str) != Some("swarm_autocontinue_input") {
            continue;
        }
        let tid = turn.get("turnId").and_then(Value::as_str).unwrap_or("");
        if let Some(output) = paired_outputs.get(tid) {
            let err_code = output
                .get("projection")
                .and_then(Value::as_object)
                .and_then(|p| p.get("error"))
                .and_then(Value::as_object)
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str);
            if err_code == Some("task_start_failed") {
                continue;
            }
        }
        if let Some(proj) = turn.get("projection").and_then(Value::as_object) {
            receipts.push(proj);
        }
    }

    if receipts
        .iter()
        .any(|r| r.get("_swarmAutoContinueCommandId").and_then(Value::as_str) == Some(command_id))
    {
        return false;
    }
    if !failure {
        return true;
    }
    !receipts.iter().any(|r| {
        r.get("_swarmFailureRecovery")
            .map(|v| match v {
                Value::Bool(b) => *b,
                Value::Null => false,
                _ => true,
            })
            .unwrap_or(true)
    })
}

/// Build the virtual-user input projection for an auto-continue turn.
pub fn build_autocontinue_input_projection(
    statuses: &[String],
    command_id: &str,
    now_ms: i64,
) -> Value {
    let failure = statuses.iter().any(|s| s == "failed");
    let completed = statuses.iter().filter(|s| *s == "completed").count();
    let failed = statuses.iter().filter(|s| *s == "failed").count();
    let cancelled = statuses
        .iter()
        .filter(|s| *s == "cancelled" || *s == "aborted")
        .count();
    let unknown = statuses
        .len()
        .saturating_sub(completed + failed + cancelled);

    let mut content = format!(
        "Settled swarm updates: {completed} completed, {failed} failed, \
{cancelled} cancelled; {unknown} unknown. Cancelled or unknown work is not successful."
    );
    if failure {
        content.push_str(
            " Use this single bounded diagnostic/recovery/closure turn to \
inspect failure evidence, integrate any actual successes, and \
either take a justified corrective action or report the blocker \
and stop. Never blindly repeat failed work or retry cancelled \
work. Further failure recovery requires human authorization.",
        );
    } else {
        content.push_str(" Integrate the completed results and report remaining blockers.");
    }

    json!({
        "content": content,
        "thinking": "",
        "segments": [],
        "toolRounds": [],
        "timestamp": now_ms,
        "_swarmAutoContinue": true,
        "_swarmAutoContinueCommandId": command_id,
        "_swarmFailureRecovery": failure,
    })
}

/// Project one recovered checkpoint + optional disk log (`integration/_recovery.py:recover_agent_result`).
pub fn project_recovered_agent_result(
    agent_id: &str,
    source_task_id: &str,
    checkpoint: Option<&Value>,
    log_text: Option<&str>,
) -> Option<Value> {
    let has_cp = checkpoint
        .map(|v| v.as_object().map(|m| !m.is_empty()).unwrap_or(false))
        .unwrap_or(false);
    if !has_cp && log_text.is_none() {
        return None;
    }
    let cp = checkpoint.cloned().unwrap_or_else(|| json!({}));
    let result = cp.get("result").and_then(Value::as_object);
    let outcome = checkpoint_outcome(&cp);
    let answer = result
        .and_then(|r| r.get("final_answer"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut note = "Recovered evidence, not a live worker. Only an explicit \
error-free completed checkpoint establishes success; \
partial_output is not a verified final answer."
        .to_owned();
    if outcome == "unknown" {
        note.push_str(
            " No terminal outcome is verified. The worker may be awaiting \
restart recovery; do not infer success or automatically duplicate it.",
        );
    }

    let persisted_status = cp
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");

    let mut payload = json!({
        "status": "ok",
        "found": true,
        "agent_id": agent_id,
        "swarm_run_id": source_task_id,
        "agent_status": outcome,
        "source": if has_cp { "persisted" } else { "disk" },
        "recovered": true,
        "persisted_status": persisted_status,
        "final_answer": if outcome == "completed" { answer } else { "" },
        "note": note,
    });
    let obj = payload.as_object_mut().unwrap();

    if outcome != "completed" && !answer.is_empty() {
        obj.insert(
            "partial_output".to_owned(),
            Value::String(answer.to_owned()),
        );
    } else if let Some(lt) = log_text.filter(|s| !s.trim().is_empty()) {
        obj.insert("partial_output".to_owned(), Value::String(lt.to_owned()));
    } else if answer.is_empty() {
        if let Some(msgs) = cp.get("messages").and_then(Value::as_array) {
            let partial = last_assistant_text(msgs);
            if !partial.is_empty() {
                obj.insert("partial_output".to_owned(), Value::String(partial));
            }
        }
    }

    if let Some(role) = cp
        .get("role")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        obj.insert("role".to_owned(), Value::String(role.to_owned()));
    }
    if let Some(err) = result
        .and_then(|r| r.get("error_message"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        obj.insert("error".to_owned(), Value::String(err.to_owned()));
    }
    if outcome == "completed" {
        if let Some(ce) = result
            .and_then(|r| r.get("contract_error"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            obj.insert("contract_error".to_owned(), Value::String(ce.to_owned()));
        }
    }

    Some(payload)
}

/// Project one durable run result record (`integration/_recovery.py:recover_run_result`).
pub fn project_recovered_run_result(record: &Value, agent_id: &str, swarm_run_id: &str) -> Value {
    let rec = record.as_object();
    let result = rec.and_then(|r| r.get("result")).and_then(Value::as_object);
    let synthetic = json!({
        "status": rec.and_then(|r| r.get("status")).cloned().unwrap_or(Value::Null),
        "result": rec.and_then(|r| r.get("result")).cloned().unwrap_or_else(|| json!({})),
    });
    let outcome = checkpoint_outcome(&synthetic);
    let answer = result
        .and_then(|r| r.get("final_answer"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let persisted_status = rec
        .and_then(|r| r.get("status"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");

    let mut note = "Durable run result; its swarm session ended or was replaced \
by a later wave, so no worker is live. Only an explicit \
error-free completed outcome establishes success; \
partial_output is not a verified final answer."
        .to_owned();
    if outcome == "unknown" {
        note.push_str(
            " No terminal outcome was recorded for this agent; \
do not infer success or automatically duplicate it.",
        );
    }

    let mut payload = json!({
        "status": "ok",
        "found": true,
        "agent_id": agent_id,
        "swarm_run_id": swarm_run_id,
        "agent_status": outcome,
        "source": "run_record",
        "recovered": true,
        "persisted_status": persisted_status,
        "final_answer": if outcome == "completed" { answer } else { "" },
        "note": note,
    });
    let obj = payload.as_object_mut().unwrap();

    if outcome != "completed" && !answer.is_empty() {
        obj.insert(
            "partial_output".to_owned(),
            Value::String(answer.to_owned()),
        );
    }
    if let Some(r) = rec {
        for field in ["role", "objective"] {
            if let Some(s) = r
                .get(field)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                obj.insert(field.to_owned(), Value::String(s.to_owned()));
            }
        }
        if let Some(ts) = r
            .get("recordedAtMs")
            .filter(|v| !v.is_boolean() && v.is_i64())
        {
            obj.insert("recorded_at_ms".to_owned(), ts.clone());
        }
    }
    if let Some(res) = result {
        if let Some(err) = res
            .get("error_message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            obj.insert("error".to_owned(), Value::String(err.to_owned()));
        }
        if outcome == "completed" {
            if let Some(ce) = res
                .get("contract_error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                obj.insert("contract_error".to_owned(), Value::String(ce.to_owned()));
            }
        }
        for (dst, src) in [
            ("elapsed", "elapsed_seconds"),
            ("tokens", "total_tokens"),
            ("tool_calls", "tool_calls_made"),
            ("rounds", "rounds_used"),
        ] {
            if let Some(v) = res.get(src) {
                if !v.is_boolean() && v.is_number() {
                    obj.insert(dst.to_owned(), v.clone());
                }
            }
        }
    }

    payload
}

/// Validate durable `workspace_execution_context` snapshot (`integration/_rehydrate.py:_restore_execution_context`).
pub fn validate_workspace_execution_context(
    config: &Value,
    checkout_mismatch: bool,
) -> Result<Value, String> {
    let Some(cfg) = config.as_object() else {
        return Err("Invalid durable swarm parent config".to_owned());
    };
    let parent_cfg = match cfg.get("parent_cfg") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        _ => return Err("Invalid durable swarm parent config".to_owned()),
    };
    let snapshot = cfg.get("workspace_execution_context");
    let canonical = parent_cfg
        .get("canonicalProjectPath")
        .or_else(|| parent_cfg.get("_canonicalProjectPath"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let project_path = cfg.get("project_path").and_then(Value::as_str);
    let isolated = cfg
        .get("workspace_isolated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || canonical.map(|c| Some(c) != project_path).unwrap_or(false);

    if snapshot.is_none() || snapshot == Some(&Value::Null) {
        let has_canonical_paths = parent_cfg
            .get("canonicalProjectPaths")
            .or_else(|| parent_cfg.get("_canonicalProjectPaths"))
            .map(|v| match v {
                Value::Null | Value::Bool(false) => false,
                Value::Array(a) => !a.is_empty(),
                Value::Object(m) => !m.is_empty(),
                Value::String(s) => !s.is_empty(),
                _ => true,
            })
            .unwrap_or(false);
        if isolated || has_canonical_paths || checkout_mismatch {
            return Err("Isolated swarm has no durable execution policy".to_owned());
        }
        return Ok(json!({}));
    }

    let Some(snap_obj) = snapshot.and_then(Value::as_object) else {
        return Err("Invalid durable workspace execution snapshot".to_owned());
    };
    let snap_keys: HashSet<&str> = snap_obj.keys().map(String::as_str).collect();
    let expected_snap: HashSet<&str> =
        HashSet::from(["schema", "_workspaceExecution", "_workspaceRootPolicy"]);
    if snap_obj.get("schema").and_then(Value::as_i64) != Some(1) || snap_keys != expected_snap {
        return Err("Invalid durable workspace execution snapshot".to_owned());
    }

    let Some(execution) = snap_obj
        .get("_workspaceExecution")
        .and_then(Value::as_object)
    else {
        return Err("Invalid durable workspace repositories".to_owned());
    };
    let Some(repos) = execution.get("repositories").and_then(Value::as_array) else {
        return Err("Invalid durable workspace repositories".to_owned());
    };
    if execution.len() != 1 || repos.is_empty() {
        return Err("Invalid durable workspace repositories".to_owned());
    }
    for row in repos {
        let Some(r) = row.as_object() else {
            return Err("Invalid durable workspace repository identity".to_owned());
        };
        if r.len() != 2 || !r.contains_key("canonicalRoot") || !r.contains_key("workspacePath") {
            return Err("Invalid durable workspace repository identity".to_owned());
        }
        let Some(cr) = r.get("canonicalRoot").and_then(Value::as_str) else {
            return Err("Invalid durable workspace repository identity".to_owned());
        };
        let Some(wp) = r.get("workspacePath").and_then(Value::as_str) else {
            return Err("Invalid durable workspace repository identity".to_owned());
        };
        if !Path::new(cr).is_absolute() || !Path::new(wp).is_absolute() || cr == wp {
            return Err("Invalid durable workspace repository identity".to_owned());
        }
    }

    let Some(policy) = snap_obj
        .get("_workspaceRootPolicy")
        .and_then(Value::as_object)
    else {
        return Err("Invalid durable workspace root policy".to_owned());
    };
    let Some(primary_path) = policy.get("primaryPath").and_then(Value::as_str) else {
        return Err("Invalid durable workspace root policy".to_owned());
    };
    let Some(roots) = policy.get("roots").and_then(Value::as_object) else {
        return Err("Invalid durable workspace root policy".to_owned());
    };
    if policy.len() != 2 || !Path::new(primary_path).is_absolute() || roots.is_empty() {
        return Err("Invalid durable workspace root policy".to_owned());
    }

    let mut paths: HashSet<&str> = HashSet::new();
    for (name, state) in roots {
        let Some(st) = state.as_object() else {
            return Err("Invalid durable workspace root state".to_owned());
        };
        let Some(p) = st.get("path").and_then(Value::as_str) else {
            return Err("Invalid durable workspace root state".to_owned());
        };
        let access = st.get("access").and_then(Value::as_str);
        if name.is_empty() || !Path::new(p).is_absolute() || !matches!(access, Some("ro" | "rw")) {
            return Err("Invalid durable workspace root state".to_owned());
        }
        paths.insert(p);
    }

    let all_wp_in_paths = repos.iter().all(|row| {
        row.get("workspacePath")
            .and_then(Value::as_str)
            .map(|p| paths.contains(p))
            .unwrap_or(false)
    });
    let any_cr_in_paths = repos.iter().any(|row| {
        row.get("canonicalRoot")
            .and_then(Value::as_str)
            .map(|p| paths.contains(p))
            .unwrap_or(false)
    });
    if !paths.contains(primary_path) || !all_wp_in_paths || any_cr_in_paths {
        return Err("Durable workspace roots do not match execution identity".to_owned());
    }

    Ok(json!({
        "_workspaceExecution": snap_obj["_workspaceExecution"],
        "_workspaceRootPolicy": snap_obj["_workspaceRootPolicy"],
    }))
}

/// Compute unresolved delivery dependencies for `turn_handoff.py:prepare_swarm_turn_end`.
pub fn compute_delivery_dependencies(
    status_map: &Map<String, Value>,
    unread_ids: &HashSet<String>,
    is_terminated: bool,
    swarm_key: &str,
    autocontinue_enabled: bool,
) -> Option<Value> {
    let mut dependencies: Vec<Value> = Vec::new();
    for (agent_id, info_val) in status_map {
        let Some(info) = info_val.as_object() else {
            continue;
        };
        if info.get("required_for_completion").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let child_status = info
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        let running = matches!(child_status, "pending" | "running" | "retrying" | "stalled")
            && !is_terminated;
        let unavailable = child_status == "unknown";
        if running || unread_ids.contains(agent_id) || unavailable {
            let state = if running {
                "running"
            } else if unavailable {
                "unavailable"
            } else {
                "awaiting_integration"
            };
            dependencies.push(json!({
                "id": agent_id,
                "role": info.get("role").and_then(Value::as_str).unwrap_or(""),
                "status": child_status,
                "state": state,
            }));
        }
    }
    if dependencies.is_empty() {
        return None;
    }
    let total = dependencies.len();
    let head: Vec<Value> = dependencies.into_iter().take(8).collect();
    Some(json!({
        "kind": "swarm",
        "swarmKey": swarm_key,
        "autoResume": autocontinue_enabled,
        "agents": head,
        "totalAgents": total,
    }))
}

/// Filter delivery hints matching current writer (`delivery.py:current_result_hints`).
pub fn filter_delivery_hints(
    items: &[Value],
    expected_run_id: Option<&str>,
    expected_epoch: i64,
) -> Vec<Value> {
    items
        .iter()
        .filter(|item| {
            let item_run = item
                .get("swarm_run_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if item_run.is_empty() {
                let item_epoch = item
                    .get("checkpoint_writer_epoch")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                return expected_run_id.is_none() || item_epoch == expected_epoch;
            }
            let Some(exp_run) = expected_run_id else {
                return false;
            };
            let item_epoch = item
                .get("checkpoint_writer_epoch")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            item_run == exp_run && item_epoch == expected_epoch
        })
        .cloned()
        .collect()
}

/// Validate one turn page for `restart_recovery.py:_read_authority_turns`.
#[allow(clippy::too_many_arguments)]
pub fn validate_authority_turn_page(
    page: &Value,
    lane_id: &str,
    sequence: i64,
    request_limit: usize,
    before: Option<i64>,
    last_ordinal: Option<i64>,
    after_ordinal: Option<i64>,
    limit: Option<usize>,
    existing_count: usize,
    continuation: bool,
) -> Value {
    let Some(p_obj) = page.as_object() else {
        return json!({"ok": false, "error_code": "database_protocol_error", "message": "Invalid swarm recovery page"});
    };
    let rows = p_obj.get("turns").and_then(Value::as_array);
    let seq_val = p_obj.get("syncSequence");
    let has_more_val = p_obj.get("hasMore");
    let seq_ok = seq_val
        .and_then(Value::as_i64)
        .map(|s| !seq_val.unwrap().is_boolean() && s == sequence)
        .unwrap_or(false);
    let has_more = match has_more_val {
        Some(Value::Bool(b)) => *b,
        _ => {
            return json!({"ok": false, "error_code": "database_protocol_error", "message": "Invalid swarm recovery page"});
        }
    };
    let Some(rows) = rows else {
        return json!({"ok": false, "error_code": "database_protocol_error", "message": "Invalid swarm recovery page"});
    };
    if rows.len() > request_limit || !seq_ok {
        return json!({"ok": false, "error_code": "database_protocol_error", "message": "Invalid swarm recovery page"});
    }

    let mut cur_last = last_ordinal;
    let mut accepted_indices: Vec<usize> = Vec::new();
    let mut stopped_early = false;

    for (rev_offset, row) in rows.iter().rev().enumerate() {
        let orig_idx = rows.len() - 1 - rev_offset;
        let Some(r_obj) = row.as_object() else {
            return json!({"ok": false, "error_code": "database_protocol_error", "message": "Invalid swarm recovery Turn order"});
        };
        let ord_val = r_obj.get("ordinal");
        let ord = match ord_val {
            Some(v) if !v.is_boolean() => v.as_i64(),
            _ => None,
        };
        let Some(ordinal) = ord.filter(|&o| o >= 0) else {
            return json!({"ok": false, "error_code": "database_protocol_error", "message": "Invalid swarm recovery Turn order"});
        };
        let status_ok = r_obj
            .get("status")
            .and_then(Value::as_str)
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if r_obj.get("laneId").and_then(Value::as_str) != Some(lane_id)
            || !status_ok
            || before.map(|b| ordinal >= b).unwrap_or(false)
            || cur_last.map(|l| ordinal >= l).unwrap_or(false)
        {
            return json!({"ok": false, "error_code": "database_protocol_error", "message": "Invalid swarm recovery Turn order"});
        }
        if let Some(after) = after_ordinal {
            if ordinal <= after {
                stopped_early = true;
                break;
            }
        }
        cur_last = Some(ordinal);
        accepted_indices.push(orig_idx);
        if continuation
            && r_obj.get("actor").and_then(Value::as_str) == Some("human")
            && r_obj.get("_isHumanInitiator").and_then(Value::as_bool) == Some(true)
        {
            stopped_early = true;
            break;
        }
    }

    let total_count = existing_count + accepted_indices.len();
    let done = stopped_early || !has_more || limit.map(|l| total_count >= l).unwrap_or(false);
    let mut next_before = Value::Null;
    if !done {
        let cur_val = p_obj.get("nextBeforeOrdinal");
        let cur_int = cur_val.filter(|v| !v.is_boolean()).and_then(Value::as_i64);
        let first_ord = rows
            .first()
            .and_then(|r| r.get("ordinal"))
            .and_then(Value::as_i64);
        if rows.is_empty() || cur_int.is_none() || cur_int != first_ord {
            return json!({"ok": false, "error_code": "database_protocol_error", "message": "Invalid swarm recovery cursor"});
        }
        next_before = json!(cur_int.unwrap());
    }

    json!({
        "ok": true,
        "accepted_indices": accepted_indices,
        "done": done,
        "next_before": next_before,
        "rows_len": rows.len(),
    })
}

/// Evaluate `restart_recovery.py:detached_recovery_allowed` pure provenance checks.
pub fn check_detached_recovery(
    sess: &Value,
    source: &Value,
    turn: &Value,
    after_turns: Option<&Value>,
    user_id: i64,
) -> bool {
    let Some(s_obj) = sess.as_object() else {
        return false;
    };
    let cfg = s_obj.get("config").and_then(Value::as_object);
    let parent = cfg
        .and_then(|c| c.get("parent_cfg"))
        .and_then(Value::as_object);
    let turn_id = parent
        .and_then(|p| p.get("_swarmParentTurnId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let attempt_id = parent
        .and_then(|p| p.get("_swarmParentAttemptId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let conv_id = s_obj.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let task_id = parent
        .and_then(|p| p.get("_swarmParentTaskId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| s_obj.get("task_id").and_then(Value::as_str))
        .unwrap_or("");
    if cfg.and_then(|c| c.get("user_id")).and_then(Value::as_i64) != Some(user_id)
        || s_obj.get("status").and_then(Value::as_str) != Some("running")
        || conv_id.is_empty()
        || turn_id.is_empty()
        || attempt_id.is_empty()
        || task_id.is_empty()
    {
        return false;
    }
    if source.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
        || source.get("conversationId").and_then(Value::as_str) != Some(conv_id)
        || source.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || source.get("taskId").and_then(Value::as_str) != Some(task_id)
        || source.get("status").and_then(Value::as_str) != Some("completed")
    {
        return false;
    }
    let ord_val = turn.get("ordinal");
    let ord_ok = ord_val
        .map(|v| !v.is_boolean() && v.as_i64().is_some())
        .unwrap_or(false);
    if turn.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || turn.get("laneId").and_then(Value::as_str) != Some("main")
        || turn.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id)
        || turn.get("status").and_then(Value::as_str) != Some("completed")
        || turn
            .get("settlement")
            .and_then(|s| s.get("cause"))
            .and_then(Value::as_str)
            != Some("provider_finished")
        || !ord_ok
    {
        return false;
    }
    let Some(turns) = after_turns.and_then(Value::as_array) else {
        return false;
    };
    turns.iter().all(|item| {
        item.as_object()
            .and_then(|m| m.get("status"))
            .and_then(Value::as_str)
            .map(|s| matches!(s, "pending" | "running" | "completed"))
            .unwrap_or(false)
    })
}

/// Evaluate `restart_recovery.py:continue_recovery_allowed` pure lineage checks.
pub fn check_continue_recovery_stage(
    sess: &Value,
    task_meta: &Value,
    accepted: Option<&Value>,
    current: Option<&Value>,
    user_id: i64,
    allow_parent_completion: bool,
) -> Value {
    let allowed_st = |s: &str| {
        if allow_parent_completion {
            matches!(s, "pending" | "running" | "completed")
        } else {
            matches!(s, "pending" | "running")
        }
    };
    let t_cfg = task_meta.get("config").and_then(Value::as_object);
    let turn_op = t_cfg
        .and_then(|c| c.get("_turnOperation"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let t_conv = task_meta
        .get("convId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let t_tid = t_cfg
        .and_then(|c| c.get("_turnId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let t_aid = t_cfg
        .and_then(|c| c.get("_attemptId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let persisted = sess.get("config").and_then(Value::as_object);
    let parent = persisted
        .and_then(|c| c.get("parent_cfg"))
        .and_then(Value::as_object);
    if task_meta
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || !matches!(turn_op, "continue" | "checkpoint_resume")
        || persisted
            .and_then(|c| c.get("user_id"))
            .and_then(Value::as_i64)
            != Some(user_id)
        || !matches!(
            sess.get("status").and_then(Value::as_str),
            Some("running" | "terminated")
        )
        || t_conv.is_empty()
        || sess.get("conv_id").and_then(Value::as_str) != Some(t_conv)
        || t_tid.is_empty()
        || parent
            .and_then(|p| p.get("_swarmParentTurnId"))
            .and_then(Value::as_str)
            != Some(t_tid)
        || t_aid.is_empty()
        || parent
            .and_then(|p| p.get("_swarmParentAttemptId"))
            .and_then(Value::as_str)
            .map(str::is_empty)
            .unwrap_or(true)
    {
        return json!({"ok": false});
    }
    if let Some(acc) = accepted {
        let acc_op = acc.get("operation").and_then(Value::as_str).unwrap_or("");
        let acc_st = acc.get("status").and_then(Value::as_str).unwrap_or("");
        if acc.get("attemptId").and_then(Value::as_str) != Some(t_aid)
            || acc.get("conversationId").and_then(Value::as_str) != Some(t_conv)
            || acc.get("turnId").and_then(Value::as_str) != Some(t_tid)
            || acc.get("taskId") != task_meta.get("id")
            || !matches!(acc_op, "continue" | "checkpoint_resume")
            || acc_op != turn_op
            || !allowed_st(acc_st)
        {
            return json!({"ok": false});
        }
    }
    if let Some(cur) = current {
        let cur_st = cur.get("status").and_then(Value::as_str).unwrap_or("");
        let ord_ok = cur
            .get("ordinal")
            .map(|v| !v.is_boolean() && v.as_i64().is_some())
            .unwrap_or(false);
        if cur.get("turnId").and_then(Value::as_str) != Some(t_tid)
            || cur.get("laneId").and_then(Value::as_str) != Some("main")
            || cur.get("currentAttemptId").and_then(Value::as_str) != Some(t_aid)
            || !allowed_st(cur_st)
            || !ord_ok
        {
            return json!({"ok": false});
        }
        let completed_shortcut = allow_parent_completion
            && accepted
                .and_then(|a| a.get("status"))
                .and_then(Value::as_str)
                == Some("completed")
            && cur_st == "completed";
        return json!({"ok": true, "completed_shortcut": completed_shortcut});
    }
    json!({"ok": true, "completed_shortcut": false})
}

/// Check `integration/_sql_lifecycle.py:require_current_attempt` pure attempt/turn matching.
#[allow(clippy::too_many_arguments)]
pub fn check_sql_current_attempt(
    attempt: &str,
    turn_id: &str,
    task_id: &str,
    conv_id: &str,
    aborted: bool,
    allow_completion: bool,
    accepted: &Value,
    current: &Value,
) -> bool {
    if aborted {
        return false;
    }
    let state_ok = |s: &str| {
        if allow_completion {
            matches!(s, "pending" | "running" | "completed")
        } else {
            matches!(s, "pending" | "running")
        }
    };
    let acc_st = accepted.get("status").and_then(Value::as_str).unwrap_or("");
    let cur_st = current.get("status").and_then(Value::as_str).unwrap_or("");
    accepted.get("attemptId").and_then(Value::as_str) == Some(attempt)
        && accepted.get("taskId").and_then(Value::as_str) == Some(task_id)
        && accepted.get("turnId").and_then(Value::as_str) == Some(turn_id)
        && accepted.get("conversationId").and_then(Value::as_str) == Some(conv_id)
        && state_ok(acc_st)
        && state_ok(cur_st)
        && current.get("currentAttemptId").and_then(Value::as_str) == Some(attempt)
}

/// Check `integration/_sql_lifecycle.py:require_current_run` pure row/receipt validation.
pub fn check_sql_current_run(
    row: Option<&Value>,
    receipt: Option<&Value>,
    identity: &Value,
    managed: bool,
    checkpoint_writer_epoch: Option<i64>,
) -> bool {
    let Some(r_obj) = row.and_then(Value::as_object) else {
        return false;
    };
    if r_obj.get("status").and_then(Value::as_str) != Some("running") {
        return false;
    }
    if receipt.is_none() && managed {
        return false;
    }
    if let Some(rec) = receipt {
        if rec.get("identity") != Some(identity)
            || !rec.get("disposition").map(Value::is_null).unwrap_or(true)
        {
            return false;
        }
    }
    if let Some(exp_epoch) = checkpoint_writer_epoch {
        let row_epoch = r_obj
            .get("checkpoint_writer_epoch")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let rec_epoch = receipt
            .and_then(|r| r.get("checkpoint_writer_epoch"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if row_epoch != exp_epoch || rec_epoch != exp_epoch {
            return false;
        }
    }
    true
}

/// Project `integration/_sql_lifecycle.py:continue_source_snapshot`.
pub fn project_continue_source_snapshot(
    snapshot: &Value,
    receipt: &Value,
    attempt: Option<&str>,
    observed_status: Option<&str>,
) -> Value {
    if !receipt
        .get("disposition")
        .map(Value::is_null)
        .unwrap_or(true)
    {
        return json!({"action": "unchanged"});
    }
    let failed = receipt.get("activation_failed").filter(|v| v.is_object());
    if let Some(f) = failed {
        if f.get("attempt_id").and_then(Value::as_str) == attempt {
            let mut out = snapshot.as_object().cloned().unwrap_or_default();
            out.insert("status".to_owned(), json!("not_runnable"));
            return json!({"action": "replace", "snapshot": Value::Object(out)});
        }
    }
    let config = snapshot
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let parent = config
        .get("parent_cfg")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let parent_attempt = parent.get("_swarmParentAttemptId").and_then(Value::as_str);

    let (source, failed_source) = if parent_attempt == attempt && failed.is_none() {
        (
            receipt.get("continue_source").filter(|v| v.is_object()),
            receipt
                .get("continue_source_failed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    } else if failed.is_some()
        || receipt.get("worker_admitted").and_then(Value::as_bool) == Some(false)
    {
        let src = failed.or_else(|| receipt.get("continue_parent").filter(|v| v.is_object()));
        let Some(src_obj) = src else {
            return json!({"action": "unchanged"});
        };
        let Some(obs) = observed_status else {
            return json!({
                "action": "need_attempt",
                "attempt_id": src_obj.get("attempt_id").cloned().unwrap_or(Value::Null),
            });
        };
        (Some(src_obj), obs == "failed")
    } else {
        return json!({"action": "unchanged"});
    };

    let Some(src_obj) = source else {
        return json!({"action": "unchanged"});
    };
    let mut new_parent = parent;
    new_parent.insert(
        "_swarmParentTurnId".to_owned(),
        src_obj.get("turn_id").cloned().unwrap_or(Value::Null),
    );
    new_parent.insert(
        "_swarmParentAttemptId".to_owned(),
        src_obj.get("attempt_id").cloned().unwrap_or(Value::Null),
    );
    new_parent.insert(
        "_swarmParentTaskId".to_owned(),
        src_obj.get("task_id").cloned().unwrap_or(Value::Null),
    );
    if failed_source {
        new_parent.insert(
            "_swarmRecoveryFailedAttempt".to_owned(),
            json!({
                "attemptId": src_obj.get("attempt_id").cloned().unwrap_or(Value::Null),
                "taskId": src_obj.get("task_id").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    let mut new_cfg = config;
    new_cfg.insert("parent_cfg".to_owned(), Value::Object(new_parent));
    let mut out = snapshot.as_object().cloned().unwrap_or_default();
    out.insert("config".to_owned(), Value::Object(new_cfg));
    json!({"action": "replace", "snapshot": Value::Object(out)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_settles_interrupted_tool_round() {
        let agent = json!({
            "messages": [
                {"role": "user", "content": "do work"},
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "tc1", "function": {"name": "read_files"}},
                    {"id": "tc2", "function": {"name": "run_command"}}
                ]},
                {"role": "tool", "tool_call_id": "tc1", "content": "ok"}
            ],
            "result": {"checkpoint_phase": "tools_in_flight", "recovery_reason": "server_shutdown"}
        });
        assert_eq!(checkpoint_recovery_error(&agent), "");
        let settled = settle_interrupted_tool_round(&agent).unwrap();
        assert_eq!(settled.len(), 4);
        assert!(settled[2]["content"]
            .as_str()
            .unwrap()
            .contains("A server restart stopped"));
        assert!(settled[3]["content"]
            .as_str()
            .unwrap()
            .contains("before the result"));
    }

    #[test]
    fn evaluates_durable_continuation_chain() {
        let turns = vec![
            json!({"turnId": "h1", "actor": "human", "_isHumanInitiator": true, "status": "completed"}),
            json!({"turnId": "a1", "actor": "assistant", "status": "completed", "projection": {}, "_hasRecoveryBlocker": false}),
        ];
        assert!(durable_chain_allows(&turns, "cmd-1", false, None));
        assert!(durable_chain_allows(&turns, "cmd-1", true, None));
    }
}
