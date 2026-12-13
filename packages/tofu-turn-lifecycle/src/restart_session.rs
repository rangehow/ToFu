//! Restart resume (`restart_resume`), session observation/control
//! (`session_control`, `session_model`), and coordinator worker helpers
//! (`coordinator_workers`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::RpcError;
use crate::text::{is_truthy, py_json_dumps, sha256_hex, strict_i64};

pub const INPUT_ACTORS: &[&str] = &["human", "critic", "virtual_user"];
pub const RESUME_OPERATIONS: &[&str] = &["continue", "checkpoint_resume"];
pub const DISPOSITIONS: &[&str] = &[
    "resumed",
    "already_continued",
    "handed_off",
    "superseded",
    "not_interrupted",
    "lost",
];
const WORKER_TERMINAL: &[&str] = &[
    "completed",
    "failed",
    "interrupted",
    "truncated",
    "superseded",
    "cancelled",
];
const HELD_DELIVERY: &[&str] = &["blocked", "failed", "preserved"];

// ── restart_resume ──────────────────────────────────────────────────────

pub fn unknown_effects_to_review(turn: &Value) -> Vec<Value> {
    let Some(effects) = turn
        .get("settlement")
        .and_then(|s| s.get("error"))
        .and_then(|e| e.get("unknownEffects"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    effects.iter().filter(|v| v.is_object()).cloned().collect()
}

pub fn describe_unknown_effects(effects: &[Value]) -> String {
    let parts: Vec<String> = effects
        .iter()
        .map(|item| {
            let tool = item
                .get("toolName")
                .map(crate::projection::value_to_py_str)
                .unwrap_or_else(|| "None".to_owned());
            let cid = item
                .get("toolCallId")
                .map(crate::projection::value_to_py_str)
                .unwrap_or_else(|| "None".to_owned());
            format!("{tool} {cid}")
        })
        .collect();
    format!(
        "the restart cut off {} with an unknown side effect; check what each changed before continuing it",
        parts.join(", ")
    )
}

pub fn lane_tail_verdict(later_turns: &[Value], interrupted_at: Option<f64>) -> Value {
    let superseding = later_turns.iter().find(|row| {
        let actor = row.get("actor").and_then(Value::as_str).unwrap_or("");
        let kind = row.get("kind").and_then(Value::as_str);
        let cause = row
            .get("settlement")
            .and_then(|s| s.get("cause"))
            .and_then(Value::as_str);
        INPUT_ACTORS.contains(&actor) && kind != Some("ingested") && cause != Some("ingested")
    });
    let accepted = superseding.and_then(|s| s.get("createdAt")).and_then(|v| {
        if v.is_boolean() {
            None
        } else {
            v.as_f64()
        }
    });
    let queued = match (superseding, interrupted_at, accepted) {
        (Some(_), Some(iat), Some(acc)) => acc < iat,
        _ => false,
    };
    json!({
        "tail": later_turns.is_empty(),
        "later": later_turns.len(),
        "supersededBy": superseding.and_then(|s| s.get("turnId")).cloned().unwrap_or(Value::Null),
        "queued": queued,
    })
}

pub fn pause_reason(previous_shutdown: &Value) -> Option<Value> {
    let obj = previous_shutdown.as_object()?;
    if obj.get("restart_storm").is_some_and(is_truthy) {
        return Some(json!({
            "guard": "restart_storm",
            "reason": "restart storm: the server is in a crash loop, so automatic resume stands down and cannot re-run paid turns into it; Continue it when the server is stable",
        }));
    }
    if obj.get("verdict").and_then(Value::as_str) == Some("clean")
        && obj.get("reason").and_then(Value::as_str) == Some("manual")
    {
        return Some(json!({
            "guard": "manual_shutdown",
            "reason": "manual shutdown: the owner stopped the server, so nothing resumes by itself",
        }));
    }
    // A second, separately named guard for a different shape: stops that were
    // asked for and never finished draining. It is deliberately worded as a
    // hang, not a crash loop — a drain timeout is a `clean` stop, and calling it
    // a crash is the lie the three-state settlement removed. Nothing is lost by
    // keeping it out of `restart_storm`: the two never share evidence (a drain
    // timeout is `clean`, which the crash gate skips by design).
    if obj.get("drain_timeout_repeat").is_some_and(is_truthy) {
        return Some(json!({
            "guard": "drain_timeout_repeat",
            "reason": "repeated unfinished stops: the engine was asked to stop and did not finish draining, over and over, so automatic resume stands down and cannot re-run paid turns into it; Continue it once a stop finishes draining again",
        }));
    }
    None
}

pub fn merge_restart_candidates(named: &[Value]) -> Vec<Value> {
    let mut recorded: HashSet<(i64, String)> = HashSet::new();
    for item in named {
        if item.get("turnId").is_some_and(is_truthy) {
            if let (Some(owner), Some(cid)) = (
                item.get("owner").and_then(strict_i64),
                item.get("conversationId").and_then(Value::as_str),
            ) {
                recorded.insert((owner, cid.to_owned()));
            }
        }
    }
    let mut order: Vec<(i64, String, Option<String>)> = Vec::new();
    let mut map: HashMap<(i64, String, Option<String>), Value> = HashMap::new();
    for item in named {
        let Some(owner) = item.get("owner").and_then(strict_i64) else {
            continue;
        };
        let Some(cid) = item.get("conversationId").and_then(Value::as_str) else {
            continue;
        };
        let tid = item
            .get("turnId")
            .filter(|v| is_truthy(v))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let pair = (owner, cid.to_owned());
        if tid.is_some() || !recorded.contains(&pair) {
            let key = (owner, cid.to_owned(), tid.clone());
            if let std::collections::hash_map::Entry::Vacant(entry) = map.entry(key.clone()) {
                let mut row = Map::new();
                row.insert("turnId".to_owned(), Value::Null);
                row.insert("attemptId".to_owned(), Value::Null);
                if let Some(obj) = item.as_object() {
                    for (k, v) in obj {
                        row.insert(k.clone(), v.clone());
                    }
                }
                order.push(key);
                entry.insert(Value::Object(row));
            }
        }
    }
    order.into_iter().filter_map(|k| map.remove(&k)).collect()
}

#[allow(clippy::too_many_arguments)]
pub fn restart_result_row(
    owner: &Value,
    conversation_id: &str,
    outcome: &str,
    reason: &str,
    disposition: Option<&str>,
    turn_id: &Value,
    attempt_id: &Value,
    operation: &Value,
    superseded_by: &Value,
) -> Value {
    let disp = disposition.unwrap_or(match outcome {
        "resumed" => "resumed",
        "superseded" => "superseded",
        _ => "lost",
    });
    json!({
        "owner": owner,
        "conversationId": conversation_id,
        "outcome": outcome,
        "reason": reason,
        "disposition": disp,
        "turnId": turn_id,
        "attemptId": attempt_id,
        "operation": operation,
        "supersededBy": superseded_by,
    })
}

pub fn reply_state(later: &[Value], input_id: &str) -> String {
    let mut after = false;
    for row in later {
        if row.get("turnId").and_then(Value::as_str) == Some(input_id) {
            after = true;
        } else if after {
            let actor = row.get("actor").and_then(Value::as_str).unwrap_or("");
            let appended = row.get("kind").and_then(Value::as_str) == Some("ingested")
                || row
                    .get("settlement")
                    .and_then(|s| s.get("cause"))
                    .and_then(Value::as_str)
                    == Some("ingested");
            if !INPUT_ACTORS.contains(&actor) && !appended {
                let status = row
                    .get("status")
                    .map(crate::projection::value_to_py_str)
                    .unwrap_or_else(|| "None".to_owned());
                return format!("; its reply is {status}");
            }
        }
    }
    String::new()
}

pub fn format_restart_summary(results: &[Value]) -> Value {
    let mut counts: HashMap<&str, i64> = DISPOSITIONS.iter().map(|&d| (d, 0)).collect();
    let mut named = Vec::with_capacity(results.len());
    for item in results {
        let disp = item
            .get("disposition")
            .and_then(Value::as_str)
            .unwrap_or("lost");
        if let Some(c) = counts.get_mut(disp) {
            *c += 1;
        }
        let cid = item
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let reason = if disp != "resumed" {
            item.get("reason").and_then(Value::as_str).unwrap_or("")
        } else {
            ""
        };
        if reason.is_empty() {
            named.push(format!("{cid}: {disp}"));
        } else {
            named.push(format!("{cid}: {disp} ({reason})"));
        }
    }
    let count_str = DISPOSITIONS
        .iter()
        .map(|&d| format!("{d}={}", counts[d]))
        .collect::<Vec<_>>()
        .join(" ");
    let lost = counts["lost"];
    let resumed = counts["resumed"];
    let message = format!(
        "[RestartResume] summary: {resumed} of {} interrupted conversation(s) resumed; {count_str}; conversations=[{}]",
        results.len(),
        named.join(", ")
    );
    json!({"warning": lost > 0, "message": message})
}

pub fn describe_conversation_state(
    turn: &Value,
    later: &[Value],
    attempt: &Value,
    since: Option<f64>,
    selected: &Value,
) -> String {
    if turn.is_null() {
        return "no Turn found".to_owned();
    }
    let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
    let settlement = turn.get("settlement").and_then(Value::as_object);
    let operation = attempt
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let created_at = attempt
        .get("createdAt")
        .and_then(|v| if v.is_boolean() { None } else { v.as_f64() })
        .unwrap_or(0.0);
    let after = since.is_some_and(|s| (created_at / 1000.0) >= s);
    let resumed = RESUME_OPERATIONS.contains(&operation) && after;
    if matches!(status, "pending" | "running") {
        if resumed {
            return format!("resumed from its checkpoint ({operation}), running");
        }
        return if after {
            "continuing in a newer Turn, running".to_owned()
        } else {
            "kept running through the restart".to_owned()
        };
    }
    let cause = settlement
        .and_then(|s| s.get("cause"))
        .and_then(Value::as_str);
    if status == "interrupted" && cause == Some("server_restart") {
        let settled_at =
            attempt
                .get("settledAt")
                .and_then(|v| if v.is_boolean() { None } else { v.as_f64() });
        let verdict = lane_tail_verdict(later, settled_at);
        if let Some(sup) = verdict.get("supersededBy").and_then(Value::as_str) {
            let how = if verdict.get("queued") == Some(&Value::Bool(true)) {
                "queued"
            } else {
                "newer"
            };
            return format!(
                "superseded by {how} input {sup}, not resumed{}",
                reply_state(later, sup)
            );
        }
        let reason = if selected.get("outcome").and_then(Value::as_str) == Some("not_resumed") {
            selected.get("reason").and_then(Value::as_str).unwrap_or("")
        } else {
            ""
        };
        return if reason.is_empty() {
            "still interrupted, not resumed".to_owned()
        } else {
            format!("still interrupted, not resumed: {reason}")
        };
    }
    if resumed {
        return format!("resumed from its checkpoint ({operation}), then {status}");
    }
    let settled = attempt
        .get("settledAt")
        .and_then(|v| if v.is_boolean() { None } else { v.as_f64() });
    if !after {
        if let (Some(st), Some(s)) = (settled, since) {
            if (st / 1000.0) < s {
                let ended = match status {
                    "completed" => "completed".to_owned(),
                    "failed" => "failed".to_owned(),
                    other => format!("was {other}"),
                };
                return format!(
                    "not interrupted by this restart: its latest work {ended} before it"
                );
            }
        }
    }
    match cause {
        Some(c) if !c.is_empty() => format!("{status} ({c})"),
        _ => turn
            .get("status")
            .map(crate::projection::value_to_py_str)
            .unwrap_or_else(|| "None".to_owned()),
    }
}

/// Evaluate pure gates for `failed_notice_resume_option` (after caller resolves `is_nonhuman_notice_turn` and human steer checks).
pub fn failed_notice_resume_precheck(turn: &Value) -> Value {
    let Some(obj) = turn.as_object() else {
        return json!({"ok": false, "reason": "no Turn was supplied"});
    };
    let status = obj.get("status").and_then(Value::as_str);
    if status != Some("failed") {
        let s = obj
            .get("status")
            .map(crate::projection::value_to_py_str)
            .unwrap_or_else(|| "None".to_owned());
        return json!({"ok": false, "reason": format!("this Turn is {s}, not a failed notice review")});
    }
    if !obj.get("currentAttemptId").is_some_and(is_truthy) {
        return json!({"ok": false, "reason": "this failed Turn has no Attempt to resume"});
    }
    let settlement = obj.get("settlement").and_then(Value::as_object);
    let error = settlement
        .and_then(|s| s.get("error"))
        .and_then(Value::as_object);
    let is_empty_stop = error.is_some_and(|e| {
        e.get("kind").and_then(Value::as_str) == Some("abnormal_stop")
            && e.get("raw")
                .and_then(Value::as_str)
                .is_some_and(|r| r.contains("empty_stop"))
    });
    if !is_empty_stop {
        return json!({
            "ok": false,
            "reason": "only an exhausted empty_stop review is recoverable here; other failures keep their own next action",
        });
    }
    let projection = obj.get("projection").and_then(Value::as_object);
    if projection
        .and_then(|p| p.get("content"))
        .is_some_and(is_truthy)
    {
        return json!({
            "ok": false,
            "reason": "this Turn already has an answer; it is not an unreviewed notice",
        });
    }
    if projection
        .and_then(|p| p.get("segments"))
        .and_then(Value::as_array)
        .is_some_and(|segs| {
            segs.iter()
                .any(|s| s.get("noteKind").and_then(Value::as_str) == Some("deliberate-silence"))
        })
    {
        return json!({
            "ok": false,
            "reason": "this notice was already declared reviewed; never resume it",
        });
    }
    let source = obj
        .get("parentTurn")
        .filter(|v| is_truthy(v))
        .or_else(|| obj.get("_parentNoticeTurn").filter(|v| is_truthy(v)))
        .or_else(|| obj.get("_noticeSourceTurn").filter(|v| is_truthy(v)));
    if !source
        .and_then(Value::as_object)
        .and_then(|s| s.get("turnId"))
        .is_some_and(is_truthy)
    {
        return json!({
            "ok": false,
            "reason": "the notice input Turn is required to prove nonhuman authorship",
        });
    }
    let options: Vec<&Value> = settlement
        .and_then(|s| s.get("resumeOptions"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|o| o.is_object()).collect())
        .unwrap_or_default();
    if options
        .iter()
        .any(|o| o.get("operation").and_then(Value::as_str) == Some("answer_guidance"))
    {
        return json!({
            "ok": false,
            "reason": "this Turn waits for the owner\u{2019}s answer (answer_guidance)",
        });
    }
    let chosen = options.into_iter().find(|o| {
        o.get("operation")
            .and_then(Value::as_str)
            .is_some_and(|op| RESUME_OPERATIONS.contains(&op))
    });
    match chosen {
        None => json!({
            "ok": false,
            "reason": "its settlement offers no continue/checkpoint resume; regenerate would replay completed operations",
        }),
        Some(opt) => json!({"ok": true, "option": opt}),
    }
}

// ── session_control & session_model ──────────────────────────────────

pub fn turn_view(turn: &Value) -> Value {
    let mut out = Map::new();
    if let Some(obj) = turn.as_object() {
        for key in [
            "turnId",
            "conversationId",
            "laneId",
            "actor",
            "kind",
            "status",
            "currentAttemptId",
            "projectionRevision",
            "createdAt",
            "updatedAt",
            "settlement",
        ] {
            if let Some(v) = obj.get(key) {
                out.insert(key.to_owned(), v.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn attempt_view(attempt: &Value) -> Value {
    let mut out = Map::new();
    if let Some(obj) = attempt.as_object() {
        for key in [
            "attemptId",
            "conversationId",
            "turnId",
            "taskId",
            "status",
            "operation",
            "createdAt",
            "startedAt",
            "settledAt",
            "error",
            "queueBinding",
        ] {
            if let Some(v) = obj.get(key) {
                out.insert(key.to_owned(), v.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn validate_window_cursor(arguments: &Value) -> Result<(String, Option<i64>), RpcError> {
    let lane_val = arguments.get("lane_id");
    let lane = match lane_val {
        None => "main".to_owned(),
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 128 => s.clone(),
        _ => return Err(RpcError::value("lane_id must be a Turn laneId")),
    };
    let before = match arguments.get("before_ordinal") {
        None | Some(Value::Null) => None,
        Some(v) => match strict_i64(v) {
            Some(n) if n >= 0 => Some(n),
            _ => {
                return Err(RpcError::value(
                    "before_ordinal must be a window.next_before_ordinal value",
                ));
            }
        },
    };
    Ok((lane, before))
}

#[allow(clippy::too_many_arguments)]
pub fn session_control_command_id(
    owner: i64,
    coord_id: &str,
    binding_revision: &Value,
    key: &str,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    action: &str,
    expected: &Value,
    resume_anchor: &Value,
    follow_up_extra: Option<(&str, &Value)>,
) -> String {
    let mut arr = vec![
        Value::from(owner),
        Value::String(coord_id.to_owned()),
        binding_revision.clone(),
        Value::String(key.to_owned()),
        Value::String(conversation_id.to_owned()),
        Value::String(turn_id.to_owned()),
        Value::String(attempt_id.to_owned()),
        Value::String(action.to_owned()),
        expected.clone(),
        resume_anchor.clone(),
    ];
    if let Some((instr, atts)) = follow_up_extra {
        arr.push(Value::String(instr.to_owned()));
        arr.push(if atts.is_null() {
            Value::Array(Vec::new())
        } else {
            atts.clone()
        });
    }
    let raw = py_json_dumps(&Value::Array(arr), true, true, false);
    format!("session-control:{}", sha256_hex(raw.as_bytes()))
}

pub fn held_resume_option(
    turn: &Value,
    lead_hold_cause: &str,
) -> Result<(String, Value), RpcError> {
    let settlement = turn.get("settlement").and_then(Value::as_object);
    let cause = settlement
        .and_then(|s| s.get("cause"))
        .and_then(Value::as_str);
    let status = turn.get("status").and_then(Value::as_str);
    if status != Some("interrupted") || cause != Some(lead_hold_cause) {
        let status_s = turn
            .get("status")
            .map(crate::projection::value_to_py_str)
            .unwrap_or_else(|| "None".to_owned());
        let cause_s = cause.filter(|s| !s.is_empty()).unwrap_or("no cause");
        return Err(RpcError::value(format!(
            "resume continues a Worker a lead held; this Turn is {status_s} ({cause_s}). Use the operation its settlement.resumeOptions offers instead"
        )));
    }
    let options: Vec<&Value> = settlement
        .and_then(|s| s.get("resumeOptions"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|o| o.is_object()).collect())
        .unwrap_or_default();
    for &op in RESUME_OPERATIONS {
        for opt in &options {
            if opt.get("operation").and_then(Value::as_str) == Some(op) {
                return Ok((
                    op.to_owned(),
                    opt.get("anchor").cloned().unwrap_or(Value::Null),
                ));
            }
        }
    }
    Err(RpcError::value(
        "This held Turn offers no continue or checkpoint_resume; follow_up gives it a new instruction instead",
    ))
}

pub fn validate_session_model_request(arguments: &Value) -> Result<Value, RpcError> {
    for name in ["conversation_id", "reason", "idempotency_key"] {
        let ok = arguments
            .get(name)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !ok {
            return Err(RpcError::value(format!("{name} is required")));
        }
    }
    let model_val = arguments.get("model");
    let model = match model_val {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if !s.trim().is_empty() && s.trim().chars().count() <= 256 => {
            Value::String(s.trim().to_owned())
        }
        _ => {
            return Err(RpcError::value(
                "model must be a model id of 1–256 characters, or null to clear the session override",
            ));
        }
    };
    let reason = arguments
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    if reason.chars().count() > 2048 {
        return Err(RpcError::value("reason exceeds 2048 characters"));
    }
    Ok(json!({
        "conversation_id": arguments["conversation_id"],
        "model": model,
        "reason": reason,
    }))
}

// ── coordinator_workers ─────────────────────────────────────────────────

pub fn worker_phase(row: &Value) -> &'static str {
    let status = row.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "cancelled" {
        return "cancelled";
    }
    if status == "held" {
        return "on_hold";
    }
    if !WORKER_TERMINAL.contains(&status) {
        return "running";
    }
    if status != "completed" {
        return "ended";
    }
    if row.get("publication_requested").is_some_and(is_truthy) {
        if row.get("canonical_delivery").is_some_and(is_truthy) {
            return "delivered";
        }
        let dstatus = row
            .get("delivery")
            .and_then(|d| d.get("status"))
            .and_then(Value::as_str);
        if dstatus == Some("closed") {
            return "reviewed";
        }
        return if dstatus.is_some_and(|s| HELD_DELIVERY.contains(&s)) {
            "held"
        } else {
            "delivering"
        };
    }
    if row.get("review").is_some_and(|v| !v.is_null()) {
        "reviewed"
    } else {
        "needs_review"
    }
}

pub fn worker_settlement_key(row: &Value) -> Value {
    json!([
        worker_phase(row),
        row.get("task_id").cloned().unwrap_or(Value::Null),
        row.get("attempt_id").cloned().unwrap_or(Value::Null),
        row.get("delivery")
            .and_then(|d| d.get("status"))
            .cloned()
            .unwrap_or(Value::Null),
    ])
}

pub fn own_workers_filter(
    candidates: &[Value],
    scope: &Value,
    tenant_id: &Value,
    origin_attempt_id: Option<&str>,
) -> Vec<Value> {
    let coord_id = scope.get("conversation_id");
    let bind_rev = scope.get("binding_revision");
    candidates
        .iter()
        .filter(|row| {
            let req = row.get("request");
            let grant = row.get("grant");
            req.and_then(|r| r.get("coordinatorId")) == coord_id
                && grant.and_then(|g| g.get("bindingRevision")) == bind_rev
                && grant.and_then(|g| g.get("tenant")) == Some(tenant_id)
                && origin_attempt_id.is_none_or(|oaid| {
                    req.and_then(|r| r.get("delegation"))
                        .and_then(|d| d.get("attemptId"))
                        .and_then(Value::as_str)
                        == Some(oaid)
                })
                && req
                    .and_then(|r| r.get("profile"))
                    .and_then(|p| p.get("mode"))
                    .and_then(Value::as_str)
                    != Some("coordinator")
        })
        .cloned()
        .collect()
}

pub fn delegation_key(origin_attempt_id: &str, idempotency_key: &str) -> String {
    let raw = py_json_dumps(
        &json!([origin_attempt_id, idempotency_key]),
        false,
        true,
        true,
    );
    sha256_hex(raw.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_tail_verdict_ignores_ingested_turns() {
        let later = vec![
            json!({"turnId": "t2", "actor": "human", "kind": "ingested", "createdAt": 100}),
            json!({"turnId": "t3", "actor": "assistant", "kind": "reply", "createdAt": 200}),
        ];
        let v = lane_tail_verdict(&later, Some(150.0));
        assert_eq!(v["supersededBy"], Value::Null);
        assert_eq!(v["later"], 2);
    }

    #[test]
    fn worker_phase_covers_delivery_and_review() {
        assert_eq!(
            worker_phase(
                &json!({"status": "completed", "publication_requested": true, "canonical_delivery": false, "delivery": {"status": "blocked"}})
            ),
            "held"
        );
        assert_eq!(
            worker_phase(
                &json!({"status": "completed", "publication_requested": false, "review": null})
            ),
            "needs_review"
        );
    }
}
