//! Content-free bounded LRU text-count digest cache (exact + shared heuristic)
//! owned by the pure-Rust daemon state.

use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::error::RpcResult;

pub const HEURISTIC_CACHE_SCOPE: &str = "entropy-heuristic/v1";
pub const TOKENIZER_CACHE_SCOPES: &[&str] = &["o200k_base", "cl100k_base"];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub scope: String,
    pub char_len: usize,
    pub digest_hex: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheEntry {
    pub exact_tokens: Option<i64>,
    pub heuristic_tokens: Option<i64>,
}

#[derive(Default)]
pub struct TextCountCacheState {
    entries: IndexMap<CacheKey, CacheEntry>,
    hits: i64,
    misses: i64,
    heuristic_hits: i64,
    heuristic_misses: i64,
    evictions: i64,
}

impl TextCountCacheState {
    fn move_to_end(&mut self, key: &CacheKey) {
        if let Some(entry) = self.entries.shift_remove(key) {
            self.entries.insert(key.clone(), entry);
        }
    }

    fn put_entry(&mut self, key: CacheKey, entry: CacheEntry, capacity: usize) {
        let cap = capacity.max(1);
        self.entries.shift_remove(&key);
        self.entries.insert(key, entry);
        while self.entries.len() > cap {
            self.entries.shift_remove_index(0);
            self.evictions += 1;
        }
    }

    fn find_heuristic(&self, char_len: usize, digest_hex: &str) -> (Option<CacheKey>, Option<i64>) {
        let mut first_existing: Option<CacheKey> = None;
        for &scope in &[
            TOKENIZER_CACHE_SCOPES[0],
            TOKENIZER_CACHE_SCOPES[1],
            HEURISTIC_CACHE_SCOPE,
        ] {
            let cand = CacheKey {
                scope: scope.to_owned(),
                char_len,
                digest_hex: digest_hex.to_owned(),
            };
            if let Some(entry) = self.entries.get(&cand) {
                if first_existing.is_none() {
                    first_existing = Some(cand.clone());
                }
                if let Some(h) = entry.heuristic_tokens {
                    return (Some(cand), Some(h));
                }
            }
        }
        (first_existing, None)
    }

    fn put_exact(
        &mut self,
        scope: &str,
        char_len: usize,
        digest_hex: &str,
        exact_tokens: i64,
        capacity: usize,
    ) {
        let key = CacheKey {
            scope: scope.to_owned(),
            char_len,
            digest_hex: digest_hex.to_owned(),
        };
        let mut heuristic_tokens = self.entries.get(&key).and_then(|e| e.heuristic_tokens);
        if heuristic_tokens.is_none() {
            let (_hkey, hval) = self.find_heuristic(char_len, digest_hex);
            heuristic_tokens = hval;
        }
        let neutral_key = CacheKey {
            scope: HEURISTIC_CACHE_SCOPE.to_owned(),
            char_len,
            digest_hex: digest_hex.to_owned(),
        };
        if neutral_key != key {
            if let Some(neutral) = self.entries.get(&neutral_key) {
                if neutral.exact_tokens.is_none() {
                    self.entries.shift_remove(&neutral_key);
                }
            }
        }
        self.put_entry(
            key,
            CacheEntry {
                exact_tokens: Some(exact_tokens),
                heuristic_tokens,
            },
            capacity,
        );
    }
}

pub fn op_text_cache_lookup_exact(
    state: &mut TextCountCacheState,
    payload: &Value,
) -> RpcResult<Value> {
    let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
    let char_len = payload.get("char_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    let digest_hex = payload
        .get("digest_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let key = CacheKey {
        scope: scope.to_owned(),
        char_len,
        digest_hex: digest_hex.to_owned(),
    };
    if let Some(entry) = state.entries.get(&key).copied() {
        if let Some(exact) = entry.exact_tokens {
            state.move_to_end(&key);
            state.hits += 1;
            return Ok(json!(exact));
        }
    }
    state.misses += 1;
    Ok(Value::Null)
}

pub fn op_text_cache_put_exact(
    state: &mut TextCountCacheState,
    payload: &Value,
) -> RpcResult<Value> {
    let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
    let char_len = payload.get("char_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    let digest_hex = payload
        .get("digest_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let exact_tokens = payload
        .get("exact_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let capacity = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(4096) as usize;
    state.put_exact(scope, char_len, digest_hex, exact_tokens, capacity);
    Ok(Value::Null)
}

pub fn op_text_cache_lookup_heuristic(
    state: &mut TextCountCacheState,
    payload: &Value,
) -> RpcResult<Value> {
    let char_len = payload.get("char_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    let digest_hex = payload
        .get("digest_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (found_key, cached) = state.find_heuristic(char_len, digest_hex);
    if let (Some(k), Some(val)) = (found_key, cached) {
        state.move_to_end(&k);
        state.heuristic_hits += 1;
        return Ok(json!(val));
    }
    state.heuristic_misses += 1;
    Ok(Value::Null)
}

pub fn op_text_cache_put_heuristic(
    state: &mut TextCountCacheState,
    payload: &Value,
) -> RpcResult<Value> {
    let char_len = payload.get("char_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    let digest_hex = payload
        .get("digest_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let heuristic_tokens = payload
        .get("heuristic_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let capacity = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(4096) as usize;
    let (existing_key, raced) = state.find_heuristic(char_len, digest_hex);
    if let Some(val) = raced {
        return Ok(json!(val));
    }
    let neutral_key = CacheKey {
        scope: HEURISTIC_CACHE_SCOPE.to_owned(),
        char_len,
        digest_hex: digest_hex.to_owned(),
    };
    let target_key = existing_key.unwrap_or(neutral_key);
    let exact_tokens = state.entries.get(&target_key).and_then(|e| e.exact_tokens);
    state.put_entry(
        target_key,
        CacheEntry {
            exact_tokens,
            heuristic_tokens: Some(heuristic_tokens),
        },
        capacity,
    );
    Ok(json!(heuristic_tokens))
}

pub fn op_text_cache_batch_lookup(
    state: &mut TextCountCacheState,
    payload: &Value,
) -> RpcResult<Value> {
    let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let dedup_misses = payload
        .get("dedup_misses")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut out: Vec<Value> = Vec::with_capacity(items.len());
    let mut pending_seen: IndexMap<CacheKey, usize> = IndexMap::new();
    for (idx, item) in items.iter().enumerate() {
        let Some(arr) = item.as_array() else {
            out.push(Value::Null);
            continue;
        };
        let char_len = arr.first().and_then(Value::as_u64).unwrap_or(0) as usize;
        let digest_hex = arr.get(1).and_then(Value::as_str).unwrap_or("");
        let key = CacheKey {
            scope: scope.to_owned(),
            char_len,
            digest_hex: digest_hex.to_owned(),
        };
        if let Some(entry) = state.entries.get(&key).copied() {
            if let Some(exact) = entry.exact_tokens {
                state.move_to_end(&key);
                state.hits += 1;
                out.push(json!({"hit": exact}));
                continue;
            }
        }
        if dedup_misses {
            if let Some(&first_idx) = pending_seen.get(&key) {
                state.hits += 1;
                out.push(json!({"dup_of": first_idx}));
                continue;
            }
            pending_seen.insert(key, idx);
        }
        state.misses += 1;
        out.push(Value::Null);
    }
    Ok(Value::Array(out))
}

pub fn op_text_cache_batch_put(
    state: &mut TextCountCacheState,
    payload: &Value,
) -> RpcResult<Value> {
    let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
    let capacity = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(4096) as usize;
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for item in items {
        let Some(arr) = item.as_array() else {
            continue;
        };
        let char_len = arr.first().and_then(Value::as_u64).unwrap_or(0) as usize;
        let digest_hex = arr.get(1).and_then(Value::as_str).unwrap_or("");
        let exact = arr.get(2).and_then(Value::as_i64).unwrap_or(0);
        state.put_exact(scope, char_len, digest_hex, exact, capacity);
    }
    Ok(Value::Null)
}

pub fn op_text_cache_keys(state: &TextCountCacheState) -> RpcResult<Value> {
    let out: Vec<Value> = state
        .entries
        .keys()
        .map(|k| json!([k.scope, k.char_len, k.digest_hex]))
        .collect();
    Ok(Value::Array(out))
}

pub fn op_text_cache_snapshot(state: &TextCountCacheState, payload: &Value) -> RpcResult<Value> {
    let capacity = payload
        .get("capacity")
        .and_then(Value::as_i64)
        .unwrap_or(4096)
        .max(1);
    let min_chars = payload
        .get("min_chars")
        .and_then(Value::as_i64)
        .unwrap_or(4096)
        .max(0);
    let reusable_min_chars = payload
        .get("reusable_min_chars")
        .and_then(Value::as_i64)
        .unwrap_or(512)
        .max(0);
    Ok(json!({
        "hits": state.hits,
        "misses": state.misses,
        "heuristicHits": state.heuristic_hits,
        "heuristicMisses": state.heuristic_misses,
        "evictions": state.evictions,
        "entries": state.entries.len(),
        "capacity": capacity,
        "minChars": min_chars,
        "reusableMinChars": reusable_min_chars,
    }))
}

pub fn op_text_cache_reset(state: &mut TextCountCacheState) -> RpcResult<Value> {
    state.entries.clear();
    state.hits = 0;
    state.misses = 0;
    state.heuristic_hits = 0;
    state.heuristic_misses = 0;
    state.evictions = 0;
    Ok(Value::Null)
}
