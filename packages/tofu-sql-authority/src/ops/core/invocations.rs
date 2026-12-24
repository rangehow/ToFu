//! Invocation ancestry and tool effect checks for records and events.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use super::codecs::hydrated_task_result_value;
use super::py::{attr_get, eq_str, get, map_get, strict_int};
use super::records::record_get_value;
use crate::codec::{load, py_eq};
use crate::error::{fail, internal, OpResult};
use crate::params;
use crate::session::Session;

const ATTEMPT_PREFIX: &str = "conversation-attempt:";

fn task_result_value(session: &Session<'_>, key: &str) -> OpResult<Option<Value>> {
    let row = session.fetch_one(
        "SELECT value_json FROM storage_records WHERE namespace=? AND record_key=?",
        &params!["task_results", key],
    )?;
    match row {
        Some(row) => Ok(Some(load(row.get("value_json"))?)),
        None => Ok(None),
    }
}

/// `worker_root_for_task`; `user_id` is the caller's (possibly absent) claim.
pub fn worker_root_for_task(session: &Session<'_>, task_id: &str, user_id: Option<&Value>) -> OpResult<Option<String>> {
    let mut user_id: Option<Value> = user_id.filter(|value| !value.is_null()).cloned();
    let mut current = task_id.to_owned();
    let mut seen = BTreeSet::new();
    let mut conversation: Option<Value> = None;
    loop {
        if !seen.insert(current.clone()) {
            return fail("database_integrity", "Child invocation ancestry is cyclic");
        }
        if current.starts_with(ATTEMPT_PREFIX) {
            return Ok(Some(current));
        }
        let Some(value) = task_result_value(session, &current)? else { return Ok(None) };
        let identity = if value.is_object() { get(&value, "child_invocation").clone() } else { Value::Null };
        if !crate::json::truthy(&identity) {
            return Ok(None);
        }
        let Value::Object(identity) = identity else {
            return fail("database_integrity", "Child invocation identity is malformed");
        };
        let owner = match strict_int(map_get(&identity, "user_id")) {
            Some(owner) if owner >= 1 => owner,
            _ => return fail("database_not_found", "Task not found"),
        };
        if user_id.as_ref().is_some_and(|claim| !py_eq(&Value::from(owner), claim)) {
            return fail("database_not_found", "Task not found");
        }
        user_id = Some(Value::from(owner));
        let conv = map_get(&identity, "conversation_id");
        let parent = map_get(&identity, "parent_task_id");
        let malformed = !eq_str(map_get(&identity, "child_task_id"), &current)
            || !py_eq(get(&value, "user_id"), &Value::from(owner))
            || !py_eq(get(&value, "conv_id"), conv)
            || !matches!(conv, Value::String(text) if !text.is_empty())
            || conversation.as_ref().is_some_and(|known| !py_eq(known, conv))
            || !matches!(parent, Value::String(text) if !text.is_empty());
        if malformed {
            return fail("database_integrity", "Child invocation ancestry is malformed");
        }
        conversation = Some(conv.clone());
        current = parent.as_str().expect("parent is text").to_owned();
    }
}

/// `worker_root_for_event_stream`.
pub fn worker_root_for_event_stream(
    session: &Session<'_>,
    task_id: &str,
    user_id: Option<&Value>,
) -> OpResult<Option<String>> {
    let Some((parent, child)) = task_id.split_once("#agent:") else {
        return worker_root_for_task(session, task_id, user_id);
    };
    let parent_root = worker_root_for_task(session, parent, user_id)?;
    let child_root = worker_root_for_task(session, child, user_id)?;
    if parent_root.is_none() && child_root.is_none() {
        return Ok(None);
    }
    let value = task_result_value(session, child)?.unwrap_or_else(|| Value::Object(Map::new()));
    let birth = attr_get(&value, "child_invocation")?;
    let birth = if crate::json::truthy(birth) { birth.clone() } else { Value::Object(Map::new()) };
    if parent_root != child_root || parent_root.is_none() {
        return fail("database_protocol_error", "Inspector stream differs from child birth");
    }
    if !eq_str(attr_get(&birth, "parent_task_id")?, parent) || !eq_str(attr_get(&birth, "child_task_id")?, child) {
        return fail("database_protocol_error", "Inspector stream differs from child birth");
    }
    Ok(parent_root)
}

fn tool_rows(value: &Value) -> OpResult<Vec<Value>> {
    let raw = attr_get(value, "tool_rounds")?;
    let raw = if crate::json::truthy(raw) { raw.clone() } else { Value::Array(Vec::new()) };
    let result = match raw {
        Value::String(text) => match serde_json::from_str::<Value>(&text) {
            Ok(parsed) => parsed,
            Err(_) => return fail("database_protocol_error", "Invalid child tool receipts"),
        },
        other => other,
    };
    match result {
        Value::Array(items) => Ok(items),
        _ => fail("database_protocol_error", "Invalid child tool receipts"),
    }
}

fn effect_of(row: &Value) -> Option<&Map<String, Value>> {
    match row {
        Value::Object(map) => match map.get("executionEffect") {
            Some(Value::Object(effect)) => Some(effect),
            _ => None,
        },
        _ => None,
    }
}

fn effect_operations(value: &Value, entered_only: bool) -> OpResult<BTreeSet<String>> {
    let mut result = BTreeSet::new();
    for row in tool_rows(value)? {
        let Some(effect) = effect_of(&row) else { continue };
        let operation = match effect.get("operationId") {
            Some(Value::String(text)) if !text.is_empty() => text.clone(),
            _ => return fail("database_protocol_error", "Invalid child effect identity"),
        };
        if !entered_only || eq_str(map_get(effect, "state"), "entered") {
            result.insert(operation);
        }
    }
    Ok(result)
}

/// `starts_new_tool_effect`.
pub fn starts_new_tool_effect(
    session: &Session<'_>,
    task_id: &str,
    incoming: &Map<String, Value>,
    intent: Option<&str>,
) -> OpResult<bool> {
    if !incoming.contains_key("tool_rounds") {
        if intent.is_some() {
            return fail("database_protocol_error", "Tool entry requires its exact invocation receipt");
        }
        return Ok(false);
    }
    let current = task_result_value(session, task_id)?;
    let value = match current {
        Some(loaded) => hydrated_task_result_value(loaded, Some(&["tool_rounds"]))?,
        None => Value::Object(Map::new()),
    };
    let incoming_value = Value::Object(incoming.clone());
    if let Some(intent) = intent {
        let matching = |rows: Vec<Value>| -> Vec<Value> {
            rows.into_iter()
                .filter(|row| effect_of(row).is_some_and(|effect| eq_str(map_get(effect, "operationId"), intent)))
                .collect()
        };
        let selected = matching(tool_rows(&incoming_value)?);
        let invalid = selected.len() != 1 || {
            let row = &selected[0];
            let effect = effect_of(row).expect("selected effect");
            !eq_str(get(row, "taskId"), task_id)
                || !eq_str(map_get(effect, "scope"), "invocation")
                || !eq_str(map_get(effect, "state"), "entered")
                || !map_get(effect, "reconciliation").is_null()
        };
        if invalid {
            return fail("database_protocol_error", "Tool entry requires its exact invocation receipt");
        }
        let previous = matching(tool_rows(&value)?);
        if !previous.is_empty() && !py_eq(&Value::Array(previous), &Value::Array(selected)) {
            return fail("database_conflict", "Tool effect admission changed its occurrence");
        }
        return Ok(true);
    }
    let incoming_ops = effect_operations(&incoming_value, true)?;
    let current_ops = effect_operations(&value, false)?;
    Ok(incoming_ops.difference(&current_ops).next().is_some())
}

/// `guard_child_record`.
pub fn guard_child_record(session: &Session<'_>, key: &str, incoming: Option<&Value>) -> OpResult<()> {
    let current = record_get_value(session, "task_results", key)?;
    let value = if current.is_null() { Value::Null } else { current["value"].clone() };
    let value = if crate::json::truthy(&value) { value } else { Value::Object(Map::new()) };
    let identity = attr_get(&value, "child_invocation")?.clone();
    let incoming_map = incoming.and_then(Value::as_object);
    let incoming_birth = incoming_map.map(|map| map_get(map, "child_invocation"));
    if !crate::json::truthy(&identity) && incoming_birth.is_some_and(crate::json::truthy) {
        return fail("database_protocol_error", "Child birth requires invocation registration");
    }
    if crate::json::truthy(&identity) {
        let Some(incoming) = incoming_map else {
            return fail("database_conflict", "Child identity is immutable");
        };
        if !py_eq(map_get(incoming, "child_invocation"), &identity) {
            return fail("database_conflict", "Child identity is immutable");
        }
        let field = |name: &str| -> OpResult<Value> {
            match &identity {
                Value::Object(map) => match map.get(name) {
                    Some(value) => Ok(value.clone()),
                    None => internal(format!("KeyError: {name}")),
                },
                _ => internal("TypeError: identity is not subscriptable"),
            }
        };
        if !py_eq(map_get(incoming, "task_id"), &field("child_task_id")?)
            || !py_eq(map_get(incoming, "user_id"), &field("user_id")?)
            || !py_eq(map_get(incoming, "conv_id"), &field("conversation_id")?)
        {
            return fail("database_conflict", "Child identity is immutable");
        }
    }
    Ok(())
}
