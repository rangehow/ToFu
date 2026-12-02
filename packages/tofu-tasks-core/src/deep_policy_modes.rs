//! Deep second-pass pure-Rust ops for `policy_and_modes.*`:
//! - `project_guidance.py` (`guidance_extract_tool_targets`, `guidance_merge_and_check_rules`, `guidance_plan_compaction`, `guidance_extract_retained_targets`)
//! - `coordinator_policy.py` + `delegate_mode.py` + `approval_delegate.py` (`constants`, `coordinator_scope_plan`, `delegate_views`, `approval_delegate_prepare_adjudicator`)

use std::collections::HashSet;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::native_runtime::{py_json_dumps, py_truthy, strict_i64};
use crate::policy_and_modes::{
    build_adjudicator_objective, set_approval_delegate_tool_schema, COORDINATOR_DIRECT_TOOLS,
    COORDINATOR_TOOLS, DELEGATE_ROOT_TOOLS, PLAN_MODE_EXTRA_BAN,
};

pub const TASK_POLICY_FIELDS: &[&str] = &[
    "_executable_tool_catalog",
    "_tool_schema",
    "_toolExecutionScope",
    "_toolDiscoveryPolicyByName",
    "_requiredDirectToolNames",
    "_toolSearchCatalogSize",
    "_toolSearchableCount",
    "_toolSearchMode",
    "_toolScriptSafeByName",
    "_executableToolNamespaceByName",
    "_executableToolSearchTextByName",
    "_toolContractDocumentsByName",
    "_toolExposureTelemetry",
    "_frontendSelectedToolNames",
    "_toolNamespaceByName",
    "_toolInitialVisibleNames",
];

pub const CONFIG_POLICY_FIELDS: &[&str] = &[
    "_executableToolCatalog",
    "_requiredDirectToolNames",
    "_toolSearchCatalogSize",
    "_toolSearchableCount",
    "_frontendSelectedToolNames",
    "_toolInitialVisibleNames",
];

pub const APPROVAL_ADJUDICATOR_ROLE_POLICY: &str =
    "You are an approval adjudicator. You have no tools and must \
not attempt any tool call. Judge conservatively against the \
supplied policy and nothing else.";

fn as_i64(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|u| u as i64))
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn as_bool(v: Option<&Value>, default: bool) -> bool {
    v.and_then(Value::as_bool).unwrap_or(default)
}

fn is_relative_to_str(child: &str, parent: &str) -> bool {
    if child.is_empty() || parent.is_empty() {
        return false;
    }
    Path::new(child).starts_with(Path::new(parent))
}

fn rule_block_id(path: &str) -> RpcResult<String> {
    let val = crate::delivery_and_events::dispatch(
        "delivery_and_events.rule_block_id",
        &json!({"path": path}),
    )?;
    Ok(val.as_str().unwrap_or("").to_string())
}

// ── project_guidance.py ─────────────────────────────────────────────────────

fn guidance_extract_tool_targets(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("extract_paths");
    if mode == "match_roots" {
        let roots: Vec<String> = payload
            .get("roots")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let selected_paths = payload
            .get("selected_paths")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut matched = Vec::new();
        for item in selected_paths {
            let Some(sel) = item.as_str() else {
                continue;
            };
            let best_root = roots
                .iter()
                .filter(|r| is_relative_to_str(sel, r))
                .max_by_key(|r| r.len());
            if let Some(root) = best_root {
                matched.push(json!([root, sel]));
            }
        }
        return Ok(Value::Array(matched));
    }

    // mode == "extract_paths": collect deduped raw paths from tool arguments
    let empty_obj = Map::new();
    let arguments = payload
        .get("arguments")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let mut raw_paths: Vec<String> = Vec::new();
    for key in ["reads", "edits", "searches"] {
        if let Some(arr) = arguments.get(key).and_then(Value::as_array) {
            for entry in arr {
                if let Some(p) = entry
                    .as_object()
                    .and_then(|o| o.get("path"))
                    .and_then(Value::as_str)
                {
                    raw_paths.push(p.to_string());
                }
            }
        }
    }
    if let Some(p) = arguments.get("path").and_then(Value::as_str) {
        raw_paths.push(p.to_string());
    }
    if let Some(extra) = payload.get("extra_paths").and_then(Value::as_array) {
        for item in extra {
            if let Some(s) = item.as_str() {
                raw_paths.push(s.to_string());
            }
        }
    }

    let mut deduped: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in raw_paths {
        if seen.insert(raw.clone()) {
            let stripped = raw.strip_prefix("file://").unwrap_or(&raw).to_string();
            deduped.push(stripped);
        }
    }
    Ok(json!({"paths": deduped}))
}

fn guidance_merge_and_check_rules(payload: &Value) -> RpcResult<Value> {
    let empty_obj = Map::new();
    let prev_rules = payload
        .get("state_rules")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let prev_removed = payload
        .get("state_removed")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let prev_inherited: HashSet<String> = payload
        .get("state_inherited")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let rows = payload
        .get("rows")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let targets: Vec<(String, String)> = payload
        .get("targets")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|pair| {
                    let arr = pair.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_string(),
                        arr.get(1)?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let max_guidance_files = as_i64(payload.get("max_guidance_files"), 32).max(0) as usize;

    let mut candidate = prev_rules.clone();
    for (k, v) in rows {
        candidate.insert(k.clone(), v.clone());
    }
    let mut removed = Map::new();
    for (k, v) in prev_removed {
        if !rows.contains_key(k) {
            removed.insert(k.clone(), v.clone());
        }
    }

    let cand_keys: Vec<String> = candidate.keys().cloned().collect();
    for path in cand_keys {
        if rows.contains_key(&path) {
            continue;
        }
        let old_root = candidate
            .get(&path)
            .and_then(Value::as_object)
            .and_then(|o| o.get("root"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let rule_parent = Path::new(&path)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        let governed_by_target = targets
            .iter()
            .any(|(root, selected)| old_root == root && is_relative_to_str(selected, rule_parent));
        if governed_by_target {
            candidate.remove(&path);
            removed.insert(path, Value::String("deleted".to_string()));
        }
    }

    let mut inherited: Vec<String> = prev_inherited
        .iter()
        .filter(|p| candidate.contains_key(*p) && !rows.contains_key(*p))
        .cloned()
        .collect();
    inherited.sort();
    let inherited_set: HashSet<&str> = inherited.iter().map(String::as_str).collect();

    let rules_changed = prev_rules.len() != candidate.len()
        || prev_rules.iter().any(|(k, v)| {
            candidate
                .get(k)
                .and_then(Value::as_object)
                .and_then(|o| o.get("hash"))
                != v.as_object().and_then(|o| o.get("hash"))
        });
    let inherited_changed = prev_inherited.len() != inherited.len()
        || inherited.iter().any(|p| !prev_inherited.contains(p));
    let removed_changed = *prev_removed != removed;

    let mut acquired: Vec<Value> = Vec::new();
    let mut needs_bounds_check = false;
    if inherited_changed || rules_changed {
        for (path, row) in &candidate {
            if !inherited_set.contains(path.as_str()) {
                acquired.push(row.clone());
            }
        }
        if acquired.len() > max_guidance_files {
            return Err(RpcError::value_error(
                "Too many applicable rule files; no instructions were omitted",
            ));
        }
        needs_bounds_check = true;
    }

    let mut newly_skipped_paths: Vec<String> = Vec::new();
    for (path, row) in &candidate {
        let Some(row_obj) = row.as_object() else {
            continue;
        };
        if py_truthy(row_obj.get("skipped")) {
            let old_hash = prev_rules
                .get(path)
                .and_then(Value::as_object)
                .and_then(|o| o.get("hash"));
            if row_obj.get("hash") != old_hash {
                newly_skipped_paths.push(path.clone());
            }
        }
    }

    Ok(json!({
        "candidate": Value::Object(candidate),
        "removed": Value::Object(removed),
        "inherited": inherited,
        "needs_bounds_check": needs_bounds_check,
        "acquired": acquired,
        "bump_version": removed_changed || rules_changed,
        "newly_skipped_paths": newly_skipped_paths,
    }))
}

fn guidance_plan_compaction(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("compact");
    let empty_obj = Map::new();
    let rules = payload
        .get("rules")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let delivered = payload
        .get("delivered")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let retained_targets: Vec<String> = payload
        .get("retained_targets")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    if mode == "forget_unretained" {
        let present = payload
            .get("present")
            .and_then(Value::as_object)
            .unwrap_or(&empty_obj);
        let rendered_nonempty: HashSet<&str> = payload
            .get("rendered_nonempty_paths")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let mut lost: Vec<String> = Vec::new();
        for (path, row_val) in rules {
            let Some(row) = row_val.as_object() else {
                continue;
            };
            if !delivered.contains_key(path) {
                continue;
            }
            let bid = rule_block_id(path)?;
            if present.contains_key(&bid) {
                continue;
            }
            if row.get("scope") == row.get("root") {
                continue;
            }
            if !rendered_nonempty.contains(path.as_str()) {
                continue;
            }
            lost.push(path.clone());
        }
        if lost.is_empty() {
            return Ok(json!({"forgotten": []}));
        }
        let mut forgotten: Vec<String> = Vec::new();
        for path in lost {
            let scope = rules
                .get(&path)
                .and_then(Value::as_object)
                .and_then(|o| o.get("scope"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !retained_targets
                .iter()
                .any(|t| is_relative_to_str(t, scope))
            {
                forgotten.push(path);
            }
        }
        return Ok(json!({"forgotten": forgotten}));
    }

    // mode == "compact": identify removable block_ids + evaluate candidate messages
    let mut candidates: Vec<String> = Vec::new();
    for (path, row_val) in rules {
        let Some(row) = row_val.as_object() else {
            continue;
        };
        if delivered.get(path) == row.get("hash") && row.get("scope") != row.get("root") {
            candidates.push(path.clone());
        }
    }
    if candidates.is_empty() {
        return Ok(json!({"removable_block_ids": []}));
    }
    let inactive: HashSet<String> = candidates
        .into_iter()
        .filter(|path| {
            let scope = rules
                .get(path)
                .and_then(Value::as_object)
                .and_then(|o| o.get("scope"))
                .and_then(Value::as_str)
                .unwrap_or("");
            !retained_targets
                .iter()
                .any(|t| is_relative_to_str(t, scope))
        })
        .collect();
    let needed_hashes: HashSet<String> = rules
        .iter()
        .filter(|(p, _)| !inactive.contains(*p))
        .filter_map(|(_, r)| {
            r.as_object()
                .and_then(|o| o.get("hash"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let mut removable: Vec<String> = Vec::new();
    for path in &inactive {
        let h = rules
            .get(path)
            .and_then(Value::as_object)
            .and_then(|o| o.get("hash"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !needed_hashes.contains(h) {
            removable.push(rule_block_id(path)?);
        }
    }
    removable.sort();
    removable.dedup();
    Ok(json!({"removable_block_ids": removable}))
}

fn guidance_extract_retained_targets(payload: &Value) -> RpcResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut calls_out: Vec<Value> = Vec::new();
    for message in messages {
        let Some(calls) = message
            .as_object()
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for call in calls {
            let Some(func) = call
                .as_object()
                .and_then(|c| c.get("function"))
                .and_then(Value::as_object)
            else {
                continue;
            };
            let name = func.get("name").and_then(Value::as_str).unwrap_or("");
            let args_val = match func.get("arguments") {
                Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                    Ok(v) if v.is_object() => v,
                    _ => continue,
                },
                Some(v) if v.is_object() => v.clone(),
                _ => continue,
            };
            calls_out.push(json!({"name": name, "arguments": args_val}));
        }
    }
    Ok(Value::Array(calls_out))
}

// ── coordinator_policy.py + delegate_mode.py + approval_delegate.py ─────────

pub fn policy_constants() -> Value {
    let schema = set_approval_delegate_tool_schema();
    json!({
        "plan_mode_extra_ban": PLAN_MODE_EXTRA_BAN,
        "delegate_root_tools": DELEGATE_ROOT_TOOLS,
        "coordinator_tools": COORDINATOR_TOOLS,
        "coordinator_direct_tools": COORDINATOR_DIRECT_TOOLS,
        "task_policy_fields": TASK_POLICY_FIELDS,
        "config_policy_fields": CONFIG_POLICY_FIELDS,
        "set_approval_delegate_tool": schema,
        "approval_adjudicator_role_policy": APPROVAL_ADJUDICATOR_ROLE_POLICY,
        "COORDINATOR_TOOLS": COORDINATOR_TOOLS,
        "COORDINATOR_DIRECT_TOOLS": COORDINATOR_DIRECT_TOOLS,
        "DELEGATE_ROOT_TOOLS": DELEGATE_ROOT_TOOLS,
        "TASK_POLICY_FIELDS": TASK_POLICY_FIELDS,
        "CONFIG_POLICY_FIELDS": CONFIG_POLICY_FIELDS,
        "SET_APPROVAL_DELEGATE_TOOL": schema,
        "APPROVAL_ADJUDICATOR_ROLE_POLICY": APPROVAL_ADJUDICATOR_ROLE_POLICY,
    })
}

fn coordinator_scope_plan(payload: &Value) -> RpcResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "pinned_scope" => {
            let Some(task) = payload.get("task").and_then(Value::as_object) else {
                return Ok(Value::Null);
            };
            if let Some(scope) = task
                .get("_coordinatorDispatchScope")
                .and_then(Value::as_object)
            {
                if !scope.is_empty() {
                    return Ok(Value::Object(scope.clone()));
                }
            }
            let role_key = payload
                .get("role_key")
                .and_then(Value::as_str)
                .unwrap_or("_projectDispatchRole");
            if let Some(granted) = task
                .get(role_key)
                .and_then(Value::as_object)
                .and_then(|r| r.get("coordinatorScope"))
                .and_then(Value::as_object)
            {
                if !granted.is_empty() {
                    return Ok(Value::Object(granted.clone()));
                }
            }
            Ok(Value::Null)
        }
        "is_dispatch_only" => {
            let Some(task) = payload.get("task").and_then(Value::as_object) else {
                return Ok(Value::Bool(false));
            };
            let pinned = coordinator_scope_plan(&json!({
                "action": "pinned_scope",
                "task": Value::Object(task.clone()),
                "role_key": payload.get("role_key").cloned().unwrap_or(json!("_projectDispatchRole")),
            }))?;
            if !pinned.is_null() {
                return Ok(Value::Bool(true));
            }
            let prov = task
                .get("config")
                .and_then(Value::as_object)
                .is_some_and(|c| py_truthy(c.get("_coordinatorProvision")));
            Ok(Value::Bool(prov))
        }
        "eligibility" => {
            let is_child = as_bool(payload.get("is_child"), false);
            let has_parent = py_truthy(payload.get("parent_task_id"));
            let transient = py_truthy(payload.get("transient_runtime"));
            let inv_storage_free = py_truthy(payload.get("invocation_storage_free"));
            let cfg_storage_free = py_truthy(payload.get("config_storage_free"));
            let eligible =
                !(is_child || has_parent || transient || inv_storage_free || cfg_storage_free);
            Ok(json!({"eligible": eligible}))
        }
        "evaluate_binding" => {
            let empty = Map::new();
            let binding = payload
                .get("binding")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let owner = payload.get("owner").cloned().unwrap_or(json!(0));
            if binding.get("availability").and_then(Value::as_str) != Some("available")
                || binding.get("conversationId").and_then(Value::as_str) != Some(conv_id)
            {
                return Ok(json!({"matched": false}));
            }
            Ok(json!({
                "matched": true,
                "scope": {
                    "project_path": path,
                    "binding_revision": binding.get("revision").cloned().unwrap_or(Value::Null),
                    "conversation_id": conv_id,
                    "user_id": owner,
                },
            }))
        }
        "pin_request_policy" => {
            let mut cfg = payload
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut coord_tools = payload
                .get("normalized_tools")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            coord_tools.insert(
                "programmaticCalling".to_string(),
                Value::String("off".to_string()),
            );
            let submitted_tools = payload.get("submitted_tools").cloned().unwrap_or(json!({}));
            cfg.insert("tools".to_string(), Value::Object(coord_tools));
            cfg.insert("humanGuidanceEnabled".to_string(), Value::Bool(true));
            cfg.insert("schedulerEnabled".to_string(), Value::Bool(false));
            cfg.insert("desktopEnabled".to_string(), Value::Bool(false));
            cfg.insert(
                "_coordinatorSubmittedToolSettings".to_string(),
                submitted_tools,
            );
            Ok(Value::Object(cfg))
        }
        "watchdog_owner_check" => {
            let owner = strict_i64(payload.get("owner"));
            Ok(Value::Bool(owner.is_some_and(|o| o > 0)))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown coordinator_scope_plan action: {action}"
        ))),
    }
}

fn delegate_views(payload: &Value) -> RpcResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "capture" => {
            let empty = Map::new();
            let task = payload
                .get("task")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let cfg = payload
                .get("cfg")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let mut task_cap = Map::new();
            for &key in TASK_POLICY_FIELDS {
                if let Some(v) = task.get(key) {
                    task_cap.insert(key.to_string(), v.clone());
                }
            }
            let mut cfg_cap = Map::new();
            for (key, value) in cfg {
                if CONFIG_POLICY_FIELDS.contains(&key.as_str())
                    || (key.ends_with("ByName") && value.is_object())
                {
                    cfg_cap.insert(key.clone(), value.clone());
                }
            }
            Ok(json!({
                "task": Value::Object(task_cap),
                "config": Value::Object(cfg_cap),
            }))
        }
        "policy_view" => {
            let Some(task) = payload.get("task").and_then(Value::as_object) else {
                return Ok(payload.get("task").cloned().unwrap_or(Value::Null));
            };
            let Some(captured) = task
                .get("_delegationToolPolicy")
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty())
            else {
                return Ok(Value::Object(task.clone()));
            };
            let mut view = task.clone();
            view.remove("_delegationToolPolicy");
            if let Some(ct) = captured.get("task").and_then(Value::as_object) {
                for (k, v) in ct {
                    view.insert(k.clone(), v.clone());
                }
            }
            let mut merged_cfg = task
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(cc) = captured.get("config").and_then(Value::as_object) {
                for (k, v) in cc {
                    merged_cfg.insert(k.clone(), v.clone());
                }
            }
            view.insert("config".to_string(), Value::Object(merged_cfg));
            Ok(Value::Object(view))
        }
        "config_view" => {
            let captured = payload
                .get("captured")
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty());
            let mut cfg = payload
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(cc) = captured
                .and_then(|c| c.get("config"))
                .and_then(Value::as_object)
            {
                for (k, v) in cc {
                    cfg.insert(k.clone(), v.clone());
                }
            }
            Ok(Value::Object(cfg))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown delegate_views action: {action}"
        ))),
    }
}

fn approval_delegate_prepare_adjudicator(payload: &Value) -> RpcResult<Value> {
    let empty = Map::new();
    let policy = payload
        .get("policy")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let policy_text = policy.get("policy").and_then(Value::as_str).unwrap_or("");
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let meta = payload.get("meta").unwrap_or(&Value::Null);

    let args_text = match payload.get("args_text").and_then(Value::as_str) {
        Some(s) => s.to_string(),
        None => py_json_dumps(fn_args, false, false, false)?,
    };
    let meta_text = match payload.get("meta_text").and_then(Value::as_str) {
        Some(s) => s.to_string(),
        None => py_json_dumps(meta, false, false, false)?,
    };
    let objective = build_adjudicator_objective(policy_text, fn_name, &args_text, &meta_text);
    let tier = policy
        .get("model_tier")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("light");
    let timeout_seconds = policy
        .get("timeout_seconds")
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0)
        .unwrap_or(30.0);

    Ok(json!({
        "objective": objective,
        "role_policy": APPROVAL_ADJUDICATOR_ROLE_POLICY,
        "tier": tier,
        "timeout_seconds": timeout_seconds,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    let res = match op {
        "policy_and_modes.constants" => policy_constants(),
        "policy_and_modes.guidance_extract_tool_targets" => guidance_extract_tool_targets(payload)?,
        "policy_and_modes.guidance_merge_and_check_rules" => {
            guidance_merge_and_check_rules(payload)?
        }
        "policy_and_modes.guidance_plan_compaction" => guidance_plan_compaction(payload)?,
        "policy_and_modes.guidance_extract_retained_targets" => {
            guidance_extract_retained_targets(payload)?
        }
        "policy_and_modes.coordinator_scope_plan" => coordinator_scope_plan(payload)?,
        "policy_and_modes.delegate_views" => delegate_views(payload)?,
        "policy_and_modes.approval_delegate_prepare_adjudicator" => {
            approval_delegate_prepare_adjudicator(payload)?
        }
        _ => return Ok(None),
    };
    Ok(Some(res))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_exports_all_sets_and_tool_schema() {
        let c = policy_constants();
        assert!(c["COORDINATOR_TOOLS"].as_array().unwrap().len() >= 30);
        assert!(c["COORDINATOR_DIRECT_TOOLS"].as_array().unwrap().len() >= 20);
        assert!(c["DELEGATE_ROOT_TOOLS"].as_array().unwrap().len() >= 20);
        assert_eq!(
            c["SET_APPROVAL_DELEGATE_TOOL"]["function"]["name"],
            "set_approval_delegate"
        );
    }

    #[test]
    fn guidance_merge_enforces_max_files_and_marks_deleted_on_target_chain() {
        let res = guidance_merge_and_check_rules(&json!({
            "state_rules": {
                "/repo/sub/AGENTS.md": {"root": "/repo", "hash": "h1"},
            },
            "state_removed": {},
            "state_inherited": [],
            "rows": {},
            "targets": [["/repo", "/repo/sub/file.py"]],
            "max_guidance_files": 5,
        }))
        .unwrap();
        assert_eq!(res["candidate"], json!({}));
        assert_eq!(res["removed"]["/repo/sub/AGENTS.md"], "deleted");
        assert_eq!(res["bump_version"], true);

        let over = guidance_merge_and_check_rules(&json!({
            "state_rules": {},
            "state_removed": {},
            "state_inherited": [],
            "rows": {
                "/repo/a/AGENTS.md": {"root": "/repo", "hash": "h1"},
                "/repo/b/AGENTS.md": {"root": "/repo", "hash": "h2"},
            },
            "targets": [],
            "max_guidance_files": 1,
        }))
        .unwrap_err();
        assert_eq!(
            over.message,
            "Too many applicable rule files; no instructions were omitted"
        );
    }

    #[test]
    fn approval_delegate_prepare_adjudicator_folds_objective_and_role_policy() {
        let res = approval_delegate_prepare_adjudicator(&json!({
            "policy": {"policy": "allow tests", "model_tier": "standard", "timeout_seconds": 45},
            "fn_name": "run_command",
            "fn_args": {"command": "pytest"},
            "meta": {"toolName": "run_command"},
        }))
        .unwrap();
        assert_eq!(res["tier"], "standard");
        assert_eq!(res["timeout_seconds"], 45.0);
        assert!(res["objective"].as_str().unwrap().contains("allow tests"));
        assert!(res["role_policy"]
            .as_str()
            .unwrap()
            .contains("approval adjudicator"));
    }
}
