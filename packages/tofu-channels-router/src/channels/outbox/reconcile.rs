use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::channels::codec::DEFINITE_SEND_FAILURES;
use crate::channels::contracts::adapter_attachment_ack;
use crate::channels::model::ThreadKey;
use crate::channels::policy::owner_uid;
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str, py_str_or_empty};

use super::lifecycle::*;
use super::parts_and_chunks::*;

/// Strongly-typed outbox reconciliation against provider history.
pub fn reconcile_text(
    record: &Value,
    owner_uid: &str,
    now_ms: i64,
    history: &[Value],
) -> Result<(bool, Option<Map<String, Value>>, Vec<String>), RpcError> {
    let mut rec = record
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok((false, None, Vec::new()));
    }
    let item_id = rec
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let item_cid = py_str_or_empty(rec.get("clientId"));

    let mut found: Option<&Value> = None;
    for ev in history {
        let ev_marker = py_str_or_empty(ev.get("outbox_marker"));
        let ev_cid = py_str_or_empty(ev.get("client_id"));
        if (!item_id.is_empty() && ev_marker == item_id)
            || (!item_cid.is_empty() && ev_cid == item_cid)
        {
            found = Some(ev);
            break;
        }
    }

    let robot_texts: Vec<String> = rec
        .get("robotTexts")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    let mut shown: Vec<String> = Vec::new();
    let mut robot_echoes: Vec<String> = Vec::new();
    if found.is_none() && !robot_texts.is_empty() {
        let mut posted: HashMap<String, &Value> = HashMap::new();
        for ev in history {
            let sender = py_str_or_empty(ev.get("sender_id"));
            if sender != owner_uid {
                let txt = py_str_or_empty(ev.get("text"));
                posted.insert(txt, ev);
            }
        }
        if robot_texts.iter().all(|t| posted.contains_key(t)) {
            if let Some(last) = robot_texts.last().and_then(|t| posted.get(t)) {
                found = Some(*last);
            }
            for t in &robot_texts {
                if let Some(ev) = posted.get(t) {
                    robot_echoes.push(py_str_or_empty(ev.get("external_id")));
                }
            }
        } else {
            for t in &robot_texts {
                match posted.get(t) {
                    Some(ev) => shown.push(py_str_or_empty(ev.get("external_id"))),
                    None => break,
                }
            }
        }
    }

    if let Some(ev) = found {
        rec.insert("state".into(), json!("sent"));
        rec.insert(
            "externalId".into(),
            json!(py_str_or_empty(ev.get("external_id"))),
        );
        rec.insert("error".into(), Value::Null);
        let ev_cid = py_str_or_empty(ev.get("client_id"));
        if item_cid.is_empty() {
            rec.insert(
                "clientId".into(),
                if ev_cid.is_empty() {
                    Value::Null
                } else {
                    json!(ev_cid)
                },
            );
        }
    } else {
        rec.insert("state".into(), json!("queued"));
        if py_int_or_zero(rec.get("queuedAtMs")) == 0 {
            rec.insert("queuedAtMs".into(), json!(now_ms));
        }
        let prev_len = rec
            .get("robotPosted")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if shown.len() > prev_len {
            rec.insert("robotPosted".into(), json!(shown));
        }
    }
    Ok((true, Some(rec), robot_echoes))
}

pub(super) fn op_reconcile_text(payload: &Value) -> Result<Value, RpcError> {
    let record = payload
        .get("record")
        .ok_or_else(|| RpcError::value("record required"))?;
    let owner = payload
        .get("owner_uid")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = py_int_or_zero(payload.get("now_ms"));
    let history = payload
        .get("history")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (changed, rec, robot_echoes) = reconcile_text(record, owner, now, history)?;
    if let Some(rec) = rec {
        Ok(json!({
            "changed": changed,
            "record": Value::Object(rec),
            "robot_echoes": robot_echoes,
        }))
    } else {
        Ok(json!({ "changed": false, "robot_echoes": robot_echoes }))
    }
}

pub(super) fn op_reconcile_chunks(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false, "found_echoes": [] }));
    }
    let item_id = rec
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let now = py_int_or_zero(payload.get("now_ms"));
    let history = payload
        .get("history")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut found_echoes: Vec<Value> = Vec::new();
    let mut all_sent = true;
    if let Some(chunks) = rec.get_mut("textChunks").and_then(Value::as_array_mut) {
        for (index, chunk) in chunks.iter_mut().enumerate() {
            if let Some(cobj) = chunk.as_object_mut() {
                if cobj.get("state").and_then(Value::as_str) == Some("pending") {
                    let marker = chunk_marker(&item_id, index);
                    let chunk_cid = py_str_or_empty(cobj.get("clientId"));
                    if let Some(ev) = history.iter().find(|e| {
                        py_str_or_empty(e.get("outbox_marker")) == marker
                            || (!chunk_cid.is_empty()
                                && py_str_or_empty(e.get("client_id")) == chunk_cid)
                    }) {
                        let ev_ext = py_str_or_empty(ev.get("external_id"));
                        let ev_cid = py_str_or_empty(ev.get("client_id"));
                        cobj.insert("state".into(), json!("sent"));
                        cobj.insert("externalId".into(), json!(ev_ext));
                        cobj.insert("error".into(), Value::Null);
                        if chunk_cid.is_empty() {
                            cobj.insert(
                                "clientId".into(),
                                if ev_cid.is_empty() {
                                    Value::Null
                                } else {
                                    json!(ev_cid)
                                },
                            );
                        }
                        found_echoes.push(json!({
                            "marker": marker,
                            "external_id": ev_ext,
                            "client_id": if ev_cid.is_empty() { Value::Null } else { json!(ev_cid) },
                        }));
                    }
                }
                if cobj.get("state").and_then(Value::as_str) != Some("sent") {
                    all_sent = false;
                }
            }
        }
    }
    if all_sent {
        mark_chunks_sent(&mut rec);
    } else {
        rec.insert("state".into(), json!("queued"));
        if py_int_or_zero(rec.get("queuedAtMs")) == 0 {
            rec.insert("queuedAtMs".into(), json!(now));
        }
    }
    Ok(json!({
        "changed": true,
        "record": Value::Object(rec),
        "found_echoes": found_echoes,
    }))
}

pub(super) fn op_transition_settle_parts(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let cur_state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let claim = payload.get("claim").and_then(Value::as_str);
    if !matches!(cur_state, "sending" | "unknown") {
        return Ok(json!({ "changed": false }));
    }
    if let Some(c) = claim {
        if rec.get("partClaim").and_then(Value::as_str) != Some(c) {
            return Ok(json!({ "changed": false }));
        }
    }
    let (state, error, part) = item_outcome(&rec)?;
    let cur_error = rec
        .get("error")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    if state == cur_state && error == cur_error {
        return Ok(json!({ "changed": false }));
    }
    rec.insert("state".into(), json!(state));
    rec.insert(
        "error".into(),
        error.map(|e| json!(e)).unwrap_or(Value::Null),
    );
    copy_error_detail(&mut rec, part.as_ref());
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_record_part(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let claim = payload.get("claim").and_then(Value::as_str);
    let rec_claim = rec.get("partClaim").and_then(Value::as_str);
    if rec.get("state").and_then(Value::as_str) != Some("sending") || rec_claim != claim {
        return Ok(json!({ "changed": false }));
    }
    let index = py_int_or_zero(payload.get("index"));
    let result = payload
        .get("result")
        .ok_or_else(|| RpcError::value("result required"))?;
    let now = py_int_or_zero(payload.get("now_ms"));
    let code = py_str_or_empty(result.get("error").and_then(|e| e.get("code")));
    let ext = py_str_or_empty(result.get("externalId"));
    let cid = py_str_or_empty(result.get("clientId"));

    let mut part = if index == TEXT_INDEX {
        rec.get("textPart")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("state".into(), json!("pending"));
                m
            })
    } else {
        let Some(atts) = rec.get("attachments").and_then(Value::as_array) else {
            return Ok(json!({ "changed": false }));
        };
        let Some(p) = atts.get(index as usize).and_then(Value::as_object) else {
            return Ok(json!({ "changed": false }));
        };
        p.clone()
    };

    if part.get("state").and_then(Value::as_str) != Some("pending")
        || part.get("acked").map(is_py_truthy).unwrap_or(false)
    {
        return Ok(json!({ "changed": false }));
    }

    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    let tk = ThreadKey::parse(thread)?;

    if result.get("ok").map(is_py_truthy).unwrap_or(false) {
        let part_kind = part.get("kind").and_then(Value::as_str).unwrap_or("");
        let ack = adapter_attachment_ack(&tk.channel, part_kind);
        part.insert(
            "externalId".into(),
            if ext.is_empty() {
                Value::Null
            } else {
                json!(ext)
            },
        );
        part.insert(
            "clientId".into(),
            if cid.is_empty() {
                Value::Null
            } else {
                json!(cid)
            },
        );
        part.insert("error".into(), Value::Null);
        if index == TEXT_INDEX || ack {
            part.insert("state".into(), json!("sent"));
        } else {
            part.insert("acked".into(), json!(true));
        }
        part.remove("errorDetail");
        if ack && index != TEXT_INDEX {
            part.insert("confirmation".into(), json!("provider_ack"));
        }
    } else if DEFINITE_SEND_FAILURES.contains(&code.as_str()) {
        part.insert("state".into(), json!("failed"));
        part.insert("error".into(), json!(code));
        if let Some(detail) = error_detail_str(result) {
            part.insert("errorDetail".into(), json!(detail));
        }
    } else if DEFERRED_SEND_CODES.contains(&code.as_str()) {
        part.remove("submission");
        part.insert("error".into(), json!(code));
        part.remove("errorDetail");
        if claim.is_some() {
            rec.insert("state".into(), json!("queued"));
            rec.insert("error".into(), json!(code));
            rec.remove("partClaim");
            if let Some((_, Some(retry))) = deferral_of(result) {
                rec.insert("notBeforeMs".into(), json!(now + retry));
            }
        }
    } else {
        part.insert("attempted".into(), json!(true));
        if !cid.is_empty() {
            part.insert("clientId".into(), json!(cid));
        } else if !part.contains_key("clientId") {
            part.insert("clientId".into(), Value::Null);
        }
        part.insert(
            "error".into(),
            json!(if code.is_empty() { "unknown" } else { &code }),
        );
        if let Some(detail) = error_detail_str(result) {
            part.insert("errorDetail".into(), json!(detail));
        }
    }

    if index == TEXT_INDEX {
        let part_state = part
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        rec.insert("textPart".into(), Value::Object(part));
        if !cid.is_empty() {
            rec.insert("clientId".into(), json!(cid));
        }
        if part_state == "failed"
            && rec
                .get("trackPartSubmission")
                .map(is_py_truthy)
                .unwrap_or(false)
        {
            if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
                for att in atts.iter_mut() {
                    if part_unsent(att) && !att.get("submission").map(is_py_truthy).unwrap_or(false)
                    {
                        if let Some(aobj) = att.as_object_mut() {
                            aobj.insert("state".into(), json!("failed"));
                            aobj.insert("error".into(), json!(NOT_SENT));
                        }
                    }
                }
            }
        }
        if part_state == "sent" {
            rec.insert(
                "externalId".into(),
                if ext.is_empty() {
                    Value::Null
                } else {
                    json!(ext)
                },
            );
        }
    } else if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        atts[index as usize] = Value::Object(part);
    }

    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_abandon(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for att in atts.iter_mut() {
            if part_unsent(att) {
                if let Some(aobj) = att.as_object_mut() {
                    aobj.insert("state".into(), json!("failed"));
                    aobj.insert("error".into(), json!(NOT_SENT));
                }
            }
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_apply_history(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false, "found_echoes": [], "robot_echoes": [] }));
    }
    let item_id = rec
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let owner = owner_uid(payload.get("account"));
    let floor = payload.get("floor").and_then(Value::as_i64);
    let confirming = payload
        .get("confirming")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let history = payload
        .get("history")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let newest: Option<i128> = history
        .iter()
        .filter_map(|e| py_str_or_empty(e.get("external_id")).parse::<i128>().ok())
        .max();

    let match_part = |index: i64, part: &Map<String, Value>| -> Option<&Value> {
        let marker = if index == TEXT_INDEX {
            item_id.clone()
        } else {
            part_marker(&item_id, index)
        };
        let p_cid = py_str_or_empty(part.get("clientId"));
        let p_ext = py_str_or_empty(part.get("externalId"));
        history.iter().find(|ev| {
            py_str_or_empty(ev.get("outbox_marker")) == marker
                || (!p_cid.is_empty() && py_str_or_empty(ev.get("client_id")) == p_cid)
                || (!p_ext.is_empty() && py_str_or_empty(ev.get("external_id")) == p_ext)
        })
    };

    let mut changed = false;
    let mut found_echoes: Vec<Value> = Vec::new();
    let mut robot_echoes: Vec<String> = Vec::new();

    let mut text_part = rec
        .get("textPart")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("state".into(), json!("pending"));
            m
        });

    if text_part.get("state").and_then(Value::as_str) == Some("pending") {
        let mut matched = match_part(TEXT_INDEX, &text_part);
        let robot_texts: Vec<String> = rec
            .get("robotTexts")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(py_str).collect())
            .unwrap_or_default();
        if matched.is_none() && !robot_texts.is_empty() {
            let mut posted: HashMap<String, &Value> = HashMap::new();
            for ev in history {
                if py_str_or_empty(ev.get("sender_id")) != owner {
                    posted.insert(py_str_or_empty(ev.get("text")), ev);
                }
            }
            if robot_texts.iter().all(|t| posted.contains_key(t)) {
                matched = robot_texts.last().and_then(|t| posted.get(t)).copied();
                for t in &robot_texts {
                    if let Some(ev) = posted.get(t) {
                        robot_echoes.push(py_str_or_empty(ev.get("external_id")));
                    }
                }
            }
        }
        if let Some(ev) = matched {
            let ev_ext = py_str_or_empty(ev.get("external_id"));
            let ev_cid = py_str_or_empty(ev.get("client_id"));
            text_part.insert("state".into(), json!("sent"));
            text_part.insert("externalId".into(), json!(ev_ext));
            let existing_cid = py_str_or_empty(text_part.get("clientId"));
            if existing_cid.is_empty() {
                text_part.insert(
                    "clientId".into(),
                    if ev_cid.is_empty() {
                        Value::Null
                    } else {
                        json!(ev_cid)
                    },
                );
            }
            text_part.insert("error".into(), Value::Null);
            rec.insert("textPart".into(), Value::Object(text_part));
            if py_str_or_empty(rec.get("externalId")).is_empty() {
                rec.insert("externalId".into(), json!(ev_ext));
            }
            found_echoes.push(json!({
                "marker": item_id,
                "external_id": ev_ext,
                "client_id": if ev_cid.is_empty() { Value::Null } else { json!(ev_cid) },
            }));
            changed = true;
        }
    }

    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for (idx, att) in atts.iter_mut().enumerate() {
            let Some(aobj) = att.as_object_mut() else {
                continue;
            };
            if aobj.get("state").and_then(Value::as_str) != Some("pending") {
                continue;
            }
            if let Some(ev) = match_part(idx as i64, aobj) {
                let ev_ext = py_str_or_empty(ev.get("external_id"));
                let ev_cid = py_str_or_empty(ev.get("client_id"));
                aobj.insert("state".into(), json!("sent"));
                aobj.insert("externalId".into(), json!(ev_ext));
                let existing_cid = py_str_or_empty(aobj.get("clientId"));
                if existing_cid.is_empty() {
                    aobj.insert(
                        "clientId".into(),
                        if ev_cid.is_empty() {
                            Value::Null
                        } else {
                            json!(ev_cid)
                        },
                    );
                }
                aobj.insert("error".into(), Value::Null);
                found_echoes.push(json!({
                    "marker": part_marker(&item_id, idx as i64),
                    "external_id": ev_ext,
                    "client_id": if ev_cid.is_empty() { Value::Null } else { json!(ev_cid) },
                }));
                changed = true;
            } else {
                let acked = aobj.get("acked").map(is_py_truthy).unwrap_or(false);
                let ext_str = py_str_or_empty(aobj.get("externalId"));
                let ext_num = if !ext_str.is_empty() && ext_str.chars().all(|c| c.is_ascii_digit())
                {
                    ext_str.parse::<i128>().ok()
                } else {
                    None
                };
                let in_confirmed_gap = matches!(
                    (floor, newest, ext_num),
                    (Some(fl), Some(nw), Some(en)) if i128::from(fl) <= en && en < nw
                );
                if acked && in_confirmed_gap {
                    aobj.insert("state".into(), json!("failed"));
                    aobj.insert("error".into(), json!(NOT_DELIVERED));
                    changed = true;
                } else if confirming
                    && acked
                    && aobj.get("error").and_then(Value::as_str) != Some(NEEDS_OWNER)
                {
                    aobj.insert("error".into(), json!(NEEDS_OWNER));
                    changed = true;
                }
            }
        }
    }

    Ok(json!({
        "changed": changed,
        "record": Value::Object(rec),
        "found_echoes": found_echoes,
        "robot_echoes": robot_echoes,
    }))
}

pub(super) fn op_transition_confirmation_read_failed(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false }));
    }
    let mut marked = false;
    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for att in atts.iter_mut() {
            if let Some(aobj) = att.as_object_mut() {
                let err = aobj.get("error").and_then(Value::as_str).unwrap_or("");
                if aobj.get("state").and_then(Value::as_str) == Some("pending")
                    && aobj.get("acked").map(is_py_truthy).unwrap_or(false)
                    && !UNCONFIRMED.contains(&err)
                {
                    aobj.insert("error".into(), json!(HISTORY_FAILED));
                    marked = true;
                }
            }
        }
    }
    Ok(json!({ "changed": marked, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_refuse_unsubmitted(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    if !rec.contains_key("textPart") {
        rec.insert("textPart".into(), json!({ "state": "pending" }));
    }
    if let Some(tp) = rec.get_mut("textPart") {
        if part_unsent(tp) && !tp.get("submission").map(is_py_truthy).unwrap_or(false) {
            if let Some(obj) = tp.as_object_mut() {
                obj.insert("state".into(), json!("failed"));
                obj.insert("error".into(), json!("unsupported_target"));
            }
        }
    }
    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for att in atts.iter_mut() {
            if part_unsent(att) && !att.get("submission").map(is_py_truthy).unwrap_or(false) {
                if let Some(obj) = att.as_object_mut() {
                    obj.insert("state".into(), json!("failed"));
                    obj.insert("error".into(), json!("unsupported_target"));
                }
            }
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_wechat_reconcile_decision(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "action": "noop", "echoes": [] }));
    }
    if !rec
        .get("trackPartSubmission")
        .map(is_py_truthy)
        .unwrap_or(false)
    {
        return Ok(json!({
            "action": if state == "sending" { "settle" } else { "noop" },
            "echoes": [],
        }));
    }
    let item_id = rec.get("id").and_then(Value::as_str).unwrap_or("");
    let parts = item_parts(rec);
    let mut echoes: Vec<Value> = Vec::new();
    let mut pending_count = 0usize;
    let mut any_submitted_or_attempted = false;
    for (i, part) in parts.iter().enumerate() {
        let index = (i as i64) + TEXT_INDEX;
        if part.get("state").and_then(Value::as_str) == Some("sent") {
            let marker = if index == TEXT_INDEX {
                item_id.to_string()
            } else {
                part_marker(item_id, index)
            };
            echoes.push(json!({
                "marker": marker,
                "external_id": part.get("externalId").cloned().unwrap_or(Value::Null),
                "client_id": part.get("clientId").cloned().unwrap_or(Value::Null),
            }));
        }
        if part_unsent(part) {
            pending_count += 1;
            if part.get("submission").map(is_py_truthy).unwrap_or(false)
                || part.get("attempted").map(is_py_truthy).unwrap_or(false)
            {
                any_submitted_or_attempted = true;
            }
        }
    }
    if pending_count == 0 || any_submitted_or_attempted {
        return Ok(json!({
            "action": if state == "sending" { "settle" } else { "noop" },
            "echoes": echoes,
        }));
    }
    Ok(json!({ "action": "resume", "echoes": echoes }))
}
