//! Pure-Rust call-order conflict DAG (`_ordering.py`), cached presentation planning (`_reuse.py`),
//! and speculative admission policy checks (`_prefetch.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

pub const ORDERED_STATE_TOOLS: &[&str] =
    &["todo_write", "integration_checkpoint", "integration_submit"];

pub const FILE_MUTATION_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
];

pub const MEMORY_MUTATION_TOOLS: &[&str] = &["update_memory", "delete_memory", "merge_memories"];

const ANY_TAB: &str = "*";

pub fn mutation_paths(arguments: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |v: Option<&Value>| {
        if let Some(s) = v.and_then(Value::as_str) {
            if !s.trim().is_empty() && !out.iter().any(|x| x == s) {
                out.push(s.to_string());
            }
        }
    };
    push_unique(arguments.get("path"));
    if let Some(edits) = arguments.get("edits").and_then(Value::as_array) {
        for edit in edits {
            if let Some(obj) = edit.as_object() {
                push_unique(obj.get("path"));
            }
        }
    }
    out
}

pub fn ordering_keys(
    name: &str,
    arguments: &Map<String, Value>,
    write_tools: &HashSet<&str>,
    resolved_paths: Option<&HashMap<String, String>>,
) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    let mut add = |k: String| {
        if !keys.contains(&k) {
            keys.push(k);
        }
    };
    if ORDERED_STATE_TOOLS.contains(&name) {
        add(format!("state:{name}"));
        return keys;
    }
    if FILE_MUTATION_TOOLS.contains(&name) {
        for path in mutation_paths(arguments) {
            let eff = resolved_paths
                .and_then(|m| m.get(&path))
                .cloned()
                .unwrap_or(path);
            add(format!("file:{eff}"));
        }
        return keys;
    }
    if name.starts_with("browser_") && write_tools.contains(name) {
        let tab_str = match arguments.get("tab_id") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => ANY_TAB.to_string(),
        };
        add(format!("browser:{tab_str}"));
        return keys;
    }
    if name == "desktop_write_file" {
        if let Some(path) = arguments.get("path").and_then(Value::as_str) {
            add(format!("desktop-file:{path}"));
        }
        return keys;
    }
    if MEMORY_MUTATION_TOOLS.contains(&name) {
        let mut push_id = |v: &Value| match v {
            Value::String(s) if !s.is_empty() => add(format!("memory:{s}")),
            Value::Number(n) => add(format!("memory:{n}")),
            _ => {}
        };
        if let Some(mid) = arguments.get("memory_id") {
            push_id(mid);
        }
        if let Some(mids) = arguments.get("memory_ids").and_then(Value::as_array) {
            for mid in mids {
                push_id(mid);
            }
        }
        return keys;
    }
    keys
}

fn keys_conflict(left: &[String], right: &[String]) -> bool {
    for one in left {
        let Some((family, target)) = one.split_once(':') else {
            continue;
        };
        for other in right {
            let Some((other_family, other_target)) = other.split_once(':') else {
                continue;
            };
            if family == other_family
                && (target == other_target
                    || (family == "browser" && (target == ANY_TAB || other_target == ANY_TAB)))
            {
                return true;
            }
        }
    }
    false
}

pub fn call_predecessors(payload: &Value) -> Value {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let write_tools: HashSet<&str> = payload
        .get("write_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let resolved_paths: Option<HashMap<String, String>> = payload
        .get("resolved_paths")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        });

    let empty_map = Map::new();
    let mut keyed: Vec<(String, Vec<String>)> = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let call_id = obj
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        let args = obj
            .get("arguments")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let keys = ordering_keys(name, args, &write_tools, resolved_paths.as_ref());
        keyed.push((call_id, keys));
    }

    let mut preds = Map::new();
    for (idx, (call_id, keys)) in keyed.iter().enumerate() {
        let earlier: Vec<Value> = keyed[..idx]
            .iter()
            .filter(|(_, ek)| !keys.is_empty() && !ek.is_empty() && keys_conflict(keys, ek))
            .map(|(eid, _)| Value::String(eid.clone()))
            .collect();
        preds.insert(call_id.clone(), Value::Array(earlier));
    }
    Value::Object(preds)
}

pub fn has_ordering_keys(payload: &Value) -> bool {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let empty_map = Map::new();
    let args = payload
        .get("arguments")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let write_tools: HashSet<&str> = payload
        .get("write_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    !ordering_keys(name, args, &write_tools, None).is_empty()
}

// ── Cached Result Presentation Planning (_reuse.py) ────────────────────────

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn plan_cached_presentation(payload: &Value) -> Value {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let empty_map = Map::new();
    let fn_args = payload
        .get("fn_args")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let is_prefetch = payload
        .get("is_prefetch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cache_source = if is_prefetch { "prefetch" } else { "cache" };
    let round_query = payload
        .get("round_query")
        .and_then(Value::as_str)
        .unwrap_or(fn_name);

    // 1. search_projection
    if let Some(sp) = payload.get("search_projection").and_then(Value::as_array) {
        if sp.len() == 2 {
            let search_results = sp[0].clone();
            let mut extra = sp[1].as_object().cloned().unwrap_or_default();
            extra.insert("cacheSource".into(), Value::String(cache_source.into()));
            let query_override = fn_args
                .get("query")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(fn_name);
            return json!({
                "mode": "extra",
                "results": search_results,
                "query_override": query_override,
                "extra": Value::Object(extra),
            });
        }
    }

    let display = payload.get("display");
    let has_display = is_truthy(display);
    if fn_name == "web_search" || (has_display && fn_name == "fetch_url") {
        let mut extra = Map::new();
        extra.insert("cacheSource".into(), Value::String(cache_source.into()));
        if let Some(eb) = payload
            .get("engine_breakdown")
            .filter(|v| is_truthy(Some(v)))
        {
            extra.insert("engineBreakdown".into(), eb.clone());
        }
        if let Some(vert) = payload.get("vertical").filter(|v| is_truthy(Some(v))) {
            let verticals = if let Some(vobj) = vert.as_object() {
                if vobj.contains_key("batch") {
                    Some(
                        vobj.get("batch")
                            .filter(|v| is_truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| Value::Array(Vec::new())),
                    )
                } else {
                    None
                }
            } else if vert.is_array() {
                Some(vert.clone())
            } else {
                None
            };
            if let Some(vs) = verticals {
                extra.insert("verticals".into(), vs);
            } else {
                extra.insert("vertical".into(), vert.clone());
            }
        }
        if fn_name == "web_search" {
            if let Some(sd) = payload.get("search_diag").filter(|v| is_truthy(Some(v))) {
                let batch_list = sd
                    .as_object()
                    .and_then(|o| o.get("batch"))
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty());
                if let Some(diags) = batch_list {
                    let primary = diags
                        .iter()
                        .find(|item| {
                            item.get("reason").and_then(Value::as_str) != Some("no_matches")
                        })
                        .unwrap_or(&diags[0])
                        .clone();
                    extra.insert("searchDiags".into(), Value::Array(diags.clone()));
                    extra.insert("searchDiag".into(), primary);
                } else {
                    extra.insert("searchDiag".into(), sd.clone());
                }
            }
        }
        let results = if has_display {
            display.cloned().unwrap_or_else(|| Value::Array(Vec::new()))
        } else {
            Value::Array(Vec::new())
        };
        return json!({
            "mode": "extra",
            "results": results,
            "query_override": round_query,
            "extra": Value::Object(extra),
        });
    }

    json!({
        "mode": "hit_meta",
        "query_override": round_query,
    })
}

// ── Speculative Admission Policy (_prefetch.py) ────────────────────────────

pub fn speculative_admission_policy_ok(payload: &Value) -> bool {
    if payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    if payload
        .get("check_approval_safe")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let name = payload
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let in_list = |key: &str| -> bool {
            payload
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(name)))
        };
        if in_list("env_writes") {
            return false;
        }
        let needs_confirm = in_list("task_confirmation_tools") || in_list("env_confirmations");
        if needs_confirm {
            if payload
                .get("is_child")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return false;
            }
            if !payload
                .get("has_approval_receipt")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return false;
            }
        }
    }
    if payload
        .get("has_prepared_effects")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    if payload
        .get("has_execution_limit_reason")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    if payload
        .get("has_contract_documents")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let policy = payload
            .get("effect_recovery_policy")
            .and_then(Value::as_str)
            .unwrap_or("");
        let doc = payload.get("document").and_then(Value::as_object);
        let Some(doc) = doc else {
            return false;
        };
        let perm = doc.get("permission").and_then(Value::as_str).unwrap_or("");
        let idem = doc.get("idempotency").and_then(Value::as_str).unwrap_or("");
        if !matches!(policy, "read_only" | "idempotent")
            || perm != "read"
            || !matches!(idem, "read_only" | "idempotent")
        {
            return false;
        }
    }
    for key in ["config_execution_limits", "budget_limits"] {
        if let Some(lim) = payload.get(key).and_then(Value::as_object) {
            if ["max_tokens", "max_tool_calls", "deadline"]
                .iter()
                .any(|k| lim.get(*k).is_some_and(|v| !v.is_null()))
            {
                return false;
            }
        }
    }
    true
}
