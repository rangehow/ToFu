//! Pure-Rust approval proofs, occurrence/step state-machine transitions,
//! repository key/decode/put preparation, and management view projections.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::automations::contract_and_conditions::{
    check_json_bounds, evaluate_condition, resolve_arguments, DEFAULT_JSON_DEPTH,
    DEFAULT_JSON_NODES, RECORD_BYTES, RECORD_DEPTH, RECORD_NODES, TRIGGER_CHAIN_LIMIT,
};
use crate::automations::definitions_and_events::{
    validate_action_contract_doc, validate_action_value,
};
use crate::error::{RpcError, RpcResult};
use crate::schema::{as_strict_i64, canonical_json_utf8, json_schema_equal, sha256_hex};

const RUNTIME_CONTRACT: &str = "tofu.automation-run/v1";
const TERMINAL_RUN_STATES: &[&str] = &["succeeded", "failed", "cancelled"];
const ACTIVE_EFFECT_STEP_STATES: &[&str] =
    &["dispatching", "waiting_agent", "reconciliation_required"];
const CANCELLABLE_PENDING_STEP_STATES: &[&str] = &["pending", "waiting_permission"];

fn entity_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,159}$").expect("valid static entity id regex")
    })
}

fn step_state_mut<'a>(
    result: &'a mut Map<String, Value>,
    step_id: &str,
) -> RpcResult<&'a mut Map<String, Value>> {
    result
        .get_mut("steps")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| RpcError::value_error("run.steps object required"))?
        .get_mut(step_id)
        .ok_or_else(|| RpcError::key_error(step_id))?
        .as_object_mut()
        .ok_or_else(|| RpcError::value_error(format!("run.steps.{step_id} must be an object")))
}

fn require_now(v: Option<&Value>) -> RpcResult<f64> {
    let Some(val) = v else {
        return Err(RpcError::automation_error(
            "invalid_timestamp",
            "Automation requires a positive finite timestamp",
            None,
        ));
    };
    if val.is_boolean() {
        return Err(RpcError::automation_error(
            "invalid_timestamp",
            "Automation requires a positive finite timestamp",
            None,
        ));
    }
    let Some(f) = val.as_f64().filter(|&x| x.is_finite() && x > 0.0) else {
        return Err(RpcError::automation_error(
            "invalid_timestamp",
            "Automation requires a positive finite timestamp",
            None,
        ));
    };
    Ok(f)
}

fn canon_digest(v: &Value) -> RpcResult<String> {
    let s = canonical_json_utf8(v).map_err(RpcError::value_error)?;
    Ok(sha256_hex(s.as_bytes()))
}

pub fn canonical_digest_op(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").unwrap_or(&Value::Null);
    let canon = canonical_json_utf8(val).map_err(RpcError::value_error)?;
    let dig = sha256_hex(canon.as_bytes());
    Ok(json!({"canonical": canon, "digest": dig}))
}

// ── Approvals (`approval`) ────────────────────────────────────────────────

fn compute_approval_request_digest(payload: &Map<String, Value>) -> RpcResult<String> {
    let mut m = payload.clone();
    m.remove("now_ms");
    canon_digest(&Value::Object(m))
}

pub fn approval_request_digest_op(payload: &Value) -> RpcResult<Value> {
    let p = payload
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("payload object required"))?;
    Ok(Value::String(compute_approval_request_digest(p)?))
}

fn validate_approved_dispatch(state: &Value, action: &Value, arguments: &Value) -> RpcResult<()> {
    let grant = state.get("approval").and_then(Value::as_object);
    let Some(g) = grant else {
        return Err(RpcError::automation_error(
            "approval_evidence_changed",
            "Approved action or arguments changed",
            None,
        ));
    };
    let arg_dig = canon_digest(arguments)?;
    let act_dig = canon_digest(action)?;
    if g.get("argumentsDigest").and_then(Value::as_str) != Some(arg_dig.as_str())
        || g.get("actionDigest").and_then(Value::as_str) != Some(act_dig.as_str())
        || g.get("effectKey") != state.get("effectKey")
    {
        return Err(RpcError::automation_error(
            "approval_evidence_changed",
            "Approved action or arguments changed",
            None,
        ));
    }
    Ok(())
}

pub fn validate_approved_dispatch_op(payload: &Value) -> RpcResult<Value> {
    let state = payload.get("state").unwrap_or(&Value::Null);
    let action = payload.get("action").unwrap_or(&Value::Null);
    let arguments = payload.get("arguments").unwrap_or(&Value::Null);
    validate_approved_dispatch(state, action, arguments)?;
    Ok(json!({"ok": true}))
}

pub fn prepare_approval_op(payload: &Value) -> RpcResult<Value> {
    let run = payload
        .get("run")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("run object required"))?;
    let req = payload
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("payload object required"))?;
    let actor_subject_id = payload
        .get("actor_subject_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let actor_scopes: HashSet<String> = payload
        .get("actor_scopes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let actor_principal = req.get("actor_principal").unwrap_or(&Value::Null);
    check_json_bounds(actor_principal, RECORD_DEPTH, RECORD_NODES)?;
    let ap_canon = canonical_json_utf8(actor_principal).map_err(RpcError::value_error)?;
    if ap_canon.len() > RECORD_BYTES {
        return Err(RpcError::automation_error(
            "invalid_approval_actor",
            "Approval actor exceeds the record budget",
            None,
        ));
    }

    let step_id = req.get("step_id").and_then(Value::as_str).unwrap_or("");
    let step = run
        .get("snapshot")
        .and_then(|s| s.get("steps"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|s| s.get("id").and_then(Value::as_str) == Some(step_id))
        });
    let state = run
        .get("steps")
        .and_then(Value::as_object)
        .and_then(|s| s.get(step_id));
    let (Some(step), Some(state)) = (step, state) else {
        return Err(RpcError::automation_conflict(
            "Approval step does not exist",
            None,
        ));
    };
    let action_name = step.get("action").and_then(Value::as_str).unwrap_or("");
    let action_doc = run
        .get("actions")
        .and_then(|a| a.get(action_name))
        .unwrap_or(&Value::Null);
    let validated_action = validate_action_contract_doc(action_doc)?;
    let req_scopes = validated_action
        .get("required_scopes")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("validated action missing required_scopes"))?;
    for sc in req_scopes.iter().filter_map(Value::as_str) {
        if !actor_scopes.contains(sc) {
            return Err(RpcError::permission_error(format!(
                "Missing required scope: {sc}"
            )));
        }
    }
    let effect = validated_action
        .get("effect")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now_s = req.get("now_ms").and_then(Value::as_f64).ok_or_else(|| {
        RpcError::automation_error(
            "invalid_timestamp",
            "Approval requires a valid now_ms timestamp",
            None,
        )
    })? / 1000.0;
    let deadline_at = run.get("deadlineAt").and_then(Value::as_f64).unwrap_or(0.0);
    let has_approval = state
        .get("approval")
        .is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()));
    let has_cancel = run
        .get("cancelCommand")
        .is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()));
    let perm_mode = run
        .get("snapshot")
        .and_then(|s| s.get("policy"))
        .and_then(|p| p.get("permissionMode"))
        .and_then(Value::as_str);
    if run.get("status").and_then(Value::as_str) != Some("waiting_permission")
        || state.get("status").and_then(Value::as_str) != Some("waiting_permission")
        || perm_mode != Some("manual")
        || !matches!(effect, "write" | "agent")
        || has_approval
        || has_cancel
        || now_s >= deadline_at
    {
        return Err(RpcError::automation_conflict(
            "Approval requires a current unexpired permission wait",
            None,
        ));
    }
    let Some(arguments) = state.get("arguments").filter(|v| v.is_object()) else {
        return Err(RpcError::automation_conflict(
            "Approval requires concrete review arguments",
            None,
        ));
    };
    let args_json_str = req
        .get("arguments_json")
        .and_then(Value::as_str)
        .unwrap_or("");
    let action_json_str = req.get("action_json").and_then(Value::as_str).unwrap_or("");
    let parsed_args: Value = serde_json::from_str(args_json_str)
        .map_err(|_| RpcError::automation_conflict("Reviewed arguments or action changed", None))?;
    let parsed_action: Value = serde_json::from_str(action_json_str)
        .map_err(|_| RpcError::automation_conflict("Reviewed arguments or action changed", None))?;
    if canonical_json_utf8(&parsed_args).ok() != canonical_json_utf8(arguments).ok()
        || canonical_json_utf8(&parsed_action).ok() != canonical_json_utf8(action_doc).ok()
    {
        return Err(RpcError::automation_conflict(
            "Reviewed arguments or action changed",
            None,
        ));
    }
    let request_id = req
        .get("request_id")
        .cloned()
        .ok_or_else(|| RpcError::value_error("payload.request_id required"))?;

    let mut result = run.clone();
    let req_digest = compute_approval_request_digest(req)?;
    let arg_digest = canon_digest(&parsed_args)?;
    let act_digest = canon_digest(&parsed_action)?;
    let approval_doc = json!({
        "requestId": request_id,
        "requestDigest": req_digest,
        "actorSubjectId": actor_subject_id,
        "approvedAt": now_s,
        "argumentsDigest": arg_digest,
        "actionDigest": act_digest,
        "effectKey": state.get("effectKey").cloned().unwrap_or(Value::Null),
    });
    let step_mut = step_state_mut(&mut result, step_id)
        .map_err(|_| RpcError::automation_conflict("Approval step does not exist", None))?;
    step_mut.insert("approval".to_owned(), approval_doc);
    step_mut.insert("status".to_owned(), Value::String("pending".to_owned()));
    result.insert("status".to_owned(), Value::String("running".to_owned()));
    result.insert("updatedAt".to_owned(), json!(now_s));

    let res_val = Value::Object(result);
    check_json_bounds(&res_val, RECORD_DEPTH, RECORD_NODES)?;
    let encoded = canonical_json_utf8(&res_val).map_err(RpcError::value_error)?;
    if encoded.len() > RECORD_BYTES {
        return Err(RpcError::automation_error(
            "automation_record_too_large",
            "Approval evidence exceeds the run budget",
            None,
        ));
    }
    Ok(res_val)
}

pub fn validate_approval_progress_op(payload: &Value) -> RpcResult<Value> {
    let current = payload
        .get("current")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("current run required"))?;
    let updated = payload
        .get("updated")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("updated run required"))?;
    let cur_steps = current
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("current.steps object required"))?;
    let upd_steps = updated
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("updated.steps object required"))?;
    let cur_keys: HashSet<&String> = cur_steps.keys().collect();
    let upd_keys: HashSet<&String> = upd_steps.keys().collect();
    if cur_keys != upd_keys {
        return Err(RpcError::automation_error(
            "step_identity_changed",
            "Worker cannot add or remove frozen steps",
            None,
        ));
    }
    let snapshot_steps = current
        .get("snapshot")
        .and_then(|s| s.get("steps"))
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("current.snapshot.steps array required"))?;
    let current_actions = current.get("actions").unwrap_or(&Value::Null);
    let mut actions: HashMap<&str, &Value> = HashMap::with_capacity(snapshot_steps.len());
    for step in snapshot_steps {
        let sid = step
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("snapshot step id string required"))?;
        let act = step
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("snapshot step action string required"))?;
        actions.insert(sid, &current_actions[act]);
    }
    for (step_id, previous) in cur_steps {
        let state = upd_steps.get(step_id).ok_or_else(|| {
            RpcError::automation_error(
                "step_identity_changed",
                "Worker cannot add or remove frozen steps",
                None,
            )
        })?;
        let action = *actions.get(step_id.as_str()).ok_or_else(|| {
            RpcError::automation_error(
                "step_identity_changed",
                "Worker cannot add or remove frozen steps",
                None,
            )
        })?;
        let effect = action["effect"].as_str().unwrap_or("");
        let prev_status = previous["status"].as_str().unwrap_or("");
        let new_status = state.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(effect, "write" | "agent")
            && (ACTIVE_EFFECT_STEP_STATES.contains(&prev_status) || prev_status == "succeeded")
            && matches!(new_status, "pending" | "waiting_permission" | "skipped")
        {
            return Err(RpcError::automation_error(
                "effect_intent_regressed",
                "External intent cannot become dispatchable again",
                None,
            ));
        }
        if previous.get("effectKey") != state.get("effectKey") {
            return Err(RpcError::automation_error(
                "effect_identity_changed",
                "Automation effect identity changed",
                None,
            ));
        }
        let prev_app = previous.get("approval");
        let new_app = state.get("approval");
        let app_eq = match (prev_app, new_app) {
            (None, None) => true,
            (Some(a), Some(b)) => json_schema_equal(a, b),
            _ => false,
        };
        if !app_eq {
            return Err(RpcError::automation_error(
                "approval_evidence_changed",
                "Only owner approval can authorize a step",
                None,
            ));
        }
        if prev_app.is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty())) {
            validate_approved_dispatch(
                state,
                action,
                state.get("arguments").unwrap_or(&Value::Null),
            )?;
        }
    }
    if current
        .get("snapshot")
        .and_then(|s| s.get("policy"))
        .and_then(|p| p.get("permissionMode"))
        .and_then(Value::as_str)
        == Some("manual")
    {
        for step in snapshot_steps {
            let sid = step
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("snapshot step id string required"))?;
            let state = upd_steps.get(sid).ok_or_else(|| {
                RpcError::automation_error(
                    "step_identity_changed",
                    "Worker cannot add or remove frozen steps",
                    None,
                )
            })?;
            let action = *actions.get(sid).ok_or_else(|| {
                RpcError::automation_error(
                    "step_identity_changed",
                    "Worker cannot add or remove frozen steps",
                    None,
                )
            })?;
            let effect = action["effect"].as_str().unwrap_or("");
            let st = state.get("status").and_then(Value::as_str).unwrap_or("");
            let has_app = state
                .get("approval")
                .is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()));
            if matches!(effect, "write" | "agent")
                && matches!(
                    st,
                    "dispatching" | "waiting_agent" | "reconciliation_required" | "succeeded"
                )
                && !has_app
            {
                return Err(RpcError::automation_error(
                    "approval_required",
                    "Manual external effects require owned approval",
                    None,
                ));
            }
        }
    }
    Ok(json!({"ok": true}))
}

// ── Trigger & Occurrence/Step Transitions (`transitions`) ─────────────────

pub fn validate_trigger(trigger: &Value) -> RpcResult<()> {
    check_json_bounds(trigger, DEFAULT_JSON_DEPTH, DEFAULT_JSON_NODES)?;
    let Some(obj) = trigger.as_object() else {
        return Err(RpcError::automation_error(
            "invalid_trigger",
            "Invalid trigger evidence envelope",
            None,
        ));
    };
    let required = [
        "id",
        "kind",
        "occurredAt",
        "origin",
        "evidence",
        "automationChain",
    ];
    let allowed: HashSet<&str> = required
        .iter()
        .copied()
        .chain(std::iter::once("projectId"))
        .collect();
    if obj.keys().any(|k| !allowed.contains(k.as_str()))
        || !required.iter().all(|k| obj.contains_key(*k))
    {
        return Err(RpcError::automation_error(
            "invalid_trigger",
            "Invalid trigger evidence envelope",
            None,
        ));
    }
    let tid = obj.get("id").and_then(Value::as_str).unwrap_or("");
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    let origin = obj.get("origin").and_then(Value::as_str).unwrap_or("");
    if tid.is_empty()
        || tid.chars().count() > 256
        || !matches!(
            kind,
            "manual" | "schedule" | "task.started" | "skills.updated"
        )
        || !matches!(origin, "human" | "automation")
        || !obj.get("evidence").is_some_and(Value::is_object)
    {
        return Err(RpcError::automation_error(
            "invalid_trigger",
            "Invalid trigger evidence envelope",
            None,
        ));
    }
    require_now(obj.get("occurredAt"))?;
    let Some(chain) = obj.get("automationChain").and_then(Value::as_array) else {
        return Err(RpcError::automation_error(
            "trigger_depth_exceeded",
            "Trigger lineage exceeds its bound",
            None,
        ));
    };
    if chain.len() >= TRIGGER_CHAIN_LIMIT
        || chain.iter().any(|v| {
            v.as_str()
                .is_none_or(|s| s.is_empty() || s.chars().count() > 160)
        })
    {
        return Err(RpcError::automation_error(
            "trigger_depth_exceeded",
            "Trigger lineage exceeds its bound",
            None,
        ));
    }
    Ok(())
}

pub fn validate_trigger_op(payload: &Value) -> RpcResult<Value> {
    validate_trigger(payload.get("trigger").unwrap_or(&Value::Null))?;
    Ok(json!({"ok": true}))
}

fn compute_occurrence_id(definition_id: &str, trigger: &Value) -> RpcResult<String> {
    validate_trigger(trigger)?;
    let key = json!({
        "definitionId": definition_id,
        "eventKind": trigger["kind"],
        "eventId": trigger["id"],
    });
    Ok(format!("ar_{}", canon_digest(&key)?))
}

pub fn occurrence_id_op(payload: &Value) -> RpcResult<Value> {
    let def_id = payload
        .get("definition_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let trigger = payload.get("trigger").unwrap_or(&Value::Null);
    Ok(Value::String(compute_occurrence_id(def_id, trigger)?))
}

pub fn trigger_digest_op(payload: &Value) -> RpcResult<Value> {
    let trigger = payload.get("trigger").unwrap_or(&Value::Null);
    validate_trigger(trigger)?;
    Ok(Value::String(canon_digest(trigger)?))
}

pub fn new_run_op(payload: &Value) -> RpcResult<Value> {
    let now = require_now(payload.get("now"))?;
    let def_id = payload
        .get("definition_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let def_version = payload
        .get("definition_version")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let stored = payload
        .get("stored")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("stored definition required"))?;
    let trigger = payload.get("trigger").unwrap_or(&Value::Null);

    let run_id = compute_occurrence_id(def_id, trigger)?;
    let trig_obj = trigger.as_object().ok_or_else(|| {
        RpcError::automation_error("invalid_trigger", "Invalid trigger evidence envelope", None)
    })?;
    let chain = trig_obj
        .get("automationChain")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::automation_error("invalid_trigger", "Invalid trigger evidence envelope", None)
        })?;
    if chain.iter().any(|v| v.as_str() == Some(def_id)) {
        return Err(RpcError::automation_error(
            "recursive_trigger",
            "Automation cannot consume its own causal event",
            None,
        ));
    }
    let rule_val = stored
        .get("definition")
        .ok_or_else(|| RpcError::value_error("stored.definition object required"))?;
    let rule = rule_val
        .as_object()
        .ok_or_else(|| RpcError::value_error("stored.definition object required"))?;
    let deleted = stored
        .get("deleted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enabled = rule
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tkind = trig_obj.get("kind").and_then(Value::as_str).unwrap_or("");
    if deleted || (!enabled && tkind != "manual") {
        return Err(RpcError::automation_error(
            "automation_disabled",
            "Automatic triggers require an enabled rule",
            None,
        ));
    }
    if let Some(rule_proj) = rule
        .get("projectId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if trig_obj.get("projectId").and_then(Value::as_str) != Some(rule_proj) {
            return Err(RpcError::automation_error(
                "trigger_scope_mismatch",
                "Trigger belongs to another project",
                None,
            ));
        }
    }
    let expected = rule
        .get("trigger")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("stored.definition.trigger object required"))?;
    if tkind != "manual" {
        let exp_kind = if expected.get("kind").and_then(Value::as_str) == Some("event") {
            expected.get("event").and_then(Value::as_str).unwrap_or("")
        } else {
            expected.get("kind").and_then(Value::as_str).unwrap_or("")
        };
        if tkind != exp_kind {
            return Err(RpcError::automation_error(
                "trigger_kind_mismatch",
                "Trigger does not match this rule",
                None,
            ));
        }
        if expected.get("kind").and_then(Value::as_str) == Some("event") {
            let scope = expected.get("scope").and_then(Value::as_str).unwrap_or("");
            let origin = trig_obj.get("origin").and_then(Value::as_str).unwrap_or("");
            if scope != "all" && scope != origin {
                return Err(RpcError::automation_error(
                    "trigger_scope_mismatch",
                    "Trigger initiator is outside this rule",
                    None,
                ));
            }
        }
    }
    let compiled = stored
        .get("compiled")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("stored.compiled object required"))?;
    let mut new_chain = chain.clone();
    new_chain.push(Value::String(def_id.to_owned()));
    let max_runtime = rule
        .get("policy")
        .and_then(|p| p.get("maxRuntimeSeconds"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let rule_steps = rule
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("stored.definition.steps array required"))?;
    let mut steps_map = Map::with_capacity(rule_steps.len());
    for s in rule_steps {
        let sid = s
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("definition step id string required"))?;
        steps_map.insert(
            sid.to_owned(),
            json!({
                "status": "pending",
                "attempts": 0,
                "effectKey": format!("{run_id}:{sid}"),
            }),
        );
    }
    Ok(json!({
        "contract": RUNTIME_CONTRACT,
        "id": run_id,
        "definitionId": def_id,
        "definitionRevision": def_version,
        "definitionDigest": compiled.get("digest").cloned().unwrap_or(Value::Null),
        "snapshot": rule_val,
        "actions": compiled.get("actions").cloned().unwrap_or(Value::Null),
        "stepOrder": compiled.get("stepOrder").cloned().unwrap_or(Value::Null),
        "trigger": trigger,
        "triggerDigest": canon_digest(trigger)?,
        "automationChain": new_chain,
        "status": "queued",
        "createdAt": now,
        "updatedAt": now,
        "deadlineAt": now + max_runtime,
        "fence": Value::Null,
        "steps": Value::Object(steps_map),
    }))
}

fn check_owned_run(run: &Value, fence: &Value, now: f64) -> RpcResult<Map<String, Value>> {
    let Some(obj) = run.as_object() else {
        return Err(RpcError::value_error("run object required"));
    };
    let cur_fence = obj.get("fence").unwrap_or(&Value::Null);
    if !json_schema_equal(cur_fence, fence) {
        return Err(RpcError::automation_conflict(
            "A stale worker cannot change automation state",
            None,
        ));
    }
    let st = obj.get("status").and_then(Value::as_str).unwrap_or("");
    if TERMINAL_RUN_STATES.contains(&st) {
        return Err(RpcError::automation_conflict(
            "Automation is already terminal",
            None,
        ));
    }
    let mut out = obj.clone();
    out.insert("updatedAt".to_owned(), json!(now));
    Ok(out)
}

fn settle_cancellation_in_place(result: &mut Map<String, Value>, now: f64) -> RpcResult<()> {
    let active = result
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("run.steps object required"))?
        .values()
        .any(|s| ACTIVE_EFFECT_STEP_STATES.contains(&s["status"].as_str().unwrap_or("")));
    if active {
        result.insert("status".to_owned(), Value::String("cancelling".to_owned()));
        result.remove("completedAt");
    } else {
        result.insert("status".to_owned(), Value::String("cancelled".to_owned()));
        result.insert("completedAt".to_owned(), json!(now));
    }
    Ok(())
}

fn do_request_cancel(run: &Value, reason: &str, now: f64) -> RpcResult<Value> {
    if reason.is_empty() || reason.chars().count() > 200 {
        return Err(RpcError::automation_error(
            "invalid_cancel_reason",
            "Cancellation requires a bounded reason",
            None,
        ));
    }
    let Some(obj) = run.as_object() else {
        return Err(RpcError::value_error("run object required"));
    };
    let st = obj.get("status").and_then(Value::as_str).unwrap_or("");
    let has_cancel_cmd = obj
        .get("cancelCommand")
        .is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()));
    if TERMINAL_RUN_STATES.contains(&st) || has_cancel_cmd {
        return Ok(run.clone());
    }
    let mut result = obj.clone();
    result.insert("updatedAt".to_owned(), json!(now));
    result.insert("cancelReason".to_owned(), Value::String(reason.to_owned()));
    let active = result
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("run.steps object required"))?
        .values()
        .any(|s| ACTIVE_EFFECT_STEP_STATES.contains(&s["status"].as_str().unwrap_or("")));
    result.insert(
        "status".to_owned(),
        Value::String(if active { "cancelling" } else { "cancelled" }.to_owned()),
    );
    let steps_mut = result
        .get_mut("steps")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| RpcError::value_error("run.steps object required"))?;
    for state in steps_mut.values_mut() {
        let sst = state["status"].as_str().unwrap_or("");
        if CANCELLABLE_PENDING_STEP_STATES.contains(&sst) {
            state
                .as_object_mut()
                .ok_or_else(|| RpcError::value_error("run step state must be an object"))?
                .insert("status".to_owned(), Value::String("cancelled".to_owned()));
        }
    }
    if !active {
        result.insert("completedAt".to_owned(), json!(now));
    }
    Ok(Value::Object(result))
}

pub fn bind_fence_op(payload: &Value) -> RpcResult<Value> {
    let now = require_now(payload.get("now"))?;
    let run = payload
        .get("run")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("run object required"))?;
    let fence = payload.get("fence").unwrap_or(&Value::Null);
    let st = run.get("status").and_then(Value::as_str).unwrap_or("");
    if TERMINAL_RUN_STATES.contains(&st) {
        return Err(RpcError::automation_conflict(
            "A terminal automation cannot acquire an execution fence",
            None,
        ));
    }
    let old = run.get("fence").and_then(Value::as_object);
    let new_f = fence
        .as_object()
        .ok_or_else(|| RpcError::value_error("fence object required"))?;
    let mut same_fence = false;
    if let Some(o) = old {
        let old_tok = o.get("token").and_then(as_strict_i64).unwrap_or(0);
        let new_tok = new_f.get("token").and_then(as_strict_i64).unwrap_or(0);
        if o.get("jobId") != new_f.get("jobId") || old_tok > new_tok {
            return Err(RpcError::automation_conflict(
                "Worker fence regressed or changed job identity",
                None,
            ));
        }
        if old_tok == new_tok && o.get("workerId") != new_f.get("workerId") {
            return Err(RpcError::automation_conflict(
                "One fence cannot belong to two workers",
                None,
            ));
        }
        same_fence = json_schema_equal(&Value::Object(o.clone()), fence);
    }
    let mut result = run.clone();
    result.insert("fence".to_owned(), fence.clone());
    result.insert("updatedAt".to_owned(), json!(now));
    if !matches!(
        st,
        "cancelling" | "waiting_permission" | "waiting_agent" | "reconciliation_required"
    ) {
        result.insert("status".to_owned(), Value::String("running".to_owned()));
    }
    let snapshot_steps = result
        .get("snapshot")
        .and_then(|s| s.get("steps"))
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("run.snapshot.steps array required"))?;
    let mut step_actions: HashMap<String, String> = HashMap::with_capacity(snapshot_steps.len());
    for s in snapshot_steps {
        let sid = s
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("snapshot step id string required"))?;
        let act = s
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("snapshot step action string required"))?;
        step_actions.insert(sid.to_owned(), act.to_owned());
    }
    let actions = result.get("actions").cloned().unwrap_or(Value::Null);
    let mut run_status = result
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("run.status string required"))?
        .to_owned();
    let steps_mut = result
        .get_mut("steps")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| RpcError::value_error("run.steps object required"))?;
    for (step_id, state) in steps_mut.iter_mut() {
        let interrupted = state["status"] == "dispatching";
        let stranded = run_status == "cancelling" && state["status"] == "reconciliation_required";
        if !same_fence && (interrupted || stranded) {
            let act_name = step_actions.get(step_id).ok_or_else(|| {
                RpcError::value_error(format!("snapshot missing step definition for {step_id}"))
            })?;
            // Only a validated, identity-bound read can be abandoned without
            // external evidence. A replay flag alone cannot authorize a write.
            let action = &actions[act_name];
            let replay = action["id"] == *act_name
                && action["recovery"] == "replay"
                && matches!(action["effect"].as_str(), Some("read" | "presentation"))
                && validate_action_contract_doc(action).is_ok();
            let next_st = if replay {
                if run_status == "cancelling" {
                    "cancelled"
                } else {
                    "pending"
                }
            } else {
                "reconciliation_required"
            };
            state
                .as_object_mut()
                .ok_or_else(|| RpcError::value_error("run step state must be an object"))?
                .insert("status".to_owned(), Value::String(next_st.to_owned()));
            if next_st == "reconciliation_required" && run_status != "cancelling" {
                run_status = "reconciliation_required".to_owned();
            }
        }
    }
    if !same_fence && run_status == "cancelling" {
        settle_cancellation_in_place(&mut result, now)?;
    } else {
        result.insert("status".to_owned(), Value::String(run_status));
    }
    Ok(Value::Object(result))
}

pub fn prepare_step_op(payload: &Value) -> RpcResult<Value> {
    let now = require_now(payload.get("now"))?;
    let run = payload.get("run").unwrap_or(&Value::Null);
    let fence = payload.get("fence").unwrap_or(&Value::Null);
    let mut result = check_owned_run(run, fence, now)?;
    if now
        >= result
            .get("deadlineAt")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    {
        let cancelled = do_request_cancel(&Value::Object(result), "deadline_exceeded", now)?;
        return Ok(json!({"run": cancelled, "step_id": Value::Null}));
    }
    let st = result.get("status").and_then(Value::as_str).unwrap_or("");
    if matches!(
        st,
        "waiting_permission" | "cancelling" | "reconciliation_required"
    ) {
        return Ok(json!({"run": Value::Object(result), "step_id": Value::Null}));
    }
    let mut step_evidence = Map::new();
    let steps_snapshot = result
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("run.steps object required"))?;
    for (k, s) in steps_snapshot {
        if s["status"].as_str() == Some("succeeded") {
            if let Some(out) = s.get("output") {
                step_evidence.insert(k.clone(), out.clone());
            }
        }
    }
    let evidence = json!({
        "event": result
            .get("trigger")
            .and_then(|t| t.get("evidence"))
            .cloned()
            .unwrap_or(Value::Null),
        "steps": Value::Object(step_evidence),
    });
    let snapshot_steps = result
        .get("snapshot")
        .and_then(|s| s.get("steps"))
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("run.snapshot.steps array required"))?;
    let mut defs: HashMap<String, Value> = HashMap::with_capacity(snapshot_steps.len());
    for s in snapshot_steps {
        let sid = s
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("snapshot step id string required"))?;
        defs.insert(sid.to_owned(), s.clone());
    }
    let step_order: Vec<String> = result
        .get("stepOrder")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("run.stepOrder array required"))?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let policy = result
        .get("snapshot")
        .and_then(|s| s.get("policy"))
        .unwrap_or(&Value::Null);
    let perm_mode = policy
        .get("permissionMode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let max_attempts = policy
        .get("maxStepAttempts")
        .and_then(Value::as_i64)
        .unwrap_or(3);
    let actions = result.get("actions").cloned().unwrap_or(Value::Null);

    for step_id in &step_order {
        let cur_st = result
            .get("steps")
            .and_then(|s| s.get(step_id))
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if cur_st == "waiting_agent" || cur_st == "dispatching" {
            return Ok(json!({"run": Value::Object(result), "step_id": Value::Null}));
        }
        if cur_st != "pending" {
            continue;
        }
        let step = defs.get(step_id).ok_or_else(|| {
            RpcError::value_error(format!("snapshot missing step definition for {step_id}"))
        })?;
        let after_arr = step.get("after").and_then(Value::as_array).ok_or_else(|| {
            RpcError::value_error(format!("snapshot step {step_id} missing after array"))
        })?;
        let mut parent_statuses: Vec<String> = Vec::with_capacity(after_arr.len());
        for p in after_arr {
            let ps = p.as_str().ok_or_else(|| {
                RpcError::value_error(format!(
                    "snapshot step {step_id} after entry must be string"
                ))
            })?;
            let pst = result
                .get("steps")
                .and_then(|s| s.get(ps))
                .and_then(|s| s.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            parent_statuses.push(pst);
        }
        if parent_statuses
            .iter()
            .any(|s| s != "succeeded" && s != "skipped")
        {
            return Ok(json!({"run": Value::Object(result), "step_id": Value::Null}));
        }
        let any_skipped = parent_statuses.iter().any(|s| s == "skipped");
        let cond_ok = if any_skipped {
            false
        } else {
            evaluate_condition(step.get("when").unwrap_or(&Value::Bool(true)), &evidence)?
        };
        if any_skipped || !cond_ok {
            let sm = step_state_mut(&mut result, step_id)?;
            sm.insert("status".to_owned(), Value::String("skipped".to_owned()));
            sm.insert(
                "reason".to_owned(),
                Value::String(
                    if any_skipped {
                        "upstream_skipped"
                    } else {
                        "condition_false"
                    }
                    .to_owned(),
                ),
            );
            continue;
        }
        let arguments = resolve_arguments(&step["arguments"], &evidence)?;
        let action_name = step.get("action").and_then(Value::as_str).ok_or_else(|| {
            RpcError::value_error(format!("snapshot step {step_id} missing action string"))
        })?;
        let action_doc = &actions[action_name];
        let validated_act = validate_action_contract_doc(action_doc)?;
        let effect = validated_act["effect"].as_str().unwrap_or("");
        let has_approval = result
            .get("steps")
            .and_then(|s| s.get(step_id))
            .and_then(Value::as_object)
            .ok_or_else(|| RpcError::value_error(format!("run.steps.{step_id} must be an object")))?
            .contains_key("approval");
        if matches!(effect, "write" | "agent") && perm_mode == "manual" && !has_approval {
            let sm = step_state_mut(&mut result, step_id)?;
            sm.insert(
                "status".to_owned(),
                Value::String("waiting_permission".to_owned()),
            );
            sm.insert("arguments".to_owned(), arguments);
            result.insert(
                "status".to_owned(),
                Value::String("waiting_permission".to_owned()),
            );
            return Ok(json!({"run": Value::Object(result), "step_id": Value::Null}));
        }
        if has_approval {
            let step_val = result
                .get("steps")
                .and_then(|s| s.get(step_id))
                .unwrap_or(&Value::Null);
            validate_approved_dispatch(step_val, action_doc, &arguments)?;
        }
        let attempts = result
            .get("steps")
            .and_then(|s| s.get(step_id))
            .and_then(|s| s.get("attempts"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if attempts >= max_attempts {
            let sm = step_state_mut(&mut result, step_id)?;
            sm.insert("status".to_owned(), Value::String("failed".to_owned()));
            sm.insert(
                "error".to_owned(),
                json!({"code": "step_attempts_exhausted", "message": "Step retry budget exhausted"}),
            );
            result.insert("status".to_owned(), Value::String("failed".to_owned()));
            result.insert("completedAt".to_owned(), json!(now));
            return Ok(json!({"run": Value::Object(result), "step_id": Value::Null}));
        }
        validate_action_value(&action_doc["input"], &arguments, false)?;
        let sm = step_state_mut(&mut result, step_id)?;
        sm.insert("status".to_owned(), Value::String("dispatching".to_owned()));
        sm.insert("arguments".to_owned(), arguments);
        sm.insert("attempts".to_owned(), json!(attempts + 1));
        sm.insert("dispatchedAt".to_owned(), json!(now));
        result.insert("status".to_owned(), Value::String("running".to_owned()));
        return Ok(json!({"run": Value::Object(result), "step_id": step_id}));
    }

    let all_done = result
        .get("steps")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("run.steps object required"))?
        .values()
        .all(|s| matches!(s["status"].as_str(), Some("succeeded" | "skipped")));
    if all_done {
        result.insert("status".to_owned(), Value::String("succeeded".to_owned()));
        result.insert("completedAt".to_owned(), json!(now));
    }
    Ok(json!({"run": Value::Object(result), "step_id": Value::Null}))
}

pub fn record_output_op(payload: &Value) -> RpcResult<Value> {
    let now = require_now(payload.get("now"))?;
    let run = payload.get("run").unwrap_or(&Value::Null);
    let step_id = payload.get("step_id").and_then(Value::as_str).unwrap_or("");
    let output = payload.get("output").unwrap_or(&Value::Null);
    let fence = payload.get("fence").unwrap_or(&Value::Null);

    let mut result = check_owned_run(run, fence, now)?;
    check_json_bounds(output, DEFAULT_JSON_DEPTH, DEFAULT_JSON_NODES)?;
    let cur_st = result
        .get("steps")
        .and_then(Value::as_object)
        .and_then(|s| s.get(step_id))
        .and_then(|s| s.get("status"))
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error(step_id))?;
    if !ACTIVE_EFFECT_STEP_STATES.contains(&cur_st) {
        return Err(RpcError::automation_conflict(
            "Step has no live effect intent",
            None,
        ));
    }
    let step = result
        .get("snapshot")
        .and_then(|s| s.get("steps"))
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("run.snapshot.steps array required"))?
        .iter()
        .find(|s| s["id"].as_str() == Some(step_id))
        .ok_or_else(|| RpcError::key_error(step_id))?
        .clone();
    let action_name = step
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("snapshot step action string required"))?;
    let action_doc = result
        .get("actions")
        .and_then(|a| a.get(action_name))
        .cloned()
        .unwrap_or(Value::Null);
    let validated_act = validate_action_contract_doc(&action_doc)?;
    validate_action_value(&action_doc["output"], output, true)?;

    let effect = validated_act["effect"].as_str().unwrap_or("");
    let cancelling = result.get("status").and_then(Value::as_str) == Some("cancelling");
    let out_status = output.get("status").and_then(Value::as_str).unwrap_or("");
    step_state_mut(&mut result, step_id)?.insert("output".to_owned(), output.clone());
    if effect == "agent" && matches!(out_status, "queued" | "running") {
        step_state_mut(&mut result, step_id)?.insert(
            "status".to_owned(),
            Value::String("waiting_agent".to_owned()),
        );
        if !cancelling {
            result.insert(
                "status".to_owned(),
                Value::String("waiting_agent".to_owned()),
            );
        }
    } else if effect == "agent" && matches!(out_status, "failed" | "cancelled") {
        let sm = step_state_mut(&mut result, step_id)?;
        sm.insert("status".to_owned(), Value::String("failed".to_owned()));
        sm.insert(
            "error".to_owned(),
            json!({"code": format!("agent_{out_status}"), "message": "Agent did not complete"}),
        );
        result.insert(
            "status".to_owned(),
            Value::String(if cancelling { "cancelled" } else { "failed" }.to_owned()),
        );
        result.insert("completedAt".to_owned(), json!(now));
    } else if action_name == "result.verify" && output.get("passed") != Some(&Value::Bool(true)) {
        let sm = step_state_mut(&mut result, step_id)?;
        sm.insert("status".to_owned(), Value::String("failed".to_owned()));
        sm.insert(
            "error".to_owned(),
            json!({"code": "verification_failed", "message": "Required checks failed"}),
        );
        result.insert("status".to_owned(), Value::String("failed".to_owned()));
        result.insert("completedAt".to_owned(), json!(now));
    } else {
        let sm = step_state_mut(&mut result, step_id)?;
        sm.insert("status".to_owned(), Value::String("succeeded".to_owned()));
        sm.insert("completedAt".to_owned(), json!(now));
        if cancelling {
            result.insert("status".to_owned(), Value::String("cancelled".to_owned()));
            result.insert("completedAt".to_owned(), json!(now));
        } else {
            result.insert("status".to_owned(), Value::String("running".to_owned()));
        }
    }
    if cancelling {
        settle_cancellation_in_place(&mut result, now)?;
    }
    Ok(Value::Object(result))
}

pub fn record_failure_op(payload: &Value) -> RpcResult<Value> {
    let now = require_now(payload.get("now"))?;
    let run = payload.get("run").unwrap_or(&Value::Null);
    let step_id = payload.get("step_id").and_then(Value::as_str).unwrap_or("");
    let error = payload.get("error").unwrap_or(&Value::Null);
    let fence = payload.get("fence").unwrap_or(&Value::Null);
    let uncertain = payload
        .get("uncertain")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let retryable = payload
        .get("retryable")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut result = check_owned_run(run, fence, now)?;
    let valid_err = error.as_object().is_some_and(|e| {
        e.len() == 2
            && e.contains_key("code")
            && e.contains_key("message")
            && e.values().all(|v| {
                v.as_str()
                    .is_some_and(|s| !s.is_empty() && s.chars().count() <= 4000)
            })
    });
    if !valid_err {
        return Err(RpcError::automation_error(
            "invalid_action_error",
            "Errors require a bounded code and message",
            None,
        ));
    }
    let cur_st = result
        .get("steps")
        .and_then(Value::as_object)
        .and_then(|s| s.get(step_id))
        .and_then(|s| s.get("status"))
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error(step_id))?;
    if !ACTIVE_EFFECT_STEP_STATES.contains(&cur_st) {
        return Err(RpcError::automation_conflict(
            "A pending or terminal step cannot settle an effect failure",
            None,
        ));
    }
    step_state_mut(&mut result, step_id)?.insert("error".to_owned(), error.clone());
    let step = result
        .get("snapshot")
        .and_then(|s| s.get("steps"))
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("run.snapshot.steps array required"))?
        .iter()
        .find(|s| s["id"].as_str() == Some(step_id))
        .ok_or_else(|| RpcError::key_error(step_id))?
        .clone();
    let action_name = step
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("snapshot step action string required"))?;
    let recovery = result
        .get("actions")
        .and_then(|a| a.get(action_name))
        .and_then(|a| a.get("recovery"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let attempts = result
        .get("steps")
        .and_then(|s| s.get(step_id))
        .and_then(|s| s.get("attempts"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let max_attempts = result
        .get("snapshot")
        .and_then(|s| s.get("policy"))
        .and_then(|p| p.get("maxStepAttempts"))
        .and_then(Value::as_i64)
        .unwrap_or(3);
    let cancelling = result.get("status").and_then(Value::as_str) == Some("cancelling");
    if retryable && recovery == "replay" && !cancelling && attempts < max_attempts {
        step_state_mut(&mut result, step_id)?
            .insert("status".to_owned(), Value::String("pending".to_owned()));
        result.insert("status".to_owned(), Value::String("running".to_owned()));
        return Ok(Value::Object(result));
    }
    let next_st = if uncertain {
        "reconciliation_required"
    } else {
        "failed"
    };
    step_state_mut(&mut result, step_id)?
        .insert("status".to_owned(), Value::String(next_st.to_owned()));
    if cancelling {
        settle_cancellation_in_place(&mut result, now)?;
    } else {
        result.insert("status".to_owned(), Value::String(next_st.to_owned()));
    }
    if TERMINAL_RUN_STATES.contains(&result.get("status").and_then(Value::as_str).unwrap_or("")) {
        result.insert("completedAt".to_owned(), json!(now));
    }
    Ok(Value::Object(result))
}

pub fn request_cancel_op(payload: &Value) -> RpcResult<Value> {
    let now = require_now(payload.get("now"))?;
    let run = payload.get("run").unwrap_or(&Value::Null);
    let reason = payload
        .get("reason")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            RpcError::automation_error(
                "invalid_cancel_reason",
                "Cancellation requires a bounded reason",
                None,
            )
        })?;
    do_request_cancel(run, reason, now)
}

// ── Repository & Management Views (`repository`, `management`) ─────────

pub fn repo_prefix_op(payload: &Value) -> RpcResult<Value> {
    let owner_id = payload
        .get("owner_id")
        .and_then(as_strict_i64)
        .ok_or_else(|| RpcError::value_error("owner_id required"))?;
    let tenant = payload.get("tenant").and_then(Value::as_str).unwrap_or("");
    let digest = &sha256_hex(tenant.as_bytes())[..32];
    Ok(Value::String(format!("{owner_id}:{digest}:")))
}

pub fn repo_key_op(payload: &Value) -> RpcResult<Value> {
    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
    let entity_id = payload.get("entity_id").and_then(Value::as_str);
    let Some(eid) = entity_id.filter(|s| entity_id_re().is_match(s)) else {
        return Err(RpcError::automation_error(
            "invalid_entity_id",
            "Invalid automation entity id",
            None,
        ));
    };
    Ok(Value::String(format!("{prefix}{eid}")))
}

pub fn repo_decode_op(payload: &Value) -> RpcResult<Value> {
    let entity_id = payload
        .get("entity_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner_id = payload.get("owner_id").and_then(as_strict_i64);
    let tenant_id = payload.get("tenant_id").unwrap_or(&Value::Null);
    let row = payload.get("row").unwrap_or(&Value::Null);
    if row.is_null() {
        return Ok(Value::Null);
    }
    let Some(row_obj) = row.as_object() else {
        return Err(RpcError::automation_error(
            "automation_storage_integrity",
            "Invalid automation record envelope",
            None,
        ));
    };
    let version = row_obj.get("version").and_then(as_strict_i64);
    let val = row_obj.get("value").and_then(Value::as_object);
    let (Some(ver), Some(val_obj)) = (version.filter(|&v| v >= 1), val) else {
        return Err(RpcError::automation_error(
            "automation_storage_integrity",
            "Invalid automation record identity",
            None,
        ));
    };
    if val_obj.get("ownerId").and_then(as_strict_i64) != owner_id
        || val_obj.get("tenantId").unwrap_or(&Value::Null) != tenant_id
        || val_obj.get("id").and_then(Value::as_str) != Some(entity_id)
    {
        return Err(RpcError::automation_error(
            "automation_storage_integrity",
            "Invalid automation record identity",
            None,
        ));
    }
    let doc_json =
        canonical_json_utf8(&Value::Object(val_obj.clone())).map_err(RpcError::value_error)?;
    Ok(json!({
        "id": entity_id,
        "version": ver,
        "document_json": doc_json,
    }))
}

pub fn repo_prepare_put_op(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let entity_id = payload
        .get("entity_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
    let owner_id = payload
        .get("owner_id")
        .and_then(as_strict_i64)
        .ok_or_else(|| RpcError::value_error("owner_id required"))?;
    let tenant_id = payload.get("tenant_id").cloned().unwrap_or(Value::Null);
    let expected_version = payload
        .get("expected_version")
        .and_then(as_strict_i64)
        .filter(|&v| v >= 0)
        .ok_or_else(|| {
            RpcError::automation_error(
                "revision_required",
                "A nonnegative expected revision is required",
                None,
            )
        })?;
    if !entity_id_re().is_match(entity_id) {
        return Err(RpcError::automation_error(
            "invalid_entity_id",
            "Invalid automation entity id",
            None,
        ));
    }
    let value = payload.get("value").unwrap_or(&Value::Null);
    check_json_bounds(value, RECORD_DEPTH, RECORD_NODES)?;
    let mut doc = value
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value_error("value object required"))?;
    doc.insert("id".to_owned(), Value::String(entity_id.to_owned()));
    doc.insert("ownerId".to_owned(), json!(owner_id));
    doc.insert("tenantId".to_owned(), tenant_id);
    doc.remove("_commitDigest");
    let encoded =
        canonical_json_utf8(&Value::Object(doc.clone())).map_err(RpcError::value_error)?;
    if encoded.len() > RECORD_BYTES - 128 {
        return Err(RpcError::automation_error(
            "automation_record_too_large",
            "Automation evidence must use artifact references",
            None,
        ));
    }
    let digest = sha256_hex(format!("{expected_version}\n{encoded}").as_bytes());
    doc.insert("_commitDigest".to_owned(), Value::String(digest.clone()));
    let key = format!("{prefix}{entity_id}");
    let command_id = format!(
        "automation:{}",
        sha256_hex(format!("{kind}\n{key}\n{digest}").as_bytes())
    );
    let doc_json =
        canonical_json_utf8(&Value::Object(doc.clone())).map_err(RpcError::value_error)?;
    Ok(json!({
        "key": key,
        "document": Value::Object(doc),
        "document_json": doc_json,
        "digest": digest,
        "command_id": command_id,
    }))
}

pub fn definition_view_op(payload: &Value) -> RpcResult<Value> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let version = payload.get("version").and_then(Value::as_i64).unwrap_or(0);
    let value = payload
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("value object required"))?;
    let deleted = value
        .get("deleted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_grant = value
        .get("grant")
        .is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()));
    let definition = value
        .get("definition")
        .ok_or_else(|| RpcError::value_error("value.definition required"))?;
    let enabled = definition
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = if deleted {
        "retired"
    } else if !has_grant {
        "draft"
    } else if enabled {
        "published"
    } else {
        "paused"
    };
    Ok(json!({
        "id": id,
        "revision": version,
        "definition": definition,
        "digest": value
            .get("compiled")
            .and_then(|c| c.get("digest"))
            .cloned()
            .unwrap_or(Value::Null),
        "status": status,
        "updatedAt": value.get("updatedAt").cloned().unwrap_or(Value::Null),
    }))
}

pub fn run_view_op(payload: &Value) -> RpcResult<Value> {
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    let version = payload.get("version").and_then(Value::as_i64).unwrap_or(0);
    let value = payload
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("value object required"))?;
    let mut out = Map::new();
    out.insert("id".to_owned(), Value::String(id.to_owned()));
    out.insert("revision".to_owned(), json!(version));
    for field in [
        "definitionId",
        "definitionRevision",
        "definitionDigest",
        "status",
        "createdAt",
        "updatedAt",
        "deadlineAt",
        "trigger",
        "completedAt",
        "cancelReason",
    ] {
        if let Some(v) = value.get(field) {
            out.insert(field.to_owned(), v.clone());
        }
    }
    let step_fields: HashSet<&str> = [
        "status",
        "attempts",
        "arguments",
        "output",
        "error",
        "startedAt",
        "completedAt",
    ]
    .into_iter()
    .collect();
    let mut steps_out = Map::new();
    if let Some(steps) = value.get("steps").and_then(Value::as_object) {
        for (k, st_val) in steps {
            let mut sm = Map::new();
            if let Some(st_obj) = st_val.as_object() {
                for (fk, fv) in st_obj {
                    if step_fields.contains(fk.as_str()) {
                        sm.insert(fk.clone(), fv.clone());
                    }
                }
                if let Some(app) = st_obj.get("approval").and_then(Value::as_object) {
                    let mut am = Map::new();
                    for ak in ["requestId", "approvedAt"] {
                        if let Some(av) = app.get(ak) {
                            am.insert(ak.to_owned(), av.clone());
                        }
                    }
                    sm.insert("approval".to_owned(), Value::Object(am));
                }
            }
            steps_out.insert(k.clone(), Value::Object(sm));
        }
    }
    out.insert("steps".to_owned(), Value::Object(steps_out));
    Ok(Value::Object(out))
}
