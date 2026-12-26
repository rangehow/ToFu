//! `operation_domains/timers`: durable scheduler timer operations
//! (`operations_pkg/_timers`, timer half).

pub(crate) mod py;

use serde_json::{json, Value};

use self::py::{bind, bind_get, column_str, document, int_get, int_or, py_strip, text_or};
use super::{register as add, OperationSpec, Registry};
use crate::codec::dump_param;
use crate::error::{fail, OpResult};
use crate::params;
use crate::payload::{integer, required_text, Payload};
use crate::session::{Session, SqlValue};

pub fn register(registry: &mut Registry) {
    add(registry, "timer.create", OperationSpec::command(true, timer_create));
    add(registry, "timer.cancel", OperationSpec::command(true, timer_cancel));
    add(registry, "timer.get", OperationSpec::query(timer_get));
    add(registry, "timer.list", OperationSpec::query(timer_list));
    add(registry, "timer.active.list_all", OperationSpec::query(timer_active_list_all));
    add(registry, "timer.active.count", OperationSpec::query(timer_active_count));
    add(registry, "timer.history", OperationSpec::query(timer_history));
    add(registry, "timer.update", OperationSpec::command(true, timer_update));
    add(registry, "timer.poll.append", OperationSpec::command(false, timer_poll_append));
    add(registry, "timer.poll.commit", OperationSpec::command(true, timer_poll_commit));
    add(registry, "timer.progress", OperationSpec::command(true, timer_progress));
    add(registry, "timer.poll.log", OperationSpec::query(timer_poll_log));
}

const TIMER_COLUMNS: &[&str] = &[
    "id",
    "user_id",
    "conv_id",
    "source_task_id",
    "check_instruction",
    "check_command",
    "continuation_message",
    "poll_interval",
    "max_polls",
    "poll_count",
    "status",
    "tools_config",
    "created_at",
    "updated_at",
    "triggered_at",
    "cancelled_at",
    "execution_task_id",
    "last_poll_at",
    "last_poll_decision",
    "last_poll_reason",
    "condition_kind",
    "condition_command",
    "condition_regex",
    "promotion_streak",
    "fallback_streak",
    "promoted_at",
    "origin",
];

const TIMER_NUMERIC: &[&str] =
    &["poll_interval", "max_polls", "poll_count", "promotion_streak", "fallback_streak", "user_id"];

fn timer_id(payload: &Payload) -> OpResult<String> {
    required_text(payload, "timer_id", 128)
}

fn timer_owner(payload: &Payload) -> OpResult<i64> {
    integer(payload, "user_id", None, Some(1), None)
}

fn timer_document(row: &crate::session::Row) -> OpResult<Value> {
    document(row, TIMER_COLUMNS, TIMER_NUMERIC)
}

fn columns() -> String {
    TIMER_COLUMNS.join(", ")
}

fn timer_get(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if let Some(transport) = payload.get("model_transport") {
        return model_transport::recover(session, payload, transport);
    }
    let timer = timer_id(payload)?;
    let owner = timer_owner(payload)?;
    let sql = format!("SELECT {} FROM storage_timers WHERE id = ? AND user_id = ?", columns());
    let Some(row) = session.fetch_one(&sql, &params![&timer, owner])? else {
        return Ok(Value::Null);
    };
    let mut document = timer_document(&row)?;
    if payload.get("creator_evidence") == Some(&Value::Bool(true)) && document["status"] == "active" {
        if let Some(evidence) = current_creator_evidence(session, owner, &timer, &document, false)? {
            document["creator_evidence"] = evidence;
        }
    }
    Ok(document)
}

fn current_creator_evidence(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    document: &Value,
    for_update: bool,
) -> OpResult<Option<Value>> {
    use tofu_contracts::timer_management::{
        matches_timer_creator_evidence, permits_timer_creator_evidence, CREATOR_EVIDENCE_NAMESPACE,
    };
    let conversation = document["conv_id"].as_str().unwrap_or("");
    let sql = "SELECT settings_json FROM storage_conversations WHERE id=? AND user_id=?";
    let params = params![conversation, owner];
    let settings =
        if for_update { session.fetch_one_for_update(sql, &params)? } else { session.fetch_one(sql, &params)? };
    let Some(settings) = settings else { return Ok(None) };
    let settings = crate::codec::load(settings.get("settings_json"))?;
    if !permits_timer_creator_evidence(conversation, &settings) {
        return Ok(None);
    }
    let read = Payload::from_iter([
        ("namespace".into(), json!(CREATOR_EVIDENCE_NAMESPACE)),
        ("key".into(), json!(format!("{owner}:{timer}"))),
    ]);
    let record = super::core::records::record_get_owned(session, &read)?;
    if record.is_null() {
        return Ok(None);
    }
    let evidence = &record["value"];
    if !document.as_object().is_some_and(|doc| matches_timer_creator_evidence(doc, evidence)) {
        return fail("database_integrity", "Timer creator evidence identity mismatch");
    }
    Ok(Some(evidence.clone()))
}

pub(crate) fn cancelled_evaluation_frontier(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    count: i64,
) -> OpResult<bool> {
    session.lock_key("timer", timer)?;
    let row = session.fetch_one_for_update(
        "SELECT id FROM storage_timers WHERE id=? AND user_id=? AND status='cancelled' AND poll_count=?",
        &params![timer, owner, count],
    )?;
    Ok(row.is_some())
}

fn timer_list(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let limit = integer(payload, "limit", Some(50), Some(1), Some(200))?;
    let user_id = timer_owner(payload)?;
    if payload.get("recovery_page").and_then(Value::as_bool) == Some(true) {
        let fields = &[
            "id",
            "status",
            "created_at",
            "last_poll_at",
            "last_poll_decision",
            "poll_count",
            "poll_interval",
            "max_polls",
            "condition_kind",
            "condition_command",
            "condition_regex",
        ];
        let base = format!("SELECT {} FROM storage_timers WHERE user_id=? AND status='active'", fields.join(", "),);
        let order = "ORDER BY created_at DESC, id DESC LIMIT ?";
        let rows = if let Some(before) = payload.get("before") {
            let Some(cursor) = before.as_object() else {
                return fail("database_invalid_payload", "Invalid timer recovery cursor");
            };
            let Some(created_at) = cursor.get("created_at").and_then(Value::as_str) else {
                return fail("database_invalid_payload", "Invalid timer recovery timestamp");
            };
            let id = timer_id(cursor)?;
            session.fetch_all(
                &format!("{base} AND (created_at, id) < (?, ?) {order}"),
                &params![user_id, created_at, &id, limit],
            )?
        } else {
            session.fetch_all(&format!("{base} {order}"), &params![user_id, limit])?
        };
        let rows = rows
            .iter()
            .map(|row| {
                let timer = document(row, fields, &["poll_count", "poll_interval", "max_polls"])?;
                Ok(tofu_contracts::timer_management::recovery_projection(&timer))
            })
            .collect::<OpResult<_>>()?;
        return Ok(Value::Array(rows));
    }
    let sql = format!(
        "SELECT {} FROM storage_timers WHERE user_id=? \
         ORDER BY CASE status WHEN 'active' THEN 0 ELSE 1 END, created_at DESC LIMIT ?",
        columns()
    );
    let rows = session.fetch_all(&sql, &params![user_id, limit])?;
    Ok(Value::Array(rows.iter().map(timer_document).collect::<OpResult<_>>()?))
}

fn timer_history(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let row = session.fetch_one(
        "SELECT 1 AS present FROM storage_timers WHERE user_id=? LIMIT 1",
        &params![timer_owner(payload)?],
    )?;
    Ok(Value::Bool(row.is_some()))
}

fn timer_active_list_all(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let limit = integer(payload, "limit", Some(200), Some(0), Some(2000))?;
    let sql = format!(
        "SELECT {} FROM storage_timers WHERE status='active' ORDER BY created_at ASC{}",
        columns(),
        if limit != 0 { " LIMIT ?" } else { "" }
    );
    let rows = if limit != 0 { session.fetch_all(&sql, &params![limit])? } else { session.fetch_all(&sql, &[])? };
    Ok(Value::Array(rows.iter().map(timer_document).collect::<OpResult<_>>()?))
}

fn timer_active_count(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let row = session.fetch_one(
        "SELECT COUNT(*) AS n FROM storage_timers WHERE user_id=? AND status='active'",
        &params![timer_owner(payload)?],
    )?;
    let count = match row {
        Some(row) => py::column_int_or_zero(row.require("n")?)?,
        None => return crate::error::internal("'NoneType' object is not subscriptable"),
    };
    Ok(Value::from(count))
}

fn timer_create(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if let Some(creation) = payload.get("literal_creation") {
        return timer_create_literal(session, payload, creation);
    }
    let timer_id = timer_id(payload)?;
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    for key in ["conv_id", "continuation_message"] {
        required_text(payload, key, if key != "conv_id" { 20000 } else { 256 })?;
    }
    let instruction = match payload.get("check_instruction") {
        None => String::new(),
        Some(Value::String(text)) if crate::payload::char_len(text) <= 20000 => text.clone(),
        Some(_) => return fail("database_protocol_error", "Invalid check_instruction"),
    };
    if py_strip(&instruction).is_empty() && py_strip(&required_text(payload, "condition_command", 20000)?).is_empty() {
        return fail("database_protocol_error", "Missing readiness condition");
    }
    session.lock_key("timer", &timer_id)?;
    if session.fetch_one("SELECT 1 FROM storage_timers WHERE id = ?", &params![&timer_id])?.is_some() {
        return fail("database_conflict", "Timer already exists");
    }
    let config = match payload.get("tools_config") {
        None => Value::Object(Default::default()),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => return fail("database_protocol_error", "Invalid timer tools_config"),
    };
    let mut fields: Vec<SqlValue> = Vec::with_capacity(TIMER_COLUMNS.len());
    for column in TIMER_COLUMNS {
        fields.push(match *column {
            "poll_count" | "promotion_streak" | "fallback_streak" => SqlValue::Integer(int_or(payload, column, 0)?),
            _ => SqlValue::Null,
        });
    }
    let poll_interval = integer(payload, "poll_interval", Some(60), Some(10), None)?;
    let max_polls = integer(payload, "max_polls", Some(120), Some(0), None)?;
    let tools_config = dump_param(&config)?;
    for (index, column) in TIMER_COLUMNS.iter().enumerate() {
        fields[index] = match *column {
            "poll_count" | "promotion_streak" | "fallback_streak" => fields[index].clone(),
            "id" => SqlValue::Text(timer_id.clone()),
            "user_id" => SqlValue::Integer(user_id),
            "poll_interval" => SqlValue::Integer(poll_interval),
            "max_polls" => SqlValue::Integer(max_polls),
            "tools_config" => tools_config.clone(),
            "status" => SqlValue::Text("active".into()),
            other => bind_get(payload, other, "")?,
        };
    }
    let columns = columns();
    let placeholders = vec!["?"; TIMER_COLUMNS.len()].join(", ");
    session.execute(&format!("INSERT INTO storage_timers ({columns}) VALUES ({placeholders})"), &fields)?;
    let row = session.fetch_one(&format!("SELECT {columns} FROM storage_timers WHERE id = ?"), &params![&timer_id])?;
    let Some(row) = row else { return crate::error::internal("created timer is missing") };
    session.hint_queue_changed();
    Ok(json!({"applied": true, "timer": timer_document(&row)?}))
}

fn timer_create_literal(session: &Session<'_>, payload: &Payload, creation: &Value) -> OpResult<Value> {
    use tofu_contracts::timer_management::{
        permits_literal_conversation, permits_literal_creation, permits_timer_creator_evidence, workspace_file_path,
        LiteralTimerCreation, CREATOR_EVIDENCE_NAMESPACE,
    };
    if payload.keys().any(|key| !matches!(key.as_str(), "user_id" | "literal_creation")) {
        return fail("database_protocol_error", "Conflicting literal timer creation fields");
    }
    let Ok(request) = serde_json::from_value::<LiteralTimerCreation>(creation.clone()) else {
        return fail("database_protocol_error", "Invalid literal timer creation");
    };
    if !request.valid() {
        return fail("database_protocol_error", "Invalid literal timer creation");
    }
    let owner = timer_owner(payload)?;
    let task_id = request.task_id();
    super::turns::require_owner_publication_claim(
        session,
        &request.attempt_id,
        &task_id,
        owner,
        &request.worker_claim,
    )?;
    let Some((config, settings, mode)) = super::turns::current_main_attempt(
        session,
        owner,
        &request.conversation_id,
        &request.turn_id,
        &request.attempt_id,
        &task_id,
    )?
    else {
        return fail("database_conflict", "Timer creation requires the current owner conversation attempt");
    };
    if mode != "conversation_executor"
        || !permits_literal_creation(&config)
        || !permits_literal_conversation(&request.conversation_id, &settings)
    {
        return fail("database_forbidden", "Timer creation requires an enabled owner conversation");
    }
    let evidence = permits_timer_creator_evidence(&request.conversation_id, &settings)
        .then(|| request.creator_evidence(owner as u64, None, &config))
        .flatten();
    if workspace_file_path(&request.arguments.condition_command).is_some() && evidence.is_none() {
        return fail("database_forbidden", "Timer file conditions require a managed owner workspace");
    }
    let now = tofu_contracts::utc::format_utc_iso8601(super::core::records::now_ms() / 1000);
    let fields = request.storage_fields(owner as u64, &now);
    let Some(fields_obj) = fields.as_object() else {
        return fail("database_integrity", "Timer creation fields must be an object");
    };
    let receipt = timer_create(session, fields_obj)?;
    if let Some(evidence) = evidence {
        let record = Payload::from_iter([
            ("namespace".into(), json!(CREATOR_EVIDENCE_NAMESPACE)),
            ("key".into(), json!(format!("{owner}:{}", request.timer_id))),
            ("expected_version".into(), json!(0)),
            ("value".into(), evidence),
        ]);
        super::core::records::record_put_owned(session, &record)?;
    }
    Ok(receipt)
}

fn timer_cancel(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let timer_id = timer_id(payload)?;
    let user_id = timer_owner(payload)?;
    session.lock_key("timer", &timer_id)?;
    let now = match payload.get("now") {
        None => SqlValue::Text(tofu_contracts::utc::format_utc_iso8601(crate::ops::core::records::now_ms() / 1000)),
        Some(value) if crate::json::truthy(value) => bind(value)?,
        _ => SqlValue::Text(String::new()),
    };
    let changed = session.execute(
        "UPDATE storage_timers SET status='cancelled', cancelled_at=?, updated_at=? \
         WHERE id=? AND user_id=? AND status='active'",
        &params![&now, &now, &timer_id, user_id],
    )?;
    if changed != 0 {
        if let Some(row) = session
            .fetch_one("SELECT poll_count FROM storage_timers WHERE id=? AND user_id=?", &params![&timer_id, user_id])?
        {
            super::worker_jobs::request_timer_evaluation_cancel(session, user_id, &timer_id, row.int("poll_count")?)?;
        }
        session.hint_queue_changed();
    }
    Ok(json!({"changed": changed != 0}))
}

const TIMER_UPDATE_ALLOWED: &[&str] = &[
    "poll_count",
    "last_poll_at",
    "last_poll_decision",
    "last_poll_reason",
    "status",
    "updated_at",
    "triggered_at",
    "execution_task_id",
    "cancelled_at",
    "promotion_streak",
    "fallback_streak",
    "promoted_at",
    "condition_kind",
];

fn deliver_timer(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if payload.keys().any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "delivery")) {
        return fail("database_protocol_error", "Unexpected timer delivery field");
    }
    let Some(delivery) = payload["delivery"].as_object().filter(|value| {
        value.keys().all(|key| matches!(key.as_str(), "config" | "now" | "expected_revision" | "only_if_ready"))
    }) else {
        return fail("database_protocol_error", "Invalid timer delivery");
    };
    let Some(config) = delivery.get("config").filter(|value| value.is_object()) else {
        return fail("database_protocol_error", "Timer delivery requires a configuration object");
    };
    let now = required_text(delivery, "now", 64)?;
    let expected_revision = delivery.get("expected_revision");
    if expected_revision.is_some_and(|revision| revision.as_u64().is_none()) {
        return fail("database_protocol_error", "Invalid timer conversation revision");
    }
    let only_if_ready = match delivery.get("only_if_ready") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        _ => return fail("database_protocol_error", "Invalid timer readiness requirement"),
    };
    let id = timer_id(payload)?;
    let owner = timer_owner(payload)?;
    session.lock_key("timer", &id)?;
    let timer = timer_get(session, payload)?;
    if timer.is_null() {
        return Ok(json!({"outcome":"missing"}));
    }
    let status = timer["status"].as_str().unwrap_or("");
    if status != "active" {
        return Ok(json!({"outcome":"inactive","status":status}));
    }
    if only_if_ready && timer["last_poll_decision"] != "ready" {
        return Ok(json!({"outcome":"not_ready"}));
    }
    if config["planMode"] == true {
        return Ok(json!({"outcome":"busy"}));
    }
    let conversation = timer["conv_id"].as_str().unwrap_or("");
    let exists = session
        .fetch_one("SELECT id FROM storage_conversations WHERE id=? AND user_id=?", &params![conversation, owner])?
        .is_some();
    let mut publication = Value::Null;
    let mut task = Value::Null;
    let outcome = if !exists {
        "target_missing"
    } else {
        if config["model"].as_str().is_none_or(str::is_empty) {
            return Ok(json!({"outcome":"model_missing"}));
        }
        let command = format!("timer:{id}");
        let message = format!(
            "⏱️ **[Timer Watcher Triggered — {id}]**\n\n{}",
            timer["continuation_message"].as_str().unwrap_or("")
        );
        let request = json!({
            "user_id":owner,"conversation_id":conversation,"command_id":command,
            "dispatch_mode":"conversation_executor","dispatch_worker":true,
            "kind":"timer_reply","require_lane_idle":true,
            "input_projection":{"content":message,"timestamp":now,"_timer":true,"_timerId":id},
            "config":config,"expected_conversation_revision":expected_revision
        });
        let operation = "turn.create_pair";
        let spec = &super::registry()[operation];
        let request = request.as_object().expect("owned Turn operation is an object");
        let result = match (spec.handler)(session, request) {
            Ok(result) => result,
            Err(crate::error::Failure::Storage(error))
                if matches!(error.code.as_str(), "turn_in_progress" | "turn_lane_advanced") =>
            {
                return Ok(json!({"outcome":"busy"}));
            }
            Err(error) => return Err(error),
        };
        task = result["attempt"]["taskId"].clone();
        if task.as_str().is_none_or(str::is_empty) {
            return fail("database_integrity", "Timer Turn has no bound worker");
        }
        publication = spec.after.expect("Turn operations publish")(session, operation, request, result)?;
        "started"
    };
    let status = if outcome == "target_missing" { "failed" } else { "triggered" };
    let decision = if outcome == "target_missing" { "dispatch_failed" } else { outcome };
    let changes = json!({
        "timer_id": id, "user_id": owner, "expected_status":"active", "status":status,
        "updated_at":now, "last_poll_decision":decision,
    });
    let mut changes = changes.as_object().expect("timer update is an object").clone();
    if outcome == "target_missing" {
        changes.insert("last_poll_reason".into(), json!("target conversation no longer exists"));
    } else {
        changes.insert("triggered_at".into(), json!(now));
        if !task.is_null() {
            changes.insert("execution_task_id".into(), task.clone());
        }
    }
    if timer_update(session, &changes)?["changed"] != true {
        return fail("database_conflict", "Timer changed during delivery");
    }
    let mut result = json!({"outcome":outcome,"execution_task_id":task});
    if only_if_ready {
        result["reason"] = json!(timer["last_poll_reason"].as_str().unwrap_or(""));
    }
    if publication["_storageCommitContract"].is_string() {
        publication["value"] = result;
        Ok(publication)
    } else {
        Ok(result)
    }
}

#[path = "timer_transport.rs"]
mod model_transport;

fn timer_update(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if let Some(recovery) = payload.get("paid_recover") {
        return model_transport::recover_paid_check(session, payload, recovery);
    }
    if let Some(value) = payload.get("paid_check") {
        return start_paid_check(session, payload, value);
    }
    if let Some(transport) = payload.get("model_transport") {
        return model_transport::execute(session, payload, transport);
    }
    if let Some(check) = payload.get("workspace_check") {
        return timer_workspace_check(session, payload, check);
    }
    if let Some(check) = payload.get("literal_check") {
        return timer_literal_check(session, payload, check);
    }
    if let Some(evaluation) = payload.get("evaluation") {
        if payload.keys().any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "evaluation")) {
            return fail("database_protocol_error", "Conflicting timer evaluation fields");
        }
        let Ok(admission) =
            serde_json::from_value::<tofu_contracts::timer_management::EvaluationAdmission>(evaluation.clone())
        else {
            return fail("database_protocol_error", "Invalid timer evaluation admission");
        };
        if !admission.valid() {
            return fail("database_protocol_error", "Invalid timer evaluation admission");
        }
        let timer_id = timer_id(payload)?;
        let owner = timer_owner(payload)?;
        session.lock_key("timer", &timer_id)?;
        let row = session.fetch_one_for_update(
            &format!("SELECT {} FROM storage_timers WHERE id=? AND user_id=?", columns()),
            &params![&timer_id, owner],
        )?;
        let Some(row) = row else {
            return Ok(json!({"outcome":"missing"}));
        };
        let timer = timer_document(&row)?;
        if let Some(outcome) = tofu_contracts::timer_management::evaluation_refusal(&timer, admission.poll_count) {
            return Ok(json!({"outcome":outcome}));
        }
        if let Some(payer) = &admission.payer {
            use tofu_contracts::timer_management::model_check_instruction;
            if model_check_instruction(&timer).is_none()
                || !payer.matches(owner as u64, &timer_id, admission.poll_count)
            {
                return fail("database_forbidden", "Model check requires the exact active owner payer");
            }
            super::identity::require_active_wallet_owner(session, &payer.wallet, owner)?;
            if let Some(price) = &payer.price {
                return admit_priced_evaluation(session, owner, &timer_id, &admission, payer, price);
            }
        }
        let admitted = super::worker_jobs::admit_timer_evaluation(session, owner, &timer_id, &admission)?;
        return Ok(json!({"outcome":if admitted {"admitted"} else {"already_admitted"}}));
    }
    if payload.contains_key("delivery") {
        return deliver_timer(session, payload);
    }
    let timer_id = timer_id(payload)?;
    let user_id = timer_owner(payload)?;
    let values: Vec<(&str, &Value)> =
        TIMER_UPDATE_ALLOWED.iter().filter_map(|key| payload.get(*key).map(|value| (*key, value))).collect();
    if values.is_empty() {
        return fail("database_protocol_error", "Empty timer update");
    }
    session.lock_key("timer", &timer_id)?;
    let assignments: Vec<String> = values.iter().map(|(key, _)| format!("{key} = ?")).collect();
    let expected_status = match payload.get("expected_status") {
        None | Some(Value::Null) => None,
        Some(_) => Some(required_text(payload, "expected_status", 32)?),
    };
    let mut params: Vec<SqlValue> = values.iter().map(|(_, value)| bind(value)).collect::<OpResult<_>>()?;
    params.push(SqlValue::Text(timer_id));
    params.push(SqlValue::Integer(user_id));
    let mut where_clause = String::from(" WHERE id = ? AND user_id = ?");
    if let Some(status) = expected_status {
        where_clause.push_str(" AND status = ?");
        params.push(SqlValue::Text(status));
    }
    let changed =
        session.execute(&format!("UPDATE storage_timers SET {}{where_clause}", assignments.join(", ")), &params)?;
    Ok(json!({"changed": changed != 0}))
}

fn start_paid_check(session: &Session<'_>, payload: &Payload, value: &Value) -> OpResult<Value> {
    use tofu_contracts::timer_management::{evaluation_refusal, model_check_instruction, PaidTimerCheck};
    let timer_id = timer_id(payload)?;
    let owner = timer_owner(payload)?;
    let request = serde_json::from_value::<PaidTimerCheck>(value.clone()).ok();
    let Some(request) = request.filter(|request| request.valid(owner as u64, &timer_id)) else {
        return fail("database_protocol_error", "Invalid paid timer check");
    };
    if payload.keys().any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "paid_check")) {
        return fail("database_protocol_error", "Conflicting paid timer check fields");
    }
    session.lock_key("timer", &timer_id)?;
    let row = session.fetch_one_for_update(
        &format!("SELECT {} FROM storage_timers WHERE id=? AND user_id=?", columns()),
        &params![&timer_id, owner],
    )?;
    let Some(row) = row else {
        return Ok(json!({"outcome":"missing"}));
    };
    let timer = timer_document(&row)?;
    if let Some(outcome) = evaluation_refusal(&timer, request.poll_count) {
        return Ok(json!({"outcome":outcome,"poll_count":timer["poll_count"]}));
    }
    if super::worker_jobs::timer_evaluation_admitted(session, owner, &timer_id, request.poll_count)? {
        return Ok(json!({"outcome":"already_admitted"}));
    }
    let payer = &request.payer;
    if model_check_instruction(&timer) != Some(request.instruction.as_str()) {
        return fail("database_forbidden", "Timer lost its exact active owner and instruction");
    }
    super::identity::require_active_wallet_owner(session, &payer.wallet, owner)?;
    let Some(price) = payer.price.as_ref() else {
        return fail("database_protocol_error", "Paid timer check requires a price witness");
    };
    let terms = verified_timer_price(session, owner, price)?;
    if !super::billing::timer_check_has_funds(session, &payer.wallet, terms.held_micro)? {
        return Ok(json!({"outcome":"insufficient_funds"}));
    }
    let admission = super::worker_jobs::start_timer_check(
        session,
        owner,
        &timer_id,
        request.poll_count,
        &request.worker_id,
        Some(payer.clone()),
    )?;
    if !reserve_priced_evaluation(session, owner, &timer_id, &admission, payer, &terms)? {
        return fail("database_conflict", "Timer wallet changed before Worker admission");
    }
    Ok(json!({"outcome":"admitted","evaluation":admission}))
}

fn verified_timer_price(
    session: &Session<'_>,
    owner: i64,
    price: &tofu_contracts::direct_model_pricing::DirectModelPriceWitness,
) -> OpResult<tofu_contracts::direct_model_pricing::DirectModelPriceTerms> {
    if !price.tenant_label.is_empty() {
        return fail("database_forbidden", "Timer model price escaped the SQLite owner");
    }
    let lookup = Payload::from_iter([("owner_user_id".into(), json!(owner)), ("tenant_id".into(), json!(""))]);
    let catalog = (super::registry()["model_routing.get"].handler)(session, &lookup)?;
    let Some(terms) = price.verified_terms(&catalog, owner as u64) else {
        return fail("database_forbidden", "Timer model price changed or is unavailable");
    };
    Ok(terms)
}

fn admit_priced_evaluation(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
    payer: &tofu_contracts::timer_management::ModelCheckPayer,
    price: &tofu_contracts::direct_model_pricing::DirectModelPriceWitness,
) -> OpResult<Value> {
    if super::worker_jobs::timer_evaluation_cursor(session, owner, timer, admission)? != 0 {
        return Ok(json!({"outcome":"already_admitted"}));
    }
    let terms = verified_timer_price(session, owner, price)?;
    if !reserve_priced_evaluation(session, owner, timer, admission, payer, &terms)? {
        return Ok(json!({"outcome":"insufficient_funds"}));
    }
    Ok(json!({"outcome":"admitted","held_micro":terms.held_micro}))
}

fn reserve_priced_evaluation(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
    payer: &tofu_contracts::timer_management::ModelCheckPayer,
    terms: &tofu_contracts::direct_model_pricing::DirectModelPriceTerms,
) -> OpResult<bool> {
    if !super::billing::apply_model_check_hold(session, payer, &admission.worker_claim, terms)? {
        return Ok(false);
    }
    if !super::worker_jobs::admit_timer_evaluation(session, owner, timer, admission)? {
        return fail("database_conflict", "Timer wallet hold lost its evaluation fence");
    }
    Ok(true)
}

fn timer_literal_check(session: &Session<'_>, payload: &Payload, check: &Value) -> OpResult<Value> {
    use tofu_contracts::timer_management::LiteralCheck;
    if payload.keys().any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "literal_check")) {
        return fail("database_protocol_error", "Conflicting literal timer check fields");
    }
    let Ok(request) = serde_json::from_value::<LiteralCheck>(check.clone()) else {
        return fail("database_protocol_error", "Invalid literal timer check");
    };
    if !request.valid() {
        return fail("database_protocol_error", "Invalid literal timer check");
    }
    commit_immediate_check(session, payload, &request, None)
}

fn timer_workspace_check(session: &Session<'_>, payload: &Payload, check: &Value) -> OpResult<Value> {
    use tofu_contracts::timer_management::WorkspaceFileCheck;
    if payload.keys().any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "workspace_check")) {
        return fail("database_protocol_error", "Conflicting workspace timer check fields");
    }
    let Ok(proof) = serde_json::from_value::<WorkspaceFileCheck>(check.clone()) else {
        return fail("database_protocol_error", "Invalid workspace timer check");
    };
    if !proof.valid() {
        return fail("database_protocol_error", "Invalid workspace timer check");
    }
    commit_immediate_check(session, payload, &proof.check, Some(&proof))
}

fn commit_immediate_check(
    session: &Session<'_>,
    payload: &Payload,
    request: &tofu_contracts::timer_management::LiteralCheck,
    workspace: Option<&tofu_contracts::timer_management::WorkspaceFileCheck>,
) -> OpResult<Value> {
    use tofu_contracts::timer_management::{
        evaluation_poll_id, evaluation_refusal, literal_condition, literal_due_at, literal_result,
        workspace_file_condition, workspace_file_result,
    };
    let id = timer_id(payload)?;
    let owner = timer_owner(payload)?;
    session.lock_key("timer", &id)?;
    let row = session.fetch_one_for_update(
        &format!("SELECT {} FROM storage_timers WHERE id=? AND user_id=?", columns()),
        &params![&id, owner],
    )?;
    let Some(row) = row else {
        return Ok(json!({"outcome":"missing"}));
    };
    let timer = timer_document(&row)?;
    if let Some(outcome) = evaluation_refusal(&timer, request.poll_count) {
        return Ok(json!({"outcome":outcome,"poll_count":timer["poll_count"]}));
    }
    let (ready, (decision, reason)) = if let Some(proof) = workspace {
        if workspace_file_condition(&timer).is_none()
            || timer["condition_command"] != proof.condition_command
            || current_creator_evidence(session, owner, &id, &timer, true)?.as_ref() != Some(&proof.creator_evidence)
        {
            return Ok(json!({"outcome":"unsupported"}));
        }
        (proof.ready, workspace_file_result(proof.ready))
    } else if let Some(ready) = literal_condition(&timer) {
        (ready, literal_result(ready))
    } else {
        return Ok(json!({"outcome":"unsupported"}));
    };
    let now_ms = super::core::records::now_ms() as u64;
    if request.due && literal_due_at(&timer).is_none_or(|due| due > now_ms) {
        return Ok(json!({"outcome":"not_due"}));
    }
    let evaluation =
        super::worker_jobs::start_timer_check(session, owner, &id, request.poll_count, &request.worker_id, None)?;
    let poll_time =
        if request.due { tofu_contracts::utc::format_timestamp_millis(now_ms) } else { request.now.clone() };
    let body = Payload::from_iter([
        ("timer_id".into(), json!(&id)),
        ("user_id".into(), json!(owner)),
        ("poll_time".into(), json!(poll_time)),
        ("poll_id".into(), json!(evaluation_poll_id(&id, request.poll_count))),
        ("decision".into(), json!(decision)),
        ("reason".into(), json!(reason)),
        ("tier".into(), json!("code")),
        ("predicate_matched".into(), json!(i64::from(ready))),
        (
            "evaluation".into(),
            json!({
                "poll_count": request.poll_count,
                "worker_claim": {
                    "worker_id": evaluation.worker_claim.worker_id,
                    "fencing_token": evaluation.worker_claim.fencing_token,
                },
            }),
        ),
    ]);
    timer_poll_commit(session, &body)?;
    Ok(json!({"outcome":decision,"reason":reason,"poll_count":request.poll_count + 1}))
}

fn poll_append(session: &Session<'_>, payload: &Payload, require_active: bool) -> OpResult<Value> {
    let timer_id = timer_id(payload)?;
    let user_id = timer_owner(payload)?;
    let poll_id = text_or(payload, "poll_id", "", Some(80));
    session.lock_key("timer", &timer_id)?;
    let timer = session
        .fetch_one("SELECT status FROM storage_timers WHERE id=? AND user_id=?", &params![&timer_id, user_id])?;
    let Some(timer) = timer else { return fail("database_not_found", "Timer not found") };
    session.lock_key("timer_poll_log", "global")?;
    if !poll_id.is_empty() {
        let existing = session.fetch_one(
            "SELECT id FROM storage_timer_poll_log WHERE timer_id=? AND poll_id=?",
            &params![&timer_id, &poll_id],
        )?;
        if let Some(existing) = existing {
            return Ok(json!({"inserted": false, "id": existing.int("id")?}));
        }
    }
    let status = timer.require("status")?;
    if require_active && status.as_str() != Some("active") {
        return Ok(json!({"inserted": false, "id": null, "status": column_str(status)}));
    }
    let row = session.fetch_one("SELECT COALESCE(MAX(id), 0) AS max_id FROM storage_timer_poll_log", &[])?;
    let Some(row) = row else { return crate::error::internal("max id row is missing") };
    let next_id = row.int("max_id")? + 1;
    session.execute(
        "INSERT INTO storage_timer_poll_log \
         (id, timer_id, poll_time, decision, reason, check_output, tokens_used, model, poll_id, raw_output, tier, predicate_matched, llm_agreed) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        &params![
            next_id,
            &timer_id,
            text_or(payload, "poll_time", "", None),
            text_or(payload, "decision", "wait", None),
            text_or(payload, "reason", "", Some(500)),
            text_or(payload, "check_output", "", Some(5000)),
            int_or(payload, "tokens_used", 0)?,
            text_or(payload, "model", "", Some(120)),
            &poll_id,
            text_or(payload, "raw_output", "", Some(5000)),
            text_or(payload, "tier", "llm", None),
            int_get(payload, "predicate_matched", -1)?,
            int_get(payload, "llm_agreed", -1)?,
        ],
    )?;
    Ok(json!({"inserted": true, "id": next_id}))
}

fn timer_poll_append(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    poll_append(session, payload, false)
}

fn timer_poll_commit(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    timer_poll_commit_inner(session, payload, None)
}

#[derive(Clone, Copy)]
enum ModelPollAuthority {
    Live,
    Recovered,
}

fn timer_poll_commit_inner(
    session: &Session<'_>,
    payload: &Payload,
    settled_model: Option<ModelPollAuthority>,
) -> OpResult<Value> {
    let timer_id = timer_id(payload)?;
    let user_id = timer_owner(payload)?;
    session.lock_key("timer", &timer_id)?;
    let row = session.fetch_one_for_update(
        &format!("SELECT {} FROM storage_timers WHERE id=? AND user_id=?", columns()),
        &params![&timer_id, user_id],
    )?;
    let Some(row) = row else {
        return fail("database_not_found", "Timer not found");
    };
    let timer = timer_document(&row)?;
    let evaluation = if let Some(value) = payload.get("evaluation") {
        use tofu_contracts::timer_management::{evaluation_poll_id, evaluation_refusal, EvaluationAdmission};
        let Ok(admission) = serde_json::from_value::<EvaluationAdmission>(value.clone()) else {
            return fail("database_protocol_error", "Invalid timer evaluation commitment");
        };
        if admission.payer.is_some() && settled_model.is_none() {
            return fail("database_protocol_error", "Paid timer results require a settled provider receipt");
        }
        let poll_id = required_text(payload, "poll_id", 80)?;
        if !admission.valid()
            || evaluation_poll_id(&timer_id, admission.poll_count).as_deref() != Some(poll_id.as_str())
        {
            return fail("database_protocol_error", "Invalid timer evaluation commitment");
        }
        if evaluation_refusal(&timer, admission.poll_count).is_some() {
            return fail("database_conflict", "Timer evaluation frontier changed");
        }
        Some((admission, poll_id))
    } else {
        if timer["status"] == "active" {
            if let Some(count) = timer["poll_count"].as_i64() {
                if super::worker_jobs::timer_evaluation_admitted(session, user_id, &timer_id, count)? {
                    return fail("database_conflict", "The admitted timer evaluation requires its Worker claim");
                }
            }
        }
        None
    };
    let mut result = poll_append(session, payload, true)?;
    if result["inserted"] != Value::Bool(true) {
        if evaluation.is_some() {
            return fail("database_conflict", "Timer evaluation did not publish a new poll");
        }
        result["advanced"] = Value::Bool(false);
        return Ok(result);
    }
    let poll_time = required_text(payload, "poll_time", 64)?;
    let changed = session.execute(
        "UPDATE storage_timers SET poll_count=poll_count+1, \
         last_poll_at=?, last_poll_decision=?, last_poll_reason=?, updated_at=? \
         WHERE id=? AND user_id=?",
        &params![
            &poll_time,
            text_or(payload, "decision", "wait", None),
            text_or(payload, "reason", "", Some(500)),
            &poll_time,
            &timer_id,
            user_id,
        ],
    )?;
    if changed == 0 {
        return fail("database_not_found", "Timer not found");
    }
    if let Some((admission, poll_id)) = evaluation {
        if matches!(settled_model, Some(ModelPollAuthority::Recovered)) {
            super::worker_jobs::retire_recovered_timer(session, user_id, &timer_id, &admission, Some(&poll_id))?;
        } else {
            super::worker_jobs::settle_timer_evaluation(session, user_id, &timer_id, &admission, &poll_id)?;
        }
    }
    result["advanced"] = Value::Bool(true);
    session.hint_queue_changed();
    Ok(result)
}

fn timer_progress(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let timer_id = timer_id(payload)?;
    let user_id = timer_owner(payload)?;
    let now = required_text(payload, "poll_time", 64)?;
    session.lock_key("timer", &timer_id)?;
    let changed = session.execute(
        "UPDATE storage_timers SET poll_count=poll_count+1, \
         last_poll_at=?, last_poll_decision=?, last_poll_reason=?, updated_at=? \
         WHERE id=? AND user_id=? AND status='active'",
        &params![
            &now,
            text_or(payload, "decision", "skipped", None),
            text_or(payload, "reason", "", Some(500)),
            &now,
            &timer_id,
            user_id,
        ],
    )?;
    Ok(json!({"changed": changed != 0}))
}

fn timer_poll_log(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let timer_id = timer_id(payload)?;
    let user_id = timer_owner(payload)?;
    let limit = integer(payload, "limit", Some(30), Some(1), Some(200))?;
    let rows = session.fetch_all(
        "SELECT l.id, l.timer_id, l.poll_time, l.decision, l.reason, \
         l.check_output, l.tokens_used, l.model, l.poll_id, l.raw_output, \
         l.tier, l.predicate_matched, l.llm_agreed \
         FROM storage_timer_poll_log AS l JOIN storage_timers AS t \
         ON t.id=l.timer_id WHERE l.timer_id=? AND t.user_id=? \
         ORDER BY l.poll_time DESC LIMIT ?",
        &params![&timer_id, user_id, limit],
    )?;
    Ok(Value::Array(rows.iter().map(|row| row.to_json()).collect::<OpResult<_>>()?))
}
