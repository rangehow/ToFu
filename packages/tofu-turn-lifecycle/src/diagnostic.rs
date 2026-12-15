//! Diagnostic reads (`diagnostic`), repository/catalog payload validation
//! (`repository`, `catalog`), passive project conversation pagination
//! (`coordinator_conversations`), usage snapshot keys (`usage_snapshot`),
//! and compaction policy checks (`compaction_policy`).

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Map, Value};

use crate::error::RpcError;
use crate::text::{is_truthy, normalize_project_path, py_json_dumps, sha256_hex, strict_i64};

pub const CHUNK_BYTES: i64 = 65536;
pub const MAX_MESSAGE_WINDOW: i64 = 500;
pub const ACTIVITY_DATE_MAX_INTERVALS: usize = 366;

const RUNTIME_KEYS: &[&str] = &[
    "_commandPending",
    "_flowRunId",
    "_needsStart",
    "_runId",
    "_streamCursor",
    "_streaming",
    "activeTaskId",
    "approvalRequired",
    "attemptId",
    "isStreaming",
    "runId",
];

const TERMINAL_TOOL_STATUSES: &[&str] = &[
    "abort",
    "aborted",
    "completed",
    "done",
    "error",
    "failed",
    "not-run",
    "not_run",
    "rejected",
    "skipped",
    "succeeded",
    "success",
    "unknown",
];

pub fn validate_owner_id(user_id: &Value) -> Result<i64, RpcError> {
    match strict_i64(user_id) {
        Some(n) if n >= 1 => Ok(n),
        _ => Err(crate::error::value("user_id must be a positive integer")),
    }
}

pub fn validate_conversation_id(conversation_id: &Value) -> Result<String, RpcError> {
    match conversation_id.as_str() {
        Some(s) if !s.trim().is_empty() => Ok(s.trim().to_owned()),
        _ => Err(crate::error::value("conversation_id is required")),
    }
}

/// Validate and normalize `diagnostic::diagnostic_payload`.
pub fn diagnostic_payload(
    conversation_id: &Value,
    user_id: &Value,
    kind: &str,
    revision: &Value,
    index: &Value,
    offset: &Value,
    limit: &Value,
    source_token: &Value,
) -> Result<Value, RpcError> {
    if !matches!(kind, "header" | "turn" | "chunk") {
        return Err(crate::error::bad_request(
            "kind must be header, turn or chunk",
            Some("kind".to_owned()),
        ));
    }
    let Some(conv_str) = conversation_id.as_str().filter(|s| !s.trim().is_empty()) else {
        return Err(crate::error::bad_request(
            "conversation_id is required",
            Some("conversation_id".to_owned()),
        ));
    };
    let owner = validate_owner_id(user_id)?;
    let mut result = Map::new();
    result.insert(
        "conv_id".to_owned(),
        Value::String(conv_str.trim().to_owned()),
    );
    result.insert("user_id".to_owned(), Value::from(owner));
    result.insert("kind".to_owned(), Value::String(kind.to_owned()));

    let allowed: &[&str] = match kind {
        "header" => &[],
        "turn" => &["revision", "index"],
        _ => &["revision", "index", "offset", "limit"],
    };
    for (name, val) in [
        ("revision", revision),
        ("index", index),
        ("offset", offset),
        ("limit", limit),
    ] {
        if val.is_null() {
            continue;
        }
        let n = strict_i64(val);
        if !allowed.contains(&name) || n.is_none_or(|v| v < 0) {
            return Err(crate::error::bad_request(
                format!("invalid {name} for {kind} diagnostic read"),
                Some(name.to_owned()),
            ));
        }
        result.insert(name.to_owned(), Value::from(n.unwrap()));
    }
    if !source_token.is_null() {
        let valid_hex64 = source_token.as_str().is_some_and(|s| {
            s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        if kind != "chunk" || !valid_hex64 {
            return Err(crate::error::bad_request(
                "invalid source_token for diagnostic read",
                Some("source_token".to_owned()),
            ));
        }
        result.insert("source_token".to_owned(), source_token.clone());
    }
    if kind != "header" && (revision.is_null() || index.is_null()) {
        return Err(crate::error::bad_request(
            "revision and index are required for turn/chunk reads",
            None,
        ));
    }
    if kind == "chunk" {
        if offset.is_null() || source_token.is_null() {
            return Err(crate::error::bad_request(
                "offset and source_token are required for chunk reads",
                None,
            ));
        }
        if let Some(lim) = strict_i64(limit) {
            if !(1..=CHUNK_BYTES).contains(&lim) {
                return Err(crate::error::bad_request(
                    format!("limit must be between 1 and {CHUNK_BYTES}"),
                    Some("limit".to_owned()),
                ));
            }
        } else {
            result.insert("limit".to_owned(), Value::from(CHUNK_BYTES));
        }
    }
    Ok(Value::Object(result))
}

/// Mirror `diagnostic::terminalize_restored_projection`.
pub fn terminalize_restored_projection(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for child in items {
                terminalize_restored_projection(child);
            }
        }
        Value::Object(map) => {
            for key in RUNTIME_KEYS {
                map.remove(*key);
            }
            if let Some(Value::Array(rounds)) = map.get_mut("toolRounds") {
                for item in rounds {
                    if let Some(obj) = item.as_object_mut() {
                        let is_term = obj
                            .get("status")
                            .and_then(Value::as_str)
                            .is_some_and(|s| TERMINAL_TOOL_STATUSES.contains(&s));
                        if !is_term {
                            obj.insert("status".to_owned(), Value::String("aborted".to_owned()));
                        }
                    }
                }
            }
            if let Some(Value::Object(trace)) = map.get_mut("timingTrace") {
                trace.insert("status".to_owned(), Value::String("aborted".to_owned()));
                trace.insert("running".to_owned(), Value::Bool(false));
            }
            if map.get("type").and_then(Value::as_str) == Some("tool_use") {
                if let Some(Value::Object(result)) = map.get_mut("result") {
                    let is_term = result
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| TERMINAL_TOOL_STATUSES.contains(&s));
                    if !is_term {
                        result.insert("status".to_owned(), Value::String("aborted".to_owned()));
                    }
                }
            }
            for child in map.values_mut() {
                terminalize_restored_projection(child);
            }
        }
        _ => {}
    }
}

/// Validate `repository::_message_page_start`.
pub fn validate_message_page_start(
    document: &Value,
    message_count: i64,
    before_sequence: Option<i64>,
) -> Result<i64, RpcError> {
    let Some(page) = document.get("message_page").and_then(Value::as_object) else {
        return Err(crate::error::runtime(
            "conversation message page is malformed",
        ));
    };
    let (Some(start), Some(end), Some(total)) = (
        page.get("start").and_then(strict_i64),
        page.get("end").and_then(strict_i64),
        page.get("total_count").and_then(strict_i64),
    ) else {
        return Err(crate::error::runtime(
            "conversation message page is malformed",
        ));
    };
    if !(0 <= start && start <= end && end <= total) || end - start != message_count {
        return Err(crate::error::runtime(
            "conversation message page is malformed",
        ));
    }
    let expected_end = before_sequence.unwrap_or(total);
    if end != expected_end {
        return Err(crate::error::runtime(
            "conversation transcript changed during a windowed read",
        ));
    }
    Ok(start)
}

/// Validate `repository::_turn_usage_payload`.
pub fn validate_turn_usage_payload(
    conversation_id: &Value,
    user_id: &Value,
    timestamp_gte: &Value,
    timestamp_lt: &Value,
    title_fallback_characters: &Value,
) -> Result<Value, RpcError> {
    let (Some(gte), Some(lt), Some(tfc)) = (
        strict_i64(timestamp_gte),
        strict_i64(timestamp_lt),
        strict_i64(title_fallback_characters),
    ) else {
        return Err(crate::error::value("turn usage bounds must be integers"));
    };
    if gte >= lt {
        return Err(crate::error::value(
            "timestamp_gte must precede timestamp_lt",
        ));
    }
    if !(0..=256).contains(&tfc) {
        return Err(crate::error::value(
            "title_fallback_characters must be between 0 and 256",
        ));
    }
    Ok(json!({
        "user_id": validate_owner_id(user_id)?,
        "conv_id": validate_conversation_id(conversation_id)?,
        "timestamp_gte": gte,
        "timestamp_lt": lt,
        "title_fallback_characters": tfc,
    }))
}

/// Validate `repository::_turn_usage_projection`.
pub fn validate_turn_usage_projection(result: &Value) -> Result<(), RpcError> {
    let bad = || crate::error::runtime("conversation turn usage projection is malformed");
    let obj = result.as_object().ok_or_else(bad)?;
    let meta = obj
        .get("metadata")
        .and_then(Value::as_object)
        .ok_or_else(bad)?;
    let msg_count = obj
        .get("message_count")
        .and_then(strict_i64)
        .ok_or_else(bad)?;
    let title_fb = obj.get("title_fallback").and_then(Value::as_str);
    let turns = obj.get("turns").and_then(Value::as_array).ok_or_else(bad)?;
    if !meta.get("id").is_some_and(Value::is_string)
        || !meta.get("title").is_some_and(Value::is_string)
        || !meta.get("settings").is_some_and(Value::is_object)
        || meta.get("created_at").and_then(strict_i64).is_none()
        || meta.get("updated_at").and_then(strict_i64).is_none()
        || msg_count < 0
        || title_fb.is_none()
    {
        return Err(bad());
    }
    for turn in turns {
        let tobj = turn.as_object().ok_or_else(bad)?;
        let idx = tobj.get("index").and_then(strict_i64).ok_or_else(bad)?;
        if !(0 <= idx && idx < msg_count) || !tobj.get("usage").is_some_and(Value::is_object) {
            return Err(bad());
        }
    }
    Ok(())
}

/// Validate `repository::ConversationRepository.list` payload.
pub fn build_list_payload(
    user_id: &Value,
    ids: &Value,
    project_path: &Value,
    title_contains: &Value,
    updated_at_gte: &Value,
    updated_at_gt: &Value,
    created_at_lt: &Value,
    order_by: &str,
    limit: &Value,
    include_messages: bool,
    settings_keys: &Value,
) -> Result<Value, RpcError> {
    let lim = strict_i64(limit).ok_or_else(|| crate::error::value("limit must be an integer"))?;
    if !(0..=10_000).contains(&lim) {
        return Err(crate::error::value("limit must be between 0 and 10000"));
    }
    let mut payload = Map::new();
    payload.insert(
        "user_id".to_owned(),
        Value::from(validate_owner_id(user_id)?),
    );
    payload.insert("order_by".to_owned(), Value::String(order_by.to_owned()));
    payload.insert("limit".to_owned(), Value::from(lim));
    payload.insert("include_messages".to_owned(), Value::Bool(include_messages));
    payload.insert("derive_messages".to_owned(), Value::Bool(include_messages));
    if !ids.is_null() {
        let arr = ids
            .as_array()
            .ok_or_else(|| crate::error::value("ids must be a list"))?;
        let mut clean_ids = Vec::with_capacity(arr.len());
        for id in arr {
            clean_ids.push(Value::String(validate_conversation_id(id)?));
        }
        payload.insert("ids".to_owned(), Value::Array(clean_ids));
    }
    if !project_path.is_null() {
        let Some(p) = project_path.as_str() else {
            return Err(crate::error::value(
                "project_path must be a non-empty bounded string",
            ));
        };
        if p.is_empty() || p.chars().count() > 4096 {
            return Err(crate::error::value(
                "project_path must be a non-empty bounded string",
            ));
        }
        payload.insert("project_path".to_owned(), Value::String(p.to_owned()));
    }
    if !title_contains.is_null() {
        let Some(t) = title_contains.as_str() else {
            return Err(crate::error::value(
                "title_contains must be non-empty bounded text",
            ));
        };
        if t.trim().is_empty() || t.chars().count() > 512 {
            return Err(crate::error::value(
                "title_contains must be non-empty bounded text",
            ));
        }
        payload.insert(
            "title_contains".to_owned(),
            Value::String(t.trim().to_owned()),
        );
    }
    if !settings_keys.is_null() {
        let arr = settings_keys
            .as_array()
            .ok_or_else(|| crate::error::value("settings_keys must contain non-empty strings"))?;
        let mut keys = Vec::with_capacity(arr.len());
        for k in arr {
            let Some(ks) = k.as_str().filter(|s| !s.trim().is_empty()) else {
                return Err(crate::error::value(
                    "settings_keys must contain non-empty strings",
                ));
            };
            keys.push(Value::String(ks.trim().to_owned()));
        }
        payload.insert("settings_keys".to_owned(), Value::Array(keys));
    }
    for (name, val) in [
        ("updated_at_gte", updated_at_gte),
        ("updated_at_gt", updated_at_gt),
        ("created_at_lt", created_at_lt),
    ] {
        if !val.is_null() {
            let n = strict_i64(val)
                .or_else(|| val.as_f64().map(|f| f as i64))
                .ok_or_else(|| crate::error::value(format!("{name} must be an integer")))?;
            payload.insert(name.to_owned(), Value::from(n));
        }
    }
    Ok(Value::Object(payload))
}

/// Validate `repository::list_catalog_page` and `catalog::_page_query_key`.
pub fn validate_catalog_page_args(
    user_id: &Value,
    limit: &Value,
    folder_id: &Value,
    before_updated_at: &Value,
    before_id: &Value,
    settings_keys: &Value,
) -> Result<Value, RpcError> {
    let owner = validate_owner_id(user_id)?;
    let lim = strict_i64(limit)
        .filter(|&n| (1..=1000).contains(&n))
        .ok_or_else(|| crate::error::value("limit must be between 1 and 1000"))?;
    let normalized_folder_id = if folder_id.is_null() {
        Value::Null
    } else {
        let Some(f) = folder_id.as_str() else {
            return Err(crate::error::value(
                "folder_id must be a non-empty bounded string",
            ));
        };
        if f.trim().is_empty() || f.chars().count() > 512 {
            return Err(crate::error::value(
                "folder_id must be a non-empty bounded string",
            ));
        }
        Value::String(f.trim().to_owned())
    };
    let before_ts = if before_updated_at.is_null() {
        Value::Null
    } else {
        let Some(ts) = strict_i64(before_updated_at).filter(|&n| n >= 0) else {
            return Err(crate::error::value(
                "before_updated_at must be a non-negative integer",
            ));
        };
        Value::from(ts)
    };
    let Some(bid) = before_id.as_str() else {
        return Err(crate::error::value("before_id must be a bounded string"));
    };
    if bid.chars().count() > 256 {
        return Err(crate::error::value("before_id must be a bounded string"));
    }
    if before_ts.is_null() && !bid.is_empty() {
        return Err(crate::error::value("before_id requires before_updated_at"));
    }
    let norm_keys = if settings_keys.is_null() {
        Value::Null
    } else {
        let arr = settings_keys
            .as_array()
            .ok_or_else(|| crate::error::value("settings_keys must contain non-empty strings"))?;
        let mut keys = Vec::with_capacity(arr.len());
        for k in arr {
            let Some(ks) = k.as_str().filter(|s| !s.trim().is_empty()) else {
                return Err(crate::error::value(
                    "settings_keys must contain non-empty strings",
                ));
            };
            keys.push(Value::String(ks.trim().to_owned()));
        }
        Value::Array(keys)
    };
    Ok(json!({
        "user_id": owner,
        "limit": lim,
        "folder_id": normalized_folder_id,
        "before_updated_at": before_ts,
        "before_id": bid,
        "settings_keys": norm_keys,
    }))
}

/// Validate `catalog::_query_key`.
pub fn validate_catalog_query_key(
    user_id: &Value,
    limit: &Value,
    order_by: &Value,
    settings_keys: &Value,
) -> Result<Value, RpcError> {
    let owner = validate_owner_id(user_id)?;
    let lim = strict_i64(limit)
        .filter(|&n| (0..=10_000).contains(&n))
        .ok_or_else(|| crate::error::value("limit must be between 0 and 10000"))?;
    let Some(ob) = order_by.as_str().filter(|s| !s.trim().is_empty()) else {
        return Err(crate::error::value("order_by is required"));
    };
    let norm_keys = if settings_keys.is_null() {
        Value::Null
    } else {
        let arr = settings_keys
            .as_array()
            .ok_or_else(|| crate::error::value("settings_keys must contain non-empty strings"))?;
        let mut keys = Vec::with_capacity(arr.len());
        for k in arr {
            let Some(ks) = k.as_str().filter(|s| !s.trim().is_empty()) else {
                return Err(crate::error::value(
                    "settings_keys must contain non-empty strings",
                ));
            };
            keys.push(Value::String(ks.trim().to_owned()));
        }
        Value::Array(keys)
    };
    Ok(json!({
        "user_id": owner,
        "limit": lim,
        "order_by": ob.trim(),
        "settings_keys": norm_keys,
    }))
}

/// Scope key for `coordinator_conversations`.
pub fn project_conv_scope_key(owner: i64, project: &str) -> String {
    let raw = py_json_dumps(&json!([owner, project]), false, true, true);
    sha256_hex(raw.as_bytes())
}

/// Decode cursor for `coordinator_conversations::_decode_cursor`.
pub fn project_conv_decode_cursor(
    cursor: Option<&str>,
    scope: &str,
) -> Result<(Option<i64>, String), RpcError> {
    let Some(c) = cursor else {
        return Ok((None, String::new()));
    };
    if c.is_empty() {
        return Ok((None, String::new()));
    }
    if c.chars().count() > 1024 {
        return Err(crate::error::value("Invalid project conversation cursor"));
    }
    // Reject padding or invalid base64url chars strictly matching Python's b64decode(..., altchars=b'-_', validate=True).
    let raw = URL_SAFE_NO_PAD
        .decode(c.trim_end_matches('='))
        .map_err(|_| crate::error::value("Invalid project conversation cursor"))?;
    let val: Value = serde_json::from_slice(&raw)
        .map_err(|_| crate::error::value("Invalid project conversation cursor"))?;
    let Some(arr) = val.as_array() else {
        return Err(crate::error::value("Invalid project conversation cursor"));
    };
    if arr.len() != 4 || arr[0].as_str() != Some(scope) || strict_i64(&arr[1]) != Some(1) {
        return Err(crate::error::value("Invalid project conversation cursor"));
    }
    let Some(ts) = strict_i64(&arr[2]).filter(|&n| n >= 0) else {
        return Err(crate::error::value("Invalid project conversation cursor"));
    };
    let Some(id) = arr[3].as_str().filter(|s| {
        let len = s.chars().count();
        (1..=256).contains(&len)
    }) else {
        return Err(crate::error::value("Invalid project conversation cursor"));
    };
    Ok((Some(ts), id.to_owned()))
}

pub fn project_conv_encode_cursor(scope: &str, updated_at: i64, id: &str) -> String {
    let raw = py_json_dumps(&json!([scope, 1, updated_at, id]), false, true, true);
    URL_SAFE_NO_PAD.encode(raw.as_bytes())
}

/// Project one page of metadata rows for `coordinator_conversations::conversation_page`.
pub fn project_conv_build_page(
    owner: i64,
    project: &str,
    scope: &str,
    timestamp: Option<i64>,
    identity: &str,
    items: &[Value],
    has_more: bool,
    origins: Option<&Value>,
    busy_ids: &[String],
) -> Result<Value, RpcError> {
    let mut rows = Vec::new();
    let mut missing_origin_ids = Vec::new();
    for row in items {
        let settings = row.get("settings").and_then(Value::as_object);
        let archived = settings
            .and_then(|s| s.get("archived"))
            .is_some_and(is_truthy);
        let read_only = settings
            .and_then(|s| s.get("readOnly"))
            .is_some_and(is_truthy);
        let row_proj = settings
            .and_then(|s| s.get("projectPath"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if archived || read_only || normalize_project_path(row_proj) != project {
            continue;
        }
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        let mut source = settings
            .and_then(|s| s.get("_coordinatorSource"))
            .filter(|v| is_truthy(v))
            .cloned();
        if source.is_none() {
            if let Some(orig_map) = origins.and_then(Value::as_object) {
                source = orig_map.get(id).cloned();
            } else {
                missing_origin_ids.push(id.to_owned());
            }
        }
        let coord_id = source
            .as_ref()
            .and_then(Value::as_str)
            .filter(|s| {
                let len = s.chars().count();
                len > 0 && len <= 256
            })
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null);
        let folder_id = settings
            .and_then(|s| s.get("folderId"))
            .and_then(Value::as_str)
            .filter(|s| {
                let len = s.chars().count();
                len > 0 && len <= 512
            })
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null);
        let title_raw = row
            .get("title")
            .filter(|v| is_truthy(v))
            .and_then(Value::as_str)
            .unwrap_or(id);
        let title: String = title_raw.chars().take(200).collect();
        let turn_count = row
            .get("msg_count")
            .and_then(strict_i64)
            .unwrap_or(0)
            .max(0);
        let created_at = row
            .get("created_at")
            .and_then(strict_i64)
            .unwrap_or(0)
            .max(0);
        let updated_at = row
            .get("updated_at")
            .and_then(strict_i64)
            .unwrap_or(0)
            .max(0);
        let mut entry = Map::new();
        entry.insert("conversationId".to_owned(), Value::String(id.to_owned()));
        entry.insert("title".to_owned(), Value::String(title));
        entry.insert("turnCount".to_owned(), Value::from(turn_count));
        entry.insert("createdAt".to_owned(), Value::from(created_at));
        entry.insert("updatedAt".to_owned(), Value::from(updated_at));
        entry.insert("coordinatorId".to_owned(), coord_id);
        entry.insert("folderId".to_owned(), folder_id);
        if busy_ids.iter().any(|b| b == id) {
            entry.insert("busy".to_owned(), Value::Bool(true));
        }
        rows.push(Value::Object(entry));
    }
    let next_cursor = if has_more {
        let Some(last) = items.last() else {
            return Err(crate::error::runtime(
                "Conversation catalog returned a nonadvancing page",
            ));
        };
        let last_ts = last.get("updated_at").and_then(strict_i64).ok_or_else(|| {
            crate::error::runtime("Conversation catalog returned invalid updated_at")
        })?;
        let last_id = last.get("id").and_then(Value::as_str).unwrap_or("");
        if let Some(prev_ts) = timestamp {
            if (last_ts, last_id) >= (prev_ts, identity) {
                return Err(crate::error::runtime(
                    "Conversation catalog returned a nonadvancing cursor",
                ));
            }
        }
        Value::String(project_conv_encode_cursor(scope, last_ts, last_id))
    } else {
        Value::Null
    };
    let coverage = if next_cursor.is_null() {
        "complete"
    } else {
        "page"
    };
    let _ = owner;
    Ok(json!({
        "conversations": rows,
        "nextCursor": next_cursor,
        "coverage": coverage,
        "missingOriginIds": missing_origin_ids,
    }))
}

/// Key and row validation for `compaction_policy`.
pub fn scheduled_compaction_key(conv_id: &str, user_id: i64) -> String {
    format!("{user_id}:{}", sha256_hex(conv_id.as_bytes()))
}

pub fn validate_scheduled_compaction_row(
    row: &Value,
    conv_id: &str,
    user_id: i64,
) -> Result<Value, RpcError> {
    if row.is_null() {
        return Ok(json!({"marker": null, "version": 0}));
    }
    let obj = row
        .as_object()
        .ok_or_else(|| crate::error::storage_integrity("Invalid scheduled compaction marker"))?;
    let val = obj
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::error::storage_integrity("Invalid scheduled compaction marker"))?;
    let ver = obj
        .get("version")
        .and_then(strict_i64)
        .filter(|&v| v >= 1)
        .ok_or_else(|| crate::error::storage_integrity("Invalid scheduled compaction marker"))?;
    if val.get("owner").and_then(strict_i64) != Some(user_id)
        || val.get("conversationId").and_then(Value::as_str) != Some(conv_id)
        || !val
            .get("requestId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        return Err(crate::error::storage_integrity(
            "Invalid scheduled compaction marker",
        ));
    }
    Ok(json!({"marker": Value::Object(val.clone()), "version": ver}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminalize_strips_runtime_keys_and_aborts_live_rounds() {
        let mut doc = json!({
            "isStreaming": true,
            "activeTaskId": "t1",
            "_runId": "r1",
            "approvalRequired": true,
            "toolRounds": [{"status": "running"}, {"status": "done"}],
            "timingTrace": {"status": "running", "running": true},
            "segments": [{"type": "tool_use", "result": {"status": "streaming"}}]
        });
        terminalize_restored_projection(&mut doc);
        assert!(doc.get("isStreaming").is_none());
        assert!(doc.get("activeTaskId").is_none());
        assert!(doc.get("_runId").is_none());
        assert!(doc.get("approvalRequired").is_none());
        assert_eq!(doc["toolRounds"][0]["status"], "aborted");
        assert_eq!(doc["toolRounds"][1]["status"], "done");
        assert_eq!(doc["timingTrace"]["status"], "aborted");
        assert_eq!(doc["timingTrace"]["running"], false);
        assert_eq!(doc["segments"][0]["result"]["status"], "aborted");
    }

    #[test]
    fn diagnostic_payload_validates_all_kinds_and_rejects_invalid_fields() {
        let tok = "a".repeat(64);

        let hdr = diagnostic_payload(
            &json!(" conv-1 "),
            &json!(7),
            "header",
            &Value::Null,
            &Value::Null,
            &Value::Null,
            &Value::Null,
            &Value::Null,
        )
        .unwrap();
        assert_eq!(
            hdr,
            json!({"conv_id": "conv-1", "user_id": 7, "kind": "header"})
        );

        let turn = diagnostic_payload(
            &json!("conv-1"),
            &json!(7),
            "turn",
            &json!(3),
            &json!(1),
            &Value::Null,
            &Value::Null,
            &Value::Null,
        )
        .unwrap();
        assert_eq!(turn["revision"], 3);
        assert_eq!(turn["index"], 1);

        let chunk = diagnostic_payload(
            &json!("conv-1"),
            &json!(7),
            "chunk",
            &json!(3),
            &json!(1),
            &json!(0),
            &Value::Null,
            &json!(tok),
        )
        .unwrap();
        assert_eq!(chunk["limit"], CHUNK_BYTES);
        assert_eq!(chunk["source_token"], tok);

        // Rejection matrix: bad kind, disallowed field on header, bad token, missing requireds, limit out of range.
        assert_eq!(
            diagnostic_payload(
                &json!("c"),
                &json!(1),
                "bogus",
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null
            ),
            Err(crate::error::bad_request(
                "kind must be header, turn or chunk",
                Some("kind".to_owned())
            ))
        );
        assert_eq!(
            diagnostic_payload(
                &json!("  "),
                &json!(1),
                "header",
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null
            ),
            Err(crate::error::bad_request(
                "conversation_id is required",
                Some("conversation_id".to_owned())
            ))
        );
        assert_eq!(
            diagnostic_payload(
                &json!("c"),
                &json!(0),
                "header",
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null
            ),
            Err(crate::error::value("user_id must be a positive integer"))
        );
        assert_eq!(
            diagnostic_payload(
                &json!("c"),
                &json!(1),
                "header",
                &json!(0),
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null
            ),
            Err(crate::error::bad_request(
                "invalid revision for header diagnostic read",
                Some("revision".to_owned())
            ))
        );
        assert_eq!(
            diagnostic_payload(
                &json!("c"),
                &json!(1),
                "turn",
                &json!(1),
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null
            ),
            Err(crate::error::bad_request(
                "revision and index are required for turn/chunk reads",
                None
            ))
        );
        assert_eq!(
            diagnostic_payload(
                &json!("c"),
                &json!(1),
                "chunk",
                &json!(1),
                &json!(0),
                &json!(0),
                &Value::Null,
                &json!("short")
            ),
            Err(crate::error::bad_request(
                "invalid source_token for diagnostic read",
                Some("source_token".to_owned())
            ))
        );
        assert_eq!(
            diagnostic_payload(
                &json!("c"),
                &json!(1),
                "chunk",
                &json!(1),
                &json!(0),
                &Value::Null,
                &Value::Null,
                &json!(tok)
            ),
            Err(crate::error::bad_request(
                "offset and source_token are required for chunk reads",
                None
            ))
        );
        assert_eq!(
            diagnostic_payload(
                &json!("c"),
                &json!(1),
                "chunk",
                &json!(1),
                &json!(0),
                &json!(0),
                &json!(CHUNK_BYTES + 1),
                &json!(tok)
            ),
            Err(crate::error::bad_request(
                format!("limit must be between 1 and {CHUNK_BYTES}"),
                Some("limit".to_owned())
            ))
        );
    }

    #[test]
    fn message_page_usage_list_and_catalog_validators_enforce_boundaries() {
        let doc = json!({"message_page": {"start": 5, "end": 10, "total_count": 10}});
        assert_eq!(validate_message_page_start(&doc, 5, None), Ok(5));
        assert_eq!(validate_message_page_start(&doc, 5, Some(10)), Ok(5));
        assert_eq!(
            validate_message_page_start(&doc, 5, Some(9)),
            Err(crate::error::runtime(
                "conversation transcript changed during a windowed read"
            ))
        );
        assert_eq!(
            validate_message_page_start(&doc, 4, None),
            Err(crate::error::runtime(
                "conversation message page is malformed"
            ))
        );

        let usage_req = validate_turn_usage_payload(
            &json!(" c1 "),
            &json!(2),
            &json!(10),
            &json!(20),
            &json!(64),
        )
        .unwrap();
        assert_eq!(usage_req["conv_id"], "c1");
        assert_eq!(
            validate_turn_usage_payload(
                &json!("c1"),
                &json!(2),
                &json!(20),
                &json!(20),
                &json!(64)
            ),
            Err(crate::error::value(
                "timestamp_gte must precede timestamp_lt"
            ))
        );
        assert_eq!(
            validate_turn_usage_payload(
                &json!("c1"),
                &json!(2),
                &json!(10),
                &json!(20),
                &json!(300)
            ),
            Err(crate::error::value(
                "title_fallback_characters must be between 0 and 256"
            ))
        );

        let good_proj = json!({
            "metadata": {"id": "c1", "title": "T", "settings": {}, "created_at": 1, "updated_at": 2},
            "message_count": 2,
            "title_fallback": "",
            "turns": [{"index": 1, "usage": {"tokens": 10}}]
        });
        assert_eq!(validate_turn_usage_projection(&good_proj), Ok(()));
        let mut bad_idx = good_proj.clone();
        bad_idx["turns"][0]["index"] = json!(2);
        assert_eq!(
            validate_turn_usage_projection(&bad_idx),
            Err(crate::error::runtime(
                "conversation turn usage projection is malformed"
            ))
        );

        let list_req = build_list_payload(
            &json!(1),
            &json!(["c1", " c2 "]),
            &json!("/repo"),
            &json!("  hello "),
            &json!(100),
            &Value::Null,
            &json!(500.0),
            "updated_at",
            &json!(25),
            true,
            &json!(["projectPath"]),
        )
        .unwrap();
        assert_eq!(list_req["ids"], json!(["c1", "c2"]));
        assert_eq!(list_req["title_contains"], "hello");
        assert_eq!(list_req["created_at_lt"], 500);
        assert_eq!(
            build_list_payload(
                &json!(1),
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null,
                &Value::Null,
                "updated_at",
                &json!(10_001),
                false,
                &Value::Null
            ),
            Err(crate::error::value("limit must be between 0 and 10000"))
        );

        let page_args = validate_catalog_page_args(
            &json!(1),
            &json!(50),
            &json!(" f1 "),
            &json!(1000),
            &json!("c9"),
            &json!(["k"]),
        )
        .unwrap();
        assert_eq!(page_args["folder_id"], "f1");
        assert_eq!(
            validate_catalog_page_args(
                &json!(1),
                &json!(50),
                &Value::Null,
                &Value::Null,
                &json!("c9"),
                &Value::Null
            ),
            Err(crate::error::value("before_id requires before_updated_at"))
        );

        let qk =
            validate_catalog_query_key(&json!(1), &json!(10), &json!(" updated_at "), &Value::Null)
                .unwrap();
        assert_eq!(qk["order_by"], "updated_at");
        assert_eq!(
            validate_catalog_query_key(&json!(1), &json!(10), &json!("  "), &Value::Null),
            Err(crate::error::value("order_by is required"))
        );
    }

    #[test]
    fn cursor_codec_project_conv_page_and_scheduled_compaction_validation() {
        let scope = project_conv_scope_key(1, "/repo");
        let cur = project_conv_encode_cursor(&scope, 1700000, "conv_1");
        assert_eq!(
            project_conv_decode_cursor(Some(&cur), &scope),
            Ok((Some(1700000), "conv_1".to_owned()))
        );
        assert_eq!(
            project_conv_decode_cursor(None, &scope),
            Ok((None, String::new()))
        );
        assert_eq!(
            project_conv_decode_cursor(Some(&cur), "wrong-scope"),
            Err(crate::error::value("Invalid project conversation cursor"))
        );
        assert_eq!(
            project_conv_decode_cursor(Some("%%%invalid%%%"), &scope),
            Err(crate::error::value("Invalid project conversation cursor"))
        );

        let items = vec![
            json!({"id": "c-arch", "updated_at": 300, "settings": {"projectPath": "/repo", "archived": true}}),
            json!({"id": "c-ro", "updated_at": 290, "settings": {"projectPath": "/repo", "readOnly": true}}),
            json!({"id": "c-other", "updated_at": 280, "settings": {"projectPath": "/elsewhere"}}),
            json!({"id": "c-1", "title": "Main", "msg_count": 4, "created_at": 100, "updated_at": 200, "settings": {"projectPath": "/repo", "_coordinatorSource": "coord-a", "folderId": "f1"}}),
            json!({"id": "c-2", "title": "", "msg_count": 1, "created_at": 90, "updated_at": 150, "settings": {"projectPath": "/repo"}}),
        ];
        let page = project_conv_build_page(
            1,
            "/repo",
            &scope,
            Some(500),
            "c-0",
            &items,
            true,
            None,
            &["c-1".to_owned()],
        )
        .unwrap();
        assert_eq!(page["coverage"], "page");
        assert_eq!(page["conversations"].as_array().unwrap().len(), 2);
        assert_eq!(page["conversations"][0]["busy"], true);
        assert_eq!(page["conversations"][0]["coordinatorId"], "coord-a");
        assert_eq!(page["conversations"][1]["title"], "c-2");
        assert_eq!(page["missingOriginIds"], json!(["c-2"]));
        assert!(page["nextCursor"].is_string());

        // Non-advancing cursor is refused.
        assert_eq!(
            project_conv_build_page(
                1,
                "/repo",
                &scope,
                Some(150),
                "c-2",
                &items,
                true,
                None,
                &[]
            ),
            Err(crate::error::runtime(
                "Conversation catalog returned a nonadvancing cursor"
            ))
        );

        // Scheduled compaction key & row validation.
        let key = scheduled_compaction_key("conv-1", 7);
        assert!(key.starts_with("7:"));
        assert_eq!(
            validate_scheduled_compaction_row(&Value::Null, "conv-1", 7),
            Ok(json!({"marker": null, "version": 0}))
        );
        let good_row = json!({
            "version": 2,
            "value": {"owner": 7, "conversationId": "conv-1", "requestId": "req-1"}
        });
        assert_eq!(
            validate_scheduled_compaction_row(&good_row, "conv-1", 7).unwrap()["version"],
            2
        );
        let wrong_owner = json!({
            "version": 2,
            "value": {"owner": 8, "conversationId": "conv-1", "requestId": "req-1"}
        });
        assert_eq!(
            validate_scheduled_compaction_row(&wrong_owner, "conv-1", 7),
            Err(crate::error::storage_integrity(
                "Invalid scheduled compaction marker"
            ))
        );
    }
}
