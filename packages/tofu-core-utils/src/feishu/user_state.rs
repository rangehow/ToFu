//! Pure-Rust bounded LRU session state machine for `lib/feishu/user_state.py`.

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::feishu::{char_len, char_slice_prefix, opt_str, opt_str_vec};

pub(crate) const MAX_FEISHU_USER_ID_CHARS: usize = 256;
pub(crate) const MAX_FEISHU_HISTORY_MESSAGES: usize = 40;
pub(crate) const MAX_FEISHU_HISTORY_MESSAGE_CHARS: usize = 16_000;
pub(crate) const MAX_FEISHU_HISTORY_TOTAL_CHARS: usize = 128_000;
pub(crate) const MAX_FEISHU_MODEL_CHARS: usize = 256;
pub(crate) const MAX_FEISHU_PROJECT_PATH_CHARS: usize = 4096;

fn parse_positive_capacity(val: Option<&Value>) -> CoreUtilsResult<usize> {
    let err = || CoreUtilsError::value_error("Feishu session capacity must be positive");
    match val {
        None | Some(Value::Bool(_) | Value::String(_)) => Err(err()),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                (i > 0).then_some(i as usize).ok_or_else(err)
            } else if let Some(f) = n.as_f64() {
                (f.is_finite() && f.fract() == 0.0 && f > 0.0)
                    .then_some(f as usize)
                    .ok_or_else(err)
            } else {
                Err(err())
            }
        }
        Some(_) => Err(CoreUtilsError::type_error(
            "Feishu session capacity must be an integer",
        )),
    }
}

fn clamp_positive_bound(val: Option<&Value>, default: usize) -> usize {
    let parsed = match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        _ => None,
    };
    match parsed {
        Some(n) if n >= 1 => n as usize,
        Some(_) => 1,
        None => default,
    }
}

pub(crate) fn validate_user_id_value(val: Option<&Value>) -> CoreUtilsResult<String> {
    let Some(Value::String(raw)) = val else {
        return Err(CoreUtilsError::value_error(
            "Feishu user id must be a string",
        ));
    };
    let normalized = raw.trim();
    if normalized.is_empty() {
        return Err(CoreUtilsError::value_error("Feishu user id is required"));
    }
    if char_len(normalized) > MAX_FEISHU_USER_ID_CHARS {
        return Err(CoreUtilsError::value_error(format!(
            "Feishu user id exceeds {MAX_FEISHU_USER_ID_CHARS} characters"
        )));
    }
    Ok(normalized.to_owned())
}

fn contains_nonjson_sentinel(val: &Value) -> bool {
    match val {
        Value::Object(map) => {
            if map.len() == 1
                && (map.get("__nonjson__").is_some_and(Value::is_string)
                    || map.get("__cycle__") == Some(&Value::Bool(true))
                    || map.get("__nonfinite__") == Some(&Value::Bool(true)))
            {
                return true;
            }
            map.values().any(contains_nonjson_sentinel)
        }
        Value::Array(items) => items.iter().any(contains_nonjson_sentinel),
        _ => false,
    }
}

fn default_session_obj() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("history".into(), Value::Array(Vec::new()));
    map.insert("model".into(), Value::Null);
    map.insert("mode".into(), Value::String("chat".into()));
    map.insert("project".into(), Value::Null);
    map.insert("conversation_id".into(), Value::Null);
    map.insert("pending".into(), Value::Null);
    map
}

fn ensure_session_obj(existing: Option<&Value>) -> Map<String, Value> {
    let mut session = match existing {
        Some(Value::Object(map)) => map.clone(),
        _ => default_session_obj(),
    };
    if !session.get("history").is_some_and(Value::is_array) {
        session.insert("history".into(), Value::Array(Vec::new()));
    }
    if !session.contains_key("model") {
        session.insert("model".into(), Value::Null);
    }
    if !session.get("mode").is_some_and(Value::is_string) {
        session.insert("mode".into(), Value::String("chat".into()));
    }
    if !session.contains_key("project") {
        session.insert("project".into(), Value::Null);
    }
    if !session.contains_key("conversation_id") {
        session.insert("conversation_id".into(), Value::Null);
    }
    if !session.contains_key("pending") {
        session.insert("pending".into(), Value::Null);
    }
    session
}

/// Validate `FeishuUserSessionStore.__init__` configuration.
pub(crate) fn op_session_init_config(payload: &Value) -> CoreUtilsResult<Value> {
    let capacity = parse_positive_capacity(payload.get("capacity"))?;
    let history_messages =
        clamp_positive_bound(payload.get("history_messages"), MAX_FEISHU_HISTORY_MESSAGES);
    let history_message_chars = clamp_positive_bound(
        payload.get("history_message_chars"),
        MAX_FEISHU_HISTORY_MESSAGE_CHARS,
    );
    let history_total_chars = clamp_positive_bound(
        payload.get("history_total_chars"),
        MAX_FEISHU_HISTORY_TOTAL_CHARS,
    );
    Ok(json!({
        "capacity": capacity,
        "history_messages": history_messages,
        "history_message_chars": history_message_chars,
        "history_total_chars": history_total_chars,
    }))
}

/// Validate and normalize one Feishu user id.
pub(crate) fn op_validate_user_id(payload: &Value) -> CoreUtilsResult<Value> {
    let normalized = validate_user_id_value(payload.get("user_id"))?;
    Ok(json!({ "user_id": normalized }))
}

fn select_eviction(
    keys: &[String],
    pin_counts: &Map<String, Value>,
    user_id: &str,
    capacity: usize,
) -> CoreUtilsResult<Option<String>> {
    if keys.iter().any(|k| k == user_id) || keys.len() < capacity {
        return Ok(None);
    }
    let evictable = keys
        .iter()
        .find(|candidate| {
            pin_counts
                .get(candidate.as_str())
                .and_then(Value::as_i64)
                .unwrap_or(0)
                == 0
        })
        .cloned();
    match evictable {
        Some(victim) => Ok(Some(victim)),
        None => Err(CoreUtilsError::new(
            "FeishuSessionCapacityError",
            "all Feishu session slots are active",
        )),
    }
}

/// Execute one LRU-bounded session store operation in pure Rust.
pub(crate) fn op_session_op(payload: &Value) -> CoreUtilsResult<Value> {
    let action = opt_str(payload, "action")
        .ok_or_else(|| CoreUtilsError::value_error("missing session action"))?;

    // Preserve exact argument validation order from lib/feishu/user_state.py.
    match action {
        "set_model" => {
            let model = payload.get("model").and_then(Value::as_str);
            let Some(m) = model.filter(|s| !s.trim().is_empty()) else {
                return Err(CoreUtilsError::value_error(
                    "Feishu model must be a non-empty string",
                ));
            };
            if char_len(m) > MAX_FEISHU_MODEL_CHARS {
                return Err(CoreUtilsError::value_error(format!(
                    "Feishu model exceeds {MAX_FEISHU_MODEL_CHARS} characters"
                )));
            }
        }
        "set_mode" => {
            let mode = payload.get("mode").and_then(Value::as_str);
            if !matches!(mode, Some("chat" | "tool")) {
                return Err(CoreUtilsError::value_error(
                    "Feishu mode must be chat or tool",
                ));
            }
        }
        "set_project" => {
            let path = payload.get("path").and_then(Value::as_str);
            let Some(p) = path.filter(|s| !s.is_empty()) else {
                return Err(CoreUtilsError::value_error(
                    "Feishu project path must be a non-empty string",
                ));
            };
            if char_len(p) > MAX_FEISHU_PROJECT_PATH_CHARS {
                return Err(CoreUtilsError::value_error(format!(
                    "Feishu project path exceeds {MAX_FEISHU_PROJECT_PATH_CHARS} characters"
                )));
            }
        }
        "set_pending" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            if contains_nonjson_sentinel(value) {
                return Err(CoreUtilsError::value_error(
                    "Feishu pending state must be JSON-compatible",
                ));
            }
            let encoded = serde_json::to_string(value).map_err(|_| {
                CoreUtilsError::value_error("Feishu pending state must be JSON-compatible")
            })?;
            if char_len(&encoded) > MAX_FEISHU_HISTORY_MESSAGE_CHARS {
                return Err(CoreUtilsError::value_error(format!(
                    "Feishu pending state exceeds {MAX_FEISHU_HISTORY_MESSAGE_CHARS} characters"
                )));
            }
        }
        _ => {}
    }

    let user_id = validate_user_id_value(payload.get("user_id"))?;

    let mut pin_counts = payload
        .get("pin_counts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    // pin_release only updates pin_counts and never touches/evicts sessions.
    if action == "pin_release" {
        let remaining = pin_counts
            .get(&user_id)
            .and_then(Value::as_i64)
            .unwrap_or(0)
            - 1;
        if remaining > 0 {
            pin_counts.insert(user_id.clone(), json!(remaining));
        } else {
            pin_counts.remove(&user_id);
        }
        return Ok(json!({
            "user_id": user_id,
            "touch": false,
            "evict": Value::Null,
            "session": Value::Null,
            "pin_counts": Value::Object(pin_counts),
            "value": Value::Null,
        }));
    }

    if action == "append_message" {
        let role = payload.get("role").and_then(Value::as_str);
        if !matches!(role, Some("user" | "assistant")) {
            return Err(CoreUtilsError::value_error(
                "Feishu history role must be user or assistant",
            ));
        }
        if !payload.get("content").is_some_and(Value::is_string) {
            return Err(CoreUtilsError::value_error(
                "Feishu history content must be a string",
            ));
        }
    }

    let cfg = payload.get("config").and_then(Value::as_object);
    let capacity = clamp_positive_bound(cfg.and_then(|c| c.get("capacity")), 16);
    let history_messages = clamp_positive_bound(
        cfg.and_then(|c| c.get("history_messages")),
        MAX_FEISHU_HISTORY_MESSAGES,
    );
    let history_message_chars = clamp_positive_bound(
        cfg.and_then(|c| c.get("history_message_chars")),
        MAX_FEISHU_HISTORY_MESSAGE_CHARS,
    );
    let history_total_chars = clamp_positive_bound(
        cfg.and_then(|c| c.get("history_total_chars")),
        MAX_FEISHU_HISTORY_TOTAL_CHARS,
    );

    let keys = opt_str_vec(payload, "keys");
    let evict = select_eviction(&keys, &pin_counts, &user_id, capacity)?;
    let mut session = ensure_session_obj(payload.get("session"));

    let mut return_value = Value::Null;
    let mut pin_counts_out = Value::Null;

    match action {
        "pin_acquire" => {
            let next = pin_counts
                .get(&user_id)
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            pin_counts.insert(user_id.clone(), json!(next));
            pin_counts_out = Value::Object(pin_counts);
        }
        "history" => {
            return_value = session
                .get("history")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
        }
        "append_message" => {
            let role = payload
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user");
            let content = payload
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let bounded = char_slice_prefix(content, history_message_chars).to_owned();
            let mut history = session
                .get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            history.push(json!({ "role": role, "content": bounded }));
            if history.len() > history_messages {
                let drop_count = history.len() - history_messages;
                history.drain(0..drop_count);
            }
            let mut total_chars: usize = history
                .iter()
                .map(|m| m.get("content").and_then(Value::as_str).map_or(0, char_len))
                .sum();
            while !history.is_empty() && total_chars > history_total_chars {
                let removed = history.remove(0);
                let removed_len = removed
                    .get("content")
                    .and_then(Value::as_str)
                    .map_or(0, char_len);
                total_chars = total_chars.saturating_sub(removed_len);
            }
            session.insert("history".into(), Value::Array(history));
        }
        "clear_history" => {
            session.insert("history".into(), Value::Array(Vec::new()));
        }
        "new_conversation_id" => {
            let conv_id = Uuid::new_v4().to_string();
            session.insert("conversation_id".into(), Value::String(conv_id.clone()));
            return_value = Value::String(conv_id);
        }
        "conversation_id" => {
            let existing = session
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let conv_id = match existing {
                Some(id) => id,
                None => {
                    let id = Uuid::new_v4().to_string();
                    session.insert("conversation_id".into(), Value::String(id.clone()));
                    id
                }
            };
            return_value = Value::String(conv_id);
        }
        "model" => {
            let default = opt_str(payload, "default").unwrap_or_default();
            let resolved = session
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(default);
            return_value = Value::String(resolved.to_owned());
        }
        "set_model" => {
            let model = opt_str(payload, "model").unwrap_or_default();
            session.insert("model".into(), Value::String(model.to_owned()));
        }
        "mode" => {
            let mode = session
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("chat");
            return_value = Value::String(mode.to_owned());
        }
        "set_mode" => {
            let mode = opt_str(payload, "mode").unwrap_or("chat");
            session.insert("mode".into(), Value::String(mode.to_owned()));
        }
        "project" => {
            let default = opt_str(payload, "default").unwrap_or_default();
            let resolved = session
                .get("project")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(default);
            return_value = Value::String(resolved.to_owned());
        }
        "set_project" => {
            let path = opt_str(payload, "path").unwrap_or_default();
            session.insert("project".into(), Value::String(path.to_owned()));
        }
        "pending" => {
            return_value = session.get("pending").cloned().unwrap_or(Value::Null);
        }
        "set_pending" => {
            let value = payload.get("value").cloned().unwrap_or(Value::Null);
            session.insert("pending".into(), value);
        }
        "clear_pending" => {
            session.insert("pending".into(), Value::Null);
        }
        _ => {
            return Err(CoreUtilsError::value_error(format!(
                "unknown feishu session action: {action}"
            )));
        }
    }

    Ok(json!({
        "user_id": user_id,
        "touch": true,
        "evict": evict,
        "session": Value::Object(session),
        "pin_counts": pin_counts_out,
        "value": return_value,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_validation_rejects_bool_zero_and_non_integer() {
        assert!(op_session_init_config(&json!({ "capacity": true })).is_err());
        assert!(op_session_init_config(&json!({ "capacity": 0 })).is_err());
        assert!(op_session_init_config(&json!({ "capacity": 1.5 })).is_err());
        let ok = op_session_init_config(&json!({ "capacity": 4, "history_messages": 0 })).unwrap();
        assert_eq!(ok["capacity"], json!(4));
        assert_eq!(ok["history_messages"], json!(1));
    }

    #[test]
    fn history_bounds_truncate_per_message_count_and_total_chars() {
        let cfg = json!({
            "capacity": 2,
            "history_messages": 3,
            "history_message_chars": 5,
            "history_total_chars": 9
        });
        let r1 = op_session_op(&json!({
            "action": "append_message",
            "user_id": "user-a",
            "role": "user",
            "content": "123456789",
            "keys": [],
            "pin_counts": {},
            "config": cfg
        }))
        .unwrap();
        let r2 = op_session_op(&json!({
            "action": "append_message",
            "user_id": "user-a",
            "role": "assistant",
            "content": "abcde",
            "keys": ["user-a"],
            "pin_counts": {},
            "session": r1["session"],
            "config": cfg
        }))
        .unwrap();
        let r3 = op_session_op(&json!({
            "action": "append_message",
            "user_id": "user-a",
            "role": "user",
            "content": "xyz",
            "keys": ["user-a"],
            "pin_counts": {},
            "session": r2["session"],
            "config": cfg
        }))
        .unwrap();
        assert_eq!(
            r3["session"]["history"],
            json!([
                {"role": "assistant", "content": "abcde"},
                {"role": "user", "content": "xyz"}
            ])
        );
    }

    #[test]
    fn pinned_slots_raise_capacity_error_when_full() {
        let err = op_session_op(&json!({
            "action": "set_mode",
            "user_id": "user-c",
            "mode": "tool",
            "keys": ["user-a", "user-b"],
            "pin_counts": {"user-a": 1, "user-b": 1},
            "config": {"capacity": 2}
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "FeishuSessionCapacityError");
        assert!(err.message.contains("all Feishu session slots are active"));
    }

    #[test]
    fn rejects_nonjson_pending_sentinel() {
        let err = op_session_op(&json!({
            "action": "set_pending",
            "user_id": "user-a",
            "value": {"value": {"__nonjson__": "object"}},
            "keys": [],
            "pin_counts": {},
            "config": {"capacity": 1}
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("pending state"));
    }
}
