use serde_json::{json, Map, Value};

use crate::channels::codec::DEFINITE_SEND_FAILURES;
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str_or_empty};

use super::parts_and_chunks::*;

/// Strongly-typed outbox transition: `draft` -> `queued` (idempotent no-op if already queued/sending/unknown/sent).
pub fn transition_approve(
    record: &Value,
    now_ms: i64,
    queue_seq: i64,
    by: &str,
    turn_id: &str,
) -> Result<Option<Map<String, Value>>, RpcError> {
    let mut rec = record
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if state != "draft" {
        if matches!(state, "queued" | "sending" | "unknown" | "sent") {
            return Ok(None);
        }
        return Err(RpcError::channel(
            "invalid_state",
            format!("Only drafts can be approved (state {state})"),
        ));
    }
    rec.insert("state".into(), json!("queued"));
    rec.insert("queuedAtMs".into(), json!(now_ms));
    rec.insert("error".into(), Value::Null);
    rec.insert("queueSeq".into(), json!(queue_seq));
    rec.insert(
        "decision".into(),
        json!({
            "kind": "approved",
            "by": by,
            "atMs": now_ms,
            "turnId": turn_id,
        }),
    );
    Ok(Some(rec))
}

/// Strongly-typed outbox transition: `draft | queued | failed` -> `discarded`.
pub fn transition_discard(
    record: &Value,
    now_ms: i64,
    by: &str,
    turn_id: &str,
) -> Result<Option<Map<String, Value>>, RpcError> {
    let mut rec = record
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "discarded" {
        return Ok(None);
    }
    if !matches!(state, "draft" | "queued" | "failed") {
        return Err(RpcError::channel(
            "invalid_state",
            format!("Item in state {state} may already be sent; it cannot be discarded"),
        ));
    }
    rec.insert("state".into(), json!("discarded"));
    rec.insert(
        "decision".into(),
        json!({
            "kind": "discarded",
            "by": by,
            "atMs": now_ms,
            "turnId": turn_id,
        }),
    );
    Ok(Some(rec))
}

/// Strongly-typed outbox transition (P4): explicit owner-confirmed retry of an
/// `unknown` or `failed` item (`unknown | failed` -> `queued`). Never called
/// automatically by background loops; requires explicit owner action.
pub fn transition_retry_unknown(
    record: &Value,
    now_ms: i64,
    by: &str,
) -> Result<Option<Map<String, Value>>, RpcError> {
    let mut rec = record
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "queued" {
        return Ok(None);
    }
    if !matches!(state, "unknown" | "failed") {
        return Err(RpcError::channel(
            "invalid_state",
            format!("Only unknown or failed items can be retried (state {state})"),
        ));
    }
    rec.insert("state".into(), json!("queued"));
    rec.insert("queuedAtMs".into(), json!(now_ms));
    rec.insert("updatedAtMs".into(), json!(now_ms));
    rec.insert("error".into(), Value::Null);
    rec.remove("errorDetail");
    rec.remove("notBeforeMs");
    rec.insert(
        "decision".into(),
        json!({
            "kind": "retried",
            "by": by,
            "atMs": now_ms,
            "turnId": "",
        }),
    );
    Ok(Some(rec))
}

/// Strongly-typed outbox transition: `queued` -> `sending`.
pub fn transition_claim(
    record: &Value,
    now_ms: i64,
    claim: Option<&str>,
) -> Result<Option<Map<String, Value>>, RpcError> {
    let mut rec = record
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("queued") {
        return Ok(None);
    }
    rec.insert("state".into(), json!("sending"));
    rec.insert("attemptAtMs".into(), json!(now_ms));
    rec.remove("notBeforeMs");
    rec.remove("errorDetail");
    if let Some(c) = claim.filter(|s| !s.is_empty()) {
        rec.insert("partClaim".into(), json!(c));
    }
    Ok(Some(rec))
}

/// Strongly-typed outbox transition: `sending` -> `queued` (deferred with optional `notBeforeMs`).
pub fn transition_defer(
    record: &Value,
    code: &str,
    now_ms: i64,
    retry_after_ms: Option<i64>,
) -> Result<Option<Map<String, Value>>, RpcError> {
    let mut rec = record
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(None);
    }
    rec.insert("state".into(), json!("queued"));
    rec.insert("error".into(), json!(code));
    rec.remove("errorDetail");
    if let Some(retry) = retry_after_ms.filter(|&r| r > 0) {
        rec.insert("notBeforeMs".into(), json!(now_ms + retry));
    }
    Ok(Some(rec))
}

/// Strongly-typed outbox transition: `sending` -> `sent | failed | unknown`.
pub fn transition_settle_send(
    record: &Value,
    result: &Value,
) -> Result<Option<Map<String, Value>>, RpcError> {
    let mut rec = record
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(None);
    }
    let res_cid = py_str_or_empty(result.get("clientId"));
    if !res_cid.is_empty() {
        rec.insert("clientId".into(), json!(res_cid));
    }
    if result.get("ok").map(is_py_truthy).unwrap_or(false) {
        rec.insert("state".into(), json!("sent"));
        rec.insert("error".into(), Value::Null);
        let ext = py_str_or_empty(result.get("externalId"));
        rec.insert(
            "externalId".into(),
            if ext.is_empty() {
                Value::Null
            } else {
                json!(ext)
            },
        );
        rec.remove("errorDetail");
    } else {
        let code = py_str_or_empty(result.get("error").and_then(|e| e.get("code")));
        if DEFINITE_SEND_FAILURES.contains(&code.as_str()) {
            rec.insert("state".into(), json!("failed"));
            rec.insert("error".into(), json!(code));
        } else {
            rec.insert("state".into(), json!("unknown"));
            rec.insert(
                "error".into(),
                json!(if code.is_empty() { "unknown" } else { &code }),
            );
        }
        rec.remove("errorDetail");
        if let Some(detail) = error_detail_str(result) {
            rec.insert("errorDetail".into(), json!(detail));
        }
    }
    Ok(Some(rec))
}

pub(super) fn op_transition_approve(payload: &Value) -> Result<Value, RpcError> {
    let record = payload
        .get("record")
        .ok_or_else(|| RpcError::value("record required"))?;
    let now = py_int_or_zero(payload.get("now_ms"));
    let queue_seq = py_int_or_zero(payload.get("queue_seq"));
    let by = payload
        .get("by")
        .and_then(Value::as_str)
        .unwrap_or("owner_settings");
    let turn_id = py_str_or_empty(payload.get("turn_id"));
    match transition_approve(record, now, queue_seq, by, &turn_id)? {
        Some(rec) => Ok(json!({ "changed": true, "record": Value::Object(rec) })),
        None => Ok(json!({ "changed": false })),
    }
}

pub(super) fn op_transition_discard(payload: &Value) -> Result<Value, RpcError> {
    let record = payload
        .get("record")
        .ok_or_else(|| RpcError::value("record required"))?;
    let now = py_int_or_zero(payload.get("now_ms"));
    let by = payload
        .get("by")
        .and_then(Value::as_str)
        .unwrap_or("owner_settings");
    let turn_id = py_str_or_empty(payload.get("turn_id"));
    match transition_discard(record, now, by, &turn_id)? {
        Some(rec) => Ok(json!({ "changed": true, "record": Value::Object(rec) })),
        None => Ok(json!({ "changed": false })),
    }
}

pub(super) fn op_transition_confirm_echo(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false }));
    }
    let ext = payload
        .get("external_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cid = payload
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    rec.insert("state".into(), json!("sent"));
    rec.insert("externalId".into(), json!(ext));
    rec.insert("error".into(), Value::Null);
    let existing_cid = py_str_or_empty(rec.get("clientId"));
    if existing_cid.is_empty() {
        rec.insert(
            "clientId".into(),
            if cid.is_empty() {
                Value::Null
            } else {
                json!(cid)
            },
        );
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_confirm_part(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false }));
    }
    let index = payload.get("index").and_then(Value::as_u64);
    let ext = payload
        .get("external_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cid = payload
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut part = match index {
        None => rec
            .get("textPart")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("state".into(), json!("pending"));
                m
            }),
        Some(idx) => {
            let Some(atts) = rec.get("attachments").and_then(Value::as_array) else {
                return Ok(json!({ "changed": false }));
            };
            let Some(p) = atts.get(idx as usize).and_then(Value::as_object) else {
                return Ok(json!({ "changed": false }));
            };
            p.clone()
        }
    };
    if part.get("state").and_then(Value::as_str) != Some("pending") {
        return Ok(json!({ "changed": false }));
    }
    part.insert("state".into(), json!("sent"));
    if !ext.is_empty() {
        part.insert("externalId".into(), json!(ext));
    } else if !part.contains_key("externalId") {
        part.insert("externalId".into(), Value::Null);
    }
    let existing_part_cid = py_str_or_empty(part.get("clientId"));
    if existing_part_cid.is_empty() {
        part.insert(
            "clientId".into(),
            if cid.is_empty() {
                Value::Null
            } else {
                json!(cid)
            },
        );
    }
    part.insert("error".into(), Value::Null);

    match index {
        None => {
            rec.insert("textPart".into(), Value::Object(part));
            let existing_ext = py_str_or_empty(rec.get("externalId"));
            if existing_ext.is_empty() {
                rec.insert(
                    "externalId".into(),
                    if ext.is_empty() {
                        Value::Null
                    } else {
                        json!(ext)
                    },
                );
            }
        }
        Some(idx) => {
            if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
                atts[idx as usize] = Value::Object(part);
            }
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_claim(payload: &Value) -> Result<Value, RpcError> {
    let record = payload
        .get("record")
        .ok_or_else(|| RpcError::value("record required"))?;
    let now = py_int_or_zero(payload.get("now_ms"));
    let claim = payload.get("claim").and_then(Value::as_str);
    match transition_claim(record, now, claim)? {
        Some(rec) => Ok(json!({ "changed": true, "record": Value::Object(rec) })),
        None => Ok(json!({ "changed": false })),
    }
}

pub(super) fn op_transition_defer(payload: &Value) -> Result<Value, RpcError> {
    let record = payload
        .get("record")
        .ok_or_else(|| RpcError::value("record required"))?;
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    let now = py_int_or_zero(payload.get("now_ms"));
    let retry = payload.get("retry_after_ms").and_then(Value::as_i64);
    match transition_defer(record, code, now, retry)? {
        Some(rec) => Ok(json!({ "changed": true, "record": Value::Object(rec) })),
        None => Ok(json!({ "changed": false })),
    }
}

pub(super) fn op_transition_settle_send(payload: &Value) -> Result<Value, RpcError> {
    let record = payload
        .get("record")
        .ok_or_else(|| RpcError::value("record required"))?;
    let result = payload
        .get("result")
        .ok_or_else(|| RpcError::value("result required"))?;
    match transition_settle_send(record, result)? {
        Some(rec) => Ok(json!({ "changed": true, "record": Value::Object(rec) })),
        None => Ok(json!({ "changed": false })),
    }
}

pub(super) fn op_transition_plan_chunks(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") || rec.contains_key("textChunks")
    {
        return Ok(json!({ "changed": false }));
    }
    let text = rec.get("text").and_then(Value::as_str).unwrap_or("");
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value("limit required"))? as usize;
    let ends = chunk_ends(text, limit)?;
    let chunks: Vec<Value> = ends
        .into_iter()
        .map(|end| json!({ "end": end, "state": "pending" }))
        .collect();
    rec.insert("textChunks".into(), Value::Array(chunks));
    rec.insert("deliveryTextReady".into(), json!(true));
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_record_chunk(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let result = payload
        .get("result")
        .ok_or_else(|| RpcError::value("result required"))?;
    let code = py_str_or_empty(result.get("error").and_then(|e| e.get("code")));
    let ext = py_str_or_empty(result.get("externalId"));
    let cid = py_str_or_empty(result.get("clientId"));

    let Some(chunks) = rec.get_mut("textChunks").and_then(Value::as_array_mut) else {
        return Ok(json!({ "changed": false }));
    };
    let Some(chunk) = chunks.get_mut(index).and_then(Value::as_object_mut) else {
        return Ok(json!({ "changed": false }));
    };
    if chunk.get("state").and_then(Value::as_str) != Some("pending") {
        return Ok(json!({ "changed": false }));
    }

    if result.get("ok").map(is_py_truthy).unwrap_or(false) {
        chunk.insert("state".into(), json!("sent"));
        chunk.insert(
            "externalId".into(),
            if ext.is_empty() {
                Value::Null
            } else {
                json!(ext)
            },
        );
        chunk.insert(
            "clientId".into(),
            if cid.is_empty() {
                Value::Null
            } else {
                json!(cid)
            },
        );
        chunk.insert("error".into(), Value::Null);
        chunk.remove("errorDetail");
    } else if DEFINITE_SEND_FAILURES.contains(&code.as_str()) {
        chunk.insert("state".into(), json!("failed"));
        chunk.insert("error".into(), json!(code));
        if let Some(detail) = error_detail_str(result) {
            chunk.insert("errorDetail".into(), json!(detail));
        }
    } else if DEFERRED_SEND_CODES.contains(&code.as_str()) {
        chunk.insert("error".into(), json!(code));
    } else {
        if !cid.is_empty() {
            chunk.insert("clientId".into(), json!(cid));
        } else if !chunk.contains_key("clientId") {
            chunk.insert("clientId".into(), Value::Null);
        }
        chunk.insert(
            "error".into(),
            json!(if code.is_empty() { "unknown" } else { &code }),
        );
        if let Some(detail) = error_detail_str(result) {
            chunk.insert("errorDetail".into(), json!(detail));
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn mark_chunks_sent(rec: &mut Map<String, Value>) {
    let (first_ext, first_cid) = rec
        .get("textChunks")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .map(|f| {
            (
                py_str_or_empty(f.get("externalId")),
                py_str_or_empty(f.get("clientId")),
            )
        })
        .unwrap_or_default();
    rec.insert("state".into(), json!("sent"));
    rec.insert("error".into(), Value::Null);
    rec.insert(
        "externalId".into(),
        if first_ext.is_empty() {
            Value::Null
        } else {
            json!(first_ext)
        },
    );
    if !first_cid.is_empty() {
        rec.insert("clientId".into(), json!(first_cid));
    }
}

pub(super) fn op_transition_settle_chunks(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let chunks = rec
        .get("textChunks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let refused = chunks
        .iter()
        .find(|c| c.get("state").and_then(Value::as_str) == Some("failed"));
    let pending = chunks
        .iter()
        .find(|c| c.get("state").and_then(Value::as_str) == Some("pending"));
    if let Some(r) = refused {
        rec.insert("state".into(), json!("failed"));
        rec.insert(
            "error".into(),
            r.get("error").cloned().unwrap_or(Value::Null),
        );
        copy_error_detail(&mut rec, Some(r));
    } else if let Some(p) = pending {
        let err = py_str_or_empty(p.get("error"));
        rec.insert("state".into(), json!("unknown"));
        rec.insert(
            "error".into(),
            json!(if err.is_empty() { "unknown" } else { &err }),
        );
        copy_error_detail(&mut rec, Some(p));
    } else {
        mark_chunks_sent(&mut rec);
        rec.remove("errorDetail");
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}
