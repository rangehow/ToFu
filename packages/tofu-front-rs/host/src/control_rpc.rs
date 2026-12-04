//! Per-socket dispatcher for the allowlisted control-RPC methods in
//! contracts/control_rpc_v1.yaml. The host creates it after authentication.

use crate::routes::projects::{browse_directory, parse_browse_request};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tofu_front_push::rpc::{RpcLane, SocketHandle};
use tokio::sync::oneshot;

const CONTRACT_REQUEST_BYTES: usize = 16_384;
const CONTRACT_RESPONSE_BYTES: usize = 2_097_152;
const CONTRACT_METHOD_TIMEOUT: Duration = Duration::from_millis(10_000);
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const TIMED_OUT: i32 = -32002;
const RESPONSE_TOO_LARGE: i32 = -32003;
const DOMAIN_ERROR: i32 = -32010;
const CANCELLED: i32 = -32800;

#[derive(Default)]
pub(crate) struct ControlRpc {
    state: Arc<Mutex<Pending>>,
}

#[derive(Default)]
struct Pending {
    closed: bool,
    requests: HashMap<String, Option<oneshot::Sender<()>>>,
}

fn request_id(id: &Value) -> bool {
    match id {
        Value::String(id) => !id.is_empty() && id.chars().count() <= 128,
        Value::Number(id) => id
            .as_i64()
            .is_some_and(|id| id.unsigned_abs() <= MAX_SAFE_INTEGER),
        _ => false,
    }
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    let id = if request_id(id) { id } else { &Value::Null };
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn send(socket: &SocketHandle, id: &Value, response: Value) {
    let mut text = response.to_string();
    if text.len() > CONTRACT_RESPONSE_BYTES {
        text = error(id, RESPONSE_TOO_LARGE, "Response is too large").to_string();
    }
    socket.enqueue_rpc(Arc::from(text));
}

impl RpcLane for ControlRpc {
    fn receive(&self, socket: &SocketHandle, frame: &Value) -> bool {
        if frame.get("jsonrpc").is_none() {
            return false;
        }
        let id = &frame["id"];
        if frame["jsonrpc"] != "2.0" || frame.to_string().len() > CONTRACT_REQUEST_BYTES {
            send(
                socket,
                id,
                error(id, INVALID_REQUEST, "Invalid JSON-RPC request"),
            );
            return true;
        }
        let method = frame["method"].as_str().unwrap_or_default();
        if method == "$/cancelRequest" && frame.get("id").is_none() {
            let id = &frame["params"]["id"];
            if request_id(id) {
                let mut state = self.state.lock().expect("control RPC state");
                if let Some(cancel) = state
                    .requests
                    .get_mut(&id.to_string())
                    .and_then(Option::take)
                {
                    let _ = cancel.send(());
                }
            }
            return true;
        }
        if !request_id(id) || method.is_empty() || method.chars().count() > 128 {
            send(
                socket,
                id,
                error(id, INVALID_REQUEST, "Invalid JSON-RPC request"),
            );
            return true;
        }

        let key = id.to_string();
        let mut state = self.state.lock().expect("control RPC state");
        if state.closed {
            return true;
        }
        if state.requests.contains_key(&key) {
            send(
                socket,
                id,
                error(id, INVALID_REQUEST, "Duplicate request id"),
            );
            return true;
        }
        if method != "project.browse" {
            send(socket, id, error(id, METHOD_NOT_FOUND, "Method not found"));
            return true;
        }
        let empty = Map::new();
        let params = match frame.get("params") {
            None => &empty,
            Some(Value::Object(params)) => params,
            Some(_) => {
                send(
                    socket,
                    id,
                    error(id, INVALID_PARAMS, "params must be an object"),
                );
                return true;
            }
        };
        let (path, show_hidden) = match parse_browse_request(params) {
            Ok(params) => params,
            Err(detail) => {
                send(socket, id, error(id, INVALID_PARAMS, detail));
                return true;
            }
        };
        let (cancel, cancelled) = oneshot::channel();
        state.requests.insert(key.clone(), Some(cancel));
        drop(state);

        let state = Arc::clone(&self.state);
        let socket = socket.clone();
        let id = id.clone();
        tokio::spawn(async move {
            let browse = browse_directory(path, show_hidden);
            tokio::pin!(browse);
            let (response, wait_for_worker) = tokio::select! {
                result = &mut browse => {
                    let response = match result {
                        Ok(mut result) => {
                            result["ok"] = json!(true);
                            json!({"jsonrpc": "2.0", "id": id, "result": result})
                        }
                        Err(detail) => error(&id, DOMAIN_ERROR, &detail),
                    };
                    (response, false)
                }
                _ = tokio::time::sleep(CONTRACT_METHOD_TIMEOUT) => {
                    (error(&id, TIMED_OUT, "Method timed out"), true)
                }
                _ = cancelled => (error(&id, CANCELLED, "Request cancelled"), true),
            };
            {
                let mut state = state.lock().expect("control RPC state");
                state.requests.remove(&key);
                if !state.closed {
                    send(&socket, &id, response);
                }
            }
            if wait_for_worker {
                // The client receipt is independent of physical filesystem cleanup.
                let _ = browse.await;
            }
        });
        true
    }

    fn close(&self, _: &SocketHandle) {
        let mut state = self.state.lock().expect("control RPC state");
        state.closed = true;
        // Dropping the senders wakes the clients' waiters; they join any work.
        state.requests.clear();
    }
}
