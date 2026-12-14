//! Pure-Rust canonical tool schema catalog and dynamic schema builders.
//!
//! Owns the declarative OpenAI function-calling schemas for the built-in tool
//! families (`produce`, `browser`, `project`, `coordinator`, `motion_video`,
//! `search`, `human_guidance`, `conversation`, `paper_*`, `poll`, `image_*`,
//! `video_inspect`, `todo_write`) and serves them over `tofu-tools-cli jsonl`.

use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::tools_catalog::error::{ToolsError, ToolsResult};
use crate::tools_catalog::tool_catalog_data::{
    BROWSER_CATALOG_JSON, COORDINATOR_CATALOG_JSON, PRODUCER_SUFFIX, PRODUCE_CATALOG_JSON,
    PROJECT_CATALOG_JSON, STATIC_MODULES_JSON,
};

pub const MAX_SITE_HINTS: usize = 16;
pub const MAX_SITE_DESCRIPTION_CHARS: usize = 4096;
pub const VERTICAL_PURPOSE_MAX_CHARS: usize = 96;
pub const RUN_COMMAND_DIRECTORY_KEYS: &[&str] = &["working_dir", "workdir", "cwd"];

fn cached_json(
    cell: &'static OnceLock<Result<Value, String>>,
    raw: &str,
    label: &str,
) -> ToolsResult<&'static Value> {
    cell.get_or_init(|| {
        serde_json::from_str(raw).map_err(|e| format!("invalid {label} catalog JSON: {e}"))
    })
    .as_ref()
    .map_err(|msg| ToolsError::runtime_error(msg.clone()))
}

fn produce_catalog_base() -> ToolsResult<&'static Value> {
    static CACHE: OnceLock<Result<Value, String>> = OnceLock::new();
    cached_json(&CACHE, PRODUCE_CATALOG_JSON, "produce")
}

fn browser_catalog_base() -> ToolsResult<&'static Value> {
    static CACHE: OnceLock<Result<Value, String>> = OnceLock::new();
    cached_json(&CACHE, BROWSER_CATALOG_JSON, "browser")
}

fn project_catalog_base() -> ToolsResult<&'static Value> {
    static CACHE: OnceLock<Result<Value, String>> = OnceLock::new();
    cached_json(&CACHE, PROJECT_CATALOG_JSON, "project")
}

fn coordinator_catalog_base() -> ToolsResult<&'static Value> {
    static CACHE: OnceLock<Result<Value, String>> = OnceLock::new();
    cached_json(&CACHE, COORDINATOR_CATALOG_JSON, "coordinator")
}

fn static_modules_base() -> ToolsResult<&'static Value> {
    static CACHE: OnceLock<Result<Value, String>> = OnceLock::new();
    cached_json(&CACHE, STATIC_MODULES_JSON, "static_modules")
}

fn make_tool(name: &str, description: &str, properties: Value, required: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            }
        }
    })
}

/// Build the `lib.tools.produce` schema export map with live research contract limits.
pub fn produce_catalog(params: &Value) -> ToolsResult<Value> {
    let mut tools = produce_catalog_base()?.clone();
    let Some(obj) = tools.as_object_mut() else {
        return Err(ToolsError::runtime_error(
            "produce catalog is not an object",
        ));
    };

    if let Some(research) = obj.get_mut("PRODUCE_RESEARCH_TOOL") {
        if let Some(props) = research
            .get_mut("function")
            .and_then(|f| f.get_mut("parameters"))
            .and_then(|p| p.get_mut("properties"))
            .and_then(Value::as_object_mut)
        {
            if let Some(v) = params
                .get("max_research_direction_chars")
                .and_then(Value::as_i64)
            {
                if let Some(d) = props.get_mut("direction").and_then(Value::as_object_mut) {
                    d.insert("maxLength".into(), json!(v));
                }
            }
            if let Some(v) = params.get("min_research_ideas").and_then(Value::as_i64) {
                if let Some(n) = props.get_mut("n_ideas").and_then(Value::as_object_mut) {
                    n.insert("minimum".into(), json!(v));
                }
            }
            if let Some(v) = params.get("max_research_ideas").and_then(Value::as_i64) {
                if let Some(n) = props.get_mut("n_ideas").and_then(Value::as_object_mut) {
                    n.insert("maximum".into(), json!(v));
                }
            }
            if let Some(v) = params
                .get("max_research_seed_papers")
                .and_then(Value::as_i64)
            {
                if let Some(s) = props
                    .get_mut("seed_arxiv_ids")
                    .and_then(Value::as_object_mut)
                {
                    s.insert("maxItems".into(), json!(v));
                }
            }
        }
    }

    for key in [
        "PRODUCE_VIDEO_TOOL",
        "PRODUCE_SLIDES_TOOL",
        "PRODUCE_REPORT_TOOL",
        "PRODUCE_RESEARCH_TOOL",
    ] {
        if let Some(desc_val) = obj
            .get_mut(key)
            .and_then(|t| t.get_mut("function"))
            .and_then(|f| f.get_mut("description"))
        {
            if let Some(s) = desc_val.as_str() {
                *desc_val = Value::String(format!("{s}{PRODUCER_SUFFIX}"));
            }
        }
    }

    Ok(tools)
}

/// Build the `lib.tools.browser` schema export map with live `read_target_schema`.
pub fn browser_catalog(read_target_schema: Option<&Value>) -> ToolsResult<Value> {
    let mut data = browser_catalog_base()?.clone();
    if let Some(target_schema) = read_target_schema {
        if !target_schema.is_null() {
            if let Some(tools) = data.get_mut("tools").and_then(Value::as_object_mut) {
                for key in ["BROWSER_TOOL_READ_PAGE", "BROWSER_TOOL_RESEARCH_PAGE"] {
                    if let Some(props) = tools
                        .get_mut(key)
                        .and_then(|t| t.get_mut("function"))
                        .and_then(|f| f.get_mut("parameters"))
                        .and_then(|p| p.get_mut("properties"))
                        .and_then(Value::as_object_mut)
                    {
                        props.insert("target".into(), target_schema.clone());
                    }
                }
            }
        }
    }
    Ok(data)
}

/// Build `browser_site` schema with bounded adapter routing hints appended.
pub fn browser_site_tool(hints: &[String]) -> ToolsResult<Value> {
    let data = browser_catalog_base()?;
    let preamble = data
        .get("preamble")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut site = data
        .get("tools")
        .and_then(|t| t.get("BROWSER_TOOL_SITE"))
        .cloned()
        .ok_or_else(|| ToolsError::runtime_error("missing BROWSER_TOOL_SITE"))?;

    let mut desc = preamble.to_string();
    if !hints.is_empty() {
        let joined: String = hints
            .iter()
            .take(MAX_SITE_HINTS)
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        desc.push(' ');
        desc.push_str(&joined);
    }
    let truncated: String = desc.chars().take(MAX_SITE_DESCRIPTION_CHARS).collect();
    if let Some(func) = site.get_mut("function").and_then(Value::as_object_mut) {
        func.insert("description".into(), Value::String(truncated));
    }
    Ok(site)
}

/// Build the `lib.tools.project` schema export map with live background guidance strings.
pub fn project_catalog(handoff: &str, stop: &str) -> ToolsResult<Value> {
    let mut map = project_catalog_base()?.clone();
    let Some(obj) = map.as_object_mut() else {
        return Err(ToolsError::runtime_error(
            "project catalog is not an object",
        ));
    };

    if let Some(rc_desc) = obj
        .get_mut("PROJECT_TOOL_RUN_COMMAND")
        .and_then(|t| t.get_mut("function"))
        .and_then(|f| f.get_mut("description"))
    {
        if let Some(s) = rc_desc.as_str() {
            let replaced = s
                .replace("__RUN_COMMAND_STOP__", stop)
                .replace("__RUN_COMMAND_HANDOFF__", handoff);
            *rc_desc = Value::String(replaced);
        }
    }

    if let Some(search) = obj.get("PROJECT_TOOL_SEARCH_FILES").cloned() {
        let mut grep = search;
        if let Some(func) = grep.get_mut("function").and_then(Value::as_object_mut) {
            func.insert("name".into(), Value::String("grep_search".into()));
        }
        obj.insert("PROJECT_TOOL_GREP_SEARCH".into(), grep);
    }

    Ok(map)
}

/// Model-facing refusal for legacy `edit_file` item `operation`.
pub fn project_retired_edit_operation_error(operation: &Value) -> Option<String> {
    if operation.is_null() {
        return None;
    }
    if operation.as_str() == Some("replace") {
        return None;
    }
    let retired = "`operation` is retired: edit_file only replaces. Omit it.";
    match operation.as_str() {
        Some("insert_after") => Some(format!(
            "{retired} To insert after anchor A, put A in `anchor` and A followed by the new text in `content`: {{\"anchor\":\"A\",\"content\":\"A\\nNEW\"}}."
        )),
        Some("insert_before") => Some(format!(
            "{retired} To insert before anchor A, put A in `anchor` and the new text followed by A in `content`: {{\"anchor\":\"A\",\"content\":\"NEW\\nA\"}}."
        )),
        Some("replace_all") => Some(format!(
            "{retired} To replace every match, set \"replace_all\": true on the edit."
        )),
        _ => Some(format!(
            "{retired} Each edit is {{anchor, content}}, plus optional path and replace_all."
        )),
    }
}

/// Return `[key, refusal]` when `arguments` carries a disallowed start-directory key.
pub fn project_run_command_directory_error(
    arguments: &Map<String, Value>,
) -> Option<(String, String)> {
    for key in RUN_COMMAND_DIRECTORY_KEYS {
        if arguments.contains_key(*key) {
            return Some((
                (*key).to_string(),
                format!(
                    "run_command takes no `{key}`: begin `command` with `cd <dir> && ` to run it in another directory."
                ),
            ));
        }
    }
    None
}

/// Build `COORDINATOR_TOOLS`, `COORDINATOR_TOOL_NAMES`, `AWAIT_PROJECT_WORKERS_TOOL`,
/// `ROUTER_TOOL_SCHEMAS`, and `WATCHDOG_TOOL_SCHEMAS` from live contract fragments.
pub fn coordinator_catalog(params: &Value) -> ToolsResult<Value> {
    let data = coordinator_catalog_base()?;
    let static_tools = data
        .get("static_tools")
        .and_then(Value::as_object)
        .ok_or_else(|| ToolsError::runtime_error("missing static_tools"))?;

    let mut coord_tools: Vec<Value> = Vec::new();
    if let Some(t) = static_tools.get("get_conversation_status") {
        coord_tools.push(t.clone());
    }

    // control_conversation (preserves exact key insertion order!)
    {
        let cc = &data["control_conversation"];
        let base_props = cc["base_properties"].as_object().ok_or_else(|| {
            ToolsError::runtime_error("missing control_conversation base_properties")
        })?;
        let mut props = Map::new();
        for key in [
            "conversation_id",
            "turn_id",
            "attempt_id",
            "action",
            "model",
            "reason",
            "expected_revision",
            "resume_anchor",
        ] {
            if let Some(v) = base_props.get(key) {
                props.insert(key.into(), v.clone());
            }
        }
        let mut instruction = params
            .get("request_brief_schema")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(d) = cc["instruction_desc"].as_str() {
            instruction.insert("description".into(), Value::String(d.to_string()));
        }
        props.insert("instruction".into(), Value::Object(instruction));

        let mut attachments = params
            .get("lead_attachments_schema")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let att_orig_desc = attachments
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let prefix = cc["attachments_desc_prefix"]
            .as_str()
            .unwrap_or("follow_up only. ");
        attachments.insert(
            "description".into(),
            Value::String(format!("{prefix}{att_orig_desc}")),
        );
        props.insert("attachments".into(), Value::Object(attachments));

        props.insert(
            "owner_delegation".into(),
            params
                .get("owner_delegation_schema")
                .cloned()
                .unwrap_or(Value::Object(Map::new())),
        );
        if let Some(v) = base_props.get("idempotency_key") {
            props.insert("idempotency_key".into(), v.clone());
        }
        coord_tools.push(make_tool(
            "control_conversation",
            cc["description"].as_str().unwrap_or_default(),
            Value::Object(props),
            cc["required"].clone(),
        ));
    }

    for name in [
        "create_conversation",
        "dispatch_project_assignment",
        "get_project_assignment",
    ] {
        if let Some(t) = static_tools.get(name) {
            coord_tools.push(t.clone());
        }
    }

    // report_to_user
    {
        let rtu = &data["report_to_user"];
        let mut props = params
            .get("report_properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let file_max_len = params
            .get("report_file_path_max_length")
            .cloned()
            .unwrap_or_else(|| json!(512));
        props.insert(
            "files".into(),
            json!({
                "type": "array",
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": file_max_len,
                },
                "description": rtu["files_desc"],
            }),
        );
        props.insert(
            "tasks".into(),
            json!({
                "type": "array",
                "uniqueItems": true,
                "items": params.get("progress_text_schema").cloned().unwrap_or_else(|| json!({})),
                "description": rtu["tasks_desc"],
            }),
        );
        coord_tools.push(make_tool(
            "report_to_user",
            rtu["description"].as_str().unwrap_or_default(),
            Value::Object(props),
            params
                .get("report_required")
                .cloned()
                .unwrap_or_else(|| json!([])),
        ));
    }

    // update_task_progress (additionalProperties = true)
    {
        let utp = &data["update_task_progress"];
        let mut tool = make_tool(
            "update_task_progress",
            utp["description"].as_str().unwrap_or_default(),
            params
                .get("progress_properties")
                .cloned()
                .unwrap_or_else(|| json!({})),
            json!([]),
        );
        if let Some(p) = tool
            .get_mut("function")
            .and_then(|f| f.get_mut("parameters"))
            .and_then(Value::as_object_mut)
        {
            p.insert("additionalProperties".into(), Value::Bool(true));
        }
        coord_tools.push(tool);
    }

    // dispatch_defs
    let dispatch_schemas = params.get("dispatch_schemas").and_then(Value::as_object);
    if let Some(defs) = data["dispatch_defs"].as_array() {
        for item in defs {
            if let Some(arr) = item.as_array() {
                if arr.len() == 3 {
                    let name = arr[0].as_str().unwrap_or_default();
                    let defn = arr[1].as_str().unwrap_or_default();
                    let desc = arr[2].as_str().unwrap_or_default();
                    let schema = dispatch_schemas
                        .and_then(|m| m.get(defn))
                        .cloned()
                        .unwrap_or_else(|| json!({"properties": {}, "required": []}));
                    coord_tools.push(make_tool(
                        name,
                        desc,
                        schema
                            .get("properties")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                        schema.get("required").cloned().unwrap_or_else(|| json!([])),
                    ));
                }
            }
        }
    }

    // COORDINATOR_TOOL_NAMES is snapshotted right BEFORE list_project_leads,
    // restart_server, and repair_project (matching original coordinator).
    let coord_tool_names: Vec<String> = coord_tools
        .iter()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
        .collect();

    // await_project_workers (retired replay-only)
    let await_schema = dispatch_schemas
        .and_then(|m| m.get("awaitWorkersRequest"))
        .cloned()
        .unwrap_or_else(|| json!({"properties": {}, "required": []}));
    let await_tool = make_tool(
        "await_project_workers",
        data["await_project_workers_desc"]
            .as_str()
            .unwrap_or_default(),
        await_schema
            .get("properties")
            .cloned()
            .unwrap_or_else(|| json!({})),
        await_schema
            .get("required")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );

    // list_project_leads
    coord_tools.push(make_tool(
        "list_project_leads",
        data["list_project_leads_desc"].as_str().unwrap_or_default(),
        params
            .get("leads_properties")
            .cloned()
            .unwrap_or_else(|| json!({})),
        params
            .get("leads_required")
            .cloned()
            .unwrap_or_else(|| json!([])),
    ));

    // restart_server & repair_project
    let router_schemas = params.get("router_schemas").and_then(Value::as_object);
    for (name, defn, desc_key) in [
        ("restart_server", "restartServer", "restart_server_desc"),
        ("repair_project", "projectRepair", "repair_project_desc"),
    ] {
        let schema = router_schemas
            .and_then(|m| m.get(defn))
            .cloned()
            .unwrap_or_else(|| json!({"properties": {}, "required": []}));
        coord_tools.push(make_tool(
            name,
            data[desc_key].as_str().unwrap_or_default(),
            schema
                .get("properties")
                .cloned()
                .unwrap_or_else(|| json!({})),
            schema.get("required").cloned().unwrap_or_else(|| json!([])),
        ));
    }

    // ROUTER_TOOL_SCHEMAS
    let mut router_tools: Vec<Value> = Vec::new();
    if let Some(defs) = data["router_defs"].as_array() {
        for item in defs {
            if let Some(arr) = item.as_array() {
                if arr.len() == 3 {
                    let name = arr[0].as_str().unwrap_or_default();
                    let defn = arr[1].as_str().unwrap_or_default();
                    let desc = arr[2].as_str().unwrap_or_default();
                    let schema = router_schemas
                        .and_then(|m| m.get(defn))
                        .cloned()
                        .unwrap_or_else(|| json!({"properties": {}, "required": []}));
                    router_tools.push(make_tool(
                        name,
                        desc,
                        schema
                            .get("properties")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                        schema.get("required").cloned().unwrap_or_else(|| json!([])),
                    ));
                }
            }
        }
    }

    // WATCHDOG_TOOL_SCHEMAS
    let mut watchdog_tools: Vec<Value> = Vec::new();
    if let Some(defs) = data["watchdog_defs"].as_array() {
        for item in defs {
            if let Some(arr) = item.as_array() {
                if arr.len() == 3 {
                    let name = arr[0].as_str().unwrap_or_default();
                    let defn = arr[1].as_str().unwrap_or_default();
                    let desc = arr[2].as_str().unwrap_or_default();
                    let schema = router_schemas
                        .and_then(|m| m.get(defn))
                        .cloned()
                        .unwrap_or_else(|| json!({"properties": {}, "required": []}));
                    watchdog_tools.push(make_tool(
                        name,
                        desc,
                        schema
                            .get("properties")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                        schema.get("required").cloned().unwrap_or_else(|| json!([])),
                    ));
                }
            }
        }
    }

    Ok(json!({
        "COORDINATOR_TOOLS": coord_tools,
        "COORDINATOR_TOOL_NAMES": coord_tool_names,
        "AWAIT_PROJECT_WORKERS_TOOL": await_tool,
        "ROUTER_TOOL_SCHEMAS": router_tools,
        "WATCHDOG_TOOL_SCHEMAS": watchdog_tools,
    }))
}

/// Render bounded explicit-vertical summary for `web_search`.
pub fn search_render_vertical_section(domains: &[Value]) -> String {
    if domains.is_empty() {
        return String::new();
    }
    let mut lines =
        vec!["**Explicit vertical**: set `vertical='<domain>'` to force one source.".to_string()];
    for d in domains {
        let domain = d.get("domain").and_then(Value::as_str).unwrap_or_default();
        let raw_purpose = d
            .get("purpose")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let mut purpose = raw_purpose.split_whitespace().collect::<Vec<_>>().join(" ");
        let char_count = purpose.chars().count();
        if char_count > VERTICAL_PURPOSE_MAX_CHARS {
            let truncated: String = purpose
                .chars()
                .take(VERTICAL_PURPOSE_MAX_CHARS - 1)
                .collect();
            purpose = format!("{}…", truncated.trim_end());
        }
        let mut line = format!("- `{domain}`");
        if !purpose.is_empty() {
            line.push_str(&format!(" — {purpose}"));
        }
        let gap: Vec<String> = d
            .get("unavailable_types")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|u| u.get("type").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let avail: Vec<String> = d
            .get("available_types")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if !gap.is_empty() && !avail.is_empty() {
            let cred = d
                .get("credential_env")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("a credential");
            let gap_str = gap.join(", ");
            line.push_str(&format!(
                " NOTE: only {} is available right now; {} needs {} to be configured — do NOT use this domain for {} queries.",
                avail.join(", "),
                gap_str,
                cred,
                gap_str
            ));
        }
        lines.push(line);
    }
    lines.join("\n")
}

/// Build the `web_search` schema dynamically from vertical capability metadata.
pub fn search_tool_schema(domains: &[Value]) -> ToolsResult<Value> {
    let static_mods = static_modules_base()?;
    let mut tool = static_mods["search_static"]["base_search"].clone();
    let mut vertical_enum = vec![Value::String("auto".into())];
    for d in domains {
        if let Some(dom) = d.get("domain").and_then(Value::as_str) {
            vertical_enum.push(Value::String(dom.to_string()));
        }
    }
    vertical_enum.push(Value::String("off".into()));
    let vertical_section = search_render_vertical_section(domains);

    if let Some(desc_val) = tool
        .get_mut("function")
        .and_then(|f| f.get_mut("description"))
    {
        if let Some(base) = desc_val.as_str() {
            *desc_val = Value::String(format!("{base}{vertical_section}"));
        }
    }
    if let Some(props) = tool
        .get_mut("function")
        .and_then(|f| f.get_mut("parameters"))
        .and_then(|p| p.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        if let Some(v) = props.get_mut("vertical").and_then(Value::as_object_mut) {
            v.insert("enum".into(), Value::Array(vertical_enum.clone()));
        }
        if let Some(qv) = props
            .get_mut("queries")
            .and_then(|q| q.get_mut("items"))
            .and_then(|i| i.get_mut("properties"))
            .and_then(|p| p.get_mut("vertical"))
            .and_then(Value::as_object_mut)
        {
            qv.insert("enum".into(), Value::Array(vertical_enum));
        }
    }
    Ok(tool)
}

/// Return one of the static tool modules or helper schemas by key.
pub fn static_module_catalog(module: &str) -> ToolsResult<Value> {
    if module == "retained_agents" {
        return crate::tools_catalog::retained_agents::catalog();
    }
    let static_mods = static_modules_base()?;
    static_mods
        .get(module)
        .cloned()
        .ok_or_else(|| ToolsError::value_error(format!("unknown tool catalog module: {module}")))
}

/// Return `poll_static` tools or the coordinator-specific `poll` tool.
pub fn poll_coordinator_tool() -> ToolsResult<Value> {
    let static_mods = static_modules_base()?;
    Ok(static_mods["poll_static"]["coordinator_poll_tool"].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn produce_catalog_injects_limits_and_suffix() {
        let out = produce_catalog(&json!({
            "max_research_direction_chars": 2500,
            "min_research_ideas": 2,
            "max_research_ideas": 15,
            "max_research_seed_papers": 100,
        }))
        .expect("produce_catalog");
        assert_eq!(
            out["PRODUCE_RESEARCH_TOOL"]["function"]["parameters"]["properties"]["direction"]
                ["maxLength"],
            2500
        );
        assert!(out["PRODUCE_VIDEO_TOOL"]["function"]["description"]
            .as_str()
            .unwrap()
            .ends_with(PRODUCER_SUFFIX));
    }

    #[test]
    fn browser_site_tool_bounds_hints() {
        let hints = vec!["github: code host.".to_string()];
        let site = browser_site_tool(&hints).expect("browser_site_tool");
        let desc = site["function"]["description"].as_str().unwrap();
        assert!(desc.contains("github: code host."));
    }

    #[test]
    fn project_retired_and_dir_errors() {
        assert_eq!(project_retired_edit_operation_error(&Value::Null), None);
        assert_eq!(
            project_retired_edit_operation_error(&Value::String("replace".into())),
            None
        );
        assert!(
            project_retired_edit_operation_error(&Value::String("insert_after".into()))
                .unwrap()
                .contains("insert after anchor A")
        );
        let mut args = Map::new();
        args.insert("workdir".into(), json!("/tmp"));
        let err = project_run_command_directory_error(&args).unwrap();
        assert_eq!(err.0, "workdir");
        assert!(err.1.contains("`workdir`"));
    }

    #[test]
    fn search_vertical_section_renders_and_truncates() {
        let sec = search_render_vertical_section(&[json!({
            "domain": "arxiv",
            "purpose": "Academic preprints",
            "available_types": ["id"],
            "unavailable_types": [{"type": "search"}],
            "credential_env": "ARXIV_KEY",
        })]);
        assert!(sec.contains("`arxiv` — Academic preprints"));
        assert!(sec.contains("ARXIV_KEY"));
    }
}
