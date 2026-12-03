//! Pure-Rust tool-wire name budgeting and freeform-execute projection helpers.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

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

/// Apply `x-tofu-freeform` directly onto an array of OpenAI tool definitions.
pub fn mark_execute_freeform(tools: &[Value], enabled: bool) -> Value {
    let mut out = tools.to_vec();
    let mut changed = false;
    for tool in &mut out {
        let Some(tobj) = tool.as_object_mut() else {
            continue;
        };
        let Some(fobj) = tobj.get_mut("function").and_then(Value::as_object_mut) else {
            continue;
        };
        if fobj.get("name").and_then(Value::as_str) != Some("execute") {
            continue;
        }
        let has_key = fobj.contains_key("x-tofu-freeform");
        let is_true = fobj.get("x-tofu-freeform").and_then(Value::as_bool) == Some(true);
        if enabled && !is_true {
            fobj.insert("x-tofu-freeform".to_owned(), Value::Bool(true));
            changed = true;
        } else if !enabled && has_key {
            fobj.remove("x-tofu-freeform");
            changed = true;
        }
    }
    json!({
        "changed": changed,
        "tools": out,
    })
}

fn str_set_from_value(v: Option<&Value>) -> HashSet<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn is_mcp_name(name: &str) -> bool {
    name.starts_with("mcp__")
}

/// Compute protected names, pin/discovery updates, MCP choice cleanup,
/// required direct names (including code-core floor), and `keep_discovery`
/// (`lib/llm/tool_wire.py:134-259`).
pub fn prepare_catalog_plan(params: &Value) -> Value {
    let background_tool_names = str_set_from_value(params.get("background_tool_names"));
    let code_core_names = str_set_from_value(params.get("code_core_direct_tool_names"));
    let gateway_tool_names = str_set_from_value(params.get("gateway_tool_names"));
    let authority_names: Vec<String> = params
        .get("authority_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let authority_set: HashSet<String> = authority_names.iter().cloned().collect();

    let background_names: BTreeSet<String> = authority_names
        .iter()
        .filter(|n| background_tool_names.contains(n.as_str()))
        .cloned()
        .collect();

    let mut direct_declarations: BTreeSet<String> = params
        .get("declared_direct_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let has_executable_catalog = params
        .get("has_executable_catalog")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let choice_fn_name = params
        .get("tool_choice")
        .and_then(Value::as_object)
        .and_then(|c| c.get("function"))
        .and_then(Value::as_object)
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !choice_fn_name.is_empty() {
        direct_declarations.insert(choice_fn_name.to_owned());
    }
    direct_declarations.retain(|n| !is_mcp_name(n));
    let drop_tool_choice =
        has_executable_catalog && !choice_fn_name.is_empty() && is_mcp_name(choice_fn_name);

    let direct_names: BTreeSet<String> = direct_declarations
        .iter()
        .filter(|n| authority_set.contains(n.as_str()))
        .cloned()
        .collect();
    let protected_names: BTreeSet<String> =
        background_names.union(&direct_names).cloned().collect();

    let mut updated_selected: Option<Vec<String>> = None;
    let mut updated_policy: Option<Map<String, Value>> = None;
    if !protected_names.is_empty() {
        let mut sel: BTreeSet<String> = params
            .get("frontend_selected_tool_names")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        sel.extend(protected_names.iter().cloned());
        updated_selected = Some(sel.into_iter().collect());

        let mut pol = params
            .get("tool_discovery_policy_by_name")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for name in &protected_names {
            pol.insert(name.clone(), Value::String("eager".to_owned()));
        }
        updated_policy = Some(pol);
    }

    let wire_names: Vec<String> = params
        .get("wire_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let wire_name_set: HashSet<String> = wire_names.iter().cloned().collect();

    let mut required_direct_names: BTreeSet<String> = direct_names.clone();
    let has_code_specific = wire_name_set
        .iter()
        .any(|n| n != "read_files" && code_core_names.contains(n.as_str()));
    if has_code_specific {
        for n in &code_core_names {
            if wire_name_set.contains(n.as_str()) {
                required_direct_names.insert(n.clone());
            }
        }
    }

    let name_budget = params
        .get("name_budget")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let keep_gateway_on_wire = params
        .get("keep_gateway_on_wire")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let withholds_mcp = params
        .get("withholds_mcp")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut discovery_floor: HashSet<String> = required_direct_names.iter().cloned().collect();
    discovery_floor.extend(gateway_tool_names);
    discovery_floor.extend(background_tool_names);
    let keep_discovery = keep_gateway_on_wire
        || withholds_mcp
        || hides_a_name(&wire_names, name_budget, &discovery_floor);

    json!({
        "background_names": background_names.into_iter().collect::<Vec<_>>(),
        "direct_declarations": direct_declarations.into_iter().collect::<Vec<_>>(),
        "direct_names": direct_names.into_iter().collect::<Vec<_>>(),
        "protected_names": protected_names.into_iter().collect::<Vec<_>>(),
        "drop_tool_choice": drop_tool_choice,
        "updated_frontend_selected": updated_selected,
        "updated_discovery_policy": updated_policy.map(Value::Object),
        "required_direct_names": required_direct_names.into_iter().collect::<Vec<_>>(),
        "keep_discovery": keep_discovery,
    })
}

/// Compute PTC & Multi-agent backend overrides and orchestration-sink metadata
/// (`lib/llm/tool_wire.py:273-392`).
pub fn ptc_multi_agent_plan(params: &Value) -> Value {
    let requested_ptc = params
        .get("requested_ptc")
        .and_then(Value::as_str)
        .unwrap_or("off")
        .trim()
        .to_ascii_lowercase();
    let force_local_ptc = params
        .get("force_local_programmatic")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let local_ptc_present = params
        .get("local_ptc_present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let resolved_ptc_default = params
        .get("resolved_ptc_backend")
        .and_then(Value::as_str)
        .unwrap_or("off");

    let ptc_backend = if force_local_ptc
        && matches!(requested_ptc.as_str(), "auto" | "on")
        && local_ptc_present
    {
        "local".to_owned()
    } else {
        resolved_ptc_default.to_owned()
    };

    let exposure = params
        .get("programmatic_exposure")
        .and_then(Value::as_str)
        .unwrap_or("additive")
        .trim()
        .to_ascii_lowercase();
    let has_exposure_key = params
        .get("has_programmatic_exposure_key")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bg_names = str_set_from_value(params.get("background_tool_names"));
    let visible_names = str_set_from_value(params.get("visible_tool_names"));

    let mut sink_patch = Map::new();
    sink_patch.insert(
        "programmaticBackend".to_owned(),
        Value::String(ptc_backend.clone()),
    );
    if has_exposure_key {
        sink_patch.insert(
            "programmaticExposure".to_owned(),
            Value::String(exposure.clone()),
        );
        let hidden_count = if ptc_backend == "local" && exposure == "gateway_only" {
            visible_names
                .iter()
                .filter(|n| {
                    n.as_str() != "execute"
                        && n.as_str() != "execute_tools"
                        && !bg_names.contains(n.as_str())
                })
                .count()
        } else {
            0
        };
        sink_patch.insert(
            "programmaticHiddenDirectToolCount".to_owned(),
            json!(hidden_count),
        );
    }

    let local_tier = if ptc_backend == "local" {
        if params
            .get("existing_programmatic_tier")
            .and_then(Value::as_str)
            == Some("batch")
        {
            "batch".to_owned()
        } else {
            params
                .get("computed_local_tier")
                .and_then(Value::as_str)
                .unwrap_or("program")
                .to_owned()
        }
    } else {
        String::new()
    };
    if !local_tier.is_empty() {
        sink_patch.insert(
            "programmaticTier".to_owned(),
            Value::String(local_tier.clone()),
        );
    }

    let ma_mode = params
        .get("multi_agent_mode")
        .and_then(Value::as_str)
        .unwrap_or("off")
        .trim()
        .to_ascii_lowercase();
    let force_local_ma = params
        .get("force_local_multi_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let local_swarm_available = params
        .get("local_swarm_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let resolved_ma_default = params
        .get("resolved_multi_agent_backend")
        .and_then(Value::as_str)
        .unwrap_or("off");

    let multi_agent_backend =
        if force_local_ma && matches!(ma_mode.as_str(), "read_only" | "on" | "auto") {
            if local_swarm_available {
                "local_swarm".to_owned()
            } else {
                "off".to_owned()
            }
        } else {
            resolved_ma_default.to_owned()
        };
    sink_patch.insert(
        "multiAgentBackend".to_owned(),
        Value::String(multi_agent_backend.clone()),
    );

    let policy_v2 = params
        .get("tool_orchestration_policy_version")
        .and_then(Value::as_str)
        == Some("tool-orchestration/v2");

    json!({
        "ptc_backend": ptc_backend,
        "local_tier": local_tier,
        "multi_agent_backend": multi_agent_backend,
        "programmatic_workers": matches!(ptc_backend.as_str(), "local" | "native_openai"),
        "record_v2_ptc": policy_v2 && ptc_backend != "off",
        "record_v2_multi_agent": policy_v2 && multi_agent_backend != "off",
        "sink_patch": Value::Object(sink_patch),
    })
}

/// Diff schema-budget before/after tools, fit tool-name byte budget when
/// `search_tools` + `execute` are present, and emit exact over-budget warning
/// details (`lib/llm/tool_wire.py:420-479`).
pub fn budget_diff_and_fit(params: &Value) -> Value {
    let before_tools = params
        .get("before_budget_tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let after_tools = params
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut dropped_names: Vec<String> = Vec::new();
    let mut compacted_names: Vec<String> = Vec::new();

    if let Some(before) = before_tools {
        let mut before_order: Vec<(String, &Value)> = Vec::new();
        let mut before_seen: HashMap<String, usize> = HashMap::new();
        for t in before {
            let name = provider_tool_name(t);
            if name.is_empty() {
                continue;
            }
            if let Some(&pos) = before_seen.get(&name) {
                before_order[pos].1 = t;
            } else {
                before_seen.insert(name.clone(), before_order.len());
                before_order.push((name, t));
            }
        }
        let mut after_map: HashMap<String, &Value> = HashMap::new();
        for t in after_tools {
            let name = provider_tool_name(t);
            if !name.is_empty() {
                after_map.insert(name, t);
            }
        }
        for (name, orig_schema) in before_order {
            match after_map.get(&name) {
                None => dropped_names.push(name),
                Some(&after_schema) if after_schema != orig_schema => {
                    compacted_names.push(name);
                }
                _ => {}
            }
        }
    }

    let name_budget = params
        .get("name_budget")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let name_floor = str_set_from_value(params.get("name_floor"));
    let tool_search_backend = params
        .get("tool_search_backend")
        .and_then(Value::as_str)
        .unwrap_or("");

    let current_names: Vec<String> = after_tools.iter().map(provider_tool_name).collect();
    let current_set: HashSet<&str> = current_names.iter().map(String::as_str).collect();
    let has_discovery_pair =
        current_set.contains("search_tools") && current_set.contains("execute");

    let mut fitted_indices: Option<Vec<usize>> = None;
    let mut hidden_names: Vec<String> = Vec::new();
    let mut final_names = current_names.clone();

    if name_budget > 0 && has_discovery_pair {
        if let Some(keep) = fit_tool_name_budget_indices(&current_names, name_budget, &name_floor) {
            let kept_set: HashSet<&str> = keep.iter().map(|&i| current_names[i].as_str()).collect();
            for n in &current_names {
                if !kept_set.contains(n.as_str()) {
                    hidden_names.push(n.clone());
                }
            }
            dropped_names.extend(hidden_names.iter().cloned());
            final_names = keep.iter().map(|&i| current_names[i].clone()).collect();
            fitted_indices = Some(keep);
        }
    }

    let sent_name_bytes = tool_name_bytes(&final_names);
    let over_budget_reason = if name_budget > 0 && sent_name_bytes > name_budget {
        if hides_a_name(&final_names, name_budget, &name_floor) {
            let b = if tool_search_backend.is_empty() {
                "none"
            } else {
                tool_search_backend
            };
            Some(format!(
                "no search_tools/execute_tools discovery path, Tool Search backend={b}"
            ))
        } else {
            Some("required direct tools alone exceed it".to_owned())
        }
    } else {
        None
    };

    json!({
        "budget_dropped_names": dropped_names,
        "budget_compacted_names": compacted_names,
        "fitted_indices": fitted_indices,
        "hidden_names": hidden_names,
        "sent_name_bytes": sent_name_bytes,
        "over_budget_reason": over_budget_reason,
    })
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
