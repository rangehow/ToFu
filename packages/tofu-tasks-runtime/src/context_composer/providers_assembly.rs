//! Pure-Rust context provider assembly, capability evaluation, policy/notes planning,
//! checklist reconciliation, execution-allowance commit/rerender/forecast, lineage inspection,
//! working facts & turn requirements planning, and injection rollback planning.

use std::collections::{BTreeSet, HashSet};

use serde_json::{json, Map, Value};

use crate::context_composer::allowance_checklist_injections::{
    can_append_injection, checklist_evidence_index, compact_allowance, render_allowance,
};
use crate::context_composer::registry::{
    all_specs, lookup_block_spec, NOTE_TONES, SESSION_CONTEXT_PRESENTATION,
};
use crate::context_composer::render_and_inspect::{
    finish_manifest, format_deferred_capabilities, lineage_cache_observation,
    partition_and_commit_step, render_envelope,
};
use crate::context_composer::sections::{remove_managed_section, scan_text_sections};
use crate::crypto::{py_json_dumps, py_round_f64, sha256_hex};
use crate::rpc::RpcError;

const LOCAL_TOOL_SEARCH_MIN_FUNCTIONS: i64 = 12;
const TAIL_TRANSITION_DEFAULT_MAX_SCOPES: usize = 256;

const CONTEXT_PROVIDER_NAMES: [&str; 8] = [
    "static",
    "project_rules",
    "profile",
    "memory",
    "skills",
    "vault",
    "swarm",
    "project",
];

const CONTEXT_PROVIDER_SIDE_EFFECT_OWNERS: [(&str, &str); 4] = [
    ("_appliedPreferences", "profile"),
    ("_skillsIndexSnapshot", "skills"),
    ("_selectedSkillsSnapshot", "skills"),
    ("_projectNarrativeDelivery", "project"),
];

const DEFERRED_CAPABILITIES_GATEWAY_NAMES: [&str; 5] = [
    "search_tools",
    "execute_tools",
    "execute",
    "search",
    "program",
];

const CHILD_DISABLED_PROVIDERS: [&str; 6] = [
    "credential_vault",
    "parallel_execution",
    "selected_skills",
    "skills_index",
    "ui_nav_directory",
    "user_context",
];

const THIRD_PARTY_CONTEXT_BLOCKS: [&str; 2] = ["platform_static", "current_date"];

const SWARM_GUIDANCE_TEXT: &str = "<parallel_execution>\nFor two or more independent branches, use one spawn_agents call; keep sequential\nwork local. The tool schema is the sole authority for roles and their live\ntools. Give self-contained bounded objectives, never fabricate results, and\nuse poll with the returned agent handles and a bounded wait_s only when no\nuseful local work remains. poll without handles is a dashboard, not a wait.\n</parallel_execution>";

const PROGRAMMATIC_GUIDANCE_TEXT: &str = "<programmatic_execution>\nPrefer direct tools for single actions. Use execute for known JSON batches or JavaScript computation and dependencies. Write statements ending in return, not a wrapper. Fit many items into one program within its call limit, never one per item. Return routine results; tools.observe ends the script only for unresolved judgment. Never replay completed actions.\n</programmatic_execution>";

fn str_set(val: Option<&Value>) -> HashSet<String> {
    val.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn value_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn programmatic_input_literal(val: &Value) -> String {
    let raw = py_json_dumps(val, false, false, true);
    raw.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

// ── Provider Capabilities (`_providers.py`) ──────────────────────────────────

fn capability_available_impl(
    has_real_tools: bool,
    tool_names: &HashSet<String>,
    executable_catalog: Option<&[Value]>,
    name: &str,
) -> bool {
    if !has_real_tools {
        return false;
    }
    if tool_names.contains(name) {
        return true;
    }
    if let Some(cat) = executable_catalog {
        for tool in cat {
            if let Some(t) = tool.as_object() {
                let fn_name = t
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str);
                if fn_name == Some(name) {
                    return true;
                }
            }
        }
    }
    false
}

fn delegable_capability_available_impl(
    has_real_tools: bool,
    tool_names: &HashSet<String>,
    executable_catalog: Option<&[Value]>,
    delegable_tool_names: &HashSet<String>,
    name: &str,
) -> bool {
    if capability_available_impl(has_real_tools, tool_names, executable_catalog, name) {
        return true;
    }
    if !has_real_tools {
        return false;
    }
    delegable_tool_names.contains(name)
}

fn directory_capability_absence_impl(has_catalog_list: bool, name: &str) -> String {
    format!(
        "{name}{}",
        if has_catalog_list {
            "_not_enabled"
        } else {
            "_unavailable"
        }
    )
}

fn profile_scope_impl(
    task_profile_scope: Option<&Value>,
    request_user_id: i64,
    task_user_id: Option<&Value>,
) -> Option<String> {
    if let Some(sc) = task_profile_scope {
        if py_truthy(sc) {
            return Some(value_str(sc));
        }
    }
    if request_user_id != 0 || task_user_id.is_some_and(py_truthy) {
        return None;
    }
    Some(String::new())
}

fn profile_absence_reason_impl(
    status: Option<&str>,
    preferences_enabled_resolved: Option<bool>,
    profile_scope: Option<&str>,
    outside_profile_roles: bool,
) -> &'static str {
    if status != Some("ok") {
        return "provider_unavailable";
    }
    if preferences_enabled_resolved == Some(false) {
        return "preferences_disabled";
    }
    if profile_scope.is_none() {
        return "profile_scope_missing";
    }
    if outside_profile_roles {
        return "not_applicable";
    }
    "profile_empty"
}

fn programmatic_capability_available_impl(
    has_real_tools: bool,
    tool_names: &HashSet<String>,
    executable_catalog: Option<&[Value]>,
    gateway_names: Option<&HashSet<String>>,
    contract_docs: Option<&Map<String, Value>>,
) -> bool {
    let names = ["execute", "execute_program", "execute_tools"];
    if names
        .iter()
        .any(|n| capability_available_impl(has_real_tools, tool_names, executable_catalog, n))
    {
        return true;
    }
    if !has_real_tools {
        return false;
    }
    let (Some(declared), Some(docs)) = (gateway_names, contract_docs) else {
        return false;
    };
    names.iter().any(|name| {
        declared.contains(*name)
            && docs
                .get(*name)
                .and_then(Value::as_object)
                .is_some_and(|doc| {
                    doc.get("name").and_then(Value::as_str) == Some(*name)
                        && doc.get("namespace").and_then(Value::as_str) == Some("gateway")
                })
    })
}

fn tool_search_guidance_available_impl(
    has_real_tools: bool,
    tool_names: &HashSet<String>,
    tool_search_mode: &str,
    searchable_count: i64,
    catalog_size: i64,
    min_functions: i64,
) -> bool {
    if !has_real_tools {
        return false;
    }
    if tool_names.contains("search_tools") {
        return true;
    }
    let mode = tool_search_mode.trim().to_ascii_lowercase();
    if mode.is_empty() || mode == "off" {
        return false;
    }
    searchable_count > 0 && catalog_size >= min_functions
}

fn swarm_guidance_impl(spawn_available: bool, delegate_mode_active: bool) -> &'static str {
    if !spawn_available || delegate_mode_active {
        ""
    } else {
        SWARM_GUIDANCE_TEXT
    }
}

fn programmatic_guidance_impl(
    programmatic_cap: bool,
    delegate_mode_active: bool,
    programmatic_mode: &str,
    programmatic_tier: &str,
) -> &'static str {
    if !programmatic_cap || delegate_mode_active {
        return "";
    }
    if programmatic_mode == "off" || programmatic_tier != "program" {
        return "";
    }
    PROGRAMMATIC_GUIDANCE_TEXT
}

/// Unifies all 8 pure capability/scope/guidance functions in `_providers.py`.
pub fn eval_provider_capabilities(payload: &Value) -> Value {
    let has_real_tools = payload
        .get("has_real_tools")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tool_names = str_set(payload.get("tool_names"));
    let catalog_slice = payload
        .get("executable_tool_catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let has_catalog_list = catalog_slice.is_some();
    let delegable_names = str_set(payload.get("delegable_tool_names"));
    let gateway_names_opt = payload
        .get("tool_gateway_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect::<HashSet<String>>()
        });
    let contract_docs = payload
        .get("tool_contract_documents_by_name")
        .and_then(Value::as_object);
    let delegate_mode_active = payload
        .get("delegate_mode_active")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let request_user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let outside_profile_roles = payload
        .get("outside_profile_roles")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let preferences_enabled_resolved = payload
        .get("preferences_enabled_resolved")
        .and_then(Value::as_bool);
    let profile_status = payload.get("profile_status").and_then(Value::as_str);
    let tool_search_mode = payload
        .get("tool_search_mode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let searchable_count = payload
        .get("searchable_count")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let catalog_size = payload
        .get("catalog_size")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let min_functions = payload
        .get("min_functions")
        .and_then(Value::as_i64)
        .unwrap_or(LOCAL_TOOL_SEARCH_MIN_FUNCTIONS);
    let programmatic_mode = payload
        .get("programmatic_mode")
        .and_then(Value::as_str)
        .unwrap_or("off");
    let programmatic_tier = payload
        .get("programmatic_tier")
        .and_then(Value::as_str)
        .unwrap_or("");

    let profile_scope = profile_scope_impl(
        payload.get("task_profile_scope"),
        request_user_id,
        payload.get("task_user_id"),
    );
    let profile_absence = profile_absence_reason_impl(
        profile_status,
        preferences_enabled_resolved,
        profile_scope.as_deref(),
        outside_profile_roles,
    );
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let cap_avail = if !name.is_empty() {
        capability_available_impl(has_real_tools, &tool_names, catalog_slice, name)
    } else {
        false
    };
    let delegable_avail = if !name.is_empty() {
        delegable_capability_available_impl(
            has_real_tools,
            &tool_names,
            catalog_slice,
            &delegable_names,
            name,
        )
    } else {
        false
    };
    let dir_absence = if !name.is_empty() {
        directory_capability_absence_impl(has_catalog_list, name)
    } else {
        String::new()
    };
    let spawn_avail =
        capability_available_impl(has_real_tools, &tool_names, catalog_slice, "spawn_agents");
    let prog_cap = programmatic_capability_available_impl(
        has_real_tools,
        &tool_names,
        catalog_slice,
        gateway_names_opt.as_ref(),
        contract_docs,
    );
    let tool_search_avail = tool_search_guidance_available_impl(
        has_real_tools,
        &tool_names,
        tool_search_mode,
        searchable_count,
        catalog_size,
        min_functions,
    );
    let swarm_guidance = swarm_guidance_impl(spawn_avail, delegate_mode_active);
    let programmatic_guidance = programmatic_guidance_impl(
        prog_cap,
        delegate_mode_active,
        programmatic_mode,
        programmatic_tier,
    );

    json!({
        "profile_scope": profile_scope,
        "profile_absence_reason": profile_absence,
        "capability_available": cap_avail,
        "delegable_capability_available": delegable_avail,
        "directory_capability_absence": dir_absence,
        "programmatic_capability_available": prog_cap,
        "tool_search_guidance_available": tool_search_avail,
        "swarm_guidance": swarm_guidance,
        "programmatic_guidance": programmatic_guidance,
    })
}

/// Assemble all provider timings, absence reasons, prompt_status, and ordered ContextBlock descriptors.
pub fn assemble_provider_blocks(payload: &Value) -> Result<Value, RpcError> {
    let empty_map = Map::new();
    let statuses = payload
        .get("statuses")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let raw_timings = payload
        .get("raw_timings")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let elapsed_ms = payload
        .get("elapsed_ms")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    // 1. Build timings & degraded warning log
    let mut timings: Vec<Value> = Vec::with_capacity(CONTEXT_PROVIDER_NAMES.len());
    let mut degraded_parts: Vec<String> = Vec::new();
    for name in CONTEXT_PROVIDER_NAMES {
        let status = statuses
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("timeout");
        let row_in = raw_timings.get(name).and_then(Value::as_object);
        let duration_ms = row_in
            .and_then(|r| r.get("durationMs").and_then(Value::as_f64))
            .unwrap_or(elapsed_ms);
        let detail = row_in
            .and_then(|r| r.get("detail").and_then(Value::as_str))
            .unwrap_or("");
        let mut timing = Map::new();
        timing.insert("provider".into(), Value::String(name.into()));
        timing.insert("status".into(), Value::String(status.into()));
        timing.insert(
            "durationMs".into(),
            json!(py_round_f64(duration_ms.max(0.0), 3)),
        );
        if !detail.is_empty() {
            let truncated: String = detail.chars().take(240).collect();
            timing.insert("detail".into(), Value::String(truncated));
        }
        timings.push(Value::Object(timing));
        if status != "ok" {
            degraded_parts.push(format!("{name}={status}"));
        }
    }
    let degraded_log = if !degraded_parts.is_empty() {
        Some(format!(
            "[ContextComposer] provider batch degraded after {elapsed_ms:.1}ms: {}",
            degraded_parts.join(", ")
        ))
    } else {
        None
    };

    let side_effect_keys_to_copy: Vec<&str> = CONTEXT_PROVIDER_SIDE_EFFECT_OWNERS
        .iter()
        .filter(|(_, owner)| statuses.get(*owner).and_then(Value::as_str) == Some("ok"))
        .map(|(k, _)| *k)
        .collect();

    // 2. Fail closed on required skillSelection failure
    let has_required_skill_selection = payload
        .get("has_required_skill_selection")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_required_skill_selection && statuses.get("skills").and_then(Value::as_str) != Some("ok")
    {
        return Err(RpcError::value(
            "Required skill selection could not be loaded; execution cannot omit its checks",
        ));
    }

    // 3. Extract values & flags
    let static_text = payload
        .get("static_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let static_reason = payload
        .get("static_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let replace_mode = payload
        .get("replace_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let project_enabled = payload
        .get("project_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let project_path = payload
        .get("project_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_real_tools = payload
        .get("has_real_tools")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let memory_enabled = payload
        .get("memory_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tool_names = str_set(payload.get("tool_names"));
    let catalog_slice = payload
        .get("executable_tool_catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let has_catalog_list = catalog_slice.is_some();
    let delegable_names = str_set(payload.get("delegable_tool_names"));
    let delegate_mode_active = payload
        .get("delegate_mode_active")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let prompt_status = if !static_text.is_empty() {
        "applied"
    } else if replace_mode {
        "suppressed"
    } else if static_reason == "build_failed" {
        "error"
    } else {
        "empty"
    };

    let rules = payload.get("rules").and_then(Value::as_str).unwrap_or("");
    let rules_reason = if !rules.is_empty() {
        ""
    } else if statuses.get("project_rules").and_then(Value::as_str) != Some("ok") {
        "provider_unavailable"
    } else if !(project_enabled && !project_path.is_empty()) {
        "project_disabled"
    } else {
        "project_empty"
    };

    let swarm = payload.get("swarm").and_then(Value::as_str).unwrap_or("");
    let spawn_available =
        capability_available_impl(has_real_tools, &tool_names, catalog_slice, "spawn_agents");
    let swarm_reason = if !swarm.is_empty() {
        ""
    } else if spawn_available && delegate_mode_active {
        "superseded_by_delegate_mode"
    } else if !spawn_available || statuses.get("swarm").and_then(Value::as_str) != Some("ok") {
        "provider_unavailable"
    } else {
        "not_applicable"
    };

    let role_name = payload
        .get("role_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let role_content = payload
        .get("role_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let goal_objective_content = payload
        .get("goal_objective_content")
        .and_then(Value::as_str)
        .unwrap_or("");

    let user_context = payload
        .get("user_context")
        .and_then(Value::as_str)
        .unwrap_or("");
    let profile_scope = profile_scope_impl(
        payload.get("task_profile_scope"),
        payload.get("user_id").and_then(Value::as_i64).unwrap_or(0),
        payload.get("task_user_id"),
    );
    let profile_reason = if !user_context.is_empty() {
        ""
    } else {
        profile_absence_reason_impl(
            statuses.get("profile").and_then(Value::as_str),
            payload
                .get("preferences_enabled_resolved")
                .and_then(Value::as_bool),
            profile_scope.as_deref(),
            payload
                .get("outside_profile_roles")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    };

    let memory = payload.get("memory").and_then(Value::as_str).unwrap_or("");
    let memory_reason = if !memory.is_empty() {
        ""
    } else if !(has_real_tools && memory_enabled) {
        "memory_disabled"
    } else {
        "provider_unavailable"
    };

    let skills = payload.get("skills").and_then(Value::as_str).unwrap_or("");
    let load_skill_avail =
        capability_available_impl(has_real_tools, &tool_names, catalog_slice, "load_skill");
    let skills_reason = if !skills.is_empty() {
        String::new()
    } else if !has_real_tools {
        "skills_disabled".into()
    } else if !load_skill_avail {
        directory_capability_absence_impl(has_catalog_list, "load_skill")
    } else if statuses.get("skills").and_then(Value::as_str) != Some("ok") {
        "provider_unavailable".into()
    } else {
        "no_enabled_skills".into()
    };

    let ui_nav = payload.get("ui_nav").and_then(Value::as_str).unwrap_or("");
    let ui_nav_reason = payload
        .get("ui_nav_reason")
        .and_then(Value::as_str)
        .unwrap_or("");

    let selected_skills_content = payload
        .get("selected_skills_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let selected_skills_receipts = payload
        .get("selected_skills_receipts")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let selected_skills_reason = if !selected_skills_content.is_empty() {
        ""
    } else if !has_real_tools {
        "skills_disabled"
    } else if statuses.get("skills").and_then(Value::as_str) != Some("ok") {
        "provider_unavailable"
    } else {
        "no_selected_skills"
    };

    let vault = payload.get("vault").and_then(Value::as_str).unwrap_or("");
    let run_cmd_avail = delegable_capability_available_impl(
        has_real_tools,
        &tool_names,
        catalog_slice,
        &delegable_names,
        "run_command",
    );
    let vault_reason = if !vault.is_empty() {
        String::new()
    } else if !has_real_tools {
        "vault_disabled".into()
    } else if !run_cmd_avail {
        directory_capability_absence_impl(has_catalog_list, "run_command")
    } else if statuses.get("vault").and_then(Value::as_str) != Some("ok") {
        "provider_unavailable".into()
    } else {
        "vault_empty".into()
    };

    let programmatic = payload
        .get("programmatic")
        .and_then(Value::as_str)
        .unwrap_or("");
    let programmatic_mode_failed = payload
        .get("programmatic_mode_failed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let programmatic_mode = payload
        .get("programmatic_mode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let programmatic_reason = if !programmatic.is_empty() {
        ""
    } else if programmatic_mode_failed {
        "provider_unavailable"
    } else if programmatic_mode == "off" || delegate_mode_active {
        "programmatic_disabled"
    } else {
        "provider_unavailable"
    };

    let prefetched_memories = payload
        .get("prefetched_memories")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let prefetch_status = payload
        .get("memory_prefetch_status")
        .and_then(Value::as_object);
    let pf_phase = prefetch_status
        .and_then(|s| s.get("phase").and_then(Value::as_str))
        .unwrap_or("");
    let pf_reason = prefetch_status
        .and_then(|s| s.get("reason").and_then(Value::as_str))
        .unwrap_or("");
    let relevant_text = payload
        .get("relevant_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let relevant_build_failed = payload
        .get("relevant_build_failed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let relevant_reason = if !relevant_text.is_empty() {
        ""
    } else if relevant_build_failed {
        "build_failed"
    } else if matches!(pf_reason, "disabled" | "memory_disabled") {
        "memory_disabled"
    } else if pf_phase == "done"
        || (pf_phase == "skipped" && matches!(pf_reason, "no_memories" | "empty_query"))
    {
        "no_high_confidence_matches"
    } else {
        "provider_unavailable"
    };

    let matches_rows: Vec<Value> = prefetched_memories
        .iter()
        .filter_map(Value::as_object)
        .map(|row| {
            json!({
                "id": row.get("id").cloned().unwrap_or_else(|| Value::String(String::new())),
                "name": row.get("name").cloned().unwrap_or_else(|| Value::String(String::new())),
                "score": row.get("_prefetch_score").cloned().unwrap_or_else(|| json!(0)),
                "reason": row.get("_prefetch_reason").cloned().unwrap_or_else(|| Value::String(String::new())),
            })
        })
        .collect();

    let plan_mode_text = payload
        .get("plan_mode_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let delegate_mode_text = payload
        .get("delegate_mode_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let environment_text = payload
        .get("environment_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let environment_reason = payload
        .get("environment_reason")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut blocks: Vec<Value> = Vec::new();
    let mk_blk = |id: &str,
                  content: &str,
                  reason: &str,
                  provenance: Value,
                  instance: &str,
                  recovery_handle: &str|
     -> Value {
        json!({
            "id": id,
            "content": content,
            "reason": reason,
            "provenance": provenance,
            "instance": instance,
            "recovery_handle": recovery_handle,
        })
    };

    blocks.push(mk_blk(
        "platform_static",
        static_text,
        static_reason,
        json!({ "promptProfile": payload.get("prompt_evidence").cloned().unwrap_or(Value::Null) }),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "role_directive",
        role_content,
        if !role_content.is_empty() {
            ""
        } else {
            "ordinary_agent_role"
        },
        json!({ "role": if !role_name.is_empty() { role_name } else { "agent" } }),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "goal_objective",
        goal_objective_content,
        if !goal_objective_content.is_empty() {
            ""
        } else {
            "not_a_goal_worker"
        },
        json!({ "role": if !role_name.is_empty() { role_name } else { "goal" } }),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "project_rules",
        rules,
        rules_reason,
        json!({ "path": project_path }),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "user_context",
        user_context,
        profile_reason,
        json!({}),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "memory_guidance",
        memory,
        memory_reason,
        json!({}),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "skills_index",
        skills,
        &skills_reason,
        json!({}),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "ui_nav_directory",
        ui_nav,
        ui_nav_reason,
        json!({}),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "selected_skills",
        selected_skills_content,
        selected_skills_reason,
        json!({ "skills": selected_skills_receipts }),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "credential_vault",
        vault,
        &vault_reason,
        json!({}),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "parallel_execution",
        swarm,
        swarm_reason,
        json!({}),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "programmatic_execution",
        programmatic,
        programmatic_reason,
        json!({}),
        "",
        "",
    ));
    if let Some(pib) = payload
        .get("programmatic_input_block")
        .filter(|v| v.is_object())
    {
        blocks.push(pib.clone());
    }
    if let Some(pblks) = payload.get("project_blocks").and_then(Value::as_array) {
        for pb in pblks {
            blocks.push(pb.clone());
        }
    }
    if let Some(cb) = payload.get("checklist_block").filter(|v| v.is_object()) {
        blocks.push(cb.clone());
    }
    if let Some(tsb) = payload.get("task_state_block").filter(|v| v.is_object()) {
        blocks.push(tsb.clone());
    }
    blocks.push(mk_blk(
        "relevant_memories",
        relevant_text,
        relevant_reason,
        json!({
            "selected": prefetched_memories.len(),
            "strategy": "local_high_confidence",
            "matches": matches_rows,
        }),
        "",
        "tool:search_memories",
    ));
    blocks.push(mk_blk(
        "plan_mode",
        plan_mode_text,
        if !plan_mode_text.is_empty() {
            ""
        } else {
            "plan_mode_off"
        },
        json!({}),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "delegate_mode",
        delegate_mode_text,
        if !delegate_mode_text.is_empty() {
            ""
        } else {
            "delegate_mode_off"
        },
        json!({}),
        "",
        "",
    ));
    blocks.push(mk_blk(
        "environment",
        environment_text,
        environment_reason,
        json!({}),
        "",
        "",
    ));
    let ppc = payload
        .get("project_path_change")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ppc_inst = payload
        .get("project_path_change_instance")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !ppc.is_empty() {
        blocks.push(mk_blk(
            "project_path_change",
            ppc,
            "",
            json!({}),
            ppc_inst,
            "",
        ));
    }
    if let Some(td) = payload.get("tool_delta").and_then(Value::as_object) {
        let td_content = td.get("content").and_then(Value::as_str).unwrap_or("");
        let td_inst = td.get("instance").and_then(Value::as_str).unwrap_or("");
        if !td_content.is_empty() && !td_inst.is_empty() {
            blocks.push(mk_blk(
                "tool_catalog_delta",
                td_content,
                "",
                td.get("provenance").cloned().unwrap_or_else(|| json!({})),
                td_inst,
                "",
            ));
        }
    }
    if let Some(disc) = payload.get("disclosed").and_then(Value::as_object) {
        blocks.push(mk_blk(
            "disclosed_tools",
            disc.get("content").and_then(Value::as_str).unwrap_or(""),
            disc.get("reason").and_then(Value::as_str).unwrap_or(""),
            disc.get("provenance").cloned().unwrap_or_else(|| json!({})),
            "",
            "tool:search_tools",
        ));
    }
    if let Some(dc) = payload.get("deferred_caps").and_then(Value::as_object) {
        blocks.push(mk_blk(
            "deferred_capabilities",
            dc.get("content").and_then(Value::as_str).unwrap_or(""),
            dc.get("reason").and_then(Value::as_str).unwrap_or(""),
            dc.get("provenance").cloned().unwrap_or_else(|| json!({})),
            "",
            "tool:search_tools",
        ));
    }
    let current_date = payload
        .get("current_date")
        .and_then(Value::as_str)
        .unwrap_or("");
    blocks.push(mk_blk("current_date", current_date, "", json!({}), "", ""));

    Ok(json!({
        "timings": timings,
        "degraded_log": degraded_log,
        "side_effect_keys_to_copy": side_effect_keys_to_copy,
        "prompt_status": prompt_status,
        "reasons": {
            "rules_reason": rules_reason,
            "swarm_reason": swarm_reason,
            "profile_reason": profile_reason,
            "memory_reason": memory_reason,
            "skills_reason": skills_reason,
            "selected_skills_reason": selected_skills_reason,
            "vault_reason": vault_reason,
            "programmatic_reason": programmatic_reason,
            "relevant_reason": relevant_reason,
            "environment_reason": environment_reason,
        },
        "blocks": blocks,
    }))
}

/// Filter authorized first-party deferred tools (excluding visible, gateway, and MCP tools).
pub fn collect_deferred_capabilities(payload: &Value) -> Value {
    let disabled = str_set(payload.get("disabled_blocks"));
    if disabled.contains("deferred_capabilities") {
        return json!({
            "reason": "disabled",
            "gateway": "",
            "deferred_names": [],
            "cache_key": [],
        });
    }
    let has_real_tools = payload
        .get("has_real_tools")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let visible = str_set(payload.get("tool_names"));
    let catalog = payload
        .get("executable_tool_catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice);

    let gateway = if capability_available_impl(has_real_tools, &visible, catalog, "execute") {
        "execute"
    } else if capability_available_impl(has_real_tools, &visible, catalog, "execute_tools") {
        "execute_tools"
    } else {
        ""
    };
    let discovery_ok = payload
        .get("discovery_ok")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            tool_search_guidance_available_impl(
                has_real_tools,
                &visible,
                payload
                    .get("tool_search_mode")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("searchable_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("catalog_size")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                payload
                    .get("min_functions")
                    .and_then(Value::as_i64)
                    .unwrap_or(LOCAL_TOOL_SEARCH_MIN_FUNCTIONS),
            )
        });
    if !(discovery_ok && !gateway.is_empty()) {
        return json!({
            "reason": "discovery_unavailable",
            "gateway": gateway,
            "deferred_names": [],
            "cache_key": [],
        });
    }
    let Some(cat) = catalog.filter(|c| !c.is_empty()) else {
        return json!({
            "reason": "no_deferred_capabilities",
            "gateway": gateway,
            "deferred_names": [],
            "cache_key": [],
        });
    };
    let empty_ns = Map::new();
    let ns_by_name = payload
        .get("namespace_by_name")
        .and_then(Value::as_object)
        .unwrap_or(&empty_ns);
    let mut deferred_names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for tool_v in cat {
        let Some(tool) = tool_v.as_object() else {
            continue;
        };
        let fn_obj = tool
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(tool);
        let name = fn_obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if name.is_empty() || seen.contains(name) || visible.contains(name) {
            continue;
        }
        if DEFERRED_CAPABILITIES_GATEWAY_NAMES.contains(&name) {
            continue;
        }
        let ns = ns_by_name
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if name.starts_with("mcp__")
            || name.to_ascii_lowercase().contains("mcp")
            || ns.contains("mcp")
        {
            continue;
        }
        seen.insert(name.to_string());
        deferred_names.push(name.to_string());
    }
    if deferred_names.is_empty() {
        return json!({
            "reason": "no_deferred_capabilities",
            "gateway": gateway,
            "deferred_names": [],
            "cache_key": [],
        });
    }
    let mut cache_key = deferred_names.clone();
    cache_key.sort();

    let rendered = if payload.get("spec_group_by_tool").is_some() {
        format_deferred_capabilities(&json!({
            "gateway": gateway,
            "deferred_names": deferred_names,
            "spec_group_by_tool": payload.get("spec_group_by_tool").cloned().unwrap_or_else(|| json!({})),
            "namespace_by_name": Value::Object(ns_by_name.clone()),
        }))
    } else {
        Value::Null
    };
    json!({
        "reason": "",
        "gateway": gateway,
        "deferred_names": deferred_names,
        "cache_key": cache_key,
        "rendered": rendered,
    })
}

/// Extract sorted tool names previously disclosed or invoked in messages.
pub fn extract_disclosed_tool_names(payload: &Value) -> Value {
    let mut names: BTreeSet<String> = BTreeSet::new();
    if let Some(entries) = payload.get("disclosed_entries").and_then(Value::as_array) {
        for entry in entries {
            if let Some(obj) = entry.as_object() {
                let n = obj.get("name").and_then(Value::as_str).unwrap_or("").trim();
                if !n.is_empty() {
                    names.insert(n.to_string());
                }
            }
        }
    }
    if let Some(messages) = payload.get("messages").and_then(Value::as_array) {
        for msg_v in messages {
            let Some(msg) = msg_v.as_object() else {
                continue;
            };
            if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                for call_v in calls {
                    if let Some(call) = call_v.as_object() {
                        let fn_name = call
                            .get("function")
                            .and_then(Value::as_object)
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or_else(|| call.get("name").and_then(Value::as_str));
                        if let Some(cn) = fn_name {
                            let trimmed = cn.trim();
                            if !trimmed.is_empty() {
                                names.insert(trimmed.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                for blk_v in blocks {
                    if let Some(blk) = blk_v.as_object() {
                        let btype = blk.get("type").and_then(Value::as_str).unwrap_or("");
                        if matches!(btype, "tool_use" | "function_call") {
                            if let Some(cn) = blk.get("name").and_then(Value::as_str) {
                                let trimmed = cn.trim();
                                if !trimmed.is_empty() {
                                    names.insert(trimmed.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    json!(names.into_iter().collect::<Vec<_>>())
}

/// Format owner browser extension + desktop devices + policy notes + resource fabric environment lines.
pub fn format_owner_devices_env(payload: &Value) -> String {
    let availability = payload.get("availability").and_then(Value::as_object);
    let mut out = String::new();
    if let Some(avail) = availability {
        let msg = avail.get("message").and_then(Value::as_str).unwrap_or("");
        let is_avail = avail
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let hint = avail
            .get("recovery_hint")
            .and_then(Value::as_str)
            .unwrap_or("");
        out.push_str("\n - Browser extension capability: ");
        out.push_str(msg);
        if !is_avail {
            out.push(' ');
            out.push_str(hint);
        } else {
            out.push_str(" Tool access still follows this round's task catalog.");
        }
    }
    if let Some(devices_in) = payload.get("devices").and_then(Value::as_array) {
        let mut online: Vec<(&str, &str, String)> = Vec::new();
        for dev_v in devices_in {
            let Some(dev) = dev_v.as_object() else {
                continue;
            };
            if !dev.get("online").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            let name = dev.get("name").and_then(Value::as_str).unwrap_or("");
            let agent_id = dev.get("agent_id").and_then(Value::as_str).unwrap_or("");
            let summary = dev.get("summary").and_then(Value::as_str).unwrap_or("");
            let policy_note = if let Some(pn) = dev.get("policy_note").and_then(Value::as_str) {
                pn.to_string()
            } else if dev
                .get("policy_unavailable")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "; permissions unavailable (read-only until the Home policy answers)".to_string()
            } else {
                let mut note = String::new();
                if let Some(defaults) = dev.get("default_kinds").and_then(Value::as_array) {
                    for kind in defaults.iter().filter_map(Value::as_str) {
                        note.push_str("; default ");
                        note.push_str(kind);
                    }
                }
                let allowed: Vec<&str> = dev
                    .get("allowed_tiers")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                note.push_str("; allowed: ");
                note.push_str(&allowed.join(", "));
                note
            };
            online.push((name, agent_id, format!("{summary}{policy_note}")));
        }
        online.sort_by(|a, b| {
            a.0.to_lowercase()
                .cmp(&b.0.to_lowercase())
                .then_with(|| a.1.cmp(b.1))
        });
        if !online.is_empty() {
            out.push_str("\n - Desktop devices online (desktop tools take device = agent ID or name; a call naming none runs on the default computer, else the only online device, else it is refused; write commands for that device's default shell):");
            for (_, _, line) in online {
                out.push_str("\n   ");
                out.push_str(&line);
            }
        }
    }
    if let Some(fabric) = payload.get("resource_fabric").and_then(Value::as_str) {
        out.push_str(fabric);
    }
    out
}

/// Format programmatic inputs directory lines & candidates fitting the 4096-byte cap.
pub fn format_programmatic_inputs(payload: &Value) -> Value {
    let total = payload.get("total").and_then(Value::as_i64).unwrap_or(0);
    if total <= 0 {
        return json!({
            "header": "",
            "footer": "",
            "lines": [],
            "byte_budget_ok_lines": [],
            "content": "",
            "provenance": {},
        });
    }
    let header = format!(
        "Private inputs retained this turn: {total} entries (snapshots, not fresh). Reuse with tools.result; tools.invoke reads new data.\n"
    );
    let footer = "\nDirectory: tools.inputs() (paged; availability may change).";
    let inputs = payload
        .get("inputs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut lines: Vec<String> = Vec::with_capacity(inputs.len());
    for entry_v in inputs {
        let Some(entry) = entry_v.as_object() else {
            continue;
        };
        let ref_val = entry.get("ref").unwrap_or(&Value::Null);
        let name_val = entry
            .get("name")
            .cloned()
            .unwrap_or_else(|| Value::String("program-authored value".into()));
        let bytes = entry
            .get("bytes")
            .map(value_str)
            .unwrap_or_else(|| "0".into());
        let cov_val = entry.get("sourceCoverage").unwrap_or(&Value::Null);
        let line = format!(
            "tools.result({{ref:{}}}) // {}; {bytes} B received; coverage={}\n",
            programmatic_input_literal(ref_val),
            programmatic_input_literal(&name_val),
            programmatic_input_literal(cov_val),
        );
        lines.push(line);
    }
    let mut content = format!("{header}{footer}");
    let mut shown = 0usize;
    let mut byte_ok_lines: Vec<String> = Vec::new();
    for line in &lines {
        let candidate = format!("{}{line}{footer}", &content[..content.len() - footer.len()]);
        if candidate.len() <= 4096 {
            content = candidate;
            shown += 1;
            byte_ok_lines.push(line.clone());
        }
    }
    json!({
        "header": header,
        "footer": footer,
        "lines": lines,
        "byte_budget_ok_lines": byte_ok_lines,
        "content": content,
        "shown": shown,
        "provenance": {
            "availableInputs": total,
            "shownInputs": shown,
            "snapshotOnly": true,
            "sourceBodiesIncluded": false,
        },
    })
}

/// Pure tail-transition store update with bounded FIFO eviction (`max_scopes = 256`).
pub fn tail_transition(payload: &Value) -> Value {
    let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
    let current = payload.get("current").cloned().unwrap_or(Value::Null);
    let max_scopes = payload
        .get("max_scopes")
        .and_then(Value::as_u64)
        .unwrap_or(TAIL_TRANSITION_DEFAULT_MAX_SCOPES as u64) as usize;
    let mut store = payload
        .get("store")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if scope.is_empty() {
        return json!({
            "store": Value::Object(store),
            "previous": null,
            "changed": false,
        });
    }
    if store.len() >= max_scopes && !store.contains_key(scope) {
        if let Some(first_key) = store.keys().next().cloned() {
            store.remove(&first_key);
        }
    }
    let entry = store
        .entry(scope.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    let map = entry.as_object_mut().expect("object inserted above");
    let had_key = map.contains_key(key);
    let previous = map.get(key).cloned().unwrap_or(Value::Null);
    let changed = had_key && previous != current;
    map.insert(key.to_string(), current);

    json!({
        "store": Value::Object(store),
        "previous": previous,
        "changed": changed,
    })
}

// ── Context Policy & Notes (`__init__.py`) ──────────────────────────────────

pub fn resolve_context_policy(payload: &Value) -> Value {
    let empty_map = Map::new();
    let cfg = payload
        .get("config")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let is_third_party = payload
        .get("is_third_party")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_child = payload
        .get("is_child")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // disabled_context_blocks(cfg)
    let mut cfg_disabled: BTreeSet<String> = BTreeSet::new();
    if let Some(pb) = cfg.get("systemPromptBlocks").and_then(Value::as_object) {
        match pb.get("disabled") {
            Some(Value::String(s)) if !s.is_empty() => {
                cfg_disabled.insert(s.clone());
            }
            Some(Value::Array(arr)) => {
                for item in arr {
                    if py_truthy(item) {
                        cfg_disabled.insert(value_str(item));
                    }
                }
            }
            _ => {}
        }
    }

    // grantedToolPermissions
    let mut granted_perms: BTreeSet<String> = BTreeSet::new();
    match cfg.get("grantedToolPermissions") {
        Some(Value::String(s)) if !s.is_empty() => {
            granted_perms.insert(s.clone());
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                if py_truthy(item) {
                    granted_perms.insert(value_str(item));
                }
            }
        }
        _ => {}
    }

    let round_num = match payload.get("active_round_num") {
        Some(Value::Number(n)) => n.as_i64().filter(|&v| v >= 0).unwrap_or(0),
        _ => 0,
    };

    if is_third_party {
        let mut disabled: BTreeSet<String> = all_specs(None)
            .into_iter()
            .map(|s| s.id.to_string())
            .collect();
        for kept in THIRD_PARTY_CONTEXT_BLOCKS {
            disabled.remove(kept);
        }
        return json!({
            "third_party_override": true,
            "cfg_disabled_blocks": cfg_disabled.into_iter().collect::<Vec<_>>(),
            "effective_disabled_blocks": disabled.into_iter().collect::<Vec<_>>(),
            "granted_permissions": [],
            "round_num": round_num,
        });
    }

    let mut effective: BTreeSet<String> = payload
        .get("request_disabled_blocks")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    for d in &cfg_disabled {
        effective.insert(d.clone());
    }
    if is_child {
        for d in CHILD_DISABLED_PROVIDERS {
            effective.insert(d.to_string());
        }
    }

    json!({
        "third_party_override": false,
        "cfg_disabled_blocks": cfg_disabled.into_iter().collect::<Vec<_>>(),
        "effective_disabled_blocks": effective.into_iter().collect::<Vec<_>>(),
        "granted_permissions": granted_perms.into_iter().collect::<Vec<_>>(),
        "round_num": round_num,
    })
}

pub fn plan_context_notes(payload: &Value) -> Value {
    let manifest = payload
        .get("manifest")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let prev_sig = payload
        .get("prev_session_sig")
        .and_then(Value::as_str)
        .unwrap_or("");
    let full_refresh = payload
        .get("full_refresh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let round_num = match payload.get("active_round_num") {
        Some(Value::Number(n)) => n.as_i64().filter(|&v| v >= 0).unwrap_or(0),
        _ => 0,
    };

    // _retain_project_delivery
    let proj_rows: Vec<&Map<String, Value>> = manifest
        .iter()
        .filter_map(Value::as_object)
        .filter(|r| r.get("id").and_then(Value::as_str) == Some("project_context"))
        .collect();
    let drop_project_delivery = if proj_rows.is_empty() && !full_refresh {
        false
    } else {
        !proj_rows.iter().any(|row| {
            let injected = row
                .get("injected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let appended = row
                .get("appended")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reused = row.get("reused").and_then(Value::as_bool).unwrap_or(false);
            let reason = row.get("reason").and_then(Value::as_str).unwrap_or("");
            injected && (appended || reused) && !reason.contains("truncated")
        })
    };

    // _record_session_context_note
    let mut static_rows: Vec<(String, String)> = Vec::new();
    let mut committed_notes: Vec<Value> = Vec::new();
    for row_v in manifest {
        let Some(row) = row_v.as_object() else {
            continue;
        };
        if !row
            .get("appended")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let placement = row.get("placement").and_then(Value::as_str).unwrap_or("");
        let rid = row
            .get("registryId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| row.get("id").and_then(Value::as_str))
            .unwrap_or("");
        if placement == "system" {
            let h = row
                .get("hash")
                .map(value_str)
                .unwrap_or_else(|| "None".into());
            static_rows.push((rid.to_string(), h));
        } else {
            committed_notes.push(json!({
                "id": row.get("id").cloned().unwrap_or(Value::Null),
                "kind": "context-injection",
                "text": row.get("noteText").and_then(Value::as_str).unwrap_or(""),
                "action": "prompt",
                "reason": rid,
            }));
        }
    }

    let session_note = if static_rows.is_empty() {
        Value::Null
    } else {
        static_rows.sort_by(|a, b| a.0.cmp(&b.0));
        let signature = static_rows
            .iter()
            .map(|(id, h)| format!("{id}:{h}"))
            .collect::<Vec<_>>()
            .join("|");
        if signature == prev_sig {
            Value::Null
        } else {
            let bullets = static_rows
                .iter()
                .map(|(id, _)| format!("- {id}"))
                .collect::<Vec<_>>()
                .join("\n");
            let body = format!(
                "Session context injected into the model-visible message stream:\n{bullets}"
            );
            json!({
                "signature": signature,
                "kind": "session-context",
                "text": body,
                "action": "prompt",
                "reason": "session_context_committed",
            })
        }
    };

    json!({
        "round_num": round_num,
        "drop_project_delivery": drop_project_delivery,
        "session_note": session_note,
        "committed_notes": committed_notes,
    })
}

// ── Combined Render Commit & Finish (`_render.py`) ──────────────────────────

pub fn render_commit_and_finish(payload: &Value) -> Value {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let can_append_tail = payload
        .get("can_append_tail")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| can_append_injection(messages));
    let committed = partition_and_commit_step(&json!({
        "messages": messages,
        "manifest": payload.get("manifest").cloned().unwrap_or_else(|| json!([])),
        "existing_hashes": payload.get("existing_hashes").cloned().unwrap_or_else(|| json!({})),
        "can_append_tail": can_append_tail,
    }));
    let deferred_tail = committed
        .get("deferred_tail")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_manifest = committed
        .get("manifest")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let finished = finish_manifest(raw_manifest);
    json!({
        "messages": committed.get("messages").cloned().unwrap_or_else(|| json!([])),
        "raw_manifest": committed.get("manifest").cloned().unwrap_or_else(|| json!([])),
        "manifest": finished.get("manifest").cloned().unwrap_or_else(|| json!([])),
        "summary_names": finished.get("summary_names").cloned().unwrap_or_else(|| Value::String(String::new())),
        "total_chars": committed.get("total_chars").cloned().unwrap_or_else(|| json!(0)),
        "deferred_tail": deferred_tail,
    })
}

// ── Checklist Reconcile (`checklist.py`) ────────────────────────────────────

fn is_checklist_carrier_val(msg: &Value) -> bool {
    let Some(obj) = msg.as_object() else {
        return false;
    };
    obj.get("role").and_then(Value::as_str) == Some("user")
        && obj.get("_contextComposer") == Some(&Value::Bool(true))
        && obj
            .get("_contextBlocks")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|b| b.get("id").and_then(Value::as_str) == Some("active_checklist"))
            })
}

pub fn checklist_reconcile(payload: &Value) -> Value {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let rendered_snapshot = payload
        .get("rendered_snapshot")
        .and_then(Value::as_str)
        .unwrap_or("");
    let snapshot_body = payload
        .get("snapshot_body")
        .and_then(Value::as_str)
        .unwrap_or("");
    let protected_count = payload
        .get("protected_count")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let do_reconcile = payload
        .get("reconcile")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let evidence_idx = checklist_evidence_index(messages, rendered_snapshot, snapshot_body);
    let mut reconciled_messages: Option<Vec<Value>> = None;
    if do_reconcile {
        let split = protected_count.min(messages.len());
        let mut kept: Vec<Value> = messages[..split].to_vec();
        for (offset, msg) in messages[split..].iter().enumerate() {
            let idx = split + offset;
            if is_checklist_carrier_val(msg) && evidence_idx != Some(idx) {
                if let Some(cleaned) = remove_managed_section(msg, "active_checklist") {
                    kept.push(cleaned);
                }
            } else {
                kept.push(msg.clone());
            }
        }
        reconciled_messages = Some(kept);
    }

    json!({
        "evidence_index": evidence_idx,
        "has_evidence": evidence_idx.is_some(),
        "needs_block": evidence_idx.is_none(),
        "messages": reconciled_messages,
    })
}

// ── Execution Allowance Commit / Rerender / Forecast ────────────────────────

pub fn allowance_commit_plan(payload: &Value) -> Value {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let manifest = payload
        .get("manifest")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let tokens = payload.get("tokens").and_then(Value::as_i64).unwrap_or(0);
    let level = payload.get("level").and_then(Value::as_i64).unwrap_or(0);
    let initial_seconds = payload
        .get("initial_seconds")
        .cloned()
        .unwrap_or(Value::Null);
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let event_id = payload
        .get("event_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let appended = manifest.iter().any(|r| {
        r.as_object().is_some_and(|o| {
            o.get("id").and_then(Value::as_str) == Some("execution_allowance")
                && o.get("appended").and_then(Value::as_bool).unwrap_or(false)
        })
    });
    if !appended {
        return json!({
            "carrier_index": null,
            "receipt": null,
            "watermark": null,
        });
    }

    let carrier_index = messages.iter().enumerate().rev().find_map(|(idx, m)| {
        let blocks = m.as_object()?.get("_contextBlocks")?.as_array()?;
        blocks
            .iter()
            .any(|b| b.get("id").and_then(Value::as_str) == Some("execution_allowance"))
            .then_some(idx)
    });
    let Some(idx) = carrier_index else {
        return json!({
            "carrier_index": null,
            "receipt": null,
            "watermark": null,
        });
    };

    let spec = lookup_block_spec("execution_allowance");
    let source = spec
        .as_ref()
        .map(|s| s.source)
        .unwrap_or("execution_budget");
    let authority = spec.as_ref().map(|s| s.authority).unwrap_or("workflow");
    let stability = spec.as_ref().map(|s| s.stability).unwrap_or("round");
    let lifecycle = spec.as_ref().map(|s| s.lifecycle).unwrap_or("task");
    let trigger = spec.as_ref().map(|s| s.trigger).unwrap_or("");
    let hash = sha256_hex(text.as_bytes())[..16].to_string();
    let chars = text.chars().count();

    json!({
        "carrier_index": idx,
        "receipt": {
            "id": "execution_allowance",
            "source": source,
            "authority": authority,
            "placement": "tail",
            "stability": stability,
            "lifecycle": lifecycle,
            "injected": true,
            "appended": true,
            "delivery": "appended_not_acknowledged",
            "chars": chars,
            "tokens": tokens,
            "hash": hash,
            "reason": trigger,
            "round": round_num,
            "eventId": event_id,
            "appendedTokens": tokens,
        },
        "watermark": {
            "level": level,
            "initial_seconds": initial_seconds,
        },
    })
}

pub fn allowance_rerender_block(payload: &Value) -> Value {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let tokens = payload.get("tokens").and_then(Value::as_i64).unwrap_or(0);

    let carrier = messages.iter().enumerate().rev().find_map(|(idx, m)| {
        let obj = m.as_object()?;
        let blocks = obj.get("_contextBlocks")?.as_array()?;
        blocks
            .iter()
            .any(|b| b.get("id").and_then(Value::as_str) == Some("execution_allowance"))
            .then_some((idx, obj))
    });
    let Some((idx, msg_obj)) = carrier else {
        return json!({
            "carrier_index": null,
            "content": null,
            "context_injection": null,
        });
    };

    let spec = lookup_block_spec("execution_allowance");
    let source = spec
        .as_ref()
        .map(|s| s.source)
        .unwrap_or("execution_budget");
    let authority = spec.as_ref().map(|s| s.authority).unwrap_or("workflow");
    let content = render_envelope("execution_allowance", authority, source, text);
    let mut ci = msg_obj
        .get("_contextInjection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    ci.insert("chars".into(), json!(text.chars().count()));
    ci.insert("tokens".into(), json!(tokens));
    ci.insert("appendedTokens".into(), json!(tokens));
    ci.insert(
        "hash".into(),
        Value::String(sha256_hex(text.as_bytes())[..16].to_string()),
    );

    json!({
        "carrier_index": idx,
        "content": content,
        "context_injection": Value::Object(ci),
    })
}

pub fn allowance_forecast_decision(payload: &Value) -> Value {
    let Some(snapshot) = payload.get("snapshot").and_then(Value::as_object) else {
        return json!({ "should_rerender": false });
    };
    let pending_level = payload
        .get("pending_level")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let measured = payload.get("measured_tokens").and_then(Value::as_i64);
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let initial_seconds = payload
        .get("initial_seconds")
        .cloned()
        .unwrap_or(Value::Null);

    let remaining = snapshot.get("tokens_remaining").and_then(Value::as_i64);
    let mut forecast_level = pending_level;
    if let (Some(m), Some(rem)) = (measured.filter(|&v| v > 0), remaining) {
        let peers = rem.div_euclid(m);
        let peer_level = if peers <= 1 {
            3
        } else if peers <= 3 {
            2
        } else if peers <= 6 {
            1
        } else {
            0
        };
        if peer_level > forecast_level {
            forecast_level = peer_level;
        }
    }
    let usage_known = snapshot
        .get("usage_known")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !usage_known {
        forecast_level = 4;
    }
    if forecast_level <= pending_level {
        return json!({
            "should_rerender": false,
            "forecast_level": forecast_level,
        });
    }
    let full_text = render_allowance(snapshot, round_num, measured);
    let compact_text = compact_allowance(snapshot, round_num, measured);
    let max_tokens = lookup_block_spec("execution_allowance")
        .and_then(|s| s.max_tokens)
        .unwrap_or(200);
    json!({
        "should_rerender": true,
        "forecast_level": forecast_level,
        "full_text": full_text,
        "compact_text": compact_text,
        "max_tokens": max_tokens,
        "watermark": {
            "level": forecast_level,
            "initial_seconds": initial_seconds,
        },
    })
}

// ── Lineage Inspection (`_lineage_inspection.py`) ───────────────────────────

const LINEAGE_STAGES: [&str; 14] = [
    "field_projection",
    "gateway_sanitize",
    "text_normalization",
    "protocol_repair",
    "same_role_merge",
    "image_projection",
    "model_adaptation",
    "canonical",
    "chat_projection",
    "anthropic_projection",
    "responses_projection",
    "canonical_ingress",
    "request_sealing",
    "snapshot_projection",
];

fn is_hex_len(v: Option<&Value>, len: usize) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn is_nonneg_int(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Number(n)) => n.as_i64().is_some_and(|i| i >= 0),
        _ => false,
    }
}

fn is_valid_stage(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| LINEAGE_STAGES.contains(&s))
}

fn is_valid_location(v: Option<&Value>) -> bool {
    let Some(Value::Object(m)) = v else {
        return false;
    };
    const ALLOWED: [&str; 5] = ["region", "message", "part", "start", "end"];
    if !m.keys().all(|k| ALLOWED.contains(&k.as_str())) {
        return false;
    }
    if !ALLOWED.iter().all(|k| m.contains_key(*k)) {
        return false;
    }
    let region_ok = m
        .get("region")
        .and_then(Value::as_str)
        .is_some_and(|r| matches!(r, "messages" | "input" | "system" | "instructions"));
    let msg_ok = matches!(m.get("message"), Some(Value::Null)) || is_nonneg_int(m.get("message"));
    region_ok
        && msg_ok
        && is_nonneg_int(m.get("part"))
        && is_nonneg_int(m.get("start"))
        && is_nonneg_int(m.get("end"))
}

fn is_valid_lineage_source(v: &Value) -> bool {
    let Some(m) = v.as_object() else {
        return false;
    };
    const ALLOWED: [&str; 11] = [
        "id",
        "eventId",
        "hash",
        "receiptHash",
        "evidence",
        "input",
        "output",
        "spanHash",
        "status",
        "changedAt",
        "lostAt",
    ];
    if !m.keys().all(|k| ALLOWED.contains(&k.as_str())) {
        return false;
    }
    for req in ["id", "hash", "evidence", "input", "spanHash", "status"] {
        if !m.contains_key(req) {
            return false;
        }
    }
    if !m
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return false;
    }
    if let Some(ev) = m.get("eventId") {
        if !ev.is_null() && !ev.is_string() {
            return false;
        }
    }
    if !is_hex_len(m.get("hash"), 16) {
        return false;
    }
    if let Some(rh) = m.get("receiptHash") {
        if !rh.is_null() && !is_hex_len(Some(rh), 16) {
            return false;
        }
    }
    if !m
        .get("evidence")
        .and_then(Value::as_str)
        .is_some_and(|e| matches!(e, "managed_carrier" | "event_receipt"))
    {
        return false;
    }
    if !is_valid_location(m.get("input")) {
        return false;
    }
    if let Some(out) = m.get("output") {
        if !is_valid_location(Some(out)) {
            return false;
        }
    }
    if !is_hex_len(m.get("spanHash"), 64) {
        return false;
    }
    let Some(status) = m.get("status").and_then(Value::as_str) else {
        return false;
    };
    if !matches!(status, "located" | "unmapped") {
        return false;
    }
    if let Some(ca) = m.get("changedAt") {
        if !is_valid_stage(Some(ca)) {
            return false;
        }
    }
    if let Some(la) = m.get("lostAt") {
        if !is_valid_stage(Some(la)) {
            return false;
        }
    }
    if status == "located" && !m.contains_key("output") {
        return false;
    }
    if status == "unmapped" && (!m.contains_key("lostAt") || m.contains_key("output")) {
        return false;
    }
    true
}

/// Pure-Rust validator matching `contracts/context_lineage_v1.schema.json`.
pub fn validate_lineage_trace_v1(trace: &Value) -> bool {
    let Some(m) = trace.as_object() else {
        return false;
    };
    const ALLOWED: [&str; 9] = [
        "version",
        "stage",
        "sources",
        "wireBodyHash",
        "requestContentHash",
        "requestIdentity",
        "traceId",
        "degraded",
        "degradedReason",
    ];
    if !m.keys().all(|k| ALLOWED.contains(&k.as_str())) {
        return false;
    }
    if m.get("version").and_then(Value::as_i64) != Some(1) {
        return false;
    }
    if !is_valid_stage(m.get("stage")) {
        return false;
    }
    let Some(sources) = m.get("sources").and_then(Value::as_array) else {
        return false;
    };
    if !sources.iter().all(is_valid_lineage_source) {
        return false;
    }
    if let Some(wbh) = m.get("wireBodyHash") {
        if !is_hex_len(Some(wbh), 64) || !m.contains_key("requestContentHash") {
            return false;
        }
    }
    if let Some(rch) = m.get("requestContentHash") {
        if !is_hex_len(Some(rch), 64) {
            return false;
        }
    }
    if let Some(ri) = m.get("requestIdentity") {
        if !m.contains_key("wireBodyHash") || !m.contains_key("requestContentHash") {
            return false;
        }
        let Some(rio) = ri.as_object() else {
            return false;
        };
        const RI_ALLOWED: [&str; 4] = [
            "semantic_request_id",
            "provider_prefix_id",
            "admitted_input_tokens",
            "admitted_local_tokens",
        ];
        if !rio.keys().all(|k| RI_ALLOWED.contains(&k.as_str())) {
            return false;
        }
        if !is_hex_len(rio.get("semantic_request_id"), 64)
            || !is_hex_len(rio.get("provider_prefix_id"), 64)
            || !is_nonneg_int(rio.get("admitted_input_tokens"))
        {
            return false;
        }
        if let Some(alt) = rio.get("admitted_local_tokens") {
            if !is_nonneg_int(Some(alt)) {
                return false;
            }
        }
    }
    if let Some(tid) = m.get("traceId") {
        if !tid.as_str().is_some_and(|s| !s.is_empty()) {
            return false;
        }
    }
    if let Some(deg) = m.get("degraded") {
        if !deg.is_boolean() {
            return false;
        }
    }
    if let Some(dr) = m.get("degradedReason") {
        if !dr.is_string() {
            return false;
        }
    }
    true
}

fn observed_span_rust(
    request: &Map<String, Value>,
    location: &Map<String, Value>,
) -> Option<String> {
    let region = location.get("region").and_then(Value::as_str)?;
    let part = location.get("part").and_then(Value::as_i64)?;
    let start = location.get("start").and_then(Value::as_i64)?;
    let end = location.get("end").and_then(Value::as_i64)?;
    if part < 0 || start < 0 || end < start {
        return None;
    }
    let content = match region {
        "messages" | "input" => {
            let msg_idx = location.get("message").and_then(Value::as_i64)?;
            let msgs = request.get(region)?.as_array()?;
            if msg_idx < 0 || (msg_idx as usize) >= msgs.len() {
                return None;
            }
            msgs[msg_idx as usize].as_object()?.get("content")?
        }
        "system" | "instructions" => request.get(region)?,
        _ => return None,
    };
    let selected: &Value = match content {
        Value::Array(parts) => parts.get(part as usize)?,
        other if part == 0 => other,
        _ => return None,
    };
    let text: &str = match selected {
        Value::String(s) => s.as_str(),
        Value::Object(o) => {
            let btype = o.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(btype, "" | "text" | "input_text" | "output_text") {
                o.get("text").and_then(Value::as_str)?
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let chars: Vec<char> = text.chars().collect();
    if (end as usize) > chars.len() {
        return None;
    }
    Some(chars[start as usize..end as usize].iter().collect())
}

pub fn inspect_lineage(payload: &Value) -> Result<Value, RpcError> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("inspect");
    let document = payload.get("document").unwrap_or(&Value::Null);

    if mode == "request_document" {
        let Some(doc_obj) = document.as_object() else {
            return Err(RpcError::value(
                "Expected a JSON request or investigation bundle",
            ));
        };
        if !doc_obj.contains_key("request") {
            return Ok(document.clone());
        }
        if doc_obj.contains_key("messages")
            || doc_obj.contains_key("input")
            || !doc_obj["request"].is_object()
        {
            return Err(RpcError::value(
                "An investigation bundle must contain exactly one request object",
            ));
        }
        return Ok(doc_obj["request"].clone());
    }

    let wire = payload
        .get("wire")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let request = payload.get("request").unwrap_or(&Value::Null);
    let empty_map = Map::new();
    let doc_obj = document.as_object().unwrap_or(&empty_map);
    let req_obj = request.as_object().unwrap_or(&empty_map);

    // _candidates(document)
    let evidence = doc_obj.get("evidence").unwrap_or(document).as_object();
    let mut unique: Vec<&Value> = Vec::new();
    if let Some(ev) = evidence {
        let mut raw_rows: Vec<&Value> = Vec::new();
        if let Some(v) = ev.get("contextLineage") {
            raw_rows.push(v);
        }
        if let Some(v) = ev.get("_wire_context_lineage") {
            raw_rows.push(v);
        }
        if let Some(Value::Array(projs)) = ev.get("wireProjections") {
            for p in projs {
                if let Some(cl) = p.as_object().and_then(|po| po.get("contextLineage")) {
                    raw_rows.push(cl);
                }
            }
        }
        if let Some(Value::Object(wp)) = ev.get("wireProjection") {
            if let Some(cl) = wp.get("contextLineage") {
                raw_rows.push(cl);
            }
        }
        for r in raw_rows {
            if r.is_object() && !unique.contains(&r) {
                unique.push(r);
            }
        }
    }

    // _select(document, request, wire)
    let (selected, status): (Option<&Value>, &str) = if unique.is_empty() {
        (None, "missing")
    } else {
        let filtered: Vec<&Value> = if wire {
            let raw = py_json_dumps(request, true, false, true);
            let digest = sha256_hex(raw.as_bytes());
            let doc_trace_id = doc_obj.get("traceId").filter(|v| py_truthy(v));
            unique
                .into_iter()
                .filter(|row| {
                    let Some(ro) = row.as_object() else {
                        return false;
                    };
                    ro.get("requestContentHash").and_then(Value::as_str) == Some(digest.as_str())
                        && (doc_trace_id.is_none() || ro.get("traceId") == doc_trace_id)
                })
                .collect()
        } else {
            unique
                .into_iter()
                .filter(|row| {
                    let Some(ro) = row.as_object() else {
                        return false;
                    };
                    ro.get("stage").and_then(Value::as_str) == Some("canonical")
                        && !ro.get("requestContentHash").is_some_and(py_truthy)
                })
                .collect()
        };
        if filtered.len() != 1 {
            (
                None,
                if filtered.is_empty() {
                    "request_mismatch"
                } else {
                    "ambiguous"
                },
            )
        } else {
            let trace = filtered[0];
            if trace
                .get("degraded")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                (None, "degraded")
            } else if !validate_lineage_trace_v1(trace) {
                (None, "invalid")
            } else {
                (
                    Some(trace),
                    if wire {
                        "verified_content"
                    } else {
                        "verified_positions"
                    },
                )
            }
        }
    };

    let Some(trace) = selected else {
        return Ok(json!({
            "origins": [],
            "report": { "status": status, "losses": [] },
            "cache_observation": { "status": "unbound" },
        }));
    };

    let trace_obj = trace.as_object().unwrap_or(&empty_map);
    let mut losses: Vec<Value> = Vec::new();
    let mut origins: Vec<Value> = Vec::new();
    let sources = trace_obj
        .get("sources")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for row_v in sources {
        let Some(row) = row_v.as_object() else {
            losses.push(json!({ "reason": "invalid_source" }));
            continue;
        };
        let Some(row_id) = row.get("id").and_then(Value::as_str) else {
            losses.push(json!({ "reason": "invalid_source" }));
            continue;
        };
        let mut identity = Map::new();
        identity.insert("id".into(), Value::String(row_id.to_string()));
        if let Some(ev_id) = row.get("eventId") {
            identity.insert("eventId".into(), ev_id.clone());
        }
        if row.get("status").and_then(Value::as_str) != Some("located") {
            let mut loss = identity;
            loss.insert(
                "lostAt".into(),
                row.get("lostAt").cloned().unwrap_or(Value::Null),
            );
            loss.insert("reason".into(), Value::String("unmapped".into()));
            losses.push(Value::Object(loss));
            continue;
        }
        let location = row.get("output").and_then(Value::as_object);
        let text = location.and_then(|loc| observed_span_rust(req_obj, loc));
        let expected_span_hash = row.get("spanHash").and_then(Value::as_str);
        let Some(span_text) = text else {
            let mut loss = identity;
            loss.insert("lostAt".into(), Value::String("artifact_validation".into()));
            loss.insert("reason".into(), Value::String("span_mismatch".into()));
            losses.push(Value::Object(loss));
            continue;
        };
        let actual_span_hash = sha256_hex(span_text.as_bytes());
        if expected_span_hash != Some(actual_span_hash.as_str()) {
            let mut loss = identity;
            loss.insert("lostAt".into(), Value::String("artifact_validation".into()));
            loss.insert("reason".into(), Value::String("span_mismatch".into()));
            losses.push(Value::Object(loss));
            continue;
        }
        let is_event = row.get("evidence").and_then(Value::as_str) == Some("event_receipt");
        let section = if is_event {
            None
        } else {
            scan_text_sections(&span_text).into_iter().next()
        };
        if !is_event && section.as_ref().is_none_or(|s| s.id.as_str() != row_id) {
            let mut loss = identity;
            loss.insert("reason".into(), Value::String("section_mismatch".into()));
            losses.push(Value::Object(loss));
            continue;
        }
        let digest = if is_event {
            actual_span_hash[..16].to_string()
        } else {
            section.unwrap().content_hash
        };
        let mut origin = identity;
        origin.insert("hash".into(), Value::String(digest.clone()));
        if let Some(loc) = location {
            for (k, v) in loc {
                origin.insert(k.clone(), v.clone());
            }
        }
        origin.insert(
            "evidence".into(),
            Value::String("transformation_lineage".into()),
        );
        origin.insert(
            "sourceEvidence".into(),
            row.get("evidence").cloned().unwrap_or(Value::Null),
        );
        origin.insert(
            "sourceHash".into(),
            row.get("hash").cloned().unwrap_or(Value::Null),
        );
        origin.insert(
            "changedAt".into(),
            row.get("changedAt").cloned().unwrap_or(Value::Null),
        );
        let matches_receipt = match row.get("receiptHash").and_then(Value::as_str) {
            Some(rh) if !rh.is_empty() => Value::Bool(digest == rh),
            _ => Value::Null,
        };
        origin.insert("matchesReceipt".into(), matches_receipt);
        origins.push(Value::Object(origin));
    }

    let cache_obs = if wire {
        lineage_cache_observation(&json!({ "document": document, "trace": trace }))
    } else {
        json!({ "status": "unbound" })
    };

    Ok(json!({
        "origins": origins,
        "report": {
            "status": status,
            "stage": trace_obj.get("stage").cloned().unwrap_or(Value::Null),
            "losses": losses,
        },
        "cache_observation": cache_obs,
    }))
}

// ── Registry Validation & Lookup (`registry.py`) ────────────────────────────

fn is_lower_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_lowercase() {
        return false;
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

pub fn validate_presentations_and_lookup(payload: &Value) -> Result<Value, RpcError> {
    if let Some(block_id) = payload.get("lookup_block_id").and_then(Value::as_str) {
        return Ok(match lookup_block_spec(block_id) {
            Some(spec) => json!({ "found": true, "registry_id": spec.id }),
            None => json!({ "found": false, "registry_id": null }),
        });
    }
    let specs = all_specs(
        payload
            .get("working_facts_max_tokens")
            .and_then(Value::as_i64),
    );
    let mut presentations = Map::new();
    for spec in &specs {
        if let Some(pres) = &spec.presentation {
            if !NOTE_TONES.contains(&pres.tone) {
                return Err(RpcError::value(format!(
                    "{}: presentation tone '{}' not in ('ok', 'warn', 'err', 'info')",
                    spec.id, pres.tone
                )));
            }
            if !pres.label_key.starts_with("systemNote.reason") {
                return Err(RpcError::value(format!(
                    "{}: presentation label_key '{}' must be a systemNote.reason* i18n key",
                    spec.id, pres.label_key
                )));
            }
            if !is_lower_identifier(pres.glyph) {
                return Err(RpcError::value(format!(
                    "{}: presentation glyph '{}' must name a shared frontend icon",
                    spec.id, pres.glyph
                )));
            }
            presentations.insert(
                spec.id.to_string(),
                json!({
                    "label_key": pres.label_key,
                    "tone": pres.tone,
                    "fallback": pres.fallback,
                    "glyph": pres.glyph,
                }),
            );
        }
    }
    let sp = &SESSION_CONTEXT_PRESENTATION;
    presentations.insert(
        "session_context_committed".into(),
        json!({
            "label_key": sp.label_key,
            "tone": sp.tone,
            "fallback": sp.fallback,
            "glyph": sp.glyph,
        }),
    );
    Ok(json!({
        "valid": true,
        "presentations": Value::Object(presentations),
    }))
}

// ── Working Facts & Turn Requirements (`working_facts.py`, `turn_requirements.py`) ─

const WORKING_FACTS_MEANING: &str = "Source-bound observations and owner assessments, not automatic truth or execution authorization. Use the latest version of each fact. Stale/unavailable records require fresh evidence; derived records need review.";
const WORKING_FACTS_UNAVAILABLE_TEXT: &str = "Working facts are currently unavailable. Prior fact source bindings have not been revalidated; do not treat old assessments as current evidence. Retry read_working_facts.";
const TURN_REQUIREMENTS_MEANING: &str = "Current owner requirements for the originating task. Fulfill the declared scope. For delegated work, apply relevant requirements within your assignment; report conflicts to the coordinator. Saving requirements or completing execution is not owner acceptance. The answer is always included; file IDs identify explicitly declared versions. Only the owner records review decisions. This snapshot grants no additional tool permissions.";

pub fn plan_working_facts_text(payload: &Value) -> Value {
    if payload
        .get("unavailable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({
            "content": WORKING_FACTS_UNAVAILABLE_TEXT,
            "reason": "",
            "provenance": { "availability": "unknown" },
        });
    }
    let empty_map = Map::new();
    let view = payload
        .get("view")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let facts_in = view
        .get("facts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let revision = view.get("revision").cloned().unwrap_or(json!(0));

    let mut rows: Vec<(f64, String, Value)> = Vec::with_capacity(facts_in.len());
    for fact_v in facts_in {
        let Some(fact) = fact_v.as_object() else {
            continue;
        };
        let updated_at = fact.get("updatedAt").and_then(Value::as_f64).unwrap_or(0.0);
        let id_str = fact
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut candidate = Map::new();
        for key in ["id", "revision", "text", "kind", "status", "reasons"] {
            if let Some(v) = fact.get(key) {
                candidate.insert(key.into(), v.clone());
            }
        }
        let sources: Vec<Value> = fact
            .get("sources")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .map(|src| {
                        let mut filtered = Map::new();
                        for (k, v) in src {
                            if k != "quote" {
                                filtered.insert(k.clone(), v.clone());
                            }
                        }
                        Value::Object(filtered)
                    })
                    .collect()
            })
            .unwrap_or_default();
        candidate.insert("sources".into(), Value::Array(sources));
        rows.push((updated_at, id_str, Value::Object(candidate)));
    }
    rows.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });

    let candidates: Vec<Value> = rows.into_iter().map(|(_, _, v)| v).collect();
    let candidate_jsons: Vec<String> = candidates
        .iter()
        .map(|c| py_json_dumps(c, true, false, true))
        .collect();
    let base_obj = json!({
        "meaning": WORKING_FACTS_MEANING,
        "revision": revision,
        "facts": [],
        "omitted": facts_in.len(),
    });
    let base_json = py_json_dumps(&base_obj, true, false, true);

    // If caller provides selected_count (or budget + token_costs), encode the exact final JSON.
    if let Some(selected_count) = payload.get("selected_count").and_then(Value::as_u64) {
        let take = (selected_count as usize).min(candidates.len());
        let selected: Vec<Value> = candidates[..take].to_vec();
        let deps: Vec<Value> = selected
            .iter()
            .filter_map(Value::as_object)
            .map(|r| {
                json!({
                    "id": r.get("id").cloned().unwrap_or(Value::Null),
                    "revision": r.get("revision").cloned().unwrap_or(Value::Null),
                    "status": r.get("status").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        let final_obj = json!({
            "meaning": WORKING_FACTS_MEANING,
            "revision": revision,
            "facts": selected,
            "omitted": facts_in.len().saturating_sub(take),
        });
        let encoded = py_json_dumps(&final_obj, true, false, true);
        return json!({
            "content": encoded,
            "dependencies": deps,
        });
    }

    json!({
        "meaning": WORKING_FACTS_MEANING,
        "revision": revision,
        "total_facts": facts_in.len(),
        "base_json": base_json,
        "candidates": candidates,
        "candidate_jsons": candidate_jsons,
    })
}

pub fn plan_turn_requirements(payload: &Value) -> Value {
    let view = payload.get("view").and_then(Value::as_object);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
    let attempt_id = payload
        .get("attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let rev = view
        .and_then(|v| v.get("requirementsRevision").and_then(Value::as_i64))
        .unwrap_or(0);
    let configured = view.is_some() && rev > 0;
    let content = if configured {
        let mut obj = Map::new();
        obj.insert(
            "meaning".into(),
            Value::String(TURN_REQUIREMENTS_MEANING.into()),
        );
        if let Some(v) = view {
            for (k, val) in v {
                obj.insert(k.clone(), val.clone());
            }
        }
        py_json_dumps(&Value::Object(obj), true, false, true)
    } else {
        String::new()
    };

    json!({
        "configured": configured,
        "content": content,
        "reason": if configured { "" } else { "not_applicable" },
        "provenance": {
            "conversationId": conv_id,
            "turnId": turn_id,
            "attemptId": attempt_id,
            "requirementsRevision": rev,
        },
        "recovery_handle": format!("turn-requirements:{turn_id}"),
    })
}

// ── Injection Rollback Cleanup (`injections.py`) ────────────────────────────

pub fn plan_injection_cleanup(payload: &Value) -> Value {
    let note_count = payload
        .get("note_count")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let mut restored_notes: Option<Vec<Value>> = None;
    if let Some(notes) = payload.get("notes_after").and_then(Value::as_array) {
        restored_notes = Some(notes.iter().take(note_count).cloned().collect());
    }
    let pop_message = payload
        .get("message_is_tail")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut task_patches = Map::new();
    let mut task_pops: Vec<&str> = Vec::new();
    if let Some(prev) = payload.get("previous").and_then(Value::as_object) {
        for key in [
            "_injectedNotes",
            "_contextManifest",
            "_contextManifestDropped",
        ] {
            match prev.get(key) {
                Some(v) if !v.is_null() => {
                    task_patches.insert(key.into(), v.clone());
                }
                _ => {
                    if payload
                        .get("missing_keys")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some(key)))
                    {
                        task_pops.push(key);
                    } else if let Some(v) = prev.get(key) {
                        task_patches.insert(key.into(), v.clone());
                    }
                }
            }
        }
    }
    json!({
        "pop_tail_message": pop_message,
        "restored_notes": restored_notes,
        "task_patches": Value::Object(task_patches),
        "task_pops": task_pops,
    })
}

pub fn dispatch_providers_assembly(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "context.eval_provider_capabilities" => Ok(eval_provider_capabilities(payload)),
        "context.assemble_provider_blocks" => assemble_provider_blocks(payload),
        "context.collect_deferred_capabilities" => Ok(collect_deferred_capabilities(payload)),
        "context.extract_disclosed_tool_names" => Ok(extract_disclosed_tool_names(payload)),
        "context.format_owner_devices_env" => Ok(Value::String(format_owner_devices_env(payload))),
        "context.format_programmatic_inputs" => Ok(format_programmatic_inputs(payload)),
        "context.tail_transition" => Ok(tail_transition(payload)),
        "context.resolve_context_policy" => Ok(resolve_context_policy(payload)),
        "context.plan_context_notes" => Ok(plan_context_notes(payload)),
        "context.render_commit_and_finish" => Ok(render_commit_and_finish(payload)),
        "context.checklist_reconcile" => Ok(checklist_reconcile(payload)),
        "context.allowance_commit_plan" => Ok(allowance_commit_plan(payload)),
        "context.allowance_rerender_block" => Ok(allowance_rerender_block(payload)),
        "context.allowance_forecast_decision" => Ok(allowance_forecast_decision(payload)),
        "context.inspect_lineage" => inspect_lineage(payload),
        "context.validate_presentations_and_lookup" => validate_presentations_and_lookup(payload),
        "context.plan_working_facts_text" => Ok(plan_working_facts_text(payload)),
        "context.plan_turn_requirements" => Ok(plan_turn_requirements(payload)),
        "context.plan_injection_cleanup" => Ok(plan_injection_cleanup(payload)),
        _ => Err(RpcError::value(format!(
            "unknown context providers_assembly op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_capabilities_and_assemble_blocks() {
        let caps = eval_provider_capabilities(&json!({
            "has_real_tools": true,
            "tool_names": ["spawn_agents", "execute", "search_tools"],
            "delegate_mode_active": false,
            "programmatic_mode": "auto",
            "programmatic_tier": "program",
            "user_id": 7,
            "task_profile_scope": "7",
            "profile_status": "ok",
        }));
        assert_eq!(caps["profile_scope"], json!("7"));
        assert_eq!(caps["profile_absence_reason"], json!("profile_empty"));
        assert_eq!(caps["programmatic_capability_available"], json!(true));
        assert_eq!(caps["tool_search_guidance_available"], json!(true));
        assert!(caps["swarm_guidance"]
            .as_str()
            .unwrap()
            .contains("<parallel_execution>"));
        assert!(caps["programmatic_guidance"]
            .as_str()
            .unwrap()
            .contains("<programmatic_execution>"));

        let assembled = assemble_provider_blocks(&json!({
            "statuses": {
                "static": "ok", "project_rules": "timeout", "profile": "ok",
                "memory": "ok", "skills": "ok", "vault": "ok", "swarm": "ok", "project": "ok"
            },
            "elapsed_ms": 123.45,
            "static_text": "hello",
            "has_real_tools": true,
            "memory_enabled": false,
            "project_enabled": true,
            "project_path": "/repo",
            "current_date": "Current date: 2026-12-02",
        }))
        .unwrap();
        assert_eq!(assembled["prompt_status"], json!("applied"));
        assert_eq!(
            assembled["reasons"]["rules_reason"],
            json!("provider_unavailable")
        );
        assert!(assembled["degraded_log"]
            .as_str()
            .unwrap()
            .contains("project_rules=timeout"));
    }

    #[test]
    fn tail_transition_and_deferred_caps() {
        let t1 = tail_transition(&json!({
            "store": {},
            "scope": "s1",
            "key": "project_path",
            "current": "/a",
        }));
        assert_eq!(t1["changed"], json!(false));
        let t2 = tail_transition(&json!({
            "store": t1["store"],
            "scope": "s1",
            "key": "project_path",
            "current": "/b",
        }));
        assert_eq!(t2["changed"], json!(true));
        assert_eq!(t2["previous"], json!("/a"));

        let dc = collect_deferred_capabilities(&json!({
            "has_real_tools": true,
            "tool_names": ["execute", "search_tools", "read_file"],
            "executable_tool_catalog": [
                {"function": {"name": "read_file"}},
                {"function": {"name": "mcp__github__list"}},
                {"function": {"name": "paper_search"}},
                {"function": {"name": "execute"}},
            ],
            "namespace_by_name": {"paper_search": "paper"},
        }));
        assert_eq!(dc["deferred_names"], json!(["paper_search"]));
        assert_eq!(dc["gateway"], json!("execute"));
    }

    #[test]
    fn context_policy_notes_and_turn_requirements() {
        let pol = resolve_context_policy(&json!({
            "config": {"systemPromptBlocks": {"disabled": ["environment"]}, "grantedToolPermissions": "net"},
            "is_child": true,
            "active_round_num": 3,
        }));
        assert_eq!(pol["round_num"], json!(3));
        assert!(pol["effective_disabled_blocks"]
            .as_array()
            .unwrap()
            .contains(&json!("skills_index")));
        assert!(pol["effective_disabled_blocks"]
            .as_array()
            .unwrap()
            .contains(&json!("environment")));

        let tr = plan_turn_requirements(&json!({
            "view": {"requirementsRevision": 2, "items": []},
            "conv_id": "c1",
            "turn_id": "t1",
            "attempt_id": "a1",
        }));
        assert_eq!(tr["configured"], json!(true));
        assert_eq!(tr["recovery_handle"], json!("turn-requirements:t1"));
        assert!(tr["content"]
            .as_str()
            .unwrap()
            .contains("\"requirementsRevision\":2"));
    }

    #[test]
    fn inspect_lineage_validates_schema_and_span() {
        let span = "<!-- tofu-context:environment:start -->\n<system-reminder>\n[Context authority: workflow; source: env]\nhi\n</system-reminder>\n<!-- tofu-context:environment:end -->";
        let sh = sha256_hex(span.as_bytes());
        let doc = json!({
            "request": { "messages": [{ "role": "user", "content": span }] },
            "evidence": {
                "contextLineage": {
                    "version": 1,
                    "stage": "canonical",
                    "sources": [{
                        "id": "environment",
                        "hash": "0123456789abcdef",
                        "evidence": "managed_carrier",
                        "input": {"region": "messages", "message": 0, "part": 0, "start": 0, "end": span.chars().count()},
                        "output": {"region": "messages", "message": 0, "part": 0, "start": 0, "end": span.chars().count()},
                        "spanHash": sh,
                        "status": "located"
                    }]
                }
            }
        });
        let req = inspect_lineage(&json!({"mode": "request_document", "document": doc})).unwrap();
        let res = inspect_lineage(&json!({
            "document": doc,
            "request": req,
            "wire": false,
        }))
        .unwrap();
        assert_eq!(res["report"]["status"], json!("verified_positions"));
        assert_eq!(res["origins"].as_array().unwrap().len(), 1);
        assert_eq!(res["origins"][0]["id"], json!("environment"));
    }

    #[test]
    fn allowance_forecast_and_working_facts() {
        let f = allowance_forecast_decision(&json!({
            "snapshot": {"tokens_remaining": 1000, "tokens_available": 1000, "tokens_observed": 500, "tokens_reserved": 0, "token_bounded": true, "usage_known": true},
            "pending_level": 0,
            "measured_tokens": 900,
            "round_num": 2,
            "initial_seconds": null,
        }));
        assert_eq!(f["should_rerender"], json!(true));
        assert_eq!(f["forecast_level"], json!(3));

        let wf = plan_working_facts_text(&json!({
            "view": {
                "revision": 4,
                "facts": [
                    {"id": "f1", "revision": 1, "text": "old", "kind": "obs", "status": "ok", "reasons": [], "updatedAt": 10, "sources": [{"id": "s1", "quote": "drop"}]},
                    {"id": "f2", "revision": 2, "text": "new", "kind": "obs", "status": "ok", "reasons": [], "updatedAt": 20, "sources": []},
                ]
            },
            "selected_count": 1,
        }));
        assert_eq!(
            wf["dependencies"],
            json!([{"id": "f2", "revision": 2, "status": "ok"}])
        );
        assert!(wf["content"].as_str().unwrap().contains("\"omitted\":1"));
    }
}
