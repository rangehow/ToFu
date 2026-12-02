//! Pure-Rust selected-chat portable archive codec, validator, import planner,
//! restore receipt verification, and offline CLI formatter.

use std::collections::{HashMap, HashSet};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::schema::{as_strict_i64, canonical_json_ascii, sha256_hex};

pub const FORMAT: &str = "tofu.selected-chats.v1";
const COVERAGE: &str = "public-string-messages-and-approved-durable-originals-only";

fn err(reason: &str) -> RpcError {
    RpcError::custom("PortableChatError", reason)
}

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn valid_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn check_shape(obj: &Map<String, Value>, keys: &[&str]) -> RpcResult<()> {
    if obj.len() != keys.len() || !keys.iter().all(|k| obj.contains_key(*k)) {
        return Err(err("malformed_package"));
    }
    Ok(())
}

fn check_chat(chat: &Value) -> RpcResult<HashSet<String>> {
    let obj = chat.as_object().ok_or_else(|| err("malformed_package"))?;
    check_shape(
        obj,
        &["id", "revision", "title", "projectLabel", "messages"],
    )?;
    let id = obj["id"].as_str().ok_or_else(|| err("malformed_package"))?;
    if !valid_id(id) {
        return Err(err("malformed_package"));
    }
    if as_strict_i64(&obj["revision"]).is_none_or(|r| r < 0) {
        return Err(err("malformed_package"));
    }
    if !obj["title"].is_string() || !obj["projectLabel"].is_string() {
        return Err(err("malformed_package"));
    }
    let messages = obj["messages"]
        .as_array()
        .ok_or_else(|| err("malformed_package"))?;
    let mut referenced = HashSet::new();
    for msg in messages {
        let mobj = msg.as_object().ok_or_else(|| err("malformed_package"))?;
        let mut expected = vec!["role", "text", "originals"];
        for opt in ["turnId", "messageId"] {
            if mobj.contains_key(opt) {
                expected.push(opt);
                let ov = mobj[opt].as_str().ok_or_else(|| err("malformed_package"))?;
                if !valid_id(ov) {
                    return Err(err("malformed_package"));
                }
            }
        }
        check_shape(mobj, &expected)?;
        let role = mobj["role"]
            .as_str()
            .ok_or_else(|| err("malformed_package"))?;
        if role != "user" && role != "assistant" {
            return Err(err("malformed_package"));
        }
        if !mobj["text"].is_string() {
            return Err(err("malformed_package"));
        }
        let origs = mobj["originals"]
            .as_array()
            .ok_or_else(|| err("malformed_package"))?;
        for o in origs {
            let d = o.as_str().ok_or_else(|| err("malformed_package"))?;
            if !valid_sha(d) {
                return Err(err("malformed_package"));
            }
            referenced.insert(d.to_owned());
        }
    }
    Ok(referenced)
}

fn validate_raw_package(raw: &[u8]) -> RpcResult<Value> {
    let raw_str = std::str::from_utf8(raw).map_err(|_| err("malformed_package"))?;
    let archive: Value = serde_json::from_str(raw_str).map_err(|_| err("malformed_package"))?;
    let aobj = archive
        .as_object()
        .ok_or_else(|| err("malformed_package"))?;
    check_shape(aobj, &["manifest", "sha256"])?;
    let canonical = canonical_json_ascii(&archive).map_err(|_| err("malformed_package"))?;
    if canonical.as_bytes() != raw {
        return Err(err("malformed_package"));
    }

    let manifest = &aobj["manifest"];
    let digest = aobj["sha256"]
        .as_str()
        .ok_or_else(|| err("malformed_package"))?;
    let mobj = manifest
        .as_object()
        .ok_or_else(|| err("malformed_package"))?;
    check_shape(
        mobj,
        &["format", "source", "coverage", "chats", "originals"],
    )?;
    if !valid_sha(digest) {
        return Err(err("malformed_package"));
    }
    let manifest_canonical =
        canonical_json_ascii(manifest).map_err(|_| err("malformed_package"))?;
    if sha256_hex(manifest_canonical.as_bytes()) != digest {
        return Err(err("manifest_hash_mismatch"));
    }
    if mobj["format"].as_str() != Some(FORMAT) || mobj["coverage"].as_str() != Some(COVERAGE) {
        return Err(err("malformed_package"));
    }
    let source = mobj["source"]
        .as_str()
        .ok_or_else(|| err("malformed_package"))?;
    if !valid_id(source) {
        return Err(err("malformed_package"));
    }
    let raw_chats = mobj["chats"]
        .as_array()
        .ok_or_else(|| err("malformed_package"))?;
    let raw_originals = mobj["originals"]
        .as_object()
        .ok_or_else(|| err("malformed_package"))?;

    let mut seen = HashSet::new();
    let mut referenced = HashSet::new();
    let mut chats: Vec<(String, Value)> = Vec::with_capacity(raw_chats.len());
    for chat in raw_chats {
        referenced.extend(check_chat(chat)?);
        let cid = chat["id"].as_str().unwrap().to_owned();
        if !seen.insert(cid.clone()) {
            return Err(err("duplicate_source_conversation"));
        }
        let rev = as_strict_i64(&chat["revision"]).unwrap();
        let doc_str = canonical_json_ascii(chat).map_err(|_| err("malformed_package"))?;
        let mut without_rev = chat.as_object().unwrap().clone();
        without_rev.remove("revision");
        let content_str = canonical_json_ascii(&Value::Object(without_rev))
            .map_err(|_| err("malformed_package"))?;
        let content_hash = sha256_hex(content_str.as_bytes());
        chats.push((
            cid.clone(),
            json!({
                "source_id": source,
                "conversation_id": cid,
                "revision": rev,
                "content_hash": content_hash,
                "document": doc_str,
            }),
        ));
    }
    let orig_keys: HashSet<String> = raw_originals.keys().cloned().collect();
    if referenced != orig_keys {
        return Err(err("attachment_coverage_mismatch"));
    }
    let mut sorted_orig_keys: Vec<String> = raw_originals.keys().cloned().collect();
    sorted_orig_keys.sort();
    let mut originals: Vec<Value> = Vec::with_capacity(sorted_orig_keys.len());
    for key in sorted_orig_keys {
        let val = raw_originals[&key]
            .as_str()
            .ok_or_else(|| err("malformed_package"))?;
        let decoded = BASE64
            .decode(val.as_bytes())
            .map_err(|_| err("malformed_package"))?;
        if sha256_hex(&decoded) != key || BASE64.encode(&decoded) != val {
            return Err(err("attachment_hash_mismatch"));
        }
        originals.push(json!([key, val]));
    }
    chats.sort_by(|a, b| a.0.cmp(&b.0));
    let sorted_chats: Vec<Value> = chats.into_iter().map(|(_, v)| v).collect();
    Ok(json!({
        "chats": sorted_chats,
        "originals": originals,
    }))
}

fn chat_payload_from_entry(chat: &Value, user_id: i64) -> RpcResult<Value> {
    let source_id = chat.get("source_id").and_then(Value::as_str).unwrap_or("");
    let conv_id = chat
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let revision = chat.get("revision").and_then(as_strict_i64).unwrap_or(0);
    let content_hash = chat
        .get("content_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let doc_str = chat.get("document").and_then(Value::as_str).unwrap_or("{}");
    let data: Value = serde_json::from_str(doc_str).map_err(|_| err("malformed_package"))?;
    let identity_json = canonical_json_ascii(&json!([user_id, source_id, conv_id]))
        .map_err(|_| err("malformed_package"))?;
    let dest_id = format!("portable_{}", sha256_hex(identity_json.as_bytes()));
    let raw_title = data.get("title").and_then(Value::as_str).unwrap_or("");
    let title = if raw_title.is_empty() {
        "New Chat"
    } else {
        raw_title
    };
    if title.chars().count() > 500 {
        return Err(err("unsupported_title"));
    }
    Ok(json!({
        "conversation_id": dest_id,
        "source_id": source_id,
        "source_conversation_id": conv_id,
        "source_revision": revision,
        "content_hash": content_hash,
        "title": title,
        "project_label": data.get("projectLabel").and_then(Value::as_str).unwrap_or(""),
        "messages": data.get("messages").cloned().unwrap_or(json!([])),
    }))
}

fn cli_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\n' || ch == '\t' || (!ch.is_control() && !is_nonprintable_bidi(ch)) {
            out.push(ch);
        } else {
            let code = ch as u32;
            if code <= 0xFF {
                out.push_str(&format!("\\x{code:02x}"));
            } else if code <= 0xFFFF {
                out.push_str(&format!("\\u{code:04x}"));
            } else {
                out.push_str(&format!("\\U{code:08x}"));
            }
        }
    }
    out
}

fn is_nonprintable_bidi(c: char) -> bool {
    matches!(
        c as u32,
        0x200B..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069 | 0xFEFF | 0x061C
    )
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "convref_portable_validate_package" => {
            let b64 = payload
                .get("raw_b64")
                .and_then(Value::as_str)
                .ok_or_else(|| err("malformed_package"))?;
            let raw = BASE64
                .decode(b64.as_bytes())
                .map_err(|_| err("malformed_package"))?;
            validate_raw_package(&raw)
        }
        "convref_portable_project_messages" => {
            let messages = payload
                .get("messages")
                .and_then(Value::as_array)
                .ok_or_else(|| err("unsupported_message"))?;
            let approved: HashSet<String> = payload
                .get("approved")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let orig_bytes: HashMap<String, String> = payload
                .get("originals_b64")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                        .collect()
                })
                .unwrap_or_default();

            let mut blobs: Map<String, Value> = Map::new();
            let mut originals: HashMap<String, String> = HashMap::new();
            let mut result: Vec<Value> = Vec::with_capacity(messages.len());
            for message in messages {
                let mobj = message
                    .as_object()
                    .ok_or_else(|| err("unsupported_message"))?;
                let role = mobj
                    .get("role")
                    .and_then(Value::as_str)
                    .filter(|r| *r == "user" || *r == "assistant")
                    .ok_or_else(|| err("unsupported_message"))?;
                let content = mobj
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| err("unsupported_message"))?;
                let mut refs: Vec<Value> = Vec::new();
                if let Some(atts_v) = mobj.get("attachments").filter(|v| !v.is_null()) {
                    let atts = atts_v
                        .as_array()
                        .ok_or_else(|| err("unsupported_attachment"))?;
                    for att in atts {
                        let aobj = att
                            .as_object()
                            .ok_or_else(|| err("unsupported_attachment"))?;
                        let Some(doc_id) = aobj.get("attachmentId").and_then(Value::as_str) else {
                            continue;
                        };
                        if !approved.contains(doc_id) {
                            continue;
                        }
                        if !valid_id(doc_id) {
                            return Err(err("malformed_package"));
                        }
                        if !originals.contains_key(doc_id) {
                            let b64 = orig_bytes
                                .get(doc_id)
                                .ok_or_else(|| err("attachment_original_missing"))?;
                            let raw = BASE64
                                .decode(b64.as_bytes())
                                .map_err(|_| err("attachment_original_unreadable"))?;
                            let digest = sha256_hex(&raw);
                            originals.insert(doc_id.to_owned(), digest.clone());
                            blobs.insert(digest, Value::String(BASE64.encode(&raw)));
                        }
                        refs.push(Value::String(originals[doc_id].clone()));
                    }
                }
                let mut entry = Map::new();
                entry.insert("role".into(), Value::String(role.to_owned()));
                entry.insert("text".into(), Value::String(content.to_owned()));
                entry.insert("originals".into(), Value::Array(refs));
                let turn_val = mobj
                    .get("_turnId")
                    .or_else(|| mobj.get("turnId"))
                    .filter(|v| !v.is_null());
                if let Some(tv) = turn_val {
                    let s = tv.as_str().ok_or_else(|| err("malformed_package"))?;
                    if !valid_id(s) {
                        return Err(err("malformed_package"));
                    }
                    entry.insert("turnId".into(), Value::String(s.to_owned()));
                }
                if let Some(mv) = mobj.get("messageId").filter(|v| !v.is_null()) {
                    let s = mv.as_str().ok_or_else(|| err("malformed_package"))?;
                    if !valid_id(s) {
                        return Err(err("malformed_package"));
                    }
                    entry.insert("messageId".into(), Value::String(s.to_owned()));
                }
                result.push(Value::Object(entry));
            }
            Ok(json!({
                "messages": result,
                "blobs": blobs,
                "used_originals": originals.keys().cloned().collect::<Vec<_>>(),
            }))
        }
        "convref_portable_build_archive" => {
            let source_id = payload
                .get("source_id")
                .and_then(Value::as_str)
                .ok_or_else(|| err("malformed_package"))?;
            if !valid_id(source_id) {
                return Err(err("malformed_package"));
            }
            let chats = payload
                .get("chats")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let blobs = payload
                .get("blobs")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let manifest = json!({
                "format": FORMAT,
                "source": source_id,
                "coverage": COVERAGE,
                "chats": chats,
                "originals": blobs,
            });
            let manifest_canon =
                canonical_json_ascii(&manifest).map_err(|_| err("malformed_package"))?;
            let mhash = sha256_hex(manifest_canon.as_bytes());
            let archive = json!({"manifest": manifest, "sha256": mhash});
            let raw = canonical_json_ascii(&archive).map_err(|_| err("malformed_package"))?;
            validate_raw_package(raw.as_bytes())?;
            Ok(Value::String(BASE64.encode(raw.as_bytes())))
        }
        "convref_portable_plan_import" => {
            let chats = payload
                .get("chats")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let originals = payload
                .get("originals")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let existing: HashMap<(String, String), String> = payload
                .get("existing")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|row| {
                            let a = row.as_array()?;
                            if a.len() != 3 {
                                return None;
                            }
                            Some((
                                (a[0].as_str()?.to_owned(), a[1].as_str()?.to_owned()),
                                a[2].as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();

            let mut additions = Vec::new();
            let mut referenced = HashSet::new();
            for chat in chats {
                let sid = chat
                    .get("source_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let cid = chat
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let chash = chat
                    .get("content_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(prev) = existing.get(&(sid, cid)) {
                    if prev != chash {
                        return Err(err("source_content_conflict"));
                    }
                    continue;
                }
                let doc_str = chat.get("document").and_then(Value::as_str).unwrap_or("{}");
                let doc_val: Value =
                    serde_json::from_str(doc_str).map_err(|_| err("malformed_package"))?;
                referenced.extend(check_chat(&doc_val)?);
                additions.push(chat);
            }
            let kept_origs: Vec<Value> = originals
                .into_iter()
                .filter(|item| {
                    item.as_array()
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .is_some_and(|k| referenced.contains(k))
                })
                .collect();
            Ok(json!({"chats": additions, "originals": kept_origs}))
        }
        "convref_portable_chat_payload" => {
            let chat = payload.get("chat").unwrap_or(&Value::Null);
            let user_id = payload
                .get("user_id")
                .and_then(as_strict_i64)
                .filter(|&u| u > 0)
                .ok_or_else(|| err("invalid_owner"))?;
            chat_payload_from_entry(chat, user_id)
        }
        "convref_portable_preview_classify" => {
            let chats = payload
                .get("chats")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let orig_count = payload
                .get("originals_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut candidate = Vec::new();
            let mut unchanged = Vec::new();
            let mut conflicts = Vec::new();
            let mut msg_total = 0usize;
            for (chat, row) in chats.iter().zip(rows.iter()) {
                let dest = chat
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                msg_total += chat
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                if row.is_null() {
                    candidate.push(Value::String(dest));
                    continue;
                }
                let witness = row
                    .get("metadata")
                    .and_then(|m| m.get("settings"))
                    .and_then(|s| s.get("_portableImport"))
                    .and_then(Value::as_object);
                let matched = witness.is_some_and(|w| {
                    [
                        "conversation_id",
                        "source_id",
                        "source_conversation_id",
                        "content_hash",
                    ]
                    .iter()
                    .all(|k| w.get(*k) == chat.get(*k))
                });
                if matched {
                    unchanged.push(Value::String(dest));
                } else {
                    conflicts.push(Value::String(dest));
                }
            }
            Ok(json!({
                "candidate": candidate,
                "unchanged": unchanged,
                "conflicts": conflicts,
                "chats": chats.len(),
                "messages": msg_total,
                "originals": orig_count,
            }))
        }
        "convref_portable_validate_receipt" => {
            let receipt = payload
                .get("receipt")
                .and_then(Value::as_object)
                .ok_or_else(|| err("invalid_restore_receipt"))?;
            let chats = payload
                .get("chats")
                .and_then(Value::as_array)
                .ok_or_else(|| err("invalid_restore_receipt"))?;
            let documents = payload
                .get("documents")
                .and_then(Value::as_array)
                .ok_or_else(|| err("invalid_restore_receipt"))?;

            let parse_unique_str_set = |key: &str| -> RpcResult<HashSet<String>> {
                let arr = receipt
                    .get(key)
                    .and_then(Value::as_array)
                    .ok_or_else(|| err("invalid_restore_receipt"))?;
                let mut set = HashSet::with_capacity(arr.len());
                for item in arr {
                    let s = item
                        .as_str()
                        .ok_or_else(|| err("invalid_restore_receipt"))?;
                    if !set.insert(s.to_owned()) {
                        return Err(err("invalid_restore_receipt"));
                    }
                }
                Ok(set)
            };
            let inserted = parse_unique_str_set("inserted")?;
            let skipped = parse_unique_str_set("skipped")?;
            let retained = parse_unique_str_set("retained_document_ids")?;
            if !inserted.is_disjoint(&skipped) {
                return Err(err("invalid_restore_receipt"));
            }
            let expected_cids: HashSet<String> = chats
                .iter()
                .filter_map(|c| {
                    c.get("conversation_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            let union: HashSet<String> = inserted.union(&skipped).cloned().collect();
            if union != expected_cids {
                return Err(err("invalid_restore_receipt"));
            }
            let mut needed = HashSet::new();
            for chat in chats {
                let cid = chat
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if inserted.contains(cid) {
                    if let Some(msgs) = chat.get("messages").and_then(Value::as_array) {
                        for m in msgs {
                            if let Some(origs) = m.get("originals").and_then(Value::as_array) {
                                for d in origs.iter().filter_map(Value::as_str) {
                                    needed.insert(d.to_owned());
                                }
                            }
                        }
                    }
                }
            }
            let expected_retained: HashSet<String> = documents
                .iter()
                .filter_map(|entry| {
                    let sha = entry.get("document")?.get("sha256")?.as_str()?;
                    if needed.contains(sha) {
                        entry.get("document_id")?.as_str().map(str::to_owned)
                    } else {
                        None
                    }
                })
                .collect();
            if retained != expected_retained {
                return Err(err("invalid_restore_receipt"));
            }
            Ok(Value::Bool(true))
        }
        "convref_portable_cli_literal" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(cli_literal(text)))
        }
        "convref_portable_cli_read" => {
            let chat = payload.get("chat").unwrap_or(&Value::Null);
            let mut lines = Vec::new();
            lines.push(cli_literal(
                chat.get("title").and_then(Value::as_str).unwrap_or(""),
            ));
            if let Some(pl) = chat
                .get("projectLabel")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                lines.push(format!("Project: {}", cli_literal(pl)));
            }
            if let Some(msgs) = chat.get("messages").and_then(Value::as_array) {
                for m in msgs {
                    let role = m.get("role").and_then(Value::as_str).unwrap_or("");
                    let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                    lines.push(format!("\n{role}:\n{}", cli_literal(text)));
                    if let Some(origs) = m.get("originals").and_then(Value::as_array) {
                        for d in origs.iter().filter_map(Value::as_str) {
                            lines.push(format!("Original SHA-256: {d}"));
                        }
                    }
                }
            }
            Ok(Value::String(lines.join("\n")))
        }
        "convref_portable_view_chat" => {
            let b64 = payload
                .get("raw_b64")
                .and_then(Value::as_str)
                .ok_or_else(|| err("malformed_package"))?;
            let cid = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw = BASE64
                .decode(b64.as_bytes())
                .map_err(|_| err("malformed_package"))?;
            let pkg = validate_raw_package(&raw)?;
            let chats = pkg["chats"].as_array().unwrap();
            let originals = pkg["originals"].as_array().unwrap();
            for chat in chats {
                if chat["conversation_id"].as_str() == Some(cid) {
                    let mut doc: Value = serde_json::from_str(chat["document"].as_str().unwrap())
                        .map_err(|_| err("malformed_package"))?;
                    if let Some(obj) = doc.as_object_mut() {
                        obj.insert("source".into(), chat["source_id"].clone());
                    }
                    let mut selected = HashSet::new();
                    if let Some(msgs) = doc.get("messages").and_then(Value::as_array) {
                        for m in msgs {
                            if let Some(origs) = m.get("originals").and_then(Value::as_array) {
                                for d in origs.iter().filter_map(Value::as_str) {
                                    selected.insert(d.to_owned());
                                }
                            }
                        }
                    }
                    let mut out_origs = Map::new();
                    for item in originals {
                        if let Some(arr) = item.as_array() {
                            if let (Some(k), Some(v)) = (arr[0].as_str(), arr[1].as_str()) {
                                if selected.contains(k) {
                                    out_origs.insert(k.to_owned(), Value::String(v.to_owned()));
                                }
                            }
                        }
                    }
                    return Ok(json!({"document": doc, "originals": out_origs}));
                }
            }
            Err(err("conversation_not_in_package"))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown conv_ref portable op: {op}"
        ))),
    }
}
