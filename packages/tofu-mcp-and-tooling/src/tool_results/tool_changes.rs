//! Extract deduplicated file-change list from persisted tool rounds.

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::error::RpcResult;

fn is_write_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file"
            | "edit_file"
            | "apply_diff"
            | "apply_diffs"
            | "insert_content"
            | "insert_contents"
    )
}

fn is_diff_tool(name: &str) -> bool {
    matches!(name, "apply_diff" | "apply_diffs")
}

fn is_insert_tool(name: &str) -> bool {
    matches!(name, "insert_content" | "insert_contents")
}

fn is_unified_edit_tool(name: &str) -> bool {
    name == "edit_file"
}

fn split_root(raw_path: &str) -> (String, String) {
    if raw_path.is_empty() || raw_path.starts_with('/') || raw_path.starts_with('~') {
        return (String::new(), raw_path.to_owned());
    }
    let Some(ci) = raw_path.find(':') else {
        return (String::new(), raw_path.to_owned());
    };
    if ci == 0 || ci >= 40 {
        return (String::new(), raw_path.to_owned());
    }
    if let Some(si) = raw_path.find('/') {
        if si < ci {
            return (String::new(), raw_path.to_owned());
        }
    }
    let rest = &raw_path[ci + 1..];
    let rest = if rest.is_empty() { "." } else { rest };
    (raw_path[..ci].to_owned(), rest.to_owned())
}

fn coerce_args(raw: Option<&Value>) -> Option<Map<String, Value>> {
    match raw? {
        Value::Object(m) => Some(m.clone()),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned()),
        _ => None,
    }
}

struct FileChange {
    path: String,
    action: String,
    ok: bool,
    count: i64,
    pending: bool,
    root: String,
}

fn nonempty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn set_change(
    changes: &mut IndexMap<String, FileChange>,
    raw_path: &str,
    action: &str,
    ok: bool,
    count: i64,
    pending: bool,
) {
    let (root, path) = split_root(raw_path);
    let key = format!("{root}|{path}");
    if let Some(prev) = changes.get_mut(&key) {
        prev.ok = prev.ok && ok;
        prev.count += count;
        prev.action = if prev.action == "created" && action == "written" {
            "created".to_owned()
        } else {
            action.to_owned()
        };
        prev.pending = pending;
    } else {
        changes.insert(
            key,
            FileChange {
                path,
                action: action.to_owned(),
                ok: ok && !action.is_empty(),
                count,
                pending,
                root,
            },
        );
    }
}

pub fn extract_file_changes(tool_rounds: &[Value]) -> Vec<Value> {
    let mut changes: IndexMap<String, FileChange> = IndexMap::new();

    for round in tool_rounds {
        let Some(robj) = round.as_object() else {
            continue;
        };
        let tn = robj.get("toolName").and_then(Value::as_str).unwrap_or("");
        let results = robj
            .get("results")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if tn == "run_command" && !results.is_empty() {
            if let Some(meta) = results[0].as_object() {
                if let Some(fcs) = meta.get("fileChanges").and_then(Value::as_array) {
                    for fc in fcs {
                        let Some(fc_obj) = fc.as_object() else {
                            continue;
                        };
                        let Some(p) = nonempty_str(fc_obj.get("path")) else {
                            continue;
                        };
                        let action = nonempty_str(fc_obj.get("action")).unwrap_or("modified");
                        set_change(&mut changes, p, action, true, 1, false);
                    }
                }
            }
            continue;
        }

        if !is_write_tool(tn) {
            continue;
        }

        if results.is_empty() {
            if robj.get("status").and_then(Value::as_str) == Some("searching") {
                if let Some(args) = coerce_args(robj.get("toolArgs")) {
                    let mut paths: Vec<String> = Vec::new();
                    let batch_path = nonempty_str(args.get("path")).map(str::to_owned);
                    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                        for e in edits {
                            if let Some(eobj) = e.as_object() {
                                if let Some(p) = nonempty_str(eobj.get("path"))
                                    .map(str::to_owned)
                                    .or_else(|| batch_path.clone())
                                {
                                    paths.push(p);
                                }
                            }
                        }
                    } else if let Some(bp) = batch_path {
                        paths.push(bp);
                    }
                    let pending_action = if is_unified_edit_tool(tn) {
                        "editing…"
                    } else if is_diff_tool(tn) {
                        "patching…"
                    } else if is_insert_tool(tn) {
                        "inserting…"
                    } else {
                        "writing…"
                    };
                    for p in paths {
                        let (root, path) = split_root(&p);
                        let key = format!("{root}|{path}");
                        if !changes.contains_key(&key) {
                            set_change(&mut changes, &p, pending_action, true, 0, true);
                        }
                    }
                }
            }
            continue;
        }

        let meta = results[0].as_object();
        let ok = meta.and_then(|m| m.get("writeOk")).and_then(Value::as_bool) != Some(false);

        if is_diff_tool(tn) || is_insert_tool(tn) || is_unified_edit_tool(tn) {
            if let Some(args) = coerce_args(robj.get("toolArgs")) {
                let batch_path = nonempty_str(args.get("path")).map(str::to_owned);
                if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                    let mut handled = false;
                    for e in edits {
                        let Some(eobj) = e.as_object() else {
                            continue;
                        };
                        let Some(edit_path) = nonempty_str(eobj.get("path"))
                            .map(str::to_owned)
                            .or_else(|| batch_path.clone())
                        else {
                            continue;
                        };
                        let action = if is_unified_edit_tool(tn) {
                            let op = eobj.get("operation").and_then(Value::as_str).unwrap_or("");
                            if op.starts_with("insert_") {
                                "inserted"
                            } else {
                                "patched"
                            }
                        } else if is_insert_tool(tn) {
                            "inserted"
                        } else {
                            "patched"
                        };
                        set_change(&mut changes, &edit_path, action, ok, 1, false);
                        handled = true;
                    }
                    if handled {
                        continue;
                    }
                }
                if let Some(p) = batch_path {
                    let action = if is_insert_tool(tn) {
                        "inserted"
                    } else {
                        "patched"
                    };
                    set_change(&mut changes, &p, action, ok, 1, false);
                    continue;
                }
            }
        }

        if tn == "write_file" {
            if let Some(args) = coerce_args(robj.get("toolArgs")) {
                if let Some(p) = nonempty_str(args.get("path")) {
                    let badge = meta
                        .and_then(|m| m.get("badge"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let action = if badge.contains("created") {
                        "created"
                    } else {
                        "written"
                    };
                    set_change(&mut changes, p, action, ok, 1, false);
                    continue;
                }
            }
        }

        let mut title = meta
            .and_then(|m| m.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("");
        for prefix in ["✅", "❌", "📝"] {
            if let Some(rest) = title.strip_prefix(prefix) {
                title = rest.trim_start();
                break;
            }
        }
        if !title.is_empty() && title != tn {
            let action = if is_diff_tool(tn) {
                "patched"
            } else if is_insert_tool(tn) {
                "inserted"
            } else {
                "written"
            };
            set_change(&mut changes, title, action, ok, 1, false);
        }
    }

    changes
        .into_values()
        .map(|fc| {
            json!({
                "path": fc.path,
                "action": fc.action,
                "ok": fc.ok,
                "count": fc.count,
                "pending": fc.pending,
                "root": fc.root,
            })
        })
        .collect()
}

pub fn op_extract_file_changes(payload: &Value) -> RpcResult<Value> {
    let rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(Value::Array(extract_file_changes(rounds)))
}

pub fn op_split_root(payload: &Value) -> RpcResult<Value> {
    let raw = payload
        .get("raw_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (root, path) = split_root(raw);
    Ok(json!([root, path]))
}
