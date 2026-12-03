//! Provider wire contracts for tool-call correlation IDs
//! (`lib/llm/tool_call_ids.py`).

use std::collections::{HashMap, HashSet};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const MISTRAL_TOOL_CALL_ID_CHARS: usize = 9;
const DIGEST_ALPHABET: &[u8; 62] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCallIdContractSpec {
    pub name: String,
    pub invalid_char_pattern: Option<String>,
    pub max_length: Option<usize>,
    pub fixed_length: bool,
}

impl ToolCallIdContractSpec {
    fn compiled_invalid(&self) -> Result<Option<Regex>, String> {
        match &self.invalid_char_pattern {
            Some(pat) if !pat.is_empty() => Regex::new(pat)
                .map(Some)
                .map_err(|e| format!("invalid regex: {e}")),
            _ => Ok(None),
        }
    }

    pub fn accepts(&self, value: &str) -> Result<bool, String> {
        if value.is_empty() {
            return Ok(false);
        }
        let char_len = value.chars().count();
        if let Some(max_len) = self.max_length {
            if char_len > max_len {
                return Ok(false);
            }
            if self.fixed_length && char_len != max_len {
                return Ok(false);
            }
        } else if self.fixed_length {
            return Ok(false);
        }
        let invalid = self.compiled_invalid()?;
        Ok(invalid.is_none_or(|re| !re.is_match(value)))
    }

    /// Return the contract satisfied only by IDs both `self` and `other` accept.
    /// Mirrors `ToolCallIdContract.narrowed` in `lib/llm/tool_call_ids.py`.
    pub fn narrowed(&self, other: &Self) -> Self {
        let mut patterns: Vec<String> = Vec::new();
        for pat in [&self.invalid_char_pattern, &other.invalid_char_pattern]
            .into_iter()
            .flatten()
        {
            if !pat.is_empty() && !patterns.iter().any(|p| p == pat) {
                patterns.push(pat.clone());
            }
        }
        let invalid_char_pattern = match patterns.len() {
            0 => None,
            1 => Some(patterns.remove(0)),
            _ => Some(
                patterns
                    .into_iter()
                    .map(|p| format!("(?:{p})"))
                    .collect::<Vec<_>>()
                    .join("|"),
            ),
        };
        let max_length = match (self.max_length, other.max_length) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        Self {
            name: format!("{}+{}", self.name, other.name),
            invalid_char_pattern,
            max_length,
            fixed_length: self.fixed_length || other.fixed_length,
        }
    }
}

pub fn contract_anthropic_messages() -> ToolCallIdContractSpec {
    ToolCallIdContractSpec {
        name: "anthropic_messages".to_owned(),
        invalid_char_pattern: Some("[^a-zA-Z0-9_-]".to_owned()),
        max_length: None,
        fixed_length: false,
    }
}

pub fn contract_openai_chat_completions() -> ToolCallIdContractSpec {
    ToolCallIdContractSpec {
        name: "openai_chat_completions".to_owned(),
        invalid_char_pattern: None,
        max_length: Some(40),
        fixed_length: false,
    }
}

pub fn contract_openai_responses() -> ToolCallIdContractSpec {
    ToolCallIdContractSpec {
        name: "openai_responses".to_owned(),
        invalid_char_pattern: None,
        max_length: Some(64),
        fixed_length: false,
    }
}

pub fn contract_mistral() -> ToolCallIdContractSpec {
    ToolCallIdContractSpec {
        name: "mistral".to_owned(),
        invalid_char_pattern: Some("[^a-zA-Z0-9]".to_owned()),
        max_length: Some(MISTRAL_TOOL_CALL_ID_CHARS),
        fixed_length: true,
    }
}

/// Resolve the wire tool-call ID contract for `(protocol, creator_family)`.
/// Mirrors `tool_call_id_contract` in `lib/llm/tool_call_ids.py`.
pub fn resolve_contract(protocol: &str, creator_family: &str) -> ToolCallIdContractSpec {
    if creator_family == "mistral" {
        return contract_mistral();
    }
    let contract = match protocol {
        "anthropic" => contract_anthropic_messages(),
        "responses" => contract_openai_responses(),
        _ => contract_openai_chat_completions(),
    };
    if creator_family == "anthropic" && contract.name != "anthropic_messages" {
        return contract.narrowed(&contract_anthropic_messages());
    }
    contract
}

fn div_rem_u256_by_62(bytes: &mut [u8; 32]) -> usize {
    let mut rem: u32 = 0;
    for byte in bytes.iter_mut() {
        let cur = (rem << 8) | (*byte as u32);
        *byte = (cur / 62) as u8;
        rem = cur % 62;
    }
    rem as usize
}

pub fn id_digest(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut num = [0u8; 32];
    num.copy_from_slice(&digest);
    let mut out = String::with_capacity(MISTRAL_TOOL_CALL_ID_CHARS);
    for _ in 0..MISTRAL_TOOL_CALL_ID_CHARS {
        let idx = div_rem_u256_by_62(&mut num);
        out.push(DIGEST_ALPHABET[idx] as char);
    }
    out
}

pub fn portable_tool_call_id(stem: &str, suffix: &str) -> String {
    let suffix_len = suffix.chars().count();
    let room = 40usize.saturating_sub(suffix_len + 1);
    let sanitized: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(room)
        .collect();
    if sanitized.is_empty() {
        suffix.to_owned()
    } else {
        format!("{sanitized}_{suffix}")
    }
}

fn respelled(
    original: &str,
    spec: &ToolCallIdContractSpec,
    invalid_re: Option<&Regex>,
    attempt: usize,
) -> String {
    let input = if attempt == 0 {
        original.to_owned()
    } else {
        format!("{original}\0{attempt}")
    };
    let digest = id_digest(&input);
    if spec.fixed_length {
        return digest;
    }
    let replaced = match invalid_re {
        Some(re) => re.replace_all(original, "_").into_owned(),
        None => original.to_owned(),
    };
    let stem: String = match spec.max_length {
        Some(max_len) => {
            let room = max_len.saturating_sub(digest.len() + 1);
            replaced.chars().take(room).collect()
        }
        None => replaced,
    };
    if stem.is_empty() {
        digest
    } else {
        format!("{stem}_{digest}")
    }
}

pub fn correlation_ids_in_message(msg: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            if let Some(id) = call
                .as_object()
                .and_then(|c| c.get("id"))
                .and_then(Value::as_str)
            {
                out.push(id.to_owned());
            }
        }
    }
    if let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) {
        out.push(id.to_owned());
    }
    if let Some(blocks) = msg
        .get("_anthropic_content_blocks")
        .and_then(Value::as_array)
    {
        for block in blocks {
            if let Some(obj) = block.as_object() {
                if obj.get("type").and_then(Value::as_str) == Some("tool_use") {
                    if let Some(id) = obj.get("id").and_then(Value::as_str) {
                        out.push(id.to_owned());
                    }
                }
            }
        }
    }
    out
}

fn opaque_ids_in_message(msg: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(blocks) = msg
        .get("_anthropic_content_blocks")
        .and_then(Value::as_array)
    {
        for block in blocks {
            if let Some(obj) = block.as_object() {
                if obj.get("type").and_then(Value::as_str) != Some("tool_use") {
                    for key in ["id", "tool_use_id"] {
                        if let Some(v) = obj.get(key).and_then(Value::as_str) {
                            out.push(v.to_owned());
                        }
                    }
                }
            }
        }
    }
    if let Some(items) = msg.get("_responses_items").and_then(Value::as_array) {
        for item in items {
            if let Some(obj) = item.as_object() {
                for key in ["call_id", "id"] {
                    if let Some(v) = obj.get(key).and_then(Value::as_str) {
                        out.push(v.to_owned());
                    }
                }
            }
        }
    }
    out
}

pub fn rejects_an_id(
    msg: &Map<String, Value>,
    spec: &ToolCallIdContractSpec,
) -> Result<bool, String> {
    for id in correlation_ids_in_message(msg) {
        if !id.is_empty() && !spec.accepts(&id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn wire_tool_call_ids(
    messages: &[Value],
    spec: &ToolCallIdContractSpec,
) -> Result<Map<String, Value>, String> {
    let invalid_re = spec.compiled_invalid()?;
    let mut originals_order: Vec<String> = Vec::new();
    let mut originals_seen: HashSet<String> = HashSet::new();
    let mut taken: HashSet<String> = HashSet::new();

    for msg_val in messages {
        let Some(msg) = msg_val.as_object() else {
            continue;
        };
        for id in correlation_ids_in_message(msg) {
            if originals_seen.insert(id.clone()) {
                originals_order.push(id);
            }
        }
        for oid in opaque_ids_in_message(msg) {
            taken.insert(oid);
        }
    }

    let mut rejected: Vec<String> = Vec::new();
    for id in &originals_order {
        if id.is_empty() {
            continue;
        }
        if spec.accepts(id)? {
            taken.insert(id.clone());
        } else {
            rejected.push(id.clone());
        }
    }
    if rejected.is_empty() {
        return Ok(Map::new());
    }

    let mut spelled = Map::new();
    for original in rejected {
        let mut attempt = 0usize;
        let mut candidate = respelled(&original, spec, invalid_re.as_ref(), attempt);
        while taken.contains(&candidate) {
            attempt += 1;
            candidate = respelled(&original, spec, invalid_re.as_ref(), attempt);
        }
        taken.insert(candidate.clone());
        spelled.insert(original, Value::String(candidate));
    }
    Ok(spelled)
}

pub fn respell_chat_message(
    msg: &Map<String, Value>,
    wire_ids: &HashMap<String, String>,
) -> (bool, Map<String, Value>) {
    let mut changed = false;
    let mut out = msg.clone();
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        let any_hit = calls.iter().any(|c| {
            c.as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                .is_some_and(|id| wire_ids.contains_key(id))
        });
        if any_hit {
            let new_calls: Vec<Value> = calls
                .iter()
                .map(|c| {
                    if let Some(obj) = c.as_object() {
                        if let Some(id) = obj.get("id").and_then(Value::as_str) {
                            if let Some(mapped) = wire_ids.get(id) {
                                let mut copy = obj.clone();
                                copy.insert("id".into(), Value::String(mapped.clone()));
                                return Value::Object(copy);
                            }
                        }
                    }
                    c.clone()
                })
                .collect();
            out.insert("tool_calls".into(), Value::Array(new_calls));
            changed = true;
        }
    }
    if let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) {
        if let Some(mapped) = wire_ids.get(id) {
            out.insert("tool_call_id".into(), Value::String(mapped.clone()));
            changed = true;
        }
    }
    (changed, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_digest_and_wire_ids() {
        assert_eq!(id_digest("call_abc").len(), 9);
        assert_eq!(portable_tool_call_id("foo:bar", "123"), "foo_bar_123");
        let spec = ToolCallIdContractSpec {
            name: "anthropic_messages".into(),
            invalid_char_pattern: Some("[^a-zA-Z0-9_-]".into()),
            max_length: None,
            fixed_length: false,
        };
        let msgs = vec![
            json!({"role": "assistant", "tool_calls": [{"id": "watchdog:90", "type": "function"}]}),
            json!({"role": "tool", "tool_call_id": "watchdog:90", "content": "ok"}),
        ];
        let map = wire_tool_call_ids(&msgs, &spec).unwrap();
        let mapped = map.get("watchdog:90").and_then(Value::as_str).unwrap();
        assert!(mapped.starts_with("watchdog_90_"));
        assert!(spec.accepts(mapped).unwrap());
    }
}
