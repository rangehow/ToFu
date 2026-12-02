//! Cache write-visibility settle gate & Codex prompt-cache stability observer.
//!
//! Pure-Rust authority for `lib/llm_dispatch/cache_settle.py`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const CACHE_PROFILE_CODEX: &str = "codex";
pub const ENTRY_TTL_S: f64 = 3600.0;
pub const MAX_ENTRIES: usize = 4096;
pub const COLD_WRITE_MIN_TOKENS: i64 = 20_000;
pub const CODEX_AUTO_CACHE_MIN_TOKENS: i64 = 1024;

pub fn uses_codex_cache_timing(cache_profile: &str) -> bool {
    cache_profile == CACHE_PROFILE_CODEX
}

/// Estimate input tokens (chars // 4) for the cache-settle threshold.
pub fn estimate_prefix_tokens(body_or_messages: &Value) -> i64 {
    let (messages, tools): (&[Value], Option<&Value>) = match body_or_messages {
        Value::Object(obj) => {
            let msgs = obj
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let tools = obj.get("tools").filter(|t| match t {
                Value::Array(a) => !a.is_empty(),
                Value::Object(o) => !o.is_empty(),
                Value::Bool(b) => *b,
                Value::String(s) => !s.is_empty(),
                _ => false,
            });
            (msgs, tools)
        }
        Value::Array(arr) => (arr.as_slice(), None),
        _ => return 0,
    };

    let mut characters: usize = 0;
    for msg in messages {
        let Some(content) = msg.as_object().and_then(|o| o.get("content")) else {
            continue;
        };
        match content {
            Value::String(s) => characters += s.chars().count(),
            Value::Array(blocks) => {
                for block in blocks {
                    match block {
                        Value::Object(bobj) => {
                            let text = bobj
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .or_else(|| bobj.get("thinking").and_then(Value::as_str))
                                .unwrap_or("");
                            characters += text.chars().count();
                            if let Some(data) = bobj
                                .get("source")
                                .and_then(Value::as_object)
                                .and_then(|s| s.get("data"))
                                .and_then(Value::as_str)
                            {
                                characters += data.chars().count();
                            }
                        }
                        Value::String(s) => characters += s.chars().count(),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(t) = tools {
        if let Ok(encoded) = serde_json::to_string(t) {
            characters += encoded.chars().count();
        }
    }
    (characters / 4) as i64
}

pub fn is_cold_write(cache_write: i64, cache_read: i64) -> bool {
    cache_write >= COLD_WRITE_MIN_TOKENS && cache_read < cache_write
}

#[allow(clippy::too_many_arguments)]
pub fn generic_cache_write_pending(
    cache_write: i64,
    cache_read: i64,
    has_raw_creation_key: bool,
    raw_creation: Option<i64>,
    raw_creation_invalid: bool,
    uncached_input: i64,
    total_input: i64,
    warm_write_tokens: i64,
) -> bool {
    if cache_write.max(0) > 0 {
        return true;
    }
    if has_raw_creation_key {
        if raw_creation_invalid {
            return true;
        }
        return match raw_creation {
            None => true,
            Some(v) if v < 0 => true,
            Some(v) => v > 0,
        };
    }
    if total_input <= 0 || cache_read.max(0) <= 0 {
        return true;
    }
    uncached_input.max(0) >= warm_write_tokens
}

pub fn codex_cache_write_pending(
    input_tokens: i64,
    cache_read: i64,
    codex_warm_write_tokens: i64,
) -> bool {
    if input_tokens < CODEX_AUTO_CACHE_MIN_TOKENS {
        return false;
    }
    let cr = cache_read.max(0);
    if cr == 0 {
        return true;
    }
    let uncached_tail = (input_tokens - cr).max(0);
    uncached_tail >= codex_warm_write_tokens
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GenericWaitRequest {
    pub enabled: bool,
    pub conv_id: String,
    pub est_tokens: i64,
    pub threshold_tokens: i64,
    pub now: f64,
    pub last_ts: Option<f64>,
    pub last_cold: bool,
    pub cold_enabled: bool,
    pub window_ms: f64,
    pub max_wait_ms: f64,
    pub cold_window_ms: f64,
    pub cold_max_wait_ms: f64,
}

pub fn compute_generic_wait(req: &GenericWaitRequest) -> (f64, f64, f64) {
    if !req.enabled || req.conv_id.is_empty() || req.est_tokens < req.threshold_tokens {
        return (0.0, 0.0, 0.0);
    }
    let Some(last_ts) = req.last_ts else {
        return (0.0, 0.0, 0.0);
    };
    let (window_s, cap_s) = if req.last_cold && req.cold_enabled {
        (req.cold_window_ms / 1000.0, req.cold_max_wait_ms / 1000.0)
    } else {
        (req.window_ms / 1000.0, req.max_wait_ms / 1000.0)
    };
    let elapsed = (req.now - last_ts).max(0.0);
    let remaining = window_s - elapsed;
    if remaining <= 0.0 {
        return (0.0, elapsed, window_s);
    }
    (remaining.min(cap_s), elapsed, window_s)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CodexWaitRequest {
    pub est_tokens: i64,
    pub threshold_tokens: i64,
    pub now: f64,
    pub last_send: f64,
    pub last_end: f64,
    pub pending_write: bool,
    pub send_interval_ms: f64,
    pub visibility_window_ms: f64,
    pub max_wait_ms: f64,
}

pub fn compute_codex_wait(req: &CodexWaitRequest) -> (f64, &'static str) {
    if req.est_tokens < req.threshold_tokens {
        return (0.0, "");
    }
    let mut best_wait = 0.0f64;
    let mut best_reason: &'static str = "";
    let mut has_any = false;

    if req.last_send > 0.0 {
        let w = (req.send_interval_ms / 1000.0 - (req.now - req.last_send).max(0.0)).max(0.0);
        best_wait = w;
        best_reason = "prompt_cache_key rate";
        has_any = true;
    }
    if req.pending_write && req.last_end > 0.0 {
        let w = (req.visibility_window_ms / 1000.0 - (req.now - req.last_end).max(0.0)).max(0.0);
        if !has_any || w > best_wait {
            best_wait = w;
            best_reason = "unmetered cache write visibility";
        }
    }
    (best_wait.min(req.max_wait_ms / 1000.0), best_reason)
}

/// Deterministic positive 63-bit integer digest of a slice of wire hash values.
pub fn digest_wire_hashes(hashes: &[Value]) -> i64 {
    let mut hasher = Sha256::new();
    hasher.update(b"tofu-codex-wire-v1:");
    for h in hashes {
        let encoded = serde_json::to_string(h).unwrap_or_default();
        hasher.update((encoded.len() as u64).to_le_bytes());
        hasher.update(encoded.as_bytes());
    }
    let out = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&out[..8]);
    (u64::from_be_bytes(bytes) & 0x7fff_ffff_ffff_ffff) as i64
}

fn extract_wire_hashes(val: Option<&Value>) -> Option<Vec<Value>> {
    let arr = val?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let obj = entry.as_object()?;
        let h = obj.get("h")?;
        // Only scalar / JSON-hashable values (reject nested objects/arrays like Python hash()).
        if h.is_object() || h.is_array() {
            return None;
        }
        out.push(h.clone());
    }
    Some(out)
}

fn stored_wire_summary(previous: &Map<String, Value>) -> Option<(usize, i64)> {
    let count = previous.get("wire_count").and_then(|v| {
        if v.is_boolean() {
            None
        } else {
            v.as_i64().filter(|&n| n > 0).map(|n| n as usize)
        }
    });
    let digest =
        previous
            .get("wire_digest")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
    if let (Some(c), Some(d)) = (count, digest) {
        return Some((c, d));
    }
    let legacy = extract_wire_hashes(previous.get("wire_bytes"))?;
    Some((legacy.len(), digest_wire_hashes(&legacy)))
}

fn wire_is_append_only(
    previous: &Map<String, Value>,
    wire_region: Option<&Value>,
    wire_routing: Option<&Value>,
    current_hashes: Option<&[Value]>,
) -> bool {
    let Some((old_count, old_digest)) = stored_wire_summary(previous) else {
        return false;
    };
    let Some(new_hashes) = current_hashes else {
        return false;
    };
    if new_hashes.len() < old_count || digest_wire_hashes(&new_hashes[..old_count]) != old_digest {
        return false;
    }
    let old_region = previous.get("wire_region").filter(|v| !v.is_null());
    let new_region = wire_region.filter(|v| !v.is_null());
    if let (Some(o), Some(n)) = (old_region, new_region) {
        if o != n {
            return false;
        }
    }
    let old_routing = previous.get("wire_routing").filter(|v| !v.is_null());
    let new_routing = wire_routing.filter(|v| !v.is_null());
    if let (Some(o), Some(n)) = (old_routing, new_routing) {
        if o != n {
            return false;
        }
    }
    true
}

/// Observe one Codex cache round, returning `(result_dict, new_health_entry)`.
pub fn observe_codex_cache(
    previous: Option<&Map<String, Value>>,
    input_tokens: Option<i64>,
    cache_read: Option<i64>,
    wire_bytes: Option<&Value>,
    wire_region: Option<&Value>,
    wire_routing: Option<&Value>,
    now: f64,
) -> (Value, Value) {
    let current_hashes = extract_wire_hashes(wire_bytes);
    let has_prev = previous.is_some_and(|p| !p.is_empty());
    let prev_call = previous
        .and_then(|p| p.get("call"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let call = prev_call + 1;

    let append_only = match previous {
        Some(prev) if !prev.is_empty() => {
            wire_is_append_only(prev, wire_region, wire_routing, current_hashes.as_deref())
        }
        _ => false,
    };

    let previous_read = previous
        .and_then(|p| p.get("cache_read"))
        .and_then(Value::as_i64);
    let mut max_read = previous
        .and_then(|p| p.get("max_read"))
        .and_then(Value::as_i64);
    if let Some(cr) = cache_read {
        max_read = Some(max_read.unwrap_or(0).max(cr));
    }

    let status = if let Some(cr) = cache_read {
        let inp = input_tokens.unwrap_or(0);
        if inp < CODEX_AUTO_CACHE_MIN_TOKENS {
            "not_cacheable"
        } else if has_prev && previous_read.is_none() {
            "observed_without_baseline"
        } else if call == 1 && cr == 0 {
            "cold"
        } else if cr == 0 && previous_read == Some(0) {
            "write_visibility_miss"
        } else if cr == 0 && previous_read.is_some_and(|pr| pr > 0) && append_only {
            "upstream_cache_miss"
        } else if previous_read.is_some_and(|pr| cr > 0 && cr < pr) && append_only {
            "implicit_breakpoint_fallback"
        } else if cr > previous_read.unwrap_or(0) {
            "prefix_extended"
        } else if cr > 0 {
            "warm"
        } else {
            "miss_after_wire_change"
        }
    } else {
        "usage_unknown"
    };

    let drop_tokens = match (previous_read, cache_read) {
        (Some(pr), Some(cr)) => Some((pr - cr).max(0)),
        _ => None,
    };

    let result = json!({
        "status": status,
        "call": call,
        "input_tokens": input_tokens,
        "cached_tokens": cache_read,
        "previous_cached_tokens": previous_read,
        "max_cached_tokens": max_read,
        "drop_tokens": drop_tokens,
        "wire_append_only": append_only,
    });

    let (wire_count, wire_digest) = match current_hashes {
        Some(ref h) => (h.len() as i64, Value::Number(digest_wire_hashes(h).into())),
        None => (0i64, Value::Null),
    };

    let new_health = json!({
        "call": call,
        "cache_read": cache_read,
        "max_read": max_read,
        "wire_count": wire_count,
        "wire_digest": wire_digest,
        "wire_region": wire_region.cloned().unwrap_or(Value::Null),
        "wire_routing": wire_routing.cloned().unwrap_or(Value::Null),
        "updated": now,
    });

    (result, new_health)
}

/// Given `(key -> timestamp)` entries, return the keys that should be pruned
/// (older than `ttl_s`, then oldest overflow above `max_entries`).
pub fn keys_to_prune(
    entries: &BTreeMap<String, f64>,
    now: f64,
    ttl_s: f64,
    max_entries: usize,
) -> Vec<String> {
    let mut drop_keys = Vec::new();
    let mut alive: Vec<(&String, f64)> = Vec::new();
    for (k, &ts) in entries {
        if now - ts > ttl_s {
            drop_keys.push(k.clone());
        } else {
            alive.push((k, ts));
        }
    }
    if alive.len() > max_entries {
        alive.sort_by(|a, b| a.1.total_cmp(&b.1));
        let excess = alive.len() - max_entries;
        for (k, _) in alive.into_iter().take(excess) {
            drop_keys.push(k.clone());
        }
    }
    drop_keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_prefix_tokens_counts_messages_and_tools() {
        let body = json!({
            "messages": [
                {"role": "user", "content": "abcdefgh"},
                {"role": "assistant", "content": [{"text": "1234", "source": {"data": "5678"}}]}
            ]
        });
        assert_eq!(estimate_prefix_tokens(&body), 4);
    }

    #[test]
    fn codex_observe_detects_append_only_fallback_and_migrates_legacy() {
        let legacy_prev: Map<String, Value> = serde_json::from_value(json!({
            "call": 1,
            "cache_read": 6528,
            "max_read": 6528,
            "wire_bytes": [{"h": "a"}, {"h": "b"}],
            "wire_region": {"system": "same"},
            "wire_routing": {"key": "same"},
            "updated": 1.0,
        }))
        .unwrap();
        let new_wire = json!([{"h": "a"}, {"h": "b"}, {"h": "c"}]);
        let (res, entry) = observe_codex_cache(
            Some(&legacy_prev),
            Some(8000),
            Some(5504),
            Some(&new_wire),
            Some(&json!({"system": "same"})),
            Some(&json!({"key": "same"})),
            2.0,
        );
        assert_eq!(res["status"], json!("implicit_breakpoint_fallback"));
        assert_eq!(res["wire_append_only"], json!(true));
        assert_eq!(res["drop_tokens"], json!(1024));
        assert_eq!(entry["wire_count"], json!(3));
        assert!(entry["wire_digest"].is_i64());
        assert!(entry.get("wire_bytes").is_none());
    }
}
