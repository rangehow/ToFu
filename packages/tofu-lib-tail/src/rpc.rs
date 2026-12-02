//! JSON-lines RPC dispatcher routing across all 7 domain clusters (35 `lib/*` subpackages).

#![forbid(unsafe_code)]

use serde_json::{json, Value};

use crate::agent_exec;
use crate::api_sites;
use crate::docs_pdf;
use crate::error::{TailError, TailResult};
use crate::limits_auth;
use crate::media_lang;
use crate::replay_chat;
use crate::runtime_infra;

#[derive(Default)]
pub struct RpcState {
    pub requests_handled: u64,
    pub agent_exec: agent_exec::State,
    pub replay_chat: replay_chat::State,
    pub docs_pdf: docs_pdf::State,
    pub media_lang: media_lang::State,
    pub limits_auth: limits_auth::State,
    pub api_sites: api_sites::State,
    pub runtime_infra: runtime_infra::State,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn all_op_names() -> Vec<&'static str> {
    let mut ops = vec!["version", "ping", "ops"];
    ops.extend_from_slice(agent_exec::OP_NAMES);
    ops.extend_from_slice(replay_chat::OP_NAMES);
    ops.extend_from_slice(docs_pdf::OP_NAMES);
    ops.extend_from_slice(media_lang::OP_NAMES);
    ops.extend_from_slice(limits_auth::OP_NAMES);
    ops.extend_from_slice(api_sites::OP_NAMES);
    ops.extend_from_slice(runtime_infra::OP_NAMES);
    ops
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> TailResult<Value> {
    state.requests_handled += 1;
    match op {
        "version" => {
            return Ok(json!({
                "crate": "tofu-lib-tail",
                "version": crate::VERSION,
                "protocol_version": crate::PROTOCOL_VERSION,
                "pid": std::process::id(),
            }));
        }
        "ping" => {
            return Ok(json!({
                "pong": true,
                "pid": std::process::id(),
                "requests_handled": state.requests_handled,
            }));
        }
        "ops" => {
            return Ok(json!(all_op_names()));
        }
        _ => {}
    }

    if let Some(res) = agent_exec::dispatch(&mut state.agent_exec, op, payload) {
        return res;
    }
    if let Some(res) = replay_chat::dispatch(&mut state.replay_chat, op, payload) {
        return res;
    }
    if let Some(res) = docs_pdf::dispatch(&mut state.docs_pdf, op, payload) {
        return res;
    }
    if let Some(res) = media_lang::dispatch(&mut state.media_lang, op, payload) {
        return res;
    }
    if let Some(res) = limits_auth::dispatch(&mut state.limits_auth, op, payload) {
        return res;
    }
    if let Some(res) = api_sites::dispatch(&mut state.api_sites, op, payload) {
        return res;
    }
    if let Some(res) = runtime_infra::dispatch(&mut state.runtime_infra, op, payload) {
        return res;
    }

    Err(TailError::value(format!("unknown tofu-lib-tail op: {op}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn built_in_ops_work() {
        let mut st = RpcState::new();
        let p = dispatch_op(&mut st, "ping", &json!({})).unwrap();
        assert_eq!(p["pong"], true);
        let v = dispatch_op(&mut st, "version", &json!({})).unwrap();
        assert_eq!(v["crate"], "tofu-lib-tail");
        let ops = dispatch_op(&mut st, "ops", &json!({})).unwrap();
        assert!(ops.as_array().unwrap().len() >= 3);
    }

    #[test]
    fn op_names_have_no_duplicates() {
        let ops = all_op_names();
        let mut seen = HashSet::new();
        for op in ops {
            assert!(seen.insert(op), "duplicate op name registered: {op}");
        }
    }
}
