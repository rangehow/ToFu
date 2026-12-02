//! Provider-reported prompt-count LRU cache and serving-unit measurement math.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::error::RpcResult;
use crate::model_info::taxonomy_and_facts::token_unit_family;

const MAX_MODEL_CHARS: usize = 160;

pub const SOURCE_PROVIDER_COUNT: &str = "provider_count";
pub const SOURCE_MEASURED_BOUND: &str = "measured_bound";
pub const SOURCE_LOCAL_UNBOUNDED: &str = "local_unbounded";

#[derive(Clone, Debug)]
pub struct ProviderCountEntry {
    pub model: String,
    pub provider_tokens: i64,
    pub local_tokens: i64,
    pub encoding: String,
    pub entries: Vec<(String, i64)>,
    pub opaque_replay_tokens: i64,
}

impl ProviderCountEntry {
    fn index(&self) -> HashMap<&str, (i64, i64)> {
        let mut map: HashMap<&str, (i64, i64)> = HashMap::with_capacity(self.entries.len());
        for (id_hex, tokens) in &self.entries {
            let entry = map.entry(id_hex.as_str()).or_insert((0, *tokens));
            entry.0 += 1;
        }
        map
    }

    fn to_json(&self) -> Value {
        json!({
            "model": self.model,
            "provider_tokens": self.provider_tokens,
            "local_tokens": self.local_tokens,
            "encoding": self.encoding,
            "entries": self.entries.iter().map(|(id, t)| json!([id, t])).collect::<Vec<_>>(),
            "opaque_replay_tokens": self.opaque_replay_tokens,
        })
    }
}

#[derive(Default)]
pub struct UsageCacheState {
    cache: IndexMap<(String, String), ProviderCountEntry>,
    hits: i64,
    misses: i64,
    capacity_evictions: i64,
}

impl UsageCacheState {
    fn get_and_touch(&mut self, owner_key: &str, model: &str) -> Option<ProviderCountEntry> {
        if owner_key.is_empty() || model.is_empty() {
            return None;
        }
        let key = (owner_key.to_owned(), model.to_owned());
        if let Some(entry) = self.cache.shift_remove(&key) {
            self.cache.insert(key, entry.clone());
            self.hits += 1;
            Some(entry)
        } else {
            self.misses += 1;
            None
        }
    }
}

fn parse_entries(val: Option<&Value>) -> Vec<(String, i64)> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for pair in arr {
        if let Some(parr) = pair.as_array() {
            let id = parr.first().and_then(Value::as_str).unwrap_or("");
            let tok = parr.get(1).and_then(Value::as_i64).unwrap_or(0);
            out.push((id.to_owned(), tok));
        }
    }
    out
}

pub fn op_usage_record(state: &mut UsageCacheState, payload: &Value) -> RpcResult<Value> {
    let owner_key = payload
        .get("owner_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let provider_tokens = payload
        .get("provider_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let local_tokens = payload
        .get("local_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let encoding = payload
        .get("encoding")
        .and_then(Value::as_str)
        .unwrap_or("");
    let opaque_replay_tokens = payload
        .get("opaque_replay_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let capacity = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(8192)
        .max(1) as usize;
    if owner_key.is_empty()
        || model.is_empty()
        || model.chars().count() > MAX_MODEL_CHARS
        || provider_tokens <= 0
    {
        return Ok(Value::Bool(false));
    }
    let entries = parse_entries(payload.get("entries"));
    let key = (owner_key.to_owned(), model.to_owned());
    state.cache.shift_remove(&key);
    while state.cache.len() >= capacity {
        state.cache.shift_remove_index(0);
        state.capacity_evictions += 1;
    }
    state.cache.insert(
        key,
        ProviderCountEntry {
            model: model.to_owned(),
            provider_tokens,
            local_tokens,
            encoding: encoding.to_owned(),
            entries,
            opaque_replay_tokens,
        },
    );
    Ok(Value::Bool(true))
}

pub fn op_usage_get(state: &mut UsageCacheState, payload: &Value) -> RpcResult<Value> {
    let owner_key = payload
        .get("owner_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    Ok(match state.get_and_touch(owner_key, model) {
        Some(entry) => entry.to_json(),
        None => Value::Null,
    })
}

pub fn op_usage_invalidate(state: &mut UsageCacheState, payload: &Value) -> RpcResult<Value> {
    let owner_key = payload
        .get("owner_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !owner_key.is_empty() {
        let keys: Vec<(String, String)> = state
            .cache
            .keys()
            .filter(|(k, _)| k == owner_key)
            .cloned()
            .collect();
        for key in keys {
            state.cache.shift_remove(&key);
        }
    }
    Ok(Value::Null)
}

pub fn op_usage_clear(state: &mut UsageCacheState) -> RpcResult<Value> {
    let count = state.cache.len() as i64;
    state.cache.clear();
    Ok(json!(count))
}

pub fn op_usage_snapshot(state: &UsageCacheState, payload: &Value) -> RpcResult<Value> {
    let capacity = payload
        .get("capacity")
        .and_then(Value::as_i64)
        .unwrap_or(8192);
    Ok(json!({
        "hits": state.hits,
        "misses": state.misses,
        "capacityEvictions": state.capacity_evictions,
        "entries": state.cache.len(),
        "capacity": capacity,
    }))
}

pub fn op_usage_reset(state: &mut UsageCacheState) -> RpcResult<Value> {
    state.cache.clear();
    state.hits = 0;
    state.misses = 0;
    state.capacity_evictions = 0;
    Ok(Value::Null)
}

fn cold_bound(local_tokens: i64, fact_max: Option<f64>) -> i64 {
    match fact_max {
        Some(m) => (m * (local_tokens as f64)).ceil() as i64,
        None => local_tokens,
    }
}

pub fn op_measure_request(state: &mut UsageCacheState, payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let local_tokens = payload
        .get("local_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let owner_key = payload
        .get("owner_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ledger_obj = payload.get("ledger").and_then(Value::as_object);
    let ledger_encoding = ledger_obj
        .and_then(|l| l.get("encoding"))
        .and_then(Value::as_str);
    let encoding =
        ledger_encoding.or_else(|| payload.get("local_encoding").and_then(Value::as_str));

    let fact_obj = payload.get("fact").and_then(Value::as_object);
    let fact_matches = fact_obj.and_then(|f| {
        let f_enc = f.get("local_encoding").and_then(Value::as_str)?;
        let enc = encoding?;
        if f_enc != enc {
            return None;
        }
        let min = f.get("minimum").and_then(Value::as_f64)?;
        let max = f.get("maximum").and_then(Value::as_f64)?;
        Some((min, max))
    });

    let cold = cold_bound(local_tokens, fact_matches.map(|(_, max)| max));
    let family = token_unit_family(model);

    if let Some(lobj) = ledger_obj {
        let lenc = lobj.get("encoding").and_then(Value::as_str).unwrap_or("");
        if !owner_key.is_empty() {
            if let Some(anchor) = state.get_and_touch(owner_key, model) {
                if anchor.encoding == lenc {
                    let ledger_entries = parse_entries(lobj.get("entries"));
                    let opaque_set: HashSet<String> = lobj
                        .get("opaque")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();

                    let index = anchor.index();
                    let mut used: HashMap<&str, i64> = HashMap::new();
                    let mut added: i64 = 0;
                    let mut replays = false;
                    for (identity, tokens) in &ledger_entries {
                        let known = index.get(identity.as_str());
                        let consumed = used.get(identity.as_str()).copied().unwrap_or(0);
                        if let Some(&(occ, _)) = known {
                            if consumed < occ {
                                used.insert(identity.as_str(), consumed + 1);
                                continue;
                            }
                        }
                        added += *tokens;
                        if opaque_set.contains(identity) {
                            replays = true;
                        }
                    }
                    let mut removed: i64 = 0;
                    for (identity, &(occ, tokens)) in &index {
                        let u = used.get(identity).copied().unwrap_or(0);
                        removed += tokens * (occ - u);
                    }

                    let observed =
                        (anchor.provider_tokens as f64) / (anchor.local_tokens.max(1) as f64);
                    let high = fact_matches.map(|(_, m)| m).unwrap_or(1.0).max(observed);
                    let low = fact_matches.map(|(m, _)| m).unwrap_or(1.0).min(observed);
                    let opaque = if replays {
                        anchor.opaque_replay_tokens
                    } else {
                        0
                    };
                    let anchored = (anchor.provider_tokens + (high * (added as f64)).ceil() as i64
                        - (low * (removed as f64)).floor() as i64
                        + opaque)
                        .max(0);
                    let exceeds = fact_matches.is_some()
                        && anchor.provider_tokens
                            > cold_bound(anchor.local_tokens, fact_matches.map(|(_, m)| m));

                    if fact_matches.is_none() || exceeds || anchored <= cold + opaque {
                        return Ok(json!({
                            "tokens": anchored,
                            "model": model,
                            "source": SOURCE_PROVIDER_COUNT,
                            "local_tokens": local_tokens,
                            "cold_bound_tokens": cold,
                            "family": family,
                            "bounded": fact_matches.is_some(),
                            "provider_tokens": anchor.provider_tokens,
                            "opaque_tokens": opaque,
                            "exceeds": exceeds,
                            "anchor_provider_tokens": anchor.provider_tokens,
                            "anchor_local_tokens": anchor.local_tokens,
                        }));
                    }
                    if opaque > 0 {
                        return Ok(json!({
                            "tokens": cold + opaque,
                            "model": model,
                            "source": SOURCE_MEASURED_BOUND,
                            "local_tokens": local_tokens,
                            "cold_bound_tokens": cold,
                            "family": family,
                            "bounded": true,
                            "provider_tokens": Value::Null,
                            "opaque_tokens": opaque,
                            "exceeds": exceeds,
                            "anchor_provider_tokens": anchor.provider_tokens,
                            "anchor_local_tokens": anchor.local_tokens,
                        }));
                    }
                }
            }
        }
    }

    Ok(json!({
        "tokens": cold,
        "model": model,
        "source": if fact_matches.is_some() { SOURCE_MEASURED_BOUND } else { SOURCE_LOCAL_UNBOUNDED },
        "local_tokens": local_tokens,
        "cold_bound_tokens": cold,
        "family": family,
        "bounded": fact_matches.is_some(),
        "provider_tokens": Value::Null,
        "opaque_tokens": 0,
        "exceeds": false,
    }))
}

pub fn op_measure_body(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let local_tokens = payload
        .get("local_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let encoding = crate::token_counter::backends::encoding_for_model(model);
    let fact_max = payload
        .get("fact")
        .and_then(Value::as_object)
        .and_then(|f| {
            if f.get("local_encoding").and_then(Value::as_str) != Some(encoding) {
                return None;
            }
            f.get("maximum").and_then(Value::as_f64)
        });
    let cold = cold_bound(local_tokens, fact_max);
    let family = token_unit_family(model);

    if let Some(adm) = payload.get("admitted").and_then(Value::as_object) {
        if adm.get("model").and_then(Value::as_str) == Some(model) {
            let high = fact_max.unwrap_or(1.0);
            let adm_tokens = adm.get("tokens").and_then(Value::as_i64).unwrap_or(0);
            let adm_local = adm.get("local_tokens").and_then(Value::as_i64).unwrap_or(0);
            let opaque = adm
                .get("opaque_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let adm_source = adm
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or(SOURCE_LOCAL_UNBOUNDED);
            let delta = (local_tokens - adm_local).max(0);
            let tokens = adm_tokens + (high * (delta as f64)).ceil() as i64;
            if fact_max.is_none() || tokens <= cold + opaque || adm_source == SOURCE_PROVIDER_COUNT
            {
                return Ok(json!({
                    "tokens": tokens,
                    "model": model,
                    "source": adm_source,
                    "local_tokens": local_tokens,
                    "cold_bound_tokens": cold,
                    "family": family,
                    "bounded": fact_max.is_some(),
                    "provider_tokens": adm.get("provider_tokens").cloned().unwrap_or(Value::Null),
                    "opaque_tokens": opaque,
                }));
            }
            return Ok(json!({
                "tokens": cold + opaque,
                "model": model,
                "source": SOURCE_MEASURED_BOUND,
                "local_tokens": local_tokens,
                "cold_bound_tokens": cold,
                "family": family,
                "bounded": true,
                "provider_tokens": Value::Null,
                "opaque_tokens": opaque,
            }));
        }
    }

    Ok(json!({
        "tokens": cold,
        "model": model,
        "source": if fact_max.is_some() { SOURCE_MEASURED_BOUND } else { SOURCE_LOCAL_UNBOUNDED },
        "local_tokens": local_tokens,
        "cold_bound_tokens": cold,
        "family": family,
        "bounded": fact_max.is_some(),
        "provider_tokens": Value::Null,
        "opaque_tokens": 0,
    }))
}
