#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/runtime_state_store.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{
    now_unix_secs, opt_bool, opt_f64, opt_str, random_unit_f64, req_f64, req_i64, req_str,
    req_str_vec, req_u64,
};
use serde_json::{json, Value};
use std::collections::HashMap;

const CLEANUP_INTERVAL_SECS: f64 = 300.0;

#[derive(Debug, Default)]
struct InProcStore {
    leases: HashMap<(String, String), f64>,
    values: HashMap<(String, String), (String, f64)>,
    last_cleanup: f64,
}

impl InProcStore {
    fn purge(&mut self, now: f64) {
        if now - self.last_cleanup <= CLEANUP_INTERVAL_SECS {
            return;
        }
        self.last_cleanup = now;
        self.leases.retain(|_, exp| *exp > now);
        self.values.retain(|_, (_, exp)| *exp > now);
    }

    fn acquire_lease(&mut self, kind: String, key: String, ttl: f64, now: f64) -> bool {
        self.purge(now);
        self.leases.insert((kind, key), now + ttl);
        true
    }

    fn acquire_slot(
        &mut self,
        kind: String,
        slot_key: String,
        limit: i64,
        ttl: f64,
        count_prefix: &str,
        now: f64,
    ) -> bool {
        if limit <= 0 {
            return self.acquire_lease(kind, slot_key, ttl, now);
        }
        self.purge(now);
        let live = self
            .leases
            .iter()
            .filter(|((k, key), &exp)| k == &kind && exp > now && key.starts_with(count_prefix))
            .count();
        let already_held = self
            .leases
            .get(&(kind.clone(), slot_key.clone()))
            .copied()
            .unwrap_or(0.0)
            > now;
        if !already_held && live >= (limit as usize) {
            return false;
        }
        self.leases.insert((kind, slot_key), now + ttl);
        true
    }

    fn release_lease(&mut self, kind: &str, key: &str) {
        self.leases.remove(&(kind.to_string(), key.to_string()));
    }

    fn refresh_lease(&mut self, kind: String, key: String, ttl: f64, now: f64) -> bool {
        let was_live = self
            .leases
            .get(&(kind.clone(), key.clone()))
            .copied()
            .map(|exp| exp > now)
            .unwrap_or(false);
        self.leases.insert((kind, key), now + ttl);
        was_live
    }

    fn count(&self, kind: &str, key_prefix: &str, now: f64) -> usize {
        self.leases
            .iter()
            .filter(|((k, key), &exp)| k == kind && exp > now && key.starts_with(key_prefix))
            .count()
    }

    fn live_keys(&self, kind: &str, key_prefix: &str, now: f64) -> Vec<String> {
        self.leases
            .iter()
            .filter(|((k, key), &exp)| k == kind && exp > now && key.starts_with(key_prefix))
            .map(|((_, key), _)| key.clone())
            .collect()
    }

    fn heartbeat(&mut self, kind: &str, keys: Vec<String>, ttl: f64, now: f64) {
        for key in keys {
            self.leases.insert((kind.to_string(), key), now + ttl);
        }
    }

    fn set_value(&mut self, kind: String, key: String, value: String, ttl: f64, now: f64) {
        self.purge(now);
        self.values.insert((kind, key), (value, now + ttl));
    }

    fn get_value(&self, kind: &str, key: &str, now: f64) -> Option<String> {
        let (v, exp) = self.values.get(&(kind.to_string(), key.to_string()))?;
        if *exp <= now {
            None
        } else {
            Some(v.clone())
        }
    }

    fn set_value_nx(
        &mut self,
        kind: String,
        key: String,
        value: String,
        ttl: f64,
        now: f64,
    ) -> bool {
        self.purge(now);
        let k = (kind, key);
        if let Some((_, exp)) = self.values.get(&k) {
            if *exp > now {
                return false;
            }
        }
        self.values.insert(k, (value, now + ttl));
        true
    }

    fn delete_value(&mut self, kind: &str, key: &str) {
        self.values.remove(&(kind.to_string(), key.to_string()));
    }
}

#[derive(Debug, Default)]
pub struct StateStoreState {
    next_id: u64,
    stores: HashMap<u64, InProcStore>,
}

impl StateStoreState {
    fn create(&mut self) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.stores.insert(id, InProcStore::default());
        id
    }

    fn drop_store(&mut self, id: u64) {
        self.stores.remove(&id);
    }

    fn store_mut(&mut self, id: u64) -> &mut InProcStore {
        self.stores.entry(id).or_default()
    }
}

pub fn dispatch(state: &mut StateStoreState, op: &str, payload: &Value) -> RpcResult<Value> {
    let now = opt_f64(payload, "now").unwrap_or_else(now_unix_secs);
    match op {
        "runtime.state_store.inproc_create" => {
            let id = state.create();
            Ok(json!({ "id": id }))
        }
        "runtime.state_store.inproc_drop" => {
            let id = req_u64(payload, "id")?;
            state.drop_store(id);
            Ok(Value::Null)
        }
        "runtime.state_store.acquire_lease" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?.to_string();
            let key = req_str(payload, "key")?.to_string();
            let ttl = req_f64(payload, "ttl")?;
            Ok(Value::Bool(
                state.store_mut(id).acquire_lease(kind, key, ttl, now),
            ))
        }
        "runtime.state_store.acquire_slot" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?.to_string();
            let slot_key = req_str(payload, "slot_key")?.to_string();
            let limit = req_i64(payload, "limit")?;
            let ttl = req_f64(payload, "ttl")?;
            let count_prefix = opt_str(payload, "count_prefix").unwrap_or("");
            Ok(Value::Bool(state.store_mut(id).acquire_slot(
                kind,
                slot_key,
                limit,
                ttl,
                count_prefix,
                now,
            )))
        }
        "runtime.state_store.release_slot" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let slot_key = req_str(payload, "slot_key")?;
            if let Some(store) = state.stores.get_mut(&id) {
                store.release_lease(kind, slot_key);
            }
            Ok(Value::Null)
        }
        "runtime.state_store.refresh_slots" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let slot_keys = req_str_vec(payload, "slot_keys")?;
            let ttl = req_f64(payload, "ttl")?;
            state.store_mut(id).heartbeat(kind, slot_keys, ttl, now);
            Ok(Value::Null)
        }
        "runtime.state_store.count_slots" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let count_prefix = opt_str(payload, "count_prefix").unwrap_or("");
            let n = state
                .stores
                .get(&id)
                .map(|s| s.count(kind, count_prefix, now))
                .unwrap_or(0);
            Ok(json!(n))
        }
        "runtime.state_store.live_slot_members" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let count_prefix = opt_str(payload, "count_prefix").unwrap_or("");
            let members = state
                .stores
                .get(&id)
                .map(|s| s.live_keys(kind, count_prefix, now))
                .unwrap_or_default();
            Ok(json!(members))
        }
        "runtime.state_store.refresh_lease" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?.to_string();
            let key = req_str(payload, "key")?.to_string();
            let ttl = req_f64(payload, "ttl")?;
            Ok(Value::Bool(
                state.store_mut(id).refresh_lease(kind, key, ttl, now),
            ))
        }
        "runtime.state_store.release_lease" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let key = req_str(payload, "key")?;
            if let Some(store) = state.stores.get_mut(&id) {
                store.release_lease(kind, key);
            }
            Ok(Value::Null)
        }
        "runtime.state_store.count" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let key_prefix = opt_str(payload, "key_prefix").unwrap_or("");
            let n = state
                .stores
                .get(&id)
                .map(|s| s.count(kind, key_prefix, now))
                .unwrap_or(0);
            Ok(json!(n))
        }
        "runtime.state_store.heartbeat" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let keys = req_str_vec(payload, "keys")?;
            let ttl = req_f64(payload, "ttl")?;
            state.store_mut(id).heartbeat(kind, keys, ttl, now);
            Ok(Value::Null)
        }
        "runtime.state_store.set_value" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?.to_string();
            let key = req_str(payload, "key")?.to_string();
            let value = req_str(payload, "value")?.to_string();
            let ttl = req_f64(payload, "ttl")?;
            state.store_mut(id).set_value(kind, key, value, ttl, now);
            Ok(Value::Null)
        }
        "runtime.state_store.get_value" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let key = req_str(payload, "key")?;
            let val = state
                .stores
                .get(&id)
                .and_then(|s| s.get_value(kind, key, now));
            Ok(match val {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "runtime.state_store.set_value_nx" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?.to_string();
            let key = req_str(payload, "key")?.to_string();
            let value = req_str(payload, "value")?.to_string();
            let ttl = req_f64(payload, "ttl")?;
            Ok(Value::Bool(
                state.store_mut(id).set_value_nx(kind, key, value, ttl, now),
            ))
        }
        "runtime.state_store.delete_value" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let key = req_str(payload, "key")?;
            if let Some(store) = state.stores.get_mut(&id) {
                store.delete_value(kind, key);
            }
            Ok(Value::Null)
        }
        "runtime.state_store.live_keys" => {
            let id = req_u64(payload, "id")?;
            let kind = req_str(payload, "kind")?;
            let key_prefix = opt_str(payload, "key_prefix").unwrap_or("");
            let keys = state
                .stores
                .get(&id)
                .map(|s| s.live_keys(kind, key_prefix, now))
                .unwrap_or_default();
            Ok(json!(keys))
        }
        "runtime.state_store.select_backend" => select_backend(payload),
        "runtime.state_store.redis_format_key" => {
            let ns = opt_str(payload, "ns").unwrap_or("tofu:rts");
            let kind = req_str(payload, "kind")?;
            let key = req_str(payload, "key")?;
            Ok(Value::String(format!("{ns}:{kind}:{key}")))
        }
        "runtime.state_store.redis_format_zcap_key" => {
            let ns = opt_str(payload, "ns").unwrap_or("tofu:rts");
            let kind = req_str(payload, "kind")?;
            let count_prefix = opt_str(payload, "count_prefix").unwrap_or("");
            Ok(Value::String(format!("{ns}:zcap:{kind}:{count_prefix}")))
        }
        "runtime.state_store.redis_filter_scan_keys" => {
            let keys = req_str_vec(payload, "keys")?;
            let ns = opt_str(payload, "ns").unwrap_or("tofu:rts");
            let kind = req_str(payload, "kind")?;
            let count = keys
                .iter()
                .filter(|k| !k.contains(":cnt:") && !k.contains(":meta:"))
                .count();
            let prefix = format!("{ns}:{kind}:");
            let prefix_chars = prefix.chars().count();
            let live_keys: Vec<String> = keys
                .iter()
                .map(|k| {
                    if let Some(rest) = k.strip_prefix(&prefix) {
                        rest.to_string()
                    } else {
                        k.chars().skip(prefix_chars).collect()
                    }
                })
                .collect();
            Ok(json!({ "count": count, "live_keys": live_keys }))
        }
        "runtime.state_store.redis_backoff_step" => redis_backoff_step(payload),
        "runtime.state_store.redis_health" => redis_health(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.state_store op: {op}"
        ))),
    }
}

fn select_backend(payload: &Value) -> RpcResult<Value> {
    let mode = opt_str(payload, "deployment_mode").unwrap_or("personal");
    let deployment_redis_url = opt_str(payload, "deployment_redis_url").unwrap_or("");
    let env_backend = opt_str(payload, "env_backend").unwrap_or("");

    let (desired, fail_open, redis_url, unknown_backend) = if mode == "distributed" {
        (
            "redis".to_string(),
            false,
            deployment_redis_url.to_string(),
            None,
        )
    } else {
        let trimmed = env_backend.trim().to_ascii_lowercase();
        let raw = if trimmed.is_empty() {
            "inproc".to_string()
        } else {
            trimmed
        };
        if raw != "inproc" && raw != "redis" {
            ("inproc".to_string(), true, String::new(), Some(raw))
        } else {
            (raw, true, String::new(), None)
        }
    };

    let policy = if fail_open { "open" } else { "closed" };
    let cache_key = format!("{desired}:{policy}");
    Ok(json!({
        "desired": desired,
        "fail_open": fail_open,
        "redis_url": redis_url,
        "policy": policy,
        "cache_key": cache_key,
        "unknown_backend": unknown_backend,
    }))
}

fn redis_backoff_step(payload: &Value) -> RpcResult<Value> {
    let now = req_f64(payload, "now")?;
    let retry_delay = req_f64(payload, "retry_delay")?;
    let retry_min = opt_f64(payload, "retry_min").unwrap_or(0.5);
    let retry_max = opt_f64(payload, "retry_max").unwrap_or(30.0);
    let last_warn_at = opt_f64(payload, "last_warn_at").unwrap_or(0.0);
    let warn_interval = opt_f64(payload, "warn_interval").unwrap_or(30.0);
    let operation = req_str(payload, "operation")?;
    let error = req_str(payload, "error")?;

    let jitter = opt_f64(payload, "jitter").unwrap_or(0.8 + 0.4 * random_unit_f64()?);
    let delay = retry_delay * jitter;
    let next_retry_at = now + delay.max(0.05);
    let next_retry_delay = retry_max.min(retry_min.max(retry_delay * 2.0));
    let last_error = format!("{operation}: {error}");
    let should_warn = (now - last_warn_at) >= warn_interval;
    let new_last_warn_at = if should_warn { now } else { last_warn_at };
    let reconnect_in = (next_retry_at - now).max(0.0);

    Ok(json!({
        "next_retry_at": next_retry_at,
        "retry_delay": next_retry_delay,
        "last_error": last_error,
        "should_warn": should_warn,
        "last_warn_at": new_last_warn_at,
        "reconnect_in": reconnect_in,
    }))
}

fn redis_health(payload: &Value) -> RpcResult<Value> {
    let has_client = opt_bool(payload, "has_client", false);
    let available = opt_bool(payload, "available", false);
    let next_retry_at = opt_f64(payload, "next_retry_at").unwrap_or(0.0);
    let now = req_f64(payload, "now")?;
    let retry_delay = opt_f64(payload, "retry_delay").unwrap_or(0.5);
    let last_error = opt_str(payload, "last_error").unwrap_or("");
    let fail_open = opt_bool(payload, "fail_open", true);

    Ok(json!({
        "backend": "redis",
        "available": has_client && available,
        "reconnect_in_s": (next_retry_at - now).max(0.0),
        "retry_delay_s": retry_delay,
        "last_error": last_error,
        "admission_failure_policy": if fail_open { "open" } else { "closed" },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inproc_acquire_slot_respects_limit_and_reacquire() {
        let mut st = StateStoreState::default();
        let id = dispatch(&mut st, "runtime.state_store.inproc_create", &json!({})).unwrap()["id"]
            .as_u64()
            .unwrap();
        for i in 0..3 {
            let ok = dispatch(
                &mut st,
                "runtime.state_store.acquire_slot",
                &json!({"id": id, "kind": "sse", "slot_key": format!("ip:1:s{i}"), "limit": 2, "ttl": 60.0, "count_prefix": "ip:1:", "now": 100.0}),
            )
            .unwrap();
            assert_eq!(ok, json!(i < 2));
        }
        // Re-acquiring an already held slot refreshes without blocking.
        let re = dispatch(
            &mut st,
            "runtime.state_store.acquire_slot",
            &json!({"id": id, "kind": "sse", "slot_key": "ip:1:s0", "limit": 2, "ttl": 60.0, "count_prefix": "ip:1:", "now": 105.0}),
        )
        .unwrap();
        assert_eq!(re, json!(true));
        // After expiry, slot is reclaimed.
        let cnt = dispatch(
            &mut st,
            "runtime.state_store.count",
            &json!({"id": id, "kind": "sse", "key_prefix": "ip:1:", "now": 200.0}),
        )
        .unwrap();
        assert_eq!(cnt, json!(0));
    }

    #[test]
    fn select_backend_handles_distributed_and_unknown() {
        let dist = select_backend(&json!({
            "deployment_mode": "distributed",
            "deployment_redis_url": "redis://host:6379/1",
            "env_backend": "inproc"
        }))
        .unwrap();
        assert_eq!(dist["desired"], "redis");
        assert_eq!(dist["fail_open"], false);
        assert_eq!(dist["cache_key"], "redis:closed");

        let bogus = select_backend(&json!({
            "deployment_mode": "personal",
            "env_backend": "bogus"
        }))
        .unwrap();
        assert_eq!(bogus["desired"], "inproc");
        assert_eq!(bogus["unknown_backend"], "bogus");
    }

    #[test]
    fn redis_filter_excludes_bookkeeping_keys() {
        let mut st = StateStoreState::default();
        let res = dispatch(
            &mut st,
            "runtime.state_store.redis_filter_scan_keys",
            &json!({
                "ns": "tofu:rts",
                "kind": "sub",
                "keys": ["tofu:rts:sub:a", "tofu:rts:sub::cnt:x", "tofu:rts:sub:b"]
            }),
        )
        .unwrap();
        assert_eq!(res["count"], 2);
        assert_eq!(res["live_keys"], json!(["a", ":cnt:x", "b"]));
    }
}
