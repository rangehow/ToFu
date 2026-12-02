//! Pure-Rust prompt-cache policy: thresholds, cause resolution, and verdict bucketing.

use serde_json::{json, Map, Value};

use crate::crypto::py_round_i64;
use crate::rpc::RpcError;

pub const MIN_CACHE_MISS_TOKENS: i64 = 2000;
pub const EDITABLE_TAIL_COUNT: usize = 2;
pub const MIN_NO_REUSE_TOKENS: i64 = 20000;
pub const MIN_CACHEABLE_PROMPT_TOKENS: i64 = 4096;
pub const DEFAULT_CACHE_TTL_S: i64 = 300;
pub const TTL_EXPIRY_CAUSE: &str = "ttl expiry (>";

pub const BUCKET_NAMESPACE: &str = "cache_namespace_switch";
pub const BUCKET_TURN_BOUNDARY: &str = "turn_boundary_rebill";
pub const BUCKET_TTL_FLIP: &str = "ttl_flip";
pub const BUCKET_TTL_EXPIRY: &str = "ttl_expiry";
pub const BUCKET_BREAKPOINT_LOST: &str = "breakpoint_lost";
pub const BUCKET_MID_WINDOW: &str = "cache_mid_out_of_window";
pub const BUCKET_WRITE_UNSETTLED: &str = "cache_write_unsettled";
pub const BUCKET_TOOL_NAME_BUDGET: &str = "tool_name_budget";
pub const BUCKET_UPSTREAM: &str = "upstream_identical";
pub const BUCKET_BODY_CHANGE: &str = "body_change";
pub const BUCKET_NO_BREAK: &str = "no_break";
pub const BUCKET_INDETERMINATE: &str = "indeterminate";
pub const BUCKET_UNCACHED: &str = "uncached";
pub const BUCKET_OTHER: &str = "other";

pub fn classify_break(
    call_count: i64,
    was_compaction: bool,
    prev_cache_read: i64,
    cache_read: i64,
    prev_cache_write: i64,
    cache_write: i64,
    prev_prefix_tokens: i64,
) -> (bool, bool, bool) {
    let api_break = call_count > 0
        && prev_cache_read > MIN_CACHE_MISS_TOKENS
        && (cache_read as f64) < (prev_cache_read as f64) * 0.95
        && (prev_cache_read - cache_read) >= MIN_CACHE_MISS_TOKENS
        && !was_compaction;

    let no_reuse = call_count > 0
        && cache_read == 0
        && cache_write >= MIN_NO_REUSE_TOKENS
        && prev_prefix_tokens >= MIN_NO_REUSE_TOKENS
        && !was_compaction;

    let partial_no_reuse = call_count > 0
        && !was_compaction
        && !api_break
        && !no_reuse
        && cache_write >= MIN_NO_REUSE_TOKENS
        && prev_cache_write >= MIN_NO_REUSE_TOKENS
        && (cache_read as f64) < (prev_prefix_tokens as f64) * 0.95
        && (prev_prefix_tokens - cache_read) >= MIN_CACHE_MISS_TOKENS;

    (api_break, no_reuse, partial_no_reuse)
}

pub fn uncached_round(
    claude: bool,
    call_count: i64,
    cache_read: i64,
    cache_write: i64,
    prompt_tokens: i64,
) -> bool {
    claude
        && call_count > 1
        && cache_read == 0
        && cache_write == 0
        && prompt_tokens >= MIN_CACHEABLE_PROMPT_TOKENS
}

fn marker_ttl_s(label: &str) -> i64 {
    match label {
        "" | "5m" => 300,
        "1h" => 3600,
        _ => DEFAULT_CACHE_TTL_S,
    }
}

pub fn cache_ttl_window_s(markers: Option<&Value>) -> i64 {
    let Some(Value::Object(map)) = markers else {
        return DEFAULT_CACHE_TTL_S;
    };
    let Some(Value::Array(ttls)) = map.get("ttls") else {
        return DEFAULT_CACHE_TTL_S;
    };
    if ttls.is_empty() {
        return DEFAULT_CACHE_TTL_S;
    }
    let mut best = i64::MAX;
    for pair in ttls {
        let label = match pair {
            Value::Array(arr) if arr.len() >= 2 => value_to_py_str(&arr[1]),
            _ => String::new(),
        };
        let secs = marker_ttl_s(&label);
        if secs < best {
            best = secs;
        }
    }
    if best == i64::MAX {
        DEFAULT_CACHE_TTL_S
    } else {
        best
    }
}

pub fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_break_cause(
    client_changes: &Map<String, Value>,
    prefix_mutation_break: bool,
    elapsed: f64,
    cache_read: i64,
    cache_write: i64,
    prefix_mutated: bool,
    prefix_culprits: &[String],
    wire_proven_identical: bool,
    namespace_switch: &[String],
    namespace_verified_same: bool,
    ttl_window_s: i64,
) -> String {
    let culprits_joined = prefix_culprits.join(", ");
    if !client_changes.is_empty() {
        return client_changes
            .iter()
            .map(|(k, v)| format!("{k}={}", value_to_py_str(v)))
            .collect::<Vec<_>>()
            .join(", ");
    }
    if prefix_culprits.iter().any(|c| c == "<ttl-flip>") {
        return "cache TTL marker flipped between turns (the stable system/tools cache_control ttl changed, e.g. \"1h\" ↔ default — a body rebuild lost the per-task TTL latch and read the live global) — the whole prefix was re-billed under a new cache key".into();
    }
    if prefix_culprits.iter().any(|c| c == "<breakpoint-lost>") {
        return "cache breakpoint lost between turns (a cache_control marker the client placed did not survive to the wire — e.g. dropped in the tool_result translation) — the body past the last surviving marker was re-billed uncached".into();
    }
    if prefix_culprits.iter().any(|c| c == "<mid-out-of-window>") {
        return "mid-history cache anchor drifted past Anthropic's ~20-block cache lookback window behind the rolling tail — the tail could not extend the prior cache entry, so the whole prefix past the mid anchor was re-billed uncached even though the body bytes were identical. A client-side breakpoint-layout miss (the stepping-stone trail/step params), NOT a server-side or gateway fault.".into();
    }
    if prefix_culprits.iter().any(|c| c.starts_with("<hoisted>.")) {
        return format!(
            "provider-bound system/tools structure changed between turns — the client changed cache-key bytes in the hoisted prefix, so the cached prefix was re-billed uncached [changed: {culprits_joined}]"
        );
    }
    if prefix_culprits
        .iter()
        .any(|c| c.starts_with("<bytes>") || c.starts_with("byte-len"))
    {
        let named: Vec<&str> = prefix_culprits
            .iter()
            .filter(|c| c.starts_with("<bytes>"))
            .map(String::as_str)
            .collect();
        let suffix = if named.is_empty() {
            String::new()
        } else {
            format!(" [changed: {}]", named.join(", "))
        };
        let region_hit = prefix_culprits
            .iter()
            .any(|c| c == "<bytes>system" || c == "<bytes>tools");
        if region_hit {
            return format!(
                "hoisted system/tools bytes changed between turns while the lossy system fingerprint matched — a canonical-invisible change in the per-turn-injected system prefix (block reorder, wrapping flip, re-serialization, or tool-param key reorder) altered the exact bytes the gateway caches on → the cached prefix was re-billed uncached{suffix}"
            );
        }
        return format!(
            "wire bytes changed between turns while the lossy content fingerprint matched — a canonical-invisible change (reasoning_details rebuild, consecutive same-role merge, JSON field reorder, or an OpenAI↔Anthropic envelope/endpoint switch) altered the exact bytes the gateway caches on → the affected prefix was re-billed uncached{suffix}"
        );
    }
    if prefix_mutation_break {
        let billed = if cache_read <= 0 {
            "the whole prompt was re-billed uncached".to_string()
        } else if cache_write > 0 {
            format!(
                "{cache_read} tokens were still read from cache and {cache_write} tokens from the last cache point before the change onward were written to cache"
            )
        } else {
            format!(
                "{cache_read} tokens were still read from cache; the rest of the prompt was billed as uncached input (no cache write reported)"
            )
        };
        let base = format!(
            "cached prefix bytes changed between turns (non-idempotent history edit) — {billed}"
        );
        return if culprits_joined.is_empty() {
            base
        } else {
            format!("{base} [changed: {culprits_joined}]")
        };
    }
    if !namespace_switch.is_empty() {
        let flipped = namespace_switch
            .iter()
            .map(|c| match c.as_str() {
                "<ns>key" => "upstream API key",
                "<ns>beta" => "anthropic-beta header (e.g. extended-cache-ttl)",
                "<ns>endpoint" => "endpoint",
                other => other,
            })
            .collect::<Vec<_>>()
            .join(", ");
        if !wire_proven_identical {
            return format!(
                "the request was routed to a different cache namespace — the {flipped} changed between turns (a client-side dispatch rebind on cooldown/429, or a per-task TTL-latch flip), but the shared prefix bytes were not proven identical (they differed or the comparison was unavailable), so this is not proof that the whole request was unchanged or that the namespace switch alone caused the miss"
            );
        }
        return format!(
            "same prefix bytes routed to a different cache namespace — the {flipped} changed between turns (a client-side dispatch rebind on cooldown/429, or a per-task TTL-latch flip), so the byte-identical prefix landed on a COLD gateway cache and was re-billed uncached. NOT a server-side miss."
        );
    }
    if elapsed > ttl_window_s as f64 {
        let window = if ttl_window_s == 3600 {
            "1h".to_string()
        } else {
            format!("{}min", 1.max(py_round_i64(ttl_window_s as f64 / 60.0)))
        };
        return format!("Possible TTL expiry (>{window} gap); server cause not established");
    }
    if wire_proven_identical {
        let ns_evidence = if namespace_verified_same {
            " Captured routing hashes were identical (key + anthropic-beta + endpoint)."
        } else {
            ""
        };
        return format!(
            "Provider reported less prefix reuse (an upstream cache miss); captured wire-prefix hashes were identical. This is evidence about observed request fields, not proof of server causality, TTL expiry, or unobserved upstream transformations.{ns_evidence}"
        );
    }
    if cache_read > MIN_CACHE_MISS_TOKENS {
        return "Cache read decreased with partial prefix reuse; local fingerprints cannot establish the upstream cause.".into();
    }
    if !prefix_mutated {
        return "Prefix not reused; matching local fingerprints alone cannot establish a server cause or TTL expiry.".into();
    }
    if !culprits_joined.is_empty() {
        return format!(
            "prefix bytes changed between turns [changed: {culprits_joined}] — likely cause of the miss"
        );
    }
    "Prefix not reused; insufficient provider-bound evidence to attribute a cause.".into()
}

pub fn classify_verdict(verdict: Option<&Map<String, Value>>) -> &'static str {
    let Some(v) = verdict else {
        return BUCKET_NO_BREAK;
    };
    if v.is_empty() {
        return BUCKET_NO_BREAK;
    }
    if v.contains_key(BUCKET_INDETERMINATE) {
        return BUCKET_INDETERMINATE;
    }
    if v.contains_key(BUCKET_UNCACHED) {
        return BUCKET_UNCACHED;
    }
    if v.contains_key(BUCKET_TOOL_NAME_BUDGET) {
        return BUCKET_TOOL_NAME_BUDGET;
    }
    if v.contains_key(BUCKET_NAMESPACE) {
        return BUCKET_NAMESPACE;
    }
    if v.contains_key(BUCKET_WRITE_UNSETTLED) {
        return BUCKET_WRITE_UNSETTLED;
    }
    if v.contains_key(BUCKET_MID_WINDOW) {
        return BUCKET_MID_WINDOW;
    }
    if v.contains_key(BUCKET_TURN_BOUNDARY) {
        return BUCKET_TURN_BOUNDARY;
    }
    let cause = v
        .values()
        .map(value_to_py_str)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let has_client_key = [
        "prefix_mutation",
        "system_prompt",
        "tools",
        "model",
        "no_cache_reuse",
    ]
    .iter()
    .any(|k| v.contains_key(*k));
    if has_client_key {
        if cause.contains("ttl marker flipped") || cause.contains("new cache key") {
            return BUCKET_TTL_FLIP;
        }
        if cause.contains(TTL_EXPIRY_CAUSE) {
            return BUCKET_TTL_EXPIRY;
        }
        if cause.contains("lookback window") {
            return BUCKET_MID_WINDOW;
        }
        if cause.contains("breakpoint lost") {
            return BUCKET_BREAKPOINT_LOST;
        }
        if cause.contains("upstream cache miss") {
            return BUCKET_UPSTREAM;
        }
        return BUCKET_BODY_CHANGE;
    }
    if cause.contains("ttl marker flipped") || cause.contains("new cache key") {
        return BUCKET_TTL_FLIP;
    }
    if cause.contains(TTL_EXPIRY_CAUSE) {
        return BUCKET_TTL_EXPIRY;
    }
    if cause.contains("lookback window") {
        return BUCKET_MID_WINDOW;
    }
    if cause.contains("breakpoint lost") {
        return BUCKET_BREAKPOINT_LOST;
    }
    if cause.contains("upstream cache miss") {
        return BUCKET_UPSTREAM;
    }
    BUCKET_OTHER
}

pub fn dispatch_policy(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "cache.classify_break" => {
            let (a, b, c) = classify_break(
                payload
                    .get("call_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("was_compaction")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("prev_cache_read")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("cache_read")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("prev_cache_write")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("cache_write")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("prev_prefix_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            Ok(json!([a, b, c]))
        }
        "cache.uncached_round" => {
            let res = uncached_round(
                payload
                    .get("claude")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("call_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("cache_read")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("cache_write")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("prompt_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            Ok(Value::Bool(res))
        }
        "cache.ttl_window_s" => Ok(json!(cache_ttl_window_s(payload.get("markers")))),
        "cache.resolve_break_cause" => {
            let empty_map = Map::new();
            let client_changes = payload
                .get("client_changes")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let prefix_culprits = str_list(payload.get("prefix_culprits"));
            let namespace_switch = str_list(payload.get("namespace_switch"));
            let cause = resolve_break_cause(
                client_changes,
                payload
                    .get("prefix_mutation_break")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("elapsed")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                payload
                    .get("cache_read")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("cache_write")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("prefix_mutated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                &prefix_culprits,
                payload
                    .get("wire_proven_identical")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                &namespace_switch,
                payload
                    .get("namespace_verified_same")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("ttl_window_s")
                    .and_then(Value::as_i64)
                    .unwrap_or(DEFAULT_CACHE_TTL_S),
            );
            Ok(Value::String(cause))
        }
        "cache.classify_verdict" => {
            let bucket = classify_verdict(payload.get("verdict").and_then(Value::as_object));
            Ok(Value::String(bucket.to_string()))
        }
        _ => Err(RpcError::value(format!("unknown cache policy op: {op}"))),
    }
}

pub fn str_list(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::Array(arr)) => arr.iter().map(value_to_py_str).collect(),
        _ => Vec::new(),
    }
}
