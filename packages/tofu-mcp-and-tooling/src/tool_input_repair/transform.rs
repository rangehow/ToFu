//! Cross-harness shape repair: parameter-KEY aliases and structural transforms.

use std::collections::HashMap;

use indexmap::IndexSet;
use serde_json::{json, Map, Value};

use crate::error::RpcResult;

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn param_aliases_for(tool_name: &str) -> &'static [(&'static str, &'static str)] {
    match tool_name {
        "apply_diff" => &[
            ("file_path", "path"),
            ("filepath", "path"),
            ("filename", "path"),
            ("old_string", "search"),
            ("old_str", "search"),
            ("oldText", "search"),
            ("new_string", "replace"),
            ("new_str", "replace"),
            ("newText", "replace"),
            ("filePath", "path"),
            ("oldString", "search"),
            ("newString", "replace"),
            ("replaceAll", "replace_all"),
        ],
        "apply_diffs" | "insert_contents" => &[("file_path", "path"), ("filepath", "path")],
        "write_file" => &[
            ("file_path", "path"),
            ("filepath", "path"),
            ("filename", "path"),
            ("filePath", "path"),
            ("file_text", "content"),
            ("contents", "content"),
            ("text", "content"),
            ("data", "content"),
        ],
        "insert_content" => &[
            ("file_path", "path"),
            ("filepath", "path"),
            ("filename", "path"),
            ("text", "content"),
        ],
        "read_files" => &[
            ("file_path", "path"),
            ("filepath", "path"),
            ("filename", "path"),
            ("filePath", "path"),
            ("paths", "reads"),
            ("file_paths", "reads"),
            ("files", "reads"),
        ],
        "list_dir" => &[
            ("file_path", "path"),
            ("directory", "path"),
            ("dir", "path"),
            ("dir_path", "path"),
        ],
        "search_files" | "grep_search" => &[
            ("regex", "pattern"),
            ("query", "pattern"),
            ("search", "pattern"),
            ("glob", "include"),
            ("file_pattern", "include"),
            ("head_limit", "max_results"),
        ],
        "find_files" => &[
            ("glob", "pattern"),
            ("name", "pattern"),
            ("file_path", "path"),
            ("directory", "path"),
        ],
        "run_command" => &[
            ("cmd", "command"),
            ("shell_command", "command"),
            ("script", "command"),
            ("timeout", "timeout_s"),
        ],
        "fetch_url" => &[("link", "url")],
        "read_tool_artifact" | "search_tool_artifact" => &[("ref", "artifact_ref")],
        "load_skill" => &[("name", "skill_id"), ("skill", "skill_id")],
        _ => &[],
    }
}

fn item_param_aliases_for(
    tool_name: &str,
) -> &'static [(&'static str, &'static [(&'static str, &'static str)])] {
    match tool_name {
        "edit_file" => &[(
            "edits",
            &[
                ("file_path", "path"),
                ("filepath", "path"),
                ("filename", "path"),
                ("filePath", "path"),
                ("old_string", "anchor"),
                ("old_str", "anchor"),
                ("oldText", "anchor"),
                ("oldString", "anchor"),
                ("new_string", "content"),
                ("new_str", "content"),
                ("newText", "content"),
                ("newString", "content"),
                ("replaceAll", "replace_all"),
            ],
        )],
        _ => &[],
    }
}

pub fn apply_param_aliases(
    tool_name: &str,
    args: &mut Map<String, Value>,
    expected: &HashMap<String, String>,
) -> Vec<(String, String)> {
    let mut log = Vec::new();
    for &(alias, canonical) in param_aliases_for(tool_name) {
        if !expected.contains_key(canonical) {
            continue;
        }
        if !args.contains_key(alias) || args.contains_key(canonical) || expected.contains_key(alias)
        {
            continue;
        }
        if let Some(v) = args.shift_remove(alias) {
            args.insert(canonical.to_owned(), v);
            log.push((canonical.to_owned(), "param_alias".to_owned()));
        }
    }
    log
}

pub fn apply_item_param_aliases(
    tool_name: &str,
    args: &mut Map<String, Value>,
    item_expected_by_array: &HashMap<String, HashMap<String, String>>,
) -> Vec<(String, String)> {
    let mut log = Vec::new();
    for &(array_key, aliases) in item_param_aliases_for(tool_name) {
        let Some(expected) = item_expected_by_array.get(array_key) else {
            continue;
        };
        let Some(items) = args.get(array_key).and_then(Value::as_array) else {
            continue;
        };
        let mut repaired_items: Option<Vec<Value>> = None;
        for (index, item) in items.iter().enumerate() {
            let Some(iobj) = item.as_object() else {
                continue;
            };
            let renames: Vec<(&str, &str)> = aliases
                .iter()
                .copied()
                .filter(|&(alias, canonical)| {
                    expected.contains_key(canonical)
                        && iobj.contains_key(alias)
                        && !iobj.contains_key(canonical)
                        && !expected.contains_key(alias)
                })
                .collect();
            if renames.is_empty() {
                continue;
            }
            let list = repaired_items.get_or_insert_with(|| items.clone());
            let mut renamed = iobj.clone();
            for (alias, canonical) in renames {
                if let Some(v) = renamed.shift_remove(alias) {
                    renamed.insert(canonical.to_owned(), v);
                    log.push((
                        format!("{array_key}[{index}].{canonical}"),
                        "item_param_alias".to_owned(),
                    ));
                }
            }
            list[index] = Value::Object(renamed);
        }
        if let Some(new_items) = repaired_items {
            args.insert(array_key.to_owned(), Value::Array(new_items));
        }
    }
    log
}

pub fn transform_multiedit_to_apply_diffs(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let Some(edits) = args.get("edits").and_then(Value::as_array) else {
        return (args.clone(), false);
    };
    if edits.is_empty() {
        return (args.clone(), false);
    }
    let mut shared_path = String::new();
    for k in ["file_path", "filepath", "filename", "path"] {
        if let Some(s) = args
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            shared_path = s.to_owned();
            break;
        }
    }
    let looks_multiedit = edits.iter().any(|e| {
        e.as_object()
            .map(|o| {
                [
                    "old_string",
                    "old_str",
                    "oldText",
                    "new_string",
                    "new_str",
                    "newText",
                ]
                .iter()
                .any(|k| o.contains_key(*k))
            })
            .unwrap_or(false)
    });
    if !looks_multiedit && shared_path.is_empty() {
        return (args.clone(), false);
    }
    const ITEM_RENAMES: &[(&str, &str)] = &[
        ("old_string", "search"),
        ("old_str", "search"),
        ("oldText", "search"),
        ("new_string", "replace"),
        ("new_str", "replace"),
        ("newText", "replace"),
        ("file_path", "path"),
        ("filepath", "path"),
        ("filename", "path"),
    ];
    let mut new_edits = Vec::with_capacity(edits.len());
    for e in edits {
        let Some(eobj) = e.as_object() else {
            new_edits.push(e.clone());
            continue;
        };
        let mut ne = eobj.clone();
        for &(src, dst) in ITEM_RENAMES {
            if ne.contains_key(src) && !ne.contains_key(dst) {
                if let Some(v) = ne.shift_remove(src) {
                    ne.insert(dst.to_owned(), v);
                }
            }
        }
        if !shared_path.is_empty() && !ne.get("path").map(is_truthy).unwrap_or(false) {
            ne.insert("path".to_owned(), Value::String(shared_path.clone()));
        }
        new_edits.push(Value::Object(ne));
    }
    let mut out = Map::new();
    for (k, v) in args {
        if !matches!(k.as_str(), "file_path" | "filepath" | "filename" | "path") {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("edits".to_owned(), Value::Array(new_edits));
    (out, true)
}

fn distribute_shared_edit_path(edits: &[Value], shared_path: &str) -> (Vec<Value>, bool) {
    let inferred = shared_path.trim().is_empty();
    let path = if !inferred {
        shared_path.to_owned()
    } else {
        let mut unique: IndexSet<String> = IndexSet::new();
        for edit in edits {
            if let Some(s) = edit
                .as_object()
                .and_then(|o| o.get("path"))
                .and_then(Value::as_str)
            {
                if !s.trim().is_empty() {
                    unique.insert(s.to_owned());
                }
            }
        }
        if unique.len() != 1 {
            return (edits.to_vec(), false);
        }
        unique[0].clone()
    };
    let mut repaired = false;
    let mut filled = edits.to_vec();
    for (idx, edit) in edits.iter().enumerate() {
        let Some(eobj) = edit.as_object() else {
            continue;
        };
        match eobj.get("path") {
            Some(Value::String(s)) if !s.trim().is_empty() => continue,
            Some(Value::String(_)) | Some(Value::Null) | None => {}
            Some(_) => continue,
        }
        let mut updated = eobj.clone();
        updated.insert("path".to_owned(), Value::String(path.clone()));
        filled[idx] = Value::Object(updated);
        repaired = repaired || inferred || eobj.contains_key("path");
    }
    (filled, repaired)
}

fn first_truthy_str(obj: &Map<String, Value>, keys: &[&str]) -> String {
    for &k in keys {
        if let Some(v) = obj.get(k) {
            if is_truthy(v) {
                if let Some(s) = v.as_str() {
                    return s.to_owned();
                }
            }
        }
    }
    String::new()
}

fn transform_legacy_edit_to_edit_file(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    const PATH_KEYS: &[&str] = &["path", "file_path", "filepath", "filename", "filePath"];
    let source_edits = args.get("edits").and_then(Value::as_array);
    let (candidates, shared_path): (Vec<Value>, String) =
        if let Some(se) = source_edits.filter(|a| !a.is_empty()) {
            (se.clone(), first_truthy_str(args, PATH_KEYS))
        } else if let Some(edit_val) = args.get("edit") {
            let cands: Vec<Value> = match edit_val {
                Value::Array(arr) => arr.iter().filter(|e| e.is_object()).cloned().collect(),
                Value::Object(_) => vec![edit_val.clone()],
                _ => return (args.clone(), false),
            };
            if cands.is_empty() {
                return (args.clone(), false);
            }
            (cands, first_truthy_str(args, PATH_KEYS))
        } else if [
            "anchor",
            "search",
            "old_string",
            "old_str",
            "oldText",
            "oldString",
        ]
        .iter()
        .any(|k| args.contains_key(*k))
        {
            (vec![Value::Object(args.clone())], String::new())
        } else {
            return (args.clone(), false);
        };

    let mut normalized: Vec<Value> = Vec::with_capacity(candidates.len());
    let mut changed = !source_edits.map(|a| !a.is_empty()).unwrap_or(false);

    for edit_val in candidates {
        let Some(orig_edit) = edit_val.as_object() else {
            normalized.push(edit_val);
            continue;
        };
        let mut edit = orig_edit.clone();
        if let Some(op_val) = edit.get("operation") {
            if op_val.is_null() || op_val.as_str() == Some("replace") {
                edit.shift_remove("operation");
                changed = true;
            } else {
                normalized.push(Value::Object(edit));
                continue;
            }
            if edit.contains_key("anchor") {
                normalized.push(Value::Object(edit));
                continue;
            }
        }
        let path_val = {
            let found = first_truthy_str(&edit, PATH_KEYS);
            if !found.is_empty() {
                found
            } else {
                shared_path.clone()
            }
        };
        let search = [
            "search",
            "old_string",
            "old_str",
            "oldText",
            "oldString",
            "old",
        ]
        .iter()
        .find_map(|k| edit.get(*k))
        .cloned();
        let replacement = [
            "replace",
            "new_string",
            "new_str",
            "newText",
            "newString",
            "new",
        ]
        .iter()
        .find_map(|k| edit.get(*k))
        .cloned();

        let mut unified = Map::new();
        if let Some(s_val) = search {
            unified.insert("path".to_owned(), Value::String(path_val));
            unified.insert("anchor".to_owned(), s_val);
            unified.insert(
                "content".to_owned(),
                replacement.unwrap_or_else(|| Value::String(String::new())),
            );
        } else if edit.contains_key("anchor") && edit.contains_key("position") {
            let op_str = if edit.get("position").and_then(Value::as_str) == Some("before") {
                "insert_before"
            } else {
                "insert_after"
            };
            unified.insert("path".to_owned(), Value::String(path_val));
            unified.insert("operation".to_owned(), Value::String(op_str.to_owned()));
            unified.insert(
                "anchor".to_owned(),
                edit.get("anchor").cloned().unwrap_or(Value::Null),
            );
            unified.insert(
                "content".to_owned(),
                edit.get("content")
                    .or_else(|| edit.get("text"))
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
        } else {
            normalized.push(Value::Object(edit));
            continue;
        }
        for opt in ["replace_all", "description"] {
            if let Some(v) = edit.get(opt) {
                unified.insert(opt.to_owned(), v.clone());
            }
        }
        if let Some(v) = edit.get("replaceAll") {
            if !unified.contains_key("replace_all") {
                unified.insert("replace_all".to_owned(), v.clone());
            }
        }
        normalized.push(Value::Object(unified));
        changed = true;
    }

    let (normalized, paths_repaired) = distribute_shared_edit_path(&normalized, &shared_path);

    let mut out = Map::new();
    out.insert("edits".to_owned(), Value::Array(normalized));
    if let Some(desc) = args.get("description").filter(|v| is_truthy(v)) {
        out.insert("description".to_owned(), desc.clone());
    }
    if let Some(atomic) = args.get("atomic") {
        out.insert("atomic".to_owned(), atomic.clone());
    }
    let undeclared = args
        .keys()
        .any(|k| !out.contains_key(k) && k != "path" && k != "description");
    (out, changed || paths_repaired || undeclared)
}

fn transform_todo_write_nested_envelope(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let Some(todos) = args.get("todos").and_then(Value::as_array) else {
        return (args.clone(), false);
    };
    if todos.len() != 1 {
        return (args.clone(), false);
    }
    let Some(element) = todos[0].as_object() else {
        return (args.clone(), false);
    };
    if element.contains_key("content") {
        return (args.clone(), false);
    }
    let Some(inner) = element.get("todos").and_then(Value::as_array) else {
        return (args.clone(), false);
    };
    let mut out = Map::new();
    for (k, v) in args {
        if k != "todos" {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("todos".to_owned(), Value::Array(inner.clone()));
    for key in ["operation", "reason", "parent_todo_id", "explanation"] {
        if !out.contains_key(key) {
            if let Some(Value::String(s)) = element.get(key) {
                out.insert(key.to_owned(), Value::String(s.clone()));
            }
        }
    }
    (out, true)
}

fn transform_todo_list_command(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let Some(cmd) = args.get("command").and_then(Value::as_str) else {
        return (args.clone(), false);
    };
    let low = cmd.trim().to_ascii_lowercase();
    if !matches!(
        low.as_str(),
        "create" | "complete" | "load" | "add" | "remove" | "lookup"
    ) || args.contains_key("todos")
    {
        return (args.clone(), false);
    }
    let mut out = args.clone();
    out.insert("todos".to_owned(), Value::Array(Vec::new()));
    out.insert("_todo_list_command".to_owned(), Value::Bool(true));
    (out, true)
}

fn transform_update_plan(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let Some(plan) = args.get("plan").and_then(Value::as_array) else {
        return (args.clone(), false);
    };
    if args.contains_key("todos") {
        return (args.clone(), false);
    }
    let mut out = Map::new();
    for (k, v) in args {
        if k != "plan" {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("todos".to_owned(), Value::Array(plan.clone()));
    (out, true)
}

fn transform_kimi_todo_items(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let Some(todos) = args.get("todos").and_then(Value::as_array) else {
        return (args.clone(), false);
    };
    if todos.is_empty() {
        return (args.clone(), false);
    }
    let mut items = Vec::with_capacity(todos.len());
    let mut foreign = false;
    for item in todos {
        let Some(iobj) = item.as_object() else {
            items.push(item.clone());
            continue;
        };
        let mut new = iobj.clone();
        if !new.contains_key("content") && new.get("title").map(Value::is_string).unwrap_or(false) {
            if let Some(v) = new.shift_remove("title") {
                new.insert("content".to_owned(), v);
                foreign = true;
            }
        }
        if new.get("status").and_then(Value::as_str) == Some("done") {
            new.insert("status".to_owned(), Value::String("completed".to_owned()));
            foreign = true;
        }
        items.push(Value::Object(new));
    }
    if !foreign {
        return (args.clone(), false);
    }
    let mut out = args.clone();
    out.insert("todos".to_owned(), Value::Array(items));
    (out, true)
}

fn transform_harness_todo_items(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let Some(todos) = args.get("todos").and_then(Value::as_array) else {
        return (args.clone(), false);
    };
    if todos.is_empty() {
        return (args.clone(), false);
    }
    let mut items = Vec::with_capacity(todos.len());
    let mut foreign = false;
    for item in todos {
        let Some(iobj) = item.as_object() else {
            items.push(item.clone());
            continue;
        };
        if matches!(
            iobj.get("status").and_then(Value::as_str),
            Some("cancelled" | "canceled")
        ) {
            let text = ["content", "step", "description"]
                .iter()
                .find_map(|k| iobj.get(*k))
                .and_then(Value::as_str);
            if text.map(|s| !s.trim().is_empty()).unwrap_or(false) {
                foreign = true;
                continue;
            }
        }
        let mut new = iobj.clone();
        if ["step", "description", "priority", "activeForm"]
            .iter()
            .any(|k| new.contains_key(*k))
        {
            foreign = true;
        }
        if !new.contains_key("content") {
            for src in ["step", "description"] {
                if new.get(src).map(Value::is_string).unwrap_or(false) {
                    if let Some(v) = new.shift_remove(src) {
                        new.insert("content".to_owned(), v);
                    }
                    break;
                }
            }
        }
        items.push(Value::Object(new));
    }
    if !foreign {
        return (args.clone(), false);
    }
    let mut out = args.clone();
    out.insert("todos".to_owned(), Value::Array(items));
    (out, true)
}

fn transform_todo_write(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let mut cur = args.clone();
    let mut changed_any = false;
    for f in [
        transform_todo_write_nested_envelope,
        transform_todo_list_command,
        transform_update_plan,
        transform_kimi_todo_items,
        transform_harness_todo_items,
    ] {
        let (next, c) = f(&cur);
        cur = next;
        changed_any = changed_any || c;
    }
    (cur, changed_any)
}

fn ask_human_question(item: &Value) -> Option<Map<String, Value>> {
    let obj = item.as_object()?;
    let question = obj
        .get("question")
        .filter(|v| is_truthy(v))
        .or_else(|| obj.get("header").filter(|v| is_truthy(v)))?;
    let mut out = Map::new();
    out.insert("question".to_owned(), question.clone());
    if let Some(options) = obj
        .get("options")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let mapped: Vec<Value> = options
            .iter()
            .filter_map(|o| match o {
                Value::String(s) => Some(json!({"label": s})),
                Value::Object(_) => Some(o.clone()),
                _ => None,
            })
            .collect();
        out.insert("options".to_owned(), Value::Array(mapped));
        let rt = obj
            .get("response_type")
            .filter(|v| is_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String("choice".to_owned()));
        out.insert("response_type".to_owned(), rt);
    } else {
        let rt = obj
            .get("response_type")
            .filter(|v| is_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String("free_text".to_owned()));
        out.insert("response_type".to_owned(), rt);
    }
    Some(out)
}

pub fn transform_askuserquestion_to_ask_human(
    args: &Map<String, Value>,
) -> (Map<String, Value>, bool) {
    if args.get("question").map(is_truthy).unwrap_or(false) {
        return (args.clone(), false);
    }
    let Some(questions) = args.get("questions").and_then(Value::as_array) else {
        return (args.clone(), false);
    };
    if questions.is_empty() {
        return (args.clone(), false);
    }
    if questions.len() > 1 {
        let mut out = args.clone();
        let mapped: Vec<Value> = questions
            .iter()
            .map(|item| {
                ask_human_question(item)
                    .map(Value::Object)
                    .unwrap_or_else(|| item.clone())
            })
            .collect();
        out.insert("questions".to_owned(), Value::Array(mapped));
        if !out.get("response_type").map(is_truthy).unwrap_or(false) {
            out.insert(
                "response_type".to_owned(),
                Value::String("free_text".to_owned()),
            );
        }
        return if &out != args {
            (out, true)
        } else {
            (args.clone(), false)
        };
    }
    let Some(mut lifted) = ask_human_question(&questions[0]) else {
        return (args.clone(), false);
    };
    if let Some(blocking) = args.get("blocking") {
        lifted.insert("blocking".to_owned(), blocking.clone());
    }
    (lifted, true)
}

fn transform_str_replace_file_to_apply_diff(
    args: &Map<String, Value>,
) -> (Map<String, Value>, bool) {
    let Some(edit) = args.get("edit").and_then(Value::as_object) else {
        return (args.clone(), false);
    };
    if args.contains_key("search") || args.contains_key("replace") {
        return (args.clone(), false);
    }
    let (Some(old), Some(new)) = (
        edit.get("old").and_then(Value::as_str),
        edit.get("new").and_then(Value::as_str),
    ) else {
        return (args.clone(), false);
    };
    let mut out = Map::new();
    for (k, v) in args {
        if k != "edit" {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("search".to_owned(), Value::String(old.to_owned()));
    out.insert("replace".to_owned(), Value::String(new.to_owned()));
    if let Some(Value::Bool(b)) = edit.get("replace_all") {
        out.insert("replace_all".to_owned(), Value::Bool(*b));
    }
    (out, true)
}

fn transform_foreign_read_range(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    if args.contains_key("start_line") || args.contains_key("end_line") {
        return (args.clone(), false);
    }
    let start_val = args.get("line_offset").or_else(|| args.get("offset"));
    let count_val = args.get("n_lines").or_else(|| args.get("limit"));
    if matches!(start_val, None | Some(Value::Null))
        && matches!(count_val, None | Some(Value::Null))
    {
        return (args.clone(), false);
    }
    let start = match start_val {
        None | Some(Value::Null) => None,
        Some(v) if !v.is_boolean() => {
            let Some(n) = v.as_i64() else {
                return (args.clone(), false);
            };
            if n < 1 {
                return (args.clone(), false);
            }
            Some(n)
        }
        _ => return (args.clone(), false),
    };
    let count = match count_val {
        None | Some(Value::Null) => None,
        Some(v) if !v.is_boolean() => {
            let Some(n) = v.as_i64() else {
                return (args.clone(), false);
            };
            if n < 1 {
                return (args.clone(), false);
            }
            Some(n)
        }
        _ => return (args.clone(), false),
    };
    let mut out = args.clone();
    if let Some(s) = start {
        out.insert("start_line".to_owned(), json!(s));
    }
    if let Some(c) = count {
        out.insert("end_line".to_owned(), json!(start.unwrap_or(1) + c - 1));
    }
    (out, true)
}

const FOREIGN_EDIT_KEY_SPELLINGS: &[&str] = &[
    "file_path",
    "filepath",
    "filename",
    "filePath",
    "old_string",
    "old_str",
    "oldText",
    "oldString",
    "new_string",
    "new_str",
    "newText",
    "newString",
    "file_text",
    "contents",
    "text",
    "data",
    "edit",
];

fn edit_payload_is_foreign(args: &Map<String, Value>) -> bool {
    if FOREIGN_EDIT_KEY_SPELLINGS
        .iter()
        .any(|k| args.contains_key(*k))
    {
        return true;
    }
    args.get("edits")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().any(|e| {
                e.as_object()
                    .map(|o| {
                        FOREIGN_EDIT_KEY_SPELLINGS
                            .iter()
                            .any(|k| o.contains_key(*k))
                    })
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

fn first_path_spelling(args: &Map<String, Value>) -> String {
    for k in ["path", "file_path", "filepath", "filename", "filePath"] {
        if let Some(s) = args
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return s.to_owned();
        }
    }
    String::new()
}

fn backfill_caption(
    args: &Map<String, Value>,
    verb: &str,
    foreign: bool,
    paths: &[String],
) -> (Map<String, Value>, bool) {
    if !foreign || args.get("description").map(is_truthy).unwrap_or(false) {
        return (args.clone(), false);
    }
    let unique: IndexSet<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| !p.is_empty())
        .collect();
    let caption = if unique.len() == 1 {
        format!("{verb} {}", unique[0])
    } else if !unique.is_empty() {
        format!("{verb} {} files", unique.len())
    } else {
        format!("{verb} file")
    };
    let mut out = args.clone();
    out.insert("description".to_owned(), Value::String(caption));
    (out, true)
}

fn transform_write_file(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let p = first_path_spelling(args);
    backfill_caption(args, "Write", edit_payload_is_foreign(args), &[p])
}

fn transform_apply_diff(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let foreign = FOREIGN_EDIT_KEY_SPELLINGS
        .iter()
        .filter(|&&k| k != "edit")
        .any(|k| args.contains_key(*k));
    let (next, changed) = transform_str_replace_file_to_apply_diff(args);
    let p = first_path_spelling(&next);
    let (final_args, filled) = backfill_caption(&next, "Edit", foreign || changed, &[p]);
    (final_args, changed || filled)
}

fn transform_apply_diffs(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let foreign = edit_payload_is_foreign(args);
    let (mut next, changed) = transform_multiedit_to_apply_diffs(args);
    if !foreign {
        return (next, changed);
    }
    let Some(edits) = next.get("edits").and_then(Value::as_array) else {
        return (next, changed);
    };
    let mut filled = false;
    let mut new_edits = Vec::with_capacity(edits.len());
    for e in edits {
        if let Some(eobj) = e.as_object() {
            if !eobj.get("description").map(is_truthy).unwrap_or(false) {
                if let Some(p) = eobj
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let mut ne = eobj.clone();
                    ne.insert("description".to_owned(), Value::String(format!("Edit {p}")));
                    new_edits.push(Value::Object(ne));
                    filled = true;
                    continue;
                }
            }
        }
        new_edits.push(e.clone());
    }
    if filled {
        next.insert("edits".to_owned(), Value::Array(new_edits));
    }
    (next, changed || filled)
}

fn transform_edit_file(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let foreign = edit_payload_is_foreign(args);
    let (next, changed) = transform_legacy_edit_to_edit_file(args);
    let paths: Vec<String> = next
        .get("edits")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    e.as_object()
                        .and_then(|o| o.get("path"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    let (final_args, filled) = backfill_caption(&next, "Edit", foreign, &paths);
    (final_args, changed || filled)
}

fn transform_run_command(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let mut out = args.clone();
    let mut changed = false;
    for key in ["command", "cmd"] {
        if let Some(arr) = out.get(key).and_then(Value::as_array) {
            if !arr.is_empty() && arr.iter().all(Value::is_string) {
                let joined: String = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
                out.insert(key.to_owned(), Value::String(joined));
                changed = true;
            }
        }
    }
    if let Some(timeout) = out.get("timeout") {
        if !timeout.is_boolean() {
            if let Some(t) = timeout.as_f64() {
                if t > 86400.0 {
                    // Python round() uses round-half-to-even; match it.
                    let scaled = t / 1000.0;
                    let rounded = scaled.round_ties_even() as i64;
                    out.insert("timeout".to_owned(), json!(rounded.max(1)));
                    changed = true;
                }
            }
        }
    }
    if changed {
        (out, true)
    } else {
        (args.clone(), false)
    }
}

fn transform_search_files(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    if args.get("count_only") == Some(&Value::Bool(true)) {
        return (args.clone(), false);
    }
    if let Some(mode) = args.get("output_mode").and_then(Value::as_str) {
        let low = mode.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "count" | "count_matches") {
            let mut out = args.clone();
            out.insert("count_only".to_owned(), Value::Bool(true));
            return (out, true);
        }
    }
    (args.clone(), false)
}

fn transform_spawn_agents(
    args: &Map<String, Value>,
    resolved_role: Option<&str>,
) -> (Map<String, Value>, bool) {
    if args.get("agents").map(Value::is_array).unwrap_or(false) {
        return (args.clone(), false);
    }
    let Some(prompt) = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (args.clone(), false);
    };
    let mut out = args.clone();
    let mut agent = Map::new();
    agent.insert("objective".to_owned(), Value::String(prompt.to_owned()));
    if let Some(role) = resolved_role {
        if !role.is_empty() && role != "general" {
            agent.insert("role".to_owned(), Value::String(role.to_owned()));
        }
    }
    out.insert(
        "agents".to_owned(),
        Value::Array(vec![Value::Object(agent)]),
    );
    (out, true)
}

fn transform_poll(args: &Map<String, Value>) -> (Map<String, Value>, bool) {
    let mut out = args.clone();
    if !out.contains_key("wait_s") {
        if let Some(v) = out.shift_remove("timeout_seconds") {
            out.insert("wait_s".to_owned(), v);
        } else if out.get("action").and_then(Value::as_str) == Some("wait") {
            if let Some(v) = out.shift_remove("timeout") {
                out.insert("wait_s".to_owned(), v);
            }
        }
    }
    for key in ["agent_ids", "assignment_ids"] {
        if !out.contains_key("ids") && out.get(key).map(Value::is_array).unwrap_or(false) {
            if let Some(v) = out.shift_remove(key) {
                out.insert("ids".to_owned(), v);
            }
        }
    }
    out.shift_remove("wait_for");
    if &out != args {
        (out, true)
    } else {
        (args.clone(), false)
    }
}

pub fn apply_structural_transform(
    tool_name: &str,
    args: &Map<String, Value>,
    resolved_spawnable_role: Option<&str>,
) -> (Map<String, Value>, bool) {
    match tool_name {
        "edit_file" => transform_edit_file(args),
        "apply_diff" => transform_apply_diff(args),
        "apply_diffs" => transform_apply_diffs(args),
        "write_file" => transform_write_file(args),
        "run_command" => transform_run_command(args),
        "search_files" | "grep_search" => transform_search_files(args),
        "spawn_agents" => transform_spawn_agents(args, resolved_spawnable_role),
        "read_files" => transform_foreign_read_range(args),
        "ask_human" => transform_askuserquestion_to_ask_human(args),
        "todo_write" => transform_todo_write(args),
        "poll" => transform_poll(args),
        _ => (args.clone(), false),
    }
}

pub fn op_apply_param_aliases(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut args = payload
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let expected: HashMap<String, String> = payload
        .get("expected")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let log = apply_param_aliases(tool_name, &mut args, &expected);
    Ok(json!([Value::Object(args), log]))
}

pub fn op_apply_item_param_aliases(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut args = payload
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut item_schemas: HashMap<String, HashMap<String, String>> = HashMap::new();
    if let Some(m) = payload.get("item_schemas").and_then(Value::as_object) {
        for (arr_k, v) in m {
            if let Some(inner) = v.as_object() {
                let map: HashMap<String, String> = inner
                    .iter()
                    .filter_map(|(k, t)| t.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect();
                item_schemas.insert(arr_k.clone(), map);
            }
        }
    }
    let log = apply_item_param_aliases(tool_name, &mut args, &item_schemas);
    Ok(json!([Value::Object(args), log]))
}

pub fn op_apply_structural_transform(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let args = payload
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let role = payload
        .get("resolved_spawnable_role")
        .and_then(Value::as_str);
    let (out, changed) = apply_structural_transform(tool_name, &args, role);
    Ok(json!([Value::Object(out), changed]))
}

pub fn op_transform_multiedit(payload: &Value) -> RpcResult<Value> {
    let args = payload
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let (out, changed) = transform_multiedit_to_apply_diffs(&args);
    Ok(json!([Value::Object(out), changed]))
}

pub fn op_transform_askuserquestion(payload: &Value) -> RpcResult<Value> {
    let args = payload
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let (out, changed) = transform_askuserquestion_to_ask_human(&args);
    Ok(json!([Value::Object(out), changed]))
}
