//! Pure-Rust JSON RPC dispatcher for `tofu-scheduler-cli` (single-shot and
//! streaming `jsonl` daemon).

use serde_json::{json, Value};

use crate::authority::{self, ActorSummary};
use crate::calendar::{self, UtcParts};
use crate::config;
use crate::contract::{self, RpcError};
use crate::cron;
use crate::executor;
use crate::manager;
use crate::proactive::{self, Predicate};
use crate::process_runner;
use crate::timer;
use crate::tool_defs;
use crate::wake;

fn req_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value(format!("missing string field '{key}'")))
}

fn opt_str<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_str_option<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn req_i64(payload: &Value, key: &str) -> Result<i64, RpcError> {
    payload
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value(format!("missing integer field '{key}'")))
}

fn opt_i64(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn opt_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn req_utc_parts(payload: &Value, key: &str) -> Result<UtcParts, RpcError> {
    let arr = payload
        .get(key)
        .and_then(Value::as_array)
        .filter(|a| a.len() == 7)
        .ok_or_else(|| RpcError::value(format!("expected 7-element UTC tuple for '{key}'")))?;
    let y = arr[0]
        .as_i64()
        .ok_or_else(|| RpcError::value("invalid year"))? as i32;
    let mo = arr[1]
        .as_u64()
        .ok_or_else(|| RpcError::value("invalid month"))? as u32;
    let d = arr[2]
        .as_u64()
        .ok_or_else(|| RpcError::value("invalid day"))? as u32;
    let h = arr[3]
        .as_u64()
        .ok_or_else(|| RpcError::value("invalid hour"))? as u32;
    let mi = arr[4]
        .as_u64()
        .ok_or_else(|| RpcError::value("invalid minute"))? as u32;
    let s = arr[5]
        .as_u64()
        .ok_or_else(|| RpcError::value("invalid second"))? as u32;
    let us = arr[6]
        .as_u64()
        .ok_or_else(|| RpcError::value("invalid microsecond"))? as u32;
    Ok((y, mo, d, h, mi, s, us))
}

fn utc_parts_to_json(parts: Option<UtcParts>) -> Value {
    match parts {
        None => Value::Null,
        Some((y, mo, d, h, mi, s, us)) => json!([y, mo, d, h, mi, s, us]),
    }
}

fn str_vec<'a>(payload: &'a Value, key: &str) -> Option<Vec<&'a str>> {
    let arr = payload.get(key)?.as_array()?;
    Some(arr.iter().filter_map(Value::as_str).collect())
}

fn pairs_from_value(value: Option<&Value>) -> Vec<(String, String)> {
    let Some(val) = value else {
        return Vec::new();
    };
    if let Some(arr) = val.as_array() {
        return arr
            .iter()
            .filter_map(|item| {
                let pair = item.as_array()?;
                if pair.len() != 2 {
                    return None;
                }
                let k = match &pair[0] {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let v = match &pair[1] {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                Some((k, v))
            })
            .collect();
    }
    if let Some(obj) = val.as_object() {
        return obj
            .iter()
            .map(|(k, v)| {
                let vs = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                (k.clone(), vs)
            })
            .collect();
    }
    Vec::new()
}

pub fn dispatch_op(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "ping" => Ok(json!({"pong": true, "version": env!("CARGO_PKG_VERSION")})),
        "contract.snapshot" => Ok(contract::contract_snapshot()),

        // ── Cron ──
        "cron.validate" => {
            let expr = payload
                .get("expression")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::value("Cron expression must be a string of at most 160 characters")
                })?;
            let sets = cron::validate_cron_expression(expr).map_err(RpcError::value)?;
            let lists: Vec<Vec<i32>> = sets.into_iter().map(|s| s.into_iter().collect()).collect();
            Ok(json!(lists))
        }
        "cron.parse_field" => {
            let field = req_str(payload, "field")?;
            let min_val = req_i64(payload, "min_val")? as i32;
            let max_val = req_i64(payload, "max_val")? as i32;
            let vals: Vec<i32> = cron::parse_field(field, min_val, max_val)
                .map_err(RpcError::value)?
                .into_iter()
                .collect();
            Ok(json!(vals))
        }
        "cron.matches" => {
            let expr = req_str(payload, "expression")?;
            let matched = cron::cron_matches_fields(
                expr,
                req_i64(payload, "minute")? as i32,
                req_i64(payload, "hour")? as i32,
                req_i64(payload, "day")? as i32,
                req_i64(payload, "month")? as i32,
                req_i64(payload, "weekday")? as i32,
            )
            .map_err(RpcError::value)?;
            Ok(json!(matched))
        }
        "cron.next_run" => {
            let expr = req_str(payload, "expression")?;
            let next = cron::next_cron_run_parts(
                expr,
                req_i64(payload, "year")? as i32,
                req_i64(payload, "month")? as u32,
                req_i64(payload, "day")? as u32,
                req_i64(payload, "hour")? as u32,
                req_i64(payload, "minute")? as u32,
                opt_i64(payload, "max_lookahead_days", 366),
            )
            .map_err(RpcError::value)?;
            Ok(match next {
                None => Value::Null,
                Some((y, mo, d, h, mi)) => json!([y, mo, d, h, mi]),
            })
        }
        "cron.previous_run" => {
            let expr = req_str(payload, "expression")?;
            let prev = cron::previous_cron_run_parts(
                expr,
                req_i64(payload, "year")? as i32,
                req_i64(payload, "month")? as u32,
                req_i64(payload, "day")? as u32,
                req_i64(payload, "hour")? as u32,
                req_i64(payload, "minute")? as u32,
                opt_i64(payload, "max_lookback_days", 366),
            )
            .map_err(RpcError::value)?;
            Ok(match prev {
                None => Value::Null,
                Some((y, mo, d, h, mi)) => json!([y, mo, d, h, mi]),
            })
        }
        "cron.scheduled_occurrence" => {
            let schedule = opt_str(payload, "schedule");
            let occ = cron::scheduled_occurrence_parts(
                schedule,
                req_i64(payload, "year")? as i32,
                req_i64(payload, "month")? as u32,
                req_i64(payload, "day")? as u32,
                req_i64(payload, "hour")? as u32,
                req_i64(payload, "minute")? as u32,
            )
            .map_err(RpcError::value)?;
            Ok(json!(occ))
        }
        "cron.describe" => {
            let expr = req_str(payload, "expression")?;
            Ok(json!(cron::describe_cron(expr)))
        }

        // ── Calendar ──
        "calendar.validate" => {
            let expr = req_str(payload, "expression")?;
            let tz = req_str(payload, "timezone")?;
            let fields = calendar::validate_calendar_schedule(expr, tz).map_err(RpcError::value)?;
            Ok(json!([
                fields.minutes.into_iter().collect::<Vec<_>>(),
                fields.hours.into_iter().collect::<Vec<_>>(),
                fields.days.into_iter().collect::<Vec<_>>(),
                fields.months.into_iter().collect::<Vec<_>>(),
                fields.weekdays.into_iter().collect::<Vec<_>>(),
            ]))
        }
        "calendar.next_after" => {
            let expr = req_str(payload, "expression")?;
            let tz = req_str(payload, "timezone")?;
            let (y, mo, d, h, mi, s, us) = req_utc_parts(payload, "clock")?;
            let res =
                calendar::next_after(expr, tz, y, mo, d, h, mi, s, us).map_err(RpcError::value)?;
            Ok(utc_parts_to_json(res))
        }
        "calendar.latest_between" => {
            let expr = req_str(payload, "expression")?;
            let tz = req_str(payload, "timezone")?;
            let after = req_utc_parts(payload, "after")?;
            let through = req_utc_parts(payload, "through")?;
            let res =
                calendar::latest_between(expr, tz, after, through).map_err(RpcError::value)?;
            Ok(utc_parts_to_json(res))
        }
        "calendar.due_slot" => {
            let expr = req_str(payload, "expression")?;
            let tz = req_str(payload, "timezone")?;
            let after = req_utc_parts(payload, "after")?;
            let now = req_utc_parts(payload, "now")?;
            let catch_up = req_str(payload, "catch_up")?;
            let res =
                calendar::due_slot(expr, tz, after, now, catch_up).map_err(RpcError::value)?;
            Ok(utc_parts_to_json(res))
        }

        // ── Authority ──
        "authority.row_scope" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            let wake_type =
                opt_str_option(payload, "project_wake_type").unwrap_or(contract::PROJECT_WAKE_TYPE);
            let service_types = str_vec(payload, "service_task_types");
            let sched_types = str_vec(payload, "schedulable_task_types");
            let role_types = str_vec(payload, "role_create_task_types");
            let grant_key =
                opt_str_option(payload, "creator_grant_key").unwrap_or(contract::CREATOR_GRANT_KEY);
            let grant_ver = opt_i64(payload, "grant_version", contract::GRANT_VERSION);
            let creator_roles = str_vec(payload, "creator_roles");
            let scope = authority::row_scope_with_config(
                row,
                wake_type,
                service_types
                    .as_deref()
                    .unwrap_or(&contract::SERVICE_TASK_TYPES),
                sched_types
                    .as_deref()
                    .unwrap_or(&contract::SCHEDULABLE_TASK_TYPES),
                role_types
                    .as_deref()
                    .unwrap_or(&contract::ROLE_CREATE_TASK_TYPES),
                grant_key,
                grant_ver,
                creator_roles.as_deref().unwrap_or(&contract::CREATOR_ROLES),
            )?;
            Ok(json!(scope))
        }
        "authority.read_grant" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            let wake_type =
                opt_str_option(payload, "project_wake_type").unwrap_or(contract::PROJECT_WAKE_TYPE);
            let role_types = str_vec(payload, "role_create_task_types");
            let grant_key =
                opt_str_option(payload, "creator_grant_key").unwrap_or(contract::CREATOR_GRANT_KEY);
            let grant_ver = opt_i64(payload, "grant_version", contract::GRANT_VERSION);
            let creator_roles = str_vec(payload, "creator_roles");
            let grant = authority::read_grant_with_config(
                row,
                wake_type,
                role_types
                    .as_deref()
                    .unwrap_or(&contract::ROLE_CREATE_TASK_TYPES),
                grant_key,
                grant_ver,
                creator_roles.as_deref().unwrap_or(&contract::CREATOR_ROLES),
            )?;
            Ok(grant.unwrap_or(Value::Null))
        }
        "authority.encode_grant" => {
            if let Some(node_val) = payload.get("node") {
                let node = authority::parse_tagged_json_node(node_val)?;
                return Ok(json!(authority::encode(&node)));
            }
            let grant = payload.get("grant").unwrap_or(&Value::Null);
            Ok(json!(authority::encode_json_value(grant)))
        }
        "authority.owner_paused" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            let key =
                opt_str_option(payload, "owner_pause_key").unwrap_or(contract::OWNER_PAUSE_KEY);
            Ok(json!(authority::owner_paused_with_key(row, key)?))
        }
        "authority.attribution" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(authority::attribution(row)?.unwrap_or(Value::Null))
        }
        "authority.creator_fields" => {
            let row = payload.get("row");
            authority::creator_fields(row)
        }
        "authority.project_grant" => {
            let actor = payload
                .get("actor")
                .ok_or_else(|| RpcError::value("missing actor"))?;
            let summary = ActorSummary {
                role: opt_str(actor, "role").to_owned(),
                conversation_id: opt_str(actor, "conversation_id").to_owned(),
                task_id: opt_str(actor, "task_id").to_owned(),
                turn_id: opt_str_option(actor, "turn_id").map(str::to_owned),
                attempt_id: opt_str_option(actor, "attempt_id").map(str::to_owned),
                project_path: opt_str_option(actor, "project_path").map(str::to_owned),
                coordinator_id: opt_str_option(actor, "coordinator_id").map(str::to_owned),
                binding_revision: actor.get("binding_revision").and_then(Value::as_i64),
                assignment_id: opt_str_option(actor, "assignment_id").map(str::to_owned),
                request_attempt_id: opt_str_option(actor, "request_attempt_id").map(str::to_owned),
            };
            authority::project_grant(
                &summary,
                opt_str(payload, "reason"),
                opt_str_option(payload, "workspace"),
            )
        }
        "authority.project_wake_task_id" => Ok(json!(authority::project_wake_task_id(
            req_i64(payload, "owner")?,
            req_str(payload, "creator_conversation_id")?,
            req_str(payload, "idempotency_key")?,
        ))),
        "authority.agent_task_id" => Ok(json!(authority::agent_task_id(
            req_i64(payload, "owner")?,
            req_str(payload, "creator_conversation_id")?,
            req_str(payload, "idempotency_key")?,
        ))),
        "authority.require_control" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            authority::require_control(
                req_str(payload, "actor_role")?,
                opt_str_option(payload, "actor_project_path"),
                opt_str_option(payload, "actor_assignment_id"),
                row,
                payload.get("same_project").and_then(Value::as_bool),
            )
        }
        "authority.evaluate_creator_state" => Ok(authority::evaluate_creator_state(
            req_str(payload, "role")?,
            payload.get("record").unwrap_or(&Value::Null),
            opt_str_option(payload, "creator_conversation_id"),
        )),
        "authority.resolve_actor" => {
            authority::resolve_actor(payload.get("facts").unwrap_or(payload))
        }

        // ── Wake / Watchdog / Digest ──
        "wake.render_notice" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            let grant = payload.get("grant").unwrap_or(&Value::Null);
            Ok(json!(
                wake::render_wake_notice(task, grant).map_err(RpcError::value)?
            ))
        }
        "wake.notice_subject" => {
            let text = req_str(payload, "text")?;
            Ok(json!(
                wake::wake_notice_subject(text).map_err(RpcError::value)?
            ))
        }
        "wake.occurrence" => Ok(json!(wake::wake_occurrence(
            opt_str(payload, "schedule"),
            req_str(payload, "now_minute")?,
        ))),
        "wake.command_id" => Ok(json!(wake::project_wake_command_id(
            req_i64(payload, "owner")?,
            req_str(payload, "task_id")?,
            req_str(payload, "occurrence")?,
        ))),
        "wake.premise" => {
            let binding = payload.get("binding").unwrap_or(&Value::Null);
            let grant = payload.get("grant").unwrap_or(&Value::Null);
            Ok(json!(
                wake::project_wake_premise(binding, grant).map_err(RpcError::value)?
            ))
        }
        "wake.outcome" => {
            let (action, result) = wake::project_wake_outcome(
                req_str(payload, "coordinator_id")?,
                req_str(payload, "disposition")?,
            );
            Ok(json!([action, result]))
        }
        "wake.evaluate_worker_grant" => Ok(wake::evaluate_worker_grant(
            opt_str_option(payload, "error_text"),
            opt_bool(payload, "transient", false),
            opt_bool(payload, "revoked", false),
        )),
        "wake.prepare_delivery" => wake::prepare_delivery(
            req_i64(payload, "owner")?,
            payload.get("task").unwrap_or(&Value::Null),
            payload.get("grant").unwrap_or(&Value::Null),
            req_str(payload, "occurrence")?,
        )
        .map_err(RpcError::value),
        "watchdog.review_notice" => {
            let counts = pairs_from_value(payload.get("counts"));
            Ok(json!(wake::watchdog_review_notice(
                req_str(payload, "kind")?,
                opt_str(payload, "command"),
                &counts,
            )))
        }
        "watchdog.command_id" => {
            let occurrence = opt_str_option(payload, "occurrence")
                .or_else(|| opt_str_option(payload, "minute"))
                .ok_or_else(|| RpcError::value("missing string field 'occurrence'"))?;
            Ok(json!(manager::watchdog_review_command_id(
                req_i64(payload, "owner")?,
                req_str(payload, "task_id")?,
                occurrence,
            )))
        }
        "watchdog.outcome" => {
            let counts = pairs_from_value(payload.get("counts"));
            let (accepted, text) =
                wake::watchdog_review_outcome(req_str(payload, "disposition")?, &counts);
            Ok(json!([accepted, text]))
        }
        "digest.project_name" => Ok(json!(wake::digest_project_name(opt_str_option(
            payload, "path"
        )))),
        "digest.stamp" => {
            let millis = payload.get("milliseconds").and_then(|v| match v {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            });
            Ok(json!(match millis {
                Some(m) => wake::digest_stamp_millis(m),
                None => "\u{2014}".to_owned(),
            }))
        }
        "digest.select_deliveries" => {
            let projects = payload
                .get("projects")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(wake::digest_select_deliveries(projects)))
        }
        "digest.select_silent" => {
            let projects = payload
                .get("projects")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(wake::digest_select_silent(projects)))
        }

        // ── Proactive & Shared Predicates ──
        "proactive.reconcile" => {
            let pred = payload.get("predicate").and_then(|p| {
                if p.is_null() {
                    None
                } else {
                    Some(Predicate {
                        matched: p.get("matched").and_then(Value::as_bool),
                        exit_code: opt_i64(p, "exit_code", -1),
                        error_note: opt_str(p, "error_note").to_owned(),
                    })
                }
            });
            let outcome = proactive::reconcile(
                req_str(payload, "kind")?,
                pred.as_ref(),
                payload.get("llm_ready").and_then(Value::as_bool),
                opt_bool(payload, "llm_available", false),
                opt_i64(payload, "current_streak", 0),
                opt_i64(payload, "fallback_streak", 0),
                opt_i64(payload, "promotion_threshold", 3),
                opt_i64(payload, "fallback_threshold", 3),
                opt_bool(payload, "allow_promotion", true),
                opt_bool(payload, "allow_demotion", true),
            );
            Ok(outcome.to_json())
        }
        "proactive.derive_condition_kind" => Ok(json!(proactive::derive_condition_kind(
            opt_str(payload, "check_instruction"),
            opt_str(payload, "condition_command"),
        ))),
        "proactive.derive_scheduled_condition_kind" => {
            Ok(json!(proactive::derive_scheduled_condition_kind(
                opt_str(payload, "task_type"),
                opt_str(payload, "condition_command"),
            )))
        }
        "proactive.validate_condition_regex" => {
            proactive::validate_condition_regex(
                opt_str(payload, "condition_command"),
                opt_str(payload, "condition_regex"),
            )
            .map_err(RpcError::value)?;
            Ok(Value::Null)
        }
        "proactive.classify_predicate" => Ok(proactive::classify_predicate_result(
            opt_str(payload, "stdout"),
            opt_str(payload, "stderr"),
            payload.get("returncode").and_then(Value::as_i64),
            opt_str(payload, "error"),
            opt_bool(payload, "timed_out", false),
            opt_bool(payload, "cancelled", false),
            opt_str(payload, "regex"),
        )),
        "proactive.fence_untrusted" => Ok(json!(proactive::fence_untrusted(
            opt_str(payload, "text"),
            opt_str_option(payload, "label").unwrap_or("DATA"),
        ))),
        "proactive.build_poll_system_prompt" => Ok(json!(proactive::build_poll_system_prompt(
            req_str(payload, "decision_key")?,
            opt_bool(payload, "tools_available", false),
            opt_str(payload, "extra_rules"),
        ))),
        "proactive.parse_json_decision" => {
            let content = payload.get("content").and_then(Value::as_str);
            let key = opt_str_option(payload, "key").unwrap_or("ready");
            let (flag, reason) = proactive::parse_json_decision(content, key)?;
            Ok(json!([flag, reason]))
        }
        "proactive.build_status_report" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            let running = payload
                .get("running")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let target_conv = payload.get("target_conv").filter(|v| !v.is_null());
            Ok(json!(proactive::build_status_report(
                task,
                running,
                opt_str(payload, "target_conv_id"),
                target_conv,
                opt_bool(payload, "conv_error", false),
                req_str(payload, "now_display")?,
            )))
        }
        "proactive.build_poll_messages" => Ok(proactive::build_proactive_poll_messages(
            opt_str(payload, "instruction"),
            opt_str(payload, "status"),
        )),
        "proactive.poll_append_request" => {
            let (op_name, req_payload, cmd_id) = proactive::poll_append_request(
                req_str(payload, "task_id")?,
                req_str(payload, "decision")?,
                opt_str(payload, "reason"),
                opt_str(payload, "model"),
                opt_i64(payload, "tokens_used", 0),
                opt_str(payload, "status_snapshot"),
                opt_str(payload, "execution_task_id"),
                opt_str_option(payload, "tier").unwrap_or("llm"),
                opt_i64(payload, "predicate_matched", -1),
                opt_i64(payload, "llm_agreed", -1),
                req_i64(payload, "user_id")?,
                req_str(payload, "now_text")?,
            );
            Ok(json!([op_name, req_payload, cmd_id]))
        }
        "proactive.turn_request" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            let res = proactive::proactive_turn_request(task, req_str(payload, "now_text")?)?;
            Ok(res.unwrap_or(Value::Null))
        }
        "proactive.count_trailing_ambiguous" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(proactive::count_trailing_ambiguous_code_polls(rows)))
        }
        "proactive.predicate_status" => Ok(json!(proactive::predicate_status(
            payload.get("matched").and_then(Value::as_bool),
            opt_i64(payload, "exit_code", -1),
            opt_str(payload, "error_note"),
            opt_str(payload, "output"),
        ))),
        "proactive.reconcile_update_fields" => {
            let outcome_val = payload
                .get("outcome")
                .ok_or_else(|| RpcError::value("missing outcome"))?;
            let outcome = proactive::Outcome {
                authoritative_ready: opt_bool(outcome_val, "authoritative_ready", false),
                tier: opt_str(outcome_val, "tier").to_owned(),
                new_kind: opt_str(outcome_val, "new_kind").to_owned(),
                new_streak: opt_i64(outcome_val, "new_streak", 0),
                new_fallback_streak: opt_i64(outcome_val, "new_fallback_streak", 0),
                predicate_matched: opt_i64(outcome_val, "predicate_matched", -1),
                llm_agreed: opt_i64(outcome_val, "llm_agreed", -1),
                fallback_to_llm: opt_bool(outcome_val, "fallback_to_llm", false),
                promoted: opt_bool(outcome_val, "promoted", false),
                demoted: opt_bool(outcome_val, "demoted", false),
                note: opt_str(outcome_val, "note").to_owned(),
            };
            Ok(proactive::reconcile_update_fields(
                req_str(payload, "id_key")?,
                req_str(payload, "id_val")?,
                req_i64(payload, "user_id")?,
                req_str(payload, "now_text")?,
                req_str(payload, "kind")?,
                opt_i64(payload, "current_streak", 0),
                &outcome,
                opt_str_option(payload, "expected_status"),
            )
            .unwrap_or(Value::Null))
        }
        "proactive.should_auto_disable" => {
            let (disable, reason) = proactive::should_auto_disable(
                payload.get("task").unwrap_or(&Value::Null),
                req_str(payload, "now_local_naive")?,
                req_str(payload, "now_utc_rfc3339")?,
            );
            Ok(json!({"disable": disable, "reason": reason}))
        }
        "proactive.poll_update_fields" => Ok(proactive::poll_update_fields(
            req_str(payload, "decision")?,
            opt_str(payload, "reason"),
            req_str(payload, "now_text")?,
            payload.get("current").unwrap_or(&Value::Null),
        )),
        "proactive.execution_update_fields" => Ok(proactive::execution_update_fields(
            req_str(payload, "execution_task_id")?,
            req_str(payload, "now_text")?,
            payload.get("current").unwrap_or(&Value::Null),
        )),
        "proactive.parse_streak_threshold" => {
            let (val, err) = proactive::parse_streak_threshold(
                opt_str_option(payload, "raw"),
                opt_i64(payload, "default", 3),
            );
            Ok(json!({"value": val, "error": err}))
        }
        "proactive.reconcile_poll" => {
            let pred = payload.get("predicate").and_then(|p| {
                if p.is_null() {
                    None
                } else {
                    Some(Predicate {
                        matched: p.get("matched").and_then(Value::as_bool),
                        exit_code: opt_i64(p, "exit_code", -1),
                        error_note: opt_str(p, "error_note").to_owned(),
                    })
                }
            });
            let rows = payload
                .get("poll_log_rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(proactive::reconcile_poll(
                req_str(payload, "id_key")?,
                req_str(payload, "id_val")?,
                req_i64(payload, "user_id")?,
                req_str(payload, "kind")?,
                opt_i64(payload, "current_streak", 0),
                rows,
                pred.as_ref(),
                payload.get("llm_ready").and_then(Value::as_bool),
                opt_bool(payload, "llm_available", false),
                opt_i64(payload, "promotion_threshold", 3),
                opt_i64(payload, "fallback_threshold", 3),
                opt_bool(payload, "allow_promotion", true),
                opt_bool(payload, "allow_demotion", true),
                req_str(payload, "now_iso")?,
                opt_str_option(payload, "expected_status"),
                opt_str_option(payload, "cmd_prefix").unwrap_or("scheduler.reconcile"),
                opt_str(payload, "cmd_suffix"),
            ))
        }
        "proactive.finalize_poll_llm_response" => Ok(proactive::finalize_poll_llm_response(
            opt_str_option(payload, "content"),
            payload.get("usage").unwrap_or(&Value::Null),
            opt_str_option(payload, "key").unwrap_or("act"),
        )),
        "proactive.finalize_proactive_poll" => Ok(proactive::finalize_proactive_poll(
            req_str(payload, "task_id")?,
            req_i64(payload, "user_id")?,
            req_str(payload, "kind")?,
            payload.get("reconcile_outcome").filter(|v| !v.is_null()),
            opt_bool(payload, "llm_should_act", false),
            opt_str(payload, "llm_reason"),
            opt_i64(payload, "tokens_used", 0),
            opt_str(payload, "status_snapshot"),
            req_str(payload, "now_iso")?,
            opt_i64(payload, "current_poll_count", 0),
        )),
        "proactive.finalize_proactive_execution" => Ok(proactive::finalize_proactive_execution(
            req_str(payload, "task_id")?,
            req_i64(payload, "user_id")?,
            opt_str_option(payload, "exec_task_id"),
            opt_str(payload, "reason"),
            opt_i64(payload, "tokens_used", 0),
            opt_str(payload, "status_snapshot"),
            opt_str_option(payload, "tier").unwrap_or("llm"),
            opt_i64(payload, "predicate_matched", -1),
            opt_i64(payload, "llm_agreed", -1),
            req_str(payload, "now_iso")?,
            opt_i64(payload, "current_exec_count", 0),
        )),

        // ── Config & Turn Dispatch ──
        "config.capture_continuation_policy" => Ok(config::capture_continuation_policy(
            payload.get("config").unwrap_or(&Value::Null),
        )),
        "config.continuation_policy" => Ok(config::continuation_policy(
            payload.get("tools_config").unwrap_or(&Value::Null),
        )),
        "config.extract_continuation_tools_config" => {
            Ok(config::extract_continuation_tools_config(
                payload.get("parent_config").unwrap_or(&Value::Null),
            ))
        }
        "config.assemble_task_config" => Ok(config::assemble_task_config(
            payload.get("tools_config").unwrap_or(&Value::Null),
            payload.get("conv_settings").unwrap_or(&Value::Null),
            payload.get("conversation").unwrap_or(&Value::Null),
        )),
        "config.validate_swarm_overrides" => {
            config::validate_swarm_continuation_overrides(
                payload.get("tools_config").unwrap_or(&Value::Null),
                payload.get("overrides").unwrap_or(&Value::Null),
            )
            .map_err(RpcError::value)?;
            Ok(Value::Null)
        }
        "dispatch.prepare_turn" => config::prepare_turn_dispatch(
            req_i64(payload, "user_id")?,
            opt_str(payload, "command_id"),
            payload.get("user_message").unwrap_or(&Value::Null),
            payload.get("tools_config").unwrap_or(&Value::Null),
            opt_str(payload, "turn_kind"),
        ),
        "dispatch.classify_outcome" => Ok(config::classify_turn_outcome(
            payload.get("outcome").unwrap_or(&Value::Null),
        )),
        "config.prepare_swarm_settings" => config::prepare_swarm_settings(
            payload.get("settings").unwrap_or(&Value::Null),
            payload.get("tools_config").unwrap_or(&Value::Null),
            payload.get("overrides").unwrap_or(&Value::Null),
        )
        .map_err(RpcError::value),
        "dispatch.build_create_turn_request" => Ok(config::build_create_turn_request(
            req_str(payload, "command_id")?,
            payload.get("projection").unwrap_or(&Value::Null),
            payload.get("task_config").unwrap_or(&Value::Null),
            req_str(payload, "kind")?,
            opt_str_option(payload, "input_actor").unwrap_or("human"),
            opt_str_option(payload, "input_kind").unwrap_or("input"),
            payload.get("parent_turn_id"),
            opt_bool(payload, "require_parent_is_lane_tail", false),
            opt_bool(payload, "require_parent_not_stopped", false),
            opt_str(payload, "inject_mode"),
        )),

        // ── Manager ──
        "manager.claim_column" => {
            let task = payload.get("task").unwrap_or(&Value::Null);
            Ok(json!(manager::claim_column(
                task.get("task_type").and_then(Value::as_str)
            )))
        }
        "manager.task_owner_user_id" => Ok(json!(manager::task_owner_user_id_from_value(
            payload.get("task").unwrap_or(&Value::Null)
        )?)),
        "manager.require_agent_command" => {
            manager::require_agent_command(opt_str(payload, "command")).map_err(RpcError::value)?;
            Ok(Value::Null)
        }
        "manager.require_code_exec_allowed" => {
            manager::require_code_exec_allowed(
                opt_str(payload, "task_type"),
                opt_bool(payload, "allow_code_exec", true),
            )
            .map_err(RpcError::value)?;
            Ok(Value::Null)
        }
        "manager.require_schedulable_type_change" => {
            manager::require_schedulable_type_change(
                opt_str(payload, "current_type"),
                opt_str(payload, "new_type"),
                opt_bool(payload, "allow_code_exec", true),
            )
            .map_err(RpcError::value)?;
            Ok(Value::Null)
        }
        "manager.validate_schedule" => {
            manager::validate_schedule(req_str(payload, "schedule")?, req_str(payload, "now_iso")?)
                .map_err(RpcError::value)?;
            Ok(Value::Null)
        }
        "manager.claim_request" => {
            let (op_name, req_payload, cmd_id) = manager::claim_request(
                payload.get("task").unwrap_or(&Value::Null),
                req_str(payload, "now_text")?,
                req_str(payload, "claimant")?,
                payload.get("minimum_interval").unwrap_or(&json!(55)),
            )?;
            Ok(json!([op_name, req_payload, cmd_id]))
        }
        "manager.claim_outcome" => Ok(json!(manager::claim_outcome(
            payload.get("result").unwrap_or(&Value::Null)
        ))),
        "manager.run_claimed_kind" => Ok(json!(manager::run_claimed_kind(opt_str(
            payload,
            "task_type"
        )))),
        "manager.thread_name" => Ok(json!(manager::thread_name(req_str(payload, "task_id")?))),
        "manager.run_result_request" => {
            let (op_name, req_payload, cmd_id) = manager::run_result_request(
                payload.get("task").unwrap_or(&Value::Null),
                opt_bool(payload, "success", false),
                opt_str(payload, "result"),
                req_str(payload, "now_text")?,
            )?;
            Ok(json!([op_name, req_payload, cmd_id]))
        }
        "manager.execution_log_entry" => manager::execution_log_entry(
            payload.get("task").unwrap_or(&Value::Null),
            opt_bool(payload, "success", false),
            opt_str(payload, "result"),
            req_str(payload, "now_text")?,
        ),
        "manager.format_code_output" => {
            let (ok, text) = manager::format_code_output(
                req_str(payload, "task_type")?,
                opt_str(payload, "stdout"),
                opt_str(payload, "stderr"),
                opt_i64(payload, "returncode", -1),
                opt_str_option(payload, "error"),
            );
            Ok(json!([ok, text]))
        }
        "manager.format_storage_backup" => Ok(json!(manager::format_storage_backup(
            payload.get("summary").unwrap_or(&Value::Null)
        )?)),
        "manager.format_storage_reclaim" => Ok(json!(manager::format_storage_reclaim(
            payload.get("result").unwrap_or(&Value::Null)
        )?)),
        "manager.format_reserve_reclaim" => Ok(json!(manager::format_reserve_reclaim(
            payload.get("result").unwrap_or(&Value::Null)
        ))),
        "manager.daily_report_result" => {
            let (ok, text) =
                manager::daily_report_result(payload.get("summary").unwrap_or(&Value::Null));
            Ok(json!([ok, text]))
        }
        "manager.sorted_json_result" => Ok(json!(manager::sorted_json_result(
            payload.get("summary").unwrap_or(&Value::Null)
        ))),
        "manager.format_optimizer_summary" => Ok(json!(manager::format_optimizer_summary(
            payload.get("summary").unwrap_or(&Value::Null)
        ))),
        "manager.prepare_create_task" => manager::prepare_create_task(
            req_i64(payload, "user_id")?,
            req_str(payload, "task_id")?,
            opt_str(payload, "name"),
            req_str(payload, "schedule")?,
            opt_str(payload, "command"),
            opt_str_option(payload, "task_type").unwrap_or("command"),
            opt_str(payload, "description"),
            opt_bool(payload, "notify_on_failure", true),
            opt_bool(payload, "notify_on_success", false),
            opt_i64(payload, "max_runtime", 300),
            opt_str(payload, "target_conv_id"),
            opt_str(payload, "source_conv_id"),
            payload.get("tools_config").unwrap_or(&Value::Null),
            opt_i64(payload, "max_executions", 0),
            opt_str(payload, "expires_at"),
            opt_str(payload, "condition_command"),
            opt_str(payload, "condition_regex"),
            payload.get("creator_grant"),
            opt_bool(payload, "allow_code_exec", true),
            req_str(payload, "now_iso")?,
        ),
        "manager.prepare_update_task" => Ok(manager::prepare_update_task(
            req_str(payload, "task_id")?,
            req_i64(payload, "user_id")?,
            payload.get("kwargs").unwrap_or(&Value::Null),
            payload.get("current").filter(|v| !v.is_null()),
            opt_bool(payload, "allow_code_exec", true),
            req_str(payload, "now_iso")?,
        )?
        .unwrap_or(Value::Null)),
        "manager.prepare_control_task" => manager::prepare_control_task(
            req_str(payload, "action")?,
            payload.get("row").unwrap_or(&Value::Null),
        ),
        "manager.validate_settle_execution" => {
            manager::validate_settle_execution(
                opt_str(payload, "status"),
                payload.get("now").unwrap_or(&Value::Null),
            )
            .map_err(RpcError::value)?;
            Ok(Value::Null)
        }
        "manager.validate_execution_lookup" => {
            let short_circuit =
                manager::validate_execution_lookup(payload.get("lookup").unwrap_or(&Value::Null))
                    .map_err(RpcError::value)?;
            Ok(json!(short_circuit))
        }
        "manager.enrich_listed_tasks" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(manager::enrich_listed_tasks(
                rows,
                req_str(payload, "now_iso")?
            )?))
        }
        "manager.evaluate_due_tasks" => {
            let tasks = payload
                .get("tasks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let startup: Vec<String> = payload
                .get("startup_task_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!(manager::evaluate_due_tasks(
                tasks,
                &startup,
                req_str(payload, "now_iso")?
            )?))
        }
        "manager.builtin_task_spec" => {
            Ok(manager::builtin_task_spec(req_str(payload, "key")?).unwrap_or(Value::Null))
        }
        "manager.service_task_metadata" => Ok(manager::service_task_metadata()),
        "manager.prepare_ensure_keyed_task" => Ok(manager::prepare_ensure_keyed_task(
            req_i64(payload, "owner_user_id")?,
            req_str(payload, "system_key")?,
            opt_str(payload, "name"),
            req_str(payload, "schedule")?,
            opt_str(payload, "command"),
            req_str(payload, "task_type")?,
            opt_str(payload, "description"),
            opt_i64(payload, "max_runtime", 300),
            opt_bool(payload, "enabled", true),
            opt_bool(payload, "reconcile_enabled", false),
            req_str(payload, "now_iso")?,
            opt_str(payload, "cmd_suffix"),
        )),
        "manager.finalize_settle_execution" => manager::finalize_settle_execution(
            req_i64(payload, "user_id")?,
            payload.get("execution_task_id").unwrap_or(&Value::Null),
            req_str(payload, "status")?,
            req_str(payload, "now")?,
            payload.get("lookup").unwrap_or(&Value::Null),
            opt_str(payload, "cmd_suffix"),
        )
        .map_err(RpcError::value),
        "manager.prepare_run_record" => manager::prepare_run_record(
            payload.get("task").unwrap_or(&Value::Null),
            opt_bool(payload, "success", false),
            opt_str(payload, "result"),
            req_str(payload, "now_text")?,
        ),
        "manager.filter_execution_log" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(manager::filter_execution_log(
                entries,
                req_i64(payload, "user_id")?,
                opt_str_option(payload, "task_id"),
                opt_i64(payload, "limit", 20),
            )))
        }
        "manager.task_principal_spec" => manager::task_principal_spec(
            payload.get("task").unwrap_or(&Value::Null),
            opt_str_option(payload, "system_scope"),
            payload.get("process_tenant_id"),
        ),
        "manager.plan_task_execution" => {
            let service_types: Vec<String> = payload
                .get("service_task_types")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            Ok(manager::plan_task_execution(
                req_str(payload, "task_type")?,
                opt_str(payload, "task_id"),
                opt_str(payload, "task_name"),
                opt_bool(payload, "allow_code_exec", true),
                opt_bool(payload, "backups_enabled", true),
                opt_bool(payload, "optimizer_enabled", true),
                opt_str_option(payload, "grant_workspace"),
                opt_bool(payload, "workspace_exists", true),
                &service_types,
            ))
        }
        "manager.plan_run_task_now" => Ok(manager::plan_run_task_now(
            payload.get("task").unwrap_or(&Value::Null),
            opt_bool(payload, "detect_only", false),
            req_str(payload, "now_iso")?,
        )),
        "manager.parse_stop_timeout" => {
            let (secs, invalid) = manager::parse_stop_timeout(payload.get("timeout"));
            Ok(json!({"seconds": secs, "invalid": invalid}))
        }
        "manager.bootstrap_plan" => Ok(json!(manager::bootstrap_plan(
            opt_bool(payload, "has_owner", false),
            opt_bool(payload, "backups_enabled", false),
        ))),

        // ── Tool Definitions ──
        "tool_defs.all" => Ok(tool_defs::all_tool_definitions()),
        "tool_defs.role_tools" => tool_defs::role_scheduler_tools(
            req_str(payload, "role")?,
            opt_bool(payload, "code_execution", false),
            payload
                .get("owner_delegation_schema")
                .filter(|v| !v.is_null()),
        )
        .map_err(RpcError::value),
        "tool_defs.project_role_surface" => {
            let tools = payload
                .get("tools")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            tool_defs::project_role_scheduler_surface(
                payload.get("cfg").unwrap_or(&Value::Null),
                tools,
                req_str(payload, "role")?,
                payload
                    .get("owner_delegation_schema")
                    .filter(|v| !v.is_null()),
            )
            .map_err(RpcError::value)
        }
        "tool_defs.without_current_conversation" => {
            let tools = payload
                .get("tools")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(
                tool_defs::schedule_tools_without_current_conversation(
                    tools,
                    req_str(payload, "reason")?,
                )
            ))
        }

        // ── Executor (owner + roles + await) ──
        "executor.coerce_int_arg" => {
            let (val, warn) = executor::coerce_int_arg(
                req_str(payload, "name")?,
                payload.get("raw"),
                req_i64(payload, "default")?,
            );
            Ok(json!({"value": val, "warning": warn}))
        }
        "executor.attribution_lines" => Ok(json!(executor::attribution_lines(
            payload.get("row").unwrap_or(&Value::Null)
        )?)),
        "executor.validate_owner_create" => match executor::validate_owner_schedule_create(
            payload.get("fn_args").unwrap_or(&Value::Null),
        ) {
            Ok(v) => Ok(json!({"ok": true, "data": v})),
            Err(msg) => Ok(json!({"ok": false, "error_text": msg})),
        },
        "executor.format_owner_create" => Ok(json!(executor::format_schedule_create_result(
            payload.get("task").unwrap_or(&Value::Null),
            opt_str(payload, "task_type"),
            opt_str(payload, "target_conv_id"),
            opt_i64(payload, "max_executions", 0),
            opt_str(payload, "expires_at"),
            req_str(payload, "now_iso")?,
        ))),
        "executor.format_owner_list" => {
            let tasks = payload
                .get("tasks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(executor::format_owner_schedule_list(tasks)?))
        }
        "executor.format_owner_log" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(executor::format_owner_execution_log(entries)))
        }
        "executor.validate_owner_update" => match executor::validate_owner_schedule_update(
            payload.get("updates").filter(|v| !v.is_null()),
        ) {
            Ok(()) => Ok(json!({"ok": true})),
            Err(msg) => Ok(json!({"ok": false, "error_text": msg})),
        },
        "executor.format_await_snapshot" => {
            let statuses: Vec<String> = payload
                .get("terminal_statuses")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!(executor::format_await_task_snapshot(
                payload.get("task").unwrap_or(&Value::Null),
                payload
                    .get("now_epoch")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                &statuses,
            )))
        }
        "executor.format_await_running_list" => {
            let running = payload
                .get("running")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(executor::format_await_running_list(running)))
        }
        "executor.role_same_task" => Ok(json!(executor::same_task(
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("stored").filter(|v| !v.is_null()),
            req_str(payload, "name")?,
            req_str(payload, "schedule")?,
            payload.get("grant").unwrap_or(&Value::Null),
            opt_str_option(payload, "command"),
        ))),
        "executor.format_role_list" => {
            let tasks = payload
                .get("tasks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let controlled: Vec<bool> = payload
                .get("controlled_flags")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
                .unwrap_or_default();
            Ok(json!(executor::format_role_schedule_list(
                tasks,
                &controlled
            )?))
        }
        "executor.validate_role_create" => executor::validate_role_create(
            req_str(payload, "actor_role")?,
            opt_bool(payload, "actor_code_execution", false),
            payload.get("arguments").unwrap_or(&Value::Null),
        ),
        "executor.format_role_create" => Ok(json!(executor::format_role_create_result(
            opt_bool(payload, "created", true),
            req_str(payload, "task_type")?,
            req_str(payload, "task_id")?,
            payload.get("row").unwrap_or(&Value::Null),
            req_str(payload, "actor_role")?,
            opt_str(payload, "actor_coordinator_id"),
            opt_str(payload, "actor_project_path"),
            opt_str_option(payload, "workspace"),
        ))),
        "executor.validate_role_manage_action" => {
            let (action, task_id) = executor::validate_role_manage_action(
                payload.get("arguments").unwrap_or(&Value::Null),
            )?;
            Ok(json!([action, task_id]))
        }
        "executor.validate_role_manage_control" => executor::validate_role_manage_control(
            req_str(payload, "actor_role")?,
            opt_str_option(payload, "actor_project_path"),
            opt_str_option(payload, "actor_assignment_id"),
            opt_bool(payload, "actor_code_execution", false),
            req_str(payload, "action")?,
            req_str(payload, "task_id")?,
            payload.get("row").unwrap_or(&Value::Null),
            payload.get("same_project").and_then(Value::as_bool),
        ),
        "executor.validate_role_update" => {
            executor::validate_role_update(
                payload.get("updates").filter(|v| !v.is_null()),
                payload.get("row").unwrap_or(&Value::Null),
                payload.get("grant").unwrap_or(&Value::Null),
                req_str(payload, "now_iso")?,
            )?;
            Ok(Value::Null)
        }
        "executor.format_role_log" => {
            let history = payload
                .get("history")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(executor::format_role_log(
                req_str(payload, "task_id")?,
                history
            )))
        }
        "executor.validate_role_delegated_precheck" => executor::validate_role_delegated_precheck(
            req_str(payload, "actor_role")?,
            payload.get("row").unwrap_or(&Value::Null),
            req_str(payload, "action")?,
            payload.get("arguments").unwrap_or(&Value::Null),
        ),
        "executor.prepare_role_create" => {
            let actor = payload
                .get("actor")
                .ok_or_else(|| RpcError::value("missing actor"))?;
            let summary = ActorSummary {
                role: opt_str(actor, "role").to_owned(),
                conversation_id: opt_str(actor, "conversation_id").to_owned(),
                task_id: opt_str(actor, "task_id").to_owned(),
                turn_id: opt_str_option(actor, "turn_id").map(str::to_owned),
                attempt_id: opt_str_option(actor, "attempt_id").map(str::to_owned),
                project_path: opt_str_option(actor, "project_path").map(str::to_owned),
                coordinator_id: opt_str_option(actor, "coordinator_id").map(str::to_owned),
                binding_revision: actor.get("binding_revision").and_then(Value::as_i64),
                assignment_id: opt_str_option(actor, "assignment_id").map(str::to_owned),
                request_attempt_id: opt_str_option(actor, "request_attempt_id").map(str::to_owned),
            };
            executor::prepare_role_create(
                req_i64(payload, "actor_owner")?,
                &summary,
                opt_bool(payload, "actor_code_execution", false),
                payload.get("arguments").unwrap_or(&Value::Null),
            )
        }
        "executor.format_role_manage_outcome" => {
            let update_keys: Vec<String> = payload
                .get("update_keys")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            executor::format_role_manage_outcome(
                req_str(payload, "action")?,
                req_str(payload, "task_id")?,
                opt_bool(payload, "changed", false),
                payload.get("run_success").and_then(Value::as_bool),
                opt_str(payload, "run_result"),
                &update_keys,
            )
        }
        "executor.role_delegated_check_prior" => executor::role_delegated_check_prior(
            req_str(payload, "task_id")?,
            req_str(payload, "scope")?,
            req_str(payload, "action")?,
            payload.get("prior").filter(|v| !v.is_null()),
        ),
        "executor.format_role_delegated_outcome" => {
            Ok(json!(executor::format_role_delegated_outcome(
                req_str(payload, "kind")?,
                req_str(payload, "task_id")?,
                opt_str(payload, "action"),
                opt_str(payload, "record_id"),
            )?))
        }
        "executor.role_refusal_format" => Ok(executor::role_refusal_format(
            opt_str_option(payload, "explicit_code"),
            opt_bool(payload, "is_value_error", false),
            opt_str(payload, "message"),
        )),
        "executor.validate_owner_tool" => Ok(executor::validate_owner_tool(
            payload.get("fn_args").unwrap_or(&Value::Null),
        )),
        "executor.format_owner_manage_result" => {
            let update_keys: Vec<String> = payload
                .get("update_keys")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!(executor::format_owner_manage_result(
                req_str(payload, "action")?,
                opt_str(payload, "task_id"),
                payload.get("run_success").and_then(Value::as_bool),
                opt_str(payload, "run_result"),
                opt_bool(payload, "changed", false),
                &update_keys,
            )))
        }
        "executor.prepare_await_action" => Ok(executor::prepare_await_action(
            payload.get("fn_args").unwrap_or(&Value::Null),
            opt_i64(payload, "max_wait_s", 60),
        )),
        "executor.format_await_outcome" => Ok(json!(executor::format_await_outcome(
            req_str(payload, "kind")?,
            opt_str(payload, "task_id"),
            opt_i64(payload, "timeout", 60),
            opt_str(payload, "snapshot"),
            opt_i64(payload, "poll_wait_cap_s", 60),
        ))),

        // ── Timer ──
        "timer.poll_system_prompt" => Ok(json!(timer::timer_poll_system_prompt())),
        "timer.continuation_command_id" => Ok(json!(timer::continuation_command_id(req_str(
            payload, "timer_id"
        )?))),
        "timer.poll_decision" => Ok(json!(timer::poll_decision(
            opt_bool(payload, "ready", false),
            opt_bool(payload, "parse_error", false),
            opt_str(payload, "poll_model"),
        ))),
        "timer.prepare_create" => timer::prepare_create_timer(
            req_i64(payload, "user_id")?,
            req_str(payload, "timer_id")?,
            opt_str(payload, "conv_id"),
            opt_str(payload, "check_instruction"),
            opt_str(payload, "continuation_message"),
            payload.get("poll_interval"),
            payload.get("max_polls"),
            opt_str(payload, "check_command"),
            payload.get("tools_config"),
            opt_str(payload, "source_task_id"),
            opt_str(payload, "condition_command"),
            opt_str(payload, "condition_regex"),
            req_str(payload, "now_iso")?,
        ),
        "timer.prepare_dispatch_failed" => Ok(timer::prepare_dispatch_failed_update(
            req_str(payload, "timer_id")?,
            req_i64(payload, "user_id")?,
            opt_str(payload, "reason"),
            req_str(payload, "now_iso")?,
        )),
        "timer.build_continuation_message" => Ok(timer::build_continuation_message(
            req_str(payload, "timer_id")?,
            opt_str(payload, "continuation_message"),
            req_str(payload, "now_iso")?,
        )),
        "timer.classify_continuation_dispatch" => Ok(timer::classify_continuation_dispatch(
            req_str(payload, "disposition")?,
        )),
        "timer.prepare_triggered_update" => Ok(timer::prepare_triggered_update(
            req_str(payload, "timer_id")?,
            req_i64(payload, "user_id")?,
            req_str(payload, "delivery")?,
            opt_str(payload, "agentic_task_id"),
            req_str(payload, "now_iso")?,
        )),
        "timer.prepare_requeued_update" => Ok(timer::prepare_requeued_update(
            req_str(payload, "command_id")?,
            req_i64(payload, "user_id")?,
            req_str(payload, "now_iso")?,
        )
        .unwrap_or(Value::Null)),
        "timer.format_check_output" => Ok(json!(timer::format_check_command_output(
            opt_str(payload, "stdout"),
            opt_str(payload, "stderr"),
            opt_i64(payload, "returncode", -1),
            opt_str(payload, "error"),
        ))),
        "timer.plan_poll_tools" => {
            let clients = payload
                .get("browser_clients")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(timer::plan_poll_tools(
                payload.get("tools_config").unwrap_or(&Value::Null),
                clients,
            ))
        }
        "timer.truncate_tool_result" => {
            Ok(json!(timer::truncate_tool_result(opt_str(payload, "text"))))
        }
        "timer.build_poll_messages" => Ok(timer::build_timer_poll_messages(
            opt_str(payload, "check_instruction"),
            opt_str(payload, "check_command"),
            opt_str(payload, "cmd_output"),
            req_str(payload, "now_display")?,
            opt_i64(payload, "poll_count", 0),
        )),
        "timer.prepare_poll_commit" => Ok(timer::prepare_timer_poll_commit(
            req_str(payload, "timer_id")?,
            req_i64(payload, "user_id")?,
            req_str(payload, "now_iso")?,
            req_str(payload, "decision")?,
            opt_str(payload, "reason"),
            opt_str(payload, "check_output"),
            opt_i64(payload, "tokens_used", 0),
            opt_str(payload, "model"),
            opt_str(payload, "poll_id"),
            opt_str(payload, "raw_output"),
            opt_str_option(payload, "tier").unwrap_or("llm"),
            opt_i64(payload, "predicate_matched", -1),
            opt_i64(payload, "llm_agreed", -1),
            opt_str(payload, "fallback_hex"),
        )),
        "timer.prepare_create_tool" => match timer::prepare_timer_create_tool(
            payload.get("fn_args").unwrap_or(&Value::Null),
            payload.get("parent_config").unwrap_or(&Value::Null),
        ) {
            Ok(data) => Ok(json!({"ok": true, "data": data})),
            Err(msg) => Ok(json!({"ok": false, "error_text": msg})),
        },
        "timer.build_creation_handoff" => Ok(timer::build_timer_creation_handoff(
            payload.get("timer").unwrap_or(&Value::Null),
            opt_str(payload, "check_instruction"),
            opt_str(payload, "condition_command"),
            payload.get("round_num"),
            opt_str(payload, "tool_call_id"),
            payload
                .get("now_epoch")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        )),
        "timer.format_list" => {
            let timers = payload
                .get("timers")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(timer::format_timer_list(timers)))
        }
        "timer.format_status" => Ok(json!(timer::format_timer_status(
            req_str(payload, "timer_id")?,
            payload.get("timer").unwrap_or(&Value::Null),
        ))),
        "timer.format_log" => {
            let entries = payload
                .get("entries")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(timer::format_timer_log(
                req_str(payload, "timer_id")?,
                entries
            )))
        }
        "timer.prepare_status_transition" => timer::prepare_status_transition(
            req_str(payload, "timer_id")?,
            req_i64(payload, "user_id")?,
            req_str(payload, "kind")?,
            req_str(payload, "now_iso")?,
            opt_str(payload, "cmd_suffix"),
            opt_str(payload, "decision"),
            opt_str(payload, "reason"),
        ),
        "timer.prepare_poll_context" => Ok(timer::prepare_poll_context(
            payload.get("timer").unwrap_or(&Value::Null),
        )),
        "timer.extract_poll_round" => Ok(timer::extract_poll_round(
            opt_str_option(payload, "content"),
            payload.get("usage").unwrap_or(&Value::Null),
        )),
        "timer.prepare_poll_tool_exec" => Ok(timer::prepare_poll_tool_exec(
            req_str(payload, "timer_id")?,
            req_i64(payload, "owner_user_id")?,
            opt_str(payload, "browser_client_id"),
            req_str(payload, "fn_name")?,
            opt_str(payload, "fn_args_preview"),
        )),
        "timer.prepare_continuation_dispatch" => Ok(timer::prepare_continuation_dispatch(
            payload.get("timer").unwrap_or(&Value::Null),
            req_str(payload, "now_iso")?,
        )),
        "timer.resolve_continuation_dispatch" => Ok(timer::resolve_continuation_dispatch(
            req_str(payload, "timer_id")?,
            req_i64(payload, "user_id")?,
            req_str(payload, "disposition")?,
            opt_str(payload, "agentic_task_id"),
            req_str(payload, "now_iso")?,
        )),
        "timer.plan_poll_step" => Ok(timer::plan_poll_step(
            payload.get("timer").unwrap_or(&Value::Null),
            payload.get("max_polls_override").and_then(Value::as_i64),
        )),
        "timer.format_poll_exception" => {
            Ok(timer::format_poll_exception(opt_str(payload, "error")))
        }
        "timer.validate_manage_tool" => Ok(timer::validate_manage_tool(
            payload.get("fn_args").unwrap_or(&Value::Null),
        )),
        "timer.format_manage_outcome" => Ok(json!(timer::format_manage_outcome(
            req_str(payload, "action")?,
            opt_str(payload, "timer_id"),
            payload.get("data").unwrap_or(&Value::Null),
        ))),

        // ── Process Runner & Manual Detect ──
        "process_runner.prepare_run" => process_runner::prepare_run(
            opt_bool(payload, "is_principal", false),
            opt_str(payload, "principal_kind"),
            opt_str(payload, "principal_subject_id"),
            payload.get("owner_user_id"),
            payload.get("tenant_id"),
            opt_bool(payload, "has_scopes", false),
            opt_i64(payload, "max_runtime", 1),
            opt_str(payload, "job_id"),
            opt_str(payload, "job_type"),
        ),
        "process_runner.build_outcome" => process_runner::build_outcome(
            req_str(payload, "kind")?,
            payload.get("returncode").and_then(Value::as_i64),
            opt_str(payload, "stdout"),
            opt_str(payload, "stderr"),
            opt_i64(payload, "timeout_seconds", 1),
            payload
                .get("elapsed_s")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            payload.get("finished_base").unwrap_or(&Value::Null),
        ),
        "manual_detect.validate_primary" => {
            Ok(json!(process_runner::manual_detect_validate_primary(
                opt_bool(payload, "is_admission", false),
                opt_str(payload, "mode"),
                payload.get("owner_user_id").and_then(Value::as_i64),
                opt_i64(payload, "personal_user_id", 1),
                opt_bool(payload, "has_tenant", false),
            )))
        }
        "manual_detect.format_result" => Ok(process_runner::manual_detect_format_result(
            payload.get("success").and_then(Value::as_bool),
            opt_str(payload, "result"),
            opt_i64(payload, "max_chars", 4096).max(0) as usize,
        )),

        _ => Err(RpcError::value(format!(
            "unknown tofu-scheduler operation: '{op}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_ping_cron_and_calendar_round_trip() {
        let pong = dispatch_op("ping", &json!({})).unwrap();
        assert_eq!(pong["pong"], true);

        let desc = dispatch_op("cron.describe", &json!({"expression": "0 9 * * 1-5"})).unwrap();
        assert_eq!(desc, "at 09:00, on weekdays");

        let slot = dispatch_op(
            "calendar.next_after",
            &json!({
                "expression": "*/5 * * * *",
                "timezone": "Asia/Shanghai",
                "clock": [2026, 10, 3, 3, 0, 0, 0]
            }),
        )
        .unwrap();
        assert_eq!(slot, json!([2026, 10, 3, 3, 5, 0, 0]));
    }

    #[test]
    fn rpc_preserves_structured_error_types() {
        let err = dispatch_op(
            "authority.require_control",
            &json!({
                "actor_role": "worker",
                "row": {"id": "sys-1", "task_type": "storage_backup"}
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "SchedulerRefused");
        assert_eq!(err.code.as_deref(), Some("scheduler_system_scope"));
    }
}
