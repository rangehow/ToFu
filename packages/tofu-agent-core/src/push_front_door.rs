//! Stateful pure-Rust `FrontDoorState` for the push front-door bridge session.
//!
//! Mirrors `lib/agent_core/push_front_door.py::FrontDoorBridgeSession`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::push::require_owner_user_id;

#[derive(Debug, Clone)]
struct BridgedSocket {
    user_id: String,
    rid: String,
    has_rpc: bool,
}

#[derive(Debug)]
pub struct FrontDoorState {
    capacity: usize,
    connected: bool,
    subscribers: BTreeSet<String>,
    sockets: BTreeMap<i64, BridgedSocket>,
    build_id: Option<String>,
}

impl FrontDoorState {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            connected: true,
            subscribers: BTreeSet::new(),
            sockets: BTreeMap::new(),
            build_id: None,
        }
    }

    fn check_backlog(&mut self, outbox_len: usize) -> bool {
        if outbox_len >= self.capacity {
            self.connected = false;
            true
        } else {
            false
        }
    }

    pub fn disconnect(&mut self, clear: bool) -> Value {
        self.connected = false;
        if clear {
            let owners: Vec<String> = self.subscribers.iter().cloned().collect();
            let socket_ids: Vec<i64> = self.sockets.keys().copied().collect();
            self.subscribers.clear();
            self.sockets.clear();
            json!({
                "connected": false,
                "subscriber_owners": owners,
                "socket_ids": socket_ids,
            })
        } else {
            json!({ "connected": false })
        }
    }

    pub fn forward_frame(
        &mut self,
        channel: &str,
        task_id: &str,
        user_id: &str,
        latest_key: Option<&str>,
        outbox_len: usize,
    ) -> Value {
        if !self.connected {
            return json!({ "enqueue": false, "backlog_full": false });
        }
        if self.check_backlog(outbox_len) {
            return json!({ "enqueue": false, "backlog_full": true });
        }
        let header = json!({
            "op": "frame",
            "channel": channel,
            "taskId": task_id,
            "userId": user_id,
            "latestKey": latest_key,
        });
        json!({
            "enqueue": true,
            "backlog_full": false,
            "header": header,
        })
    }

    pub fn forward_rpc(&mut self, socket_id: i64, encoded_text: &str, outbox_len: usize) -> Value {
        if !self.connected || !self.sockets.contains_key(&socket_id) {
            return json!({ "accepted": false, "enqueue": false, "backlog_full": false });
        }
        if self.check_backlog(outbox_len) {
            return json!({ "accepted": true, "enqueue": false, "backlog_full": true });
        }
        let header = json!({
            "op": "rpc",
            "socket": socket_id,
            "text": encoded_text,
        });
        json!({
            "accepted": true,
            "enqueue": true,
            "backlog_full": false,
            "header": header,
        })
    }

    pub fn update_build_id(&mut self, build_id: &str, outbox_len: usize) -> Value {
        if self.build_id.as_deref() == Some(build_id) {
            return json!({ "changed": false, "enqueue": false, "backlog_full": false });
        }
        self.build_id = Some(build_id.to_owned());
        if self.check_backlog(outbox_len) {
            return json!({ "changed": true, "enqueue": false, "backlog_full": true });
        }
        json!({
            "changed": true,
            "enqueue": true,
            "backlog_full": false,
            "header": {
                "op": "build_id",
                "buildId": build_id,
            },
        })
    }

    pub fn handle_op(&mut self, op: &Map<String, Value>, outbox_len: usize) -> Value {
        let kind = op.get("op").and_then(Value::as_str).unwrap_or("");
        match kind {
            "admit" => json!({ "action": "admit" }),
            "open" => {
                let sock_val = op.get("socket");
                let sock_id = sock_val.filter(|v| !v.is_boolean()).and_then(Value::as_i64);
                let Some(sid) = sock_id else {
                    return json!({ "action": "open", "valid": false });
                };
                let user_id = value_to_py_str(op.get("userId"));
                let rid = value_to_py_str(op.get("rid"));
                self.sockets.insert(
                    sid,
                    BridgedSocket {
                        user_id: user_id.clone(),
                        rid: rid.clone(),
                        has_rpc: false,
                    },
                );
                json!({
                    "action": "open",
                    "valid": true,
                    "socket_id": sid,
                    "user_id": user_id,
                    "rid": rid,
                })
            }
            "close" => {
                let sid = op
                    .get("socket")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64);
                let Some(sock) = sid.and_then(|id| self.sockets.remove(&id)) else {
                    return json!({ "action": "close", "found": false });
                };
                json!({
                    "action": "close",
                    "found": true,
                    "socket_id": sid.unwrap(),
                    "rid": sock.rid,
                    "had_rpc": sock.has_rpc,
                })
            }
            "subscribe" => {
                let owner_res = require_owner_user_id(op.get("userId").unwrap_or(&Value::Null));
                let (owner, is_new_sub) = match owner_res {
                    Ok(o) => {
                        let is_new = self.subscribers.insert(o.clone());
                        (Some(o), is_new)
                    }
                    Err(_) => (None, false),
                };
                let backlog_full = self.check_backlog(outbox_len);
                json!({
                    "action": "subscribe",
                    "owner": owner,
                    "is_new_subscriber": is_new_sub,
                    "channel": value_to_py_str_raw(op.get("channel")),
                    "task_id": value_to_py_str_raw(op.get("taskId")),
                    "mirrored_header": {
                        "op": "mirrored",
                        "id": op.get("id").cloned().unwrap_or(Value::Null),
                    },
                    "enqueue": !backlog_full,
                    "backlog_full": backlog_full,
                })
            }
            "unsubscribe" => {
                let owner = value_to_py_str_raw(op.get("userId"));
                let has_sub = self.subscribers.contains(&owner);
                json!({
                    "action": "unsubscribe",
                    "has_subscriber": has_sub,
                    "owner": owner,
                    "channel": value_to_py_str_raw(op.get("channel")),
                    "task_id": value_to_py_str_raw(op.get("taskId")),
                })
            }
            "heartbeat" => json!({ "action": "heartbeat" }),
            "abort" => json!({
                "action": "abort",
                "task_id": op.get("taskId").cloned().unwrap_or(Value::Null),
                "user_id": op.get("userId").cloned().unwrap_or(Value::Null),
                "rid": value_to_py_str(op.get("rid")),
            }),
            "build_probe" => json!({ "action": "build_probe" }),
            "rpc" => {
                let sid = op
                    .get("socket")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64);
                let Some(sock) = sid.and_then(|id| self.sockets.get_mut(&id)) else {
                    return json!({ "action": "rpc", "found": false });
                };
                let create_rpc = !sock.has_rpc;
                sock.has_rpc = true;
                json!({
                    "action": "rpc",
                    "found": true,
                    "socket_id": sid.unwrap(),
                    "create_rpc": create_rpc,
                    "user_id": sock.user_id,
                    "rid": sock.rid,
                })
            }
            _ => json!({
                "action": "unknown",
                "kind": op.get("op").cloned().unwrap_or(Value::Null),
            }),
        }
    }
}

fn value_to_py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn value_to_py_str_raw(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_owned(),
        other => value_to_py_str(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_door_socket_rpc_and_backlog_lifecycle() {
        let mut fd = FrontDoorState::new(2);
        let opened = fd.handle_op(
            json!({"op": "open", "socket": 5, "userId": "7", "rid": "r1"})
                .as_object()
                .unwrap(),
            0,
        );
        assert_eq!(opened["valid"], json!(true));

        let rpc = fd.handle_op(json!({"op": "rpc", "socket": 5}).as_object().unwrap(), 0);
        assert_eq!(rpc["create_rpc"], json!(true));
        let rpc2 = fd.handle_op(json!({"op": "rpc", "socket": 5}).as_object().unwrap(), 0);
        assert_eq!(rpc2["create_rpc"], json!(false));

        let fwd = fd.forward_rpc(5, "{}", 0);
        assert_eq!(fwd["enqueue"], json!(true));
        let full = fd.forward_rpc(5, "{}", 2);
        assert_eq!(full["backlog_full"], json!(true));
        assert_eq!(
            fd.forward_frame("chat", "t1", "7", None, 0)["enqueue"],
            json!(false)
        );
    }
}
