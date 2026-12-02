//! Pure-Rust clock visibility (`_clock.py`), policy prefix migration (`_policy_prefix.py`),
//! and snapshot compaction (`_snapshot_compaction.py`).

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::NaiveDate;
use serde_json::{json, Value};

use crate::context_composer::registry::lookup_block_spec;
use crate::context_composer::sections::{
    block_content_hash, managed_block_hashes, remove_managed_section, scan_text_sections,
    strip_to_body,
};
use crate::rpc::RpcError;

const MIGRATABLE_POLICY_IDS: [&str; 3] = ["platform_static", "parallel_execution", "delegate_mode"];

fn clock_fact(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let date_part = trimmed.strip_prefix("Current date: ")?;
    if date_part.len() != 10 {
        return None;
    }
    let bytes = date_part.as_bytes();
    if !(bytes[0..4].iter().all(|b| b.is_ascii_digit())
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    NaiveDate::parse_from_str(date_part, "%Y-%m-%d").ok()?;
    Some(trimmed.to_string())
}

fn is_xml_tag_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == ':' || ch == '-'
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Mirror `_XML_EXCERPT = re.compile(r'<([A-Za-z][\w:-]*)\b[^>]*>.*?</\1\s*>', re.DOTALL)`.
fn strip_xml_excerpts(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let bytes = text.as_bytes();
    while pos < text.len() {
        let Some(rel_lt) = text[pos..].find('<') else {
            out.push_str(&text[pos..]);
            break;
        };
        let lt = pos + rel_lt;
        out.push_str(&text[pos..lt]);
        let after_lt = &text[lt + 1..];
        let mut chars = after_lt.chars();
        let Some(first) = chars.next() else {
            out.push('<');
            pos = lt + 1;
            continue;
        };
        if !first.is_ascii_alphabetic() {
            out.push('<');
            pos = lt + 1;
            continue;
        }
        let mut tag_len = first.len_utf8();
        for ch in chars {
            if is_xml_tag_char(ch) {
                tag_len += ch.len_utf8();
            } else {
                break;
            }
        }
        let tag = &after_lt[..tag_len];
        let after_tag = &after_lt[tag_len..];
        // Check `\b` word boundary after tag name.
        let last_tag_char = tag.chars().last().unwrap();
        let next_char = after_tag.chars().next();
        let boundary_ok = match next_char {
            None => false,
            Some(nc) => is_word_char(last_tag_char) != is_word_char(nc),
        };
        if !boundary_ok {
            out.push('<');
            pos = lt + 1;
            continue;
        }
        let Some(rel_gt) = after_tag.find('>') else {
            out.push('<');
            pos = lt + 1;
            continue;
        };
        let open_end = lt + 1 + tag_len + rel_gt + 1;
        // Find matching `</tag\s*>` (non-greedy).
        let close_prefix = format!("</{tag}");
        let mut search = open_end;
        let mut matched_end: Option<usize> = None;
        while let Some(rel_close) = text[search..].find(&close_prefix) {
            let cpos = search + rel_close;
            let mut tail_pos = cpos + close_prefix.len();
            while tail_pos < bytes.len() && bytes[tail_pos].is_ascii_whitespace() {
                tail_pos += 1;
            }
            if tail_pos < bytes.len() && bytes[tail_pos] == b'>' {
                matched_end = Some(tail_pos + 1);
                break;
            }
            search = cpos + 1;
        }
        if let Some(end_pos) = matched_end {
            pos = end_pos;
        } else {
            out.push('<');
            pos = lt + 1;
        }
    }
    out
}

fn leading_fence(stripped: &str) -> Option<(char, usize)> {
    let mut chars = stripped.chars();
    let first = chars.next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let mut count = 1usize;
    for ch in chars {
        if ch == first {
            count += 1;
        } else {
            break;
        }
    }
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

fn policy_date(text: &str) -> String {
    let cleaned = strip_xml_excerpts(text);
    let mut latest = String::new();
    let mut fence: Option<(char, usize)> = None;
    for line in cleaned.lines() {
        let stripped = line.trim_start();
        if let Some((fch, flen)) = leading_fence(stripped) {
            match fence {
                None => fence = Some((fch, flen)),
                Some((cur_ch, cur_len)) if cur_ch == fch && flen >= cur_len => {
                    fence = None;
                }
                _ => {}
            }
            continue;
        }
        if fence.is_none() && line == stripped {
            if let Some(fact) = clock_fact(line) {
                latest = fact;
            }
        }
    }
    latest
}

pub fn visible_clock_date(messages: &[Value]) -> String {
    let mut latest = String::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let owned = obj
            .get("_contextComposer")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
        let policy = role == "system" || role == "developer";
        if !(owned || policy) {
            continue;
        }
        let clock_carrier = owned
            && match obj.get("_contextBlocks") {
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .any(|b| b.get("id").and_then(Value::as_str) == Some("current_date")),
                _ => true,
            };
        if !(clock_carrier || policy) {
            continue;
        }
        let parts: Vec<&Value> = match obj.get("content") {
            Some(Value::Array(arr)) => arr.iter().collect(),
            Some(single) => vec![single],
            None => Vec::new(),
        };
        for part in parts {
            let text = match part {
                Value::Object(po) => po.get("text").and_then(Value::as_str),
                Value::String(s) => Some(s.as_str()),
                _ => None,
            };
            let Some(t) = text else {
                continue;
            };
            if clock_carrier {
                for sec in scan_text_sections(t) {
                    if sec.raw_id == "current_date" {
                        let span_text = &t[sec.start_byte..sec.end_byte];
                        if let Some(fact) = clock_fact(&strip_to_body(span_text)) {
                            latest = fact;
                        }
                    }
                }
            }
            if policy {
                let fact = policy_date(t);
                if !fact.is_empty() {
                    latest = fact;
                }
            }
        }
    }
    latest
}

pub fn policy_carrier(rows: &[Value]) -> Value {
    let content: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "type": "text",
                "text": row.get("_rendered").and_then(Value::as_str).unwrap_or(""),
            })
        })
        .collect();
    let context_blocks: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.get("id").cloned().unwrap_or(Value::Null),
                "hash": row.get("hash").cloned().unwrap_or(Value::Null),
                "stability": row.get("stability").cloned().unwrap_or(Value::Null),
                "lifecycle": row.get("lifecycle").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    json!({
        "role": "system",
        "_isMeta": true,
        "_contextComposer": true,
        "carrier": "system_context",
        "content": content,
        "_contextBlocks": context_blocks,
    })
}

fn insert_policy_vec(messages: &mut Vec<Value>, carrier: Value) {
    let index = messages
        .iter()
        .position(|m| {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            role != "system" && role != "developer"
        })
        .unwrap_or(messages.len());
    messages.insert(index, carrier);
}

fn verified_spans(message: &Value, block_id: &str) -> BTreeMap<usize, Vec<(usize, usize)>> {
    let mut spans = BTreeMap::new();
    let Some(obj) = message.as_object() else {
        return spans;
    };
    let is_composer = obj
        .get("_contextComposer")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_meta = obj.get("_isMeta").and_then(Value::as_bool).unwrap_or(false);
    if !is_composer || !is_meta {
        return spans;
    }
    let digests: HashSet<String> = obj
        .get("_contextBlocks")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|r| r.get("id").and_then(Value::as_str) == Some(block_id))
                .filter_map(|r| r.get("hash").and_then(Value::as_str))
                .filter(|h| !h.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let parts: Vec<&Value> = match obj.get("content") {
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(single) => vec![single],
        None => Vec::new(),
    };
    for (part_idx, part) in parts.iter().enumerate() {
        let text = match part {
            Value::Object(po) if po.get("type").and_then(Value::as_str) == Some("text") => {
                po.get("text").and_then(Value::as_str)
            }
            Value::String(s) => Some(s.as_str()),
            _ => None,
        };
        let Some(t) = text else {
            continue;
        };
        let matches: Vec<(usize, usize)> = scan_text_sections(t)
            .into_iter()
            .filter(|s| s.raw_id == block_id && digests.contains(&s.content_hash))
            .map(|s| (s.start_byte, s.end_byte))
            .collect();
        if !matches.is_empty() {
            spans.insert(part_idx, matches);
        }
    }
    spans
}

fn migrate_policy_block(messages: &mut Vec<Value>, block_id: &str) {
    let mut owned: BTreeMap<usize, BTreeMap<usize, Vec<(usize, usize)>>> = BTreeMap::new();
    for (idx, msg) in messages.iter().enumerate() {
        let sp = verified_spans(msg, block_id);
        if !sp.is_empty() {
            owned.insert(idx, sp);
        }
    }
    if owned.is_empty() {
        return;
    }
    let (&last_index, last_map) = owned.iter().next_back().unwrap();
    let (&last_part, last_spans) = last_map.iter().next_back().unwrap();
    let last_msg = &messages[last_index];
    let last_content = last_msg.get("content");
    let part_text = match last_content {
        Some(Value::Array(arr)) => arr
            .get(last_part)
            .and_then(|p| p.get("text").and_then(Value::as_str).or_else(|| p.as_str()))
            .unwrap_or(""),
        Some(Value::String(s)) => s.as_str(),
        _ => "",
    };
    let (start_b, end_b) = *last_spans.last().unwrap();
    let rendered = part_text[start_b..end_b].to_string();

    let policy_end = messages
        .iter()
        .position(|m| {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            role != "system" && role != "developer"
        })
        .unwrap_or(messages.len());

    let content_matches_exact = match last_content {
        Some(Value::String(s)) => s == &rendered,
        Some(Value::Array(arr)) if arr.len() == 1 => {
            arr[0] == json!({ "type": "text", "text": rendered })
        }
        _ => false,
    };
    if owned.len() == 1
        && last_index < policy_end
        && last_msg.get("role").and_then(Value::as_str) == Some("system")
        && content_matches_exact
    {
        return;
    }

    let mut normalized = Vec::with_capacity(messages.len() + 1);
    for (idx, msg) in messages.iter().enumerate() {
        let Some(part_spans) = owned.get(&idx) else {
            normalized.push(msg.clone());
            continue;
        };
        let Some(obj) = msg.as_object() else {
            normalized.push(msg.clone());
            continue;
        };
        let content = obj.get("content");
        let is_list = matches!(content, Some(Value::Array(_)));
        let parts: Vec<&Value> = match content {
            Some(Value::Array(arr)) => arr.iter().collect(),
            Some(single) => vec![single],
            None => Vec::new(),
        };
        let mut kept: Vec<Value> = Vec::new();
        for (pidx, part) in parts.iter().enumerate() {
            let Some(matches) = part_spans.get(&pidx) else {
                kept.push((*part).clone());
                continue;
            };
            let orig_text = match part {
                Value::Object(po) => po.get("text").and_then(Value::as_str).unwrap_or(""),
                Value::String(s) => s.as_str(),
                _ => "",
            };
            let mut text = orig_text.to_string();
            for &(s, e) in matches.iter().rev() {
                text.replace_range(s..e, "");
            }
            if !text.is_empty() {
                if let Value::Object(po) = part {
                    let mut np = po.clone();
                    np.insert("text".into(), Value::String(text));
                    kept.push(Value::Object(np));
                } else {
                    kept.push(Value::String(text));
                }
            }
        }
        if !kept.is_empty() {
            let mut nm = obj.clone();
            let new_content = if is_list {
                Value::Array(kept)
            } else {
                Value::String(
                    kept.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(""),
                )
            };
            nm.insert("content".into(), new_content);
            let new_blocks: Vec<Value> = obj
                .get("_contextBlocks")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter(|r| {
                            !r.is_object() || r.get("id").and_then(Value::as_str) != Some(block_id)
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            nm.insert("_contextBlocks".into(), Value::Array(new_blocks));
            normalized.push(Value::Object(nm));
        }
    }

    if let Some(spec) = lookup_block_spec(block_id) {
        let hash = block_content_hash(block_id, &strip_to_body(&rendered));
        let carrier = policy_carrier(&[json!({
            "id": block_id,
            "hash": hash,
            "stability": spec.stability,
            "lifecycle": spec.lifecycle,
            "_rendered": rendered,
        })]);
        insert_policy_vec(&mut normalized, carrier);
    }
    *messages = normalized;
}

pub fn migrate_policy_prefix(messages: &[Value]) -> Vec<Value> {
    let mut out = messages.to_vec();
    for block_id in MIGRATABLE_POLICY_IDS {
        migrate_policy_block(&mut out, block_id);
    }
    out
}

pub fn compact_context_snapshots(messages: &[Value]) -> Vec<Value> {
    let mut witnesses: Vec<Vec<String>> = Vec::with_capacity(messages.len());
    let mut latest: HashMap<String, (usize, bool)> = HashMap::new();

    for (idx, msg) in messages.iter().enumerate() {
        let Some(obj) = msg.as_object() else {
            witnesses.push(Vec::new());
            continue;
        };
        let is_user = obj.get("role").and_then(Value::as_str) == Some("user");
        let is_composer = obj
            .get("_contextComposer")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_steer = obj
            .get("_containsHumanSteer")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(Value::Array(rows)) = obj.get("_contextBlocks") else {
            witnesses.push(Vec::new());
            continue;
        };
        if !is_user || !is_composer || has_steer {
            witnesses.push(Vec::new());
            continue;
        }
        let text_only = match obj.get("content") {
            Some(Value::String(_)) => true,
            Some(Value::Array(parts)) if !parts.is_empty() => parts.iter().all(|part| {
                part.as_object().is_some_and(|po| {
                    po.get("type").and_then(Value::as_str) == Some("text")
                        && po.get("text").is_some_and(Value::is_string)
                })
            }),
            _ => false,
        };
        let actual = if text_only {
            managed_block_hashes(std::slice::from_ref(msg))
        } else {
            serde_json::Map::new()
        };
        let mut valid_map: BTreeMap<String, bool> = BTreeMap::new();
        let mut order: Vec<String> = Vec::new();
        for row in rows {
            let Some(ro) = row.as_object() else {
                continue;
            };
            let Some(key) = ro.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(spec) = lookup_block_spec(key) else {
                continue;
            };
            if spec.lane != "block" || spec.placement == "system" {
                continue;
            }
            let actual_hash = actual.get(key).and_then(Value::as_str);
            let row_hash = ro.get("hash").and_then(Value::as_str);
            let verified = actual_hash.is_some_and(|h| !h.is_empty() && Some(h) == row_hash);
            let entry_val = if valid_map.contains_key(key) {
                false
            } else {
                order.push(key.to_string());
                verified
            };
            valid_map.insert(key.to_string(), entry_val);
            latest.insert(key.to_string(), (idx, entry_val));
        }
        let editable = !valid_map.is_empty()
            && valid_map.len() == rows.len()
            && valid_map.values().all(|&v| v);
        witnesses.push(if editable { order } else { Vec::new() });
    }

    let mut result = Vec::with_capacity(messages.len());
    for (idx, (msg, valid_keys)) in messages.iter().zip(witnesses.iter()).enumerate() {
        let mut cur: Option<Value> = Some(msg.clone());
        for key in valid_keys {
            if let Some(&(newest, verified)) = latest.get(key) {
                if verified && newest > idx {
                    if let Some(m) = cur {
                        cur = remove_managed_section(&m, key);
                    }
                    if cur.is_none() {
                        break;
                    }
                }
            }
        }
        if let Some(m) = cur {
            result.push(m);
        }
    }
    result
}

pub fn dispatch_clock_policy_compact(op: &str, payload: &Value) -> Result<Value, RpcError> {
    let msgs = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    match op {
        "context.visible_clock_date" => Ok(Value::String(visible_clock_date(msgs))),
        "context.policy_carrier" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(policy_carrier(rows))
        }
        "context.migrate_policy_prefix" => Ok(Value::Array(migrate_policy_prefix(msgs))),
        "context.compact_context_snapshots" => Ok(Value::Array(compact_context_snapshots(msgs))),
        "context.managed_block_hashes" => Ok(Value::Object(managed_block_hashes(msgs))),
        _ => Err(RpcError::value(format!(
            "unknown clock/policy/compact op: {op}"
        ))),
    }
}
