//! Pure-Rust envelope-agnostic wire fingerprinting and diffing engine.
//!
//! Direct port of `lib/tasks_pkg/wire_fingerprint.py` and
//! `lib/tasks_pkg/wire_fingerprint_diff.py`. Includes a pure-Rust RFC 1321 MD5
//! implementation (`#![forbid(unsafe_code)]`) for exact parity with Python
//! `md5(...).hexdigest()[:16]`.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};
use crate::request_inspector::canonical_json;

/// Pure-Rust RFC 1321 MD5 returning lowercase 16-char hex prefix.
pub fn md5_hex16(input: &str) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let bytes = input.as_bytes();
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(bytes.len() + 72);
    msg.extend_from_slice(bytes);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f_acc = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f_acc.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    hex::encode(out)
}

/// Deterministic 64-bit signed hash for wire field / message fingerprints.
fn stable_hash_i64(bytes: &[u8]) -> i64 {
    let digest = Sha256::digest(bytes);
    i64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn val_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => value_to_py_str(other),
    }
}

fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_u64().map(|u| u != 0))
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Python-style spaced JSON (`json.dumps(..., ensure_ascii=False, sort_keys=...)`).
fn write_py_json(val: &Value, sort_keys: bool, compact: bool, out: &mut String) {
    let item_sep = if compact { "," } else { ", " };
    let kv_sep = if compact { ":" } else { ": " };
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push_str(item_sep);
                }
                write_py_json(item, sort_keys, compact, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if sort_keys {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (idx, key) in keys.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    out.push_str(
                        &serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()),
                    );
                    out.push_str(kv_sep);
                    write_py_json(&map[*key], sort_keys, compact, out);
                }
            } else {
                for (idx, (key, value)) in map.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    out.push_str(
                        &serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()),
                    );
                    out.push_str(kv_sep);
                    write_py_json(value, sort_keys, compact, out);
                }
            }
            out.push('}');
        }
    }
}

fn py_json_dumps(val: &Value, sort_keys: bool, compact: bool) -> String {
    let mut out = String::new();
    write_py_json(val, sort_keys, compact, &mut out);
    out
}

pub fn strip_cache_control(obj: &Value) -> Value {
    match obj {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if k != "cache_control" {
                    out.insert(k.clone(), strip_cache_control(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(strip_cache_control).collect()),
        other => other.clone(),
    }
}

pub fn canon_args(raw: &Value) -> String {
    match raw {
        Value::Object(_) | Value::Array(_) => canonical_json(raw),
        Value::Null => "{}".to_string(),
        Value::String(s) => {
            let target = if s.is_empty() { "{}" } else { s.as_str() };
            match serde_json::from_str::<Value>(target) {
                Ok(parsed) => canonical_json(&parsed),
                Err(_) => s.trim().to_string(),
            }
        }
        other => {
            let s = value_to_py_str(other);
            match serde_json::from_str::<Value>(&s) {
                Ok(parsed) => canonical_json(&parsed),
                Err(_) => s.trim().to_string(),
            }
        }
    }
}

pub fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Array(arr) => {
            if arr.len() == 1 {
                if let Some(first) = arr[0].as_object() {
                    let btype = first.get("type").and_then(Value::as_str);
                    if btype == Some("text")
                        || (first.contains_key("text") && !is_truthy(first.get("type")))
                    {
                        return val_str_or_empty(first.get("text"));
                    }
                }
            }
            let mut parts: Vec<String> = Vec::with_capacity(arr.len());
            for block in arr {
                let Some(obj) = block.as_object() else {
                    parts.push(value_to_py_str(block));
                    continue;
                };
                let btype = obj.get("type").and_then(Value::as_str);
                if matches!(btype, Some("text" | "input_text" | "output_text"))
                    || (obj.contains_key("text") && !is_truthy(obj.get("type")))
                {
                    parts.push(format!("\x02text\x03{}", val_str_or_empty(obj.get("text"))));
                } else if btype == Some("image_url") {
                    let url = obj
                        .get("image_url")
                        .and_then(|v| v.get("url"))
                        .map(|v| val_str_or_empty(Some(v)))
                        .unwrap_or_default();
                    parts.push(format!("\x02img\x03{}", md5_hex16(&url)));
                } else if btype == Some("image") {
                    let src = obj.get("source");
                    let ident = src
                        .and_then(|s| s.get("data"))
                        .filter(|v| is_truthy(Some(v)))
                        .or_else(|| {
                            src.and_then(|s| s.get("url"))
                                .filter(|v| is_truthy(Some(v)))
                        })
                        .map(|v| val_str_or_empty(Some(v)))
                        .unwrap_or_default();
                    parts.push(format!("\x02img\x03{}", md5_hex16(&ident)));
                } else if btype == Some("tool_result") {
                    let tid = val_str_or_empty(obj.get("tool_use_id"));
                    let inner = obj.get("content").unwrap_or(&Value::Null);
                    parts.push(format!("\x02toolresult\x03{tid}\x03{}", text_of(inner)));
                } else if btype == Some("tool_use") {
                    let id = val_str_or_empty(obj.get("id"));
                    let name = val_str_or_empty(obj.get("name"));
                    let input = obj.get("input").unwrap_or(&Value::Null);
                    parts.push(format!(
                        "\x02tooluse\x03{id}\x03{name}\x03{}",
                        canon_args(input)
                    ));
                } else if btype == Some("thinking") {
                    let th = val_str_or_empty(obj.get("thinking"));
                    let sig = val_str_or_empty(obj.get("signature"));
                    parts.push(format!("\x02think\x03{th}\x03{sig}"));
                } else {
                    let bt_str = value_to_py_str(obj.get("type").unwrap_or(&Value::Null));
                    let mut filtered = Map::new();
                    for (k, v) in obj {
                        if k != "cache_control" {
                            filtered.insert(k.clone(), v.clone());
                        }
                    }
                    parts.push(format!(
                        "\x02{bt_str}\x03{}",
                        py_json_dumps(&Value::Object(filtered), true, false)
                    ));
                }
            }
            parts.join("\x01")
        }
        other => value_to_py_str(other),
    }
}

pub fn tool_id_token(tool_id: Option<&Value>) -> String {
    let s = val_str_or_empty(tool_id);
    let chars: Vec<char> = s.chars().collect();
    if chars.len() > 12 {
        chars[chars.len() - 12..].iter().collect()
    } else {
        s
    }
}

fn canonical_field_alignment_key(role: &str, fields: &Map<String, Value>) -> String {
    let mut keys: Vec<&String> = fields.keys().collect();
    keys.sort();
    let mut buf = String::new();
    for k in keys {
        buf.push_str(k);
        buf.push('\x03');
        buf.push_str(&fields[k].to_string());
        buf.push('\x01');
    }
    let digest = stable_hash_i64(buf.as_bytes()) as u64;
    format!("{role}:{digest:016x}")
}

pub fn canonical_key(entry: &Value) -> String {
    let role = entry.get("role").and_then(Value::as_str).unwrap_or("");
    let empty = Map::new();
    let fields = entry
        .get("fields")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let brief = entry.get("brief").and_then(Value::as_str).unwrap_or("");
    if brief.contains("tool_result(") || brief.contains("tool_call(") || brief.contains("tool_use(")
    {
        return brief.to_string();
    }
    canonical_field_alignment_key(role, fields)
}

type CanonicalMessageTuple = (
    Map<String, Value>,
    Option<String>,
    Option<Vec<(String, i64)>>,
);

fn canonical_fields_and_tool_key(msg: &Map<String, Value>) -> CanonicalMessageTuple {
    let item_type = msg.get("type").and_then(Value::as_str).unwrap_or("");
    if item_type == "function_call" {
        let cid = val_str_or_empty(
            msg.get("call_id")
                .filter(|v| is_truthy(Some(v)))
                .or_else(|| msg.get("id")),
        );
        let name = val_str_or_empty(msg.get("name"));
        let args = canon_args(msg.get("arguments").unwrap_or(&Value::Null));
        let spec = format!("{cid}\x03{name}\x03{args}");
        let mut fields = Map::new();
        fields.insert(
            "role".to_string(),
            Value::from(stable_hash_i64(b"assistant")),
        );
        fields.insert(
            "tool_calls".to_string(),
            Value::from(stable_hash_i64(spec.as_bytes())),
        );
        let display_name = if name.is_empty() { "?" } else { name.as_str() };
        return (
            fields,
            Some(format!("assistant/tool_call({display_name})")),
            None,
        );
    }
    if item_type == "function_call_output" {
        let output = msg.get("output").unwrap_or(&Value::Null);
        let output_text = match output {
            Value::String(s) => s.clone(),
            other => text_of(other),
        };
        let cid = val_str_or_empty(msg.get("call_id"));
        let spec = format!("{cid}\x03{output_text}");
        let mut fields = Map::new();
        fields.insert(
            "role".to_string(),
            Value::from(stable_hash_i64(b"toolresult")),
        );
        fields.insert(
            "tool_result".to_string(),
            Value::from(stable_hash_i64(spec.as_bytes())),
        );
        let key = format!("tool_result({})", tool_id_token(msg.get("call_id")));
        return (fields, Some(key), None);
    }
    if item_type == "reasoning" || item_type == "compaction" {
        let stripped = strip_cache_control(&Value::Object(msg.clone()));
        let opaque = py_json_dumps(&stripped, true, false);
        let mut fields = Map::new();
        fields.insert(
            "role".to_string(),
            Value::from(stable_hash_i64(item_type.as_bytes())),
        );
        fields.insert(
            item_type.to_string(),
            Value::from(stable_hash_i64(opaque.as_bytes())),
        );
        return (fields, None, None);
    }

    let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
    let content = msg.get("content").unwrap_or(&Value::Null);

    let mut tr_specs: Option<Vec<String>> = None;
    let mut tool_key: Option<String> = None;
    let mut result_blocks: Option<Vec<(String, i64)>> = None;

    if role == "tool" {
        let result_text = match content {
            Value::String(s) => s.clone(),
            other => text_of(other),
        };
        let tcid = val_str_or_empty(msg.get("tool_call_id"));
        tr_specs = Some(vec![format!("{tcid}\x03{result_text}")]);
        tool_key = Some(format!(
            "tool_result({})",
            tool_id_token(msg.get("tool_call_id"))
        ));
    } else if role == "user" {
        if let Some(arr) = content.as_array() {
            if let Some(first) = arr.first().and_then(Value::as_object) {
                if first.get("type").and_then(Value::as_str) == Some("tool_result") {
                    let mut specs = Vec::new();
                    let mut rkeys = Vec::new();
                    for blk in arr {
                        if let Some(bobj) = blk.as_object() {
                            if bobj.get("type").and_then(Value::as_str) == Some("tool_result") {
                                let inner = bobj.get("content").unwrap_or(&Value::Null);
                                let inner_text = match inner {
                                    Value::String(s) => s.clone(),
                                    other => text_of(other),
                                };
                                let tuid = val_str_or_empty(bobj.get("tool_use_id"));
                                specs.push(format!("{tuid}\x03{inner_text}"));
                                rkeys.push(format!(
                                    "tool_result({})",
                                    tool_id_token(bobj.get("tool_use_id"))
                                ));
                            }
                        }
                    }
                    tool_key = rkeys.first().cloned();
                    if specs.len() > 1 {
                        result_blocks = Some(
                            rkeys
                                .into_iter()
                                .zip(specs.iter().map(|s| stable_hash_i64(s.as_bytes())))
                                .collect(),
                        );
                    }
                    tr_specs = Some(specs);
                }
            }
        }
    }

    if let Some(specs) = tr_specs {
        let mut fields = Map::new();
        fields.insert(
            "role".to_string(),
            Value::from(stable_hash_i64(b"toolresult")),
        );
        fields.insert(
            "tool_result".to_string(),
            Value::from(stable_hash_i64(specs.join("\x01").as_bytes())),
        );
        return (fields, tool_key, result_blocks);
    }

    let mut fields = Map::new();
    fields.insert(
        "role".to_string(),
        Value::from(stable_hash_i64(role.as_bytes())),
    );

    let mut think_text = val_str_or_empty(msg.get("reasoning_content"));
    let mut think_sig = val_str_or_empty(msg.get("thinking_signature"));
    let mut tool_specs: Vec<String> = Vec::new();

    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
        if let Some(first) = tcs.first().and_then(Value::as_object) {
            let fname = first
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("?");
            let display_role = if role.is_empty() { "?" } else { role };
            tool_key = Some(format!("{display_role}/tool_call({fname})"));
        }
        for tc in tcs {
            if let Some(tc_obj) = tc.as_object() {
                let id = val_str_or_empty(tc_obj.get("id"));
                let fn_obj = tc_obj.get("function").and_then(Value::as_object);
                let name = fn_obj
                    .and_then(|f| f.get("name"))
                    .map(|v| val_str_or_empty(Some(v)))
                    .unwrap_or_default();
                let args = fn_obj
                    .and_then(|f| f.get("arguments"))
                    .map(canon_args)
                    .unwrap_or_else(|| "{}".to_string());
                tool_specs.push(format!("{id}\x03{name}\x03{args}"));
            }
        }
    }

    let txt = if let Some(arr) = content.as_array() {
        let mut text_parts: Vec<String> = Vec::new();
        for block in arr {
            let Some(bobj) = block.as_object() else {
                let bt = value_to_py_str(block);
                if !bt.is_empty() {
                    text_parts.push(bt);
                }
                continue;
            };
            let btype = bobj.get("type").and_then(Value::as_str);
            if btype == Some("thinking") {
                if think_text.is_empty() {
                    think_text = val_str_or_empty(bobj.get("thinking"));
                }
                if think_sig.is_empty() {
                    think_sig = val_str_or_empty(bobj.get("signature"));
                }
            } else if btype == Some("tool_use") {
                let id = val_str_or_empty(bobj.get("id"));
                let name = val_str_or_empty(bobj.get("name"));
                let input = canon_args(bobj.get("input").unwrap_or(&Value::Null));
                tool_specs.push(format!("{id}\x03{name}\x03{input}"));
            } else {
                let block_text = if btype == Some("text")
                    || (bobj.contains_key("text") && !is_truthy(bobj.get("type")))
                {
                    val_str_or_empty(bobj.get("text"))
                } else if matches!(btype, Some("input_text" | "output_text")) {
                    format!("\x02text\x03{}", val_str_or_empty(bobj.get("text")))
                } else {
                    text_of(&Value::Array(vec![block.clone()]))
                };
                if !block_text.is_empty() {
                    text_parts.push(block_text);
                }
            }
        }
        text_parts.join("\x01")
    } else if let Value::String(s) = content {
        s.clone()
    } else {
        text_of(content)
    };

    if !txt.is_empty() {
        fields.insert(
            "content".to_string(),
            Value::from(stable_hash_i64(txt.as_bytes())),
        );
    }
    if !tool_specs.is_empty() {
        fields.insert(
            "tool_calls".to_string(),
            Value::from(stable_hash_i64(tool_specs.join("\x01").as_bytes())),
        );
    }
    if !think_text.is_empty() || !think_sig.is_empty() {
        let th = format!("{think_text}\x03{think_sig}");
        fields.insert(
            "thinking".to_string(),
            Value::from(stable_hash_i64(th.as_bytes())),
        );
    }

    (fields, tool_key, None)
}

pub fn canonical_message_entry(msg: &Map<String, Value>) -> Value {
    let (fields, key_opt, result_blocks) = canonical_fields_and_tool_key(msg);
    let key = key_opt.unwrap_or_else(|| {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        canonical_field_alignment_key(role, &fields)
    });
    let mut entry = Map::new();
    entry.insert("key".to_string(), Value::String(key));
    entry.insert("fields".to_string(), Value::Object(fields));
    if let Some(blocks) = result_blocks {
        entry.insert(
            "blocks".to_string(),
            Value::Array(blocks.into_iter().map(|(k, h)| json!([k, h])).collect()),
        );
    }
    Value::Object(entry)
}

pub fn canonical_messages(messages: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len());
    for msg in messages {
        if let Some(obj) = msg.as_object() {
            out.push(canonical_message_entry(obj));
        }
    }
    out
}

fn wire_message_and_field_byte_entries(msg: &Map<String, Value>, key: &str) -> (Value, Value) {
    let stripped = strip_cache_control(&Value::Object(msg.clone()));
    let clean = stripped.as_object().unwrap_or(msg);
    let mut field_hashes = Map::new();
    let mut serialized_parts: Vec<String> = Vec::with_capacity(clean.len() * 4 + 2);
    serialized_parts.push("{".to_string());
    let mut order_key = String::new();
    for (idx, (field, value)) in clean.iter().enumerate() {
        let raw_val = py_json_dumps(value, false, true);
        field_hashes.insert(
            field.clone(),
            Value::from(stable_hash_i64(raw_val.as_bytes())),
        );
        if idx > 0 {
            serialized_parts.push(",".to_string());
            order_key.push('\x01');
        }
        order_key.push_str(field);
        serialized_parts.push(serde_json::to_string(field).unwrap_or_else(|_| "\"\"".to_string()));
        serialized_parts.push(":".to_string());
        serialized_parts.push(raw_val);
    }
    serialized_parts.push("}".to_string());
    field_hashes.insert(
        "__order__".to_string(),
        Value::from(stable_hash_i64(order_key.as_bytes())),
    );
    let raw_message = serialized_parts.concat();
    (
        json!({"key": key, "h": stable_hash_i64(raw_message.as_bytes())}),
        json!({"key": key, "fields": Value::Object(field_hashes)}),
    )
}

pub fn capture_wire_message_evidence(messages: &[Value]) -> Value {
    let mut canonical = Vec::with_capacity(messages.len());
    let mut message_bytes = Vec::with_capacity(messages.len());
    let mut field_bytes = Vec::with_capacity(messages.len());
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let centry = canonical_message_entry(obj);
        let key = centry
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let (m_entry, f_entry) = wire_message_and_field_byte_entries(obj, &key);
        canonical.push(centry);
        message_bytes.push(m_entry);
        field_bytes.push(f_entry);
    }
    json!({
        "canonical": canonical,
        "message_bytes": message_bytes,
        "field_bytes": field_bytes,
    })
}

pub fn system_fingerprint(system: &Value, tools: &Value) -> Value {
    let sys_text = match system {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(_) => text_of(system),
        other => value_to_py_str(other),
    };
    let mut tool_specs: Vec<String> = Vec::new();
    if let Some(arr) = tools.as_array() {
        for t in arr {
            let Some(tobj) = t.as_object() else {
                continue;
            };
            let fn_obj = tobj
                .get("function")
                .and_then(Value::as_object)
                .unwrap_or(tobj);
            let name = val_str_or_empty(fn_obj.get("name"));
            let desc = val_str_or_empty(fn_obj.get("description"));
            let params = fn_obj.get("parameters").unwrap_or(&Value::Null);
            let pj = py_json_dumps(params, true, false);
            tool_specs.push(format!("{name}\x03{desc}\x03{pj}"));
        }
    }
    json!({
        "system": md5_hex16(&sys_text),
        "tools": md5_hex16(&tool_specs.join("\x01")),
    })
}

pub fn marker_signature(body: &Value) -> Value {
    let mut count = 0i64;
    let mut msg_list: Vec<Value> = Vec::new();
    let mut sys_count = 0i64;
    let mut tools_count = 0i64;
    let mut ttls: Vec<(String, String)> = Vec::new();
    let mut msg_blocks: Vec<i64> = Vec::new();
    let mut body_msg_blocks: Vec<i64> = Vec::new();

    let Some(bobj) = body.as_object() else {
        return json!({
            "count": 0, "msg": [], "sys": 0, "tools": 0,
            "ttls": [], "msg_blocks": [], "body_msg_blocks": [],
        });
    };

    let messages = bobj
        .get("messages")
        .filter(|v| is_truthy(Some(v)))
        .or_else(|| bobj.get("input"))
        .and_then(Value::as_array);

    let mut cum_blocks = 0i64;
    if let Some(msgs) = messages {
        for msg in msgs {
            let Some(mobj) = msg.as_object() else {
                cum_blocks += 1;
                continue;
            };
            let content = mobj.get("content");
            let mut blocks_here = match content {
                Some(Value::Array(a)) => a.len() as i64,
                Some(v) if is_truthy(Some(v)) => 1,
                _ => 0,
            };
            if let Some(tcs) = mobj.get("tool_calls").and_then(Value::as_array) {
                blocks_here += tcs.len() as i64;
            }
            blocks_here = blocks_here.max(1);
            let Some(content_arr) = content.and_then(Value::as_array) else {
                cum_blocks += blocks_here;
                continue;
            };
            let marked: Vec<usize> = content_arr
                .iter()
                .enumerate()
                .filter_map(|(bi, b)| {
                    let bo = b.as_object()?;
                    if is_truthy(bo.get("cache_control"))
                        || is_truthy(bo.get("prompt_cache_breakpoint"))
                    {
                        Some(bi)
                    } else {
                        None
                    }
                })
                .collect();
            if !marked.is_empty() {
                let key = canonical_message_entry(mobj)
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let role = mobj.get("role").and_then(Value::as_str).unwrap_or("");
                let is_head = role == "system" || role == "developer";
                for bi in marked {
                    msg_list.push(json!([key, bi as i64]));
                    msg_blocks.push(cum_blocks + bi as i64);
                    if !is_head {
                        body_msg_blocks.push(cum_blocks + bi as i64);
                    }
                    count += 1;
                    if let Some(cc) = content_arr[bi]
                        .get("cache_control")
                        .and_then(Value::as_object)
                    {
                        ttls.push((format!("msg:{key}"), val_str_or_empty(cc.get("ttl"))));
                    }
                    if let Some(pcb) = content_arr[bi]
                        .get("prompt_cache_breakpoint")
                        .and_then(Value::as_object)
                    {
                        ttls.push((
                            format!("msg:{key}"),
                            format!("explicit:{}", val_str_or_empty(pcb.get("mode"))),
                        ));
                    }
                }
            }
            cum_blocks += blocks_here;
        }
    }

    if let Some(sys_arr) = bobj.get("system").and_then(Value::as_array) {
        for b in sys_arr {
            if let Some(cc) = b.get("cache_control").and_then(Value::as_object) {
                ttls.push(("sys".to_string(), val_str_or_empty(cc.get("ttl"))));
                sys_count += 1;
            }
        }
        count += sys_count;
    }

    if let Some(tools_arr) = bobj.get("tools").and_then(Value::as_array) {
        for t in tools_arr {
            if let Some(tobj) = t.as_object() {
                let fn_obj = tobj
                    .get("function")
                    .and_then(Value::as_object)
                    .unwrap_or(tobj);
                if let Some(cc) = fn_obj.get("cache_control").and_then(Value::as_object) {
                    tools_count += 1;
                    count += 1;
                    ttls.push(("tools".to_string(), val_str_or_empty(cc.get("ttl"))));
                }
            }
        }
    }

    ttls.sort_by(|a, b| a.0.cmp(&b.0));
    json!({
        "count": count,
        "msg": msg_list,
        "sys": sys_count,
        "tools": tools_count,
        "ttls": ttls.into_iter().map(|(s, t)| json!([s, t])).collect::<Vec<_>>(),
        "msg_blocks": msg_blocks,
        "body_msg_blocks": body_msg_blocks,
    })
}

pub fn markers_regressed(prev: Option<&Value>, cur: Option<&Value>) -> bool {
    let (Some(p), Some(c)) = (
        prev.and_then(Value::as_object),
        cur.and_then(Value::as_object),
    ) else {
        return false;
    };
    let g = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
    if g(c, "count") < g(p, "count") {
        return true;
    }
    if g(p, "sys") != g(c, "sys") {
        return true;
    }
    if g(p, "tools") != g(c, "tools") {
        return true;
    }
    false
}

pub fn markers_ttl_flipped(prev: Option<&Value>, cur: Option<&Value>) -> bool {
    let (Some(p), Some(c)) = (
        prev.and_then(Value::as_object),
        cur.and_then(Value::as_object),
    ) else {
        return false;
    };
    let (Some(pt), Some(ct)) = (
        p.get("ttls").and_then(Value::as_array),
        c.get("ttls").and_then(Value::as_array),
    ) else {
        return false;
    };
    let mut pm: HashMap<String, HashSet<String>> = HashMap::new();
    for pair in pt {
        if let Some(arr) = pair.as_array() {
            if arr.len() >= 2 {
                pm.entry(value_to_py_str(&arr[0]))
                    .or_default()
                    .insert(value_to_py_str(&arr[1]));
            }
        }
    }
    let mut cm: HashMap<String, HashSet<String>> = HashMap::new();
    for pair in ct {
        if let Some(arr) = pair.as_array() {
            if arr.len() >= 2 {
                cm.entry(value_to_py_str(&arr[0]))
                    .or_default()
                    .insert(value_to_py_str(&arr[1]));
            }
        }
    }
    for (slot, pvals) in &pm {
        if let Some(cvals) = cm.get(slot) {
            if pvals != cvals {
                return true;
            }
        }
    }
    false
}

pub fn mid_anchor_out_of_window(cur: Option<&Value>, lookback: i64) -> bool {
    let Some(c) = cur.and_then(Value::as_object) else {
        return false;
    };
    let blocks = c
        .get("body_msg_blocks")
        .and_then(Value::as_array)
        .or_else(|| c.get("msg_blocks").and_then(Value::as_array));
    let Some(arr) = blocks else {
        return false;
    };
    if arr.len() < 2 {
        return false;
    }
    let vals: Vec<i64> = arr.iter().filter_map(Value::as_i64).collect();
    if vals.len() < 2 {
        return false;
    }
    let min_v = *vals.iter().min().unwrap_or(&0);
    let max_v = *vals.iter().max().unwrap_or(&0);
    (max_v - min_v) > lookback
}

pub fn cache_relevant_controls(body: &Value) -> Value {
    let Some(bobj) = body.as_object() else {
        return Value::Object(Map::new());
    };
    let mut controls = Map::new();
    for &key in &["speed", "tool_choice", "thinking"] {
        if let Some(v) = bobj.get(key) {
            controls.insert(key.to_string(), v.clone());
        }
    }
    if let Some(oc) = bobj.get("output_config").and_then(Value::as_object) {
        if let Some(effort) = oc.get("effort") {
            controls.insert("effort".to_string(), effort.clone());
        }
    }
    Value::Object(controls)
}

pub fn wire_byte_region(system: &Value, tools: &Value, controls: &Value) -> Value {
    let sys_raw = match system {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => py_json_dumps(&strip_cache_control(other), false, false),
    };
    let tools_val = if is_truthy(Some(tools)) {
        tools.clone()
    } else {
        Value::Array(Vec::new())
    };
    let tools_raw = py_json_dumps(&strip_cache_control(&tools_val), false, false);
    let controls_val = if is_truthy(Some(controls)) {
        controls.clone()
    } else {
        Value::Object(Map::new())
    };
    let controls_raw = py_json_dumps(&controls_val, true, false);
    json!({
        "system": md5_hex16(&sys_raw),
        "tools": md5_hex16(&tools_raw),
        "controls": md5_hex16(&controls_raw),
    })
}

pub fn static_prefix_hash(messages: &[Value]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system" || role == "developer" {
            let txt = text_of(obj.get("content").unwrap_or(&Value::Null));
            parts.push(format!("sys\x03{txt}"));
        } else if role == "user" {
            let txt = text_of(obj.get("content").unwrap_or(&Value::Null));
            parts.push(format!("user\x03{txt}"));
            break;
        } else {
            break;
        }
    }
    md5_hex16(&parts.join("\x01"))
}

pub fn canon_beta(anthropic_beta: &Value) -> String {
    if !is_truthy(Some(anthropic_beta)) {
        return String::new();
    }
    let s = value_to_py_str(anthropic_beta);
    let mut parts: Vec<&str> = s
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    parts.sort_unstable();
    parts.join(",")
}

pub fn routing_fingerprint(
    key_hash: &Value,
    anthropic_beta: &Value,
    endpoint: &Value,
    affinity: &Value,
    affinity_scope: &Value,
) -> Value {
    let s_opt = |v: &Value| {
        if v.is_null() {
            String::new()
        } else {
            value_to_py_str(v)
        }
    };
    json!({
        "key": s_opt(key_hash),
        "beta": canon_beta(anthropic_beta),
        "endpoint": s_opt(endpoint),
        "affinity": s_opt(affinity),
        "affinity_scope": s_opt(affinity_scope),
    })
}

// ── wire_fingerprint_diff.py ──

fn result_blocks(entry: &Value, key: &str) -> Vec<(String, Value)> {
    if let Some(blocks) = entry.get("blocks").and_then(Value::as_array) {
        return blocks
            .iter()
            .filter_map(|item| {
                let arr = item.as_array()?;
                Some((
                    val_str_or_empty(arr.first()),
                    arr.get(1).cloned().unwrap_or(Value::Null),
                ))
            })
            .collect();
    }
    if let Some(fields) = entry.get("fields").and_then(Value::as_object) {
        if let Some(tr) = fields.get("tool_result") {
            let ek = entry
                .get("key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(key);
            return vec![(ek.to_string(), tr.clone())];
        }
    }
    Vec::new()
}

fn changed_result_keys(old: &Value, new: &Value, key: &str) -> Vec<String> {
    let old_has = old.as_object().is_some_and(|m| m.contains_key("blocks"));
    let new_has = new.as_object().is_some_and(|m| m.contains_key("blocks"));
    if !old_has && !new_has {
        return vec![key.to_string()];
    }
    let old_blocks = result_blocks(old, key);
    let new_blocks = result_blocks(new, key);
    let mut changed: Vec<String> = Vec::new();
    let max_len = old_blocks.len().max(new_blocks.len());
    for idx in 0..max_len {
        let before = old_blocks.get(idx);
        let after = new_blocks.get(idx);
        if before != after {
            let rk = after
                .or(before)
                .map(|(k, _)| k.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(key)
                .to_string();
            if !changed.contains(&rk) {
                changed.push(rk);
            }
        }
    }
    if changed.is_empty() {
        vec![key.to_string()]
    } else {
        changed
    }
}

pub fn diff_canonical(old: &[Value], new: &[Value], max_report: i64) -> Vec<String> {
    let mut changes: Vec<String> = Vec::new();
    let n = old.len().min(new.len());
    let empty_obj = Map::new();
    for i in 0..n {
        let o = if old[i].is_object() {
            &old[i]
        } else {
            &Value::Null
        };
        let nw = if new[i].is_object() {
            &new[i]
        } else {
            &Value::Null
        };
        let of = o
            .get("fields")
            .and_then(Value::as_object)
            .unwrap_or(&empty_obj);
        let nf = nw
            .get("fields")
            .and_then(Value::as_object)
            .unwrap_or(&empty_obj);
        if of == nf {
            continue;
        }
        let key = nw
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                o.get("key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .map(String::from)
            .unwrap_or_else(|| format!("[{i}]"));
        let mut all_fields: BTreeSet<&String> = BTreeSet::new();
        for k in of.keys() {
            all_fields.insert(k);
        }
        for k in nf.keys() {
            all_fields.insert(k);
        }
        for field in all_fields {
            let ov = of.get(field).unwrap_or(&Value::Null);
            let nv = nf.get(field).unwrap_or(&Value::Null);
            if ov != nv {
                let culprit_keys = if field == "tool_result" {
                    changed_result_keys(o, nw, &key)
                } else {
                    vec![key.clone()]
                };
                for ck in culprit_keys {
                    changes.push(format!("{ck}.{field}"));
                    if (changes.len() as i64) >= max_report {
                        changes.push("…".to_string());
                        return changes;
                    }
                }
            }
        }
    }
    if old.len() != new.len() {
        changes.push(format!("len {}\u{2192}{}", old.len(), new.len()));
    }
    changes
}

pub fn first_changed_index(old: &[Value], new: &[Value]) -> i64 {
    let n = old.len().min(new.len());
    let empty_obj = Map::new();
    for i in 0..n {
        let of = old[i]
            .get("fields")
            .and_then(Value::as_object)
            .unwrap_or(&empty_obj);
        let nf = new[i]
            .get("fields")
            .and_then(Value::as_object)
            .unwrap_or(&empty_obj);
        if of != nf {
            return i as i64;
        }
    }
    -1
}

pub fn first_changed_byte_index(old: &[Value], new: &[Value]) -> i64 {
    let n = old.len().min(new.len());
    for i in 0..n {
        let oh = old[i].get("h").unwrap_or(&Value::Null);
        let nh = new[i].get("h").unwrap_or(&Value::Null);
        if oh != nh {
            return i as i64;
        }
    }
    -1
}

pub fn diff_byte_prefix(old: &[Value], new: &[Value], max_report: i64) -> Vec<String> {
    let mut changes: Vec<String> = Vec::new();
    let n = old.len().min(new.len());
    for i in 0..n {
        let oh = old[i].get("h").unwrap_or(&Value::Null);
        let nh = new[i].get("h").unwrap_or(&Value::Null);
        if oh != nh {
            let key = new[i]
                .get("key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    old[i]
                        .get("key")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .map(String::from)
                .unwrap_or_else(|| format!("[{i}]"));
            changes.push(format!("<bytes>{key}"));
            if (changes.len() as i64) >= max_report {
                changes.push("…".to_string());
                return changes;
            }
        }
    }
    if old.len() != new.len() {
        changes.push(format!("byte-len {}\u{2192}{}", old.len(), new.len()));
    }
    changes
}

pub fn diff_byte_field_prefix(old: &[Value], new: &[Value], max_report: i64) -> Vec<String> {
    let mut changes: Vec<String> = Vec::new();
    let n = old.len().min(new.len());
    let empty_obj = Map::new();
    for i in 0..n {
        let of = old[i]
            .get("fields")
            .and_then(Value::as_object)
            .unwrap_or(&empty_obj);
        let nf = new[i]
            .get("fields")
            .and_then(Value::as_object)
            .unwrap_or(&empty_obj);
        if of == nf {
            continue;
        }
        let key = new[i]
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                old[i]
                    .get("key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .map(String::from)
            .unwrap_or_else(|| format!("[{i}]"));
        let mut all_fields: BTreeSet<&String> = BTreeSet::new();
        for k in of.keys() {
            all_fields.insert(k);
        }
        for k in nf.keys() {
            all_fields.insert(k);
        }
        for field in all_fields {
            let ov = of.get(field).unwrap_or(&Value::Null);
            let nv = nf.get(field).unwrap_or(&Value::Null);
            if ov != nv {
                changes.push(format!("<bytes>{key}{{{field}}}"));
                if (changes.len() as i64) >= max_report {
                    changes.push("…".to_string());
                    return changes;
                }
            }
        }
    }
    if old.len() != new.len() {
        changes.push(format!("byte-field-len {}\u{2192}{}", old.len(), new.len()));
    }
    changes
}

pub fn diff_byte_region(old: Option<&Value>, new: Option<&Value>) -> Vec<String> {
    let (Some(o), Some(n)) = (
        old.and_then(Value::as_object),
        new.and_then(Value::as_object),
    ) else {
        return Vec::new();
    };
    if o.is_empty() || n.is_empty() {
        return Vec::new();
    }
    let mut changes = Vec::new();
    for &fld in &["system", "tools"] {
        if o.get(fld).unwrap_or(&Value::Null) != n.get(fld).unwrap_or(&Value::Null) {
            changes.push(format!("<bytes>{fld}"));
        }
    }
    if o.contains_key("controls")
        && n.contains_key("controls")
        && o.get("controls") != n.get("controls")
    {
        changes.push("<bytes>controls".to_string());
    }
    changes
}

pub fn diff_routing(old: Option<&Value>, new: Option<&Value>) -> Vec<String> {
    let (Some(o), Some(n)) = (
        old.and_then(Value::as_object),
        new.and_then(Value::as_object),
    ) else {
        return Vec::new();
    };
    if o.is_empty() || n.is_empty() {
        return Vec::new();
    }
    let mut changes = Vec::new();
    for &fld in &["key", "beta", "endpoint"] {
        if o.get(fld).unwrap_or(&Value::Null) != n.get(fld).unwrap_or(&Value::Null) {
            changes.push(format!("<ns>{fld}"));
        }
    }
    let empty_s = Value::String(String::new());
    if o.get("affinity").unwrap_or(&empty_s) != n.get("affinity").unwrap_or(&empty_s) {
        changes.push("<ns>affinity".to_string());
    }
    changes
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "wire_fingerprint.md5" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(md5_hex16(text)))
        }
        "wire_fingerprint.canon_args" => {
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            Ok(Value::String(canon_args(raw)))
        }
        "wire_fingerprint.text_of" => {
            let content = payload.get("content").unwrap_or(&Value::Null);
            Ok(Value::String(text_of(content)))
        }
        "wire_fingerprint.tool_id_token" => {
            Ok(Value::String(tool_id_token(payload.get("tool_id"))))
        }
        "wire_fingerprint.canonical_key" => {
            let empty = Value::Object(Map::new());
            Ok(Value::String(canonical_key(
                payload.get("entry").unwrap_or(&empty),
            )))
        }
        "wire_fingerprint.canonical_messages" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Array(canonical_messages(msgs)))
        }
        "wire_fingerprint.canonical_fields_and_tool_key" => {
            let empty = Map::new();
            let msg = payload
                .get("msg")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let (fields, tool_key, blocks) = canonical_fields_and_tool_key(msg);
            let blocks_val = match blocks {
                Some(b) => Value::Array(b.into_iter().map(|(k, h)| json!([k, h])).collect()),
                None => Value::Null,
            };
            let align_key = tool_key.clone().unwrap_or_else(|| {
                let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
                canonical_field_alignment_key(role, &fields)
            });
            Ok(json!({
                "fields": Value::Object(fields),
                "tool_key": tool_key,
                "align_key": align_key,
                "blocks": blocks_val,
            }))
        }
        "wire_fingerprint.capture_evidence" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(capture_wire_message_evidence(msgs))
        }
        "wire_fingerprint.system_fingerprint" => {
            let system = payload.get("system").unwrap_or(&Value::Null);
            let tools = payload.get("tools").unwrap_or(&Value::Null);
            Ok(system_fingerprint(system, tools))
        }
        "wire_fingerprint.marker_signature" => {
            let body = payload.get("body").unwrap_or(&Value::Null);
            Ok(marker_signature(body))
        }
        "wire_fingerprint.markers_regressed" => Ok(Value::Bool(markers_regressed(
            payload.get("prev"),
            payload.get("cur"),
        ))),
        "wire_fingerprint.markers_ttl_flipped" => Ok(Value::Bool(markers_ttl_flipped(
            payload.get("prev"),
            payload.get("cur"),
        ))),
        "wire_fingerprint.mid_anchor_out_of_window" => {
            let lookback = payload
                .get("lookback")
                .and_then(Value::as_i64)
                .unwrap_or(20);
            Ok(Value::Bool(mid_anchor_out_of_window(
                payload.get("cur"),
                lookback,
            )))
        }
        "wire_fingerprint.strip_cache_control" => Ok(strip_cache_control(
            payload.get("obj").unwrap_or(&Value::Null),
        )),
        "wire_fingerprint.cache_relevant_controls" => Ok(cache_relevant_controls(
            payload.get("body").unwrap_or(&Value::Null),
        )),
        "wire_fingerprint.wire_byte_region" => {
            let system = payload.get("system").unwrap_or(&Value::Null);
            let tools = payload.get("tools").unwrap_or(&Value::Null);
            let controls = payload.get("controls").unwrap_or(&Value::Null);
            Ok(wire_byte_region(system, tools, controls))
        }
        "wire_fingerprint.static_prefix_hash" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::String(static_prefix_hash(msgs)))
        }
        "wire_fingerprint.canon_beta" => Ok(Value::String(canon_beta(
            payload.get("anthropic_beta").unwrap_or(&Value::Null),
        ))),
        "wire_fingerprint.routing_fingerprint" => Ok(routing_fingerprint(
            payload.get("key_hash").unwrap_or(&Value::Null),
            payload.get("anthropic_beta").unwrap_or(&Value::Null),
            payload.get("endpoint").unwrap_or(&Value::Null),
            payload.get("affinity").unwrap_or(&Value::Null),
            payload.get("affinity_scope").unwrap_or(&Value::Null),
        )),
        "wire_fingerprint.diff_canonical" => {
            let old = payload
                .get("old")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let new = payload
                .get("new")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let max_report = payload
                .get("max_report")
                .and_then(Value::as_i64)
                .unwrap_or(8);
            Ok(Value::Array(
                diff_canonical(old, new, max_report)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }
        "wire_fingerprint.first_changed_index" => {
            let old = payload
                .get("old")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let new = payload
                .get("new")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::from(first_changed_index(old, new)))
        }
        "wire_fingerprint.first_changed_byte_index" => {
            let old = payload
                .get("old")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let new = payload
                .get("new")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::from(first_changed_byte_index(old, new)))
        }
        "wire_fingerprint.diff_byte_prefix" => {
            let old = payload
                .get("old")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let new = payload
                .get("new")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let max_report = payload
                .get("max_report")
                .and_then(Value::as_i64)
                .unwrap_or(8);
            Ok(Value::Array(
                diff_byte_prefix(old, new, max_report)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }
        "wire_fingerprint.diff_byte_field_prefix" => {
            let old = payload
                .get("old")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let new = payload
                .get("new")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let max_report = payload
                .get("max_report")
                .and_then(Value::as_i64)
                .unwrap_or(8);
            Ok(Value::Array(
                diff_byte_field_prefix(old, new, max_report)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }
        "wire_fingerprint.diff_byte_region" => Ok(Value::Array(
            diff_byte_region(payload.get("old"), payload.get("new"))
                .into_iter()
                .map(Value::String)
                .collect(),
        )),
        "wire_fingerprint.diff_routing" => Ok(Value::Array(
            diff_routing(payload.get("old"), payload.get("new"))
                .into_iter()
                .map(Value::String)
                .collect(),
        )),
        _ => Err(RpcError::value_error(format!(
            "unknown wire_fingerprint op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex16(""), "d41d8cd98f00b204");
        assert_eq!(md5_hex16("hello"), "5d41402abc4b2a76");
        assert_eq!(md5_hex16("abc"), "900150983cd24fb0");
    }

    #[test]
    fn openai_and_anthropic_envelopes_canonicalize_identically() {
        let oa = vec![
            json!({
                "role": "assistant",
                "content": "thinking out loud",
                "reasoning_content": "step 1",
                "thinking_signature": "sig1",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read_files", "arguments": "{\"b\":2,\"a\":1}"}}]
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
        ];
        let anth = vec![
            json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "step 1", "signature": "sig1"},
                    {"type": "text", "text": "thinking out loud"},
                    {"type": "tool_use", "id": "c1", "name": "read_files", "input": {"a": 1, "b": 2}}
                ]
            }),
            json!({
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "c1", "content": "ok"}]
            }),
        ];
        let c1 = canonical_messages(&oa);
        let c2 = canonical_messages(&anth);
        assert!(diff_canonical(&c1, &c2, 8).is_empty());
    }
}
