//! Durable derived model continuation projection normalization, witness hashing, and bounded encoding.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::codecs::{canonical_json_utf8, sha256_hex};
use crate::rpc::RpcResult;

fn str_set(payload: &Value, key: &str) -> HashSet<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn filter_round(entry: &Value, round_excl: &HashSet<String>) -> Value {
    let Some(obj) = entry.as_object() else {
        return entry.clone();
    };
    let mut out = Map::with_capacity(obj.len());
    for (k, v) in obj {
        if !round_excl.contains(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

fn project_for_context(
    projection: &Map<String, Value>,
    display_excl: &HashSet<String>,
    round_excl: &HashSet<String>,
    seg_excl: &HashSet<String>,
    translated_types: &HashSet<String>,
) -> Value {
    let mut out = Map::with_capacity(projection.len());
    for (k, v) in projection {
        if !display_excl.contains(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(Value::Array(rounds)) = out.get("toolRounds").cloned() {
        let filtered: Vec<Value> = rounds.iter().map(|r| filter_round(r, round_excl)).collect();
        out.insert("toolRounds".into(), Value::Array(filtered));
    }
    if let Some(Value::Array(segs)) = out.get("segments").cloned() {
        let mut new_segs = Vec::with_capacity(segs.len());
        for seg in &segs {
            let Some(sobj) = seg.as_object() else {
                new_segs.push(seg.clone());
                continue;
            };
            let is_translated = sobj
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| translated_types.contains(t));
            let mut proj = Map::with_capacity(sobj.len());
            for (k, v) in sobj {
                if is_translated && seg_excl.contains(k) {
                    continue;
                }
                if k == "_round" {
                    proj.insert(k.clone(), filter_round(v, round_excl));
                } else {
                    proj.insert(k.clone(), v.clone());
                }
            }
            new_segs.push(Value::Object(proj));
        }
        out.insert("segments".into(), Value::Array(new_segs));
    }
    Value::Object(out)
}

/// Type-aware JSON equality matching Python `_same_json`: bool != int, int != float?
/// In Python `type(1) is not type(1.0)` and `type(True) is not type(1)`.
fn same_json(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => {
            if let (Some(ia), Some(ib)) = (a.as_i64(), b.as_i64()) {
                ia == ib
            } else if let (Some(ua), Some(ub)) = (a.as_u64(), b.as_u64()) {
                ua == ub
            } else if a.is_f64() && b.is_f64() {
                a.as_f64() == b.as_f64()
            } else {
                false
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| same_json(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|rv| same_json(v, rv)))
        }
        _ => false,
    }
}

pub fn op_project_for_context(payload: &Value) -> RpcResult<Value> {
    let proj = payload
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let display_excl = str_set(payload, "display_only_fields");
    let round_excl = str_set(payload, "round_display_only_fields");
    let seg_excl = str_set(payload, "segment_display_only_fields");
    let translated = str_set(payload, "translated_segment_types");
    Ok(project_for_context(
        &proj,
        &display_excl,
        &round_excl,
        &seg_excl,
        &translated,
    ))
}

pub fn op_projections_equal(payload: &Value) -> RpcResult<Value> {
    let left = payload
        .get("left")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let right = payload
        .get("right")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let display_excl = str_set(payload, "display_only_fields");
    let round_excl = str_set(payload, "round_display_only_fields");
    let seg_excl = str_set(payload, "segment_display_only_fields");
    let translated = str_set(payload, "translated_segment_types");
    let lp = project_for_context(&left, &display_excl, &round_excl, &seg_excl, &translated);
    let rp = project_for_context(&right, &display_excl, &round_excl, &seg_excl, &translated);
    Ok(json!(same_json(&lp, &rp)))
}

pub fn op_settled_witness(payload: &Value) -> RpcResult<Value> {
    let row = payload
        .get("row")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let display_excl = str_set(payload, "display_only_fields");
    let round_excl = str_set(payload, "round_display_only_fields");
    let seg_excl = str_set(payload, "segment_display_only_fields");
    let translated = str_set(payload, "translated_segment_types");

    let mut source = Map::new();
    for key in [
        "actor",
        "laneId",
        "parentTurnId",
        "status",
        "currentAttemptId",
    ] {
        source.insert(key.into(), row.get(key).cloned().unwrap_or(Value::Null));
    }
    if let Some(mcr) = payload.get("model_context_revision") {
        if !mcr.is_null() {
            source.insert("modelContextRevision".into(), mcr.clone());
        }
    }
    let proj_map = row
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    source.insert(
        "projection".into(),
        project_for_context(
            &proj_map,
            &display_excl,
            &round_excl,
            &seg_excl,
            &translated,
        ),
    );
    let canon = canonical_json_utf8(&Value::Object(source))?;
    let turn_id = row.get("turnId").cloned().unwrap_or(Value::Null);
    Ok(json!([turn_id, sha256_hex(canon.as_bytes())]))
}

fn is_lower_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn op_encode_projection(payload: &Value) -> RpcResult<Value> {
    let max_entry_bytes = payload
        .get("max_entry_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(8 * 1024 * 1024) as usize;
    let max_messages = payload
        .get("max_messages")
        .and_then(Value::as_u64)
        .unwrap_or(4096) as usize;
    let max_witnesses = payload
        .get("max_turn_witnesses")
        .and_then(Value::as_u64)
        .unwrap_or(2048) as usize;
    let max_safe_int = payload
        .get("max_json_safe_integer")
        .and_then(Value::as_i64)
        .unwrap_or(9_007_199_254_740_991);

    let Some(proj) = payload.get("projection").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    let has_proof = proj.contains_key("historyProof");
    let witnesses_allowed = if has_proof { 1 } else { max_witnesses };

    let Some(messages) = proj.get("messages").and_then(Value::as_array) else {
        return Ok(Value::Null);
    };
    let Some(turns) = proj.get("turns").and_then(Value::as_array) else {
        return Ok(Value::Null);
    };
    if messages.is_empty()
        || messages.len() > max_messages
        || !messages.iter().all(Value::is_object)
        || messages
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            != Some("assistant")
        || turns.is_empty()
        || turns.len() > witnesses_allowed
    {
        return Ok(Value::Null);
    }

    if has_proof {
        let Some(proof) = proj.get("historyProof").and_then(Value::as_object) else {
            return Ok(Value::Null);
        };
        if proof.len() != 3
            || !proof.contains_key("version")
            || !proof.contains_key("count")
            || !proof.contains_key("digest")
        {
            return Ok(Value::Null);
        }
        let ver = proof.get("version").and_then(Value::as_i64);
        let cnt = proof.get("count").and_then(Value::as_i64);
        let dig = proof.get("digest").and_then(Value::as_str);
        if !matches!(ver, Some(1) | Some(2))
            || !cnt.is_some_and(|c| (0..=max_safe_int).contains(&c))
            || !dig.is_some_and(is_lower_hex64)
        {
            return Ok(Value::Null);
        }
    }

    for witness in turns {
        let Some(w) = witness.as_array() else {
            return Ok(Value::Null);
        };
        if w.len() != 2 {
            return Ok(Value::Null);
        }
        let Some(tid) = w[0].as_str() else {
            return Ok(Value::Null);
        };
        let Some(dig) = w[1].as_str() else {
            return Ok(Value::Null);
        };
        if tid.is_empty() || tid.chars().count() > 256 || !is_lower_hex64(dig) {
            return Ok(Value::Null);
        }
    }

    let Ok(encoded) = serde_json::to_string(&Value::Object(proj.clone())) else {
        return Ok(Value::Null);
    };
    if encoded.len() > max_entry_bytes {
        return Ok(Value::Null);
    }
    Ok(Value::String(encoded))
}
