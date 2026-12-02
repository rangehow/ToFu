//! Pure-Rust policy, interaction modes, delegation, approval adjudication,
//! message semantics, tool orchestration policy, autopilot state, user-action
//! guard messaging, and execution profile logic.
//!
//! Direct port of:
//! - `lib/tasks_pkg/plan_mode.py`
//! - `lib/tasks_pkg/delegate_mode.py`
//! - `lib/tasks_pkg/coordinator_policy.py` (pure policy/surface planning)
//! - `lib/tasks_pkg/approval_delegate.py` (schema, registration, verdict parser, prompt)
//! - `lib/tasks_pkg/message_semantics.py`
//! - `lib/tasks_pkg/tool_orchestration_policy.py`
//! - `lib/tasks_pkg/autopilot_state.py` (pure objective & VU progress budget logic)
//! - `lib/tasks_pkg/user_action_guard.py` (bilingual envelope shaping)
//! - `lib/tasks_pkg/execution_profile.py`

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};

const VALID_INITIATORS: &[&str] = &[
    "human",
    "autopilot",
    "proactive",
    "timer",
    "brain",
    "peer",
    "operator",
    "swarm",
    "channel",
];

const SOURCE_FIELDS: &[&str] = &[
    "_turnId",
    "_sourceActor",
    "_initiator",
    "_isMeta",
    "_contextComposer",
    "_isVuDirective",
    "_isVirtualUser",
    "_isInboxInject",
    "_containsHumanSteer",
];

pub const PLAN_MODE_EXTRA_BAN: &[&str] = &[
    "todo_write",
    "spawn_agents",
    "store_artifact",
    "schedule_create",
    "schedule_manage",
    "timer_create",
    "timer_manage",
    "generate_image",
    "produce_video",
    "produce_report",
    "produce_research",
    "produce_slides",
    "edit_slides",
    "integration_checkpoint",
    "integration_submit",
    "desktop_gui_action",
];

pub const DELEGATE_ROOT_TOOLS: &[&str] = &[
    "spawn_agents",
    "get_agent_result",
    "send_agent_message",
    "get_agent_messages",
    "manage_agents",
    "list_agents",
    "poll",
    "kill",
    "store_artifact",
    "read_artifact",
    "list_artifacts",
    "search_skills",
    "load_skill",
    "read_skill_resource",
    "search_memories",
    "create_memory",
    "update_memory",
    "delete_memory",
    "merge_memories",
    "read_tool_artifact",
    "search_tool_artifact",
    "ask_human",
    "todo_write",
    "search_tools",
    "execute",
    "execute_tools",
];

pub const COORDINATOR_TOOLS: &[&str] = &[
    "get_conversation_status",
    "control_conversation",
    "ask_human",
    "todo_write",
    "list_conversations",
    "get_conversation",
    "create_conversation",
    "dispatch_project_assignment",
    "get_project_assignment",
    "report_to_user",
    "delegate_project_work",
    "poll",
    "review_project_work",
    "get_project_workers",
    "cancel_project_work",
    "finish_project_request",
    "update_task_progress",
    "send_project_message",
    "get_project_messages",
    "consider_project_message",
    "list_project_leads",
    "await_device",
    "schedule_create",
    "schedule_list",
    "schedule_manage",
    "read_tool_artifact",
    "search_tool_artifact",
    "search_tools",
    "execute",
    "execute_tools",
    "search_memories",
    "create_memory",
    "restart_server",
    "repair_project",
    "channel_send",
];

pub const COORDINATOR_DIRECT_TOOLS: &[&str] = &[
    "poll",
    "delegate_project_work",
    "send_project_message",
    "review_project_work",
    "get_conversation",
    "read_tool_artifact",
    "search_tool_artifact",
    "update_task_progress",
    "get_project_workers",
    "consider_project_message",
    "cancel_project_work",
    "report_to_user",
    "get_conversation_status",
    "get_project_assignment",
    "get_project_messages",
    "todo_write",
    "list_conversations",
    "ask_human",
    "finish_project_request",
    "control_conversation",
    "list_project_leads",
    "search_memories",
];

const POLICY_MAX_CHARS: usize = 4_000;
const TOOLS_MAX_ITEMS: usize = 32;
const TOOL_NAME_MAX_CHARS: usize = 128;
const DEFAULT_TIMEOUT_SECONDS: i64 = 30;
const MAX_TIMEOUT_SECONDS: i64 = 120;
const MIN_TIMEOUT_SECONDS: i64 = 5;
const REASON_MAX_CHARS: usize = 500;
const ARGS_PREVIEW_CHARS: usize = 6_000;

const VU_HISTORY_CAP: usize = 6;
const PROGRESS_LEDGER_CAP: usize = 8;

fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_u64().map(|u| u != 0))
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn val_str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => value_to_py_str(other),
    }
}

fn tool_schema_name(tool: &Value) -> String {
    let Some(obj) = tool.as_object() else {
        return String::new();
    };
    if let Some(fn_obj) = obj.get("function").and_then(Value::as_object) {
        if let Some(name) = fn_obj.get("name").and_then(Value::as_str) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    obj.get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn string_set(val: Option<&Value>) -> HashSet<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ═══════════════════════════════════════════════════════════════════════════════
//  1. message_semantics.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn resolve_initiator(message: &Value) -> String {
    let Some(obj) = message.as_object() else {
        return "human".to_string();
    };
    match obj.get("_initiator") {
        None | Some(Value::Null) => {
            let Some(origin) = obj.get("origin") else {
                return "human".to_string();
            };
            if origin.is_null() {
                return "human".to_string();
            }
            let init = origin
                .as_object()
                .and_then(|o| o.get("initiator"))
                .and_then(Value::as_str);
            match init {
                Some(s) if VALID_INITIATORS.contains(&s) => s.to_string(),
                _ => "unknown".to_string(),
            }
        }
        Some(Value::String(s)) if s == "unknown" => "unknown".to_string(),
        Some(Value::String(s)) if VALID_INITIATORS.contains(&s.as_str()) => s.clone(),
        _ => "unknown".to_string(),
    }
}

pub fn is_request_message(message: &Value) -> bool {
    let Some(obj) = message.as_object() else {
        return false;
    };
    if obj.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    for &key in &[
        "_isMeta",
        "_contextComposer",
        "_isVuDirective",
        "_isVirtualUser",
    ] {
        if is_truthy(obj.get(key)) {
            return false;
        }
    }
    if is_truthy(obj.get("_containsHumanSteer")) {
        return true;
    }
    if is_truthy(obj.get("_isInboxInject")) {
        return false;
    }
    let actor = match obj.get("_sourceActor") {
        None => Some("human"),
        Some(v) => v.as_str(),
    };
    if !matches!(actor, Some("human" | "operator")) {
        return false;
    }
    if is_truthy(obj.get("_turnId")) {
        return true;
    }
    matches!(resolve_initiator(message).as_str(), "human" | "operator")
}

pub fn is_human_message(message: &Value) -> bool {
    if !is_request_message(message) {
        return false;
    }
    if is_truthy(message.get("_containsHumanSteer")) {
        return true;
    }
    matches!(resolve_initiator(message).as_str(), "human" | "operator")
}

pub fn preserve_source(source: &Value, target: &Value) -> Value {
    let mut out = target.as_object().cloned().unwrap_or_default();
    if let Some(src) = source.as_object() {
        for &key in SOURCE_FIELDS {
            if let Some(val) = src.get(key) {
                out.insert(key.to_string(), val.clone());
            }
        }
    }
    if !out.contains_key("_initiator") {
        let initiator = resolve_initiator(source);
        if initiator != "human" {
            out.insert("_initiator".to_string(), Value::String(initiator));
        }
    }
    Value::Object(out)
}

pub fn same_source_boundary(left: &Value, right: &Value) -> bool {
    if is_truthy(left.get("_turnId")) || is_truthy(right.get("_turnId")) {
        return false;
    }
    SOURCE_FIELDS
        .iter()
        .all(|&key| left.get(key).unwrap_or(&Value::Null) == right.get(key).unwrap_or(&Value::Null))
}

pub fn count_messages(messages: &[Value]) -> Value {
    let mut model = 0i64;
    let mut human = 0i64;
    let mut results = 0i64;
    let mut batches = 0i64;
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        model += 1;
        if is_human_message(msg) {
            human += 1;
        }
        let role = obj.get("role").and_then(Value::as_str);
        if role == Some("tool") {
            results += 1;
        }
        if role == Some("assistant") && is_truthy(obj.get("tool_calls")) {
            batches += 1;
        }
    }
    json!({
        "model_messages": model,
        "human_messages": human,
        "tool_results": results,
        "tool_batches": batches,
    })
}

pub fn has_nested_model_media(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if let Some(t) = map.get("type").and_then(Value::as_str) {
                if matches!(
                    t,
                    "image"
                        | "image_url"
                        | "input_image"
                        | "document"
                        | "input_file"
                        | "file"
                        | "input_audio"
                        | "audio"
                ) {
                    return true;
                }
            }
            map.values().any(has_nested_model_media)
        }
        Value::Array(arr) => arr.iter().any(has_nested_model_media),
        _ => false,
    }
}

pub fn has_model_media(message: &Value) -> bool {
    let Some(obj) = message.as_object() else {
        return false;
    };
    if is_truthy(obj.get("_modelImageSources")) || is_truthy(obj.get("attachments")) {
        return true;
    }
    if let Some(content) = obj.get("content") {
        match content {
            Value::Null | Value::String(_) => {}
            Value::Array(blocks) => {
                let non_text = blocks.iter().any(|b| {
                    !matches!(
                        b.as_object()
                            .and_then(|m| m.get("type"))
                            .and_then(Value::as_str),
                        Some("text" | "input_text" | "output_text")
                    )
                });
                if non_text {
                    return true;
                }
            }
            _ => return true,
        }
    }
    for &key in &["_responses_items", "_anthropic_content_blocks"] {
        if let Some(v) = obj.get(key) {
            if has_nested_model_media(v) {
                return true;
            }
        }
    }
    false
}

// ═══════════════════════════════════════════════════════════════════════════════
//  2. plan_mode.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn plan_mode_enabled(cfg: Option<&Value>) -> bool {
    cfg.and_then(Value::as_object)
        .and_then(|m| m.get("planMode"))
        == Some(&Value::Bool(true))
}

fn runtime_flow_selected(map: &Map<String, Value>) -> bool {
    if let Some(s) = map.get("activeFlow").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            return true;
        }
    }
    ["flowDefinition", "flowBuiltin", "flowId"]
        .iter()
        .any(|&k| is_truthy(map.get(k)))
}

pub fn normalize_interaction_mode_runtime_config(cfg: Option<&Value>) -> Map<String, Value> {
    let mut result = cfg.and_then(Value::as_object).cloned().unwrap_or_default();
    result.remove("endpointMode");
    result.remove("endpointEnabled");
    if result.get("planMode") == Some(&Value::Bool(true)) {
        result.insert("humanGuidanceEnabled".to_string(), Value::Bool(true));
        result.insert("autopilot".to_string(), Value::Bool(false));
        result.insert("imageGenMode".to_string(), Value::Bool(false));
        result.insert("activeFlow".to_string(), Value::String(String::new()));
        result.insert("autopilotEnabled".to_string(), Value::Bool(false));
        result.insert("delegateMode".to_string(), Value::Bool(false));
        result.remove("flowDefinition");
        result.remove("flowBuiltin");
        result.remove("flowId");
        return result;
    }
    if runtime_flow_selected(&result) {
        result.insert("autopilot".to_string(), Value::Bool(false));
        result.insert("autopilotEnabled".to_string(), Value::Bool(false));
        result.insert("imageGenMode".to_string(), Value::Bool(false));
        result.insert("delegateMode".to_string(), Value::Bool(false));
    } else if result.get("autopilot") == Some(&Value::Bool(true))
        || result.get("autopilotEnabled") == Some(&Value::Bool(true))
    {
        result.insert("imageGenMode".to_string(), Value::Bool(false));
        result.insert("delegateMode".to_string(), Value::Bool(false));
    } else if result.get("delegateMode") == Some(&Value::Bool(true)) {
        result.insert("imageGenMode".to_string(), Value::Bool(false));
    }
    result
}

pub fn interaction_mode_generated_turn_identity(
    cfg: Option<&Value>,
) -> (&'static str, &'static str) {
    let normalized = normalize_interaction_mode_runtime_config(cfg);
    if normalized.get("planMode") == Some(&Value::Bool(true)) {
        return ("planner", "plan");
    }
    if runtime_flow_selected(&normalized) {
        return ("assistant", "flow_node");
    }
    ("assistant", "reply")
}

pub fn normalize_interaction_mode_conversation_settings(
    settings: Option<&Value>,
) -> Map<String, Value> {
    let mut result = settings
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    result.remove("endpointEnabled");
    if result.get("planMode") == Some(&Value::Bool(true)) {
        result.insert("humanGuidanceEnabled".to_string(), Value::Bool(true));
        result.insert("autopilotEnabled".to_string(), Value::Bool(false));
        result.insert("imageGenMode".to_string(), Value::Bool(false));
        result.insert("activeFlow".to_string(), Value::String(String::new()));
        result.insert("delegateMode".to_string(), Value::Bool(false));
        return result;
    }
    if result
        .get("activeFlow")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        result.insert("autopilotEnabled".to_string(), Value::Bool(false));
        result.insert("imageGenMode".to_string(), Value::Bool(false));
        result.insert("delegateMode".to_string(), Value::Bool(false));
    } else if result.get("autopilotEnabled") == Some(&Value::Bool(true)) {
        result.insert("imageGenMode".to_string(), Value::Bool(false));
        result.insert("delegateMode".to_string(), Value::Bool(false));
    } else if result.get("delegateMode") == Some(&Value::Bool(true)) {
        result.insert("imageGenMode".to_string(), Value::Bool(false));
    }
    result
}

pub fn plan_mode_banned_names(write_tools: &HashSet<String>) -> BTreeSet<String> {
    let mut banned: BTreeSet<String> = write_tools.iter().cloned().collect();
    for &name in PLAN_MODE_EXTRA_BAN {
        banned.insert(name.to_string());
    }
    banned
}

pub fn plan_mode_call_allowed(
    fn_name: &str,
    fn_args: &Value,
    write_tools: &HashSet<String>,
    known_tools: &HashSet<String>,
) -> bool {
    if fn_name.is_empty() || fn_name.starts_with("custom__") {
        return false;
    }
    let args = fn_args.as_object();
    if fn_name == "desktop_clipboard" {
        return args.and_then(|m| m.get("action")).and_then(Value::as_str) == Some("read");
    }
    if fn_name == "desktop_system_info" {
        return matches!(
            args.and_then(|m| m.get("type")).and_then(Value::as_str),
            Some("overview" | "processes")
        );
    }
    let banned = plan_mode_banned_names(write_tools);
    if banned.contains(fn_name) {
        return false;
    }
    known_tools.contains(fn_name)
}

fn readonly_variant(schema: &Value, name: &str) -> Option<Value> {
    if name == "desktop_gui_action" {
        return None;
    }
    if name != "desktop_clipboard" && name != "desktop_system_info" {
        return Some(schema.clone());
    }
    let mut cloned = schema.as_object()?.clone();
    let func = cloned.get_mut("function")?.as_object_mut()?;
    let params = func.get_mut("parameters")?.as_object_mut()?;
    let props = params.get_mut("properties")?.as_object_mut()?;
    let discriminator = if name == "desktop_clipboard" {
        "action"
    } else {
        "type"
    };
    let field = props.get_mut(discriminator)?.as_object_mut()?;
    let enum_vals = if name == "desktop_clipboard" {
        json!(["read"])
    } else {
        json!(["overview", "processes"])
    };
    field.insert("enum".to_string(), enum_vals);
    Some(Value::Object(cloned))
}

pub fn plan_mode_filter_tool_schemas(
    tools: &[Value],
    write_tools: &HashSet<String>,
    known_tools: &HashSet<String>,
) -> Value {
    let banned = plan_mode_banned_names(write_tools);
    let mut kept: Vec<Value> = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    for raw in tools {
        if !raw.is_object() {
            continue;
        }
        let name = tool_schema_name(raw);
        if name.is_empty()
            || name.starts_with("custom__")
            || !known_tools.contains(&name)
            || banned.contains(&name)
        {
            if !name.is_empty() {
                dropped.push(name);
            }
            continue;
        }
        match readonly_variant(raw, &name) {
            Some(restricted) => kept.push(restricted),
            None => dropped.push(name),
        }
    }
    json!({"kept": kept, "dropped": dropped})
}

pub fn plan_mode_rejection(fn_name: &str) -> String {
    format!(
        "Tool call rejected: {fn_name} is not proven read-only and is not \
available in Plan mode. Plan mode is read-only: explore with read/search \
tools, ask the user questions, and finish with exactly one \
<proposed_plan> block. The user explicitly accepts the plan through \
one of the execution choices outside this tool call."
    )
}

pub fn plan_mode_prompt_block() -> &'static str {
    "<plan_mode>\n\
You are in **Plan Mode**. It ends ONLY when the user explicitly turns it off —\n\
never because your plan looks complete, and never because the user's message\n\
sounds imperative. A request to \"do it\" while Plan Mode is on is a request to\n\
PLAN the work, not to perform it.\n\
\n\
## Read-only contract\n\
Plan Mode is strictly non-mutating. Tools that write files, run commands,\n\
change settings, create memories/todos/scheduled tasks, spawn agents, drive\n\
the browser/desktop, or generate artifacts are DISABLED — calling one returns\n\
an error. You may read files, search, fetch, list, inspect, and ask the user.\n\
\n\
## Workflow\n\
1. **Explore first.** Ground yourself with read-only tools before asking\n\
   anything. Never ask a question the codebase or docs can answer.\n\
2. **Clarify intent.** Ask only about real decisions the user must make. When\n\
   a human-guidance / multiple-choice tool is available and a decision has\n\
   2-4 meaningful options, prefer presenting those options over open-ended\n\
   questions.\n\
3. **Propose.** When you have enough information, end your reply with exactly\n\
   ONE <proposed_plan> block (opening and closing tags on their own lines),\n\
   structured as: Summary → Key Changes (files/subsystems, in execution\n\
   order) → Test Plan → Assumptions & Open Questions. Do NOT ask \"should I\n\
   proceed?\" — after the plan is ready, the decision bar offers **Continue\n\
   discussing**, **Execute with current context**, and **Execute in fresh\n\
   context**. Only choosing an execution action starts work and exits Plan\n\
   Mode; completing a plan or continuing the discussion does not.\n\
\n\
## Revisions\n\
If the user asks for changes, emit a new <proposed_plan> that is a COMPLETE\n\
replacement of the previous one. If the request lacks information you cannot\n\
obtain read-only, state exactly what is missing instead of guessing.\n\
</plan_mode>"
}

// ═══════════════════════════════════════════════════════════════════════════════
//  3. delegate_mode.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn delegate_call_rejection(
    active: bool,
    name: &str,
    normalized_args: &Value,
) -> Option<String> {
    if !active {
        return None;
    }
    let root_set: HashSet<&str> = DELEGATE_ROOT_TOOLS.iter().copied().collect();
    if root_set.contains(name) && name != "execute" && name != "execute_tools" {
        return None;
    }
    if name == "execute" || name == "execute_tools" {
        if let Some(args) = normalized_args.as_object() {
            let calls = args.get("calls").and_then(Value::as_array);
            let has_program = is_truthy(args.get("program"));
            if let Some(call_list) = calls {
                if !call_list.is_empty()
                    && !has_program
                    && call_list.iter().all(|c| {
                        let Some(cn) = c
                            .as_object()
                            .and_then(|m| m.get("name"))
                            .and_then(Value::as_str)
                        else {
                            return false;
                        };
                        root_set.contains(cn)
                            && !matches!(
                                cn,
                                "execute" | "execute_tools" | "execute_program" | "search_tools"
                            )
                    })
                {
                    return None;
                }
            }
        }
    }
    Some(format!(
        "Tool call rejected: {name} is not available in Delegate mode. The root \
agent only orchestrates: launch workers with spawn_agents (they hold the \
full tool authority), wait with poll on their ids, and answer from their \
results. Put this work in a worker objective instead."
    ))
}

pub fn narrow_delegate_surface_plan(
    catalog: &[Value],
    tool_list: &[Value],
    by_name_maps: &Map<String, Value>,
    task_fallback_maps: &Map<String, Value>,
    frontend_selected: &[String],
) -> Value {
    let root_set: HashSet<&str> = DELEGATE_ROOT_TOOLS.iter().copied().collect();
    let names: HashSet<String> = catalog.iter().map(tool_schema_name).collect();
    if !names.contains("spawn_agents") {
        return json!({"applicable": false});
    }
    let allowed: BTreeSet<String> = names
        .iter()
        .filter(|n| root_set.contains(n.as_str()))
        .cloned()
        .collect();
    let admitted: Vec<Value> = catalog
        .iter()
        .filter(|t| allowed.contains(&tool_schema_name(t)))
        .cloned()
        .collect();
    let mut narrowed_maps: Map<String, Value> = Map::new();
    for (k, v) in by_name_maps {
        if let Some(m) = v.as_object() {
            let mut filtered = Map::new();
            for (name, entry) in m {
                if allowed.contains(name) {
                    filtered.insert(name.clone(), entry.clone());
                }
            }
            narrowed_maps.insert(k.clone(), Value::Object(filtered));
        }
    }
    for &key in &[
        "_toolContractDocumentsByName",
        "_executableToolNamespaceByName",
        "_toolScriptSafeByName",
        "_executableToolSearchTextByName",
        "_toolNamespaceByName",
    ] {
        if !narrowed_maps.contains_key(key) {
            let mut filtered = Map::new();
            if let Some(m) = task_fallback_maps.get(key).and_then(Value::as_object) {
                for (name, entry) in m {
                    if allowed.contains(name) {
                        filtered.insert(name.clone(), entry.clone());
                    }
                }
            }
            narrowed_maps.insert(key.to_string(), Value::Object(filtered));
        }
    }
    let mut discovery_policy = Map::new();
    for name in &allowed {
        discovery_policy.insert(name.clone(), Value::String("eager".to_string()));
    }
    let frontend: Vec<String> = {
        let mut s: BTreeSet<String> = frontend_selected
            .iter()
            .filter(|n| allowed.contains(n.as_str()))
            .cloned()
            .collect();
        s.drain_last_or_collect()
    };
    let visible: Vec<Value> = tool_list
        .iter()
        .filter(|t| allowed.contains(&tool_schema_name(t)))
        .cloned()
        .collect();
    let required_direct: Vec<String> = allowed.iter().cloned().collect();
    json!({
        "applicable": true,
        "admitted": admitted,
        "visible": visible,
        "narrowed_maps": Value::Object(narrowed_maps),
        "required_direct": required_direct,
        "discovery_policy": Value::Object(discovery_policy),
        "frontend_selected": frontend,
    })
}

trait BTreeSetExt {
    fn drain_last_or_collect(&mut self) -> Vec<String>;
}

impl BTreeSetExt for BTreeSet<String> {
    fn drain_last_or_collect(&mut self) -> Vec<String> {
        self.iter().cloned().collect()
    }
}

pub fn delegate_mode_prompt_block() -> &'static str {
    "<delegate_mode>\n\
You are in **Delegate Mode**: you orchestrate, workers execute. You own the\n\
logic flow — understand the request, decompose it, delegate, check results,\n\
and answer. Workers launched with spawn_agents do every read, search,\n\
command, web lookup and edit. Your own tools are limited to orchestration;\n\
any other call is rejected.\n\
\n\
## Delegation contract\n\
- When a skill matches the request, load it first and reuse its templates\n\
  verbatim: a fixed procedure keeps every run comparable.\n\
- Workers never see this conversation. Give each a self-contained objective:\n\
  goal and why, exact inputs (paths, ids, URLs, constraints), what done\n\
  means, and the evidence to return.\n\
- Same-shape work uses ONE entry in `templates` plus per-agent `params`, so\n\
  every worker gets an identical prompt that differs only in its parameter\n\
  block. Never paraphrase one instruction per worker.\n\
- Ask for structured results with `output_schema` and put the evidence\n\
  inside it (file:line, commands and exit codes, URLs). Keep schemas small:\n\
  return what the next decision needs; bulky material goes to an artifact.\n\
- Launch independent work in one spawn_agents call; use depends_on only for\n\
  real prerequisites. While workers run, end your turn or wait with\n\
  poll(ids=[...]); results arrive automatically.\n\
- Verify before you report: for a surprising, high-impact or unproven\n\
  result, spawn an independent reviewer with the claim and its evidence.\n\
- Answer only from worker results. State failures, gaps and unverified\n\
  claims plainly; never fill them in yourself.\n\
</delegate_mode>"
}

// ═══════════════════════════════════════════════════════════════════════════════
//  4. coordinator_policy.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn coordinator_call_rejection_check(
    name: &str,
    normalized_args: &Value,
    ceiling: &HashSet<String>,
    ceiling_denial: &str,
) -> Option<String> {
    if ceiling.contains(name) || (name == "execute" && ceiling.contains("execute_tools")) {
        if name != "execute" && name != "execute_tools" {
            return None;
        }
        if let Some(args) = normalized_args.as_object() {
            let calls = args.get("calls").and_then(Value::as_array);
            let has_program = is_truthy(args.get("program"));
            if let Some(call_list) = calls {
                if !call_list.is_empty()
                    && !has_program
                    && call_list.iter().all(|c| {
                        let Some(cn) = c
                            .as_object()
                            .and_then(|m| m.get("name"))
                            .and_then(Value::as_str)
                        else {
                            return false;
                        };
                        !matches!(
                            cn,
                            "execute" | "execute_tools" | "execute_program" | "search_tools"
                        ) && ceiling.contains(cn)
                    })
                {
                    return None;
                }
            }
        }
    }
    if !ceiling_denial.is_empty() {
        return Some(format!("{name} is not allowed here. {ceiling_denial}"));
    }
    Some(format!(
        "Coordinator dispatch-only policy: {name} is not allowed. \
Delegate the current human request with delegate_project_work, \
wait for independent worker results with poll, \
and follow evidence with get_project_assignment \
or get_conversation. Do not execute file, shell, browser, program, \
or temporary Swarm work in the Coordinator."
    ))
}

pub fn filter_tools_by_ceiling(tools: &[Value], ceiling: &HashSet<String>) -> Vec<Value> {
    tools
        .iter()
        .filter(|tool| {
            let fn_name = tool
                .as_object()
                .and_then(|m| m.get("function"))
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str);
            fn_name.is_some_and(|n| ceiling.contains(n))
        })
        .cloned()
        .collect()
}

pub fn prepare_coordinator_surface_plan(
    catalog: &[Value],
    ceiling: &HashSet<String>,
    core_tools: Option<&HashSet<String>>,
    question_discipline: &str,
    cfg_maps: &Map<String, Value>,
    frontend_selected: &[String],
) -> Value {
    let suffix = format!("\n{question_discipline}");
    let mut admitted: Vec<Value> = Vec::new();
    let mut allowed: BTreeSet<String> = BTreeSet::new();
    for tool in catalog {
        let Some(tobj) = tool.as_object() else {
            continue;
        };
        let Some(fn_obj) = tobj.get("function").and_then(Value::as_object) else {
            continue;
        };
        let Some(name) = fn_obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !ceiling.contains(name) {
            continue;
        }
        allowed.insert(name.to_string());
        if name == "ask_human" {
            let mut cloned = tobj.clone();
            let mut fn_cloned = fn_obj.clone();
            let desc = fn_cloned
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let trimmed = desc.strip_suffix(&suffix).unwrap_or(desc);
            fn_cloned.insert(
                "description".to_string(),
                Value::String(format!("{trimmed}{suffix}")),
            );
            cloned.insert("function".to_string(), Value::Object(fn_cloned));
            admitted.push(Value::Object(cloned));
        } else {
            admitted.push(tool.clone());
        }
    }

    let mut filtered_maps = Map::new();
    for &key in &[
        "_toolContractDocumentsByName",
        "_executableToolNamespaceByName",
        "_toolScriptSafeByName",
        "_executableToolSearchTextByName",
    ] {
        let mut out = Map::new();
        if let Some(m) = cfg_maps.get(key).and_then(Value::as_object) {
            for (k, v) in m {
                if allowed.contains(k) {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        filtered_maps.insert(key.to_string(), Value::Object(out));
    }

    let frontend: Vec<String> = frontend_selected
        .iter()
        .filter(|n| allowed.contains(n.as_str()))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let required_direct: Vec<String> = match core_tools {
        Some(core) => allowed
            .iter()
            .filter(|n| core.contains(n.as_str()))
            .cloned()
            .collect(),
        None => allowed.iter().cloned().collect(),
    };

    let mut discovery_policy = Map::new();
    for name in &allowed {
        discovery_policy.insert(name.clone(), Value::String("eager".to_string()));
    }

    json!({
        "admitted": admitted,
        "filtered_maps": Value::Object(filtered_maps),
        "frontend_selected": frontend,
        "required_direct": required_direct,
        "discovery_policy": Value::Object(discovery_policy),
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  5. approval_delegate.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn set_approval_delegate_tool_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "set_approval_delegate",
            "description": "Delegate tool-call approval decisions to a bounded adjudicator sub-agent governed by a natural-language policy you write. While a policy is active, a gated tool call (e.g. a destructive run_command) is judged against the policy FIRST: a clear approve executes without prompting the human, a clear deny rejects the call with the reason returned to you, and anything uncertain falls back to the human approval gate. Use this to keep working autonomously through batches of predictable approvals. The policy is task-scoped, never widens what the gate allows, and never applies to sub-agents. Requires an attended session.",
            "parameters": {
                "type": "object",
                "properties": {
                    "enabled": {
                        "type": "boolean",
                        "description": "false clears the active policy; default true."
                    },
                    "policy": {
                        "type": "string",
                        "description": "Natural-language approval rules the adjudicator applies verbatim, e.g. 'Allow read-only build and test commands; deny anything touching git remotes, package managers, or files outside the project.' Required when enabling."
                    },
                    "tools": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Tool names this policy covers (default ['run_command']). Explicit names only — no wildcards."
                    },
                    "timeout_seconds": {
                        "type": "integer",
                        "description": "Adjudicator wall-clock budget per decision (default 30, range 5..120). On timeout the call falls back to the human gate."
                    },
                    "model_tier": {
                        "type": "string",
                        "enum": ["light", "standard"],
                        "description": "Adjudicator model tier (default 'light'). Choose 'standard' for subtle policies."
                    }
                }
            }
        }
    })
}

pub fn register_approval_delegate_decision(fn_args: &Value, existed: bool, now_ts: f64) -> Value {
    let args = fn_args.as_object();
    let enabled_val = args.and_then(|m| m.get("enabled"));
    let is_disabled = match enabled_val {
        Some(Value::Bool(false)) => true,
        Some(v) => matches!(
            value_to_py_str(v).trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "off"
        ),
        None => false,
    };
    if is_disabled {
        let resp = json!({
            "status": "ok",
            "delegate": if existed { "cleared" } else { "already_inactive" },
            "message": if existed {
                "Approval delegation cleared; gated calls return to the human approval gate."
            } else {
                "No approval delegation was active."
            },
        });
        return json!({"action": "clear", "response": resp});
    }

    let policy = args
        .and_then(|m| m.get("policy"))
        .map(val_str_or_empty_ref)
        .unwrap_or_default()
        .trim()
        .to_string();
    if policy.is_empty() {
        return json!({
            "action": "error",
            "response": {
                "status": "error",
                "error": "policy_required",
                "message": "Enabling the delegate requires a non-empty policy.",
            }
        });
    }
    if policy.chars().count() > POLICY_MAX_CHARS {
        return json!({
            "action": "error",
            "response": {
                "status": "error",
                "error": "policy_too_long",
                "message": format!("Policy exceeds {POLICY_MAX_CHARS} characters."),
            }
        });
    }

    let mut tools: Vec<String> = Vec::new();
    if let Some(raw_tools) = args.and_then(|m| m.get("tools")).and_then(Value::as_array) {
        for raw in raw_tools.iter().take(TOOLS_MAX_ITEMS) {
            let name = val_str_or_empty_ref(raw).trim().to_string();
            if name.is_empty() || name.chars().count() > TOOL_NAME_MAX_CHARS {
                continue;
            }
            if name.chars().any(|ch| matches!(ch, '*' | '?' | '[' | ']')) {
                return json!({
                    "action": "error",
                    "response": {
                        "status": "error",
                        "error": "wildcards_rejected",
                        "message": "Delegate scope requires explicit tool names; wildcards are not allowed.",
                    }
                });
            }
            if !tools.contains(&name) {
                tools.push(name);
            }
        }
    }
    if tools.is_empty() {
        tools.push("run_command".to_string());
    }

    let raw_timeout = args.and_then(|m| m.get("timeout_seconds"));
    let parsed_timeout = match raw_timeout {
        None | Some(Value::Null) => DEFAULT_TIMEOUT_SECONDS,
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                DEFAULT_TIMEOUT_SECONDS
            }
        }
        Some(Value::Number(n)) => {
            let v = n
                .as_i64()
                .or_else(|| {
                    n.as_f64()
                        .filter(|f| f.is_finite())
                        .map(|f| f.trunc() as i64)
                })
                .unwrap_or(DEFAULT_TIMEOUT_SECONDS);
            if v == 0 {
                DEFAULT_TIMEOUT_SECONDS
            } else {
                v
            }
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                DEFAULT_TIMEOUT_SECONDS
            } else {
                t.parse::<i64>().unwrap_or(DEFAULT_TIMEOUT_SECONDS)
            }
        }
        _ => DEFAULT_TIMEOUT_SECONDS,
    };
    let timeout = parsed_timeout.clamp(MIN_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS);

    let tier_raw = args
        .and_then(|m| m.get("model_tier"))
        .map(val_str_or_empty_ref)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let model_tier = if tier_raw == "standard" {
        "standard"
    } else {
        "light"
    };

    let policy_entry = json!({
        "policy": policy,
        "tools": tools,
        "timeout_seconds": timeout,
        "model_tier": model_tier,
        "registered_at": now_ts,
    });
    let resp = json!({
        "status": "ok",
        "delegate": "active",
        "tools": tools,
        "timeout_seconds": timeout,
        "model_tier": model_tier,
        "message": format!(
            "Approval delegation active for: {}. Gated calls are now judged against your policy first; uncertain judgments fall back to the human gate. Call again with enabled=false to clear.",
            tools.join(", ")
        ),
    });
    json!({
        "action": "register",
        "policy_entry": policy_entry,
        "response": resp,
    })
}

fn val_str_or_empty_ref(v: &Value) -> String {
    val_str_or_empty(Some(v))
}

pub fn approval_delegate_covers(policy: &Value, fn_name: &str) -> bool {
    let Some(obj) = policy.as_object() else {
        return false;
    };
    if val_str_or_empty(obj.get("policy")).trim().is_empty() {
        return false;
    }
    obj.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(fn_name)))
}

pub fn build_adjudicator_objective(
    policy_text: &str,
    fn_name: &str,
    args_text: &str,
    meta_text: &str,
) -> String {
    let preview = if args_text.chars().count() > ARGS_PREVIEW_CHARS {
        let prefix: String = args_text.chars().take(ARGS_PREVIEW_CHARS).collect();
        format!("{prefix}…[truncated]")
    } else {
        args_text.to_string()
    };
    format!(
        "Decide whether the following tool call may execute under the \
delegation policy below.\n\n\
## Delegation policy\n{policy_text}\n\n\
## Tool call\nname: {fn_name}\narguments (JSON):\n{preview}\n\n\
## Risk metadata\n{meta_text}\n\n\
Approve ONLY when the policy clearly permits this exact call. When \
uncertain, or when the policy is silent on this case, deny — a \
wrong approval is far worse than a wrong denial. Answer with \
EXACTLY one JSON object on the final line, no markdown fences, no \
other JSON: {{\"approve\": true|false, \"reason\": \"<=200 chars\"}}"
    )
}

pub fn parse_adjudicator_verdict(content: &str) -> Value {
    let bytes = content.as_bytes();
    let mut last_verdict: Option<Map<String, Value>> = None;
    for pos in 0..bytes.len() {
        if bytes[pos] != b'{' {
            continue;
        }
        let mut de = serde_json::Deserializer::from_str(&content[pos..]).into_iter::<Value>();
        if let Some(Ok(Value::Object(candidate))) = de.next() {
            if candidate.contains_key("approve") {
                last_verdict = Some(candidate);
            }
        }
    }
    let Some(verdict) = last_verdict else {
        return Value::Null;
    };
    let Some(Value::Bool(approve)) = verdict.get("approve") else {
        return Value::Null;
    };
    let raw_reason = val_str_or_empty(verdict.get("reason"));
    let reason: String = raw_reason.trim().chars().take(REASON_MAX_CHARS).collect();
    let final_reason = if reason.is_empty() {
        if *approve {
            "approved by policy".to_string()
        } else {
            "denied by policy".to_string()
        }
    } else {
        reason
    };
    json!({"approve": *approve, "reason": final_reason})
}

// ═══════════════════════════════════════════════════════════════════════════════
//  6. tool_orchestration_policy.py
// ═══════════════════════════════════════════════════════════════════════════════

fn re_independent() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(parallel|independent|separate(?:ly)?|workstreams?|in parallel|compare|across (?:the )?(?:modules|files|services|sources))\b|(并行|独立|分别|同时|多个方向|多个模块|多份文件|多种方案|全面)",
        )
        .expect("valid independent regex")
    })
}

fn re_complex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(complex|comprehensive|end[- ]to[- ]end|architecture|migration|audit|review|investigate|research|compare|implement)\b|(复杂|全面|端到端|架构|迁移|审计|评审|排查|调研|比较|实现)",
        )
        .expect("valid complex regex")
    })
}

fn re_verified_loop() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?is)\b(implement|fix|change|edit|migrate|refactor)\b.*\b(test|verify|check)|\b(test|verify|check)\b.*\b(implementation|fix|change|edit)\b|(实现|修复|修改|迁移|重构).*(测试|验证|检查)|(测试|验证|检查).*(实现|修复|修改)",
        )
        .expect("valid verified_loop regex")
    })
}

fn re_repo_stage() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(repo|code|files?|tests?|modules?)\b|代码|仓库|文件|测试|模块")
            .expect("valid repo regex")
    })
}

fn re_search_stage() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(search|research|sources?|urls?|web)\b|搜索|调研|来源|网页")
            .expect("valid search regex")
    })
}

pub fn multi_agent_task_shape(text: &str) -> bool {
    re_independent().is_match(text) && re_complex().is_match(text)
}

fn is_synthetic_user_carrier(msg: &Value) -> bool {
    msg.as_object()
        .is_some_and(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        && !is_request_message(msg)
}

pub fn latest_user_text(messages: &[Value]) -> String {
    for msg in messages.iter().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if is_synthetic_user_carrier(msg) {
            continue;
        }
        match obj.get("content") {
            Some(Value::String(s)) => return s.trim().to_string(),
            Some(Value::Array(blocks)) => {
                let parts: Vec<String> = blocks
                    .iter()
                    .filter_map(|b| {
                        let bo = b.as_object()?;
                        Some(val_str_or_empty(bo.get("text")))
                    })
                    .collect();
                return parts.join(" ").trim().to_string();
            }
            _ => {}
        }
    }
    String::new()
}

pub fn genuine_user_message_count(messages: &[Value]) -> i64 {
    messages
        .iter()
        .filter(|msg| {
            msg.as_object()
                .is_some_and(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                && !is_synthetic_user_carrier(msg)
        })
        .count() as i64
}

pub fn observed_single_tool_serial_chain(
    messages: &[Value],
    eligible: &HashSet<String>,
    minimum: usize,
    maximum: usize,
) -> Vec<String> {
    if eligible.is_empty() {
        return Vec::new();
    }
    let min_len = minimum.max(1);
    let max_len = maximum.max(min_len);
    let window = max_len.saturating_mul(4);
    let slice = if messages.len() > window {
        &messages[messages.len() - window..]
    } else {
        messages
    };
    let mut chain: Vec<String> = Vec::new();
    for msg in slice.iter().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str);
        if role == Some("tool") {
            continue;
        }
        if is_synthetic_user_carrier(msg) {
            continue;
        }
        if role != Some("assistant") {
            break;
        }
        let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) else {
            break;
        };
        if calls.len() != 1 || !calls[0].is_object() {
            break;
        }
        let name = tool_schema_name(&calls[0]);
        if !eligible.contains(&name) {
            break;
        }
        chain.push(name);
        if chain.len() >= max_len {
            break;
        }
    }
    chain.reverse();
    if chain.len() >= min_len {
        chain
    } else {
        Vec::new()
    }
}

fn programmatic_stage(text: &str) -> &'static str {
    if re_repo_stage().is_match(text) {
        return "within each active workstream, read the relevant project artifacts, reduce repeated observations, and return evidence-backed findings";
    }
    if re_search_stage().is_match(text) {
        return "within each active workstream, collect, filter, deduplicate, and compare the requested sources while retaining source evidence";
    }
    "within one workstream, process the bounded set of read-only results, reduce duplicates, and return the requested comparison or validation evidence"
}

fn multi_agent_stage(text: &str) -> &'static str {
    if re_repo_stage().is_match(text) {
        return "independently inspect separable project areas or verification questions, then synthesize without mutating shared state";
    }
    "delegate only the independent research, comparison, or verification workstreams in this request"
}

pub fn eligible_programmatic_names(
    tools: &[Value],
    registry_eligible: &HashSet<String>,
) -> Vec<String> {
    let mut out: Vec<String> = tools
        .iter()
        .map(tool_schema_name)
        .filter(|n| !n.is_empty() && registry_eligible.contains(n))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    out.sort();
    out
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_tool_orchestration(
    requested_programmatic: &str,
    requested_multi_agent: &str,
    messages: &[Value],
    tools: &[Value],
    round_num: i64,
    policy_version: &str,
    requested_programmatic_exposure: &str,
    registry_eligible: &HashSet<String>,
    local_tools_present: bool,
    active_programmatic_modes: &HashSet<String>,
    resolved_programmatic_tier: &str,
) -> Value {
    resolve_tool_orchestration_with_eligible(
        requested_programmatic,
        requested_multi_agent,
        messages,
        tools,
        round_num,
        policy_version,
        requested_programmatic_exposure,
        registry_eligible,
        None,
        local_tools_present,
        active_programmatic_modes,
        resolved_programmatic_tier,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_tool_orchestration_with_eligible(
    requested_programmatic: &str,
    requested_multi_agent: &str,
    messages: &[Value],
    tools: &[Value],
    round_num: i64,
    policy_version: &str,
    requested_programmatic_exposure: &str,
    registry_eligible: &HashSet<String>,
    eligible_override: Option<&HashSet<String>>,
    local_tools_present: bool,
    active_programmatic_modes: &HashSet<String>,
    resolved_programmatic_tier: &str,
) -> Value {
    let text = latest_user_text(messages);
    let eligible: HashSet<String> = match eligible_override {
        Some(ov) => ov.clone(),
        None => tools
            .iter()
            .map(tool_schema_name)
            .filter(|n| !n.is_empty() && registry_eligible.contains(n))
            .collect(),
    };
    let use_v2 = policy_version.eq_ignore_ascii_case("v2");

    let mut programmatic = "off";
    let mut programmatic_reason = "disabled";
    let mut programmatic_tier = "";
    if active_programmatic_modes.contains(requested_programmatic) {
        if !eligible.is_empty() {
            programmatic_reason = "resident_eligible_read_tools";
        } else if local_tools_present {
            programmatic_reason = "resident_task_tools";
        } else {
            programmatic_reason = "no_executable_tools";
        }
    }
    if matches!(
        programmatic_reason,
        "resident_eligible_read_tools" | "resident_task_tools"
    ) {
        programmatic = requested_programmatic;
        programmatic_tier = resolved_programmatic_tier;
    }

    let mut multi_agent = "disabled";
    let mut multi_agent_reason = "disabled";
    if matches!(requested_multi_agent, "read_only" | "full") {
        if use_v2 && round_num != 1 {
            multi_agent_reason = "first_round_only";
        } else if use_v2 && !multi_agent_task_shape(&text) {
            multi_agent_reason = "task_not_independently_decomposable";
        } else {
            multi_agent = requested_multi_agent;
            multi_agent_reason = if requested_multi_agent == "read_only" {
                "explicit_read_only"
            } else {
                "explicit_full"
            };
        }
    }

    if use_v2 && matches!(multi_agent, "read_only" | "full") {
        programmatic = "off";
        programmatic_reason = "exclusive_multi_agent_shape";
        programmatic_tier = "";
    }

    let has_prog = active_programmatic_modes.contains(programmatic);
    let has_ma = matches!(multi_agent, "read_only" | "full");

    let serial_chain = if has_prog {
        observed_single_tool_serial_chain(messages, &eligible, 3, 6)
    } else {
        Vec::new()
    };

    let mut composition = match (has_prog, has_ma) {
        (true, true) => "multi_agent_with_programmatic_workers",
        (false, true) => "multi_agent",
        (true, false) => "programmatic",
        (false, false) => "direct",
    };

    let mut shape = composition;
    let mut expected_savings = Value::Object(Map::new());
    if use_v2 {
        if has_ma {
            shape = if multi_agent == "read_only" {
                "independent_read_only_agents"
            } else {
                "independent_full_authority_agents"
            };
            expected_savings = json!({
                "criticalPathFraction": 0.6,
                "basis": "independent_workstreams"
            });
        } else if has_prog {
            shape = "ptc_bounded_reduction";
            expected_savings = json!({"basis": "program_surface_unmeasured"});
        } else if re_verified_loop().is_match(&text) {
            shape = "verified_loop";
            expected_savings = json!({
                "qualityGuard": "verification_required",
                "basis": "mutation_plus_verification"
            });
        } else {
            shape = "direct_execution";
            expected_savings = json!({"modelRounds": 0, "basis": "simple_task"});
        }
        composition = shape;
    }

    let mut eligible_sorted: Vec<String> = eligible.into_iter().collect();
    eligible_sorted.sort();

    let exposure = if requested_programmatic_exposure.is_empty() {
        "additive"
    } else {
        requested_programmatic_exposure
    };

    let mut decision = Map::new();
    decision.insert(
        "policyVersion".to_string(),
        Value::String(if use_v2 {
            "tool-orchestration/v2".to_string()
        } else {
            "tool-orchestration/v1".to_string()
        }),
    );
    decision.insert(
        "compositionMode".to_string(),
        Value::String(composition.to_string()),
    );
    decision.insert(
        "programmaticCalling".to_string(),
        Value::String(programmatic.to_string()),
    );
    decision.insert(
        "programmaticRequestedMode".to_string(),
        Value::String(requested_programmatic.to_string()),
    );
    decision.insert(
        "programmaticReason".to_string(),
        Value::String(programmatic_reason.to_string()),
    );
    decision.insert(
        "programmaticTier".to_string(),
        Value::String(programmatic_tier.to_string()),
    );
    decision.insert(
        "programmaticExposurePolicy".to_string(),
        Value::String(exposure.to_string()),
    );
    decision.insert(
        "programmaticSerialChainLength".to_string(),
        Value::from(serial_chain.len() as i64),
    );
    decision.insert(
        "programmaticSerialChain".to_string(),
        Value::Array(serial_chain.into_iter().map(Value::String).collect()),
    );
    decision.insert(
        "programmaticStage".to_string(),
        Value::String(if has_prog {
            programmatic_stage(&text).to_string()
        } else {
            String::new()
        }),
    );
    decision.insert(
        "programmaticEligibleTools".to_string(),
        Value::Array(eligible_sorted.into_iter().map(Value::String).collect()),
    );
    decision.insert(
        "multiAgent".to_string(),
        Value::String(multi_agent.to_string()),
    );
    decision.insert(
        "multiAgentReason".to_string(),
        Value::String(multi_agent_reason.to_string()),
    );
    decision.insert(
        "multiAgentStage".to_string(),
        Value::String(if has_ma {
            multi_agent_stage(&text).to_string()
        } else {
            String::new()
        }),
    );
    decision.insert("round".to_string(), Value::from(round_num));
    if use_v2 {
        decision.insert("shape".to_string(), Value::String(shape.to_string()));
        decision.insert("expectedSavings".to_string(), expected_savings);
        decision.insert("projectionEvidence".to_string(), Value::Array(Vec::new()));
        decision.insert("adoptionEvidence".to_string(), Value::Array(Vec::new()));
    }
    Value::Object(decision)
}

// ═══════════════════════════════════════════════════════════════════════════════
//  7. autopilot_state.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn extract_objective(messages: &[Value]) -> String {
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if is_truthy(obj.get("_isVuDirective"))
            || is_truthy(obj.get("_isVirtualUser"))
            || is_truthy(obj.get("_isMeta"))
        {
            continue;
        }
        let text = match obj.get("content") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Array(blocks)) => {
                let parts: Vec<String> = blocks
                    .iter()
                    .filter_map(|b| {
                        let bo = b.as_object()?;
                        if bo.get("type").and_then(Value::as_str) == Some("text") {
                            let t = val_str_or_empty(bo.get("text"));
                            if !t.is_empty() {
                                Some(t)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                    .collect();
                parts.join(" ").trim().to_string()
            }
            _ => String::new(),
        };
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

pub fn update_vu_turn_budget(
    prev_count: i64,
    prev_history: &[Value],
    prev_ledger: &[Value],
    vu_text: &str,
    resolved: Option<i64>,
    targets: &[String],
    max_turns: i64,
) -> Value {
    let count = prev_count + 1;
    let mut hist: Vec<Value> = prev_history.to_vec();
    hist.push(Value::String(vu_text.to_string()));
    if hist.len() > VU_HISTORY_CAP {
        hist = hist.split_off(hist.len() - VU_HISTORY_CAP);
    }

    let mut ledger: Vec<Value> = prev_ledger.to_vec();
    let prev_cum = ledger.iter().rev().find_map(|e| {
        e.as_object()
            .and_then(|m| m.get("cum_resolved"))
            .and_then(|v| v.as_i64())
    });
    let (delta, cum) = match resolved {
        None => (
            Value::Null,
            prev_cum.map(Value::from).unwrap_or(Value::Null),
        ),
        Some(r) => {
            let d = match prev_cum {
                Some(pc) => (r - pc).max(0),
                None => r.max(0),
            };
            (Value::from(d), Value::from(r))
        }
    };
    let mut turn_targets: BTreeSet<String> = BTreeSet::new();
    for t in targets {
        if !t.is_empty() {
            turn_targets.insert(t.clone());
        }
    }
    ledger.push(json!({
        "resolved_delta": delta,
        "cum_resolved": cum,
        "targets": turn_targets.into_iter().collect::<Vec<_>>(),
    }));
    if ledger.len() > PROGRESS_LEDGER_CAP {
        ledger = ledger.split_off(ledger.len() - PROGRESS_LEDGER_CAP);
    }
    let stop = max_turns > 0 && count >= max_turns;
    let reason = if stop { "budget_exhausted" } else { "" };
    json!({
        "autopilotTurnCount": count,
        "autopilotVuHistory": hist,
        "autopilotProgress": ledger,
        "stop": stop,
        "reason": reason,
        "turn": count,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  8. user_action_guard.py & 9. execution_profile.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn build_awaiting_user_action_parts(
    tool: &str,
    scope: &str,
    error_code: &str,
    required_action: &str,
    req_message: &str,
    abort_reason: &str,
) -> Value {
    let code = if error_code.is_empty() {
        "a typed error"
    } else {
        error_code
    };
    let action = if required_action.is_empty() {
        "an action only the user can take"
    } else {
        required_action
    };
    let detail = format!(
        "{tool} returned {code}, which requires the user ({action}); later calls to \
{scope} were not sent. This was not a manual stop. {req_message}"
    );
    let hint = format!(
        "• {tool} 返回 {code}，该错误要求由你处理（{action}）。本轮已停止调用 {scope} 的工具，\
不再重复发送无法成功的请求。\n\
• 完成该操作（例如在大象中批准登录，或同意重新发起一次登录）后，在此对话中回复即可继续。\n\n\
• {tool} returned {code}, which requires your action ({action}). This Turn stopped \
calling {scope} tools instead of repeating a request that cannot succeed.\n\
• Complete that action (for example approve the 大象 login, or agree to a new login \
request), then reply in this conversation to continue."
    );
    json!({
        "message": "⏸️ 需要你的操作后才能继续\nWaiting for your action before this can continue",
        "detail": detail,
        "hint": hint,
        "raw": format!("abort_reason={abort_reason} scope={scope} code={code}"),
    })
}

pub fn validate_execution_profile(profile: &Value) -> RpcResult<Value> {
    if profile.is_null() {
        return Ok(Value::Null);
    }
    if profile.as_str() == Some("third_party_text") {
        return Ok(profile.clone());
    }
    let repr = match profile {
        Value::String(s) => format!("'{s}'"),
        other => other.to_string(),
    };
    Err(RpcError::value_error(format!(
        "unknown execution profile {repr}"
    )))
}

pub fn restricted_task_config_base(config: &Value) -> Value {
    let mut out = BTreeMap::new();
    if let Some(obj) = config.as_object() {
        for &key in &["model", "stream"] {
            if let Some(v) = obj.get(key) {
                out.insert(key.to_string(), v.clone());
            }
        }
    }
    out.insert("searchMode".to_string(), Value::String("off".to_string()));
    out.insert("fetchEnabled".to_string(), Value::Bool(false));
    out.insert("codeExecEnabled".to_string(), Value::Bool(false));
    out.insert("browserEnabled".to_string(), Value::Bool(false));
    out.insert("desktopEnabled".to_string(), Value::Bool(false));
    out.insert("imageGenEnabled".to_string(), Value::Bool(false));
    out.insert("schedulerEnabled".to_string(), Value::Bool(false));
    out.insert("humanGuidanceEnabled".to_string(), Value::Bool(false));
    out.insert("plugins".to_string(), Value::Array(Vec::new()));
    let mut map = Map::new();
    for (k, v) in out {
        map.insert(k, v);
    }
    Value::Object(map)
}

// ═══════════════════════════════════════════════════════════════════════════════
//  RPC Dispatcher
// ═══════════════════════════════════════════════════════════════════════════════

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        // message_semantics
        "policy_and_modes.is_request_message" => Ok(Value::Bool(is_request_message(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "policy_and_modes.is_human_message" => Ok(Value::Bool(is_human_message(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "policy_and_modes.preserve_source" => Ok(preserve_source(
            payload.get("source").unwrap_or(&Value::Null),
            payload.get("target").unwrap_or(&Value::Null),
        )),
        "policy_and_modes.same_source_boundary" => Ok(Value::Bool(same_source_boundary(
            payload.get("left").unwrap_or(&Value::Null),
            payload.get("right").unwrap_or(&Value::Null),
        ))),
        "policy_and_modes.count_messages" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(count_messages(msgs))
        }
        "policy_and_modes.has_model_media" => Ok(Value::Bool(has_model_media(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "policy_and_modes.has_nested_model_media" => Ok(Value::Bool(has_nested_model_media(
            payload.get("value").unwrap_or(&Value::Null),
        ))),

        // plan_mode
        "policy_and_modes.plan_mode_enabled" => {
            Ok(Value::Bool(plan_mode_enabled(payload.get("cfg"))))
        }
        "policy_and_modes.normalize_interaction_mode_runtime_config" => Ok(Value::Object(
            normalize_interaction_mode_runtime_config(payload.get("cfg")),
        )),
        "policy_and_modes.interaction_mode_generated_turn_identity" => {
            let (actor, kind) = interaction_mode_generated_turn_identity(payload.get("cfg"));
            Ok(json!([actor, kind]))
        }
        "policy_and_modes.normalize_interaction_mode_conversation_settings" => Ok(Value::Object(
            normalize_interaction_mode_conversation_settings(payload.get("settings")),
        )),
        "policy_and_modes.plan_mode_banned_names" => {
            let wt = string_set(payload.get("write_tools"));
            let names: Vec<Value> = plan_mode_banned_names(&wt)
                .into_iter()
                .map(Value::String)
                .collect();
            Ok(Value::Array(names))
        }
        "policy_and_modes.plan_mode_call_allowed" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            let wt = string_set(payload.get("write_tools"));
            let known = string_set(payload.get("known_tools"));
            Ok(Value::Bool(plan_mode_call_allowed(
                fn_name, fn_args, &wt, &known,
            )))
        }
        "policy_and_modes.plan_mode_filter_tool_schemas" => {
            let tools = payload
                .get("tools")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let wt = string_set(payload.get("write_tools"));
            let known = string_set(payload.get("known_tools"));
            Ok(plan_mode_filter_tool_schemas(tools, &wt, &known))
        }
        "policy_and_modes.plan_mode_rejection" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(plan_mode_rejection(fn_name)))
        }
        "policy_and_modes.plan_mode_prompt_block" => {
            Ok(Value::String(plan_mode_prompt_block().to_string()))
        }

        // delegate_mode
        "policy_and_modes.delegate_call_rejection" => {
            let active = payload
                .get("active")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let args = payload.get("normalized_args").unwrap_or(&Value::Null);
            Ok(delegate_call_rejection(active, name, args)
                .map(Value::String)
                .unwrap_or(Value::Null))
        }
        "policy_and_modes.narrow_delegate_surface_plan" => {
            let empty_map = Map::new();
            let catalog = payload
                .get("catalog")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let tool_list = payload
                .get("tool_list")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let by_name_maps = payload
                .get("by_name_maps")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let fallback_maps = payload
                .get("task_fallback_maps")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let frontend: Vec<String> = payload
                .get("frontend_selected")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Ok(narrow_delegate_surface_plan(
                catalog,
                tool_list,
                by_name_maps,
                fallback_maps,
                &frontend,
            ))
        }
        "policy_and_modes.delegate_mode_prompt_block" => {
            Ok(Value::String(delegate_mode_prompt_block().to_string()))
        }

        // coordinator_policy
        "policy_and_modes.coordinator_call_rejection_check" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let args = payload.get("normalized_args").unwrap_or(&Value::Null);
            let ceiling = string_set(payload.get("ceiling"));
            let denial = payload
                .get("ceiling_denial")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(
                coordinator_call_rejection_check(name, args, &ceiling, denial)
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            )
        }
        "policy_and_modes.filter_tools_by_ceiling" => {
            let tools = payload
                .get("tools")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let ceiling = string_set(payload.get("ceiling"));
            Ok(Value::Array(filter_tools_by_ceiling(tools, &ceiling)))
        }
        "policy_and_modes.prepare_coordinator_surface_plan" => {
            let empty_map = Map::new();
            let catalog = payload
                .get("catalog")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let ceiling = string_set(payload.get("ceiling"));
            let core = payload.get("core_tools").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    Some(string_set(Some(v)))
                }
            });
            let discipline = payload
                .get("question_discipline")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cfg_maps = payload
                .get("cfg_maps")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let frontend: Vec<String> = payload
                .get("frontend_selected")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Ok(prepare_coordinator_surface_plan(
                catalog,
                &ceiling,
                core.as_ref(),
                discipline,
                cfg_maps,
                &frontend,
            ))
        }

        // approval_delegate
        "policy_and_modes.set_approval_delegate_tool_schema" => {
            Ok(set_approval_delegate_tool_schema())
        }
        "policy_and_modes.register_approval_delegate_decision" => {
            let empty = Value::Object(Map::new());
            let fn_args = payload.get("fn_args").unwrap_or(&empty);
            let existed = payload
                .get("existed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let now_ts = payload.get("now_ts").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(register_approval_delegate_decision(
                fn_args, existed, now_ts,
            ))
        }
        "policy_and_modes.approval_delegate_covers" => {
            let policy = payload.get("policy").unwrap_or(&Value::Null);
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(approval_delegate_covers(policy, fn_name)))
        }
        "policy_and_modes.build_adjudicator_objective" => {
            Ok(Value::String(build_adjudicator_objective(
                payload
                    .get("policy_text")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload.get("fn_name").and_then(Value::as_str).unwrap_or(""),
                payload
                    .get("args_text")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("meta_text")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )))
        }
        "policy_and_modes.parse_adjudicator_verdict" => {
            let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
            Ok(parse_adjudicator_verdict(content))
        }

        // tool_orchestration_policy
        "policy_and_modes.multi_agent_task_shape" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(multi_agent_task_shape(text)))
        }
        "policy_and_modes.latest_user_text" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::String(latest_user_text(msgs)))
        }
        "policy_and_modes.genuine_user_message_count" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::from(genuine_user_message_count(msgs)))
        }
        "policy_and_modes.observed_single_tool_serial_chain" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let eligible = string_set(payload.get("eligible"));
            let minimum = payload.get("minimum").and_then(Value::as_u64).unwrap_or(1) as usize;
            let maximum = payload.get("maximum").and_then(Value::as_u64).unwrap_or(6) as usize;
            Ok(Value::Array(
                observed_single_tool_serial_chain(msgs, &eligible, minimum, maximum)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }
        "policy_and_modes.eligible_programmatic_names" => {
            let tools = payload
                .get("tools")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let eligible = string_set(payload.get("registry_eligible"));
            Ok(Value::Array(
                eligible_programmatic_names(tools, &eligible)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }
        "policy_and_modes.resolve_tool_orchestration" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let tools = payload
                .get("tools")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let eligible = string_set(payload.get("registry_eligible"));
            let eligible_override = payload
                .get("eligible_names")
                .filter(|v| v.is_array())
                .map(|v| string_set(Some(v)));
            let active_modes = string_set(payload.get("active_programmatic_modes"));
            Ok(resolve_tool_orchestration_with_eligible(
                payload
                    .get("requested_programmatic")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("requested_multi_agent")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                msgs,
                tools,
                payload
                    .get("round_num")
                    .and_then(Value::as_i64)
                    .unwrap_or(1),
                payload
                    .get("policy_version")
                    .and_then(Value::as_str)
                    .unwrap_or("v1"),
                payload
                    .get("requested_programmatic_exposure")
                    .and_then(Value::as_str)
                    .unwrap_or("additive"),
                &eligible,
                eligible_override.as_ref(),
                payload
                    .get("local_tools_present")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                &active_modes,
                payload
                    .get("resolved_programmatic_tier")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            ))
        }

        // autopilot_state
        "policy_and_modes.extract_objective" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::String(extract_objective(msgs)))
        }
        "policy_and_modes.update_vu_turn_budget" => {
            let prev_count = payload
                .get("prev_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let prev_hist = payload
                .get("prev_history")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let prev_ledger = payload
                .get("prev_ledger")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let vu_text = payload.get("vu_text").and_then(Value::as_str).unwrap_or("");
            let resolved = payload.get("resolved").and_then(Value::as_i64);
            let targets: Vec<String> = payload
                .get("targets")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(value_to_py_str).collect())
                .unwrap_or_default();
            let max_turns = payload
                .get("max_turns")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(update_vu_turn_budget(
                prev_count,
                prev_hist,
                prev_ledger,
                vu_text,
                resolved,
                &targets,
                max_turns,
            ))
        }

        // user_action_guard & execution_profile
        "policy_and_modes.build_awaiting_user_action_parts" => {
            Ok(build_awaiting_user_action_parts(
                payload.get("tool").and_then(Value::as_str).unwrap_or(""),
                payload.get("scope").and_then(Value::as_str).unwrap_or(""),
                payload
                    .get("error_code")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("required_action")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("req_message")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("abort_reason")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            ))
        }
        "policy_and_modes.validate_execution_profile" => {
            validate_execution_profile(payload.get("profile").unwrap_or(&Value::Null))
        }
        "policy_and_modes.restricted_task_config_base" => {
            let empty = Value::Object(Map::new());
            Ok(restricted_task_config_base(
                payload.get("config").unwrap_or(&empty),
            ))
        }
        "policy_and_modes.constants" => Ok(json!({
            "plan_mode_extra_ban": PLAN_MODE_EXTRA_BAN,
            "delegate_root_tools": DELEGATE_ROOT_TOOLS,
            "coordinator_tools": COORDINATOR_TOOLS,
            "coordinator_direct_tools": COORDINATOR_DIRECT_TOOLS,
        })),
        _ => Err(RpcError::value_error(format!(
            "unknown policy_and_modes op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_mode_precedence_and_filter_work() {
        let cfg = json!({
            "planMode": true,
            "autopilot": true,
            "delegateMode": true,
            "activeFlow": "demo",
            "endpointMode": "legacy"
        });
        let norm = normalize_interaction_mode_runtime_config(Some(&cfg));
        assert_eq!(norm.get("humanGuidanceEnabled"), Some(&Value::Bool(true)));
        assert_eq!(norm.get("autopilot"), Some(&Value::Bool(false)));
        assert_eq!(norm.get("delegateMode"), Some(&Value::Bool(false)));
        assert!(!norm.contains_key("endpointMode"));
        assert_eq!(
            interaction_mode_generated_turn_identity(Some(&cfg)),
            ("planner", "plan")
        );

        let tools = vec![
            json!({"type": "function", "function": {"name": "read_files"}}),
            json!({"type": "function", "function": {"name": "write_file"}}),
            json!({
                "type": "function",
                "function": {
                    "name": "desktop_clipboard",
                    "parameters": {"properties": {"action": {"enum": ["read", "write"]}}}
                }
            }),
        ];
        let wt: HashSet<String> = ["write_file".to_string()].into_iter().collect();
        let known: HashSet<String> = ["read_files", "write_file", "desktop_clipboard"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let res = plan_mode_filter_tool_schemas(&tools, &wt, &known);
        assert_eq!(res["kept"].as_array().unwrap().len(), 2);
        assert_eq!(
            res["kept"][1]["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["read"])
        );
        assert_eq!(res["dropped"], json!(["write_file"]));
    }

    #[test]
    fn adjudicator_verdict_parser_takes_last_json_object() {
        let v = parse_adjudicator_verdict(
            "Thinking {\"approve\": false}\nFinal: {\"approve\": true, \"reason\": \"read-only\"}",
        );
        assert_eq!(v["approve"], true);
        assert_eq!(v["reason"], "read-only");
        assert!(parse_adjudicator_verdict("{\"approve\": \"yes\"}").is_null());
    }

    #[test]
    fn orchestration_policy_v2_and_serial_chain_work() {
        assert!(multi_agent_task_shape(
            "Please investigate across modules in parallel"
        ));
        assert!(!multi_agent_task_shape("hello world"));
        let msgs = vec![
            json!({"role": "user", "content": "check repo"}),
            json!({"role": "assistant", "tool_calls": [{"function": {"name": "read_files"}}]}),
            json!({"role": "tool", "content": "a"}),
            json!({"role": "assistant", "tool_calls": [{"function": {"name": "read_files"}}]}),
            json!({"role": "tool", "content": "b"}),
            json!({"role": "assistant", "tool_calls": [{"function": {"name": "grep_files"}}]}),
            json!({"role": "tool", "content": "c"}),
        ];
        let elig: HashSet<String> = ["read_files", "grep_files"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let chain = observed_single_tool_serial_chain(&msgs, &elig, 3, 6);
        assert_eq!(chain, vec!["read_files", "read_files", "grep_files"]);
    }
}
