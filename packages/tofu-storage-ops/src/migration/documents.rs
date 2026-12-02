//! Pure-Rust migration row-to-document builders, canonical digest helpers,
//! target snapshot normalizers, and catalog/batch verification validators
//! (`lib/storage/tofudb_migration/tofudb_migration_import.py` cutover).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::codecs::{
    canonical_json_ascii, canonical_json_utf8, conversation_change_envelope,
    decode_archived_message_sequence_from_storage, decode_projection_from_storage,
    decode_task_event_payload, sha256_hex, tool_result_content_digest, ArchivedMessageLimits,
    TaskEventLimits,
};
use crate::rpc::{RpcError, RpcResult};

const COMMAND_KEY_DOMAIN: &[u8] = b"tofu.command-receipt.command.v2\x00";
const GOAL_CREATED_BY: &str = "chat_goal_mode";
const PAPER_PODCAST_STATUSES: &[&str] = &[
    "generating",
    "interrupted",
    "done",
    "script_only",
    "error",
    "aborted",
];
const WORKER_CLOCK_CEILING: i64 = 9_223_372_036_854_775_000;

fn imp_err(msg: impl Into<String>) -> RpcError {
    RpcError::new("MigrationImportError", msg)
}

// ── Wire-row decoders (handle `{"__b64__": ...}` for SQLite BLOB values) ────

fn decode_b64_marker(val: &Value) -> Option<Result<Vec<u8>, RpcError>> {
    let obj = val.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let b64 = obj.get("__b64__")?.as_str()?;
    Some(
        B64.decode(b64.as_bytes())
            .map_err(|_| imp_err("invalid base64 wire bytes")),
    )
}

fn row_get<'a>(row: &'a Map<String, Value>, key: &str) -> &'a Value {
    row.get(key).unwrap_or(&Value::Null)
}

fn row_text(val: &Value) -> RpcResult<String> {
    if let Some(s) = val.as_str() {
        return Ok(s.to_owned());
    }
    if let Some(bytes_res) = decode_b64_marker(val) {
        let bytes = bytes_res?;
        return String::from_utf8(bytes).map_err(|_| imp_err("migration text field is invalid"));
    }
    Err(imp_err("migration text field is invalid"))
}

fn row_text_or(val: &Value, default: &str) -> RpcResult<String> {
    if val.is_null() {
        return Ok(default.to_owned());
    }
    if let Some(s) = val.as_str() {
        return Ok(if s.is_empty() {
            default.to_owned()
        } else {
            s.to_owned()
        });
    }
    if let Some(bytes_res) = decode_b64_marker(val) {
        let bytes = bytes_res?;
        if bytes.is_empty() {
            return Ok(default.to_owned());
        }
        return String::from_utf8(bytes).map_err(|_| imp_err("migration text field is invalid"));
    }
    Err(imp_err("migration text field is invalid"))
}

fn row_bytes(val: &Value, err_msg: &str) -> RpcResult<Vec<u8>> {
    if let Some(bytes_res) = decode_b64_marker(val) {
        return bytes_res;
    }
    Err(imp_err(err_msg))
}

fn row_int(val: &Value) -> RpcResult<i64> {
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Ok(i);
            }
            if let Some(f) = n.as_f64() {
                if f.is_finite() && f.fract() == 0.0 {
                    return Ok(f as i64);
                }
            }
            Err(imp_err("migration integer field is invalid"))
        }
        _ => Err(imp_err("migration integer field is invalid")),
    }
}

fn row_nonneg_int(val: &Value) -> RpcResult<i64> {
    let parsed = row_int(val)?;
    if parsed < 0 {
        return Err(imp_err("migration integer field is invalid"));
    }
    Ok(parsed)
}

fn row_nonneg_int_or(val: &Value, default: i64) -> RpcResult<i64> {
    if val.is_null() || val == &Value::Bool(false) || val.as_str() == Some("") {
        return Ok(default);
    }
    row_nonneg_int(val)
}

fn row_int_or(val: &Value, default: i64) -> RpcResult<i64> {
    if val.is_null() || val == &Value::Bool(false) || val.as_str() == Some("") {
        return Ok(default);
    }
    row_int(val)
}

fn row_optional_float(val: &Value) -> RpcResult<Option<f64>> {
    match val {
        Value::Null => Ok(None),
        Value::Number(n) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(Some)
            .ok_or_else(|| imp_err("migration numeric field is invalid")),
        _ => Err(imp_err("migration numeric field is invalid")),
    }
}

fn row_bool_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn row_json_load(val: &Value) -> RpcResult<Option<Value>> {
    if val.is_null() {
        return Ok(None);
    }
    if let Some(bytes_res) = decode_b64_marker(val) {
        let bytes = bytes_res?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let s = String::from_utf8(bytes).map_err(|_| imp_err("stored JSON is invalid"))?;
        let parsed: Value =
            serde_json::from_str(&s).map_err(|_| imp_err("stored JSON is invalid"))?;
        return Ok(Some(parsed));
    }
    match val {
        Value::Object(_) | Value::Array(_) => Ok(Some(val.clone())),
        Value::String(s) => {
            if s.is_empty() {
                return Ok(None);
            }
            let parsed: Value =
                serde_json::from_str(s).map_err(|_| imp_err("stored JSON is invalid"))?;
            Ok(Some(parsed))
        }
        _ => Err(imp_err("stored JSON is not a document")),
    }
}

fn row_json_object(val: &Value, name: &str) -> RpcResult<Value> {
    match row_json_load(val)? {
        Some(v @ Value::Object(_)) => Ok(v),
        _ => Err(imp_err(format!("{name} is not a JSON object"))),
    }
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn row_obj(payload: &Value) -> RpcResult<&Map<String, Value>> {
    payload
        .get("row")
        .and_then(Value::as_object)
        .ok_or_else(|| imp_err("row object is required"))
}

fn opt_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(default)
}

// ── Core canonical, digest, and chain helpers ────────────────────────────────

fn cmp_key_elem(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::String(sa), Value::String(sb)) => sa.cmp(sb),
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(ia), Some(ib)) = (na.as_i64(), nb.as_i64()) {
                ia.cmp(&ib)
            } else {
                na.as_f64()
                    .unwrap_or(0.0)
                    .total_cmp(&nb.as_f64().unwrap_or(0.0))
            }
        }
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Bool(ba), Value::Bool(bb)) => ba.cmp(bb),
        _ => a.to_string().cmp(&b.to_string()),
    }
}

fn cmp_key_tuple(a: &[Value], b: &[Value]) -> Ordering {
    for (ea, eb) in a.iter().zip(b.iter()) {
        let ord = cmp_key_elem(ea, eb);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn op_digest_pairs(payload: &Value) -> RpcResult<Value> {
    let pairs = payload
        .get("pairs")
        .and_then(Value::as_array)
        .ok_or_else(|| imp_err("pairs array is required"))?;
    let mut parts: Vec<(Vec<Value>, String)> = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let arr = pair
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| imp_err("invalid pair entry"))?;
        let key = arr[0]
            .as_array()
            .cloned()
            .ok_or_else(|| imp_err("invalid pair key"))?;
        let doc_canon = canonical_json_ascii(&arr[1])
            .map_err(|_| imp_err("migration document is not canonical JSON"))?;
        parts.push((key, sha256_hex(doc_canon.as_bytes())));
    }
    parts.sort_by(|a, b| {
        let ord = cmp_key_tuple(&a.0, &b.0);
        if ord == Ordering::Equal {
            a.1.cmp(&b.1)
        } else {
            ord
        }
    });
    let mut hasher = Sha256::new();
    hasher.update(parts.len().to_string().as_bytes());
    for (key, item) in parts {
        let entry = canonical_json_ascii(&json!({"d": item, "k": key}))
            .map_err(|_| imp_err("migration document is not canonical JSON"))?;
        hasher.update(entry.as_bytes());
    }
    Ok(Value::String(hex::encode(hasher.finalize())))
}

fn op_row_digest(payload: &Value) -> RpcResult<Value> {
    let table = payload.get("table").and_then(Value::as_str).unwrap_or("");
    let row = row_obj(payload)?;
    let mut encoded = Map::with_capacity(row.len());
    for (k, v) in row {
        if let Some(bytes_res) = decode_b64_marker(v) {
            let bytes = bytes_res?;
            encoded.insert(k.clone(), Value::String(sha256_hex(&bytes)));
        } else {
            encoded.insert(k.clone(), v.clone());
        }
    }
    let canon = canonical_json_ascii(&json!({"row": encoded, "table": table}))
        .map_err(|_| imp_err("migration document is not canonical JSON"))?;
    Ok(Value::String(canon))
}

pub(crate) fn record_chain_step(prev: &str, doc: &Value) -> RpcResult<String> {
    let prev_bytes = hex::decode(prev).map_err(|_| imp_err("invalid digest chain"))?;
    let canon = canonical_json_ascii(doc)
        .map_err(|_| imp_err("migration document is not canonical JSON"))?;
    let mut hasher = Sha256::new();
    hasher.update(&prev_bytes);
    hasher.update(canon.as_bytes());
    Ok(hex::encode(hasher.finalize()))
}

fn op_record_chain(payload: &Value) -> RpcResult<Value> {
    let prev = payload
        .get("previous")
        .and_then(Value::as_str)
        .unwrap_or("");
    let doc = payload.get("document").unwrap_or(&Value::Null);
    Ok(Value::String(record_chain_step(prev, doc)?))
}

// ── Domain Document Builders ─────────────────────────────────────────────────

fn doc_tenant_user(row: &Map<String, Value>) -> RpcResult<Value> {
    let metadata = match row_json_load(row_get(row, "metadata"))? {
        None => json!({}),
        Some(v @ Value::Object(_)) => v,
        _ => return Err(imp_err("tenant user metadata is invalid")),
    };
    let user_id = row_text(row_get(row, "id"))?;
    let email = row_text(row_get(row, "email"))?.trim().to_lowercase();
    let password_hash = row_text_or(row_get(row, "password_hash"), "")?;
    let display_name = row_text_or(row_get(row, "display_name"), "")?;
    let role = row_text(row_get(row, "role"))?.trim().to_owned();
    let status = row_text(row_get(row, "status"))?.trim().to_owned();
    let owner_user_id = row_nonneg_int(row_get(row, "owner_user_id"))?;
    let verified = row_nonneg_int_or(row_get(row, "email_verified"), 0)?;
    if user_id.is_empty()
        || user_id.chars().count() > 256
        || email.is_empty()
        || email.chars().count() > 320
        || password_hash.chars().count() > 512
        || display_name.chars().count() > 256
        || owner_user_id < 2
        || !matches!(verified, 0 | 1)
        || !matches!(role.as_str(), "user" | "admin")
        || !matches!(status.as_str(), "active" | "suspended" | "deleted")
    {
        return Err(imp_err("tenant user snapshot is invalid"));
    }
    Ok(json!({
        "id": user_id,
        "owner_user_id": owner_user_id,
        "email": email,
        "password_hash": password_hash,
        "display_name": display_name,
        "role": role,
        "status": status,
        "created_at": row_nonneg_int(row_get(row, "created_at"))?,
        "last_login_at": row_nonneg_int_or(row_get(row, "last_login_at"), 0)?,
        "email_verified": verified != 0,
        "metadata": metadata,
    }))
}

fn doc_conversation(row: &Map<String, Value>) -> RpcResult<Value> {
    let identity = row_text(row_get(row, "id"))?;
    if identity.is_empty() || identity.chars().count() > 256 {
        return Err(imp_err("conversation identity is invalid"));
    }
    let raw_title = row_get(row, "title");
    let mut title = if raw_title.is_null() {
        "New Chat".to_owned()
    } else {
        row_text(raw_title)?
    };
    if title.is_empty() {
        title = "New Chat".to_owned();
    }
    title = title.chars().take(500).collect();
    let settings = match row_json_load(row_get(row, "settings_json"))? {
        None => json!({}),
        Some(v @ Value::Object(_)) => v,
        _ => return Err(imp_err("conversation settings are invalid")),
    };
    let user_id = row_int(row_get(row, "user_id"))?;
    let created_at_ms = row_int(row_get(row, "created_at_ms"))?;
    let updated_at_ms = row_int(row_get(row, "updated_at_ms"))?;
    let revision = match row.get("rev") {
        None => 0,
        Some(v) => row_nonneg_int(v)?,
    };
    if user_id <= 0 || created_at_ms < 0 || updated_at_ms < 0 || updated_at_ms < created_at_ms {
        return Err(imp_err("conversation snapshot is invalid"));
    }
    Ok(json!({
        "id": identity,
        "user_id": user_id,
        "title": title,
        "created_at_ms": created_at_ms,
        "updated_at_ms": updated_at_ms,
        "settings": settings,
        "rev": revision,
    }))
}

fn doc_conversation_from_target(val: &Value) -> RpcResult<Value> {
    let Some(row) = val.as_object() else {
        return Err(imp_err("conversation snapshot is invalid"));
    };
    let Some(metadata) = row.get("metadata").and_then(Value::as_object) else {
        return Err(imp_err("conversation snapshot is invalid"));
    };
    let identity = match row.get("id") {
        Some(v) if row_bool_truthy(v) => v.clone(),
        _ => metadata.get("id").cloned().unwrap_or(Value::Null),
    };
    let title = match metadata.get("title") {
        Some(v) if row_bool_truthy(v) => v.clone(),
        _ => json!("New Chat"),
    };
    let settings = match metadata.get("settings") {
        None | Some(Value::Null) => json!({}),
        Some(v) => v.clone(),
    };
    let mut synthetic = Map::new();
    synthetic.insert("id".into(), identity);
    synthetic.insert(
        "user_id".into(),
        metadata.get("user_id").cloned().unwrap_or(Value::Null),
    );
    synthetic.insert("title".into(), title);
    synthetic.insert(
        "created_at_ms".into(),
        metadata.get("created_at").cloned().unwrap_or(Value::Null),
    );
    synthetic.insert(
        "updated_at_ms".into(),
        metadata.get("updated_at").cloned().unwrap_or(Value::Null),
    );
    synthetic.insert("settings_json".into(), settings);
    synthetic.insert(
        "rev".into(),
        metadata.get("rev").cloned().unwrap_or(Value::Null),
    );
    doc_conversation(&synthetic)
}

fn doc_turn(row: &Map<String, Value>, max_pres_chars: usize) -> RpcResult<Value> {
    let turn_id = row_text(row_get(row, "turn_id"))?;
    let conversation_id = row_text(row_get(row, "conversation_id"))?;
    let presentation_id = row_text_or(row_get(row, "presentation_id"), "")?;
    let lane_id = row_text(row_get(row, "lane_id"))?;
    let parent = match row_get(row, "parent_turn_id") {
        Value::Null => None,
        v => {
            let p = row_text(v)?;
            if p.is_empty() {
                return Err(imp_err("turn parent identity is invalid"));
            }
            Some(p)
        }
    };
    let raw_status = row_get(row, "status");
    let current_attempt = match row_get(row, "current_attempt_id") {
        Value::Null => None,
        v => {
            let a = row_text(v)?;
            let status_s = raw_status.as_str().unwrap_or("");
            if a.is_empty()
                || a.chars().count() > 128
                || !matches!(
                    status_s,
                    "completed" | "failed" | "interrupted" | "truncated" | "aborted" | "superseded"
                )
            {
                return Err(imp_err("turn still has a live attempt"));
            }
            Some(a)
        }
    };
    let actor = row_text(row_get(row, "actor"))?;
    let kind = row_text(row_get(row, "kind"))?;
    let run_id = row_text_or(row_get(row, "run_id"), "")?;
    let status = row_text(raw_status)?;
    let raw_proj = row_json_load(row_get(row, "projection_json"))?.unwrap_or(Value::Null);
    let decoded_proj = decode_projection_from_storage(&raw_proj)
        .map_err(|_| imp_err("turn projection codec is invalid"))?;
    let projection = if decoded_proj.is_null() {
        json!({})
    } else {
        decoded_proj
    };
    let raw_settlement = row_json_load(row_get(row, "settlement_json"))?.unwrap_or(Value::Null);
    let settlement = if raw_settlement.is_null() {
        json!({})
    } else {
        raw_settlement
    };
    if !projection.is_object() || !settlement.is_object() {
        return Err(imp_err("turn projection or settlement is invalid"));
    }
    let ordinal = row_nonneg_int(row_get(row, "ordinal"))?;
    let revision = row_nonneg_int(row_get(row, "projection_revision"))?;
    let display_offset = match row.get("model_context_display_offset") {
        None => 0,
        Some(v) => row_nonneg_int(v)?,
    };
    if display_offset > revision {
        return Err(imp_err("turn context display offset exceeds revision"));
    }
    let created_at = row_nonneg_int(row_get(row, "created_at"))?;
    let updated_at = row_nonneg_int(row_get(row, "updated_at"))?;
    let user_id = row_int(row_get(row, "user_id"))?;
    if turn_id.is_empty()
        || turn_id.chars().count() > 128
        || conversation_id.is_empty()
        || conversation_id.chars().count() > 256
        || presentation_id.chars().count() > max_pres_chars
        || lane_id.is_empty()
        || lane_id.chars().count() > 64
        || parent.as_ref().is_some_and(|p| p.chars().count() > 128)
        || actor.is_empty()
        || actor.chars().count() > 64
        || kind.is_empty()
        || kind.chars().count() > 64
        || run_id.chars().count() > 256
        || status.is_empty()
        || status.chars().count() > 64
        || user_id <= 0
    {
        return Err(imp_err("turn snapshot is invalid"));
    }
    let mut doc = Map::new();
    doc.insert("turn_id".into(), Value::String(turn_id));
    doc.insert("conversation_id".into(), Value::String(conversation_id));
    doc.insert("presentation_id".into(), Value::String(presentation_id));
    doc.insert("lane_id".into(), Value::String(lane_id));
    doc.insert(
        "parent_turn_id".into(),
        parent.map(Value::String).unwrap_or(Value::Null),
    );
    doc.insert("ordinal".into(), json!(ordinal));
    doc.insert("actor".into(), Value::String(actor));
    doc.insert("kind".into(), Value::String(kind));
    doc.insert("run_id".into(), Value::String(run_id));
    doc.insert("status".into(), Value::String(status));
    doc.insert(
        "current_attempt_id".into(),
        current_attempt.map(Value::String).unwrap_or(Value::Null),
    );
    doc.insert("projection".into(), projection);
    doc.insert("projection_revision".into(), json!(revision));
    if display_offset != 0 {
        doc.insert("model_context_display_offset".into(), json!(display_offset));
    }
    doc.insert("settlement".into(), settlement);
    doc.insert("created_at".into(), json!(created_at));
    doc.insert("updated_at".into(), json!(updated_at));
    doc.insert("user_id".into(), json!(user_id));
    Ok(Value::Object(doc))
}

fn doc_credential(row: &Map<String, Value>) -> RpcResult<Value> {
    let Some(Value::Array(scopes_arr)) = row_json_load(row_get(row, "scopes"))? else {
        return Err(imp_err("credential scopes are invalid"));
    };
    let mut scope_set = BTreeSet::new();
    for item in &scopes_arr {
        let Some(s) = item.as_str() else {
            return Err(imp_err("credential scopes are invalid"));
        };
        if s.is_empty() {
            return Err(imp_err("credential scopes are invalid"));
        }
        scope_set.insert(s.to_owned());
    }
    let Some(metadata @ Value::Object(_)) = row_json_load(row_get(row, "metadata"))? else {
        return Err(imp_err("credential metadata is invalid"));
    };
    let Some(created_at) = row_optional_float(row_get(row, "created_at"))? else {
        return Err(imp_err("credential created_at is required"));
    };
    Ok(json!({
        "id": row_text(row_get(row, "id"))?,
        "owner_user_id": row_int(row_get(row, "owner_user_id"))?,
        "account_user_id": row_text_or(row_get(row, "account_user_id"), "")?.trim(),
        "tenant_id": row_text_or(row_get(row, "tenant_id"), "")?.trim(),
        "name": row_text(row_get(row, "name"))?.trim(),
        "prefix": row_text(row_get(row, "prefix"))?,
        "scopes": scope_set.into_iter().collect::<Vec<_>>(),
        "rate_limit_rpm": row_int_or(row_get(row, "rate_limit_rpm"), 0)?,
        "rate_limit_tpd": row_int_or(row_get(row, "rate_limit_tpd"), 0)?,
        "created_at": created_at,
        "last_used_at": row_optional_float(row_get(row, "last_used_at"))?,
        "expires_at": row_optional_float(row_get(row, "expires_at"))?,
        "disabled": row_bool_truthy(row_get(row, "disabled")),
        "revoked_at": row_optional_float(row_get(row, "revoked_at"))?,
        "metadata": metadata,
    }))
}

fn doc_credential_from_target(row: &Map<String, Value>) -> RpcResult<Value> {
    let mut norm = Map::new();
    norm.insert("id".into(), row_get(row, "id").clone());
    norm.insert(
        "owner_user_id".into(),
        row_get(row, "owner_user_id").clone(),
    );
    norm.insert(
        "account_user_id".into(),
        row.get("account_user_id")
            .filter(|v| row_bool_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    norm.insert(
        "tenant_id".into(),
        row.get("tenant_id")
            .filter(|v| row_bool_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    norm.insert("name".into(), row_get(row, "name").clone());
    norm.insert("prefix".into(), row_get(row, "prefix").clone());
    norm.insert("scopes".into(), row_get(row, "scopes").clone());
    norm.insert(
        "rate_limit_rpm".into(),
        row.get("rate_limit_rpm")
            .filter(|v| row_bool_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    norm.insert(
        "rate_limit_tpd".into(),
        row.get("rate_limit_tpd")
            .filter(|v| row_bool_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    norm.insert("created_at".into(), row_get(row, "created_at").clone());
    norm.insert(
        "last_used_at".into(),
        row.get("last_used_at").cloned().unwrap_or(Value::Null),
    );
    norm.insert(
        "expires_at".into(),
        row.get("expires_at").cloned().unwrap_or(Value::Null),
    );
    norm.insert(
        "disabled".into(),
        row.get("disabled").cloned().unwrap_or(Value::Null),
    );
    norm.insert(
        "revoked_at".into(),
        row.get("revoked_at").cloned().unwrap_or(Value::Null),
    );
    norm.insert(
        "metadata".into(),
        row.get("metadata")
            .filter(|v| row_bool_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    doc_credential(&norm)
}

fn doc_provider(row: &Map<String, Value>) -> RpcResult<Value> {
    let (models, headers) = if row.contains_key("models_json") {
        (
            row_json_load(row_get(row, "models_json"))?,
            row_json_load(row_get(row, "extra_headers_json"))?,
        )
    } else {
        (
            row.get("models").cloned(),
            row.get("extra_headers").cloned(),
        )
    };
    let Some(Value::Array(models_arr)) = models else {
        return Err(imp_err("provider models are invalid"));
    };
    if models_arr.len() > 64 {
        return Err(imp_err("provider models are invalid"));
    }
    let Some(Value::Object(headers_obj)) = headers else {
        return Err(imp_err("provider extra headers are invalid"));
    };
    if headers_obj.len() > 16 {
        return Err(imp_err("provider extra headers are invalid"));
    }
    let Some(created_at) = row_optional_float(row_get(row, "created_at"))? else {
        return Err(imp_err("provider timestamps are required"));
    };
    let Some(updated_at) = row_optional_float(row_get(row, "updated_at"))? else {
        return Err(imp_err("provider timestamps are required"));
    };
    Ok(json!({
        "id": row_text(row_get(row, "id"))?,
        "owner_user_id": row_int(row_get(row, "owner_user_id"))?,
        "tenant_id": row_text_or(row_get(row, "tenant_id"), "")?.trim(),
        "name": row_text(row_get(row, "name"))?.trim(),
        "base_url": row_text(row_get(row, "base_url"))?.trim(),
        "api_key_ciphertext": row_text_or(row_get(row, "api_key_ciphertext"), "")?.trim(),
        "key_hint": row_text_or(row_get(row, "key_hint"), "")?.trim(),
        "models": models_arr,
        "extra_headers": headers_obj,
        "thinking_format": row_text_or(row_get(row, "thinking_format"), "")?.trim(),
        "disabled": row_bool_truthy(row_get(row, "disabled")),
        "created_at": created_at,
        "updated_at": updated_at,
        "last_used_at": row_optional_float(row_get(row, "last_used_at"))?,
    }))
}

pub(crate) fn doc_record(
    row: &Map<String, Value>,
    max_entity_key_bytes: usize,
) -> RpcResult<Value> {
    let namespace = row_text(row_get(row, "namespace"))?;
    let key = row_text(row_get(row, "record_key"))?;
    if namespace.is_empty() || namespace.chars().count() > 128 {
        return Err(imp_err("record namespace is invalid"));
    }
    if key.is_empty() || 2 + namespace.len() + key.len() > max_entity_key_bytes {
        return Err(imp_err("record identity exceeds native key bound"));
    }
    let raw = row_text(row_get(row, "value_json"))?;
    if raw.trim().is_empty() {
        return Err(imp_err("stored JSON is invalid"));
    }
    let parsed = row_json_load(&Value::String(raw.clone()))?.unwrap_or(Value::Null);
    canonical_json_ascii(&parsed)
        .map_err(|_| imp_err("migration document is not canonical JSON"))?;
    let version = row_int(row_get(row, "version"))?;
    let updated = row_int(row_get(row, "updated_at_ms"))?;
    if version <= 0 || updated <= 0 {
        return Err(imp_err("record snapshot metadata must be positive u64"));
    }
    Ok(json!({
        "key": key,
        "namespace": namespace,
        "value_json": raw,
        "version": version,
        "updated_at_ms": updated,
    }))
}

fn doc_wallet(row: &Map<String, Value>) -> RpcResult<Value> {
    Ok(json!({
        "user_id": row_text(row_get(row, "user_id"))?,
        "balance_micro": row_int(row_get(row, "balance_micro"))?,
        "currency": row_text(row_get(row, "currency"))?,
        "low_balance_alert_micro": row_int(row_get(row, "low_balance_alert_micro"))?,
        "updated_at": row_int(row_get(row, "updated_at"))?,
    }))
}

fn doc_ledger(row: &Map<String, Value>) -> RpcResult<Value> {
    Ok(json!({
        "id": row_text(row_get(row, "id"))?,
        "user_id": row_text(row_get(row, "user_id"))?,
        "ts": row_int(row_get(row, "ts"))?,
        "amount_micro": row_int(row_get(row, "amount_micro"))?,
        "kind": row_text(row_get(row, "kind"))?,
        "ref_type": row_text_or(row_get(row, "ref_type"), "")?,
        "ref_id": row_text_or(row_get(row, "ref_id"), "")?,
        "balance_after_micro": row_int(row_get(row, "balance_after_micro"))?,
        "note": row_text_or(row_get(row, "note"), "")?,
    }))
}

fn doc_task_result(
    row: &Map<String, Value>,
    default_owner: Option<i64>,
    max_entity_key_bytes: usize,
    max_doc_bytes: usize,
) -> RpcResult<Value> {
    if row_text(row_get(row, "namespace"))? != "task_results" {
        return Err(imp_err(
            "task result domain source row escaped its namespace",
        ));
    }
    let task_id = row_text(row_get(row, "record_key"))?;
    if task_id.is_empty()
        || task_id.chars().count() > 512
        || 2 + "task_results".len() + task_id.len() > max_entity_key_bytes
    {
        return Err(imp_err("task result identity exceeds its bound"));
    }
    let raw = row_text(row_get(row, "value_json"))?;
    if raw.trim().is_empty() {
        return Err(imp_err("stored JSON is invalid"));
    }
    if raw.len() > max_doc_bytes {
        return Err(imp_err(
            "task result document exceeds the migration byte budget",
        ));
    }
    let Some(Value::Object(body)) = row_json_load(&Value::String(raw.clone()))? else {
        return Err(imp_err("task result snapshot is not an object"));
    };
    let owner_val = match body.get("user_id") {
        None | Some(Value::Null) => match default_owner {
            Some(o) if o > 0 => Value::from(o),
            _ => Value::Null,
        },
        Some(v) => v.clone(),
    };
    let owner_user_id = row_nonneg_int(&owner_val)?;
    if owner_user_id == 0 {
        return Err(imp_err("task result snapshot owner is invalid"));
    }
    if let Some(tf) = body.get("task_id") {
        if !tf.is_null() && tf.as_str() != Some(task_id.as_str()) {
            return Err(imp_err("task result snapshot identity differs"));
        }
    }
    let version = row_int(row_get(row, "version"))?;
    let updated = row_int(row_get(row, "updated_at_ms"))?;
    if version <= 0 || updated <= 0 {
        return Err(imp_err(
            "task result snapshot metadata must be positive u64",
        ));
    }
    Ok(json!({
        "task_id": task_id,
        "owner_user_id": owner_user_id,
        "version": version,
        "updated_at_ms": updated,
        "value_json": raw,
    }))
}

fn doc_task_result_canonical(document: &Map<String, Value>) -> RpcResult<Value> {
    let body = row_json_load(row_get(document, "value_json"))?.unwrap_or(Value::Null);
    canonical_json_ascii(&body).map_err(|_| imp_err("migration document is not canonical JSON"))?;
    Ok(json!({
        "task_id": row_get(document, "task_id"),
        "owner_user_id": row_get(document, "owner_user_id"),
        "version": row_get(document, "version"),
        "updated_at_ms": row_get(document, "updated_at_ms"),
        "value_json": body,
    }))
}

fn doc_continuation_restore_payload(document: &Map<String, Value>) -> RpcResult<Value> {
    let raw = row_text(row_get(document, "value_json"))
        .map_err(|_| imp_err("continuation projection is not canonical JSON"))?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|_| imp_err("continuation projection is not canonical JSON"))?;
    let canonical = canonical_json_utf8(&parsed)
        .map_err(|_| imp_err("continuation projection is not canonical JSON"))?;
    Ok(json!({
        "record_key": row_get(document, "key"),
        "value_json": canonical,
        "version": row_get(document, "version"),
        "updated_at_ms": row_get(document, "updated_at_ms"),
    }))
}

fn doc_desktop_egress(row: &Map<String, Value>) -> RpcResult<Value> {
    let agent_id = row_text(row_get(row, "agent_id"))?;
    let updated_at_ms = row_int(row_get(row, "updated_at_ms"))?;
    if updated_at_ms <= 0 {
        return Err(imp_err("desktop egress timestamp must be a positive u64"));
    }
    Ok(json!({"agent_id": agent_id, "updated_at_ms": updated_at_ms}))
}

fn doc_daily_cost(row: &Map<String, Value>) -> RpcResult<Value> {
    let date = row_text(row_get(row, "date"))?;
    let Some(conversations @ Value::Object(_)) = row_json_load(row_get(row, "conversations_json"))?
    else {
        return Err(imp_err("daily cost conversations are invalid"));
    };
    let Some(cost) = row_optional_float(row_get(row, "cost")).ok().flatten() else {
        return Err(imp_err("daily cost amount is invalid"));
    };
    let computed_at = row_int(row_get(row, "computed_at"))?;
    if computed_at <= 0 {
        return Err(imp_err("daily cost computed_at must be a positive u64"));
    }
    Ok(json!({
        "date": date,
        "cost": cost,
        "conversations": conversations,
        "computed_at": computed_at,
    }))
}

fn doc_rate_limit(row: &Map<String, Value>) -> RpcResult<Value> {
    let occurred_at_ms = row_int(row_get(row, "occurred_at_ms"))?;
    let expires_at_ms = row_int(row_get(row, "expires_at_ms"))?;
    if occurred_at_ms <= 0 || expires_at_ms <= occurred_at_ms {
        return Err(imp_err("rate limit event timestamps are invalid"));
    }
    Ok(json!({
        "event_id": row_text(row_get(row, "event_id"))?,
        "endpoint": row_text(row_get(row, "endpoint"))?,
        "client_key": row_text(row_get(row, "client_key"))?,
        "occurred_at_ms": occurred_at_ms,
        "expires_at_ms": expires_at_ms,
    }))
}

fn doc_queue_item(row: &Map<String, Value>, owner: i64) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "queue snapshots belong to owners outside the operator scope",
        ));
    }
    let leased = match row_get(row, "leased_until_ms") {
        Value::Null => None,
        v => Some(row_int(v)?),
    };
    let id = row_text(row_get(row, "id"))?;
    let conv_id = row_text(row_get(row, "conv_id"))?;
    let kind = row_text(row_get(row, "kind"))?;
    let position = row_int(row_get(row, "position"))?;
    let priority = row_int(row_get(row, "priority"))?;
    let created_at_ms = row_int(row_get(row, "created_at_ms"))?;
    let payload_obj = row_json_object(row_get(row, "payload_json"), "queue payload")?;
    let config_obj = row_json_object(row_get(row, "config_json"), "queue config")?;
    if id.is_empty()
        || conv_id.is_empty()
        || !matches!(
            kind.as_str(),
            "real" | "goal_continuation" | "peer_msg" | "workflow_step" | "autopilot"
        )
        || position <= 0
        || priority < 0
        || created_at_ms <= 0
        || leased.is_some_and(|l| l <= 0)
    {
        return Err(imp_err("queue item snapshot is invalid"));
    }
    Ok(json!({
        "id": id,
        "conv_id": conv_id,
        "payload": payload_obj,
        "config": config_obj,
        "position": position,
        "kind": kind,
        "priority": priority,
        "created_at_ms": created_at_ms,
        "leased_until_ms": leased,
        "lease_task_id": row_text(row_get(row, "lease_task_id"))?,
        "input_turn_id": row_text(row_get(row, "input_turn_id"))?,
        "output_turn_id": row_text(row_get(row, "output_turn_id"))?,
        "attempt_id": row_text(row_get(row, "attempt_id"))?,
    }))
}

fn doc_autopilot_marker(row: &Map<String, Value>, owner: i64) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "autopilot markers belong to owners outside the operator scope",
        ));
    }
    let conv_id = row_text(row_get(row, "conv_id"))?;
    let queue_id = row_text(row_get(row, "queue_id"))?;
    let config = row_json_object(row_get(row, "config_json"), "autopilot marker config")?;
    let created_at_ms = row_int(row_get(row, "created_at_ms"))?;
    if conv_id.is_empty() || queue_id.is_empty() || created_at_ms <= 0 {
        return Err(imp_err("autopilot marker snapshot is invalid"));
    }
    Ok(json!({
        "conv_id": conv_id,
        "queue_id": queue_id,
        "config": config,
        "created_at_ms": created_at_ms,
    }))
}

fn doc_timer(row: &Map<String, Value>, owner: i64) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "timer snapshots belong to owners outside the operator scope",
        ));
    }
    let mut doc = Map::new();
    doc.insert("user_id".into(), json!(owner));
    for field in [
        "id",
        "conv_id",
        "source_task_id",
        "check_instruction",
        "check_command",
        "continuation_message",
        "status",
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
        "promoted_at",
        "origin",
    ] {
        doc.insert(field.into(), Value::String(row_text(row_get(row, field))?));
    }
    for field in [
        "poll_interval",
        "max_polls",
        "poll_count",
        "promotion_streak",
        "fallback_streak",
    ] {
        doc.insert(field.into(), json!(row_int(row_get(row, field))?));
    }
    doc.insert(
        "tools_config".into(),
        row_json_object(row_get(row, "tools_config"), "timer tools config")?,
    );
    if doc["id"].as_str().unwrap_or("").is_empty()
        || doc["conv_id"].as_str().unwrap_or("").is_empty()
        || doc["status"].as_str().unwrap_or("").is_empty()
    {
        return Err(imp_err("timer snapshot is invalid"));
    }
    Ok(Value::Object(doc))
}

fn doc_timer_poll(row: &Map<String, Value>) -> RpcResult<Value> {
    let poll_id = row_int(row_get(row, "id"))?;
    let timer_id = row_text(row_get(row, "timer_id"))?;
    let mut doc = Map::new();
    for field in [
        "poll_time",
        "decision",
        "reason",
        "check_output",
        "model",
        "poll_id",
        "raw_output",
        "tier",
    ] {
        doc.insert(field.into(), Value::String(row_text(row_get(row, field))?));
    }
    for field in ["tokens_used", "predicate_matched", "llm_agreed"] {
        doc.insert(field.into(), json!(row_int(row_get(row, field))?));
    }
    if poll_id <= 0 || timer_id.is_empty() || doc["poll_time"].as_str().unwrap_or("").is_empty() {
        return Err(imp_err("timer poll snapshot is invalid"));
    }
    Ok(json!({"poll_id": poll_id, "timer_id": timer_id, "document": Value::Object(doc)}))
}

fn doc_scheduler_task(row: &Map<String, Value>, owner: i64) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "scheduler snapshots belong to owners outside the operator scope",
        ));
    }
    let mut doc = Map::new();
    doc.insert("user_id".into(), json!(owner));
    for field in [
        "id",
        "system_key",
        "name",
        "schedule",
        "task_type",
        "command",
        "description",
        "last_run",
        "last_result",
        "last_status",
        "created_at",
        "updated_at",
        "target_conv_id",
        "source_conv_id",
        "last_poll_at",
        "last_poll_decision",
        "last_poll_reason",
        "last_execution_at",
        "last_execution_task_id",
        "last_execution_status",
        "expires_at",
        "condition_kind",
        "condition_command",
        "condition_regex",
        "promoted_at",
    ] {
        doc.insert(field.into(), Value::String(row_text(row_get(row, field))?));
    }
    for field in [
        "enabled",
        "notify_on_failure",
        "notify_on_success",
        "max_runtime",
        "run_count",
        "fail_count",
        "poll_count",
        "execution_count",
        "max_executions",
        "promotion_streak",
        "fallback_streak",
    ] {
        doc.insert(field.into(), json!(row_int(row_get(row, field))?));
    }
    doc.insert(
        "tools_config".into(),
        row_json_object(row_get(row, "tools_config"), "scheduler tools config")?,
    );
    if doc["id"].as_str().unwrap_or("").is_empty()
        || doc["created_at"].as_str().unwrap_or("").is_empty()
    {
        return Err(imp_err("scheduler task snapshot is invalid"));
    }
    Ok(Value::Object(doc))
}

fn doc_scheduler_poll(row: &Map<String, Value>) -> RpcResult<Value> {
    let poll_id = row_int(row_get(row, "id"))?;
    let task_id = row_text(row_get(row, "task_id"))?;
    let mut doc = Map::new();
    for field in [
        "poll_time",
        "decision",
        "reason",
        "status_snapshot",
        "model",
        "execution_task_id",
        "tier",
    ] {
        doc.insert(field.into(), Value::String(row_text(row_get(row, field))?));
    }
    for field in ["tokens_used", "predicate_matched", "llm_agreed"] {
        doc.insert(field.into(), json!(row_int(row_get(row, field))?));
    }
    if poll_id <= 0 || task_id.is_empty() || doc["poll_time"].as_str().unwrap_or("").is_empty() {
        return Err(imp_err("scheduler poll snapshot is invalid"));
    }
    Ok(json!({"poll_id": poll_id, "task_id": task_id, "document": Value::Object(doc)}))
}

fn doc_worker_job(
    row: &Map<String, Value>,
    owner: i64,
    valid_statuses: &HashSet<String>,
) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "worker job snapshots belong to owners outside the operator scope",
        ));
    }
    let mut doc = Map::new();
    for field in [
        "task_id",
        "tenant_id",
        "task_kind",
        "idempotency_key",
        "request_digest",
        "status",
        "claim_owner",
        "cancel_reason",
        "result_ref",
    ] {
        doc.insert(field.into(), Value::String(row_text(row_get(row, field))?));
    }
    let int_fields = [
        "priority",
        "available_at_ms",
        "lease_deadline_ms",
        "fencing_token",
        "attempt_no",
        "heartbeat_at_ms",
        "cancel_sequence",
        "cancel_requested_at_ms",
        "replay_cursor",
        "created_at_ms",
        "updated_at_ms",
        "terminal_at_ms",
    ];
    for field in int_fields {
        doc.insert(field.into(), json!(row_int(row_get(row, field))?));
    }
    let wake_seq = match row.get("wake_sequence") {
        None => 0,
        Some(v) => row_int(v)?,
    };
    doc.insert("wake_sequence".into(), json!(wake_seq));
    let epoch = match row.get("lease_authority_epoch") {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(imp_err("worker job lease authority epoch is invalid")),
    };
    if !epoch.is_empty() && !is_lower_hex(epoch, 32) {
        return Err(imp_err("worker job lease authority epoch is invalid"));
    }
    if !epoch.is_empty() {
        doc.insert(
            "lease_authority_epoch".into(),
            Value::String(epoch.to_owned()),
        );
    }
    doc.insert(
        "payload".into(),
        row_json_object(row_get(row, "payload_json"), "worker job payload")?,
    );
    doc.insert(
        "error".into(),
        row_json_object(row_get(row, "error_json"), "worker job error")?,
    );
    let task_id = doc["task_id"].as_str().unwrap_or("");
    let task_kind = doc["task_kind"].as_str().unwrap_or("");
    let idemp = doc["idempotency_key"].as_str().unwrap_or("");
    let digest = doc["request_digest"].as_str().unwrap_or("");
    let status = doc["status"].as_str().unwrap_or("");
    let priority = doc["priority"].as_i64().unwrap_or(-1);
    let clock_bad = int_fields.iter().filter(|&&f| f != "priority").any(|&f| {
        let v = doc[f].as_i64().unwrap_or(-1);
        !(0..=WORKER_CLOCK_CEILING).contains(&v)
    });
    if task_id.is_empty()
        || task_kind.is_empty()
        || idemp.is_empty()
        || !is_lower_hex(digest, 64)
        || !valid_statuses.contains(status)
        || !(0..=1000).contains(&priority)
        || clock_bad
    {
        return Err(imp_err("worker job snapshot is invalid"));
    }
    Ok(Value::Object(doc))
}

fn goal_status_from_storage(status: &str) -> &'static str {
    match status {
        "done" => "completed",
        "error" => "failed",
        "aborted" => "cancelled",
        _ => "active",
    }
}

fn doc_orchestration_definition(row: &Map<String, Value>, owner: i64) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "orchestration snapshots belong to owners outside the operator scope",
        ));
    }
    let Some(definition @ Value::Object(_)) = row_json_load(row_get(row, "definition_json"))?
    else {
        return Err(imp_err("orchestration definition is invalid"));
    };
    let created_at_ms = row_int(row_get(row, "created_at_ms"))?;
    let updated_at_ms = row_int(row_get(row, "updated_at_ms"))?;
    if created_at_ms <= 0 || updated_at_ms < created_at_ms {
        return Err(imp_err("orchestration definition timestamps are invalid"));
    }
    Ok(json!({
        "id": row_text(row_get(row, "id"))?,
        "tenant_label": row_text(row_get(row, "tenant_id"))?.trim(),
        "name": row_text(row_get(row, "name"))?,
        "definition": definition,
        "created_at_ms": created_at_ms,
        "updated_at_ms": updated_at_ms,
    }))
}

fn doc_orchestration_run(
    row: &Map<String, Value>,
    owner: i64,
    events: &[Value],
) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "orchestration snapshots belong to owners outside the operator scope",
        ));
    }
    let Some(definition @ Value::Object(_)) = row_json_load(row_get(row, "definition"))? else {
        return Err(imp_err("orchestration run definition is invalid"));
    };
    let error_raw = row_text(row_get(row, "error"))?;
    let error = if error_raw.trim().is_empty() {
        Value::Null
    } else {
        row_json_load(&Value::String(error_raw))?.unwrap_or(Value::Null)
    };
    let status = row_text(row_get(row, "status"))?;
    if !matches!(
        status.as_str(),
        "pending" | "running" | "paused" | "done" | "error" | "aborted"
    ) {
        return Err(imp_err("orchestration run status is invalid"));
    }
    let created_at = row_int(row_get(row, "created_at"))?;
    let updated_at = row_int(row_get(row, "updated_at"))?;
    let finished_at = row_int(row_get(row, "finished_at"))?;
    if created_at <= 0 || updated_at < created_at {
        return Err(imp_err("orchestration run timestamps are invalid"));
    }
    let created_by = row_text(row_get(row, "created_by"))?;
    let tenant_label = row_text(row_get(row, "tenant_id"))?.trim().to_owned();
    let run_id = row_text(row_get(row, "id"))?;

    let mut goal_status = String::new();
    let mut goal_reason = String::new();
    let mut goal_policy = json!({});
    let mut goal_outcome = json!({});
    let mut goal_stop_report = String::new();
    if created_by == GOAL_CREATED_BY {
        let mut last: Map<String, Value> = Map::new();
        let mut started: Map<String, Value> = Map::new();
        for ev in events {
            let Some(ev_obj) = ev.as_object() else {
                continue;
            };
            let Some(Value::Object(pl)) = row_json_load(row_get(ev_obj, "payload"))? else {
                continue;
            };
            match pl.get("type").and_then(Value::as_str) {
                Some("goal_run_started") => {
                    if started.is_empty() {
                        started = pl.clone();
                    }
                    last = pl;
                }
                Some("goal_run_transition") => {
                    last = pl;
                }
                _ => {}
            }
        }
        goal_status = match last.get("status") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => goal_status_from_storage(&status).to_owned(),
        };
        goal_reason = match last.get("reason") {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        if let Some(p @ Value::Object(_)) = started.get("policy") {
            goal_policy = p.clone();
        }
        if let Some(o @ Value::Object(_)) = last.get("outcome") {
            goal_outcome = o.clone();
        }
        goal_stop_report = match last.get("stopReport") {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
    }

    let pending = match row.get("continuity_pending") {
        None => 0,
        Some(v) => row_int(v)?,
    };
    let pending_invalid = !matches!(pending, 0 | 1)
        || (pending == 1
            && (created_by != GOAL_CREATED_BY
                || status != "error"
                || error
                    .as_object()
                    .and_then(|o| o.get("kind"))
                    .and_then(Value::as_str)
                    != Some("worker_lost")
                || error
                    .as_object()
                    .and_then(|o| o.get("source"))
                    .and_then(Value::as_str)
                    != Some("orchestration.startup_recovery")));
    if pending_invalid {
        return Err(imp_err("orchestration continuity election is invalid"));
    }
    Ok(json!({
        "id": run_id,
        "tenant_label": tenant_label,
        "orch_id": row_text(row_get(row, "orch_id"))?,
        "name": row_text(row_get(row, "name"))?,
        "definition": definition,
        "input": row_text(row_get(row, "input"))?,
        "created_by": created_by,
        "created_at": created_at,
        "status": status,
        "final_text": row_text(row_get(row, "final"))?,
        "error": error,
        "updated_at": updated_at,
        "finished_at": finished_at,
        "next_event_sequence": events.len(),
        "continuity_pending": pending != 0,
        "goal_status": goal_status,
        "goal_reason": goal_reason,
        "goal_policy": goal_policy,
        "goal_outcome": goal_outcome,
        "goal_stop_report": goal_stop_report,
    }))
}

fn doc_orchestration_event(row: &Map<String, Value>, owner: i64) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "orchestration snapshots belong to owners outside the operator scope",
        ));
    }
    let payload = match row_json_load(row_get(row, "payload"))? {
        None => json!({}),
        Some(v @ Value::Object(_)) => v,
        _ => return Err(imp_err("orchestration event payload is invalid")),
    };
    let sequence = row_int(row_get(row, "seq"))?;
    if sequence < 0 {
        return Err(imp_err("orchestration event sequence is invalid"));
    }
    Ok(json!({
        "run_id": row_text(row_get(row, "run_id"))?,
        "tenant_label": row_text(row_get(row, "tenant_id"))?.trim(),
        "sequence": sequence,
        "payload": payload,
    }))
}

fn doc_swarm_session(row: &Map<String, Value>) -> RpcResult<Value> {
    let Some(specs @ Value::Array(_)) = row_json_load(row_get(row, "specs_json"))? else {
        return Err(imp_err("swarm session document is invalid"));
    };
    let Some(config @ Value::Object(_)) = row_json_load(row_get(row, "config_json"))? else {
        return Err(imp_err("swarm session document is invalid"));
    };
    let status = row_text(row_get(row, "status"))?;
    if !matches!(
        status.as_str(),
        "running" | "terminated" | "quarantined:ownerless"
    ) {
        return Err(imp_err("swarm session status is invalid"));
    }
    let created_at = row_int(row_get(row, "created_at"))?;
    let updated_at = row_int(row_get(row, "updated_at"))?;
    if created_at <= 0 || updated_at < created_at {
        return Err(imp_err("swarm session timestamps are invalid"));
    }
    Ok(json!({
        "swarm_key": row_text(row_get(row, "swarm_key"))?,
        "conv_id": row_text(row_get(row, "conv_id"))?,
        "task_id": row_text(row_get(row, "task_id"))?,
        "status": status,
        "specs": specs,
        "config": config,
        "created_at": created_at,
        "updated_at": updated_at,
    }))
}

fn doc_swarm_agent(
    row: &Map<String, Value>,
    marker: Option<&Map<String, Value>>,
) -> RpcResult<Value> {
    let Some(messages @ Value::Array(_)) = row_json_load(row_get(row, "messages_json"))? else {
        return Err(imp_err("swarm agent document is invalid"));
    };
    let Some(Value::Object(mut result)) = row_json_load(row_get(row, "result_json"))? else {
        return Err(imp_err("swarm agent document is invalid"));
    };
    let mut rounds_used = row_int(row_get(row, "rounds_used"))?;
    let mut updated_at = row_int(row_get(row, "updated_at"))?;
    if let Some(m) = marker {
        let Some(Value::Object(overlay)) = row_json_load(row_get(m, "result_json"))? else {
            return Err(imp_err("swarm checkpoint marker is invalid"));
        };
        for (k, v) in overlay {
            result.insert(k, v);
        }
        rounds_used = row_int(row_get(m, "rounds_used"))?;
        updated_at = row_int(row_get(m, "updated_at"))?;
    }
    if rounds_used < 0 || updated_at <= 0 {
        return Err(imp_err("swarm agent counters are invalid"));
    }
    Ok(json!({
        "swarm_key": row_text(row_get(row, "swarm_key"))?,
        "agent_id": row_text(row_get(row, "agent_id"))?,
        "role": row_text(row_get(row, "role"))?,
        "objective": row_text(row_get(row, "objective"))?,
        "status": row_text(row_get(row, "status"))?,
        "messages": messages,
        "result": Value::Object(result),
        "rounds_used": rounds_used,
        "delivered": row_int(row_get(row, "delivered"))? != 0,
        "updated_at": updated_at,
    }))
}

fn doc_integration_workspace(
    row: &Map<String, Value>,
    meta: Option<&Map<String, Value>>,
    owner: i64,
) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "integration snapshots belong to owners outside the operator scope",
        ));
    }
    let mut origin = json!({});
    if let Some(m) = meta {
        if let Some(v @ Value::Object(_)) = row_json_load(row_get(m, "origin_json"))? {
            origin = v;
        }
    }
    let Some(created_at) = row_optional_float(row_get(row, "created_at"))? else {
        return Err(imp_err("integration workspace timestamps are invalid"));
    };
    let Some(updated_at) = row_optional_float(row_get(row, "updated_at"))? else {
        return Err(imp_err("integration workspace timestamps are invalid"));
    };
    if created_at <= 0.0 {
        return Err(imp_err("integration workspace timestamps are invalid"));
    }
    Ok(json!({
        "id": row_int(row_get(row, "id"))?,
        "project_root": row_text(row_get(row, "project_root"))?,
        "task_id": row_text(row_get(row, "task_id"))?,
        "title": row_text(row_get(row, "title"))?,
        "workspace_path": row_text(row_get(row, "workspace_path"))?,
        "managed": row_int(row_get(row, "managed"))? != 0,
        "state": row_text(row_get(row, "state"))?,
        "base_sha": row_text(row_get(row, "base_sha"))?,
        "checkpoint_sha": row_text(row_get(row, "checkpoint_sha"))?,
        "candidate_sha": row_text(row_get(row, "candidate_sha"))?,
        "error": row_text(row_get(row, "error"))?,
        "origin": origin,
        "created_at": created_at,
        "updated_at": updated_at,
    }))
}

fn doc_integration_event(row: &Map<String, Value>, owner: i64) -> RpcResult<Value> {
    if row_int(row_get(row, "user_id"))? != owner {
        return Err(imp_err(
            "integration snapshots belong to owners outside the operator scope",
        ));
    }
    let Some(created_at) = row_optional_float(row_get(row, "created_at"))? else {
        return Err(imp_err("integration event timestamp is invalid"));
    };
    Ok(json!({
        "id": row_int(row_get(row, "id"))?,
        "project_root": row_text(row_get(row, "project_root"))?,
        "task_id": row_text(row_get(row, "task_id"))?,
        "kind": row_text(row_get(row, "kind"))?,
        "message": row_text(row_get(row, "message"))?,
        "detail": row_text(row_get(row, "detail"))?,
        "created_at": created_at,
    }))
}

fn doc_paper(name: &str, row: &Map<String, Value>) -> RpcResult<Value> {
    match name {
        "paper_library" => {
            let created_at = row_nonneg_int(row_get(row, "created_at"))?;
            let updated_at = row_nonneg_int(row_get(row, "updated_at"))?;
            if created_at <= 0 || updated_at <= 0 || updated_at < created_at {
                return Err(imp_err("paper library snapshot metadata is invalid"));
            }
            Ok(json!({
                "id": row_text(row_get(row, "id"))?,
                "title": row_text(row_get(row, "title"))?,
                "pdf_url": row_text(row_get(row, "pdf_url"))?,
                "pdf_filename": row_text(row_get(row, "pdf_filename"))?,
                "arxiv_id": row_text(row_get(row, "arxiv_id"))?,
                "paper_hash": row_text(row_get(row, "paper_hash"))?,
                "parsed_text": row_text(row_get(row, "parsed_text"))?,
                "parser_version": row_text(row_get(row, "parser_version"))?,
                "qa_history_json": row_text(row_get(row, "qa_history"))?,
                "images_json": row_text(row_get(row, "images"))?,
                "babel_cache_json": row_text(row_get(row, "babel_cache"))?,
                "page_count": row_nonneg_int(row_get(row, "page_count"))?,
                "folder_id": row_text(row_get(row, "folder_id"))?,
                "created_at": created_at,
                "updated_at": updated_at,
            }))
        }
        "paper_reports" => {
            let meta = match row_json_load(row_get(row, "meta"))? {
                None => json!({}),
                Some(v @ Value::Object(_)) => v,
                _ => return Err(imp_err("paper report metadata is invalid")),
            };
            let created_at = row_nonneg_int(row_get(row, "created_at"))?;
            if created_at <= 0 {
                return Err(imp_err("paper report snapshot metadata is invalid"));
            }
            Ok(json!({
                "paper_hash": row_text(row_get(row, "paper_hash"))?,
                "lang": row_text(row_get(row, "lang"))?,
                "report": row_text(row_get(row, "report"))?,
                "model": row_text(row_get(row, "model"))?,
                "meta": meta,
                "created_at": created_at,
            }))
        }
        "paper_translations" => {
            let created_at = row_nonneg_int(row_get(row, "created_at"))?;
            if created_at <= 0 {
                return Err(imp_err("paper translation snapshot metadata is invalid"));
            }
            Ok(json!({
                "paper_hash": row_text(row_get(row, "paper_hash"))?,
                "lang": row_text(row_get(row, "lang"))?,
                "text": row_text(row_get(row, "text"))?,
                "model": row_text(row_get(row, "model"))?,
                "created_at": created_at,
            }))
        }
        "paper_notes" => {
            let anchor = match row_json_load(row_get(row, "anchor"))? {
                None => json!({}),
                Some(v @ Value::Object(_)) => v,
                _ => return Err(imp_err("paper note anchor is invalid")),
            };
            let created_at = row_nonneg_int(row_get(row, "created_at"))?;
            let updated_at = row_nonneg_int(row_get(row, "updated_at"))?;
            if created_at <= 0 || updated_at <= 0 || updated_at < created_at {
                return Err(imp_err("paper note snapshot metadata is invalid"));
            }
            Ok(json!({
                "id": row_text(row_get(row, "id"))?,
                "paper_hash": row_text(row_get(row, "paper_hash"))?,
                "lang": row_text(row_get(row, "lang"))?,
                "anchor": anchor,
                "note": row_text(row_get(row, "note"))?,
                "created_at": created_at,
                "updated_at": updated_at,
            }))
        }
        _ => {
            let script = match row_json_load(row_get(row, "script_json"))? {
                None => json!({}),
                Some(v @ Value::Object(_)) => v,
                _ => return Err(imp_err("paper podcast script is invalid")),
            };
            let meta = match row_json_load(row_get(row, "meta"))? {
                None => json!({}),
                Some(v @ Value::Object(_)) => v,
                _ => return Err(imp_err("paper podcast metadata is invalid")),
            };
            let status = row_text(row_get(row, "status"))?;
            if !PAPER_PODCAST_STATUSES.contains(&status.as_str()) {
                return Err(imp_err("paper podcast status is invalid"));
            }
            let Some(duration) = row_optional_float(row_get(row, "duration_sec"))
                .ok()
                .flatten()
            else {
                return Err(imp_err("paper podcast duration is invalid"));
            };
            let created_at = row_nonneg_int(row_get(row, "created_at"))?;
            let updated_at = row_nonneg_int(row_get(row, "updated_at"))?;
            if created_at <= 0 || updated_at <= 0 || updated_at < created_at {
                return Err(imp_err("paper podcast snapshot metadata is invalid"));
            }
            Ok(json!({
                "paper_hash": row_text(row_get(row, "paper_hash"))?,
                "mode": row_text(row_get(row, "mode"))?,
                "lang": row_text(row_get(row, "lang"))?,
                "voice": row_text(row_get(row, "voice"))?,
                "status": status,
                "script": script,
                "file_path": row_text(row_get(row, "file_path"))?,
                "duration_sec": duration,
                "model": row_text(row_get(row, "model"))?,
                "tts_model": row_text(row_get(row, "tts_model"))?,
                "meta": meta,
                "created_at": created_at,
                "updated_at": updated_at,
            }))
        }
    }
}

fn knowledge_number(val: &Value) -> RpcResult<f64> {
    let Some(num) = row_optional_float(val).ok().flatten() else {
        return Err(imp_err("knowledge number field is invalid"));
    };
    if !num.is_finite() || num < 0.0 {
        return Err(imp_err("knowledge number field is invalid"));
    }
    Ok(if num == 0.0 { 0.0 } else { num })
}

fn doc_knowledge_settings(row: &Map<String, Value>) -> RpcResult<Value> {
    Ok(json!({
        "enabled": row_nonneg_int(row_get(row, "enabled"))? != 0,
        "visual_enrichment": row_nonneg_int(row_get(row, "visual_enrichment"))? != 0,
        "updated_at": knowledge_number(row_get(row, "updated_at"))?,
    }))
}

fn doc_knowledge_snapshot(payload: &Value) -> RpcResult<Value> {
    let row = row_obj(payload)?;
    let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
    let document_id = row_text(row_get(row, "id"))?;
    let chunk_count = row_nonneg_int(row_get(row, "chunk_count"))? as usize;

    let raw_chunks = payload
        .get("chunks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut chunks: Vec<(i64, Map<String, Value>)> = Vec::new();
    for cval in raw_chunks {
        let Some(crow) = cval.as_object() else {
            continue;
        };
        if row_int(row_get(crow, "user_id"))? != owner
            || row_text(row_get(crow, "document_id"))? != document_id
        {
            continue;
        }
        let ord = row_nonneg_int(row_get(crow, "ordinal"))?;
        let mut c = Map::new();
        c.insert("ordinal".into(), json!(ord));
        c.insert(
            "section".into(),
            Value::String(row_text(row_get(crow, "section"))?),
        );
        c.insert(
            "location".into(),
            Value::String(row_text(row_get(crow, "location"))?),
        );
        c.insert(
            "content".into(),
            Value::String(row_text(row_get(crow, "content"))?),
        );
        c.insert(
            "search_text".into(),
            Value::String(row_text(row_get(crow, "search_text"))?),
        );
        c.insert("assets".into(), json!([]));
        chunks.push((ord, c));
    }
    chunks.sort_by_key(|(o, _)| *o);
    for (idx, (ord, _)) in chunks.iter().enumerate() {
        if *ord != idx as i64 {
            return Err(imp_err("knowledge chunk ordinals are not contiguous"));
        }
    }
    if chunks.len() != chunk_count {
        return Err(imp_err("knowledge chunk_count does not match chunks"));
    }

    let raw_assets = payload
        .get("assets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut assets: Vec<(i64, Value)> = Vec::new();
    for aval in raw_assets {
        let Some(arow) = aval.as_object() else {
            continue;
        };
        if row_int(row_get(arow, "user_id"))? != owner
            || row_text(row_get(arow, "document_id"))? != document_id
        {
            continue;
        }
        let ord = row_nonneg_int(row_get(arow, "ordinal"))?;
        assets.push((
            ord,
            json!({
                "id": row_text(row_get(arow, "id"))?,
                "ordinal": ord,
                "kind": row_text(row_get(arow, "kind"))?,
                "stored_name": row_text(row_get(arow, "stored_name"))?,
                "mime_type": row_text(row_get(arow, "mime_type"))?,
                "sha256": row_text(row_get(arow, "sha256"))?,
                "size_bytes": row_nonneg_int(row_get(arow, "size_bytes"))?,
                "width": row_nonneg_int(row_get(arow, "width"))?,
                "height": row_nonneg_int(row_get(arow, "height"))?,
                "page": row_nonneg_int(row_get(arow, "page"))?,
                "pages_json": row_text(row_get(arow, "pages_json"))?,
                "bbox_json": row_text(row_get(arow, "bbox_json"))?,
                "caption": row_text(row_get(arow, "caption"))?,
                "ocr_text": row_text(row_get(arow, "ocr_text"))?,
                "description": row_text(row_get(arow, "description"))?,
                "enrichment_status": row_text(row_get(arow, "enrichment_status"))?,
                "enrichment_model": row_text(row_get(arow, "enrichment_model"))?,
                "enrichment_error": row_text(row_get(arow, "enrichment_error"))?,
                "metadata_json": row_text(row_get(arow, "metadata_json"))?,
                "created_at": knowledge_number(row_get(arow, "created_at"))?,
                "updated_at": knowledge_number(row_get(arow, "updated_at"))?,
            }),
        ));
    }
    assets.sort_by_key(|(o, _)| *o);
    for (idx, (ord, _)) in assets.iter().enumerate() {
        if *ord != idx as i64 {
            return Err(imp_err("knowledge asset ordinals are not contiguous"));
        }
    }

    let raw_links = payload
        .get("links")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut chunk_links: Vec<Vec<(i64, Value)>> = vec![Vec::new(); chunks.len()];
    for lval in raw_links {
        let Some(lrow) = lval.as_object() else {
            continue;
        };
        if row_int(row_get(lrow, "user_id"))? != owner
            || row_text(row_get(lrow, "document_id"))? != document_id
        {
            continue;
        }
        let co = row_nonneg_int(row_get(lrow, "chunk_ordinal"))? as usize;
        if co >= chunks.len() {
            return Err(imp_err("knowledge link references a missing chunk"));
        }
        let lo = row_nonneg_int(row_get(lrow, "ordinal"))?;
        chunk_links[co].push((
            lo,
            json!({
                "id": row_text(row_get(lrow, "asset_id"))?,
                "relation": row_text(row_get(lrow, "relation"))?,
            }),
        ));
    }
    let final_chunks: Vec<Value> = chunks
        .into_iter()
        .zip(chunk_links)
        .map(|((_, mut cmap), mut links)| {
            links.sort_by_key(|(o, _)| *o);
            cmap.insert(
                "assets".into(),
                Value::Array(links.into_iter().map(|(_, v)| v).collect()),
            );
            Value::Object(cmap)
        })
        .collect();

    Ok(json!({
        "id": document_id,
        "sha256": row_text(row_get(row, "sha256"))?,
        "name": row_text(row_get(row, "name"))?,
        "stored_name": row_text(row_get(row, "stored_name"))?,
        "kind": row_text(row_get(row, "kind"))?,
        "size_bytes": row_nonneg_int(row_get(row, "size_bytes"))?,
        "method": row_text(row_get(row, "method"))?,
        "warnings_json": row_text(row_get(row, "warnings_json"))?,
        "text_chars": row_nonneg_int(row_get(row, "text_chars"))?,
        "chunk_count": chunk_count,
        "pages": row_nonneg_int(row_get(row, "pages"))?,
        "scope": row_text(row_get(row, "scope"))?,
        "media_metadata_json": row_text(row_get(row, "media_metadata_json"))?,
        "created_at": knowledge_number(row_get(row, "created_at"))?,
        "updated_at": knowledge_number(row_get(row, "updated_at"))?,
        "assets": assets.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
        "chunks": final_chunks,
    }))
}

fn doc_attempt_event(row: &Map<String, Value>, max_row_bytes: usize) -> RpcResult<Value> {
    let encoded = row_get(row, "payload_json");
    let event_json = if let Some(bytes_res) = decode_b64_marker(encoded) {
        let bytes = bytes_res?;
        if bytes.len() > max_row_bytes {
            return Err(imp_err("attempt event exceeds native document bound"));
        }
        String::from_utf8(bytes).map_err(|_| imp_err("attempt event is not UTF-8"))?
    } else {
        row_text(encoded)?
    };
    if event_json.len() > max_row_bytes {
        return Err(imp_err("attempt event exceeds native document bound"));
    }
    let Some(Value::Object(event)) = row_json_load(&Value::String(event_json.clone()))? else {
        return Err(imp_err("attempt event envelope identity differs"));
    };
    let attempt_id = row_text(row_get(row, "attempt_id"))?;
    let conversation_id = row_text(row_get(row, "conversation_id"))?;
    let turn_id = row_text(row_get(row, "turn_id"))?;
    let ev_type = row_text(row_get(row, "type"))?;
    let sequence = row_nonneg_int(row_get(row, "sequence"))?;
    let proj_rev = row_nonneg_int(row_get(row, "projection_revision"))?;
    let created_at = row_nonneg_int(row_get(row, "created_at"))?;
    if sequence == 0 || created_at == 0 {
        return Err(imp_err(
            "attempt event sequence and timestamp must be positive",
        ));
    }
    let ok = event.get("attemptId").and_then(Value::as_str) == Some(attempt_id.as_str())
        && event.get("conversationId").and_then(Value::as_str) == Some(conversation_id.as_str())
        && event.get("turnId").and_then(Value::as_str) == Some(turn_id.as_str())
        && event.get("type").and_then(Value::as_str) == Some(ev_type.as_str())
        && event.get("seq").and_then(Value::as_i64) == Some(sequence)
        && event.get("projectionRevision").and_then(Value::as_i64) == Some(proj_rev);
    if !ok {
        return Err(imp_err("attempt event envelope identity differs"));
    }
    Ok(json!({
        "attempt_id": attempt_id,
        "conversation_id": conversation_id,
        "turn_id": turn_id,
        "type": ev_type,
        "sequence": sequence,
        "projection_revision": proj_rev,
        "created_at": created_at,
        "event_json": event_json,
    }))
}

fn receipt_response_hex(row: &Map<String, Value>, max_row_bytes: usize) -> RpcResult<String> {
    let raw = row_bytes(
        row_get(row, "response_json"),
        "receipt response is not stored bytes",
    )?;
    if raw.len() > max_row_bytes {
        return Err(imp_err(
            "receipt response exceeds the native document bound",
        ));
    }
    Ok(hex::encode(raw))
}

fn doc_command_receipt_v2(
    row: &Map<String, Value>,
    tenant_id: i64,
    owner_id: i64,
    max_row_bytes: usize,
) -> RpcResult<Value> {
    let command_key_val = row_get(row, "command_key");
    let command_key_hex = if let Some(s) = command_key_val.as_str() {
        if !is_lower_hex(s, 64) {
            return Err(imp_err(
                "command receipt v2 identity is not a 32-byte digest",
            ));
        }
        s.to_owned()
    } else if let Some(bytes_res) = decode_b64_marker(command_key_val) {
        let bytes = bytes_res?;
        if bytes.len() != 32 {
            return Err(imp_err(
                "command receipt v2 identity is not a 32-byte digest",
            ));
        }
        hex::encode(bytes)
    } else {
        return Err(imp_err(
            "command receipt v2 identity is not a 32-byte digest",
        ));
    };
    let req_bytes = row_bytes(
        row_get(row, "request_digest"),
        "command receipt v2 identity is not a 32-byte digest",
    )?;
    if req_bytes.len() != 32 {
        return Err(imp_err(
            "command receipt v2 identity is not a 32-byte digest",
        ));
    }
    Ok(json!({
        "tenant_id": tenant_id,
        "owner_user_id": owner_id,
        "command_key": command_key_hex,
        "operation": row_text(row_get(row, "operation"))?,
        "request_digest": hex::encode(req_bytes),
        "response_hex": receipt_response_hex(row, max_row_bytes)?,
        "committed_at_ms": row_nonneg_int(row_get(row, "committed_at_ms"))?,
    }))
}

fn doc_legacy_command_receipt(
    row: &Map<String, Value>,
    tenant_id: i64,
    source_uuid: &str,
    max_row_bytes: usize,
) -> RpcResult<Value> {
    let command_id = row_text(row_get(row, "command_id"))?;
    if command_id.is_empty() || command_id.len() > 200 || command_id.contains('\0') {
        return Err(imp_err("legacy receipt command identity is invalid"));
    }
    let digest_text = row_text(row_get(row, "request_digest"))?;
    if !is_lower_hex(&digest_text, 64) {
        return Err(imp_err(
            "legacy receipt request digest is not a SHA-256 hex identity",
        ));
    }
    let mut key_in = Vec::with_capacity(COMMAND_KEY_DOMAIN.len() + command_id.len());
    key_in.extend_from_slice(COMMAND_KEY_DOMAIN);
    key_in.extend_from_slice(command_id.as_bytes());
    Ok(json!({
        "tenant_id": tenant_id,
        "source_authority_uuid": source_uuid,
        "command_key": sha256_hex(&key_in),
        "operation": row_text(row_get(row, "operation"))?,
        "request_digest": digest_text,
        "response_hex": receipt_response_hex(row, max_row_bytes)?,
        "committed_at_ms": row_nonneg_int(row_get(row, "committed_at_ms"))?,
    }))
}

fn doc_storage_event(
    row: &Map<String, Value>,
    tenant_id: i64,
    owner_id: i64,
    max_row_bytes: usize,
) -> RpcResult<Value> {
    let raw_val = row_get(row, "event_json");
    let encoded_bytes = if let Some(bytes_res) = decode_b64_marker(raw_val) {
        bytes_res?
    } else if let Some(s) = raw_val.as_str() {
        s.as_bytes().to_vec()
    } else {
        return Err(imp_err("storage event payload is not decodable"));
    };
    let payload = decode_task_event_payload(&encoded_bytes, TaskEventLimits::default())
        .map_err(|_| imp_err("storage event payload is not decodable"))?;
    if payload.len() > max_row_bytes {
        return Err(imp_err("storage event exceeds the native document bound"));
    }
    Ok(json!({
        "tenant_id": tenant_id,
        "owner_user_id": owner_id,
        "task_id": row_text(row_get(row, "task_id"))?,
        "sequence": row_nonneg_int(row_get(row, "sequence"))?,
        "event_type": row_text(row_get(row, "event_type"))?,
        "payload_json_hex": hex::encode(payload),
        "created_at_ms": row_nonneg_int(row_get(row, "created_at_ms"))?,
    }))
}

fn doc_conversation_sync_event(
    row: &Map<String, Value>,
    tenant_id: i64,
    owner_id: i64,
    attempt_event_payload_json: Option<&Value>,
) -> RpcResult<Value> {
    let conversation_id = row_text(row_get(row, "conversation_id"))?;
    let sync_sequence = row_nonneg_int(row_get(row, "sync_sequence"))?;
    let change_type = row_text(row_get(row, "change_type"))?;
    let created_at = row_nonneg_int(row_get(row, "created_at"))?;
    let attempt_seq_val = row_get(row, "attempt_sequence");
    let (event, event_bytes) = if attempt_seq_val.is_null() {
        let raw_text = row_text(row_get(row, "event_json"))?;
        let Some(ev @ Value::Object(_)) = row_json_load(&Value::String(raw_text.clone()))? else {
            return Err(imp_err("conversation sync event payload is not an object"));
        };
        (ev, raw_text.into_bytes())
    } else {
        let sequence = row_nonneg_int(attempt_seq_val)?;
        let turn_id = row_text_or(row_get(row, "turn_id"), "")?;
        let attempt_id = row_text_or(row_get(row, "attempt_id"), "")?;
        if change_type != "attempt.event" || turn_id.is_empty() || attempt_id.is_empty() {
            return Err(imp_err("attempt-event change reference is invalid"));
        }
        let ae_loaded = match attempt_event_payload_json {
            None | Some(Value::Null) => None,
            Some(v) => row_json_load(v)?,
        };
        let Some(Value::Object(ae_obj)) = ae_loaded else {
            return Err(imp_err("attempt-event change reference is unresolved"));
        };
        if ae_obj.get("seq").and_then(Value::as_i64) != Some(sequence)
            || ae_obj.get("conversationId").and_then(Value::as_str)
                != Some(conversation_id.as_str())
            || ae_obj.get("turnId").and_then(Value::as_str) != Some(turn_id.as_str())
            || ae_obj.get("attemptId").and_then(Value::as_str) != Some(attempt_id.as_str())
            || !ae_obj.get("payload").is_some_and(Value::is_object)
        {
            return Err(imp_err("attempt-event change reference is unresolved"));
        }
        let env = conversation_change_envelope(&json!({
            "conversation_id": conversation_id,
            "sync_sequence": sync_sequence,
            "change_type": "attempt.event",
            "occurred_at": created_at,
            "payload": {"event": Value::Object(ae_obj)},
            "turn_id": turn_id,
            "attempt_id": attempt_id,
        }))?;
        let bytes = canonical_json_ascii(&env)?.into_bytes();
        (env, bytes)
    };
    if event.get("conversationId").and_then(Value::as_str) != Some(conversation_id.as_str())
        || event.get("syncSeq").and_then(Value::as_i64) != Some(sync_sequence)
    {
        return Err(imp_err("conversation sync event envelope identity differs"));
    }
    let mut doc = Map::new();
    doc.insert("tenant_id".into(), json!(tenant_id));
    doc.insert("owner_user_id".into(), json!(owner_id));
    doc.insert("conversation_id".into(), Value::String(conversation_id));
    doc.insert("sync_sequence".into(), json!(sync_sequence));
    doc.insert("change_type".into(), Value::String(change_type));
    doc.insert("created_at_ms".into(), json!(created_at));
    doc.insert(
        "event_json_hex".into(),
        Value::String(hex::encode(event_bytes)),
    );
    for key in ["turn_id", "attempt_id"] {
        let v = row_text_or(row_get(row, key), "")?;
        if !v.is_empty() {
            doc.insert(key.into(), Value::String(v));
        }
    }
    if !attempt_seq_val.is_null() {
        doc.insert(
            "attempt_sequence".into(),
            json!(row_nonneg_int(attempt_seq_val)?),
        );
    }
    Ok(Value::Object(doc))
}

fn doc_attempt(row: &Map<String, Value>) -> RpcResult<Value> {
    let mut doc = Map::new();
    for name in [
        "attempt_id",
        "conversation_id",
        "turn_id",
        "command_id",
        "task_id",
        "operation",
        "dispatch_mode",
        "queue_id",
        "queue_state",
        "status",
    ] {
        doc.insert(name.into(), Value::String(row_text(row_get(row, name))?));
    }
    if matches!(doc["status"].as_str(), Some("pending") | Some("running")) {
        return Err(imp_err("live attempts must settle before migration"));
    }
    for name in ["base_projection_revision", "created_at", "settled_at"] {
        doc.insert(name.into(), json!(row_nonneg_int(row_get(row, name))?));
    }
    for name in ["started_at", "superseded_at"] {
        let val = match row_get(row, name) {
            Value::Null => Value::Null,
            v => json!(row_nonneg_int(v)?),
        };
        doc.insert(name.into(), val);
    }
    for name in ["resume_anchor", "config", "error", "timing_trace"] {
        let col = format!("{name}_json");
        let loaded = row_json_load(row_get(row, &col))?.unwrap_or(Value::Null);
        if name != "error" && !loaded.is_object() {
            return Err(imp_err("attempt snapshot JSON field is not an object"));
        }
        doc.insert(name.into(), loaded);
    }
    Ok(Value::Object(doc))
}

fn doc_compaction_archive(row: &Map<String, Value>, max_decoded_bytes: usize) -> RpcResult<Value> {
    if row_bool_truthy(row_get(row, "archive_scope")) {
        return Err(imp_err(
            "child archive migration requires its invocation adapter",
        ));
    }
    let decode_seq = |val: &Value| -> RpcResult<Vec<Value>> {
        let Some(Value::Array(stored)) = row_json_load(val)? else {
            return Err(imp_err("archive messages are not an array"));
        };
        let mut result = Vec::with_capacity(stored.len());
        let mut size = 2usize;
        for msg in stored {
            let decoded_vec = decode_archived_message_sequence_from_storage(
                &Value::Array(vec![msg]),
                ArchivedMessageLimits::default(),
            )
            .map_err(|_| imp_err("archive stored message codec is invalid"))?;
            let decoded = decoded_vec.into_iter().next().unwrap_or(Value::Null);
            let serialized = serde_json::to_string(&decoded)
                .map_err(|_| imp_err("archive stored message codec is invalid"))?;
            size += serialized.len() + usize::from(!result.is_empty());
            if size > max_decoded_bytes {
                return Err(imp_err(
                    "decoded archive transcript exceeds migration bound",
                ));
            }
            result.push(decoded);
        }
        Ok(result)
    };
    let messages = decode_seq(row_get(row, "messages_json"))?;
    let post = match row_get(row, "post_messages_json") {
        Value::Null => Value::Null,
        v => Value::Array(decode_seq(v)?),
    };
    let Some(receipt @ Value::Object(_)) = row_json_load(row_get(row, "receipt_json"))? else {
        return Err(imp_err("archive receipt is not an object"));
    };
    let mut doc = Map::new();
    for field in [
        "archive_id",
        "archive_scope",
        "conversation_id",
        "summary",
        "trigger",
        "task_id",
        "model",
        "reason",
    ] {
        doc.insert(field.into(), Value::String(row_text(row_get(row, field))?));
    }
    for field in [
        "round_num",
        "tokens_before",
        "tokens_after",
        "msgs_before",
        "msgs_after",
        "payload_size",
        "created_at_ms",
    ] {
        doc.insert(field.into(), json!(row_nonneg_int(row_get(row, field))?));
    }
    doc.insert("messages".into(), Value::Array(messages));
    doc.insert("post_messages".into(), post);
    doc.insert("receipt".into(), receipt);
    Ok(Value::Object(doc))
}

fn doc_raw_archive(row: &Map<String, Value>) -> RpcResult<Value> {
    let mut doc = Map::new();
    for field in [
        "archive_id",
        "conversation_id",
        "turn_id",
        "attempt_id",
        "task_id",
        "request_sha256",
        "response_sha256",
        "integrity",
        "truncation_reason",
    ] {
        doc.insert(field.into(), Value::String(row_text(row_get(row, field))?));
    }
    for field in [
        "round_num",
        "transport_attempt",
        "request_bytes",
        "response_bytes",
        "stored_bytes",
        "created_at_ms",
    ] {
        doc.insert(field.into(), json!(row_nonneg_int(row_get(row, field))?));
    }
    let mut size = 0usize;
    for part in ["request", "response"] {
        let col = format!("{part}_blob");
        let raw = row_bytes(
            row_get(row, &col),
            "raw archive compressed part is not bytes",
        )?;
        size += raw.len();
        doc.insert(format!("{part}_blob_b64"), Value::String(B64.encode(&raw)));
    }
    if doc["stored_bytes"].as_i64() != Some(size as i64) {
        return Err(imp_err("raw archive stored byte count differs"));
    }
    let Some(summary @ Value::Object(_)) = row_json_load(row_get(row, "summary_json"))? else {
        return Err(imp_err("raw archive summary is not an object"));
    };
    doc.insert("summary".into(), summary);
    Ok(Value::Object(doc))
}

fn doc_chat_artifact(row: &Map<String, Value>) -> RpcResult<Value> {
    let Some(source_ref @ Value::Object(_)) = row_json_load(row_get(row, "source_ref"))? else {
        return Err(imp_err("chat artifact JSON fields are invalid"));
    };
    let Some(meta @ Value::Object(_)) = row_json_load(row_get(row, "meta"))? else {
        return Err(imp_err("chat artifact JSON fields are invalid"));
    };
    let content = row_text(row_get(row, "content"))?;
    let content_sha256 = row_text(row_get(row, "content_sha256"))?;
    if sha256_hex(content.as_bytes()) != content_sha256 {
        return Err(imp_err("chat artifact content digest differs"));
    }
    let size_bytes = row_nonneg_int(row_get(row, "size_bytes"))?;
    if size_bytes != content.len() as i64 {
        return Err(imp_err("chat artifact size differs from its content"));
    }
    let version = row_int(row_get(row, "version"))?;
    if version <= 0 {
        return Err(imp_err("chat artifact version is invalid"));
    }
    let parent_id = row_text_or(row_get(row, "parent_id"), "")?;
    if (version == 1) != parent_id.is_empty() {
        return Err(imp_err("chat artifact version chain is invalid"));
    }
    Ok(json!({
        "id": row_text(row_get(row, "id"))?,
        "conv_id": row_text(row_get(row, "conv_id"))?,
        "task_id": row_text_or(row_get(row, "task_id"), "")?,
        "msg_id": row_text_or(row_get(row, "msg_id"), "")?,
        "source": row_text(row_get(row, "source"))?,
        "source_ref": source_ref,
        "format": row_text(row_get(row, "format"))?,
        "title": row_text_or(row_get(row, "title"), "")?,
        "content": content,
        "content_sha256": content_sha256,
        "size_bytes": size_bytes,
        "version": version,
        "parent_id": parent_id,
        "pinned": row_bool_truthy(row_get(row, "pinned")),
        "meta": meta,
        "created_at": row_nonneg_int(row_get(row, "created_at"))?,
        "deleted_at": row_nonneg_int_or(row_get(row, "deleted_at"), 0)?,
    }))
}

fn doc_tool_result(row: &Map<String, Value>, query_media_type: &str) -> RpcResult<Value> {
    let content = row_text(row_get(row, "content"))?;
    let content_sha256 = row_text(row_get(row, "content_sha256"))?;
    let media_type = row_text_or(row_get(row, "media_type"), "text/plain")?;
    if tool_result_content_digest(&content, content.as_bytes(), &media_type, query_media_type)
        != content_sha256
    {
        return Err(imp_err("tool result content digest differs"));
    }
    let size_bytes = row_nonneg_int(row_get(row, "size_bytes"))?;
    if size_bytes != content.len() as i64 {
        return Err(imp_err("tool result size differs from its content"));
    }
    Ok(json!({
        "content_sha256": content_sha256,
        "content": content,
        "media_type": media_type,
        "size_bytes": size_bytes,
        "created_at_ms": row_nonneg_int(row_get(row, "created_at_ms"))?,
        "expires_at_ms": row_nonneg_int(row_get(row, "expires_at_ms"))?,
        "last_accessed_at_ms": row_nonneg_int(row_get(row, "last_accessed_at_ms"))?,
    }))
}

fn doc_browser_observation(row: &Map<String, Value>) -> RpcResult<Value> {
    let hints = match row_json_load(row_get(row, "hints_json"))? {
        None => json!([]),
        Some(v @ Value::Array(_)) => v,
        _ => return Err(imp_err("browser observation hints are invalid")),
    };
    Ok(json!({
        "schema_version": row_int(row_get(row, "schema_version"))?,
        "origin": row_text(row_get(row, "origin"))?,
        "route_family": row_text(row_get(row, "route_family"))?,
        "operation": row_text(row_get(row, "operation"))?,
        "strategy": row_text(row_get(row, "strategy"))?,
        "api_hints": hints,
        "anti_bot_vendor": row_text_or(row_get(row, "anti_bot_vendor"), "")?,
        "auth_signal": row_text_or(row_get(row, "auth_signal"), "none")?,
        "status": row_text(row_get(row, "status"))?,
        "confidence_milli": row_int(row_get(row, "confidence_milli"))?,
        "visit_count": row_nonneg_int(row_get(row, "visit_count"))?,
        "successful_visits": row_nonneg_int(row_get(row, "successful_visits"))?,
        "hinted_visits": row_nonneg_int(row_get(row, "hinted_visits"))?,
        "hint_match_visits": row_nonneg_int(row_get(row, "hint_match_visits"))?,
        "consecutive_failures": row_nonneg_int(row_get(row, "consecutive_failures"))?,
        "last_outcome": row_text(row_get(row, "last_outcome"))?,
        "last_elapsed_ms": row_nonneg_int(row_get(row, "last_elapsed_ms"))?,
        "last_verified_at_ms": row_nonneg_int(row_get(row, "last_verified_at_ms"))?,
        "last_observed_at_ms": row_nonneg_int(row_get(row, "last_observed_at_ms"))?,
        "expires_at_ms": row_nonneg_int(row_get(row, "expires_at_ms"))?,
        "payload_bytes": row_nonneg_int(row_get(row, "payload_bytes"))?,
    }))
}

fn doc_model_routing_authority(row: &Map<String, Value>) -> RpcResult<Value> {
    let Some(document @ Value::Object(_)) = row_json_load(row_get(row, "document_json"))? else {
        return Err(imp_err("model routing authority document is invalid"));
    };
    let backup = match row_json_load(row_get(row, "backup_json"))? {
        None => Value::Null,
        Some(v @ Value::Object(_)) => v,
        _ => return Err(imp_err("model routing backup document is invalid")),
    };
    let receipt = match row_json_load(row_get(row, "migration_receipt_json"))? {
        None => Value::Null,
        Some(v @ Value::Object(_)) => v,
        _ => return Err(imp_err("model routing migration receipt is invalid")),
    };
    let Some(updated_at) = row_optional_float(row_get(row, "updated_at"))? else {
        return Err(imp_err("model routing authority timestamp is invalid"));
    };
    if updated_at <= 0.0 {
        return Err(imp_err("model routing authority timestamp is invalid"));
    }
    Ok(json!({
        "tenant_id": row_text_or(row_get(row, "tenant_id"), "")?,
        "revision": row_nonneg_int(row_get(row, "revision"))?,
        "document": document,
        "backup": backup,
        "migration_receipt": receipt,
        "updated_at": updated_at,
    }))
}

fn doc_model_routing_secret(row: &Map<String, Value>) -> RpcResult<Value> {
    let Some(created_at) = row_optional_float(row_get(row, "created_at"))? else {
        return Err(imp_err("model routing secret timestamps are invalid"));
    };
    let Some(updated_at) = row_optional_float(row_get(row, "updated_at"))? else {
        return Err(imp_err("model routing secret timestamps are invalid"));
    };
    if created_at <= 0.0 || updated_at <= 0.0 {
        return Err(imp_err("model routing secret timestamps are invalid"));
    }
    Ok(json!({
        "tenant_id": row_text_or(row_get(row, "tenant_id"), "")?,
        "secret_reference": row_text(row_get(row, "secret_reference"))?,
        "ciphertext": row_text(row_get(row, "ciphertext"))?,
        "key_hint": row_text_or(row_get(row, "key_hint"), "")?,
        "created_at": created_at,
        "updated_at": updated_at,
    }))
}

fn doc_plugin_manifest(row: &Map<String, Value>) -> RpcResult<Value> {
    let Some(manifest @ Value::Object(_)) = row_json_load(row_get(row, "manifest_json"))? else {
        return Err(imp_err("plugin manifest is invalid"));
    };
    let version = row_int(row_get(row, "manifest_version"))?;
    if version <= 0 {
        return Err(imp_err("plugin manifest version is invalid"));
    }
    let ns = row_text(row_get(row, "namespace"))?;
    if manifest.get("namespace").and_then(Value::as_str) != Some(ns.as_str()) {
        return Err(imp_err("plugin manifest identity differs"));
    }
    Ok(json!({
        "namespace": ns,
        "manifest_version": version,
        "manifest_json": manifest,
        "updated_at_ms": row_nonneg_int(row_get(row, "updated_at_ms"))?,
    }))
}

fn doc_plugin_row(row: &Map<String, Value>) -> RpcResult<Value> {
    let raw = row_text(row_get(row, "document_json"))?;
    let Some(Value::Object(_)) = row_json_load(&Value::String(raw.clone()))? else {
        return Err(imp_err("plugin row document is not an object"));
    };
    let version = row_int(row_get(row, "version"))?;
    if version <= 0 {
        return Err(imp_err("plugin row version is invalid"));
    }
    Ok(json!({
        "namespace": row_text(row_get(row, "namespace"))?,
        "table_name": row_text(row_get(row, "table_name"))?,
        "row_key": row_text(row_get(row, "row_key"))?,
        "document_json": raw,
        "version": version,
        "updated_at_ms": row_nonneg_int(row_get(row, "updated_at_ms"))?,
    }))
}

fn doc_plugin_unique(row: &Map<String, Value>) -> RpcResult<Value> {
    Ok(json!({
        "namespace": row_text(row_get(row, "namespace"))?,
        "table_name": row_text(row_get(row, "table_name"))?,
        "index_name": row_text(row_get(row, "index_name"))?,
        "index_value": row_text(row_get(row, "index_value"))?,
        "row_key": row_text(row_get(row, "row_key"))?,
    }))
}

fn doc_project_brain(row: &Map<String, Value>) -> RpcResult<Value> {
    let raw = row_text(row_get(row, "projection_json"))?;
    let Some(proj @ Value::Object(_)) = row_json_load(&Value::String(raw))? else {
        return Err(imp_err("project brain projection is invalid"));
    };
    let head_seq = row_nonneg_int(row_get(row, "head_sequence"))?;
    let ckpt_seq = row_nonneg_int_or(row_get(row, "checkpoint_sequence"), 0)?;
    let project_key = row_text(row_get(row, "project_key"))?;
    if proj.get("headSequence").and_then(Value::as_i64) != Some(head_seq)
        || proj.get("checkpointSequence").and_then(Value::as_i64) != Some(ckpt_seq)
        || proj.get("projectKey").and_then(Value::as_str) != Some(project_key.as_str())
    {
        return Err(imp_err(
            "project brain projection disagrees with its source row",
        ));
    }
    let canonical = canonical_json_utf8(&proj)?;
    Ok(json!({
        "project_key": project_key,
        "head_sequence": head_seq,
        "checkpoint_sequence": ckpt_seq,
        "projection_json": canonical,
        "updated_at_ms": row_nonneg_int(row_get(row, "updated_at_ms"))?,
    }))
}

fn doc_optimizer_proposal(row: &Map<String, Value>) -> RpcResult<Value> {
    let Some(confidence) = row_optional_float(row_get(row, "confidence"))
        .ok()
        .flatten()
    else {
        return Err(imp_err("optimizer proposal confidence is invalid"));
    };
    Ok(json!({
        "id": row_text(row_get(row, "id"))?,
        "created_at": row_text(row_get(row, "created_at"))?,
        "title": row_text(row_get(row, "title"))?,
        "rationale": row_text(row_get(row, "rationale"))?,
        "action_type": row_text(row_get(row, "action_type"))?,
        "action_args": row_text(row_get(row, "action_args"))?,
        "severity": row_text(row_get(row, "severity"))?,
        "confidence": confidence,
        "evidence": row_text(row_get(row, "evidence"))?,
        "status": row_text(row_get(row, "status"))?,
        "status_reason": row_text(row_get(row, "status_reason"))?,
    }))
}

fn doc_optimizer_action(row: &Map<String, Value>) -> RpcResult<Value> {
    Ok(json!({
        "id": row_text(row_get(row, "id"))?,
        "proposal_id": row_text(row_get(row, "proposal_id"))?,
        "applied_at": row_text(row_get(row, "applied_at"))?,
        "expires_at": row_text_or(row_get(row, "expires_at"), "")?,
        "pre_metric": row_text_or(row_get(row, "pre_metric"), "")?,
        "outcome_metric": row_text_or(row_get(row, "outcome_metric"), "")?,
        "outcome_recorded_at": row_text_or(row_get(row, "outcome_recorded_at"), "")?,
        "reverted_at": row_text_or(row_get(row, "reverted_at"), "")?,
        "revert_reason": row_text_or(row_get(row, "revert_reason"), "")?,
    }))
}

fn doc_log_aggregate(row: &Map<String, Value>) -> RpcResult<Value> {
    let mut first_seen = row_nonneg_int(row_get(row, "first_seen"))?;
    let mut last_seen = row_nonneg_int(row_get(row, "last_seen"))?;
    if first_seen == 0 {
        first_seen = if last_seen != 0 { last_seen } else { 1 };
    }
    if last_seen < first_seen {
        last_seen = first_seen;
    }
    let count = row_int(row_get(row, "count"))?.max(1);
    Ok(json!({
        "fingerprint": row_text(row_get(row, "fingerprint"))?,
        "level": row_text(row_get(row, "level"))?,
        "logger": row_text_or(row_get(row, "logger"), "")?,
        "template": row_text_or(row_get(row, "template"), "")?,
        "sample": row_text_or(row_get(row, "sample"), "")?,
        "count": count,
        "first_seen": first_seen,
        "last_seen": last_seen,
        "updated_at_ms": last_seen,
    }))
}

fn doc_billing_payment(row: &Map<String, Value>) -> RpcResult<Value> {
    let raw = match row_json_load(row_get(row, "raw"))? {
        None => json!({}),
        Some(v @ Value::Object(_)) => v,
        _ => return Err(imp_err("billing payment raw document is invalid")),
    };
    let status = row_text(row_get(row, "status"))?;
    let settled_at = row_nonneg_int_or(row_get(row, "settled_at"), 0)?;
    if !matches!(status.as_str(), "pending" | "settled" | "failed") {
        return Err(imp_err("billing payment status is invalid"));
    }
    if (status == "settled") != (settled_at > 0) {
        return Err(imp_err("billing payment settlement is inconsistent"));
    }
    Ok(json!({
        "id": row_text(row_get(row, "id"))?,
        "user_id": row_text(row_get(row, "user_id"))?,
        "provider": row_text(row_get(row, "provider"))?,
        "provider_id": row_text_or(row_get(row, "provider_id"), "")?,
        "amount_minor": row_nonneg_int(row_get(row, "amount_minor"))?,
        "currency": row_text_or(row_get(row, "currency"), "USD")?,
        "credit_micro": row_nonneg_int(row_get(row, "credit_micro"))?,
        "status": status,
        "created_at": row_nonneg_int(row_get(row, "created_at"))?,
        "settled_at": settled_at,
        "raw": raw,
    }))
}

fn op_redeem_batches(payload: &Value) -> RpcResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    type GroupKey = (String, i64, String, i64, i64, String);
    let mut groups: BTreeMap<GroupKey, (Vec<String>, Vec<Value>)> = BTreeMap::new();
    for rval in rows {
        let Some(row) = rval.as_object() else {
            continue;
        };
        let code = row_text(row_get(row, "code"))?;
        let amount_micro = row_nonneg_int(row_get(row, "amount_micro"))?;
        let batch_label = row_text_or(row_get(row, "batch"), "")?;
        let created_by = row_text_or(row_get(row, "created_by"), "")?;
        let created_at = row_nonneg_int(row_get(row, "created_at"))?;
        let expires_at = row_nonneg_int_or(row_get(row, "expires_at"), 0)?;
        let note = row_text_or(row_get(row, "note"), "")?;
        let redeemed_by = row_text_or(row_get(row, "redeemed_by"), "")?;
        let redeemed_at = row_nonneg_int_or(row_get(row, "redeemed_at"), 0)?;
        if !redeemed_by.is_empty() != (redeemed_at != 0) {
            return Err(imp_err("redeem code redemption state is inconsistent"));
        }
        let key = (
            batch_label,
            amount_micro,
            created_by,
            created_at,
            expires_at,
            note,
        );
        let entry = groups.entry(key).or_default();
        entry.0.push(code.clone());
        if !redeemed_by.is_empty() {
            entry.1.push(json!({
                "code": code,
                "redeemed_by": redeemed_by,
                "redeemed_at": redeemed_at,
            }));
        }
    }
    let mut batches: Vec<(String, Value)> = Vec::with_capacity(groups.len());
    for (
        (batch_label, amount_micro, created_by, created_at, expires_at, note),
        (codes, redeemed),
    ) in groups
    {
        if codes.is_empty() || codes.len() > 10_000 {
            return Err(imp_err(
                "redeem batch exceeds the ten-thousand-code contract",
            ));
        }
        let first_code = codes[0].clone();
        batches.push((
            first_code,
            json!({
                "codes": codes,
                "amount_micro": amount_micro,
                "batch": batch_label,
                "created_by": created_by,
                "created_at": created_at,
                "expires_at": expires_at,
                "note": note,
                "redeemed": redeemed,
            }),
        ));
    }
    batches.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Value::Array(batches.into_iter().map(|(_, v)| v).collect()))
}

// ── Catalog & batch verification validators ──────────────────────────────────

fn op_validate_sync_event_page(payload: &Value) -> RpcResult<Value> {
    let page = payload.get("page").unwrap_or(&Value::Null);
    let tenant_id = payload
        .get("tenant_id")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let owner_id = payload
        .get("owner_id")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let max_page_rows = opt_usize(payload, "max_page_rows", 128);
    let mut previous: Option<Vec<u8>> = payload
        .get("previous_hex")
        .and_then(Value::as_str)
        .and_then(|h| hex::decode(h).ok());

    let Some(rows) = page.get("rows").and_then(Value::as_array) else {
        return Err(imp_err("invalid conversation_sync_events catalog identity"));
    };
    for identity in rows {
        let Some(obj) = identity.as_object() else {
            return Err(imp_err("invalid conversation_sync_events catalog identity"));
        };
        let valid_keys = obj.len() == 4
            && obj.contains_key("tenant_id")
            && obj.contains_key("owner_user_id")
            && obj.contains_key("conversation_id")
            && obj.contains_key("sync_sequence");
        if !valid_keys
            || obj["tenant_id"].as_i64() != Some(tenant_id)
            || obj["owner_user_id"].as_i64() != Some(owner_id)
        {
            return Err(imp_err("invalid conversation_sync_events catalog identity"));
        }
        let Some(conv_id) = obj["conversation_id"].as_str() else {
            return Err(imp_err("invalid conversation_sync_events catalog identity"));
        };
        let Some(seq) = obj["sync_sequence"].as_u64() else {
            return Err(imp_err("invalid conversation_sync_events catalog identity"));
        };
        if conv_id.is_empty() || seq == 0 || conv_id.len() > 65535 {
            return Err(imp_err("invalid conversation_sync_events catalog identity"));
        }
        let mut key = Vec::with_capacity(2 + conv_id.len() + 8);
        key.extend_from_slice(&(conv_id.len() as u16).to_be_bytes());
        key.extend_from_slice(conv_id.as_bytes());
        key.extend_from_slice(&seq.to_be_bytes());
        if let Some(ref prev) = previous {
            if key <= *prev {
                return Err(imp_err(
                    "conversation_sync_events catalog is not strictly ordered",
                ));
            }
        }
        previous = Some(key);
    }
    let cursor = page.get("cursor");
    if rows.len() == max_page_rows {
        let expected = format!(
            "sync-events:{}",
            previous.as_deref().map(hex::encode).unwrap_or_default()
        );
        if cursor.and_then(Value::as_str) != Some(expected.as_str()) {
            return Err(imp_err("conversation_sync_events catalog cursor differs"));
        }
    } else if !cursor.is_none_or(Value::is_null) {
        return Err(imp_err("conversation_sync_events catalog cursor differs"));
    }
    Ok(json!({
        "previous_hex": previous.as_deref().map(hex::encode),
    }))
}

fn op_validate_verify_batch(payload: &Value) -> RpcResult<Value> {
    let result = payload.get("result").unwrap_or(&Value::Null);
    let expected = payload
        .get("expected")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let int_fields: Vec<&str> = payload
        .get("int_fields")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let err_msg = payload
        .get("error_message")
        .and_then(Value::as_str)
        .unwrap_or("batch verification differs");

    let Some(res_obj) = result.as_object() else {
        return Err(imp_err(err_msg));
    };
    if res_obj.len() != 1 || !res_obj.contains_key("rows") {
        return Err(imp_err(err_msg));
    }
    let Some(rows) = res_obj["rows"].as_array() else {
        return Err(imp_err(err_msg));
    };
    if rows.len() != expected.len() {
        return Err(imp_err(err_msg));
    }
    for (row, wanted) in rows.iter().zip(expected.iter()) {
        let Some(obj) = row.as_object() else {
            return Err(imp_err(err_msg));
        };
        if row != wanted || obj.get("matches").and_then(Value::as_bool) != Some(true) {
            return Err(imp_err(err_msg));
        }
        for &f in &int_fields {
            if obj.get(f).and_then(Value::as_i64).is_none() {
                return Err(imp_err(err_msg));
            }
        }
    }
    Ok(json!({"ok": true}))
}

// ── Dispatch ─────────────────────────────────────────────────────────────────

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "migration.import.canonical" => {
            let v = payload.get("value").unwrap_or(&Value::Null);
            let s = canonical_json_ascii(v)
                .map_err(|_| imp_err("migration document is not canonical JSON"))?;
            Ok(Value::String(s))
        }
        "migration.import.digest_pairs" => op_digest_pairs(payload),
        "migration.import.row_digest" => op_row_digest(payload),
        "migration.import.record_chain" => op_record_chain(payload),
        "migration.import.doc.tenant_user" => doc_tenant_user(row_obj(payload)?),
        "migration.import.doc.conversation" => doc_conversation(row_obj(payload)?),
        "migration.import.doc.conversation_from_target" => {
            doc_conversation_from_target(payload.get("row").unwrap_or(&Value::Null))
        }
        "migration.import.doc.turn" => doc_turn(
            row_obj(payload)?,
            opt_usize(payload, "max_presentation_id_chars", 256),
        ),
        "migration.import.doc.credential" => doc_credential(row_obj(payload)?),
        "migration.import.doc.credential_from_target" => {
            doc_credential_from_target(row_obj(payload)?)
        }
        "migration.import.doc.provider" => doc_provider(row_obj(payload)?),
        "migration.import.doc.record" => doc_record(
            row_obj(payload)?,
            opt_usize(payload, "max_entity_key_bytes", 1024),
        ),
        "migration.import.doc.wallet" => doc_wallet(row_obj(payload)?),
        "migration.import.doc.ledger" => doc_ledger(row_obj(payload)?),
        "migration.import.doc.task_result" => doc_task_result(
            row_obj(payload)?,
            payload.get("default_owner").and_then(Value::as_i64),
            opt_usize(payload, "max_entity_key_bytes", 1024),
            opt_usize(payload, "max_doc_bytes", 64 * 1024 * 1024),
        ),
        "migration.import.doc.task_result_canonical" => {
            let doc = payload
                .get("document")
                .and_then(Value::as_object)
                .ok_or_else(|| imp_err("document is required"))?;
            doc_task_result_canonical(doc)
        }
        "migration.import.doc.continuation_restore_payload" => {
            let doc = payload
                .get("document")
                .and_then(Value::as_object)
                .ok_or_else(|| imp_err("document is required"))?;
            doc_continuation_restore_payload(doc)
        }
        "migration.import.doc.desktop_egress" => doc_desktop_egress(row_obj(payload)?),
        "migration.import.doc.daily_cost" => doc_daily_cost(row_obj(payload)?),
        "migration.import.doc.rate_limit" => doc_rate_limit(row_obj(payload)?),
        "migration.import.doc.queue_item" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            doc_queue_item(row_obj(payload)?, owner)
        }
        "migration.import.doc.autopilot_marker" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            doc_autopilot_marker(row_obj(payload)?, owner)
        }
        "migration.import.doc.timer" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            doc_timer(row_obj(payload)?, owner)
        }
        "migration.import.doc.timer_poll" => doc_timer_poll(row_obj(payload)?),
        "migration.import.doc.scheduler_task" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            doc_scheduler_task(row_obj(payload)?, owner)
        }
        "migration.import.doc.scheduler_poll" => doc_scheduler_poll(row_obj(payload)?),
        "migration.import.doc.worker_job" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            let statuses: HashSet<String> = payload
                .get("valid_statuses")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            doc_worker_job(row_obj(payload)?, owner, &statuses)
        }
        "migration.import.doc.orchestration_definition" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            doc_orchestration_definition(row_obj(payload)?, owner)
        }
        "migration.import.doc.orchestration_run" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            doc_orchestration_run(row_obj(payload)?, owner, events)
        }
        "migration.import.doc.orchestration_event" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            doc_orchestration_event(row_obj(payload)?, owner)
        }
        "migration.import.doc.swarm_session" => doc_swarm_session(row_obj(payload)?),
        "migration.import.doc.swarm_agent" => {
            let marker = payload.get("marker").and_then(Value::as_object);
            doc_swarm_agent(row_obj(payload)?, marker)
        }
        "migration.import.doc.integration_workspace" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            let meta = payload.get("meta").and_then(Value::as_object);
            doc_integration_workspace(row_obj(payload)?, meta, owner)
        }
        "migration.import.doc.integration_event" => {
            let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
            doc_integration_event(row_obj(payload)?, owner)
        }
        "migration.import.doc.paper" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            doc_paper(name, row_obj(payload)?)
        }
        "migration.import.doc.knowledge_settings" => doc_knowledge_settings(row_obj(payload)?),
        "migration.import.doc.knowledge_snapshot" => doc_knowledge_snapshot(payload),
        "migration.import.doc.attempt_event" => doc_attempt_event(
            row_obj(payload)?,
            opt_usize(payload, "max_row_bytes", 16 * 1024 * 1024),
        ),
        "migration.import.doc.command_receipt_v2" => doc_command_receipt_v2(
            row_obj(payload)?,
            payload
                .get("tenant_id")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            payload.get("owner_id").and_then(Value::as_i64).unwrap_or(0),
            opt_usize(payload, "max_row_bytes", 16 * 1024 * 1024),
        ),
        "migration.import.doc.legacy_command_receipt" => doc_legacy_command_receipt(
            row_obj(payload)?,
            payload
                .get("tenant_id")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            payload
                .get("source_uuid")
                .and_then(Value::as_str)
                .unwrap_or(""),
            opt_usize(payload, "max_row_bytes", 16 * 1024 * 1024),
        ),
        "migration.import.doc.storage_event" => doc_storage_event(
            row_obj(payload)?,
            payload
                .get("tenant_id")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            payload.get("owner_id").and_then(Value::as_i64).unwrap_or(0),
            opt_usize(payload, "max_row_bytes", 16 * 1024 * 1024),
        ),
        "migration.import.doc.conversation_sync_event" => doc_conversation_sync_event(
            row_obj(payload)?,
            payload
                .get("tenant_id")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            payload.get("owner_id").and_then(Value::as_i64).unwrap_or(0),
            payload.get("attempt_event_payload_json"),
        ),
        "migration.import.doc.attempt" => doc_attempt(row_obj(payload)?),
        "migration.import.doc.compaction_archive" => doc_compaction_archive(
            row_obj(payload)?,
            opt_usize(payload, "max_decoded_bytes", 64 * 1024 * 1024),
        ),
        "migration.import.doc.raw_archive" => doc_raw_archive(row_obj(payload)?),
        "migration.import.doc.chat_artifact" => doc_chat_artifact(row_obj(payload)?),
        "migration.import.doc.tool_result" => doc_tool_result(
            row_obj(payload)?,
            payload
                .get("query_media_type")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        "migration.import.doc.browser_observation" => doc_browser_observation(row_obj(payload)?),
        "migration.import.doc.model_routing_authority" => {
            doc_model_routing_authority(row_obj(payload)?)
        }
        "migration.import.doc.model_routing_secret" => doc_model_routing_secret(row_obj(payload)?),
        "migration.import.doc.plugin_manifest" => doc_plugin_manifest(row_obj(payload)?),
        "migration.import.doc.plugin_row" => doc_plugin_row(row_obj(payload)?),
        "migration.import.doc.plugin_unique" => doc_plugin_unique(row_obj(payload)?),
        "migration.import.doc.project_brain" => doc_project_brain(row_obj(payload)?),
        "migration.import.doc.optimizer_proposal" => doc_optimizer_proposal(row_obj(payload)?),
        "migration.import.doc.optimizer_action" => doc_optimizer_action(row_obj(payload)?),
        "migration.import.doc.log_aggregate" => doc_log_aggregate(row_obj(payload)?),
        "migration.import.doc.billing_payment" => doc_billing_payment(row_obj(payload)?),
        "migration.import.redeem_batches" => op_redeem_batches(payload),
        "migration.import.validate_sync_event_page" => op_validate_sync_event_page(payload),
        "migration.import.validate_verify_batch" => op_validate_verify_batch(payload),
        _ => Err(RpcError::value(format!(
            "unknown migration import op: {op}"
        ))),
    }
}
