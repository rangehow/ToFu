use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::channels::attachments::{limits_text, size_below_bytes};
use crate::channels::contracts::channels_contract;
use crate::channels::model::ThreadKey;
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str_or_empty};

use super::parts_and_chunks::*;

pub(super) fn op_prepare_first_plan(payload: &Value) -> Result<Value, RpcError> {
    let records = payload
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value("records required"))?;
    let files_map = payload
        .get("files")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let previews_map = payload
        .get("previews")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let is_robot_thread = payload
        .get("is_robot_thread")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let limit = size_below_bytes();
    let lim_txt = limits_text();
    let mut planned: Vec<Value> = Vec::new();
    let mut placed = Map::new();
    let mut notes: Vec<String> = Vec::new();

    for (index, record) in records.iter().enumerate() {
        let idx_key = index.to_string();
        let original = planned.len();
        if let Some(path) = files_map.get(&idx_key).and_then(Value::as_str) {
            if !path.is_empty() {
                placed.insert(original.to_string(), json!(path));
            }
        }
        planned.push(record.clone());
        if let Some(preview) = previews_map.get(&idx_key).and_then(Value::as_object) {
            let pfiles = preview
                .get("files")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let rec_name = record.get("name").and_then(Value::as_str).unwrap_or("");
            if pfiles.is_empty() {
                let reason = preview.get("reason").and_then(Value::as_str).unwrap_or("");
                notes.push(format!("（{rec_name} 未附预览副本：{reason}。）"));
            }
            for copy in pfiles {
                let size = py_int_or_zero(copy.get("size"));
                let cname = copy.get("name").and_then(Value::as_str).unwrap_or("");
                if size >= limit {
                    notes.push(format!("（{cname} 未发送：{lim_txt}。）"));
                    continue;
                }
                let copy_idx = planned.len();
                if let Some(cpath) = copy.get("path").and_then(Value::as_str) {
                    placed.insert(copy_idx.to_string(), json!(cpath));
                }
                planned.push(json!({
                    "name": cname,
                    "type": copy.get("type").and_then(Value::as_str).unwrap_or(""),
                    "size": size,
                    "sha256": copy.get("sha256").and_then(Value::as_str).unwrap_or(""),
                    "kind": copy.get("kind").and_then(Value::as_str).unwrap_or(""),
                    "renditionOf": original,
                    "source": { "rendition": rec_name },
                    "state": "pending",
                    "error": Value::Null,
                }));
            }
        }
    }

    let mut order: Vec<i64> = Vec::with_capacity(planned.len() + 1);
    if is_robot_thread {
        for i in 0..planned.len() {
            order.push(i as i64);
        }
        order.push(TEXT_INDEX);
    } else {
        order.push(TEXT_INDEX);
        for i in 0..planned.len() {
            order.push(i as i64);
        }
    }

    Ok(json!({
        "records": planned,
        "files": Value::Object(placed),
        "order": order,
        "notes": notes,
    }))
}

pub(super) fn op_prepare_retry_updates(payload: &Value) -> Result<Value, RpcError> {
    let records = payload
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value("records required"))?;
    let previews_map = payload
        .get("previews")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut updates = Map::new();
    let mut extra_files = Map::new();
    for (index, record) in records.iter().enumerate() {
        let Some(source_idx) = record.get("renditionOf").and_then(Value::as_i64) else {
            continue;
        };
        if !part_unsent(record) {
            continue;
        }
        let rec_name = record.get("name").and_then(Value::as_str).unwrap_or("");
        let found_copy = previews_map
            .get(&source_idx.to_string())
            .and_then(|p| p.get("files"))
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|c| c.get("name").and_then(Value::as_str) == Some(rec_name))
            });
        match found_copy {
            None => {
                updates.insert(
                    index.to_string(),
                    json!({ "state": "failed", "error": "preview_unavailable" }),
                );
            }
            Some(copy) => {
                if let Some(cpath) = copy.get("path").and_then(Value::as_str) {
                    extra_files.insert(index.to_string(), json!(cpath));
                }
                updates.insert(
                    index.to_string(),
                    json!({
                        "size": py_int_or_zero(copy.get("size")),
                        "sha256": copy.get("sha256").and_then(Value::as_str).unwrap_or(""),
                    }),
                );
            }
        }
    }
    Ok(json!({
        "updates": Value::Object(updates),
        "files": Value::Object(extra_files),
    }))
}

pub(super) fn op_acknowledged_wechat_part(payload: &Value) -> Result<Value, RpcError> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let message_id = payload
        .get("message_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    for item in items {
        let Some(rec) = item.as_object() else {
            continue;
        };
        if !rec
            .get("trackPartSubmission")
            .map(is_py_truthy)
            .unwrap_or(false)
        {
            continue;
        }
        let item_id = rec.get("id").and_then(Value::as_str).unwrap_or("");
        for (i, part) in item_parts(rec).iter().enumerate() {
            let index = (i as i64) + TEXT_INDEX;
            if part.get("state").and_then(Value::as_str) == Some("sent")
                && part.get("externalId").and_then(Value::as_str) == Some(message_id)
            {
                let marker = if index == TEXT_INDEX {
                    item_id.to_string()
                } else {
                    part_marker(item_id, index)
                };
                return Ok(json!({ "marker": marker }));
            }
        }
    }
    Ok(json!({ "marker": Value::Null }))
}

pub(super) fn op_transition_with_notes(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending")
        || rec
            .get("attachmentNotesAdded")
            .map(is_py_truthy)
            .unwrap_or(false)
    {
        return Ok(json!({ "changed": false }));
    }
    let notes: Vec<String> = rec
        .get("attachmentNotes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    if notes.is_empty() {
        return Ok(json!({ "changed": false }));
    }
    let base_text = payload
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| rec.get("text").and_then(Value::as_str))
        .unwrap_or("");
    rec.insert(
        "text".into(),
        json!(format!("{}\n\n{}", base_text.trim_end(), notes.join("\n"))),
    );
    rec.insert("attachmentNotesAdded".into(), json!(true));
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_begin_part_submission(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let claim = payload.get("claim").and_then(Value::as_str);
    let index = py_int_or_zero(payload.get("index"));
    let nonce = payload.get("nonce").and_then(Value::as_str).unwrap_or("");
    if rec.get("state").and_then(Value::as_str) != Some("sending")
        || rec.get("partClaim").and_then(Value::as_str) != claim
    {
        return Ok(json!({ "changed": false }));
    }
    if index == TEXT_INDEX {
        let mut tp = rec
            .get("textPart")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("state".into(), json!("pending"));
                m
            });
        let tp_val = Value::Object(tp.clone());
        if !part_unsent(&tp_val) || tp.get("submission").map(is_py_truthy).unwrap_or(false) {
            return Ok(json!({ "changed": false }));
        }
        tp.insert("submission".into(), json!(nonce));
        rec.insert("textPart".into(), Value::Object(tp));
    } else if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        let Some(part) = atts.get_mut(index as usize) else {
            return Ok(json!({ "changed": false }));
        };
        if !part_unsent(part) || part.get("submission").map(is_py_truthy).unwrap_or(false) {
            return Ok(json!({ "changed": false }));
        }
        if let Some(pobj) = part.as_object_mut() {
            pobj.insert("submission".into(), json!(nonce));
        }
    } else {
        return Ok(json!({ "changed": false }));
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_apply_prepare(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let first = payload
        .get("first")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if first {
        if rec.contains_key("partOrder") {
            return Ok(json!({ "changed": false }));
        }
        rec.insert(
            "attachments".into(),
            payload.get("records").cloned().unwrap_or_else(|| json!([])),
        );
        rec.insert(
            "partOrder".into(),
            payload.get("order").cloned().unwrap_or_else(|| json!([])),
        );
        rec.insert(
            "attachmentNotes".into(),
            payload.get("notes").cloned().unwrap_or_else(|| json!([])),
        );
        return Ok(json!({ "changed": true, "record": Value::Object(rec) }));
    }
    let updates = payload
        .get("updates")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut changed = false;
    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for (k, fields) in updates {
            let Ok(idx) = k.parse::<usize>() else {
                continue;
            };
            if let Some(part) = atts.get_mut(idx) {
                if part_unsent(part) {
                    if let (Some(pobj), Some(fobj)) = (part.as_object_mut(), fields.as_object()) {
                        for (fk, fv) in fobj {
                            pobj.insert(fk.clone(), fv.clone());
                        }
                        changed = true;
                    }
                }
            }
        }
    }
    if changed {
        Ok(json!({ "changed": true, "record": Value::Object(rec) }))
    } else {
        Ok(json!({ "changed": false }))
    }
}

pub(super) fn op_plan_prepare_inputs(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let first = !rec.contains_key("partOrder");
    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    let channel = ThreadKey::parse(thread)?.channel;
    let records = rec
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let rendition_sources: HashSet<String> = channels_contract()["x-dxAttachments"]
        ["renditionSources"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut pending_copies: HashSet<usize> = HashSet::new();
    for r in records {
        if let Some(ro) = r.get("renditionOf").and_then(Value::as_u64) {
            if part_unsent(r) {
                pending_copies.insert(ro as usize);
            }
        }
    }
    let mut tasks = Vec::new();
    for (idx, r) in records.iter().enumerate() {
        if r.get("renditionOf").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let name = r.get("name").and_then(Value::as_str).unwrap_or("");
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        let wants_copies = (channel == "dx" && first && rendition_sources.contains(&ext))
            || pending_copies.contains(&idx);
        let unsent = part_unsent(r);
        if unsent || wants_copies {
            tasks.push(json!({
                "index": idx,
                "unsent": unsent,
                "wants_copies": wants_copies,
            }));
        }
    }
    Ok(json!({ "first": first, "channel": channel, "tasks": tasks }))
}

pub(super) fn op_pick_history_query(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let atts = rec
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut min_accepted: Option<i64> = None;
    for r in atts {
        if r.get("acked").map(is_py_truthy).unwrap_or(false)
            && r.get("state").and_then(Value::as_str) == Some("pending")
        {
            let ext = py_str_or_empty(r.get("externalId"));
            if !ext.is_empty() && ext.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(v) = ext.parse::<i64>() {
                    min_accepted = Some(min_accepted.map_or(v, |m| m.min(v)));
                }
            }
        }
    }
    if let Some(floor) = min_accepted {
        Ok(json!({ "kind": "from", "external_id": floor.to_string(), "floor": floor }))
    } else {
        Ok(json!({
            "kind": "since",
            "since_ms": py_int_or_zero(rec.get("attemptAtMs")),
            "floor": Value::Null,
        }))
    }
}

pub(super) fn op_transition_resume_wechat(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let expected_claim = payload.get("expected_claim").and_then(Value::as_str);
    let now = py_int_or_zero(payload.get("now_ms"));
    if !matches!(state, "sending" | "unknown")
        || rec.get("partClaim").and_then(Value::as_str) != expected_claim
    {
        return Ok(json!({ "changed": false }));
    }
    for p in item_parts(&rec) {
        if part_unsent(&p)
            && (p.get("submission").map(is_py_truthy).unwrap_or(false)
                || p.get("attempted").map(is_py_truthy).unwrap_or(false))
        {
            return Ok(json!({ "changed": false }));
        }
    }
    rec.insert("state".into(), json!("queued"));
    rec.insert("error".into(), Value::Null);
    rec.remove("partClaim");
    if py_int_or_zero(rec.get("queuedAtMs")) == 0 {
        rec.insert("queuedAtMs".into(), json!(now));
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_resume_parts(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let now = py_int_or_zero(payload.get("now_ms"));
    if !matches!(state, "sending" | "unknown") || !item_blocks(&rec) {
        return Ok(json!({ "changed": false }));
    }
    rec.insert("state".into(), json!("queued"));
    if py_int_or_zero(rec.get("queuedAtMs")) == 0 {
        rec.insert("queuedAtMs".into(), json!(now));
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

/// Group active outbox items by thread in ascending `(queueSeq, id)` order,
/// skipping `draft` and `failed` items. Returns index groups into `items`.
pub fn plan_execute_pass(items: &[Value]) -> Vec<Vec<usize>> {
    let mut order: Vec<String> = Vec::new();
    let mut by_thread: HashMap<String, Vec<(i64, String, usize)>> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        let thread = item
            .get("thread")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let seq = py_int_or_zero(item.get("queueSeq"));
        if !by_thread.contains_key(&thread) {
            order.push(thread.clone());
        }
        by_thread.entry(thread).or_default().push((seq, id, idx));
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for thread in order {
        let mut entries = by_thread.remove(&thread).unwrap_or_default();
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let indices: Vec<usize> = entries
            .into_iter()
            .filter(|(_, _, idx)| {
                let st = items[*idx]
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                !matches!(st, "draft" | "failed")
            })
            .map(|(_, _, idx)| idx)
            .collect();
        if !indices.is_empty() {
            groups.push(indices);
        }
    }
    groups
}

pub(super) fn op_plan_execute_pass(payload: &Value) -> Result<Value, RpcError> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let groups: Vec<Value> = plan_execute_pass(items)
        .into_iter()
        .map(|g| json!(g))
        .collect();
    Ok(json!({ "groups": groups }))
}

pub(super) fn op_part_send_action(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let index = py_int_or_zero(payload.get("index"));
    let claim = payload.get("claim").and_then(Value::as_str);
    let result = payload.get("result");
    let rec_state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let rec_claim = rec.get("partClaim").and_then(Value::as_str);
    let parts = item_parts(rec);
    let saved = parts.get((index + 1) as usize);
    let mut remember_echo = Value::Null;
    if let Some(res) = result {
        let ext = py_str_or_empty(res.get("externalId"));
        let cid = py_str_or_empty(res.get("clientId"));
        if res.get("ok").map(is_py_truthy).unwrap_or(false) {
            if let Some(sp) = saved {
                let saved_ext = sp.get("externalId").and_then(Value::as_str).unwrap_or("");
                let expected_ext = if ext.is_empty() {
                    None
                } else {
                    Some(ext.as_str())
                };
                let saved_ext_opt = if saved_ext.is_empty() {
                    None
                } else {
                    Some(saved_ext)
                };
                if saved_ext_opt == expected_ext
                    && (sp.get("state").and_then(Value::as_str) == Some("sent")
                        || sp.get("acked").map(is_py_truthy).unwrap_or(false))
                {
                    let id = rec.get("id").and_then(Value::as_str).unwrap_or("");
                    let marker = if index == TEXT_INDEX {
                        id.to_string()
                    } else {
                        part_marker(id, index)
                    };
                    let channel =
                        ThreadKey::parse(rec.get("thread").and_then(Value::as_str).unwrap_or(""))?
                            .channel;
                    remember_echo = json!({
                        "channel": channel,
                        "marker": marker,
                        "external_id": if ext.is_empty() { Value::Null } else { json!(ext) },
                        "client_id": if cid.is_empty() { Value::Null } else { json!(cid) },
                    });
                }
            }
        }
    }
    if index == TEXT_INDEX && rec_state == "sending" && rec_claim != claim {
        return Ok(json!({ "remember_echo": remember_echo, "next": "return" }));
    }
    if let Some(res) = result {
        if let Some((code, retry)) = deferral_of(res) {
            return Ok(json!({
                "remember_echo": remember_echo,
                "next": if claim.is_some() { "return" } else { "defer" },
                "defer_code": code,
                "retry_after_ms": retry,
            }));
        }
    }
    if index == TEXT_INDEX {
        let st = saved
            .and_then(|s| s.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let next = if st == "failed" {
            "abandon_break"
        } else if st != "sent" {
            "break"
        } else {
            "continue"
        };
        return Ok(json!({ "remember_echo": remember_echo, "next": next }));
    }
    let next = if saved.is_some_and(part_unsent) {
        "break"
    } else {
        "continue"
    };
    Ok(json!({ "remember_echo": remember_echo, "next": next }))
}
