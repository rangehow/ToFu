//! Conversation-sticky routing recency map, salted key-name hashing, and
//! pick-decision diagnostics.
//!
//! Pure-Rust authority for `lib/llm_dispatch/conv_affinity.py`.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const MAX_ENTRIES: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum AffinityKey {
    Unscoped(String),
    Scoped(String, String),
}

impl AffinityKey {
    pub fn from_parts(conv_id: &str, route_key: &str) -> Self {
        if route_key.is_empty() {
            Self::Unscoped(conv_id.to_owned())
        } else {
            Self::Scoped(conv_id.to_owned(), route_key.to_owned())
        }
    }

    pub fn matches_scope(&self, scope_id: &str) -> bool {
        match self {
            Self::Unscoped(c) => c == scope_id,
            Self::Scoped(c, _) => c == scope_id,
        }
    }

    pub fn to_json_key(&self) -> Value {
        match self {
            Self::Unscoped(c) => json!(c),
            Self::Scoped(c, r) => json!([c, r]),
        }
    }

    pub fn from_json_key(v: &Value) -> Option<Self> {
        match v {
            Value::String(s) => Some(Self::Unscoped(s.clone())),
            Value::Array(arr) if arr.len() == 2 => {
                let c = arr[0].as_str()?;
                let r = arr[1].as_str()?;
                Some(Self::Scoped(c.to_owned(), r.to_owned()))
            }
            _ => None,
        }
    }
}

/// Salted, truncated SHA-256 hash of a key name for probe diagnostics.
pub fn hash_key(key_name: Option<&str>) -> String {
    let Some(name) = key_name else {
        return String::new();
    };
    if name.is_empty() {
        return String::new();
    }
    let mut hasher = Sha256::new();
    hasher.update(b"tofu-cache-probe:");
    hasher.update(name.as_bytes());
    let hex_str = hex::encode(hasher.finalize());
    hex_str[..12].to_owned()
}

pub fn build_pick_decision(
    preferred_key: Option<&str>,
    chosen_key: Option<&str>,
    fell_back: bool,
    cooldown_remaining_s: Option<f64>,
) -> Value {
    json!({
        "preferred_key_hash": hash_key(preferred_key),
        "chosen_key_hash": hash_key(chosen_key),
        "affinity_fell_back": fell_back,
        "cooldown_remaining_s": cooldown_remaining_s,
    })
}

#[derive(Clone, Debug, Default)]
pub struct ConvAffinityStore {
    entries: BTreeMap<AffinityKey, (String, f64)>,
}

impl ConvAffinityStore {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    pub fn prune(&mut self, now: f64, ttl_s: f64) {
        self.entries.retain(|_, (_, ts)| now - *ts <= ttl_s);
        if self.entries.len() > MAX_ENTRIES {
            let mut ordered: Vec<(AffinityKey, f64)> = self
                .entries
                .iter()
                .map(|(k, (_, ts))| (k.clone(), *ts))
                .collect();
            ordered.sort_by(|a, b| a.1.total_cmp(&b.1));
            let excess = self.entries.len() - MAX_ENTRIES;
            for (k, _) in ordered.into_iter().take(excess) {
                self.entries.remove(&k);
            }
        }
    }

    pub fn get_preferred_key(
        &mut self,
        conv_id: &str,
        route_key: &str,
        now: f64,
        ttl_s: f64,
    ) -> Option<String> {
        if conv_id.is_empty() {
            return None;
        }
        let key = AffinityKey::from_parts(conv_id, route_key);
        let (key_name, ts) = self.entries.get(&key)?.clone();
        if now - ts > ttl_s {
            self.entries.remove(&key);
            return None;
        }
        Some(key_name)
    }

    pub fn record_conv_key(
        &mut self,
        conv_id: &str,
        key_name: &str,
        route_key: &str,
        now: f64,
        ttl_s: f64,
    ) {
        if conv_id.is_empty() || key_name.is_empty() {
            return;
        }
        self.entries.insert(
            AffinityKey::from_parts(conv_id, route_key),
            (key_name.to_owned(), now),
        );
        if !route_key.is_empty() {
            self.entries.insert(
                AffinityKey::Unscoped(conv_id.to_owned()),
                (key_name.to_owned(), now),
            );
        }
        if self.entries.len() > MAX_ENTRIES {
            self.prune(now, ttl_s);
        }
    }

    pub fn clear_scope(&mut self, scope_id: &str) {
        self.entries.retain(|k, _| !k.matches_scope(scope_id));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get_raw(&self, key: &AffinityKey) -> Option<(String, f64)> {
        self.entries.get(key).cloned()
    }

    pub fn set_raw(&mut self, key: AffinityKey, key_name: String, ts: f64) {
        self.entries.insert(key, (key_name, ts));
    }

    pub fn remove_raw(&mut self, key: &AffinityKey) -> Option<(String, f64)> {
        self.entries.remove(key)
    }

    pub fn items_json(&self) -> Vec<Value> {
        self.entries
            .iter()
            .map(|(k, (v, ts))| json!([k.to_json_key(), [v, ts]]))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_lookup_never_falls_back_to_unscoped_alias() {
        let mut store = ConvAffinityStore::new();
        store.record_conv_key("conv1", "key_a", "model_a", 100.0, 1800.0);
        assert_eq!(
            store
                .get_preferred_key("conv1", "model_a", 110.0, 1800.0)
                .as_deref(),
            Some("key_a")
        );
        assert_eq!(
            store.get_preferred_key("conv1", "model_b", 110.0, 1800.0),
            None
        );
        assert_eq!(
            store
                .get_preferred_key("conv1", "", 110.0, 1800.0)
                .as_deref(),
            Some("key_a")
        );
        store.clear_scope("conv1");
        assert!(store.is_empty());
    }

    #[test]
    fn hash_key_is_12_hex_chars() {
        let h = hash_key(Some("key_0"));
        assert_eq!(h.len(), 12);
        assert_eq!(hash_key(None), "");
        assert_eq!(hash_key(Some("")), "");
    }
}
