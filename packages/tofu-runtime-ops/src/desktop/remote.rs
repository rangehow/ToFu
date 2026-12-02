//! Pure-Rust core for `lib/desktop/remote.py`.

use serde_json::{json, Value};
use std::collections::BTreeSet;

use crate::desktop::bridge::py_single_quote_repr;
use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_remote_worktree_binding",
    "desktop_remote_parse_remote_path",
    "desktop_remote_validate_binding",
    "desktop_remote_parse_workspace_path",
    "desktop_remote_distributed_workspace_binding",
];

fn value_as_nonempty_str(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "True".into() } else { "False".into() }),
        Value::Number(n) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                None
            } else {
                Some(n.to_string())
            }
        }
        Value::String(s) => {
            if s.is_empty() {
                None
            } else {
                Some(s.clone())
            }
        }
        _ => None,
    }
}

fn parse_workspace_path_str(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("workspace:")?;
    let ws = rest.trim();
    if ws.is_empty() {
        None
    } else {
        Some(ws.to_string())
    }
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_remote_worktree_binding" => {
            let enabled = payload
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !enabled {
                return Ok(Value::Null);
            }
            let remote = payload
                .get("cfg")
                .and_then(Value::as_object)
                .and_then(|c| c.get("project_remote"))
                .and_then(Value::as_object);
            let Some(remote) = remote else {
                return Ok(Value::Null);
            };
            let Some(agent_id) = remote.get("agent_id").and_then(value_as_nonempty_str) else {
                return Ok(Value::Null);
            };
            let Some(root) = remote.get("root").and_then(value_as_nonempty_str) else {
                return Ok(Value::Null);
            };
            Ok(json!({ "agent_id": agent_id, "root": root }))
        }
        "desktop_remote_parse_remote_path" => {
            let text = payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(rest) = text.strip_prefix("remote:") else {
                return Ok(Value::Null);
            };
            let Some((a, r)) = rest.split_once(':') else {
                return Ok(Value::Null);
            };
            let agent_id = a.trim();
            let root = r.trim();
            if agent_id.is_empty() || root.is_empty() {
                return Ok(Value::Null);
            }
            Ok(json!([agent_id, root]))
        }
        "desktop_remote_validate_binding" => {
            let enabled = payload
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !enabled {
                return Ok(json!({
                    "binding": Value::Null,
                    "error": "remote worktrees are disabled on this server (TOFU_REMOTE_WORKTREE is not set)",
                }));
            }
            let agent_id = payload
                .get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let root = payload.get("root").and_then(Value::as_str).unwrap_or("");
            let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
            let agents = payload
                .get("online_agents")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let agent = agents
                .iter()
                .find(|a| a.get("agent_id").and_then(Value::as_str) == Some(agent_id));
            let Some(agent) = agent else {
                return Ok(json!({
                    "binding": Value::Null,
                    "error": format!(
                        "desktop agent {} is not online — start the agent on the target machine first",
                        py_single_quote_repr(agent_id)
                    ),
                }));
            };
            let agent_user = agent.get("user_id").and_then(Value::as_str).unwrap_or("");
            if agent_user != user_id {
                return Ok(json!({
                    "binding": Value::Null,
                    "error": format!(
                        "desktop agent {} belongs to a different bridge user",
                        py_single_quote_repr(agent_id)
                    ),
                }));
            }
            let mut roots = BTreeSet::new();
            if let Some(arr) = agent.get("share_roots").and_then(Value::as_array) {
                for r in arr {
                    if let Some(obj) = r.as_object() {
                        let name = obj
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        roots.insert(name);
                    }
                }
            }
            if !roots.contains(root) {
                let declared_vec: Vec<&str> = roots
                    .iter()
                    .map(String::as_str)
                    .filter(|s| !s.is_empty())
                    .collect();
                let declared = if declared_vec.is_empty() {
                    "(none)".to_string()
                } else {
                    declared_vec.join(", ")
                };
                return Ok(json!({
                    "binding": Value::Null,
                    "error": format!(
                        "agent {} has no share root {} (declared: {declared})",
                        py_single_quote_repr(agent_id),
                        py_single_quote_repr(root)
                    ),
                }));
            }
            Ok(json!({
                "binding": { "agent_id": agent_id, "root": root },
                "error": Value::Null,
            }))
        }
        "desktop_remote_parse_workspace_path" => {
            let text = payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(match parse_workspace_path_str(text) {
                Some(ws) => Value::String(ws),
                None => Value::Null,
            })
        }
        "desktop_remote_distributed_workspace_binding" => {
            let Some(cfg) = payload.get("cfg").and_then(Value::as_object) else {
                return Ok(Value::Null);
            };
            if let Some(ws) = cfg.get("distributed_workspace") {
                if let Some(obj) = ws.as_object() {
                    if let Some(id) = obj.get("workspace_id").and_then(value_as_nonempty_str) {
                        return Ok(json!({ "workspace_id": id }));
                    }
                } else if let Some(s) = ws.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return Ok(json!({ "workspace_id": trimmed }));
                    }
                }
            }
            let raw_path = cfg
                .get("project_path")
                .and_then(value_as_nonempty_str)
                .or_else(|| cfg.get("projectPath").and_then(value_as_nonempty_str))
                .unwrap_or_default();
            if let Some(parsed) = parse_workspace_path_str(&raw_path) {
                return Ok(json!({ "workspace_id": parsed }));
            }
            Ok(Value::Null)
        }
        _ => Err(OpsError::value_error(format!("unknown remote op: {op}"))),
    }
}
