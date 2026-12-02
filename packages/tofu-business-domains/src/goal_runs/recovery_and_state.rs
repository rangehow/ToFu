//! Pure-Rust Goal recovery, account frontier sequence verification,
//! prepared consumption join, pending actor claim request/receipt verification,
//! journal publisher handoff checks, and native recovery configuration bounds.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::goal_runs::contract_and_codec::{GOAL_ACCOUNT_FRONTIER_FORMAT, GOAL_RUN_CREATED_BY};
use crate::schema::{
    as_strict_i64, as_strict_u64, canonical_json_utf8, canonical_sha256_utf8, json_schema_equal,
    sha256_hex, validate_schema,
};

const GOAL_CLAIM_FORMAT: &str = "tofu.native-goal-actor-claim/v1";
const CHECKPOINT_DOCUMENT_MAX_BYTES: u64 = 8_388_608;
const ACCOUNT_EVENT: &str = "execution_account_frontier";

fn consumption_receipt_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["type", "source_run_id", "source_cursor", "request_sha256", "actors"],
            "properties": {
                "type": {"const": "execution_recovery_consumed"},
                "source_run_id": {"type": "string", "minLength": 1, "maxLength": 512},
                "source_cursor": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64},
                "request_sha256": {"type": "string", "pattern": "^[0-9a-f]{64}$"},
                "actors": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["source_task_id", "target_task_id", "target_registration_version"],
                        "properties": {
                            "source_task_id": {"type": "string", "minLength": 1, "maxLength": 512},
                            "target_task_id": {"type": "string", "minLength": 1, "maxLength": 512},
                            "target_registration_version": {"type": "integer", "minimum": 1, "maximum": 18446744073709551615u64},
                            "preparation": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["type", "key", "kind", "input_hash", "invocation_id", "invocation_completion"],
                                "properties": {
                                    "type": {"const": "execution_effect_prepared"},
                                    "key": {"type": "string", "minLength": 1},
                                    "kind": {"const": "agent"},
                                    "input_hash": {"type": "string", "pattern": "^[0-9a-f]{64}$"},
                                    "invocation_id": {"type": "string", "minLength": 1, "maxLength": 512},
                                    "invocation_completion": {"type": "object"}
                                }
                            },
                            "effect_origin": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["task_id", "parent_task_id"],
                                "properties": {
                                    "task_id": {"type": "string", "minLength": 1, "maxLength": 512},
                                    "parent_task_id": {"type": "string", "minLength": 1, "maxLength": 512}
                                }
                            }
                        },
                        "dependentRequired": {
                            "effect_origin": ["preparation"]
                        }
                    }
                }
            }
        })
    })
}

fn recovery_refused(msg: impl Into<String>) -> RpcError {
    RpcError::custom("RecoveryRefused", msg)
}

pub fn recovery_command_id_op(payload: &Value) -> RpcResult<Value> {
    let source = payload.get("source").and_then(Value::as_str).unwrap_or("");
    let source_attempt = payload
        .get("source_attempt")
        .and_then(Value::as_str)
        .unwrap_or("");
    let predecessor = payload
        .get("predecessor")
        .and_then(Value::as_str)
        .unwrap_or("");
    let material = if predecessor == source_attempt {
        source.to_owned()
    } else {
        format!("{source}:{predecessor}")
    };
    Ok(Value::String(format!(
        "goal-recovery-{}",
        sha256_hex(material.as_bytes())
    )))
}

pub fn recovery_validate_source_run_op(payload: &Value) -> RpcResult<Value> {
    let run = payload.get("run").and_then(Value::as_object);
    let ok = run.is_some_and(|r| {
        r.get("status").and_then(Value::as_str) == Some("error")
            && r.get("error").and_then(Value::as_object).is_some_and(|e| {
                e.get("kind").and_then(Value::as_str) == Some("worker_lost")
                    && e.get("source").and_then(Value::as_str)
                        == Some("orchestration.startup_recovery")
            })
    });
    if !ok {
        return Err(recovery_refused(
            "Only a restart-interrupted Goal can be rebound",
        ));
    }
    Ok(json!({"ok": true}))
}

pub fn recovery_prepare_config_op(payload: &Value) -> RpcResult<Value> {
    let mut cfg = payload
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(limits) = payload.get("limits") {
        cfg.insert("executionLimits".to_owned(), limits.clone());
    }
    let has_model_ref = cfg.get("modelRef").is_some_and(|v| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
    });
    if has_model_ref {
        cfg.remove("_pinned_provider_id");
    }
    for k in ["flowDefinition", "flowBuiltin", "flowId"] {
        cfg.remove(k);
    }
    cfg.insert("autopilot".to_owned(), Value::Bool(true));
    cfg.insert("autopilotEnabled".to_owned(), Value::Bool(true));
    cfg.insert("planMode".to_owned(), Value::Bool(false));
    if let Some(mi) = payload.get("max_iterations") {
        cfg.insert("autopilotMaxIterations".to_owned(), mi.clone());
    }
    Ok(Value::Object(cfg))
}

// ── Account journal sequence verification (`account_journal.py`) ─────────────

pub fn account_journal_validate_sequence_op(payload: &Value) -> RpcResult<Value> {
    let events = payload
        .get("events")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let metadata = payload
        .get("metadata")
        .and_then(Value::as_object)
        .ok_or_else(|| recovery_refused("Goal account observations could not be verified"))?;
    let validated_frontiers = payload
        .get("validated_frontiers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let validated_seed = payload.get("validated_seed").and_then(Value::as_object);

    let observed: Vec<&Value> = events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some(ACCOUNT_EVENT))
        .collect();
    if metadata
        .get("account_frontier_format")
        .and_then(Value::as_str)
        != Some(GOAL_ACCOUNT_FRONTIER_FORMAT)
    {
        if !observed.is_empty() {
            return Err(recovery_refused(
                "Goal account observations have no launch binding",
            ));
        }
        return Ok(json!({"frontier": Value::Null}));
    }

    let mut bound = false;
    let mut saw_effect_started = false;
    for event in events {
        match event.get("type").and_then(Value::as_str) {
            Some(ACCOUNT_EVENT) => bound = true,
            Some("execution_effect_started") => {
                saw_effect_started = true;
                if !bound {
                    return Err(recovery_refused(
                        "Goal account observations could not be verified",
                    ));
                }
            }
            _ => {}
        }
    }

    if observed.len() != validated_frontiers.len() {
        return Err(recovery_refused(
            "Goal account observations could not be verified",
        ));
    }

    let launch_id = metadata.get("launch_id").and_then(Value::as_str);
    let owner_user_id = metadata.get("owner_user_id").and_then(as_strict_i64);
    let task_id = metadata.get("task_id").and_then(Value::as_str);

    let mut previous: Option<&Value> = None;
    for (idx, (event, current)) in observed.iter().zip(validated_frontiers.iter()).enumerate() {
        let version = (idx as i64) + 1;
        if event.get("launch_id").and_then(Value::as_str) != launch_id {
            return Err(recovery_refused(
                "Goal account observations could not be verified",
            ));
        }
        let Some(cur_obj) = current.as_object() else {
            return Err(recovery_refused(
                "Goal account observations could not be verified",
            ));
        };
        let Some(snapshot) = cur_obj.get("snapshot").and_then(Value::as_object) else {
            return Err(recovery_refused(
                "Goal account observations could not be verified",
            ));
        };
        let is_bound = cur_obj.get("reason").and_then(Value::as_str) == Some("bound");
        if cur_obj.get("version").and_then(as_strict_i64) != Some(version)
            || snapshot.get("owner_user_id").and_then(as_strict_i64) != owner_user_id
            || snapshot.get("root_task_id").and_then(Value::as_str) != task_id
            || (version == 1) != is_bound
        {
            return Err(recovery_refused(
                "Goal account observations could not be verified",
            ));
        }
        if version == 1 {
            if let Some(seed) = validated_seed {
                let seed_match = seed.get("owner_user_id") == snapshot.get("owner_user_id")
                    && seed.get("limits").is_some_and(|sl| {
                        snapshot
                            .get("limits")
                            .is_some_and(|cl| json_schema_equal(sl, cl))
                    })
                    && ["tokens", "tool_calls", "model_ordinal", "tool_ordinal"]
                        .iter()
                        .all(|k| seed.get(*k) == snapshot.get(*k));
                if !seed_match {
                    return Err(recovery_refused(
                        "Goal account observations could not be verified",
                    ));
                }
            }
        }
        if let Some(prev) = previous {
            let prev_obj = prev.as_object().unwrap();
            let before = prev_obj["snapshot"].as_object().unwrap();
            let limits_same = snapshot.get("limits").is_some_and(|cl| {
                before
                    .get("limits")
                    .is_some_and(|bl| json_schema_equal(cl, bl))
            });
            let counter_regressed = ["tokens", "tool_calls", "model_ordinal", "tool_ordinal"]
                .iter()
                .any(|k| {
                    snapshot.get(*k).and_then(Value::as_u64).unwrap_or(0)
                        < before.get(*k).and_then(Value::as_u64).unwrap_or(0)
                });
            let child_regressed = cur_obj
                .get("child_ordinal")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                < prev_obj
                    .get("child_ordinal")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
            let usage_revived = before.get("usage_known") == Some(&Value::Bool(false))
                && snapshot.get("usage_known") == Some(&Value::Bool(true));
            if !limits_same || counter_regressed || child_regressed || usage_revived {
                return Err(recovery_refused(
                    "Goal account observations could not be verified",
                ));
            }
        }
        previous = Some(current);
    }

    if previous.is_none() && saw_effect_started {
        return Err(recovery_refused(
            "Goal effects have no acknowledged account frontier",
        ));
    }
    Ok(json!({
        "frontier": previous.cloned().unwrap_or(Value::Null),
    }))
}

pub fn account_journal_validate_settled_op(payload: &Value) -> RpcResult<Value> {
    let snapshot = payload.get("snapshot").and_then(Value::as_object);
    let owner_user_id = payload.get("owner_user_id").and_then(as_strict_i64);
    let Some(s) = snapshot else {
        return Err(recovery_refused(
            "Goal account is not a complete settled frontier",
        ));
    };
    if s.get("owner_user_id").and_then(as_strict_i64) != owner_user_id
        || s.get("complete") != Some(&Value::Bool(true))
        || s.get("settled") != Some(&Value::Bool(true))
        || s.get("usage_known") != Some(&Value::Bool(true))
    {
        return Err(recovery_refused(
            "Goal account is not a complete settled frontier",
        ));
    }
    Ok(json!({"ok": true}))
}

// ── Pending recovery positions & completed receipts (`pending_recovery.py`) ──

pub fn pending_journal_positions_op(payload: &Value) -> RpcResult<Value> {
    let source_cursor = payload.get("source_cursor").and_then(as_strict_i64);
    let Some(source_cursor) = source_cursor.filter(|&c| c >= 1) else {
        return Err(recovery_refused(
            "Goal claim requires a complete stored journal cursor",
        ));
    };
    let positioned = payload
        .get("positioned")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let pending_keys: HashSet<String> = payload
        .get("pending_agent_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let completed_keys: HashSet<String> = payload
        .get("completed_agent_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut launch: Option<i64> = None;
    let mut account: Option<i64> = None;
    let mut actors: Map<String, Value> = Map::new();
    let mut previous: i64 = -1;

    for pair in positioned {
        let Some(pa) = pair.as_array().filter(|a| a.len() == 2) else {
            return Err(recovery_refused(
                "Goal journal physical positions are missing or unordered",
            ));
        };
        let Some(seq) = as_strict_i64(&pa[0]) else {
            return Err(recovery_refused(
                "Goal journal physical positions are missing or unordered",
            ));
        };
        if !(previous < seq && seq < source_cursor) {
            return Err(recovery_refused(
                "Goal journal physical positions are missing or unordered",
            ));
        }
        previous = seq;
        let event = pa[1].as_object();
        let kind = event.and_then(|e| e.get("type")).and_then(Value::as_str);
        match kind {
            Some("execution_journal_start") => launch = Some(seq),
            Some(ACCOUNT_EVENT) => account = Some(seq),
            Some(
                k @ ("execution_effect_prepared"
                | "execution_effect_started"
                | "execution_effect_completed"),
            ) if event.and_then(|e| e.get("kind")).and_then(Value::as_str) == Some("agent") => {
                if let Some(ev_key) = event.and_then(|e| e.get("key")).and_then(Value::as_str) {
                    if k != "execution_effect_prepared" || pending_keys.contains(ev_key) {
                        actors.insert(ev_key.to_owned(), json!(seq));
                    }
                }
            }
            _ => {}
        }
    }

    let mut expected: HashSet<String> = pending_keys;
    expected.extend(completed_keys);
    let actor_keys: HashSet<String> = actors.keys().cloned().collect();
    if launch.is_none()
        || account.is_none()
        || launch.unwrap() >= account.unwrap()
        || actor_keys != expected
    {
        return Err(recovery_refused(
            "Goal journal positions do not cover its complete actor inventory",
        ));
    }
    Ok(json!({
        "source_cursor": source_cursor,
        "launch_sequence": launch.unwrap(),
        "account_sequence": account.unwrap(),
        "actors": Value::Object(actors),
    }))
}

pub fn pending_validate_completed_receipts_op(payload: &Value) -> RpcResult<Value> {
    let owner_user_id = payload.get("owner_user_id").and_then(as_strict_i64);
    let whole = payload
        .get("whole")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            recovery_refused("Pending Goal account does not cover its completed receipts")
        })?;
    let receipt_accounts = payload
        .get("receipt_accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for acct_val in receipt_accounts {
        let Some(acct) = acct_val.as_object() else {
            return Err(recovery_refused(
                "Pending Goal account does not cover its completed receipts",
            ));
        };
        let limits_ok = acct.get("limits").is_some_and(|al| {
            whole
                .get("limits")
                .is_some_and(|wl| json_schema_equal(al, wl))
        });
        let exceeds = ["tokens", "tool_calls", "model_ordinal", "tool_ordinal"]
            .iter()
            .any(|k| {
                acct.get(*k).and_then(Value::as_u64).unwrap_or(0)
                    > whole.get(*k).and_then(Value::as_u64).unwrap_or(0)
            });
        if acct.get("owner_user_id").and_then(as_strict_i64) != owner_user_id
            || !limits_ok
            || acct.get("usage_known") != Some(&Value::Bool(true))
            || exceeds
        {
            return Err(recovery_refused(
                "Pending Goal account does not cover its completed receipts",
            ));
        }
    }
    Ok(json!({"ok": true}))
}

// ── Prepared consumption join (`prepared_recovery.py`) ───────────────────────

pub fn prepared_join_consumed_op(payload: &Value) -> RpcResult<Value> {
    let events = payload
        .get("events")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut pending = payload
        .get("pending_agents")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let prepared_agents = payload
        .get("prepared_agents")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let schema = consumption_receipt_schema();
    let mut preparations: HashMap<String, Value> = HashMap::new();
    let mut witnesses: Map<String, Value> = Map::new();
    let mut started: HashSet<String> = HashSet::new();

    for raw_ev in events {
        let Some(raw_obj) = raw_ev.as_object() else {
            return Err(recovery_refused(
                "Goal consumed preparation evidence is invalid",
            ));
        };
        let mut ev_map = raw_obj.clone();
        ev_map.remove("seq");
        let ev_val = Value::Object(ev_map.clone());
        let kind = ev_map.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "execution_effect_prepared" && ev_map.contains_key("invocation_completion") {
            if let Some(inv_id) = ev_map.get("invocation_id").and_then(Value::as_str) {
                preparations.insert(inv_id.to_owned(), ev_val);
            }
        } else if kind == "execution_effect_started" || kind == "execution_effect_completed" {
            if let Some(inv_id) = ev_map.get("invocation_id").and_then(Value::as_str) {
                started.insert(inv_id.to_owned());
            }
        } else if kind == "execution_recovery_consumed" {
            if validate_schema(schema, schema, &ev_val).is_err() {
                return Err(recovery_refused(
                    "Goal consumed preparation evidence is invalid",
                ));
            }
            let actors = ev_map["actors"].as_array().unwrap();
            let rich: Vec<&Map<String, Value>> = actors
                .iter()
                .filter_map(Value::as_object)
                .filter(|a| a.contains_key("preparation"))
                .collect();
            if rich.is_empty() {
                continue;
            }
            let unique_sources: HashSet<&str> = actors
                .iter()
                .filter_map(|a| a.get("source_task_id").and_then(Value::as_str))
                .collect();
            if rich.len() != actors.len() || unique_sources.len() != actors.len() {
                return Err(recovery_refused(
                    "Goal consumed preparation evidence is invalid",
                ));
            }
            for actor_val in actors {
                let actor = actor_val.as_object().unwrap();
                let task = actor["target_task_id"].as_str().unwrap();
                let prepared = &actor["preparation"];
                let matches_prep = preparations
                    .get(task)
                    .is_some_and(|p| json_schema_equal(p, prepared));
                if witnesses.contains_key(task)
                    || started.contains(task)
                    || !matches_prep
                    || prepared.get("invocation_id").and_then(Value::as_str) != Some(task)
                {
                    return Err(recovery_refused(
                        "Goal consumed preparation evidence is invalid",
                    ));
                }
                witnesses.insert(task.to_owned(), actor_val.clone());
            }
        }
    }

    for (key, prep) in &prepared_agents {
        if let Some(inv_id) = prep.get("invocation_id").and_then(Value::as_str) {
            if witnesses.contains_key(inv_id) {
                pending.insert(key.clone(), prep.clone());
            }
        }
    }

    Ok(json!({
        "pending_agents": Value::Object(pending),
        "witnesses": Value::Object(witnesses),
    }))
}

// ── Pending actor claim digest, request, receipt (`pending_claim.py`) ────────

pub fn pending_claim_seed_digest_op(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let hex = canonical_sha256_utf8(value).map_err(RpcError::value_error)?;
    Ok(Value::String(hex))
}

pub fn pending_claim_build_request_op(payload: &Value) -> RpcResult<Value> {
    let source_run_id = payload
        .get("source_run_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let source_launch_id = payload
        .get("source_launch_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tenant_id = payload
        .get("tenant_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target_attempt_id = payload
        .get("target_attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let pending_frontier = payload
        .get("pending_account_frontier")
        .unwrap_or(&Value::Null);
    let fees_frontier = payload.get("fees_account_frontier").unwrap_or(&Value::Null);
    let fees_source_run_id = payload
        .get("fees_source_run_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let fees_source_launch_id = payload
        .get("fees_source_launch_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let positions = payload.get("positions").and_then(Value::as_object);
    let fees_actors = payload.get("fees_actors").and_then(Value::as_object);
    let pending_actors = payload.get("pending_actors").and_then(Value::as_object);
    let invoice = payload.get("invoice").unwrap_or(&Value::Null);

    let (Some(pos), Some(f_actors), Some(p_actors)) = (positions, fees_actors, pending_actors)
    else {
        return Err(recovery_refused(
            "Pending Goal claim lacks its complete positioned fee inventory",
        ));
    };
    let pos_actors = pos.get("actors").and_then(Value::as_object);
    let Some(pos_actors) = pos_actors else {
        return Err(recovery_refused(
            "Pending Goal claim lacks its complete positioned fee inventory",
        ));
    };
    let pos_keys: HashSet<&String> = pos_actors.keys().collect();
    let fee_keys: HashSet<&String> = f_actors.keys().collect();
    if fees_source_run_id != source_run_id
        || fees_source_launch_id != source_launch_id
        || !json_schema_equal(fees_frontier, pending_frontier)
        || pos_keys != fee_keys
    {
        return Err(recovery_refused(
            "Pending Goal claim lacks its complete positioned fee inventory",
        ));
    }

    let mut actors: Vec<(i64, Value)> = Vec::with_capacity(f_actors.len());
    for (key, observed_val) in f_actors {
        let Some(observed) = observed_val.as_object() else {
            return Err(recovery_refused(
                "Pending Goal claim actor evidence changed",
            ));
        };
        let Some(ev_seq) = pos_actors
            .get(key)
            .and_then(as_strict_i64)
            .filter(|&v| v >= 0)
        else {
            return Err(recovery_refused(
                "Pending Goal claim actor position or version is invalid",
            ));
        };
        let Some(reg_ver) = observed
            .get("registration_version")
            .and_then(as_strict_i64)
            .filter(|&v| v >= 1)
        else {
            return Err(recovery_refused(
                "Pending Goal claim actor position or version is invalid",
            ));
        };
        let mut row = Map::new();
        row.insert("event_sequence".to_owned(), json!(ev_seq));
        row.insert("registration_version".to_owned(), json!(reg_ver));
        if let Some(orig_val) = p_actors.get(key) {
            let Some(original) = orig_val.as_object() else {
                return Err(recovery_refused(
                    "Pending Goal claim actor evidence changed",
                ));
            };
            let orig_reg = original.get("registration_version").and_then(as_strict_i64);
            let orig_cp = original
                .get("frontier")
                .and_then(|f| f.get("version"))
                .and_then(as_strict_i64);
            let obs_cp = observed.get("checkpoint_version").and_then(as_strict_i64);
            let adm_eq = observed
                .get("admission")
                .zip(original.get("admission"))
                .is_some_and(|(a, b)| json_schema_equal(a, b));
            if !adm_eq || Some(reg_ver) != orig_reg || obs_cp != orig_cp {
                return Err(recovery_refused(
                    "Pending Goal claim actor evidence changed",
                ));
            }
            let Some(cp_ver) = obs_cp.filter(|&v| v >= 1) else {
                return Err(recovery_refused(
                    "Pending Goal claim actor position or version is invalid",
                ));
            };
            row.insert("checkpoint_version".to_owned(), json!(cp_ver));
        }
        actors.push((ev_seq, Value::Object(row)));
    }
    actors.sort_by_key(|(seq, _)| *seq);

    let launch = pos.get("launch_sequence").and_then(as_strict_i64);
    let account = pos.get("account_sequence").and_then(as_strict_i64);
    let cursor = pos.get("source_cursor").and_then(as_strict_i64);
    let (Some(launch), Some(account), Some(cursor)) = (launch, account, cursor) else {
        return Err(recovery_refused(
            "Pending Goal claim journal positions are invalid",
        ));
    };
    let unique_seqs: HashSet<i64> = actors.iter().map(|(s, _)| *s).collect();
    if !(0 <= launch && launch < account && account < cursor)
        || actors.iter().any(|(s, _)| *s >= cursor)
        || unique_seqs.len() != actors.len()
    {
        return Err(recovery_refused(
            "Pending Goal claim journal positions are invalid",
        ));
    }

    let actor_rows: Vec<Value> = actors.into_iter().map(|(_, v)| v).collect();
    let request = json!({
        "format": GOAL_CLAIM_FORMAT,
        "tenant_id": tenant_id,
        "source_run_id": source_run_id,
        "target_attempt_id": target_attempt_id,
        "source_cursor": cursor,
        "launch_sequence": launch,
        "account_sequence": account,
        "actors": actor_rows,
        "invoice": invoice,
    });
    let digest = canonical_sha256_utf8(&request).map_err(RpcError::value_error)?;
    Ok(json!({
        "request": request,
        "request_sha256": digest,
    }))
}

pub fn pending_claim_verify_receipt_op(payload: &Value) -> RpcResult<Value> {
    let receipt = payload.get("receipt").and_then(Value::as_object);
    let request = payload.get("request").and_then(Value::as_object);
    let expected_run_id = payload
        .get("goal_run_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target_attempt_id = payload
        .get("target_attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let account_version = payload.get("account_version").and_then(as_strict_i64);
    let expected_actors: HashMap<String, i64> = payload
        .get("expected_actors")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), as_strict_i64(v)?)))
                .collect()
        })
        .unwrap_or_default();

    let (Some(rec), Some(req)) = (receipt, request) else {
        return Err(recovery_refused(
            "Native Goal claim acknowledgement is missing or differs",
        ));
    };
    let req_fp =
        canonical_sha256_utf8(&Value::Object(req.clone())).map_err(RpcError::value_error)?;
    let Some(body) = rec.get("native_actor_claim").and_then(Value::as_object) else {
        return Err(recovery_refused(
            "Native Goal claim acknowledgement is missing or differs",
        ));
    };
    let Some(rows) = body.get("actors").and_then(Value::as_array) else {
        return Err(recovery_refused(
            "Native Goal claim acknowledgement is missing or differs",
        ));
    };
    let invoice_eq = body
        .get("invoice")
        .zip(req.get("invoice"))
        .is_some_and(|(a, b)| json_schema_equal(a, b));
    let mut seen_tids: HashSet<String> = HashSet::new();
    let rows_ok = rows.len() == expected_actors.len()
        && rows.iter().all(|row| {
            let Some(ro) = row.as_object() else {
                return false;
            };
            let Some(tid) = ro.get("task_id").and_then(Value::as_str) else {
                return false;
            };
            let Some(&exp_sv) = expected_actors.get(tid) else {
                return false;
            };
            let Some(sv) = ro.get("source_version").and_then(as_strict_i64) else {
                return false;
            };
            let Some(ver) = ro.get("version").and_then(as_strict_i64) else {
                return false;
            };
            sv == exp_sv && ver == sv + 1 && seen_tids.insert(tid.to_owned())
        });
    if rec.get("type").and_then(Value::as_str) != Some("execution_recovery_claim")
        || rec.get("successor_run_id").and_then(Value::as_str) != Some(expected_run_id)
        || body.get("format").and_then(Value::as_str) != Some(GOAL_CLAIM_FORMAT)
        || body.get("request_sha256").and_then(Value::as_str) != Some(req_fp.as_str())
        || body.get("target_attempt_id").and_then(Value::as_str) != Some(target_attempt_id)
        || body.get("source_cursor").and_then(as_strict_i64)
            != req.get("source_cursor").and_then(as_strict_i64)
        || body.get("account_version").and_then(as_strict_i64) != account_version
        || !invoice_eq
        || !rows_ok
        || seen_tids.len() != expected_actors.len()
    {
        return Err(recovery_refused(
            "Native Goal claim acknowledgement is missing or differs",
        ));
    }
    Ok(json!({"ok": true}))
}

// ── Journal publisher handoff checks (`journal_publication.py`) ──────────────

pub fn journal_publisher_validate_handoff_op(payload: &Value) -> RpcResult<Value> {
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let owner = payload.get("owner").and_then(as_strict_i64);
    let account_version = payload
        .get("account_version")
        .and_then(as_strict_i64)
        .unwrap_or(0);
    let frontiers = payload.get("frontiers").and_then(Value::as_array);
    let Some(frontiers) = frontiers.filter(|f| !f.is_empty()) else {
        return Err(recovery_refused(
            "Goal native handoff has no matching journal binding",
        ));
    };
    for (idx, cut) in frontiers.iter().enumerate() {
        let offset = (idx as i64) + 1;
        let ok = cut.as_object().is_some_and(|c| {
            c.get("version").and_then(as_strict_i64) == Some(account_version + offset)
                && c.get("reason").and_then(Value::as_str) == Some("actor_rebound")
                && c.get("snapshot")
                    .and_then(Value::as_object)
                    .is_some_and(|s| {
                        s.get("root_task_id").and_then(Value::as_str) == Some(task_id)
                            && s.get("owner_user_id").and_then(as_strict_i64) == owner
                    })
        });
        if !ok {
            return Err(recovery_refused(
                "Goal native handoff account sequence or owner changed",
            ));
        }
    }
    Ok(json!({"count": frontiers.len()}))
}

// ── Native recovery configuration & bounds (`native_recovery.py`) ────────────

pub fn native_recovery_validate_config_op(payload: &Value) -> RpcResult<Value> {
    let check_bound = |key: &str| -> RpcResult<Option<u64>> {
        match payload.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => match as_strict_u64(v).filter(|&n| n > 0) {
                Some(n) => Ok(Some(n)),
                None => Err(RpcError::value_error(
                    "native Goal recovery requires synchronous storage and positive bounds",
                )),
            },
        }
    };
    let header = check_bound("header_bytes")?;
    let snapshot = check_bound("snapshot_bytes")?;
    let _identity = check_bound("identity_bytes")?;
    let evidence = check_bound("evidence_bytes")?;
    let _timeout = check_bound("io_timeout_ms")?;
    for v in [header, snapshot, evidence].into_iter().flatten() {
        if v > CHECKPOINT_DOCUMENT_MAX_BYTES {
            return Err(RpcError::value_error(
                "native Goal recovery exceeds checkpoint document capacity",
            ));
        }
    }
    // Keep unused warning away if canonical_json_utf8 isn't called directly here
    let _ = canonical_json_utf8(&Value::Null);
    let _ = GOAL_RUN_CREATED_BY;
    Ok(json!({"ok": true}))
}

pub fn native_recovery_compute_bounds_op(payload: &Value) -> RpcResult<Value> {
    let timeout_ms: u64 = match payload.get("io_timeout_ms").and_then(as_strict_u64) {
        Some(t) => t,
        None => {
            let sec_val = payload
                .get("request_timeout_seconds")
                .unwrap_or(&Value::Null);
            let Some(sec) = sec_val.as_f64().filter(|&f| {
                !sec_val.is_boolean() && f.is_finite() && f > 0.0 && f <= (u64::MAX as f64) / 1000.0
            }) else {
                return Err(RpcError::value_error(
                    "native Goal recovery requires selected storage I/O policy",
                ));
            };
            let ceil_f = (sec * 1000.0).ceil();
            if !ceil_f.is_finite() || ceil_f >= 18_446_744_073_709_551_616.0 {
                return Err(RpcError::value_error(
                    "native Goal recovery storage I/O policy exceeds protocol range",
                ));
            }
            ceil_f as u64
        }
    };
    let frame_bytes = payload
        .get("frame_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let config_bytes = payload
        .get("configuration_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let doc_bytes = frame_bytes.min(CHECKPOINT_DOCUMENT_MAX_BYTES);
    let header_bytes = payload
        .get("header_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(doc_bytes);
    let snapshot_bytes = payload
        .get("snapshot_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(doc_bytes);
    let identity_bytes = payload
        .get("identity_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(frame_bytes);
    let evidence_bytes = payload
        .get("evidence_bytes")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| config_bytes.min(CHECKPOINT_DOCUMENT_MAX_BYTES));
    Ok(json!({
        "header_bytes": header_bytes,
        "snapshot_bytes": snapshot_bytes,
        "identity_bytes": identity_bytes,
        "evidence_bytes": evidence_bytes,
        "io_timeout_ms": timeout_ms,
    }))
}
