//! Write-time zero-plaintext credential redaction (aligned b-gram filter + keyed SHA-256 digest).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::hash::{Hash, Hasher};

use rustc_hash::{FxHashMap, FxHasher};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{RpcError, RpcResult};

const MIN_CREDENTIAL_CHARS: usize = 8;
const MAX_STORED_REDACTORS: usize = 1024;

fn is_url_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~')
}

fn url_quote(value: &str, space_as_plus: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for b in value.as_bytes() {
        if space_as_plus && *b == b' ' {
            out.push('+');
        } else if is_url_unreserved(*b) {
            out.push(*b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

pub fn credential_variants(value: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(3);
    let raw = value.to_owned();
    let quoted = url_quote(value, false);
    let plus = url_quote(value, true);
    out.push(raw);
    if !out.contains(&quoted) {
        out.push(quoted);
    }
    if !out.contains(&plus) {
        out.push(plus);
    }
    out
}

fn keyed_digest(key: &[u8; 32], text: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(key);
    hasher.update(b":");
    hasher.update(text.as_bytes());
    let res = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

fn gram_hash(slice: &str) -> u64 {
    let mut h = FxHasher::default();
    slice.hash(&mut h);
    h.finish()
}

fn marker(label: &str) -> String {
    format!("[redacted credential: {label}]")
}

#[derive(Clone)]
struct VariantSpec {
    char_len: usize,
    digest: [u8; 32],
    marker: String,
}

pub struct CompiledRedactor {
    pub block: usize,
    pub longest: usize,
    variants: Vec<VariantSpec>,
    grams: FxHashMap<u64, Vec<(usize, usize)>>,
    key: [u8; 32],
}

impl CompiledRedactor {
    pub fn build(labelled_values: &[(String, String)]) -> Self {
        let mut key = [0u8; 32];
        key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(Uuid::new_v4().as_bytes());

        let mut pending: Vec<(String, String)> = Vec::new();
        for (label, value) in labelled_values {
            let trimmed = value.trim();
            if trimmed.chars().count() < MIN_CREDENTIAL_CHARS {
                continue;
            }
            let m = marker(label);
            for variant in credential_variants(trimmed) {
                pending.push((variant, m.clone()));
            }
        }
        if pending.is_empty() {
            return Self {
                block: 0,
                longest: 0,
                variants: Vec::new(),
                grams: FxHashMap::default(),
                key,
            };
        }
        let min_len = pending
            .iter()
            .map(|(v, _)| v.chars().count())
            .min()
            .unwrap_or(0);
        let block = min_len.div_ceil(2);

        let mut seen: HashSet<[u8; 32]> = HashSet::new();
        let mut variants: Vec<VariantSpec> = Vec::new();
        let mut grams: FxHashMap<u64, Vec<(usize, usize)>> = FxHashMap::default();

        for (variant, mark) in pending {
            let dig = keyed_digest(&key, &variant);
            if !seen.insert(dig) {
                continue;
            }
            let char_indices: Vec<usize> = variant.char_indices().map(|(i, _)| i).collect();
            let char_len = char_indices.len();
            let index = variants.len();
            variants.push(VariantSpec {
                char_len,
                digest: dig,
                marker: mark,
            });
            for offset in 0..=(char_len - block) {
                let start_b = char_indices[offset];
                let end_b = if offset + block < char_len {
                    char_indices[offset + block]
                } else {
                    variant.len()
                };
                let gh = gram_hash(&variant[start_b..end_b]);
                grams.entry(gh).or_default().push((index, offset));
            }
        }
        let longest = variants.iter().map(|v| v.char_len).max().unwrap_or(0);
        Self {
            block,
            longest,
            variants,
            grams,
            key,
        }
    }

    pub fn variant_count(&self) -> usize {
        self.variants.len()
    }

    /// Returns non-overlapping `(start_char, end_char, marker)` sorted by start.
    pub fn matches(&self, text: &str) -> Vec<(usize, usize, String)> {
        let block = self.block;
        if block == 0 || self.variants.is_empty() {
            return Vec::new();
        }
        // Fast path for ASCII-only strings (byte offset == char offset).
        let is_ascii = text.is_ascii();
        let char_len = if is_ascii {
            text.len()
        } else {
            text.chars().count()
        };
        if char_len < 2 * block - 1 {
            return Vec::new();
        }

        let char_offsets: Vec<usize> = if is_ascii {
            Vec::new()
        } else {
            text.char_indices().map(|(i, _)| i).collect()
        };

        let slice_chars = |s: usize, e: usize| -> &str {
            if is_ascii {
                &text[s..e]
            } else {
                let sb = char_offsets[s];
                let eb = if e < char_len {
                    char_offsets[e]
                } else {
                    text.len()
                };
                &text[sb..eb]
            }
        };

        let mut found: HashSet<(usize, usize, usize)> = HashSet::new();
        let mut pos = 0usize;
        let mut start = 0usize;
        while start + block <= char_len {
            let gh = gram_hash(slice_chars(start, start + block));
            if let Some(entries) = self.grams.get(&gh) {
                for &(index, offset) in entries {
                    let spec = &self.variants[index];
                    let cand_start_isize = (pos * block) as isize - offset as isize;
                    if cand_start_isize < 0 {
                        continue;
                    }
                    let cand_start = cand_start_isize as usize;
                    if cand_start + spec.char_len > char_len {
                        continue;
                    }
                    let sub = slice_chars(cand_start, cand_start + spec.char_len);
                    if keyed_digest(&self.key, sub) == spec.digest {
                        found.insert((cand_start, spec.char_len, index));
                    }
                }
            }
            pos += 1;
            start += block;
        }
        if found.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<(usize, usize, usize)> = found.into_iter().collect();
        hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut accepted: Vec<(usize, usize, String)> = Vec::new();
        for (st, len, idx) in hits {
            let en = st + len;
            let overlaps = accepted.iter().any(|&(ts, te, _)| !(en <= ts || st >= te));
            if !overlaps {
                accepted.push((st, en, self.variants[idx].marker.clone()));
            }
        }
        accepted.sort_by_key(|a| a.0);
        accepted
    }

    pub fn redact(&self, text: &str) -> String {
        let m = self.matches(text);
        if m.is_empty() {
            return text.to_owned();
        }
        let is_ascii = text.is_ascii();
        let char_offsets: Vec<usize> = if is_ascii {
            Vec::new()
        } else {
            text.char_indices().map(|(i, _)| i).collect()
        };
        let to_byte = |ci: usize| -> usize {
            if is_ascii {
                ci
            } else if ci < char_offsets.len() {
                char_offsets[ci]
            } else {
                text.len()
            }
        };
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0usize;
        for (st, en, mark) in m {
            out.push_str(&text[to_byte(cursor)..to_byte(st)]);
            out.push_str(&mark);
            cursor = en;
        }
        out.push_str(&text[to_byte(cursor)..]);
        out
    }

    pub fn redact_stream(&self, pending: &str, chunk: &str, is_final: bool) -> (String, String) {
        let mut text = String::with_capacity(pending.len() + chunk.len());
        text.push_str(pending);
        text.push_str(chunk);
        if self.variants.is_empty() {
            return (text, String::new());
        }
        if is_final {
            return (self.redact(&text), String::new());
        }
        let char_len = text.chars().count();
        let mut cut = char_len.saturating_sub(self.longest.saturating_sub(1));
        for (st, en, _) in self.matches(&text) {
            if st < cut && cut < en {
                cut = st;
            }
        }
        let cut_byte = text
            .char_indices()
            .nth(cut)
            .map(|(b, _)| b)
            .unwrap_or(text.len());
        let safe = self.redact(&text[..cut_byte]);
        let rem = text[cut_byte..].to_owned();
        (safe, rem)
    }
}

#[derive(Default)]
pub struct RedactorStore {
    next_id: u64,
    order: VecDeque<u64>,
    map: HashMap<u64, CompiledRedactor>,
}

impl RedactorStore {
    pub fn insert(&mut self, redactor: CompiledRedactor) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.map.insert(id, redactor);
        self.order.push_back(id);
        while self.map.len() > MAX_STORED_REDACTORS {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            } else {
                break;
            }
        }
        id
    }

    pub fn get(&self, id: u64) -> Option<&CompiledRedactor> {
        self.map.get(&id)
    }
}

pub fn op_variants(payload: &Value) -> RpcResult<Value> {
    let value = payload
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::type_error("value must be a string"))?;
    Ok(json!(credential_variants(value)))
}

pub fn op_build(store: &mut RedactorStore, payload: &Value) -> RpcResult<Value> {
    let arr = payload
        .get("labelled_values")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("labelled_values must be a list"))?;
    let mut pairs = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(pair) = item.as_array() {
            if pair.len() >= 2 {
                if let (Some(label), Some(val)) = (pair[0].as_str(), pair[1].as_str()) {
                    pairs.push((label.to_owned(), val.to_owned()));
                }
            }
        }
    }
    let compiled = CompiledRedactor::build(&pairs);
    let block = compiled.block;
    let longest = compiled.longest;
    let variant_count = compiled.variant_count();
    let id = if variant_count == 0 {
        0
    } else {
        store.insert(compiled)
    };
    Ok(json!({
        "id": id,
        "block": block,
        "longest": longest,
        "variant_count": variant_count,
    }))
}

pub fn op_matches(store: &RedactorStore, payload: &Value) -> RpcResult<Value> {
    let id = payload.get("id").and_then(Value::as_u64).unwrap_or(0);
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::type_error("text must be a string"))?;
    if id == 0 {
        return Ok(json!([]));
    }
    let redactor = store
        .get(id)
        .ok_or_else(|| RpcError::runtime_error(format!("unknown redactor handle {id}")))?;
    let hits: Vec<Value> = redactor
        .matches(text)
        .into_iter()
        .map(|(s, e, m)| json!([s, e, m]))
        .collect();
    Ok(Value::Array(hits))
}

pub fn op_redact(store: &RedactorStore, payload: &Value) -> RpcResult<Value> {
    let id = payload.get("id").and_then(Value::as_u64).unwrap_or(0);
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::type_error("text must be a string"))?;
    if id == 0 {
        return Ok(Value::String(text.to_owned()));
    }
    let redactor = store
        .get(id)
        .ok_or_else(|| RpcError::runtime_error(format!("unknown redactor handle {id}")))?;
    Ok(Value::String(redactor.redact(text)))
}

pub fn op_redact_stream(store: &RedactorStore, payload: &Value) -> RpcResult<Value> {
    let id = payload.get("id").and_then(Value::as_u64).unwrap_or(0);
    let pending = payload.get("pending").and_then(Value::as_str).unwrap_or("");
    let chunk = payload.get("chunk").and_then(Value::as_str).unwrap_or("");
    let is_final = payload
        .get("final")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if id == 0 {
        return Ok(json!({
            "output": format!("{pending}{chunk}"),
            "pending": "",
        }));
    }
    let redactor = store
        .get(id)
        .ok_or_else(|| RpcError::runtime_error(format!("unknown redactor handle {id}")))?;
    let (output, rem) = redactor.redact_stream(pending, chunk, is_final);
    Ok(json!({
        "output": output,
        "pending": rem,
    }))
}

pub fn op_parse_server_config(payload: &Value) -> RpcResult<Value> {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::type_error("path must be a string"))?;
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(json!([])),
        Err(err) => {
            return Err(RpcError::runtime_error(format!(
                "config read failed: {err}"
            )))
        }
    };
    let parsed: Value = serde_json::from_str(&content)
        .map_err(|err| RpcError::value_error(format!("invalid server config json: {err}")))?;
    let Some(obj) = parsed.as_object() else {
        return Ok(json!([]));
    };
    let mut out: Vec<Value> = Vec::new();
    if let Some(providers) = obj.get("providers").and_then(Value::as_array) {
        for provider in providers {
            let Some(pobj) = provider.as_object() else {
                continue;
            };
            let is_oauth = pobj
                .get("oauth")
                .map(|v| match v {
                    Value::Bool(b) => *b,
                    Value::Null => false,
                    Value::String(s) => !s.is_empty(),
                    Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(m) => !m.is_empty(),
                })
                .unwrap_or(false);
            if is_oauth {
                continue;
            }
            let pid = pobj
                .get("id")
                .and_then(|v| match v {
                    Value::String(s) if !s.is_empty() => Some(s.as_str()),
                    _ => None,
                })
                .or_else(|| {
                    pobj.get("name").and_then(|v| match v {
                        Value::String(s) if !s.is_empty() => Some(s.as_str()),
                        _ => None,
                    })
                })
                .unwrap_or("?");
            let label = format!("provider {pid}");
            if let Some(api_key) = pobj.get("api_key").and_then(Value::as_str) {
                out.push(json!([label, api_key]));
            }
            if let Some(keys) = pobj.get("api_keys").and_then(Value::as_array) {
                for k in keys {
                    if let Some(s) = k.as_str() {
                        out.push(json!([label, s]));
                    }
                }
            }
        }
    }
    if let Some(mt) = obj.get("mt_provider").and_then(Value::as_object) {
        if let Some(api_key) = mt.get("api_key").and_then(Value::as_str) {
            out.push(json!(["provider mt_provider", api_key]));
        }
    }
    Ok(Value::Array(out))
}
