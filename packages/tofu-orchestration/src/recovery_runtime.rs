//! Pure-Rust execution journal helpers, invocation recovery/frontier checks,
//! durable human continuation, boot continuity, and run recovery planners.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::events::CONTINUITY_EVENT_TYPES;
use crate::journal::{
    completion_binding, fingerprint, validate_invocation_locator, validate_prepared_agent_entry,
    INVOCATION_COMPLETION_FORMAT, JOURNAL_VERSION,
};
use crate::specs::resolve_node_runtime_param;

const JOURNAL_EVENT_SET: &[&str] = &[
    "execution_journal_start",
    "execution_journal_ready",
    "execution_effect_prepared",
    "execution_effect_started",
    "execution_effect_completed",
    "execution_account_frontier",
];

const RETRYABLE_STORAGE_CODES: &[&str] =
    &["database_busy", "database_unavailable", "database_timeout"];

const REFUSAL_REASON_CHARS: usize = 300;

fn sha256_hex(input: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn compact_json_utf8_len(value: &Value) -> usize {
    serde_json::to_string(value).map_or(0, |s| s.len())
}

// ── Execution Journal helpers (execution_journal.py) ────────────────────

pub fn build_begin_events(
    definition: &Value,
    initial_context: &str,
    records: &Map<String, Value>,
    parent_run_id: &str,
    continuation: bool,
    launch_metadata: Option<&Value>,
) -> Value {
    let mut start = Map::new();
    start.insert("type".into(), json!("execution_journal_start"));
    start.insert("version".into(), json!(JOURNAL_VERSION));
    start.insert("definition_hash".into(), json!(fingerprint(definition)));
    start.insert(
        "input_hash".into(),
        json!(fingerprint(&Value::String(initial_context.to_string()))),
    );
    start.insert("parent_run_id".into(), json!(parent_run_id));
    start.insert("continuation".into(), json!(continuation));
    if let Some(meta) = launch_metadata.filter(|v| !v.is_null()) {
        start.insert("launch_metadata".into(), meta.clone());
        start.insert("launch_metadata_hash".into(), json!(fingerprint(meta)));
    }
    let mut events = vec![Value::Object(start)];
    if !continuation {
        for (key, rec) in records {
            let mut ev = rec.as_object().cloned().unwrap_or_default();
            ev.insert("type".into(), json!("execution_effect_completed"));
            ev.insert("key".into(), json!(key));
            ev.insert("inherited".into(), json!(true));
            events.push(Value::Object(ev));
        }
    }
    let records_val = Value::Object(records.clone());
    events.push(json!({
        "type": "execution_journal_ready",
        "seed_hash": fingerprint(&records_val),
        "seed_count": records.len(),
    }));
    Value::Array(events)
}

pub fn validate_preparations(preparations: &Value) -> Result<(), String> {
    if preparations.is_null() {
        return Ok(());
    }
    let Some(map) = preparations.as_object() else {
        return Err("Prepared agent correlation requires an exact map".to_string());
    };
    for (key, event) in map {
        if completion_binding(event)?.is_none() {
            return Err("Prepared agent correlation is incomplete".to_string());
        }
        validate_prepared_agent_entry(key, event)?;
    }
    Ok(())
}

pub fn build_admit_event(
    key: &str,
    kind: &str,
    digest: &str,
    invocation_id: Option<&Value>,
    completion_binding_val: Option<&Value>,
    preparation: Option<&Value>,
) -> Result<Value, String> {
    let mut event = Map::new();
    event.insert("type".into(), json!("execution_effect_started"));
    event.insert("key".into(), json!(key));
    event.insert("kind".into(), json!(kind));
    event.insert("input_hash".into(), json!(digest));
    if let Some(inv) = invocation_id.filter(|v| !v.is_null()) {
        event.insert("invocation_id".into(), inv.clone());
    }
    let locator = validate_invocation_locator(&Value::Object(event.clone()))?;
    if let Some(binding) = completion_binding_val.filter(|v| !v.is_null()) {
        event.insert("invocation_completion".into(), binding.clone());
    }
    if let Some(prep) = preparation.and_then(Value::as_object) {
        let mut expected = prep.clone();
        expected.insert("type".into(), json!("execution_effect_started"));
        if event != expected {
            return Err("Execution admission changed its reserved preparation".to_string());
        }
    }
    Ok(json!({
        "event": Value::Object(event),
        "invocation_id": locator,
    }))
}

pub fn verify_reconciled_record(admission: &Value, record: &Value) -> Result<(), String> {
    let Some(adm_obj) = admission.as_object() else {
        return Err("Reconciled invocation result changed its admission".to_string());
    };
    let Some(rec_obj) = record.as_object() else {
        return Err("Reconciled invocation result changed its admission".to_string());
    };
    let mut expected: BTreeMap<&str, &Value> = BTreeMap::new();
    for (k, v) in adm_obj {
        if k != "type" && k != "key" {
            expected.insert(k.as_str(), v);
        }
    }
    let rec_keys: BTreeSet<&str> = rec_obj.keys().map(String::as_str).collect();
    let mut allowed1: BTreeSet<&str> = expected.keys().copied().collect();
    allowed1.insert("result");
    let mut allowed2 = allowed1.clone();
    allowed2.insert("execution_account");
    if rec_keys != allowed1 && rec_keys != allowed2 {
        return Err("Reconciled invocation result changed its admission".to_string());
    }
    for (k, v) in expected {
        if rec_obj.get(k) != Some(v) {
            return Err("Reconciled invocation result changed its admission".to_string());
        }
    }
    Ok(())
}

// ── Invocation Recovery helpers (invocation_recovery.py) ────────────────

#[allow(clippy::too_many_arguments)]
pub fn build_completion_candidate(
    event: &Value,
    child_id: &Value,
    user_id: &Value,
    conversation_id: &Value,
    parent_task_id: &Value,
    archive_scope: &Value,
    root_task_id: &Value,
    nonce: &str,
    preparation: Option<&Value>,
) -> Result<Value, String> {
    let Some(ev_obj) = event.as_object() else {
        return Err("Invocation completion admission changed".to_string());
    };
    if ev_obj.get("invocation_id") != Some(child_id) {
        return Err("Invocation completion admission changed".to_string());
    }
    let binding = json!({
        "format": INVOCATION_COMPLETION_FORMAT,
        "nonce": nonce,
        "account_root_task_id": root_task_id,
        "identity": {
            "user_id": user_id,
            "conversation_id": conversation_id,
            "parent_task_id": parent_task_id,
            "child_task_id": child_id,
            "archive_scope": archive_scope,
        },
    });
    let mut candidate = ev_obj.clone();
    candidate.insert("invocation_completion".into(), binding.clone());
    let candidate_val = Value::Object(candidate.clone());
    completion_binding(&candidate_val)?;
    if let Some(prep) = preparation.and_then(Value::as_object) {
        let mut expected = prep.clone();
        expected.insert("type".into(), json!("execution_effect_started"));
        if candidate != expected {
            return Err("Invocation completion admission differs from its preparation".to_string());
        }
    }
    Ok(json!({
        "candidate": candidate_val,
        "binding": binding,
    }))
}

pub fn verify_completion_envelope(completion: &Value, admission: &Value) -> Result<Value, String> {
    let Some(comp_obj) = completion.as_object() else {
        return Err(
            "A model/tool invocation was interrupted; its external effects are unknown (no matching completion)"
                .to_string(),
        );
    };
    let keys: BTreeSet<&str> = comp_obj.keys().map(String::as_str).collect();
    let k2: BTreeSet<&str> = ["admission", "receipt"].into_iter().collect();
    let k3: BTreeSet<&str> = ["admission", "receipt", "native_fees"]
        .into_iter()
        .collect();
    if (keys != k2 && keys != k3) || comp_obj.get("admission") != Some(admission) {
        return Err(
            "A model/tool invocation was interrupted; its external effects are unknown (no matching completion)"
                .to_string(),
        );
    }
    let Some(adm_obj) = admission.as_object() else {
        return Err("Invocation completion does not match its admission".to_string());
    };
    let Some(rec_obj) = comp_obj.get("receipt").and_then(Value::as_object) else {
        return Err("Invocation completion does not match its admission".to_string());
    };
    let expected_keys = [
        "kind",
        "input_hash",
        "invocation_id",
        "invocation_completion",
    ];
    let rec_keys: BTreeSet<&str> = rec_obj.keys().map(String::as_str).collect();
    let a1: BTreeSet<&str> = [
        "kind",
        "input_hash",
        "invocation_id",
        "invocation_completion",
        "result",
    ]
    .into_iter()
    .collect();
    let a2: BTreeSet<&str> = [
        "kind",
        "input_hash",
        "invocation_id",
        "invocation_completion",
        "result",
        "execution_account",
    ]
    .into_iter()
    .collect();
    if rec_keys != a1 && rec_keys != a2 {
        return Err("Invocation completion does not match its admission".to_string());
    }
    for k in expected_keys {
        if adm_obj.get(k) != rec_obj.get(k) {
            return Err("Invocation completion does not match its admission".to_string());
        }
    }
    let has_native_fees = comp_obj.contains_key("native_fees");
    let binding = if has_native_fees {
        completion_binding(admission)?
    } else {
        None
    };
    Ok(json!({
        "receipt": Value::Object(rec_obj.clone()),
        "has_native_fees": has_native_fees,
        "binding": binding,
    }))
}

pub fn validate_checkpoint_ack(
    ack: &Value,
    expected_guard: &str,
    prev_version: i64,
) -> Result<(), String> {
    let Some(obj) = ack.as_object() else {
        return Err("Invocation completion was not durably acknowledged".to_string());
    };
    let owned = obj.get("owned").and_then(Value::as_bool) == Some(true);
    let guard_ok = obj.get("guard_contract").and_then(Value::as_str) == Some(expected_guard);
    let ver_ok = obj
        .get("version")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64)
        .is_some_and(|v| v >= prev_version);
    if !owned || !guard_ok || !ver_ok {
        return Err("Invocation completion was not durably acknowledged".to_string());
    }
    Ok(())
}

pub fn validate_actor_binding(
    admission: &Value,
    owner: i64,
    conversation_id: Option<&str>,
    parent_task_id: Option<&str>,
    missing_msg: &str,
    mismatch_msg: &str,
) -> Result<Value, String> {
    let binding = completion_binding(admission)?.ok_or_else(|| missing_msg.to_string())?;
    let id = binding
        .get("identity")
        .and_then(Value::as_object)
        .ok_or_else(|| missing_msg.to_string())?;
    if id.get("user_id").and_then(Value::as_i64) != Some(owner) {
        return Err(missing_msg.to_string());
    }
    if let Some(cid) = conversation_id {
        if id.get("conversation_id").and_then(Value::as_str) != Some(cid) {
            return Err(mismatch_msg.to_string());
        }
    }
    if let Some(pid) = parent_task_id {
        if id.get("parent_task_id").and_then(Value::as_str) != Some(pid) {
            return Err(mismatch_msg.to_string());
        }
    }
    Ok(binding)
}

// ── Invocation Frontier helpers (invocation_frontier.py) ────────────────

#[allow(clippy::too_many_arguments)]
pub fn validate_actor_frontier_inputs(
    admission: &Value,
    owner: i64,
    conversation_id: &str,
    parent_task_id: &str,
    bounds: &[&Value],
) -> Result<Value, String> {
    let err = || "Actor preflight requires its exact owned source launch and bounds".to_string();
    let binding = completion_binding(admission)?.ok_or_else(err)?;
    let id = binding
        .get("identity")
        .and_then(Value::as_object)
        .ok_or_else(err)?;
    let bounds_ok = bounds
        .iter()
        .all(|v| !v.is_boolean() && v.as_i64().is_some_and(|n| n > 0));
    if admission.get("kind").and_then(Value::as_str) != Some("agent")
        || conversation_id.is_empty()
        || parent_task_id.is_empty()
        || id.get("user_id").and_then(Value::as_i64) != Some(owner)
        || id.get("conversation_id").and_then(Value::as_str) != Some(conversation_id)
        || id.get("parent_task_id").and_then(Value::as_str) != Some(parent_task_id)
        || binding.get("account_root_task_id").and_then(Value::as_str) != Some(parent_task_id)
        || !bounds_ok
    {
        return Err(err());
    }
    Ok(binding)
}

pub fn validate_actor_frontier_state(
    frontier: &Value,
    binding: &Value,
    owner: i64,
    invocation_id: &str,
) -> Result<(), String> {
    let err = || "Native actor frontier belongs to another execution account".to_string();
    let f = frontier.as_object().ok_or_else(err)?;
    let state = f
        .get("snapshot")
        .and_then(Value::as_object)
        .ok_or_else(err)?;
    let account = state
        .get("shared_model_account")
        .and_then(Value::as_object)
        .ok_or_else(err)?;
    if f.get("owner_user_id").and_then(Value::as_i64) != Some(owner)
        || f.get("task_id").and_then(Value::as_str) != Some(invocation_id)
    {
        return Err(err());
    }
    for key in ["owner_user_id", "task_id", "epoch", "binding"] {
        if state.get(key) != f.get(key) {
            return Err(err());
        }
    }
    let phase_tools = f.get("phase").and_then(Value::as_str) == Some("tools_pending");
    let state_tools = state.get("tools_pending").and_then(Value::as_bool) == Some(true);
    if state.get("format").and_then(Value::as_str) != Some("tofu.native-agent-checkpoint/v1")
        || phase_tools != state_tools
        || account.get("owner_user_id").and_then(Value::as_i64) != Some(owner)
        || account.get("actor_task_id") != f.get("task_id")
        || account.get("root_task_id") != binding.get("account_root_task_id")
        || account.get("complete").and_then(Value::as_bool) != Some(true)
        || account.contains_key("root_tokens")
        || account.get("control_tool_calls") != account.get("tool_calls")
    {
        return Err(err());
    }
    Ok(())
}

pub fn validate_aggregate_cut(
    cut: &Value,
    admissions: &[Value],
    owner_user_id: i64,
    parent_task_id: &str,
) -> Result<Value, String> {
    let err = || "Aggregate account lacks its exact settled direct actor set".to_string();
    let c = cut.as_object().ok_or_else(err)?;
    let snapshot = c
        .get("snapshot")
        .and_then(Value::as_object)
        .ok_or_else(err)?;
    let root = snapshot
        .get("root_task_id")
        .and_then(Value::as_str)
        .ok_or_else(err)?;
    let all_actors = c.get("actors").and_then(Value::as_object).ok_or_else(err)?;
    let mut actors = Map::new();
    for (k, v) in all_actors {
        if k != root {
            actors.insert(k.clone(), v.clone());
        }
    }
    let mut rows = Map::new();
    for row in admissions {
        let inv_id = row
            .get("invocation_id")
            .and_then(Value::as_str)
            .ok_or_else(err)?;
        rows.insert(inv_id.to_string(), row.clone());
    }
    let actor_keys: BTreeSet<&String> = actors.keys().collect();
    let row_keys: BTreeSet<&String> = rows.keys().collect();
    let has_model_reqs = c
        .get("model_requests")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
        || c.get("model_requests")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
    let has_pending_actors = c
        .get("recovery")
        .and_then(Value::as_object)
        .and_then(|r| r.get("pending_actors"))
        .is_some_and(|v| match v {
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
            Value::Bool(b) => *b,
            _ => false,
        });
    let parent_ok = actors
        .values()
        .all(|v| v.get("parent_task_id").and_then(Value::as_str) == Some(root));
    if rows.len() != admissions.len()
        || row_keys != actor_keys
        || snapshot.get("owner_user_id").and_then(Value::as_i64) != Some(owner_user_id)
        || root != parent_task_id
        || snapshot.get("settled").and_then(Value::as_bool) != Some(true)
        || snapshot.get("usage_known").and_then(Value::as_bool) != Some(true)
        || has_model_reqs
        || has_pending_actors
        || !parent_ok
    {
        return Err(err());
    }
    Ok(json!({
        "actors": Value::Object(actors),
        "rows": Value::Object(rows),
    }))
}

pub fn verify_actor_account_cut(
    actor_cut: &Value,
    snapshot_limits: &Value,
    observed_account: &Value,
) -> Result<i64, String> {
    let err = || "Native actor consumption changed after the shared account cut".to_string();
    let ac = actor_cut.as_object().ok_or_else(err)?;
    let obs = observed_account.as_object().ok_or_else(err)?;
    if obs.get("limits") != Some(snapshot_limits) {
        return Err(err());
    }
    for key in ["tokens", "model_ordinal", "tool_ordinal"] {
        if obs.get(key) != ac.get(key) {
            return Err(err());
        }
    }
    let ac_tc = ac
        .get("tool_calls")
        .and_then(Value::as_i64)
        .ok_or_else(err)?;
    let obs_tc = obs
        .get("tool_calls")
        .and_then(Value::as_i64)
        .ok_or_else(err)?;
    Ok(ac_tc - obs_tc)
}

pub fn validate_pending_file_tools(
    frontier: &Value,
    charged: i64,
    effect_origin: Option<&Value>,
) -> Result<Value, String> {
    let err = || "Native actor consumption changed after the shared account cut".to_string();
    let f = frontier.as_object().ok_or_else(err)?;
    let state = f
        .get("snapshot")
        .and_then(Value::as_object)
        .ok_or_else(err)?;
    let next_round_ok = state
        .get("next_round")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64)
        .is_some_and(|n| n >= 1);
    if charged <= 0
        || f.get("phase").and_then(Value::as_str) != Some("tools_pending")
        || !next_round_ok
    {
        return Err(err());
    }
    let origin = if let Some(orig) = effect_origin.filter(|v| !v.is_null()) {
        orig.clone()
    } else {
        json!({
            "task_id": f.get("task_id").cloned().unwrap_or(Value::Null),
            "parent_task_id": state
                .get("shared_model_account")
                .and_then(|a| a.get("root_task_id"))
                .cloned()
                .unwrap_or(Value::Null),
        })
    };
    Ok(origin)
}

// ── Continuation helpers (continuation.py) ──────────────────────────────

pub fn build_human_request(
    run_id: &str,
    key: &str,
    node: &Value,
    context: &str,
    digest: &str,
    now_ts: f64,
) -> Value {
    let mode = resolve_node_runtime_param(node, "mode")
        .as_str()
        .unwrap_or("approve")
        .to_string();
    let timeout_val = resolve_node_runtime_param(node, "timeout_sec");
    let timeout = timeout_val.as_i64().filter(|&v| v != 0).unwrap_or(300);
    let prompt_val = resolve_node_runtime_param(node, "prompt");
    let prompt = match prompt_val {
        Value::Null => String::new(),
        Value::String(s) => s,
        other => other.to_string(),
    };
    let name = node
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Human");
    let key_hash = &sha256_hex(key.as_bytes())[..32];
    let expires_at = if mode == "approve" {
        json!(now_ts + timeout as f64)
    } else {
        json!(0)
    };
    json!({
        "type": "human_request",
        "node_id": node.get("id").cloned().unwrap_or(Value::Null),
        "name": name,
        "mode": mode,
        "prompt": prompt,
        "request_id": format!("dg.{run_id}.{key_hash}"),
        "continuation": {
            "key": key,
            "input_hash": digest,
            "context": context,
            "expires_at": expires_at,
        },
    })
}

pub fn parse_and_validate_resolve_args(
    request_id: &str,
    answer: &Value,
    mode: &str,
    max_len: usize,
) -> Result<Value, String> {
    if mode == "approve" && !answer.is_boolean() {
        return Err("approved must be a boolean".to_string());
    }
    if mode == "input" {
        let valid = answer
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= max_len);
        if !valid {
            return Err("Invalid human input response".to_string());
        }
    }
    let Some(rest) = request_id.strip_prefix("dg.") else {
        return Ok(json!({"status": "not_durable"}));
    };
    let Some((run_id, _)) = rest.rsplit_once('.') else {
        return Ok(json!({"status": "invalid_id"}));
    };
    Ok(json!({"status": "ok", "run_id": run_id}))
}

pub fn plan_continuation_resolution(
    request_id: &str,
    answer: &Value,
    mode: &str,
    run_status: &str,
    events: &[Value],
    now_ts: f64,
    claim_hex: &str,
) -> Value {
    let request = events.iter().rev().find(|e| {
        e.get("type").and_then(Value::as_str) == Some("human_request")
            && e.get("request_id").and_then(Value::as_str) == Some(request_id)
            && e.get("continuation")
                .is_some_and(|c| !c.is_null() && c.as_object().is_some_and(|m| !m.is_empty()))
    });
    let Some(request) = request else {
        return json!({"action": "return", "value": false});
    };
    if request.get("mode").and_then(Value::as_str) != Some(mode) {
        return json!({"action": "return", "value": false});
    }
    if let Some(prev) = events
        .iter()
        .rev()
        .find(|e| e.get("decision_request_id").and_then(Value::as_str) == Some(request_id))
    {
        return json!({"action": "return", "value": prev.get("decision_answer") == Some(answer)});
    }
    let tail_matches = events
        .last()
        .and_then(|e| e.get("request_id"))
        .and_then(Value::as_str)
        == Some(request_id);
    if run_status != "paused" || !tail_matches {
        return json!({"action": "return", "value": false});
    }

    let detail = request.get("continuation").and_then(Value::as_object);
    let mut context = detail
        .and_then(|d| d.get("context"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let expires_at = detail
        .and_then(|d| d.get("expires_at"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let expired = expires_at != 0.0 && now_ts >= expires_at;
    let name = request
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Human");
    if mode == "input" {
        let ans_str = answer.as_str().unwrap_or("");
        if !context.is_empty() {
            context.push_str("\n\n");
        }
        context.push_str(&format!("[Human input \u{2014} {name}]\n{ans_str}"));
    }
    let aborted = expired || (mode == "approve" && answer.as_bool() != Some(true));
    let resolution = if expired {
        "cancelled"
    } else if mode == "input" {
        "answered"
    } else if answer.as_bool() == Some(true) {
        "approved"
    } else {
        "rejected"
    };
    human_wait_completion(request, answer, claim_hex, &context, aborted, resolution)
}

pub fn plan_cancel_human_wait(request: &Value, claim_hex: &str) -> Option<Value> {
    if request["type"] != "human_request"
        || !matches!(request["mode"].as_str(), Some("approve" | "input"))
    {
        return None;
    }
    let context = request["continuation"]["context"].as_str()?;
    let mut plan =
        human_wait_completion(request, &Value::Null, claim_hex, context, true, "cancelled");
    plan["resolved_request"]["cancelled_by_owner"] = json!(true);
    Some(plan)
}

fn human_wait_completion(
    request: &Value,
    answer: &Value,
    claim_hex: &str,
    context: &str,
    aborted: bool,
    resolution: &str,
) -> Value {
    let request_id = &request["request_id"];
    let key = request["continuation"]["key"].as_str().unwrap_or_default();
    let input_hash = request["continuation"]["input_hash"]
        .as_str()
        .unwrap_or_default();
    let result = json!({"context":context,"aborted":aborted});
    let record = json!({"kind":"human","input_hash":input_hash,"result":result});
    let claim = json!({
        "type":"execution_effect_completed","key":key,"kind":"human","input_hash":input_hash,
        "result":result,"decision_request_id":request_id,"decision_answer":answer,
        "continuation_claim":claim_hex,
    });
    let resolved_request = json!({
        "type": "human_resolved",
        "request_id": request_id,
        "node_id": request.get("node_id").cloned().unwrap_or(Value::Null),
        "mode": request["mode"],
        "resolution": resolution,
    });
    json!({
        "action": "claim",
        "key": key,
        "record": record,
        "claim": claim,
        "generation": format!("continuation_{claim_hex}"),
        "resolved_request": resolved_request,
    })
}

pub fn plan_expire_wait(last_event: &Value, now_ts: f64) -> Value {
    let Some(ev) = last_event.as_object() else {
        return json!({"action": "noop"});
    };
    if ev.get("continuation_expired").and_then(Value::as_bool) == Some(true) {
        return json!({"action": "update_only"});
    }
    let detail = ev.get("continuation").and_then(Value::as_object);
    let deadline = detail
        .and_then(|d| d.get("expires_at"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if ev.get("type").and_then(Value::as_str) != Some("human_request")
        || ev.get("mode").and_then(Value::as_str) != Some("approve")
        || deadline == 0.0
        || now_ts < deadline
    {
        return json!({"action": "noop"});
    }
    json!({
        "action": "claim_and_update",
        "event": {
            "type": "human_resolved",
            "request_id": ev.get("request_id").cloned().unwrap_or(Value::Null),
            "node_id": ev.get("node_id").cloned().unwrap_or(Value::Null),
            "mode": "approve",
            "resolution": "cancelled",
            "continuation_expired": true,
        },
    })
}

// ── Continuity helpers (continuity.py) ──────────────────────────────────

pub fn auto_resume_enabled(raw: &str) -> bool {
    !matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "off" | "false" | "no"
    )
}

pub fn is_retryable_storage_code(code: &str) -> bool {
    RETRYABLE_STORAGE_CODES.contains(&code)
}

pub fn build_continuity_post_resume_event(acknowledged: bool, successor: &str) -> Value {
    let mut ev = Map::new();
    ev.insert(
        "type".into(),
        json!(if acknowledged {
            CONTINUITY_EVENT_TYPES[0]
        } else {
            CONTINUITY_EVENT_TYPES[2]
        }),
    );
    ev.insert("successor_run_id".into(), json!(successor));
    ev.insert("automatic".into(), json!(true));
    if !acknowledged {
        ev.insert("reason".into(), json!("awaiting_successor_journal"));
    }
    Value::Object(ev)
}

pub fn build_continuity_failure_event(retryable: bool, error_str: &str) -> Value {
    let reason: String = error_str.chars().take(REFUSAL_REASON_CHARS).collect();
    let event_type = if retryable {
        CONTINUITY_EVENT_TYPES[2]
    } else {
        CONTINUITY_EVENT_TYPES[1]
    };
    let mut ev = Map::new();
    ev.insert("type".into(), json!(event_type));
    ev.insert("reason".into(), json!(reason));
    if retryable {
        ev.insert("retryable".into(), json!(true));
    }
    json!({
        "event": Value::Object(ev),
        "reason": reason,
        "summary_key": if retryable { "deferred" } else { "refused" },
    })
}

// ── Run Recovery, Startup Recovery, Recipients, Frontier, Account ───────

pub fn recovery_run_id(source_run_id: &str) -> String {
    let hex = sha256_hex(source_run_id.as_bytes());
    format!("recover_{}", &hex[..40])
}

pub fn is_interrupted_run(run: &Value) -> bool {
    let Some(obj) = run.as_object() else {
        return false;
    };
    if obj.get("status").and_then(Value::as_str) != Some("error") {
        return false;
    }
    let Some(err) = obj.get("error").and_then(Value::as_object) else {
        return false;
    };
    err.get("kind").and_then(Value::as_str) == Some("worker_lost")
        && matches!(
            err.get("source").and_then(Value::as_str),
            Some("orchestration.startup_recovery" | "orchestration.continuation")
        )
}

pub fn scan_recovery_page(
    events: &[Value],
    is_original: bool,
    goal_formats: &[String],
) -> Result<Vec<Value>, String> {
    let mut kept = Vec::new();
    for ev in events {
        let etype = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if is_original && etype == "execution_recovery_claim" {
            return Err(
                "This run already has a recovery successor; missing successor history cannot be recreated"
                    .to_string(),
            );
        }
        if JOURNAL_EVENT_SET.contains(&etype) {
            let is_goal = ev
                .get("goal_execution_archive")
                .and_then(Value::as_str)
                .is_some_and(|f| goal_formats.iter().any(|g| g == f))
                || ev
                    .get("launch_metadata")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("format"))
                    .and_then(Value::as_str)
                    .is_some_and(|f| goal_formats.iter().any(|g| g == f));
            if is_goal {
                return Err(
                    "Chat Goal recovery requires its conversation, model context and lifecycle binding"
                        .to_string(),
                );
            }
            kept.push(ev.clone());
        }
    }
    Ok(kept)
}

pub fn scan_claim_events(events: &[Value], current_successor: &str) -> Result<String, String> {
    let mut successor = current_successor.to_string();
    for ev in events {
        if ev.get("type").and_then(Value::as_str) == Some("execution_recovery_claim") {
            let Some(val) = ev.get("successor_run_id").and_then(Value::as_str) else {
                return Err("Recovery source has conflicting claims".to_string());
            };
            if val.is_empty() || (!successor.is_empty() && successor != val) {
                return Err("Recovery source has conflicting claims".to_string());
            }
            successor = val.to_string();
        }
    }
    Ok(successor)
}

pub fn validate_boot_retirement(result: &Value) -> Result<Value, String> {
    let Some(obj) = result.as_object() else {
        return Err("Malformed orchestration startup recovery result".to_string());
    };
    let retired = obj
        .get("retired")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64)
        .ok_or_else(|| "Malformed orchestration startup recovery result".to_string())?;
    let mut candidates = Vec::new();
    match obj.get("candidates") {
        None | Some(Value::Null) => {}
        Some(Value::Array(rows)) => {
            for row in rows {
                let Some(r) = row.as_object() else {
                    return Err("Malformed orchestration continuity candidate".to_string());
                };
                let Some(run_id) = r.get("run_id").and_then(Value::as_str) else {
                    return Err("Malformed orchestration continuity candidate".to_string());
                };
                let Some(user_id) = r
                    .get("user_id")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64)
                else {
                    return Err("Malformed orchestration continuity candidate".to_string());
                };
                let tenant_id = match r.get("tenant_id") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                };
                let created_by = match r.get("created_by") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                };
                candidates.push(json!({
                    "run_id": run_id,
                    "user_id": user_id,
                    "tenant_id": tenant_id,
                    "created_by": created_by,
                }));
            }
        }
        Some(_) => {
            return Err("Malformed orchestration startup recovery candidates".to_string());
        }
    }
    Ok(json!({
        "retired": retired.max(0),
        "candidates": candidates,
    }))
}

pub fn match_source_bindings(
    input_hashes: &Map<String, Value>,
    pending_agents: &Map<String, Value>,
) -> Result<Vec<Value>, String> {
    let expected_keys: BTreeSet<&String> = input_hashes.keys().collect();
    let actual_keys: BTreeSet<&String> = pending_agents.keys().collect();
    if expected_keys != actual_keys {
        return Err("Prepared Flow source inventory differs".to_string());
    }
    let mut pairs = Vec::with_capacity(input_hashes.len());
    let mut seen_sources = BTreeSet::new();
    for (key, expected_hash) in input_hashes {
        let Some(source) = pending_agents.get(key).and_then(Value::as_object) else {
            return Err("Prepared Flow source admission differs".to_string());
        };
        let inv_id = source
            .get("invocation_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Prepared Flow source admission differs".to_string())?;
        if source.get("kind").and_then(Value::as_str) != Some("agent")
            || source.get("input_hash") != Some(expected_hash)
        {
            return Err("Prepared Flow source admission differs".to_string());
        }
        if !seen_sources.insert(inv_id.to_string()) {
            return Err("Prepared Flow source actors are repeated".to_string());
        }
        pairs.push(json!([key, inv_id]));
    }
    Ok(pairs)
}

#[allow(clippy::too_many_arguments)]
pub fn validate_pending_observation(
    key: &str,
    kind: &str,
    input_hash: &str,
    iteration_valid: bool,
    inputs_valid: bool,
    expected: Option<&Value>,
    already_found: bool,
    retained_value: &Value,
    remaining_bytes: i64,
) -> Result<i64, String> {
    let Some(exp) = expected.and_then(Value::as_object) else {
        return Err("Pending Flow input differs or reaches an unrecorded effect".to_string());
    };
    if kind != "agent"
        || exp.get("kind").and_then(Value::as_str) != Some(kind)
        || exp.get("input_hash").and_then(Value::as_str) != Some(input_hash)
        || already_found
        || !inputs_valid
        || !iteration_valid
        || key.is_empty()
    {
        return Err("Pending Flow input differs or reaches an unrecorded effect".to_string());
    }
    let needed = compact_json_utf8_len(retained_value) as i64;
    let next_remaining = remaining_bytes - needed;
    if next_remaining < 0 {
        return Err("Pending Flow input evidence exceeds its byte allowance".to_string());
    }
    Ok(next_remaining)
}

pub fn validate_receipt_account_match(record: &Value, snapshot: &Value) -> Result<(), String> {
    let err = || "Execution account belongs to a different invocation".to_string();
    let rec = record.as_object().ok_or_else(err)?;
    let snap = snapshot.as_object().ok_or_else(err)?;
    let comp = rec
        .get("invocation_completion")
        .and_then(Value::as_object)
        .ok_or_else(err)?;
    let identity = comp
        .get("identity")
        .and_then(Value::as_object)
        .ok_or_else(err)?;
    if rec.get("kind").and_then(Value::as_str) != Some("agent")
        || snap.get("owner_user_id") != identity.get("user_id")
        || rec.get("invocation_id") != identity.get("child_task_id")
        || snap.get("root_task_id") != comp.get("account_root_task_id")
    {
        return Err(err());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_run_id_and_interrupted_predicate() {
        let rid = recovery_run_id("run_abc");
        assert!(rid.starts_with("recover_"));
        assert_eq!(rid.len(), 8 + 40);
        assert!(is_interrupted_run(&json!({
            "status": "error",
            "error": {"kind": "worker_lost", "source": "orchestration.startup_recovery"},
        })));
        assert!(!is_interrupted_run(&json!({
            "status": "done",
            "error": {"kind": "worker_lost", "source": "orchestration.startup_recovery"},
        })));
    }

    #[test]
    fn continuation_request_and_resolution_planning() {
        let node = json!({"id": "h1", "name": "Gate", "params": {"mode": "approve", "prompt": "ok?", "timeout_sec": 60}});
        let req = build_human_request("r1", "k1", &node, "ctx", "dig", 1000.0);
        let req_id = req["request_id"].as_str().unwrap().to_string();
        assert!(req_id.starts_with("dg.r1."));
        let parsed =
            parse_and_validate_resolve_args(&req_id, &json!(true), "approve", 4000).unwrap();
        assert_eq!(parsed["status"], "ok");
        assert_eq!(parsed["run_id"], "r1");
        let plan = plan_continuation_resolution(
            &req_id,
            &json!(true),
            "approve",
            "paused",
            &[req],
            1010.0,
            "deadbeef",
        );
        assert_eq!(plan["action"], "claim");
        assert_eq!(plan["resolved_request"]["resolution"], "approved");
        assert_eq!(plan["record"]["result"]["aborted"], false);
    }

    #[test]
    fn continuity_auto_resume_and_boot_retirement_validation() {
        assert!(auto_resume_enabled(""));
        assert!(auto_resume_enabled("1"));
        assert!(!auto_resume_enabled("off"));
        assert!(!auto_resume_enabled("FALSE"));
        let res = validate_boot_retirement(&json!({
            "retired": 2,
            "candidates": [{"run_id": "r1", "user_id": 7}],
        }))
        .unwrap();
        assert_eq!(res["retired"], 2);
        assert_eq!(res["candidates"][0]["tenant_id"], "");
        assert!(validate_boot_retirement(&json!({"retired": true})).is_err());
    }

    #[test]
    fn begin_events_and_source_bindings() {
        let mut records = Map::new();
        records.insert(
            "k1".into(),
            json!({"kind": "agent", "input_hash": "h", "result": {}}),
        );
        let evs = build_begin_events(&json!({"name": "f"}), "hi", &records, "", false, None);
        let arr = evs.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["type"], "execution_journal_start");
        assert_eq!(arr[1]["inherited"], true);
        assert_eq!(arr[2]["seed_count"], 1);

        let hashes = json!({"k1": "h1"}).as_object().unwrap().clone();
        let pending = json!({"k1": {"kind": "agent", "input_hash": "h1", "invocation_id": "c1"}})
            .as_object()
            .unwrap()
            .clone();
        let matched = match_source_bindings(&hashes, &pending).unwrap();
        assert_eq!(matched, vec![json!(["k1", "c1"])]);
    }
}
