//! Stateful pure-Rust `PushHubState` registry for local clients, channel/task
//! subscriptions, owner-scoped delivery planning, and bus health snapshots.
//!
//! Mirrors `lib/agent_core/push.py::PushHub`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::push::{require_owner_user_id, strip_internal_frame_keys};
use crate::CoreError;

#[derive(Debug, Default)]
pub struct PushHubState {
    draining: bool,
    /// Registered live client IDs -> owner user_id string.
    clients: HashMap<u64, String>,
    /// All known client IDs (including unregistered subscribers like front-door proxies) -> owner.
    client_owners: HashMap<u64, String>,
    /// channel -> task_id -> set of client IDs.
    subscriptions: BTreeMap<String, BTreeMap<String, BTreeSet<u64>>>,
}

impl PushHubState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_draining(&mut self, draining: bool) -> Value {
        self.draining = draining;
        let mut client_ids: Vec<u64> = self.clients.keys().copied().collect();
        client_ids.sort_unstable();
        json!({
            "draining": self.draining,
            "client_ids": client_ids,
        })
    }

    pub fn register(&mut self, client_id: u64, user_id: &Value) -> Result<Value, CoreError> {
        let owner = require_owner_user_id(user_id)?;
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.clients.entry(client_id) {
            e.insert(owner.clone());
            self.client_owners.insert(client_id, owner);
            return Ok(json!({
                "registered": true,
                "total": self.clients.len(),
            }));
        }
        if self.draining {
            return Ok(json!({
                "registered": false,
                "total": self.clients.len(),
            }));
        }
        self.clients.insert(client_id, owner.clone());
        self.client_owners.insert(client_id, owner);
        Ok(json!({
            "registered": true,
            "total": self.clients.len(),
        }))
    }

    pub fn unregister(&mut self, client_id: u64) -> Value {
        self.clients.remove(&client_id);
        self.client_owners.remove(&client_id);
        let mut emptied: Vec<Value> = Vec::new();
        let mut empty_channels: Vec<String> = Vec::new();
        for (channel, channel_subs) in &mut self.subscriptions {
            let mut empty_tasks: Vec<String> = Vec::new();
            for (task_id, task_clients) in channel_subs.iter_mut() {
                if task_clients.remove(&client_id) && task_clients.is_empty() {
                    emptied.push(json!([channel, task_id]));
                    empty_tasks.push(task_id.clone());
                }
            }
            for tid in empty_tasks {
                channel_subs.remove(&tid);
            }
            if channel_subs.is_empty() {
                empty_channels.push(channel.clone());
            }
        }
        for ch in empty_channels {
            self.subscriptions.remove(&ch);
        }
        json!({
            "emptied": emptied,
            "total": self.clients.len(),
        })
    }

    pub fn subscribe(
        &mut self,
        client_id: u64,
        user_id: &Value,
        channel: &str,
        task_id: &str,
    ) -> Result<Value, CoreError> {
        let owner = if user_id.is_null() {
            self.client_owners
                .get(&client_id)
                .cloned()
                .unwrap_or_default()
        } else {
            require_owner_user_id(user_id)?
        };
        if !owner.is_empty() {
            self.client_owners.insert(client_id, owner);
        }
        self.subscriptions
            .entry(channel.to_owned())
            .or_default()
            .entry(task_id.to_owned())
            .or_default()
            .insert(client_id);
        Ok(json!({
            "channel": channel,
            "task_id": task_id,
        }))
    }

    pub fn unsubscribe(&mut self, client_id: u64, channel: &str, task_id: &str) -> Value {
        let mut emptied = false;
        if let Some(channel_subs) = self.subscriptions.get_mut(channel) {
            if let Some(task_clients) = channel_subs.get_mut(task_id) {
                task_clients.remove(&client_id);
                if task_clients.is_empty() {
                    emptied = true;
                    channel_subs.remove(task_id);
                }
            }
            if channel_subs.is_empty() {
                self.subscriptions.remove(channel);
            }
        }
        json!({ "emptied": emptied })
    }

    pub fn has_subscriber(&self, channel: &str, user_id: &Value) -> Result<bool, CoreError> {
        let owner = require_owner_user_id(user_id)?;
        let Some(channel_subs) = self.subscriptions.get(channel) else {
            return Ok(false);
        };
        for clients in channel_subs.values() {
            for cid in clients {
                if self.client_owners.get(cid).map(String::as_str) == Some(owner.as_str()) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn live_subscriptions(&self) -> Value {
        let mut live: Vec<Value> = Vec::new();
        for (channel, channel_subs) in &self.subscriptions {
            for (task_id, clients) in channel_subs {
                if !clients.is_empty() {
                    live.push(json!([channel, task_id]));
                }
            }
        }
        Value::Array(live)
    }

    pub fn plan_delivery(&self, frame: &Value) -> Value {
        let empty = Map::new();
        let fobj = frame.as_object().unwrap_or(&empty);
        let channel = fobj.get("channel").and_then(Value::as_str).unwrap_or("");
        let task_id = fobj.get("taskId").and_then(Value::as_str).unwrap_or("*");
        let owner_user_id = match fobj.get("_ownerUserId") {
            Some(Value::String(s)) => s.trim().to_owned(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        if owner_user_id.is_empty() {
            return json!({
                "rejected": true,
                "channel": channel,
                "task_id": task_id,
                "frame_type": fobj.get("type").cloned().unwrap_or(Value::Null),
            });
        }
        let mut target_set: HashSet<u64> = HashSet::new();
        if !self.draining {
            if let Some(channel_subs) = self.subscriptions.get(channel) {
                if let Some(exact) = channel_subs.get(task_id) {
                    target_set.extend(exact.iter().copied());
                }
                if let Some(wild) = channel_subs.get("*") {
                    target_set.extend(wild.iter().copied());
                }
            }
        }
        let mut targets: Vec<u64> = target_set
            .into_iter()
            .filter(|cid| {
                self.client_owners.get(cid).map(String::as_str) == Some(owner_user_id.as_str())
            })
            .collect();
        targets.sort_unstable();

        let latest_key = fobj
            .get("_latestValueKey")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let has_internal =
            fobj.contains_key("_ownerUserId") || fobj.contains_key("_latestValueKey");
        let clean_frame = if has_internal {
            Value::Object(strip_internal_frame_keys(fobj))
        } else {
            Value::Object(fobj.clone())
        };

        json!({
            "rejected": false,
            "channel": channel,
            "task_id": task_id,
            "target_client_ids": targets,
            "latest_key": latest_key,
            "clean_frame": clean_frame,
        })
    }

    pub fn build_health(&self, p: &Map<String, Value>) -> Value {
        let mut result = if let Some(bh) = p.get("bus_health").and_then(Value::as_object) {
            bh.clone()
        } else if p.get("has_bus").and_then(Value::as_bool).unwrap_or(false) {
            let mut m = Map::new();
            m.insert("backend".into(), Value::String("inproc".into()));
            m.insert("publisher_available".into(), Value::Bool(true));
            m.insert("subscriber_available".into(), Value::Bool(true));
            m.insert("reconnect_in_s".into(), json!(0.0));
            m
        } else {
            let mut m = Map::new();
            m.insert("backend".into(), Value::String("not_started".into()));
            m.insert("publisher_available".into(), Value::Bool(true));
            m.insert("subscriber_available".into(), Value::Bool(true));
            m.insert("reconnect_in_s".into(), json!(0.0));
            m
        };
        let local_clients = p
            .get("local_clients")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(self.clients.len());
        result.insert("local_clients".into(), Value::from(local_clients));
        result.insert(
            "connection_admission".into(),
            Value::String("demand".into()),
        );
        result.insert(
            "event_queue_items".into(),
            Value::from(
                p.get("event_queue_items")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            ),
        );
        result.insert(
            "event_retained_bytes".into(),
            Value::from(
                p.get("event_retained_bytes")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            ),
        );
        if let Some(fs) = p.get("frame_store_snapshot").and_then(Value::as_object) {
            for (k, v) in fs {
                result.insert(k.clone(), v.clone());
            }
        }
        Value::Object(result)
    }

    pub fn subscriptions_snapshot(&self) -> Value {
        let mut subs = Map::new();
        for (ch, tasks) in &self.subscriptions {
            let mut tmap = Map::new();
            for (tid, cids) in tasks {
                let arr: Vec<Value> = cids.iter().copied().map(Value::from).collect();
                tmap.insert(tid.clone(), Value::Array(arr));
            }
            subs.insert(ch.clone(), Value::Object(tmap));
        }
        json!({
            "draining": self.draining,
            "client_count": self.clients.len(),
            "subscriptions": Value::Object(subs),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_register_subscribe_deliver_and_prune() {
        let mut hub = PushHubState::new();
        assert_eq!(
            hub.register(1, &json!(10)).unwrap()["registered"],
            json!(true)
        );
        assert_eq!(
            hub.register(2, &json!(20)).unwrap()["registered"],
            json!(true)
        );
        hub.subscribe(1, &json!(10), "chat", "t1").unwrap();
        hub.subscribe(2, &json!(20), "chat", "*").unwrap();
        assert!(hub.has_subscriber("chat", &json!(10)).unwrap());
        assert!(!hub.has_subscriber("paper", &json!(10)).unwrap());

        let plan = hub.plan_delivery(&json!({
            "channel": "chat",
            "taskId": "t1",
            "_ownerUserId": "10",
            "_latestValueKey": "k",
            "type": "delta",
        }));
        assert_eq!(plan["rejected"], json!(false));
        assert_eq!(plan["target_client_ids"], json!([1]));
        assert_eq!(plan["latest_key"], json!("k"));
        assert!(plan["clean_frame"].get("_ownerUserId").is_none());

        let unreg = hub.unregister(1);
        assert_eq!(unreg["emptied"], json!([["chat", "t1"]]));
        assert!(!hub.has_subscriber("chat", &json!(10)).unwrap());

        let drain = hub.set_draining(true);
        assert_eq!(drain["client_ids"], json!([2]));
        assert_eq!(
            hub.register(3, &json!(10)).unwrap()["registered"],
            json!(false)
        );
    }
}
