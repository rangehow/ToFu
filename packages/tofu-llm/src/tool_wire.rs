//! Pure-Rust tool-wire name budgeting and freeform-execute projection helpers.

use std::collections::HashSet;

use serde_json::{json, Value};

pub fn provider_tool_name(tool: &Value) -> String {
    let Some(obj) = tool.as_object() else {
        return String::new();
    };
    if let Some(func) = obj.get("function").and_then(Value::as_object) {
        return value_to_name(func.get("name"));
    }
    value_to_name(obj.get("name"))
}

fn value_to_name(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

pub fn name_bytes(name: &str) -> usize {
    name.len() + 1
}

pub fn tool_name_bytes(names: &[String]) -> usize {
    names
        .iter()
        .filter(|n| !n.is_empty())
        .map(|n| name_bytes(n))
        .sum()
}

pub fn hides_a_name(names: &[String], budget_bytes: usize, floor: &HashSet<String>) -> bool {
    budget_bytes > 0
        && tool_name_bytes(names) > budget_bytes
        && names
            .iter()
            .any(|n| !n.is_empty() && !floor.contains(n.as_str()))
}

/// Returns `None` if the list already fits `budget_bytes` (caller returns original list),
/// or `Some(keep_indices)` in original wire order.
pub fn fit_tool_name_budget_indices(
    names: &[String],
    budget_bytes: usize,
    required_names: &HashSet<String>,
) -> Option<Vec<usize>> {
    let mut total: usize = names
        .iter()
        .filter(|n| !n.is_empty())
        .map(|n| name_bytes(n))
        .sum();
    if total <= budget_bytes {
        return None;
    }
    let mut optional: Vec<(usize, &str)> = names
        .iter()
        .enumerate()
        .filter(|(_, n)| !n.is_empty() && !required_names.contains(n.as_str()))
        .map(|(i, n)| (i, n.as_str()))
        .collect();
    optional.sort_by(|a, b| {
        name_bytes(b.1)
            .cmp(&name_bytes(a.1))
            .then_with(|| b.0.cmp(&a.0))
    });
    let mut hidden: HashSet<usize> = HashSet::new();
    for (idx, name) in optional {
        if total <= budget_bytes {
            break;
        }
        hidden.insert(idx);
        total = total.saturating_sub(name_bytes(name));
    }
    let keep = (0..names.len()).filter(|i| !hidden.contains(i)).collect();
    Some(keep)
}

/// Computes indices where `x-tofu-freeform` should be added or removed on `execute` tools.
pub fn mark_execute_freeform_plan(entries: &[Value], enabled: bool) -> Vec<Value> {
    let mut ops = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let is_execute = obj
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n == "execute");
        if !is_execute {
            continue;
        }
        let has_key = obj
            .get("has_freeform")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_true = obj
            .get("freeform_is_true")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if enabled && !is_true {
            ops.push(json!({"index": idx, "action": "add"}));
        } else if !enabled && has_key {
            ops.push(json!({"index": idx, "action": "remove"}));
        }
    }
    ops
}

/// Computes an OpenAI Responses `allowed_tools` `tool_choice` restriction when
/// soft-revoked tools remain frozen on the top-level wire for KV prefix cache
/// stability and the route supports `allowed_tools`.
///
/// Never overrides an explicit non-`"auto"` `tool_choice` (such as a named tool
/// or `"none"`/`"required"`). Returns `None` when no restriction is needed.
pub fn compute_allowed_tools_choice(
    wire_names: &[String],
    soft_revoked: &HashSet<String>,
    existing_choice: Option<&Value>,
    route_supports_allowed_tools: bool,
) -> Option<Value> {
    if !route_supports_allowed_tools || soft_revoked.is_empty() || wire_names.is_empty() {
        return None;
    }
    if let Some(choice) = existing_choice {
        if !choice.is_null() && choice.as_str() != Some("auto") {
            return None;
        }
    }
    let mut allowed: Vec<Value> = Vec::with_capacity(wire_names.len());
    let mut has_revoked_on_wire = false;
    for name in wire_names {
        if name.is_empty() {
            continue;
        }
        if soft_revoked.contains(name.as_str()) {
            has_revoked_on_wire = true;
            continue;
        }
        allowed.push(json!({"type": "function", "name": name}));
    }
    if !has_revoked_on_wire {
        return None;
    }
    if allowed.is_empty() {
        return Some(Value::String("none".to_owned()));
    }
    Some(json!({
        "type": "allowed_tools",
        "mode": "auto",
        "tools": allowed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fit_tool_name_budget() {
        let names = vec![
            "a".to_owned(),
            "long_optional_tool".to_owned(),
            "required_long_tool".to_owned(),
        ];
        let req: HashSet<String> = ["required_long_tool".to_owned()].into_iter().collect();
        let kept = fit_tool_name_budget_indices(&names, 25, &req).unwrap();
        assert_eq!(kept, vec![0, 2]);
        assert!(fit_tool_name_budget_indices(&names, 100, &req).is_none());
    }

    #[test]
    fn test_compute_allowed_tools_choice_masks_soft_revoked_wire_tools() {
        let wire = vec![
            "read_files".to_owned(),
            "edit_file".to_owned(),
            "search_tools".to_owned(),
            "execute".to_owned(),
        ];
        let revoked: HashSet<String> = ["edit_file".to_owned()].into_iter().collect();
        // Disabled route => None
        assert!(compute_allowed_tools_choice(&wire, &revoked, None, false).is_none());
        // Explicit named choice => untouched
        let named = json!({"type": "function", "function": {"name": "read_files"}});
        assert!(compute_allowed_tools_choice(&wire, &revoked, Some(&named), true).is_none());
        // Supported route + default choice => allowed_tools excluding edit_file
        let choice = compute_allowed_tools_choice(&wire, &revoked, None, true).unwrap();
        assert_eq!(choice["type"], "allowed_tools");
        assert_eq!(choice["mode"], "auto");
        let names: Vec<&str> = choice["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["read_files", "search_tools", "execute"]);
    }
}
