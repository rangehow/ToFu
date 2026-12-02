//! Stateful metadata & reclamation planner for `CompletedTranslationCache` and
//! `_FrozenCache` (`lib/translate/_completed_cache.py`).
//!
//! Python retains the anonymous `TemporaryFile` / `os.dup` / `pread` byte I/O so
//! zero text payloads ever cross IPC; Rust owns all range indexing, key identity
//! (`int` vs `str`), live/stored byte accounting, snapshot freezing, and
//! reclamation planning.

use crate::error::{StudioError, StudioResult};
use crate::translate::text_ratios::TaggedKey;
use crate::util::req_str;
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Field {
    Originals,
    Translations,
}

impl Field {
    fn parse(s: &str) -> StudioResult<Self> {
        match s {
            "originals" => Ok(Self::Originals),
            "translations" => Ok(Self::Translations),
            _ => Err(StudioError::value_error("unknown translation cache field")),
        }
    }

    fn idx(self) -> usize {
        match self {
            Self::Originals => 0,
            Self::Translations => 1,
        }
    }
}

#[derive(Default)]
struct CompletedCacheState {
    ranges: IndexMap<(Field, TaggedKey), (u64, u64)>,
    counts: [usize; 2],
    live_bytes: u64,
    stored_bytes: u64,
    file_open: bool,
}

impl CompletedCacheState {
    fn publish(&mut self, field: Field, key: TaggedKey, offset: u64, length: u64) {
        let identity = (field, key);
        if let Some(&(_, prev_len)) = self.ranges.get(&identity) {
            self.live_bytes = self.live_bytes + length - prev_len;
        } else {
            self.counts[field.idx()] += 1;
            self.live_bytes += length;
        }
        self.ranges.insert(identity, (offset, length));
    }

    fn plan_reclaim(&mut self) -> Value {
        if !self.file_open {
            return json!({"action": "none"});
        }
        if self.ranges.is_empty() {
            self.file_open = false;
            self.stored_bytes = 0;
            return json!({"action": "close"});
        }
        if self.stored_bytes <= self.live_bytes.saturating_mul(2) {
            return json!({"action": "none"});
        }
        let entries: Vec<[u64; 2]> = self
            .ranges
            .values()
            .map(|&(offset, length)| [offset, length])
            .collect();
        json!({
            "action": "compact",
            "entries": entries,
        })
    }

    fn snapshot(&self) -> Value {
        json!({
            "originals": self.counts[Field::Originals.idx()],
            "translations": self.counts[Field::Translations.idx()],
            "liveBytes": self.live_bytes,
            "fileBytes": self.stored_bytes,
            "fileOpen": self.file_open,
        })
    }
}

struct FrozenCacheState {
    ranges: IndexMap<(Field, TaggedKey), (u64, u64)>,
    counts: [usize; 2],
}

#[derive(Default)]
pub struct CompletedCacheRegistry {
    next_handle: u64,
    caches: HashMap<u64, CompletedCacheState>,
    frozen: HashMap<u64, FrozenCacheState>,
}

impl CompletedCacheRegistry {
    fn alloc_handle(&mut self) -> u64 {
        self.next_handle += 1;
        self.next_handle
    }

    fn get_cache(&self, payload: &Value) -> StudioResult<&CompletedCacheState> {
        let h = req_handle(payload)?;
        self.caches
            .get(&h)
            .ok_or_else(|| StudioError::key_error(format!("unknown completed cache handle {h}")))
    }

    fn get_cache_mut(&mut self, payload: &Value) -> StudioResult<&mut CompletedCacheState> {
        let h = req_handle(payload)?;
        self.caches
            .get_mut(&h)
            .ok_or_else(|| StudioError::key_error(format!("unknown completed cache handle {h}")))
    }

    fn get_frozen(&self, payload: &Value) -> StudioResult<&FrozenCacheState> {
        let h = req_handle(payload)?;
        self.frozen
            .get(&h)
            .ok_or_else(|| StudioError::key_error(format!("unknown frozen cache handle {h}")))
    }

    fn get_frozen_mut(&mut self, payload: &Value) -> StudioResult<&mut FrozenCacheState> {
        let h = req_handle(payload)?;
        self.frozen
            .get_mut(&h)
            .ok_or_else(|| StudioError::key_error(format!("unknown frozen cache handle {h}")))
    }

    pub fn op_new(&mut self) -> StudioResult<Value> {
        let h = self.alloc_handle();
        self.caches.insert(h, CompletedCacheState::default());
        Ok(json!({"handle": h}))
    }

    pub fn op_drop(&mut self, payload: &Value) -> StudioResult<Value> {
        if let Ok(h) = req_handle(payload) {
            self.caches.remove(&h);
        }
        Ok(json!(true))
    }

    pub fn op_validate_field(&self, payload: &Value) -> StudioResult<Value> {
        let _ = Field::parse(req_str(payload, "field")?)?;
        Ok(json!(true))
    }

    pub fn op_put_pair(&mut self, payload: &Value) -> StudioResult<Value> {
        let key = req_key(payload)?;
        let orig_offset = req_u64(payload, "orig_offset")?;
        let orig_len = req_u64(payload, "orig_len")?;
        let trans_offset = req_u64(payload, "trans_offset")?;
        let trans_len = req_u64(payload, "trans_len")?;
        let stored_bytes = req_u64(payload, "stored_bytes")?;

        let cache = self.get_cache_mut(payload)?;
        cache.file_open = true;
        cache.stored_bytes = stored_bytes;
        cache.publish(Field::Originals, key.clone(), orig_offset, orig_len);
        cache.publish(Field::Translations, key, trans_offset, trans_len);
        Ok(cache.plan_reclaim())
    }

    pub fn op_set(&mut self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let key = req_key(payload)?;
        let offset = req_u64(payload, "offset")?;
        let length = req_u64(payload, "length")?;
        let stored_bytes = req_u64(payload, "stored_bytes")?;

        let cache = self.get_cache_mut(payload)?;
        cache.file_open = true;
        cache.stored_bytes = stored_bytes;
        cache.publish(field, key, offset, length);
        Ok(cache.plan_reclaim())
    }

    pub fn op_set_stored_bytes(&mut self, payload: &Value) -> StudioResult<Value> {
        let stored_bytes = req_u64(payload, "stored_bytes")?;
        let cache = self.get_cache_mut(payload)?;
        cache.file_open = true;
        cache.stored_bytes = stored_bytes;
        Ok(json!(true))
    }

    pub fn op_get_range(&self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let key = req_key(payload)?;
        let cache = self.get_cache(payload)?;
        let &(offset, length) = cache
            .ranges
            .get(&(field, key.clone()))
            .ok_or_else(|| StudioError::key_error(key.as_display_string()))?;
        Ok(json!([offset, length]))
    }

    pub fn op_delete(&mut self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let key = req_key(payload)?;
        let cache = self.get_cache_mut(payload)?;
        let (_, length) = cache
            .ranges
            .shift_remove(&(field, key.clone()))
            .ok_or_else(|| StudioError::key_error(key.as_display_string()))?;
        cache.counts[field.idx()] -= 1;
        cache.live_bytes -= length;
        Ok(cache.plan_reclaim())
    }

    pub fn op_clear_field(&mut self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let cache = self.get_cache_mut(payload)?;
        let mut removed_bytes: u64 = 0;
        cache.ranges.retain(|(f, _), &mut (_, len)| {
            if *f == field {
                removed_bytes += len;
                false
            } else {
                true
            }
        });
        cache.live_bytes = cache.live_bytes.saturating_sub(removed_bytes);
        cache.counts[field.idx()] = 0;
        Ok(cache.plan_reclaim())
    }

    pub fn op_clear(&mut self, payload: &Value) -> StudioResult<Value> {
        let cache = self.get_cache_mut(payload)?;
        cache.ranges.clear();
        cache.counts = [0, 0];
        cache.live_bytes = 0;
        Ok(cache.plan_reclaim())
    }

    pub fn op_commit_reclaim(&mut self, payload: &Value) -> StudioResult<Value> {
        let offsets = payload
            .get("offsets")
            .and_then(Value::as_array)
            .ok_or_else(|| StudioError::value_error("missing 'offsets' array"))?;
        let cache = self.get_cache_mut(payload)?;
        if offsets.len() != cache.ranges.len() {
            return Err(StudioError::value_error("reclaim offset count mismatch"));
        }
        for ((_, (offset, _)), new_off_val) in cache.ranges.iter_mut().zip(offsets.iter()) {
            *offset = new_off_val
                .as_u64()
                .ok_or_else(|| StudioError::value_error("invalid reclaim offset"))?;
        }
        cache.stored_bytes = cache.live_bytes;
        Ok(json!(true))
    }

    pub fn op_contains(&self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let key = req_key(payload)?;
        let cache = self.get_cache(payload)?;
        Ok(json!(cache.ranges.contains_key(&(field, key))))
    }

    pub fn op_len(&self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let cache = self.get_cache(payload)?;
        Ok(json!(cache.counts[field.idx()]))
    }

    pub fn op_keys(&self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let cache = self.get_cache(payload)?;
        let keys: Vec<Value> = cache
            .ranges
            .keys()
            .filter_map(|(f, k)| {
                if *f == field {
                    Some(k.to_value())
                } else {
                    None
                }
            })
            .collect();
        Ok(Value::Array(keys))
    }

    pub fn op_snapshot(&self, payload: &Value) -> StudioResult<Value> {
        let cache = self.get_cache(payload)?;
        Ok(cache.snapshot())
    }

    pub fn op_freeze(&mut self, payload: &Value) -> StudioResult<Value> {
        let cache = self.get_cache(payload)?;
        let has_entries = !cache.ranges.is_empty();
        let frozen = FrozenCacheState {
            ranges: cache.ranges.clone(),
            counts: cache.counts,
        };
        let fh = self.alloc_handle();
        self.frozen.insert(fh, frozen);
        Ok(json!({
            "handle": fh,
            "has_entries": has_entries,
        }))
    }

    pub fn op_drop_frozen(&mut self, payload: &Value) -> StudioResult<Value> {
        if let Ok(h) = req_handle(payload) {
            self.frozen.remove(&h);
        }
        Ok(json!(true))
    }

    pub fn op_frozen_get_range(&self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let key = req_key(payload)?;
        let frozen = self.get_frozen(payload)?;
        let &(offset, length) = frozen
            .ranges
            .get(&(field, key.clone()))
            .ok_or_else(|| StudioError::key_error(key.as_display_string()))?;
        Ok(json!([offset, length]))
    }

    pub fn op_frozen_contains(&self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let key = req_key(payload)?;
        let frozen = self.get_frozen(payload)?;
        Ok(json!(frozen.ranges.contains_key(&(field, key))))
    }

    pub fn op_frozen_len(&self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let frozen = self.get_frozen(payload)?;
        Ok(json!(frozen.counts[field.idx()]))
    }

    pub fn op_frozen_keys(&self, payload: &Value) -> StudioResult<Value> {
        let field = Field::parse(req_str(payload, "field")?)?;
        let frozen = self.get_frozen(payload)?;
        let keys: Vec<Value> = frozen
            .ranges
            .keys()
            .filter_map(|(f, k)| {
                if *f == field {
                    Some(k.to_value())
                } else {
                    None
                }
            })
            .collect();
        Ok(Value::Array(keys))
    }

    pub fn op_frozen_clear(&mut self, payload: &Value) -> StudioResult<Value> {
        let frozen = self.get_frozen_mut(payload)?;
        frozen.ranges.clear();
        frozen.counts = [0, 0];
        Ok(json!(true))
    }
}

fn req_handle(payload: &Value) -> StudioResult<u64> {
    payload
        .get("handle")
        .and_then(Value::as_u64)
        .ok_or_else(|| StudioError::value_error("missing u64 field 'handle'"))
}

fn req_u64(payload: &Value, key: &str) -> StudioResult<u64> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| StudioError::value_error(format!("missing u64 field '{key}'")))
}

fn req_key(payload: &Value) -> StudioResult<TaggedKey> {
    let v = payload
        .get("key")
        .ok_or_else(|| StudioError::value_error("missing field 'key'"))?;
    TaggedKey::from_value(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_completed_cache_lifecycle_and_freeze() {
        let mut reg = CompletedCacheRegistry::default();
        let h = reg.op_new().unwrap()["handle"].as_u64().unwrap();

        let p1 = reg
            .op_put_pair(&json!({
                "handle": h, "key": ["i", 1],
                "orig_offset": 0, "orig_len": 10,
                "trans_offset": 10, "trans_len": 20,
                "stored_bytes": 30,
            }))
            .unwrap();
        assert_eq!(p1["action"], "none");

        // Int key 1 and str key "1" are distinct.
        assert_eq!(
            reg.op_contains(&json!({"handle": h, "field": "originals", "key": ["i", 1]}))
                .unwrap(),
            json!(true)
        );
        assert_eq!(
            reg.op_contains(&json!({"handle": h, "field": "originals", "key": ["s", "1"]}))
                .unwrap(),
            json!(false)
        );

        let frozen = reg.op_freeze(&json!({"handle": h})).unwrap();
        let fh = frozen["handle"].as_u64().unwrap();
        assert_eq!(frozen["has_entries"], json!(true));

        // Trigger compaction by replacing key 1 with high stored_bytes.
        let p2 = reg
            .op_put_pair(&json!({
                "handle": h, "key": ["i", 1],
                "orig_offset": 30, "orig_len": 10,
                "trans_offset": 40, "trans_len": 20,
                "stored_bytes": 90,
            }))
            .unwrap();
        assert_eq!(p2["action"], "compact");
        assert_eq!(p2["entries"], json!([[30, 10], [40, 20]]));
        reg.op_commit_reclaim(&json!({"handle": h, "offsets": [0, 10]}))
            .unwrap();
        assert_eq!(
            reg.op_snapshot(&json!({"handle": h})).unwrap()["fileBytes"],
            json!(30)
        );

        // Frozen handle still sees original offset (0, 10).
        assert_eq!(
            reg.op_frozen_get_range(&json!({"handle": fh, "field": "originals", "key": ["i", 1]}))
                .unwrap(),
            json!([0, 10])
        );

        // Clearing live cache plans file close.
        let clr = reg.op_clear(&json!({"handle": h})).unwrap();
        assert_eq!(clr["action"], "close");
        assert_eq!(
            reg.op_snapshot(&json!({"handle": h})).unwrap()["fileOpen"],
            json!(false)
        );
    }
}
