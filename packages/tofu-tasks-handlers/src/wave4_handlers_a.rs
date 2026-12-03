//! Wave 4 pure-Rust domain ops — Handlers Batch A:
//! `project.py`, `tool_gateway.py`, `misc/_human.py`, `motion_video.py`,
//! `_read_gate.py`, and `_write_freshness_gate.py`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};
use crate::handlers::{gates, gateway, gateway_project, presenters, produce};
use crate::llm_fallback::canonical_json_string;

fn s(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(st)) => st.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Some(Value::String(st)) => !st.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::String(st)) => st.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn as_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(st)) => st.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn py_repr_str(text: &str) -> String {
    let has_single = text.contains('\'');
    let has_double = text.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_round_i64(x: f64) -> i64 {
    if !x.is_finite() {
        return 0;
    }
    let floor = x.floor();
    let diff = x - floor;
    if (diff - 0.5).abs() < 1e-12 {
        let f_i = floor as i64;
        if f_i % 2 == 0 {
            f_i
        } else {
            f_i + 1
        }
    } else {
        x.round() as i64
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// Format JSON matching Python `json.dumps(payload, ensure_ascii=False, indent=1)`.
fn json_dumps_indent1(value: &Value) -> String {
    let mut out = String::new();
    write_json_indent1(value, 0, &mut out);
    out
}

fn write_json_indent1(value: &Value, depth: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(_) => {
            out.push_str(&serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            let next_depth = depth + 1;
            for (idx, item) in items.iter().enumerate() {
                for _ in 0..next_depth {
                    out.push(' ');
                }
                write_json_indent1(item, next_depth, out);
                if idx + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            for _ in 0..depth {
                out.push(' ');
            }
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            let next_depth = depth + 1;
            let len = map.len();
            for (idx, (k, v)) in map.iter().enumerate() {
                for _ in 0..next_depth {
                    out.push(' ');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()));
                out.push_str(": ");
                write_json_indent1(v, next_depth, out);
                if idx + 1 < len {
                    out.push(',');
                }
                out.push('\n');
            }
            for _ in 0..depth {
                out.push(' ');
            }
            out.push('}');
        }
    }
}

fn call_id_signature_local(fn_name: &str, fn_args: &Value) -> String {
    let args_val = if fn_args.is_object() {
        fn_args.clone()
    } else {
        Value::Object(Map::new())
    };
    let mut obj = Map::new();
    obj.insert("arguments".to_string(), args_val);
    obj.insert("name".to_string(), Value::String(fn_name.to_string()));
    let dumped = canonical_json_string(&Value::Object(obj), true);
    let mut hasher = Sha256::new();
    hasher.update(dumped.as_bytes());
    hex::encode(hasher.finalize())
}

// ── 1. handlers/project.py ──────────────────────────────────────────────────

const REMOTE_SUPPORTED_SORTED: &[&str] = &[
    "apply_diff",
    "edit_file",
    "find_files",
    "grep_search",
    "list_dir",
    "read_files",
    "run_command",
    "search_files",
    "write_file",
];

fn retired_edit_operation_error(operation: Option<&Value>) -> Option<String> {
    let op = match operation {
        None | Some(Value::Null) => return None,
        Some(Value::String(st)) if st == "replace" => return None,
        Some(Value::String(st)) => st.as_str(),
        Some(_) => "",
    };
    let retired = "`operation` is retired: edit_file only replaces. Omit it.";
    match op {
        "insert_after" => Some(format!(
            "{retired} To insert after anchor A, put A in `anchor` and A \
             followed by the new text in `content`: {{\"anchor\":\"A\",\"content\":\"A\\nNEW\"}}."
        )),
        "insert_before" => Some(format!(
            "{retired} To insert before anchor A, put A in `anchor` and \
             the new text followed by A in `content`: {{\"anchor\":\"A\",\"content\":\"NEW\\nA\"}}."
        )),
        "replace_all" => Some(format!(
            "{retired} To replace every match, set \"replace_all\": true on the edit."
        )),
        _ => Some(format!(
            "{retired} Each edit is {{anchor, content}}, plus optional path and replace_all."
        )),
    }
}

pub fn plan_remote_run_command(payload: &Value) -> Value {
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let remote = payload.get("remote").unwrap_or(&Value::Null);
    let command = s(fn_args.get("command"));
    let agent_id = s(remote.get("agent_id"));
    let agent_short = truncate_chars(&agent_id, 8);
    let remote_root = s(remote.get("root"));
    let source = format!("Remote:{agent_short}");

    if fn_args
        .as_object()
        .is_some_and(|m| m.contains_key("credentials"))
    {
        let text = "Error: server vault credentials are unavailable for remote \
                    worktree commands; configure credentials on the desktop \
                    agent or run the command on the server workspace.";
        return json!({
            "action": "refuse_credentials",
            "command": command,
            "source": source,
            "remoteRoot": remote_root,
            "text": text,
            "meta": {
                "toolName": "run_command",
                "command": command,
                "output": text,
                "source": source,
                "remoteRoot": remote_root,
                "badge": "credential unavailable",
                "exitCode": "not-run",
                "notRun": true,
            },
        });
    }

    let ls_params = payload
        .get("directory_listing")
        .and_then(Value::as_object)
        .map(|dl| {
            json!({
                "root": remote_root,
                "path": dl.get("path").cloned().unwrap_or(Value::Null),
                "show_hidden": dl.get("show_hidden").cloned().unwrap_or(Value::Bool(false)),
                "shell_compatible": true,
            })
        })
        .unwrap_or(Value::Null);

    let find_params = payload
        .get("file_find")
        .and_then(Value::as_object)
        .filter(|ff| truthy(ff.get("remote_safe")))
        .map(|ff| {
            json!({
                "root": remote_root,
                "path": ff.get("path").cloned().unwrap_or(Value::Null),
                "pattern": ff.get("pattern").cloned().unwrap_or(Value::Null),
                "max_results": ff.get("max_results").cloned().unwrap_or(Value::Null),
                "case_sensitive": ff.get("case_sensitive").cloned().unwrap_or(Value::Bool(false)),
                "shell_output": true,
                "respect_project_ignores": false,
            })
        })
        .unwrap_or(Value::Null);

    let mut shell_params = Map::new();
    if let Some(obj) = fn_args.as_object() {
        for (k, v) in obj {
            if k != "timeout_s" && k != "timeout" {
                shell_params.insert(k.clone(), v.clone());
            }
        }
        let explicit_timeout = if obj.contains_key("timeout_s") {
            obj.get("timeout_s")
        } else {
            obj.get("timeout")
        };
        if let Some(t) = explicit_timeout.filter(|v| !v.is_null()) {
            shell_params.insert("timeout".to_string(), t.clone());
        }
    }
    shell_params.insert("root".to_string(), Value::String(remote_root.clone()));

    json!({
        "action": "execute",
        "command": command,
        "source": source,
        "remoteRoot": remote_root,
        "ls_params": ls_params,
        "find_params": find_params,
        "shell_params": Value::Object(shell_params),
    })
}

pub fn format_remote_run_command_outcome(payload: &Value) -> Value {
    let command = s(payload.get("command"));
    let remote = payload.get("remote").unwrap_or(&Value::Null);
    let agent_short = truncate_chars(&s(remote.get("agent_id")), 8);
    let remote_root = s(remote.get("root"));
    let kind = s(payload.get("kind"));
    let text = s(payload.get("text"));

    let mut meta = Map::new();
    meta.insert(
        "toolName".to_string(),
        Value::String("run_command".to_string()),
    );
    meta.insert("command".to_string(), Value::String(command));
    meta.insert("output".to_string(), Value::String(text.clone()));
    meta.insert(
        "source".to_string(),
        Value::String(format!("Remote:{agent_short}")),
    );
    meta.insert("remoteRoot".to_string(), Value::String(remote_root));

    let mut default_badge = "";
    match kind.as_str() {
        "ls_error" => {
            default_badge = "remote error";
            meta.insert("exitCode".to_string(), Value::String("error".to_string()));
            meta.insert(
                "routedAs".to_string(),
                Value::String("project_list_dir".to_string()),
            );
        }
        "ls_ok" => {
            default_badge = "directory";
            meta.insert("exitCode".to_string(), json!(0));
            meta.insert(
                "routedAs".to_string(),
                Value::String("project_list_dir".to_string()),
            );
        }
        "find_error" => {
            default_badge = "remote error";
            meta.insert("exitCode".to_string(), Value::String("error".to_string()));
            meta.insert(
                "routedAs".to_string(),
                Value::String("project_find_files".to_string()),
            );
        }
        "find_ok" => {
            default_badge = "files";
            meta.insert("exitCode".to_string(), json!(0));
            meta.insert(
                "routedAs".to_string(),
                Value::String("project_find_files".to_string()),
            );
        }
        "shell_error" => {
            default_badge = "remote error";
            meta.insert("exitCode".to_string(), Value::String("error".to_string()));
        }
        "shell_ok" => {
            let result = payload.get("result").unwrap_or(&Value::Null);
            let extra = gateway_project::build_remote_run_command_meta(result);
            if let Some(obj) = extra.as_object() {
                for (k, v) in obj {
                    meta.insert(k.clone(), v.clone());
                }
            }
        }
        _ => {}
    }

    let badge_override = s(payload.get("badge"));
    let final_badge = if !badge_override.is_empty() {
        badge_override
    } else {
        default_badge.to_string()
    };
    if !final_badge.is_empty() {
        meta.insert("badge".to_string(), Value::String(final_badge));
    }
    if let Some(extra) = payload.get("extra").and_then(Value::as_object) {
        for (k, v) in extra {
            meta.insert(k.clone(), v.clone());
        }
    }

    json!({
        "text": text,
        "meta": Value::Object(meta),
    })
}

pub fn prepare_remote_project_tool_call(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let remote = payload.get("remote").unwrap_or(&Value::Null);
    let agent_short = truncate_chars(&s(remote.get("agent_id")), 8);
    let remote_root = s(remote.get("root"));
    let source = format!("Remote:{agent_short}");

    if fn_name == "run_command" {
        return json!({
            "action": "delegate_run_command",
            "source": source,
            "remoteRoot": remote_root,
        });
    }

    let Some(cmd_type) = gateway_project::remote_cmd_for_tool(&fn_name) else {
        let supported = REMOTE_SUPPORTED_SORTED.join(" / ");
        return json!({
            "action": "refuse",
            "text": format!(
                "Error: {fn_name} is not supported on the remote worktree ({remote_root}) yet. Supported: {supported}."
            ),
            "badge": "remote unsupported",
            "source": source,
            "remoteRoot": remote_root,
        });
    };

    if fn_name == "read_files" && truthy(fn_args.get("reads")) {
        return json!({
            "action": "refuse",
            "text": "Error: batch read_files (reads=[...]) is not supported on the remote worktree yet — read one path per call.",
            "badge": "remote unsupported",
            "source": source,
            "remoteRoot": remote_root,
        });
    }

    if fn_name == "write_file" && truthy(fn_args.get("append")) {
        return json!({
            "action": "refuse",
            "text": format!(
                "Error: write_file append=true is not supported on the remote worktree ({remote_root}) yet."
            ),
            "badge": "remote unsupported",
            "source": source,
            "remoteRoot": remote_root,
        });
    }

    let mut params = fn_args.as_object().cloned().unwrap_or_default();
    if fn_name == "edit_file" {
        if let Some(edits) = params.get("edits").and_then(Value::as_array) {
            let mut normalized_edits = Vec::with_capacity(edits.len());
            for edit in edits {
                if let Some(eobj) = edit.as_object() {
                    if let Some(retired) = retired_edit_operation_error(eobj.get("operation")) {
                        return json!({
                            "action": "refuse",
                            "text": format!("Error: {retired}"),
                            "badge": "invalid edit",
                            "source": source,
                            "remoteRoot": remote_root,
                        });
                    }
                    let mut cloned = eobj.clone();
                    cloned.insert(
                        "operation".to_string(),
                        Value::String("replace".to_string()),
                    );
                    normalized_edits.push(Value::Object(cloned));
                } else {
                    normalized_edits.push(edit.clone());
                }
            }
            params.insert("edits".to_string(), Value::Array(normalized_edits));
        }
    }
    params.insert("root".to_string(), Value::String(remote_root.clone()));

    let is_write = matches!(fn_name.as_str(), "write_file" | "apply_diff" | "edit_file");
    if is_write {
        params.insert("file_receipts_version".to_string(), json!(1));
    }

    let receipt_paths: Vec<Value> = if fn_name == "edit_file" {
        let batch_path = fn_args.get("path").cloned().unwrap_or(Value::Null);
        fn_args
            .get("edits")
            .and_then(Value::as_array)
            .map(|edits| {
                edits
                    .iter()
                    .filter_map(Value::as_object)
                    .map(|edit| {
                        edit.get("path")
                            .filter(|v| truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| batch_path.clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        vec![fn_args.get("path").cloned().unwrap_or(Value::Null)]
    };

    json!({
        "action": "dispatch",
        "cmd_type": cmd_type,
        "params": Value::Object(params),
        "is_write": is_write,
        "receipt_paths": receipt_paths,
        "source": source,
        "remoteRoot": remote_root,
    })
}

pub fn resolve_fabric_workspace_target(payload: &Value) -> Value {
    let inventory = payload.get("inventory").unwrap_or(&Value::Null);
    let workspace_id = s(payload.get("workspace_id"));
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let mut logical = match payload.get("logical").and_then(Value::as_str) {
        Some(l) => l.to_string(),
        None if !fn_name.is_empty() => gates::fabric_logical_path(&fn_name, fn_args),
        None => String::new(),
    };

    let ws = inventory
        .get("workspaces")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|w| w.get("id").and_then(Value::as_str) == Some(workspace_id.as_str()))
        });

    let Some(ws) = ws else {
        return json!({
            "ok": false,
            "text": format!(
                "Error: distributed workspace {} is not registered",
                py_repr_str(&workspace_id)
            ),
            "badge": "unknown workspace",
            "status": "error",
        });
    };

    if logical.is_empty() {
        let bindings = ws
            .get("bindings")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let primary = bindings
            .iter()
            .find(|b| truthy(b.get("primary")))
            .or_else(|| bindings.first());
        let Some(primary) = primary else {
            return json!({
                "ok": false,
                "text": format!(
                    "Error: distributed workspace {} has no bindings",
                    py_repr_str(&workspace_id)
                ),
                "badge": "empty workspace",
                "status": "error",
            });
        };
        logical = s(primary.get("alias"));
    }

    let operation = if !fn_name.is_empty() {
        gates::fabric_operation_kind(&fn_name)
    } else {
        "read"
    };

    json!({
        "ok": true,
        "logical": logical,
        "operation": operation,
        "place_request": {
            "policy": {"mode": "workspace_affinity"},
            "operation": operation,
            "workspace_id": workspace_id,
            "path": logical,
        },
    })
}

pub fn extract_fabric_placement_context(payload: &Value) -> Value {
    let inventory = payload.get("inventory").unwrap_or(&Value::Null);
    let workspace_id = s(payload.get("workspace_id"));
    let resolved = payload.get("resolved").unwrap_or(&Value::Null);
    let decision = payload.get("decision").unwrap_or(&Value::Null);
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);

    let node_id = s(decision.get("node_id"));
    let resource_id = s(decision.get("resource_id"));
    let access_obj = decision.get("access").unwrap_or(&Value::Null);
    let access_kind = s(access_obj.get("kind"));
    let access_id = s(access_obj.get("id"));

    let empty_obj = Value::Object(Map::new());
    let node = inventory
        .get("nodes")
        .and_then(Value::as_array)
        .and_then(|nodes| {
            nodes
                .iter()
                .find(|n| n.get("id").and_then(Value::as_str) == Some(node_id.as_str()))
        })
        .unwrap_or(&empty_obj);
    let resource = node
        .get("resources")
        .and_then(Value::as_array)
        .and_then(|resources| {
            resources
                .iter()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(resource_id.as_str()))
        })
        .unwrap_or(&empty_obj);
    let root_path = s(resource
        .get("workspace")
        .and_then(|w| w.get("root"))
        .and_then(|r| r.get("path")));
    let node_name = {
        let nm = s(node.get("name"));
        if nm.is_empty() {
            node_id.clone()
        } else {
            nm
        }
    };
    let alias = s(resolved.get("alias"));
    let filesystem_id = s(resolved.get("filesystem_id"));
    let rel_inside = s(resolved.get("relative"));
    let abs_target = {
        let a = s(resolved.get("absolute"));
        if a.is_empty() {
            root_path.clone()
        } else {
            a
        }
    };
    let root_name = {
        let rn = s(resource.get("name"));
        if !rn.is_empty() {
            rn
        } else {
            alias.clone()
        }
    };

    let location = json!({
        "workspaceId": workspace_id,
        "alias": alias,
        "nodeId": node_id,
        "nodeName": node_name,
        "resourceId": resource_id,
        "accessKind": access_kind,
        "filesystemId": filesystem_id,
    });
    let source = format!("{node_name} · {access_kind}");

    let tool_args = if matches!(access_kind.as_str(), "local" | "native") && !fn_name.is_empty() {
        gateway_project::build_fabric_tool_args(&access_kind, &fn_name, fn_args, &rel_inside)
    } else {
        Value::Null
    };

    let ssh_access = if access_kind == "ssh" {
        node.get("access")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find(|a| {
                    a.get("id").and_then(Value::as_str) == Some(access_id.as_str())
                        && a.get("kind").and_then(Value::as_str) == Some("ssh")
                })
            })
            .and_then(|a| a.get("ssh"))
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    json!({
        "node_id": node_id,
        "node_name": node_name,
        "resource_id": resource_id,
        "access_kind": access_kind,
        "access_id": access_id,
        "root_path": root_path,
        "root_name": root_name,
        "rel_inside": rel_inside,
        "abs_target": abs_target,
        "location": location,
        "source": source,
        "tool_args": tool_args,
        "ssh_access": ssh_access,
    })
}

pub fn plan_fabric_ssh_action(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let root_path = s(payload.get("root_path"));
    let node_id = s(payload.get("node_id"));
    let resource_id = s(payload.get("resource_id"));
    let filesystem_id = s(payload.get("filesystem_id"));
    let rel_inside = s(payload.get("rel_inside"));
    let abs_target = s(payload.get("abs_target"));

    let mut kwargs = Map::new();
    kwargs.insert("root".to_string(), Value::String(root_path.clone()));
    kwargs.insert("node_id".to_string(), Value::String(node_id));
    kwargs.insert("resource_id".to_string(), Value::String(resource_id));
    kwargs.insert("filesystem_id".to_string(), Value::String(filesystem_id));

    match fn_name.as_str() {
        "read_files" => {
            kwargs.insert("action".to_string(), Value::String("read".to_string()));
            kwargs.insert("path".to_string(), Value::String(abs_target));
        }
        "list_dir" => {
            kwargs.insert("action".to_string(), Value::String("list_dir".to_string()));
            kwargs.insert("path".to_string(), Value::String(abs_target));
        }
        "search_files" | "grep_search" => {
            let pattern = {
                let p = s(fn_args.get("pattern"));
                if !p.is_empty() {
                    p
                } else {
                    s(fn_args.get("query"))
                }
            };
            kwargs.insert("action".to_string(), Value::String("grep".to_string()));
            kwargs.insert("path".to_string(), Value::String(abs_target));
            kwargs.insert("pattern".to_string(), Value::String(pattern));
        }
        "find_files" => {
            kwargs.insert(
                "action".to_string(),
                Value::String("find_files".to_string()),
            );
            kwargs.insert("path".to_string(), Value::String(abs_target));
            kwargs.insert(
                "pattern".to_string(),
                Value::String(s(fn_args.get("pattern"))),
            );
        }
        "write_file" => {
            kwargs.insert("action".to_string(), Value::String("write".to_string()));
            kwargs.insert("path".to_string(), Value::String(abs_target));
            kwargs.insert(
                "content".to_string(),
                Value::String(s(fn_args.get("content"))),
            );
            kwargs.insert(
                "expected_version".to_string(),
                payload
                    .get("expected_version")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
        }
        "run_command" => {
            let path = if !rel_inside.is_empty() {
                abs_target
            } else {
                root_path
            };
            kwargs.insert("action".to_string(), Value::String("run".to_string()));
            kwargs.insert("path".to_string(), Value::String(path));
            kwargs.insert(
                "command".to_string(),
                Value::String(s(fn_args.get("command"))),
            );
        }
        _ => {
            return json!({
                "supported": false,
                "text": format!(
                    "Error: {fn_name} is not supported directly over SSH; use read_files/write_file/search_files/find_files/list_dir/run_command"
                ),
                "badge": "ssh unsupported",
                "status": "error",
            });
        }
    }

    json!({
        "supported": true,
        "ssh_kwargs": Value::Object(kwargs),
    })
}

pub fn format_fabric_ssh_result(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let logical = s(payload.get("logical"));
    let node_name = s(payload.get("node_name"));
    let error_code = s(payload.get("error_code"));

    if !error_code.is_empty() {
        let error_message = s(payload.get("error_message"));
        let error_str = {
            let es = s(payload.get("error_str"));
            if !es.is_empty() {
                es
            } else {
                error_message.clone()
            }
        };
        if error_code == "version_unknown" {
            let retry_action = s(payload.get("retry_action"));
            return json!({
                "text": format!(
                    "Error: remote write outcome unknown ({error_message}); action={retry_action} — re-read {logical} before retrying."
                ),
                "badge": "reconcile required",
                "status": "error",
                "extra": {"writeOk": false},
                "cache_version": Value::Null,
            });
        }
        return json!({
            "text": format!("Error: {error_str}"),
            "badge": error_code,
            "status": "error",
            "extra": if fn_name == "write_file" { json!({"writeOk": false}) } else { Value::Null },
            "cache_version": Value::Null,
        });
    }

    let reply = payload.get("reply").unwrap_or(&Value::Null);
    match fn_name.as_str() {
        "read_files" => {
            let content = s(reply.get("content"));
            let cache_version = reply
                .get("version")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null);
            json!({
                "text": format!("=== {logical} ({node_name} · ssh) ===\n{content}"),
                "badge": "",
                "status": "done",
                "extra": Value::Null,
                "cache_version": cache_version,
            })
        }
        "list_dir" => {
            let entries: Vec<String> = reply
                .get("entries")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
                .unwrap_or_default();
            let text = if entries.is_empty() {
                "(empty directory)".to_string()
            } else {
                entries.join("\n")
            };
            json!({
                "text": text,
                "badge": "",
                "status": "done",
                "extra": Value::Null,
                "cache_version": Value::Null,
            })
        }
        "search_files" | "grep_search" => {
            let out = s(reply.get("output"));
            let text = if out.is_empty() {
                "No matches found.".to_string()
            } else {
                out
            };
            json!({
                "text": text,
                "badge": "",
                "status": "done",
                "extra": Value::Null,
                "cache_version": Value::Null,
            })
        }
        "find_files" => {
            let files: Vec<String> = reply
                .get("files")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
                .unwrap_or_default();
            let text = if files.is_empty() {
                "No files found.".to_string()
            } else {
                files.join("\n")
            };
            json!({
                "text": text,
                "badge": "",
                "status": "done",
                "extra": Value::Null,
                "cache_version": Value::Null,
            })
        }
        "write_file" => {
            let version = reply.get("version").unwrap_or(&Value::Null);
            let sha = truncate_chars(&s(version.get("content_sha256")), 12);
            let cache_version = reply
                .get("version")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null);
            json!({
                "text": format!("Wrote {logical} on {node_name} via SSH (sha256={sha})."),
                "badge": "",
                "status": "done",
                "extra": {"writeOk": true},
                "cache_version": cache_version,
            })
        }
        "run_command" => {
            let exit_code = as_i64(reply.get("exit_code")).unwrap_or(0);
            let combined_raw = format!("{}{}", s(reply.get("stdout")), s(reply.get("stderr")));
            let combined = combined_raw.trim();
            let text = if !combined.is_empty() {
                combined.to_string()
            } else {
                format!("(exit {exit_code})")
            };
            let cmd = s(fn_args.get("command"));
            json!({
                "text": text,
                "badge": "",
                "status": if exit_code == 0 { "done" } else { "error" },
                "extra": {"exitCode": exit_code, "command": cmd},
                "cache_version": Value::Null,
            })
        }
        _ => json!({
            "text": format!(
                "Error: {fn_name} is not supported directly over SSH; use read_files/write_file/search_files/find_files/list_dir/run_command"
            ),
            "badge": "ssh unsupported",
            "status": "error",
            "extra": Value::Null,
            "cache_version": Value::Null,
        }),
    }
}

pub fn evaluate_project_remote_preflight(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);

    if fn_name == "read_files" && fn_args.get("bind_sources") == Some(&Value::Bool(true)) {
        return json!({
            "refused": true,
            "text": "Error: file source binding is unavailable for remote worktrees; read without bind_sources.",
            "meta_update": {},
            "status": "error",
        });
    }
    if fn_name == "run_command" && truthy(fn_args.get("background")) {
        return json!({
            "refused": true,
            "text": "Error: explicit background commands are not supported by the remote-worktree transport; no command ran.",
            "meta_update": {
                "notRun": true,
                "exitCode": "not-run",
                "badge": "unsupported",
            },
            "status": "error",
        });
    }
    json!({"refused": false})
}

pub fn plan_batch_edit_gate_outcome(payload: &Value) -> Value {
    let gate = s(payload.get("gate"));
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let partition_failed = truthy(payload.get("partition_failed"));

    let atomic_batch = (fn_name == "edit_file"
        && fn_args.get("atomic") != Some(&Value::Bool(false)))
        || (fn_name == "apply_diffs" && fn_args.get("atomic") == Some(&Value::Bool(true)));

    if partition_failed {
        if atomic_batch {
            let (text, badge) = if gate == "stale" {
                (
                    "Error: write-freshness safety check unavailable. No writes were executed; retry when the check is available.",
                    "freshness check unavailable",
                )
            } else {
                (
                    "Error: read-before-edit safety check unavailable. No edits were executed; retry when the check is available.",
                    "read check unavailable",
                )
            };
            return json!({
                "action": "refuse_unavailable",
                "atomic_batch": true,
                "text": text,
                "badge": badge,
                "status": "error",
            });
        }
        return json!({
            "action": "allow",
            "atomic_batch": false,
        });
    }

    let skip_set: HashSet<usize> = payload
        .get("skip_indices")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| as_i64(Some(v)).and_then(|i| usize::try_from(i).ok()))
                .collect()
        })
        .unwrap_or_default();

    if skip_set.is_empty() {
        return json!({
            "action": "allow",
            "atomic_batch": atomic_batch,
        });
    }

    let flagged_paths: Vec<String> = payload
        .get("flagged_paths")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    let edits = fn_args
        .get("edits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut merged_skips: BTreeMap<usize, String> = BTreeMap::new();
    if let Some(existing) = payload
        .get("existing_batch_skips")
        .and_then(Value::as_object)
    {
        for (k, v) in existing {
            if let Ok(idx) = k.parse::<usize>() {
                merged_skips.insert(idx, s(Some(v)));
            }
        }
    }
    let reason = if gate == "stale" {
        "stale; re-read first"
    } else {
        "read first"
    };
    let mut union_indices: HashSet<usize> = merged_skips.keys().copied().collect();
    for &idx in &skip_set {
        union_indices.insert(idx);
    }

    if atomic_batch || union_indices.len() >= edits.len() {
        let text = if gate == "stale" {
            gates::format_stale_refusal(&fn_name, &flagged_paths)
        } else {
            gates::format_read_gate_refusal(&fn_name, &flagged_paths)
        };
        let badge = if gate == "stale" {
            "stale"
        } else {
            "read first"
        };
        let refusal_kind = if gate == "stale" {
            "stale"
        } else {
            "read_first"
        };
        return json!({
            "action": "refuse",
            "atomic_batch": atomic_batch,
            "text": text,
            "badge": badge,
            "refusal": {"kind": refusal_kind, "paths": flagged_paths},
            "edits_count": edits.len(),
        });
    }

    for &idx in &skip_set {
        merged_skips.insert(idx, reason.to_string());
    }
    let skip_note =
        gateway_project::build_batch_gate_skip_note(&gate, skip_set.len(), &flagged_paths);
    let mut skips_map = Map::new();
    for (idx, val) in &merged_skips {
        skips_map.insert(idx.to_string(), Value::String(val.clone()));
    }
    let admitted_indices: Vec<usize> = (0..edits.len())
        .filter(|i| !merged_skips.contains_key(i))
        .collect();
    let filtered_edits: Vec<Value> = admitted_indices
        .iter()
        .filter_map(|&i| edits.get(i).cloned())
        .collect();

    json!({
        "action": "partial",
        "atomic_batch": atomic_batch,
        "skip_note": skip_note,
        "batch_skips": Value::Object(skips_map),
        "skipped_count": skip_set.len(),
        "edits_count": edits.len(),
        "admitted_indices": admitted_indices,
        "filtered_edits": filtered_edits,
    })
}

// ── 2. handlers/tool_gateway.py ─────────────────────────────────────────────

const PROGRAM_BATCH_FALLBACK_AFTER: i64 = 2;

fn is_protected_gateway_tool(name: &str) -> bool {
    matches!(
        name,
        "search_tools" | "execute" | "execute_tools" | "execute_program"
    )
}

fn matching_disabled_rule_local(
    name: &str,
    namespace: &str,
    disabled: &[String],
) -> Option<String> {
    let clean_name = name.trim();
    if clean_name.is_empty() || is_protected_gateway_tool(clean_name) || disabled.is_empty() {
        return None;
    }
    let clean_ns = namespace.trim();
    let derived_mcp_server = clean_name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .map(|(server, _)| server)
        .unwrap_or("");
    for rule in disabled {
        if rule == clean_name {
            return Some(rule.clone());
        }
    }
    for rule in disabled {
        if let Some(prefix) = rule.strip_suffix('*') {
            if prefix.starts_with("mcp__")
                && prefix.ends_with("__")
                && clean_name.starts_with(prefix)
            {
                return Some(rule.clone());
            }
        }
    }
    for rule in disabled {
        if let Some(ns) = rule.strip_prefix("namespace:") {
            if (!clean_ns.is_empty() && clean_ns.eq_ignore_ascii_case(ns))
                || (!derived_mcp_server.is_empty() && derived_mcp_server.eq_ignore_ascii_case(ns))
                || (ns == "mcp" && clean_name.starts_with("mcp__"))
            {
                return Some(rule.clone());
            }
        }
    }
    None
}

pub fn partition_delegated_gateway_children(payload: &Value) -> Value {
    let calls = payload
        .get("calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let scope = match payload.get("scope").and_then(Value::as_str) {
        Some(sc) => sc.to_string(),
        None => {
            let attempt_id = s(payload.get("attempt_id"));
            let llm_round = as_i64(payload.get("llm_round")).unwrap_or(0);
            let world_version = s(payload.get("world_version"));
            format!("{attempt_id}\0{llm_round}\0{world_version}")
        }
    };

    let state = payload.get("state").and_then(Value::as_object);
    let scope_matches = state
        .and_then(|st| st.get("scope"))
        .and_then(Value::as_str)
        .is_some_and(|st_scope| st_scope == scope);
    let registry_opt = state
        .filter(|_| scope_matches)
        .and_then(|st| st.get("by_signature"))
        .and_then(Value::as_object);

    let Some(registry_src) = registry_opt else {
        let executing_indices: Vec<usize> = (0..calls.len()).collect();
        return json!({
            "matched_scope": false,
            "executing_indices": executing_indices,
            "executing_calls": calls,
            "delegated": {},
            "consumed": [],
            "updated_registry": Value::Null,
        });
    };

    let provided_sigs = payload.get("signatures").and_then(Value::as_array);
    let mut registry = registry_src.clone();
    let mut executing_indices: Vec<usize> = Vec::new();
    let mut executing_calls: Vec<Value> = Vec::new();
    let mut delegated = Map::new();
    let mut consumed: Vec<Value> = Vec::new();

    for (index, call) in calls.iter().enumerate() {
        let name = s(call.get("function").and_then(|f| f.get("name")));
        let signature = provided_sigs
            .and_then(|arr| arr.get(index))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                let norm_args = call
                    .get("_normalized_arguments")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                call_id_signature_local(&name, &norm_args)
            });

        let popped_id = registry
            .get_mut(&signature)
            .and_then(Value::as_array_mut)
            .and_then(|ids| {
                if ids.is_empty() {
                    None
                } else {
                    Some((s(Some(&ids.remove(0))), ids.is_empty()))
                }
            });

        if let Some((direct_call_id, now_empty)) = popped_id {
            if now_empty {
                registry.remove(&signature);
            }
            let receipt = gateway::delegated_child_receipt(call, &direct_call_id);
            delegated.insert(index.to_string(), receipt);
            consumed.push(json!({
                "name": name,
                "direct_call_id": direct_call_id,
                "gateway_child_call_id": s(call.get("id")),
            }));
        } else {
            executing_indices.push(index);
            executing_calls.push(call.clone());
        }
    }

    json!({
        "matched_scope": true,
        "executing_indices": executing_indices,
        "executing_calls": executing_calls,
        "delegated": Value::Object(delegated),
        "consumed": consumed,
        "updated_registry": Value::Object(registry),
    })
}

pub fn merge_delegated_and_executed_receipts(payload: &Value) -> RpcResult<Value> {
    let total_calls = as_i64(payload.get("total_calls"))
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0);
    let executing_indices: Vec<usize> = payload
        .get("executing_indices")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| as_i64(Some(v)).and_then(|i| usize::try_from(i).ok()))
                .collect()
        })
        .unwrap_or_default();
    let executed = payload
        .get("executed")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if executed.len() != executing_indices.len() {
        return Err(RpcError::runtime_error(format!(
            "execute_tools child receipt cardinality mismatch: expected {}, received {}",
            executing_indices.len(),
            executed.len()
        )));
    }

    let mut receipts: Vec<Option<Value>> = vec![None; total_calls];
    if let Some(delegated) = payload.get("delegated").and_then(Value::as_object) {
        for (k, receipt) in delegated {
            if let Ok(idx) = k.parse::<usize>() {
                if idx < total_calls {
                    receipts[idx] = Some(receipt.clone());
                }
            }
        }
    }
    for (&idx, receipt) in executing_indices.iter().zip(executed.iter()) {
        if idx >= total_calls {
            return Err(RpcError::runtime_error(
                "execute_tools child receipt cardinality mismatch",
            ));
        }
        receipts[idx] = Some(receipt.clone());
    }

    if receipts.iter().any(Option::is_none) {
        return Err(RpcError::runtime_error(
            "execute_tools child receipt cardinality mismatch",
        ));
    }
    Ok(Value::Array(
        receipts.into_iter().map(Option::unwrap).collect(),
    ))
}

pub fn plan_program_limits_and_init(payload: &Value) -> Value {
    let mut run = payload
        .get("run")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let source = s(payload.get("source"));
    let heap_bytes = as_i64(payload.get("heap_bytes")).unwrap_or(0);
    let fuel = as_i64(payload.get("fuel")).unwrap_or(0);
    let execution_seconds = as_f64(payload.get("execution_seconds")).unwrap_or(0.0);

    run.insert("code".to_string(), Value::String(source));
    run.insert(
        "backend".to_string(),
        Value::String("local_javascript".to_string()),
    );

    let mut limits = run
        .get("limits")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    limits.insert("maxHeapBytes".to_string(), json!(heap_bytes));
    limits.insert("maxWasmFuel".to_string(), json!(fuel));
    limits.insert(
        "maxGuestExecutionMs".to_string(),
        json!(py_round_i64(execution_seconds * 1000.0)),
    );
    limits.insert(
        "maxLinearMemoryBytes".to_string(),
        json!(heap_bytes * 2 + 16 * 1024 * 1024),
    );
    limits.insert("maxOutputBytes".to_string(), json!(heap_bytes));
    limits.insert("maxWireBytes".to_string(), json!(heap_bytes));
    run.insert("limits".to_string(), Value::Object(limits));

    if let Some(latch) = payload.get("ptc_local_latch").and_then(Value::as_object) {
        if !latch.is_empty() {
            run.insert(
                "ptcLocal".to_string(),
                json!({"tier": s(latch.get("tier"))}),
            );
        }
    }

    Value::Object(run)
}

pub fn settle_program_outcome(payload: &Value) -> Value {
    let outcome_kind = s(payload.get("outcome_kind"));
    let mut run = payload
        .get("run")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let result_delivery_stats = payload
        .get("result_delivery_stats")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match outcome_kind.as_str() {
        "completed" => {
            let result_val = payload.get("result_value").cloned().unwrap_or(Value::Null);
            let result_bytes = compact_json(&result_val).len();
            let mut stats = payload
                .get("stats")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            stats.insert("result_delivery".to_string(), result_delivery_stats);
            stats.insert("result_bytes".to_string(), json!(result_bytes));
            run.insert("status".to_string(), Value::String("completed".to_string()));
            run.insert("result".to_string(), result_val);
            run.insert("stats".to_string(), Value::Object(stats.clone()));
            json!({
                "run": Value::Object(run),
                "stats": Value::Object(stats),
                "reset_authoring_failures": true,
                "trigger_batch_fallback": false,
                "authoring_failures": 0,
            })
        }
        "program_error" => {
            let mut err_obj = payload
                .get("error")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let error_code = s(err_obj.get("code"));
            let existing_hint = err_obj
                .get("retry_hint")
                .filter(|v| truthy(Some(v)))
                .map(|v| s(Some(v)));
            let has_child_calls = run
                .get("childCalls")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let has_child_activity = truthy(payload.get("has_child_activity")) || has_child_calls;
            let hint_spec = gateway::program_error_retry_hint(
                &error_code,
                existing_hint.as_deref(),
                has_child_activity,
            );
            err_obj.insert(
                "retry_hint".to_string(),
                hint_spec.get("retryHint").cloned().unwrap_or(Value::Null),
            );
            let err_val = Value::Object(err_obj.clone());
            run.insert("status".to_string(), Value::String("error".to_string()));
            run.insert("error".to_string(), err_val.clone());

            if let Some(native_stats) = payload.get("native_stats").and_then(Value::as_object) {
                let mut stats = native_stats.clone();
                stats.insert("result_delivery".to_string(), result_delivery_stats);
                stats.insert(
                    "result_bytes".to_string(),
                    json!(compact_json(&err_val).len()),
                );
                run.insert("stats".to_string(), Value::Object(stats));
            }

            let is_authoring = truthy(hint_spec.get("isAuthoringError"));
            let prev_failures = as_i64(payload.get("prev_authoring_failures")).unwrap_or(0);
            let (authoring_failures, trigger_batch_fallback, reset_authoring_failures) =
                if !has_child_calls && is_authoring {
                    let count = (prev_failures.max(0) + 1).min(PROGRAM_BATCH_FALLBACK_AFTER);
                    (count, count >= PROGRAM_BATCH_FALLBACK_AFTER, false)
                } else {
                    (0, false, true)
                };
            let error_kind = if !error_code.is_empty() {
                error_code
            } else {
                s(err_obj.get("kind"))
            };
            json!({
                "run": Value::Object(run),
                "authoring_failures": authoring_failures,
                "trigger_batch_fallback": trigger_batch_fallback,
                "reset_authoring_failures": reset_authoring_failures,
                "error_kind": error_kind,
                "hint_spec": hint_spec,
            })
        }
        _ => {
            let exc_type = s(payload.get("exc_type_name"));
            let exc_msg = s(payload.get("exc_message"));
            run.insert("status".to_string(), Value::String("error".to_string()));
            run.insert(
                "error".to_string(),
                json!({
                    "kind": "program_internal_error",
                    "message": format!("{exc_type}: {exc_msg}"),
                }),
            );
            json!({
                "run": Value::Object(run),
                "reset_authoring_failures": false,
                "trigger_batch_fallback": false,
            })
        }
    }
}

pub fn annotate_disabled_gateway_error(payload: &Value) -> Value {
    let Some(error) = payload.get("error").and_then(Value::as_object) else {
        return payload.get("error").cloned().unwrap_or(Value::Null);
    };
    let attempted = {
        let a = s(error.get("attempted")).trim().to_string();
        if !a.is_empty() {
            a
        } else {
            s(error.get("name")).trim().to_string()
        }
    };
    if attempted.is_empty() {
        return Value::Object(error.clone());
    }

    let matched = match payload
        .get("matched_rule")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
    {
        Some(m) => Some(m.to_string()),
        None => {
            let disabled: Vec<String> = payload
                .get("disabled_tools")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
                .unwrap_or_default();
            if disabled.is_empty() {
                None
            } else {
                let ns = payload
                    .get("namespace_by_name")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(&attempted))
                    .map(|v| s(Some(v)))
                    .unwrap_or_else(|| s(payload.get("namespace")));
                matching_disabled_rule_local(&attempted, &ns, &disabled)
            }
        }
    };

    let Some(matched_rule) = matched else {
        return Value::Object(error.clone());
    };

    let mut annotated = error.clone();
    annotated.insert(
        "code".to_string(),
        Value::String("tool_disabled_by_user".to_string()),
    );
    annotated.insert(
        "reason".to_string(),
        Value::String("disabled_by_user".to_string()),
    );
    annotated.insert("retryable".to_string(), Value::Bool(false));
    annotated.insert(
        "disabled_rule".to_string(),
        Value::String(matched_rule.clone()),
    );
    annotated.insert(
        "message".to_string(),
        Value::String(format!(
            "Tool '{attempted}' was disabled by the user for this conversation \
             (rule '{matched_rule}') and cannot be executed."
        )),
    );
    annotated.insert(
        "retry_hint".to_string(),
        Value::String(
            "Do not call this tool again in this conversation unless the user re-enables it."
                .to_string(),
        ),
    );
    Value::Object(annotated)
}

pub fn evaluate_program_gate(payload: &Value) -> Value {
    let mode = s(payload.get("mode"));
    let authoring_fallback = truthy(payload.get("authoring_fallback"));
    let programmatic_tier = s(payload.get("programmatic_tier"));
    let latch_batch = payload
        .get("local_latch")
        .and_then(Value::as_object)
        .and_then(|l| l.get("tier"))
        .and_then(Value::as_str)
        == Some("batch");
    let mode_off = mode == "off";
    let disabled = mode_off || authoring_fallback || programmatic_tier == "batch" || latch_batch;
    if disabled {
        json!({
            "disabled": true,
            "payload": gateway::program_disabled_payload(mode_off, authoring_fallback),
        })
    } else {
        json!({
            "disabled": false,
            "payload": Value::Null,
        })
    }
}

pub fn compose_execute_gateway_settlement(payload: &Value) -> Value {
    let mut gw_payload = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let program_entry = truthy(payload.get("program_entry"));

    let mut delegated_count = 0usize;
    let has_program = gw_payload.get("program").is_some_and(Value::is_object);
    if !has_program {
        if let Some(results) = gw_payload.get("results").and_then(Value::as_array) {
            delegated_count = results
                .iter()
                .filter(|r| r.get("status").and_then(Value::as_str) == Some("delegated"))
                .count();
            let any_failed = results.iter().any(|r| {
                matches!(
                    r.get("status").and_then(Value::as_str),
                    Some("error" | "rejected" | "aborted")
                )
            });
            if any_failed && gw_payload.get("status").and_then(Value::as_str) == Some("ok") {
                gw_payload.insert(
                    "status".to_string(),
                    Value::String("partial_failure".to_string()),
                );
            }
        }
    }

    let (model_value, is_program, error_envelope_spec) =
        if let Some(program) = gw_payload.get("program").and_then(Value::as_object) {
            let p_status = s(program.get("status"));
            let mv = if p_status == "ok" {
                program.get("result").cloned().unwrap_or(Value::Null)
            } else {
                let mut m = Map::new();
                m.insert("status".to_string(), Value::String("error".to_string()));
                m.insert(
                    "error".to_string(),
                    program.get("error").cloned().unwrap_or(Value::Null),
                );
                if let Some(shapes) = program.get("inputShapes").filter(|v| truthy(Some(v))) {
                    m.insert("inputs".to_string(), shapes.clone());
                }
                Value::Object(m)
            };
            let env_spec = if program_entry && p_status != "ok" {
                gateway_project::build_program_error_envelope_spec(
                    program.get("error").unwrap_or(&Value::Null),
                    program.get("inputShapes").unwrap_or(&Value::Null),
                )
            } else {
                Value::Null
            };
            (mv, true, env_spec)
        } else {
            (Value::Object(gw_payload.clone()), false, Value::Null)
        };

    let status_str = s(gw_payload.get("status"));
    let ok = status_str == "ok";
    let execution_status = if ok { "ok" } else { "error" };
    let serialized_target = if program_entry {
        &model_value
    } else {
        &Value::Object(gw_payload.clone())
    };
    let serialized = compact_json(serialized_target);
    let needs_batch_error_check = !is_program && status_str == "partial_failure";

    json!({
        "payload": Value::Object(gw_payload),
        "model_value": model_value,
        "serialized": serialized,
        "is_program": is_program,
        "execution_status": execution_status,
        "ok": ok,
        "delegated_count": delegated_count,
        "error_envelope_spec": error_envelope_spec,
        "needs_batch_error_check": needs_batch_error_check,
    })
}

pub fn finalize_search_tools_payload(payload: &Value) -> Value {
    let mut result = payload
        .get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let repeat = as_i64(payload.get("repeat")).unwrap_or(0);
    let fn_name = s(payload.get("fn_name"));
    let query = s(payload.get("query"));

    let ok = result.get("status").and_then(Value::as_str) == Some("ok");
    let mut rep_eval = json!({"apply": false});
    if ok && repeat > 0 {
        rep_eval = gateway_project::evaluate_repeated_search_notice(
            &Value::Object(result.clone()),
            repeat,
        );
        if truthy(rep_eval.get("apply")) {
            result.insert("repeated_query".to_string(), json!(repeat));
            if !truthy(rep_eval.get("exact_recovery")) {
                if let Some(notice) = rep_eval
                    .get("notice")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                {
                    result.insert("notice".to_string(), Value::String(notice.to_string()));
                }
            }
        }
    }

    let has_missing_name = truthy(result.get("missing_name"));
    let result_val = Value::Object(result);
    let content = compact_json(&result_val);
    let query_override = if !query.is_empty() { query } else { fn_name };

    json!({
        "result": result_val,
        "content": content,
        "ok": ok,
        "query_override": query_override,
        "rep_eval": rep_eval,
        "has_missing_name": has_missing_name,
    })
}

// ── 3. handlers/misc/_human.py ──────────────────────────────────────────────

const UNATTENDED_ASK_HUMAN_CONTENT: &str = "Cannot ask the user in this execution mode — no \
interactive session is available to answer. Proceed \
with your best assumption or use the tools available \
to you to find the answer yourself.";

const SUPERSEDED_ASK_HUMAN_CONTENT: &str =
    "The user replied in chat instead of answering this question; their message \
follows. Treat it as their answer or new direction.";

fn nonblocking_ask_human_content(guidance_id: &str) -> String {
    format!(
        "Question shown to the user without waiting (id {guidance_id}). Keep working \
         on whatever does not depend on the answer; if you assume a default meanwhile, \
         say which. Their reply will arrive later as a normal user message quoting \
         this question."
    )
}

pub fn prepare_ask_human_request(payload: &Value) -> Value {
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let guidance_id = s(payload.get("guidance_id"));
    let rn = as_i64(payload.get("rn")).unwrap_or(0);
    let tc_id = s(payload.get("tc_id"));

    if let Some(withdraw) = fn_args.get("withdraw").filter(|v| !v.is_null()) {
        return json!({
            "mode": "withdraw",
            "withdraw": withdraw,
        });
    }

    let mut fallback_single: Option<(String, String, Vec<Value>)> = None;
    if let Some(raw_questions) = fn_args.get("questions").and_then(Value::as_array) {
        if raw_questions.len() >= 2 {
            let normalized = presenters::normalize_batch_questions(raw_questions);
            if normalized.len() >= 2 {
                let summary = gateway_project::build_ask_human_batch_summary(&normalized);
                let blocking = !gateway_project::requests_nonblocking(fn_args);
                return json!({
                    "mode": "batch",
                    "guidance_id": guidance_id,
                    "summary": summary,
                    "question": summary,
                    "response_type": "batch",
                    "questions": normalized,
                    "blocking": blocking,
                    "round_updates": {
                        "status": "awaiting_human",
                        "guidanceId": guidance_id,
                        "guidanceQuestion": summary,
                        "guidanceType": "batch",
                        "guidanceBatchQuestions": normalized,
                        "guidanceOptions": [],
                    },
                    "event": {
                        "type": "human_guidance_request",
                        "roundNum": rn,
                        "toolCallId": tc_id,
                        "guidanceId": guidance_id,
                        "question": summary,
                        "responseType": "batch",
                        "batchQuestions": normalized,
                        "options": [],
                    },
                    "guidance_meta": {
                        "guidanceId": guidance_id,
                        "question": summary,
                        "responseType": "batch",
                        "batchQuestions": normalized,
                    },
                    "title_preview": truncate_chars(&summary, 200),
                });
            }
            if let Some(first) = normalized.first() {
                let q = s(first.get("question"));
                let rt = {
                    let r = s(first.get("response_type"));
                    if r.is_empty() {
                        "free_text".to_string()
                    } else {
                        r
                    }
                };
                let opts = first
                    .get("options")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                fallback_single = Some((q, rt, opts));
            }
        }
    }

    let (question, response_type, options) = match fallback_single {
        Some((q, rt, opts)) => (q, rt, opts),
        None => {
            let q = s(fn_args.get("question"));
            let rt = match fn_args.get("response_type") {
                Some(Value::String(st)) => st.clone(),
                Some(Value::Null) | None => "free_text".to_string(),
                Some(other) => s(Some(other)),
            };
            let opts = presenters::normalize_ask_human_options(
                fn_args.get("options").unwrap_or(&Value::Null),
            );
            (q, rt, opts)
        }
    };

    if question.is_empty() {
        return json!({
            "mode": "missing_question",
            "tool_content": "Error: question parameter is required.",
            "meta_spec": {
                "source": "HumanGuidance",
                "title": "Missing question",
                "snippet": "No question provided",
                "badge": "error",
            },
        });
    }

    let blocking = !gateway_project::requests_nonblocking(fn_args);
    json!({
        "mode": "single",
        "guidance_id": guidance_id,
        "question": question,
        "response_type": response_type,
        "options": options,
        "blocking": blocking,
        "round_updates": {
            "status": "awaiting_human",
            "guidanceId": guidance_id,
            "guidanceQuestion": question,
            "guidanceType": response_type,
            "guidanceOptions": options,
        },
        "event": {
            "type": "human_guidance_request",
            "roundNum": rn,
            "toolCallId": tc_id,
            "guidanceId": guidance_id,
            "question": question,
            "responseType": response_type,
            "options": options,
        },
        "guidance_meta": {
            "guidanceId": guidance_id,
            "question": question,
            "responseType": response_type,
        },
        "title_preview": truncate_chars(&question, 2000),
    })
}

pub fn build_ask_human_outcome(payload: &Value) -> Value {
    let outcome = s(payload.get("outcome"));
    let mode = s(payload.get("mode"));
    let is_batch = mode == "batch";
    let guidance_id = s(payload.get("guidance_id"));
    let question = s(payload.get("question"));
    let response_type = {
        let rt = s(payload.get("response_type"));
        if rt.is_empty() {
            if is_batch {
                "batch".to_string()
            } else {
                "free_text".to_string()
            }
        } else {
            rt
        }
    };
    let questions = payload
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut base_extra = Map::new();
    base_extra.insert("guidanceId".to_string(), Value::String(guidance_id.clone()));
    base_extra.insert("question".to_string(), Value::String(question.clone()));
    base_extra.insert(
        "responseType".to_string(),
        Value::String(response_type.clone()),
    );
    if is_batch {
        base_extra.insert(
            "batchQuestions".to_string(),
            Value::Array(questions.clone()),
        );
    }
    let preview_title = truncate_chars(&question, if is_batch { 200 } else { 2000 });

    match outcome.as_str() {
        "unattended" => {
            let mut extra = base_extra;
            extra.insert("unanswerable".to_string(), Value::Bool(true));
            json!({
                "tool_content": UNATTENDED_ASK_HUMAN_CONTENT,
                "round_updates": {"status": "unanswerable"},
                "finalize": true,
                "record_owner_answer": false,
                "meta_spec": {
                    "source": "HumanGuidance",
                    "title": preview_title,
                    "snippet": "No interactive session — proceeding without an answer",
                    "badge": "unanswerable",
                    "extra": Value::Object(extra),
                },
            })
        }
        "nonblocking" => {
            let mut extra = base_extra;
            extra.insert("blocking".to_string(), Value::Bool(false));
            json!({
                "tool_content": nonblocking_ask_human_content(&guidance_id),
                "round_updates": {"guidanceBlocking": false},
                "finalize": true,
                "record_owner_answer": false,
                "meta_spec": {
                    "source": "HumanGuidance",
                    "title": preview_title,
                    "snippet": "Asked without waiting for an answer",
                    "badge": "asked",
                    "extra": Value::Object(extra),
                },
            })
        }
        "superseded" => json!({
            "tool_content": SUPERSEDED_ASK_HUMAN_CONTENT,
            "round_updates": {"guidanceSuperseded": true},
            "finalize": true,
            "record_owner_answer": false,
            "meta_spec": {
                "source": "HumanGuidance",
                "title": preview_title,
                "snippet": "The user replied in chat instead",
                "badge": "superseded",
                "extra": Value::Object(base_extra),
            },
        }),
        "aborted" => json!({
            "tool_content": "[Task was aborted while waiting for human guidance]",
            "round_updates": {},
            "finalize": false,
            "record_owner_answer": false,
            "meta_spec": Value::Null,
        }),
        _ => {
            // "answered"
            let user_response = s(payload.get("user_response"));
            let mut extra = base_extra;
            let (tool_content, answers_count) = if is_batch {
                let formatted = presenters::format_batch_answers(&questions, &user_response);
                let answers = formatted
                    .get("answers")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let count = answers.as_array().map(Vec::len).unwrap_or(0);
                extra.insert("batchAnswers".to_string(), answers);
                (s(formatted.get("toolContent")), count)
            } else {
                (format!("Human response: {user_response}"), 1)
            };
            extra.insert(
                "userResponse".to_string(),
                Value::String(user_response.clone()),
            );
            let title = if question.is_empty() {
                String::new()
            } else {
                gateway_project::clip_human_text(&question, 2000)
            };
            let snippet_src = if user_response.is_empty() {
                "No response"
            } else {
                user_response.as_str()
            };
            let snippet = gateway_project::clip_human_text(snippet_src, 2000);
            let badge = if !user_response.is_empty() {
                "answered"
            } else {
                "aborted"
            };
            json!({
                "tool_content": tool_content,
                "round_updates": {},
                "finalize": true,
                "record_owner_answer": true,
                "answers_count": answers_count,
                "meta_spec": {
                    "source": "HumanGuidance",
                    "title": title,
                    "snippet": snippet,
                    "badge": badge,
                    "extra": Value::Object(extra),
                },
            })
        }
    }
}

pub fn build_withdraw_question_outcome(payload: &Value) -> Value {
    let (guidance_id, reason) = if let Some(w) = payload.get("withdraw").and_then(Value::as_object)
    {
        (
            s(w.get("guidance_id")).trim().to_string(),
            s(w.get("reason")).trim().to_string(),
        )
    } else {
        (
            s(payload.get("guidance_id")).trim().to_string(),
            s(payload.get("reason")).trim().to_string(),
        )
    };

    let refusal_in = s(payload.get("refusal"));
    let refusal = if !refusal_in.is_empty() {
        Some(refusal_in)
    } else if guidance_id.is_empty() {
        Some("withdraw.guidance_id is required (the hg_ id of your open question).".to_string())
    } else {
        None
    };

    if let Some(ref_text) = refusal {
        return json!({
            "ok": false,
            "guidance_id": guidance_id,
            "reason": reason,
            "tool_content": ref_text,
            "meta_spec": {
                "source": "HumanGuidance",
                "title": "Question not withdrawn",
                "snippet": truncate_chars(&ref_text, 200),
                "badge": "error",
                "extra": Value::Null,
            },
        });
    }

    let card = s(payload.get("card"));
    let card_sentence = if card != "unmarked" {
        "Its card is marked withdrawn."
    } else {
        "Its card could not be marked (its Turn is running elsewhere or unreadable)."
    };
    let tool_content = format!(
        "Withdrew owner question {guidance_id}: {reason}\n\
         {card_sentence} It no longer counts as an open owner question. The card stays \
         answerable: if the owner answers it anyway, \
         his answer still reaches you and overrides this withdrawal and anything \
         you decided meanwhile."
    );
    json!({
        "ok": true,
        "guidance_id": guidance_id,
        "reason": reason,
        "tool_content": tool_content,
        "meta_spec": {
            "source": "HumanGuidance",
            "title": format!("Withdrew question {guidance_id}"),
            "snippet": truncate_chars(&reason, 200),
            "badge": "withdrawn",
            "extra": {"withdrawnGuidanceId": guidance_id},
        },
    })
}

// ── 4. handlers/motion_video.py ─────────────────────────────────────────────

pub fn parse_motion_video_tool_args(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);

    match fn_name.as_str() {
        "motion_video_env_check" => {
            let install = match fn_args.get("install") {
                None => true,
                Some(v) => truthy(Some(v)),
            };
            json!({
                "supported": true,
                "action": "env_check",
                "install": install,
            })
        }
        "motion_video_storyboard_check" => {
            let tol = as_f64(fn_args.get("tolerance"))
                .filter(|&v| v != 0.0 && v.is_finite())
                .unwrap_or(0.1);
            json!({
                "supported": true,
                "action": "storyboard_check",
                "srt_path": s(fn_args.get("srt_path")).trim(),
                "scenes_path": s(fn_args.get("scenes_path")).trim(),
                "tolerance": tol,
            })
        }
        "motion_video_check" => json!({
            "supported": true,
            "action": "check",
            "project_dir": s(fn_args.get("project_dir")).trim(),
        }),
        "motion_video_render" => {
            let quality = {
                let q = s(fn_args.get("quality"));
                if q.is_empty() {
                    "standard".to_string()
                } else {
                    q
                }
            };
            let timeout = as_i64(fn_args.get("timeout"))
                .filter(|&v| v != 0)
                .unwrap_or(1800);
            json!({
                "supported": true,
                "action": "render",
                "project_dir": s(fn_args.get("project_dir")).trim(),
                "output": s(fn_args.get("output")).trim(),
                "quality": quality,
                "fps": fn_args.get("fps").cloned().unwrap_or(Value::Null),
                "timeout": timeout,
            })
        }
        "motion_video_probe" => json!({
            "supported": true,
            "action": "probe",
            "path": s(fn_args.get("path")).trim(),
        }),
        "motion_video_concat" => {
            let inputs: Vec<String> = fn_args
                .get("inputs")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| s(Some(v)).trim().to_string()).collect())
                .unwrap_or_default();
            let timeout = as_i64(fn_args.get("timeout"))
                .filter(|&v| v != 0)
                .unwrap_or(1800);
            json!({
                "supported": true,
                "action": "concat",
                "inputs": inputs,
                "output": s(fn_args.get("output")).trim(),
                "timeout": timeout,
                "transitions": fn_args.get("transitions").cloned().unwrap_or(Value::Null),
            })
        }
        "motion_video_narrate" => {
            let voice = fn_args
                .get("voice")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null);
            let alignment = {
                let a = s(fn_args.get("alignment"));
                if a.is_empty() {
                    "loose".to_string()
                } else {
                    a
                }
            };
            json!({
                "supported": true,
                "action": "narrate",
                "scenes_path": s(fn_args.get("scenes_path")).trim(),
                "out_dir": s(fn_args.get("out_dir")).trim(),
                "voice": voice,
                "speed": fn_args.get("speed").cloned().unwrap_or(Value::Null),
                "alignment": alignment,
            })
        }
        "motion_video_mux" => {
            let loudnorm = match fn_args.get("loudnorm") {
                None => true,
                Some(v) => truthy(Some(v)),
            };
            json!({
                "supported": true,
                "action": "mux",
                "video": s(fn_args.get("video")).trim(),
                "audio": s(fn_args.get("audio")).trim(),
                "output": s(fn_args.get("output")).trim(),
                "audio_plan_path": s(fn_args.get("audio_plan_path")).trim(),
                "scenes_path": s(fn_args.get("scenes_path")).trim(),
                "loudnorm": loudnorm,
            })
        }
        _ => json!({
            "supported": false,
            "result": {"ok": false, "errors": [format!("unknown tool {fn_name}")]},
        }),
    }
}

pub fn format_motion_video_tool_result(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let result = payload.get("result").unwrap_or(&Value::Null);
    let source = {
        let src = s(payload.get("source"));
        if src.is_empty() {
            "Produce".to_string()
        } else {
            src
        }
    };
    let title = {
        let t = s(payload.get("title"));
        if !t.is_empty() {
            t
        } else {
            fn_name.replace("motion_video_", "")
        }
    };
    let badge = {
        let b = s(payload.get("badge"));
        if !b.is_empty() {
            b
        } else {
            produce::motion_video_badge(&fn_name, result)
        }
    };
    let track_background = truthy(payload.get("track_background"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);

    let tool_content = json_dumps_indent1(result);
    let snippet = tool_content
        .split('\n')
        .next()
        .map(|first| truncate_chars(first, 120))
        .unwrap_or_default();
    let extra = if track_background {
        produce::work_unit_ref(result, &fn_name)
    } else {
        Value::Null
    };
    let accepted_spec = if track_background {
        presenters::motion_video_accepted_spec(&fn_name, result, round_num)
    } else {
        Value::Null
    };

    json!({
        "tool_content": tool_content,
        "source": source,
        "title": title,
        "snippet": snippet,
        "badge": badge,
        "extra": extra,
        "accepted_spec": accepted_spec,
    })
}

pub fn build_video_revision_result(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    let sub_id = s(payload.get("sub_id"));
    let task_id = s(payload.get("task_id"));
    let scene_id = s(payload.get("scene_id"));
    let poll = format!("/api/v4/tasks/{sub_id}");
    let file = format!("/api/v4/motion/videos/{task_id}/file");

    if kind == "revert" {
        let version = payload.get("version").cloned().unwrap_or(Value::Null);
        return json!({
            "result": {
                "ok": true,
                "task_id": sub_id,
                "edit_of": task_id,
                "scene_id": scene_id,
                "op": "revert",
                "version": version,
                "poll": poll,
                "file": file,
                "note": "The scene revert is running in the background: \
                         the snapshot composition is restored, only that \
                         scene is re-rendered, and the final video \
                         re-assembles at its original URL.",
            },
            "badge": "queued",
        });
    }

    let op = s(payload.get("op"));
    let lang = s(payload.get("lang"));
    let note = presenters::edit_video_note(&op, &lang);
    json!({
        "result": {
            "ok": true,
            "task_id": sub_id,
            "edit_of": task_id,
            "scene_id": scene_id,
            "op": op,
            "lang": lang,
            "poll": poll,
            "file": file,
            "note": note,
        },
        "badge": "queued",
    })
}

pub fn validate_deck_manifest(payload: &Value) -> Value {
    static TASK_ID_RE: OnceLock<Regex> = OnceLock::new();
    let task_id = s(payload.get("task_id"));
    let user_id = as_i64(payload.get("user_id")).unwrap_or(0);
    let job = payload.get("job").filter(|v| v.is_object());
    let job_exists_unowned = truthy(payload.get("job_exists_unowned"));

    let not_owned = || {
        json!({
            "status": "not_owned",
            "error": format!(
                "deck {task_id} is not owned by this user; only its owner can edit, patch, restyle or revert it"
            ),
            "result": {
                "ok": false,
                "error": "deck_not_owned",
                "detail": format!(
                    "deck {task_id} is not owned by this user; only its owner can edit, patch, restyle or revert it"
                ),
            },
        })
    };

    if job.is_none() && job_exists_unowned {
        return not_owned();
    }

    let mut workdir = job
        .map(|j| {
            let rw = s(j.get("result").and_then(|r| r.get("workdir")));
            if !rw.is_empty() {
                rw
            } else {
                s(j.get("workdir"))
            }
        })
        .unwrap_or_default();

    let id_re = TASK_ID_RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").unwrap());
    let task_id_valid = id_re.is_match(&task_id);
    let manifest_opt = payload.get("manifest").filter(|v| v.is_object());

    if workdir.is_empty() && task_id_valid {
        if let Some(manifest) = manifest_opt {
            if !manifest.as_object().is_none_or(Map::is_empty) {
                let manifest_uid = as_i64(manifest.get("user_id")).unwrap_or(0);
                if manifest_uid != user_id {
                    return not_owned();
                }
                workdir = s(payload.get("candidate_dir"));
            }
        }
    }

    let need_manifest_lookup = workdir.is_empty() && task_id_valid && manifest_opt.is_none();
    json!({
        "status": "ok",
        "workdir": workdir,
        "task_id_valid": task_id_valid,
        "need_manifest_lookup": need_manifest_lookup,
    })
}

pub fn plan_produce_work_unit_submission(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);

    let (parsed, title, track_background) = match fn_name.as_str() {
        "produce_video" => (produce::parse_produce_video_args(fn_args), "video", true),
        "produce_report" => (produce::parse_produce_report_args(fn_args), "report", true),
        "produce_slides" => (produce::parse_produce_slides_args(fn_args), "slides", true),
        "edit_slides" => (
            produce::parse_edit_slides_args(fn_args),
            "edit slides",
            false,
        ),
        "patch_slides" => (
            produce::parse_patch_slides_args(fn_args),
            "patch slides",
            false,
        ),
        "restyle_slides" => (
            produce::parse_restyle_slides_args(fn_args),
            "restyle slides",
            false,
        ),
        "revert_slides" => (
            produce::parse_revert_slides_args(fn_args),
            "revert slides",
            false,
        ),
        "edit_video" => (produce::parse_edit_video_args(fn_args), "edit video", true),
        "revert_video" => (
            produce::parse_revert_video_args(fn_args),
            "revert video",
            true,
        ),
        "produce_research" => {
            let direction = s(fn_args.get("direction")).trim().to_string();
            let parsed = if direction.is_empty() {
                json!({
                    "valid": false,
                    "result": {"ok": false, "detail": "direction is required"},
                    "badge": "failed",
                })
            } else {
                json!({
                    "valid": true,
                    "direction": direction,
                    "lang": fn_args.get("lang").cloned().unwrap_or(Value::Null),
                    "n_ideas": fn_args.get("n_ideas").cloned().unwrap_or(Value::Null),
                    "seed_arxiv_ids": fn_args.get("seed_arxiv_ids").cloned().unwrap_or(Value::Null),
                })
            };
            (parsed, "research", true)
        }
        _ => (
            json!({
                "valid": false,
                "result": {"ok": false, "detail": format!("unknown produce tool {fn_name}")},
                "badge": "failed",
            }),
            "",
            false,
        ),
    };

    json!({
        "parsed": parsed,
        "title": title,
        "track_background": track_background,
    })
}

// ── 5. handlers/_read_gate.py + handlers/_write_freshness_gate.py ───────────

const READ_GATE_SATISFYING_TOOLS: &[&str] = &[
    "read_files",
    "write_file",
    "edit_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
];

fn is_satisfying_tool(name: &str) -> bool {
    READ_GATE_SATISFYING_TOOLS.contains(&name)
}

pub fn extract_read_gate_candidates_from_rounds(payload: &Value) -> Value {
    let rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut candidates = Vec::new();

    for r in rounds {
        let Some(robj) = r.as_object() else {
            continue;
        };
        if robj.get("status").and_then(Value::as_str) != Some("done") {
            continue;
        }
        let tn = robj.get("toolName").and_then(Value::as_str).unwrap_or("");
        if !is_satisfying_tool(tn) {
            continue;
        }
        let args_str = robj.get("toolArgs").and_then(Value::as_str).unwrap_or("");
        let args = if args_str.is_empty() {
            Value::Object(Map::new())
        } else {
            match serde_json::from_str::<Value>(args_str) {
                Ok(v) if v.is_object() => v,
                _ => continue,
            }
        };

        if tn == "read_files" {
            if let Some(observed) = robj.get("_readObservedPaths").and_then(Value::as_array) {
                let obs_paths: Vec<Value> =
                    observed.iter().filter(|v| v.is_string()).cloned().collect();
                candidates.push(json!({
                    "kind": "observed",
                    "tool_name": tn,
                    "args": args,
                    "observed_paths": obs_paths,
                }));
                continue;
            }
        }

        if let Some(results) = robj.get("results").and_then(Value::as_array) {
            if results
                .iter()
                .any(|item| item.is_object() && truthy(item.get("refusal")))
            {
                continue;
            }
        }

        let result_text = match robj.get("result") {
            None | Some(Value::Null) => "",
            Some(Value::String(st)) => st.as_str(),
            Some(_) => continue,
        };
        if !gates::result_indicates_success(tn, result_text) {
            continue;
        }
        candidates.push(json!({
            "kind": "text",
            "tool_name": tn,
            "args": args,
            "result_text": result_text,
        }));
    }

    Value::Array(candidates)
}

fn message_content_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(st)) => st.clone(),
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for part in parts {
                if let Some(pobj) = part.as_object() {
                    if pobj.get("type").and_then(Value::as_str) == Some("text") {
                        out.push_str(&s(pobj.get("text")));
                    }
                }
            }
            out
        }
        Some(other) => s(Some(other)),
    }
}

pub fn extract_read_gate_candidates_from_messages(payload: &Value) -> Value {
    let all_messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let start = as_i64(payload.get("start"))
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0)
        .min(all_messages.len());
    let messages = &all_messages[start..];

    let mut candidates = Vec::new();
    let mut pos = 0usize;
    while pos < messages.len() {
        let Some(msg) = messages[pos].as_object() else {
            pos += 1;
            continue;
        };
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            pos += 1;
            continue;
        }
        let calls = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut results_by_id: HashMap<String, VecDeque<usize>> = HashMap::new();
        let mut rpos = pos + 1;
        while rpos < messages.len() {
            let Some(res) = messages[rpos].as_object() else {
                break;
            };
            if res.get("role").and_then(Value::as_str) != Some("tool") {
                break;
            }
            let cid = s(res.get("tool_call_id")).trim().to_string();
            if !cid.is_empty() {
                results_by_id.entry(cid).or_default().push_back(rpos);
            }
            rpos += 1;
        }

        for call in calls {
            let Some(cobj) = call.as_object() else {
                continue;
            };
            let cid = s(cobj.get("id")).trim().to_string();
            let Some(result_idx) = results_by_id.get_mut(&cid).and_then(VecDeque::pop_front) else {
                continue;
            };
            let Some(fn_obj) = cobj.get("function").and_then(Value::as_object) else {
                continue;
            };
            let name = fn_obj.get("name").and_then(Value::as_str).unwrap_or("");
            if !is_satisfying_tool(name) {
                continue;
            }
            let result_text = message_content_text(messages[result_idx].get("content"));
            if !gates::result_indicates_success(name, &result_text) {
                continue;
            }
            let args_raw = fn_obj.get("arguments");
            let args = match args_raw {
                None | Some(Value::Null) => Value::Object(Map::new()),
                Some(Value::String(st)) if st.is_empty() => Value::Object(Map::new()),
                Some(Value::String(st)) => match serde_json::from_str::<Value>(st) {
                    Ok(v) if v.is_object() => v,
                    _ => continue,
                },
                Some(v) if v.is_object() => v.clone(),
                _ => continue,
            };
            candidates.push(json!({
                "tool_name": name,
                "args": args,
                "result_text": result_text,
            }));
        }

        pos = rpos;
    }

    Value::Array(candidates)
}

pub fn evaluate_read_gate_targets(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let targets = payload
        .get("targets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let satisfied: HashSet<String> = payload
        .get("satisfied")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let turn_observed: HashSet<String> = payload
        .get("turn_observed")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut unread_raw: Vec<String> = Vec::new();
    for t in targets {
        let Some(tobj) = t.as_object() else {
            continue;
        };
        let raw = s(tobj.get("raw"));
        let abs = s(tobj.get("abs"));
        if abs.is_empty() || satisfied.contains(&abs) {
            continue;
        }
        if !truthy(tobj.get("exists")) {
            continue;
        }
        if truthy(tobj.get("freshness_covered")) {
            continue;
        }
        if turn_observed.contains(&abs) {
            continue;
        }
        unread_raw.push(raw);
    }

    if unread_raw.is_empty() {
        return json!({
            "refused": false,
            "unread_raw": [],
            "message": Value::Null,
        });
    }

    let message = gates::format_read_gate_refusal(&fn_name, &unread_raw);
    json!({
        "refused": true,
        "unread_raw": unread_raw,
        "message": message,
    })
}

pub fn extract_batch_edit_targets(payload: &Value) -> Value {
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let Some(edits) = fn_args.get("edits").and_then(Value::as_array) else {
        return json!({"targets": [], "unique_raws": []});
    };
    let batch_path = fn_args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let mut targets = Vec::new();
    let mut unique_raws: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (idx, e) in edits.iter().enumerate() {
        let Some(eobj) = e.as_object() else {
            continue;
        };
        let raw_path = eobj
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .unwrap_or(batch_path)
            .trim();
        if raw_path.is_empty() {
            continue;
        }
        targets.push(json!({"index": idx, "raw": raw_path}));
        if seen.insert(raw_path.to_string()) {
            unique_raws.push(raw_path.to_string());
        }
    }

    json!({
        "targets": targets,
        "unique_raws": unique_raws,
    })
}

pub fn partition_flagged_edits(payload: &Value) -> Value {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut skip_indices: Vec<usize> = Vec::new();
    let mut flagged_raw: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if !truthy(obj.get("flagged")) {
            continue;
        }
        let Some(idx) = as_i64(obj.get("index")).and_then(|i| usize::try_from(i).ok()) else {
            continue;
        };
        let raw = s(obj.get("raw"));
        skip_indices.push(idx);
        if !raw.is_empty() && seen.insert(raw.clone()) {
            flagged_raw.push(raw);
        }
    }

    json!({
        "skip_indices": skip_indices,
        "flagged_raw": flagged_raw,
    })
}

// ── RPC entry points ────────────────────────────────────────────────────────

pub fn rpc_plan_remote_run_command(payload: &Value) -> RpcResult<Value> {
    Ok(plan_remote_run_command(payload))
}
pub fn rpc_format_remote_run_command_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(format_remote_run_command_outcome(payload))
}
pub fn rpc_prepare_remote_project_tool_call(payload: &Value) -> RpcResult<Value> {
    Ok(prepare_remote_project_tool_call(payload))
}
pub fn rpc_resolve_fabric_workspace_target(payload: &Value) -> RpcResult<Value> {
    Ok(resolve_fabric_workspace_target(payload))
}
pub fn rpc_extract_fabric_placement_context(payload: &Value) -> RpcResult<Value> {
    Ok(extract_fabric_placement_context(payload))
}
pub fn rpc_plan_fabric_ssh_action(payload: &Value) -> RpcResult<Value> {
    Ok(plan_fabric_ssh_action(payload))
}
pub fn rpc_format_fabric_ssh_result(payload: &Value) -> RpcResult<Value> {
    Ok(format_fabric_ssh_result(payload))
}
pub fn rpc_evaluate_project_remote_preflight(payload: &Value) -> RpcResult<Value> {
    Ok(evaluate_project_remote_preflight(payload))
}
pub fn rpc_plan_batch_edit_gate_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(plan_batch_edit_gate_outcome(payload))
}
pub fn rpc_partition_delegated_gateway_children(payload: &Value) -> RpcResult<Value> {
    Ok(partition_delegated_gateway_children(payload))
}
pub fn rpc_merge_delegated_and_executed_receipts(payload: &Value) -> RpcResult<Value> {
    merge_delegated_and_executed_receipts(payload)
}
pub fn rpc_plan_program_limits_and_init(payload: &Value) -> RpcResult<Value> {
    Ok(plan_program_limits_and_init(payload))
}
pub fn rpc_settle_program_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(settle_program_outcome(payload))
}
pub fn rpc_annotate_disabled_gateway_error(payload: &Value) -> RpcResult<Value> {
    Ok(annotate_disabled_gateway_error(payload))
}
pub fn rpc_evaluate_program_gate(payload: &Value) -> RpcResult<Value> {
    Ok(evaluate_program_gate(payload))
}
pub fn rpc_compose_execute_gateway_settlement(payload: &Value) -> RpcResult<Value> {
    Ok(compose_execute_gateway_settlement(payload))
}
pub fn rpc_finalize_search_tools_payload(payload: &Value) -> RpcResult<Value> {
    Ok(finalize_search_tools_payload(payload))
}
pub fn rpc_prepare_ask_human_request(payload: &Value) -> RpcResult<Value> {
    Ok(prepare_ask_human_request(payload))
}
pub fn rpc_build_ask_human_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(build_ask_human_outcome(payload))
}
pub fn rpc_build_withdraw_question_outcome(payload: &Value) -> RpcResult<Value> {
    Ok(build_withdraw_question_outcome(payload))
}
pub fn rpc_parse_motion_video_tool_args(payload: &Value) -> RpcResult<Value> {
    Ok(parse_motion_video_tool_args(payload))
}
pub fn rpc_format_motion_video_tool_result(payload: &Value) -> RpcResult<Value> {
    Ok(format_motion_video_tool_result(payload))
}
pub fn rpc_build_video_revision_result(payload: &Value) -> RpcResult<Value> {
    Ok(build_video_revision_result(payload))
}
pub fn rpc_validate_deck_manifest(payload: &Value) -> RpcResult<Value> {
    Ok(validate_deck_manifest(payload))
}
pub fn rpc_plan_produce_work_unit_submission(payload: &Value) -> RpcResult<Value> {
    Ok(plan_produce_work_unit_submission(payload))
}
pub fn rpc_extract_read_gate_candidates_from_rounds(payload: &Value) -> RpcResult<Value> {
    Ok(extract_read_gate_candidates_from_rounds(payload))
}
pub fn rpc_extract_read_gate_candidates_from_messages(payload: &Value) -> RpcResult<Value> {
    Ok(extract_read_gate_candidates_from_messages(payload))
}
pub fn rpc_evaluate_read_gate_targets(payload: &Value) -> RpcResult<Value> {
    Ok(evaluate_read_gate_targets(payload))
}
pub fn rpc_extract_batch_edit_targets(payload: &Value) -> RpcResult<Value> {
    Ok(extract_batch_edit_targets(payload))
}
pub fn rpc_partition_flagged_edits(payload: &Value) -> RpcResult<Value> {
    Ok(partition_flagged_edits(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_run_command_plan_and_outcome() {
        let refused = plan_remote_run_command(&json!({
            "fn_args": {"command": "curl secret", "credentials": ["tok"]},
            "remote": {"agent_id": "abcdef123456", "root": "proj"},
        }));
        assert_eq!(refused["action"], "refuse_credentials");
        assert_eq!(refused["meta"]["badge"], "credential unavailable");
        assert_eq!(refused["meta"]["source"], "Remote:abcdef12");

        let planned = plan_remote_run_command(&json!({
            "fn_args": {"command": "ls -a", "timeout_s": 42},
            "remote": {"agent_id": "abcdef123456", "root": "proj"},
            "directory_listing": {"path": ".", "show_hidden": true},
            "file_find": null,
        }));
        assert_eq!(planned["action"], "execute");
        assert_eq!(planned["ls_params"]["show_hidden"], true);
        assert_eq!(planned["shell_params"]["timeout"], 42);
        assert_eq!(planned["shell_params"]["root"], "proj");

        let out = format_remote_run_command_outcome(&json!({
            "command": "echo hi",
            "remote": {"agent_id": "abcdef123456", "root": "proj"},
            "kind": "shell_ok",
            "text": "hi",
            "result": {"stdout": "hi\n", "stderr": "", "exit_code": 0, "timed_out": false},
        }));
        assert_eq!(out["meta"]["exitCode"], 0);
        assert_eq!(out["meta"]["output"], "hi");
    }

    #[test]
    fn prepare_remote_project_tool_and_retired_op() {
        let retired = prepare_remote_project_tool_call(&json!({
            "fn_name": "edit_file",
            "fn_args": {"path": "a.py", "edits": [{"anchor": "x", "content": "y", "operation": "insert_after"}]},
            "remote": {"agent_id": "123456789", "root": "r1"},
        }));
        assert_eq!(retired["action"], "refuse");
        assert_eq!(retired["badge"], "invalid edit");
        assert!(retired["text"].as_str().unwrap().contains("insert after"));

        let ok = prepare_remote_project_tool_call(&json!({
            "fn_name": "edit_file",
            "fn_args": {"path": "a.py", "edits": [{"anchor": "x", "content": "y"}]},
            "remote": {"agent_id": "123456789", "root": "r1"},
        }));
        assert_eq!(ok["action"], "dispatch");
        assert_eq!(ok["cmd_type"], "project_edit_file");
        assert_eq!(ok["params"]["file_receipts_version"], 1);
        assert_eq!(ok["params"]["edits"][0]["operation"], "replace");
        assert_eq!(ok["receipt_paths"], json!(["a.py"]));
    }

    #[test]
    fn fabric_workspace_placement_and_ssh() {
        let inv = json!({
            "workspaces": [{"id": "ws1", "bindings": [{"alias": "repo", "primary": true}]}],
            "nodes": [{
                "id": "n1",
                "name": "gpu-box",
                "resources": [{"id": "res1", "name": "work", "workspace": {"root": {"path": "/srv/work"}}}],
                "access": [{"id": "acc1", "kind": "ssh", "ssh": {"host": "10.0.0.1"}}],
            }],
        });
        let target = resolve_fabric_workspace_target(&json!({
            "inventory": inv,
            "workspace_id": "ws1",
            "fn_name": "read_files",
            "fn_args": {},
        }));
        assert_eq!(target["ok"], true);
        assert_eq!(target["logical"], "repo");

        let ctx = extract_fabric_placement_context(&json!({
            "inventory": inv,
            "workspace_id": "ws1",
            "resolved": {"alias": "repo", "relative": "a.py", "absolute": "/srv/work/a.py", "filesystem_id": "fs1"},
            "decision": {"node_id": "n1", "resource_id": "res1", "access": {"kind": "ssh", "id": "acc1"}},
            "fn_name": "read_files",
            "fn_args": {"path": "repo/a.py"},
        }));
        assert_eq!(ctx["source"], "gpu-box · ssh");
        assert_eq!(ctx["ssh_access"]["host"], "10.0.0.1");

        let ssh_plan = plan_fabric_ssh_action(&json!({
            "fn_name": "write_file",
            "fn_args": {"content": "hello"},
            "root_path": "/srv/work",
            "node_id": "n1",
            "resource_id": "res1",
            "filesystem_id": "fs1",
            "rel_inside": "a.py",
            "abs_target": "/srv/work/a.py",
            "expected_version": {"content_sha256": "abc"},
        }));
        assert_eq!(ssh_plan["supported"], true);
        assert_eq!(ssh_plan["ssh_kwargs"]["action"], "write");

        let ssh_res = format_fabric_ssh_result(&json!({
            "fn_name": "write_file",
            "logical": "repo/a.py",
            "node_name": "gpu-box",
            "error_code": "version_unknown",
            "error_message": "connection dropped",
            "retry_action": "reconcile",
        }));
        assert_eq!(ssh_res["badge"], "reconcile required");
        assert_eq!(ssh_res["extra"]["writeOk"], false);
    }

    #[test]
    fn batch_edit_gate_partial_and_refuse() {
        let partial = plan_batch_edit_gate_outcome(&json!({
            "gate": "read_first",
            "fn_name": "edit_file",
            "fn_args": {"atomic": false, "edits": [{"path": "a.py"}, {"path": "b.py"}]},
            "skip_indices": [0],
            "flagged_paths": ["a.py"],
        }));
        assert_eq!(partial["action"], "partial");
        assert_eq!(partial["admitted_indices"], json!([1]));
        assert_eq!(partial["batch_skips"]["0"], "read first");

        let refused = plan_batch_edit_gate_outcome(&json!({
            "gate": "stale",
            "fn_name": "edit_file",
            "fn_args": {"edits": [{"path": "a.py"}, {"path": "b.py"}]},
            "skip_indices": [0],
            "flagged_paths": ["a.py"],
        }));
        assert_eq!(refused["action"], "refuse");
        assert_eq!(refused["badge"], "stale");
    }

    #[test]
    fn gateway_delegation_and_settlement() {
        let sig = call_id_signature_local("read_files", &json!({"path": "a.py"}));
        let part = partition_delegated_gateway_children(&json!({
            "scope": "att\x001\x00w1",
            "state": {"scope": "att\x001\x00w1", "by_signature": {sig: ["dc_1"]}},
            "calls": [
                {"id": "gc_1", "function": {"name": "read_files"}, "_normalized_arguments": {"path": "a.py"}},
                {"id": "gc_2", "function": {"name": "list_dir"}, "_normalized_arguments": {}},
            ],
        }));
        assert_eq!(part["matched_scope"], true);
        assert_eq!(part["executing_indices"], json!([1]));
        assert_eq!(part["delegated"]["0"]["status"], "delegated");

        let merged = merge_delegated_and_executed_receipts(&json!({
            "total_calls": 2,
            "executing_indices": [1],
            "executed": [{"call_id": "gc_2", "status": "done"}],
            "delegated": part["delegated"],
        }))
        .unwrap();
        assert_eq!(merged.as_array().unwrap().len(), 2);
        assert_eq!(merged[0]["status"], "delegated");
        assert_eq!(merged[1]["status"], "done");

        let err = merge_delegated_and_executed_receipts(&json!({
            "total_calls": 2,
            "executing_indices": [0, 1],
            "executed": [{"call_id": "gc_1"}],
            "delegated": {},
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "RuntimeError");

        let ann = annotate_disabled_gateway_error(&json!({
            "error": {"attempted": "mcp__slack__post", "message": "unknown"},
            "disabled_tools": ["namespace:slack"],
        }));
        assert_eq!(ann["code"], "tool_disabled_by_user");
        assert_eq!(ann["disabled_rule"], "namespace:slack");
    }

    #[test]
    fn execute_gateway_settlement_and_program_gate() {
        assert_eq!(
            evaluate_program_gate(&json!({"mode": "off"}))["disabled"],
            true
        );
        assert_eq!(
            evaluate_program_gate(&json!({
                "mode": "auto", "programmatic_tier": "batch"
            }))["disabled"],
            true
        );
        assert_eq!(
            evaluate_program_gate(&json!({
                "mode": "auto", "programmatic_tier": "program"
            }))["disabled"],
            false
        );

        let composed = compose_execute_gateway_settlement(&json!({
            "payload": {"status": "ok", "warnings": [], "results": [
                {"status": "delegated", "name": "a"},
                {"status": "error", "name": "b"},
            ]},
            "program_entry": false,
        }));
        assert_eq!(composed["payload"]["status"], "partial_failure");
        assert_eq!(composed["delegated_count"], 1);
        assert_eq!(composed["needs_batch_error_check"], true);
        assert!(composed["error_envelope_spec"].is_null());

        let program = compose_execute_gateway_settlement(&json!({
            "payload": {"status": "error", "results": [], "warnings": [],
                "program": {
                    "status": "error",
                    "error": {"code": "syntax_error"},
                    "inputShapes": [{"tool": "x"}],
                }},
            "program_entry": true,
        }));
        assert_eq!(program["is_program"], true);
        assert_eq!(program["model_value"]["status"], "error");
        assert_eq!(program["model_value"]["inputs"][0]["tool"], "x");
        assert!(!program["error_envelope_spec"].is_null());

        let search = finalize_search_tools_payload(&json!({
            "result": {"status": "ok", "items": [], "total": 0},
            "repeat": 3,
            "fn_name": "search_tools",
            "query": "needle",
        }));
        assert_eq!(search["result"]["repeated_query"], 3);
        assert_eq!(search["ok"], true);
        assert_eq!(search["query_override"], "needle");
        assert!(search["content"].as_str().unwrap().contains("\"total\":0"));

        let settled = settle_program_outcome(&json!({
            "outcome_kind": "completed",
            "run": {"childCalls": []},
            "result_value": {"n": 7},
            "stats": {"engine": "js"},
            "result_delivery_stats": {"budget": 1},
        }));
        assert_eq!(settled["run"]["status"], "completed");
        assert_eq!(settled["stats"]["engine"], "js");
        assert_eq!(settled["stats"]["result_delivery"]["budget"], 1);
        assert_eq!(settled["stats"]["result_bytes"], 7);
    }

    #[test]
    fn ask_human_prepare_outcome_and_withdraw() {
        let missing = prepare_ask_human_request(&json!({
            "fn_args": {"questions": [{"question": "Only one?"}]},
            "guidance_id": "hg_123456789012",
            "rn": 3,
            "tc_id": "tc_1",
        }));
        assert_eq!(missing["mode"], "missing_question");

        let prep = prepare_ask_human_request(&json!({
            "fn_args": {"questions": [{"question": "Only one?"}, {"question": ""}]},
            "guidance_id": "hg_123456789012",
            "rn": 3,
            "tc_id": "tc_1",
        }));
        assert_eq!(prep["mode"], "single");
        assert_eq!(prep["question"], "Only one?");

        let batch = prepare_ask_human_request(&json!({
            "fn_args": {"questions": [{"question": "Q1?"}, {"question": "Q2?"}], "blocking": false},
            "guidance_id": "hg_123456789012",
            "rn": 3,
            "tc_id": "tc_1",
        }));
        assert_eq!(batch["mode"], "batch");
        assert_eq!(batch["blocking"], false);

        let out = build_ask_human_outcome(&json!({
            "outcome": "nonblocking",
            "mode": "single",
            "guidance_id": "hg_1",
            "question": "Continue?",
            "response_type": "free_text",
        }));
        assert_eq!(out["round_updates"]["guidanceBlocking"], false);
        assert_eq!(out["meta_spec"]["badge"], "asked");

        let wd = build_withdraw_question_outcome(&json!({
            "guidance_id": "hg_1",
            "reason": "no longer needed",
            "card": "unmarked",
        }));
        assert_eq!(wd["ok"], true);
        assert!(wd["tool_content"]
            .as_str()
            .unwrap()
            .contains("could not be marked"));
    }

    #[test]
    fn motion_video_and_read_gate_helpers() {
        let args = parse_motion_video_tool_args(&json!({
            "fn_name": "motion_video_render",
            "fn_args": {"project_dir": "vid", "output": "out.mp4"},
        }));
        assert_eq!(args["timeout"], 1800);
        assert_eq!(args["quality"], "standard");

        let formatted = format_motion_video_tool_result(&json!({
            "fn_name": "produce_video",
            "result": {"ok": true, "task_id": "t1"},
            "badge": "queued",
            "title": "video",
            "track_background": true,
            "round_num": 2,
        }));
        assert_eq!(formatted["extra"]["workUnitRef"]["kind"], "motion-video");
        assert!(formatted["tool_content"].as_str().unwrap().contains('\n'));

        let cands = extract_read_gate_candidates_from_messages(&json!({
            "messages": [
                {"role": "assistant", "tool_calls": [{"id": "c1", "function": {"name": "read_files", "arguments": "{\"path\":\"a.py\"}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "File: a.py\nhello"},
            ],
        }));
        assert_eq!(cands.as_array().unwrap().len(), 1);
        assert_eq!(cands[0]["tool_name"], "read_files");

        let batch_targets = extract_batch_edit_targets(&json!({
            "fn_args": {"path": "a.py", "edits": [{"anchor": "1"}, {"path": "b.py", "anchor": "2"}]},
        }));
        assert_eq!(batch_targets["unique_raws"], json!(["a.py", "b.py"]));

        let part = partition_flagged_edits(&json!({
            "items": [
                {"index": 0, "raw": "a.py", "flagged": true},
                {"index": 1, "raw": "a.py", "flagged": true},
                {"index": 2, "raw": "b.py", "flagged": false},
            ],
        }));
        assert_eq!(part["skip_indices"], json!([0, 1]));
        assert_eq!(part["flagged_raw"], json!(["a.py"]));
    }
}
