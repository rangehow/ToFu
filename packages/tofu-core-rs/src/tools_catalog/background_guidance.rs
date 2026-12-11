//! Background-command guidance projection from the live executable catalog.
//!
//! Mirrors `packages/tofu-core-rs/src/tools_catalog` byte-for-byte.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::tools_catalog::contracts::tool_schema_name;

pub const POLL_WAIT_CAP_S: u64 = 1500;
pub const AUTO_BACKGROUND_AFTER_S: u64 = 120;

pub const RUN_COMMAND_STOP: &str =
    "runs until it finishes, the user stops it, or you stop a backgrounded one with `kill`.";
pub const RUN_COMMAND_HANDOFF: &str =
    "A command still running after 120 s, or when a new message arrives, moves to the background and returns a `bg_*` handle; results arrive automatically. ";
const STOP_WITHOUT_CONTROL: &str = "runs until it finishes or the user stops it.";
const RUN_HANDOFF: &str =
    "A command still running after 120 s moves to the background and returns a `bg_*` handle; its result reaches your next step once it finishes, or `poll` waits for it. ";
const PULL_HANDOFF: &str =
    "A command still running after 120 s moves to the background and returns a `bg_*` handle; collect its result with `poll` before you finish. ";
const BACKGROUND_INTRO: &str =
    "Start in background and return a command_id handle. Completion is delivered automatically — end the turn or do other work. ";
const RUN_INTRO: &str =
    "Start in background and return a command_id handle. Its result reaches your next step once it finishes; nothing delivers it after this run returns. ";
const PULL_ONLY_INTRO: &str =
    "Start in background and return a command_id handle. Nothing delivers its completion to this task automatically. ";
const BACKGROUND_CONTROLS: &str = "`poll` reads its status or waits for it; `kill` stops it.";
const POLL_DELIVERY_PROMISE: &str =
    " Background command completions are also delivered automatically, so only wait when there is nothing else to do.";
const RUN_POLL_DELIVERY: &str =
    " Background command completions also reach your next step while this run continues, so only wait when there is nothing else to do.";
const BACKGROUND_UNAVAILABLE: &str =
    "Unavailable: this request has no saved conversation, so nothing it starts may outlive the response. Omit it: a command still running after 120 s moves to the background on its own and is stopped when the response ends.";

const RUN_REPLACEMENTS: &[(&str, &str)] = &[
    (RUN_COMMAND_HANDOFF, RUN_HANDOFF),
    (BACKGROUND_INTRO, RUN_INTRO),
    (POLL_DELIVERY_PROMISE, RUN_POLL_DELIVERY),
];

const PULL_REPLACEMENTS: &[(&str, &str)] = &[
    (RUN_COMMAND_HANDOFF, PULL_HANDOFF),
    (RUN_HANDOFF, PULL_HANDOFF),
    (BACKGROUND_INTRO, PULL_ONLY_INTRO),
    (RUN_INTRO, PULL_ONLY_INTRO),
    (POLL_DELIVERY_PROMISE, ""),
    (RUN_POLL_DELIVERY, ""),
];

const POLL_LEAF_PROSE: &[(&str, &str)] = &[
    (
        "background shell commands (bg_* handles from run_command), swarm sub-agents from spawn_agents, or tasks running in other conversations",
        "background shell commands you started (bg_* handles from your run_command calls); handles of other agents, tasks and commands are refused",
    ),
    (
        "With no id, returns a snapshot of everything currently running.",
        "With no id, lists your background commands.",
    ),
    (
        "a bg_* command id, a swarm agent id, or a task id",
        "a bg_* command id you started",
    ),
    (
        "With multiple command ids or multiple swarm-agent ids:",
        "With multiple command ids:",
    ),
];

const KILL_LEAF_PROSE: &[(&str, &str)] = &[
    (
        "a bg_* background command (its process tree receives SIGTERM then SIGKILL) or a RUNNING swarm sub-agent",
        "a bg_* background command you started (its process tree receives SIGTERM then SIGKILL); other handles are refused",
    ),
    (
        "Tasks in other conversations cannot be killed from here; use that conversation's Stop control. ",
        "",
    ),
    (
        "a bg_* command id or a swarm agent id",
        "a bg_* command id you started",
    ),
];

pub fn result_controls(catalog: &[Value]) -> HashSet<String> {
    let mut names = HashSet::new();
    for tool in catalog {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        let func = obj
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(obj);
        if let Some(name) = func.get("name").and_then(Value::as_str) {
            if name == "poll" || name == "kill" {
                names.insert(name.to_string());
            }
        }
    }
    names
}

fn control_guidance(controls: &HashSet<String>, delivery: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if controls.contains("poll") {
        let advice = match delivery {
            "conversation" => "Call `poll` with this command ID and `wait_s` to read its status or wait mid-turn.",
            "run" => "Call `poll` with this command ID and `wait_s` to wait for it; a blocking wait returns as soon as it finishes, so collect it before you finish.",
            _ => "Call `poll` with this command ID and `wait_s` to read its status or wait for it; collect its result before you finish.",
        };
        parts.push(advice);
    }
    if controls.contains("kill") {
        parts.push("Use `kill` with this command ID to stop it.");
    } else {
        parts.push("If stopping is needed, return the command ID to the parent or operator; this task has no stop control.");
    }
    if !controls.contains("poll") {
        if delivery == "conversation" {
            parts.push("No result control is authorized here; its completion is delivered automatically, so wait for it or return the command ID to the parent or operator for handling.");
        } else {
            parts.push("No result control is authorized here; return the command ID to the parent or operator for handling.");
        }
    }
    if !(controls.len() == 2 && controls.contains("poll") && controls.contains("kill")) {
        parts.push("Do not emulate unavailable controls.");
    }
    parts.join(" ")
}

pub fn background_command_guidance(
    authority_catalog: &[Value],
    delivery: &str,
    outlives_run: bool,
    ends_with_response: bool,
) -> String {
    let controls = result_controls(authority_catalog);
    if delivery == "conversation" {
        return format!(
            "Its completion will be shown in the conversation. After all pending commands finish, their results are reviewed together automatically. Do other work or end this turn for automatic delivery. {}",
            control_guidance(&controls, delivery)
        );
    }
    if delivery == "run" {
        let mut receipt = format!(
            "Its result reaches your next step once it finishes; nothing delivers it after this run returns. {}",
            control_guidance(&controls, delivery)
        );
        if ends_with_response {
            receipt
                .push_str(" A command still running when this request's response ends is stopped.");
            return receipt;
        }
        if outlives_run {
            receipt.push_str(
                " A command still running when this run returns keeps running, so a service you started stays up.",
            );
            return receipt;
        }
        return receipt;
    }
    format!(
        "No conversation completion delivery is available. {}",
        control_guidance(&controls, delivery)
    )
}

pub fn background_wait_cap_advice(command_id: &str, delivery: &str) -> String {
    let repr = format_python_str_repr(command_id);
    if delivery == "conversation" {
        return format!(
            "Use poll(id={repr}, wait_s={POLL_WAIT_CAP_S}) only when no useful work remains, or end the turn — completion is delivered automatically."
        );
    }
    if delivery == "run" {
        return format!(
            "Call poll(id={repr}, wait_s={POLL_WAIT_CAP_S}) again to keep waiting, or do other work: its result reaches your next step once it finishes, but nothing delivers it after this run returns."
        );
    }
    format!(
        "Call poll(id={repr}, wait_s={POLL_WAIT_CAP_S}) again to keep waiting, or do other work and poll it before you finish; nothing delivers its completion to this task automatically."
    )
}

fn format_python_str_repr(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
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

fn replace_all(value: &Value, replacements: &[(&str, &str)]) -> Value {
    match value {
        Value::String(s) => {
            let mut out = s.clone();
            for &(old, new) in replacements {
                out = out.replace(old, new);
            }
            Value::String(out)
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), replace_all(v, replacements));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| replace_all(item, replacements))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn leaf_prose(name: &str) -> Option<&'static [(&'static str, &'static str)]> {
    match name {
        "poll" => Some(POLL_LEAF_PROSE),
        "kill" => Some(KILL_LEAF_PROSE),
        _ => None,
    }
}

pub fn project_leaf_worker_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            let name = tool_schema_name(tool);
            match leaf_prose(&name) {
                Some(repls) => replace_all(tool, repls),
                None => tool.clone(),
            }
        })
        .collect()
}

pub fn project_leaf_worker_documents(documents_by_name: &Value) -> Value {
    let Some(map) = documents_by_name.as_object() else {
        return documents_by_name.clone();
    };
    let mut out = Map::with_capacity(map.len());
    for (name, doc) in map {
        let projected = match leaf_prose(name) {
            Some(repls) => replace_all(doc, repls),
            None => doc.clone(),
        };
        out.insert(name.clone(), projected);
    }
    Value::Object(out)
}

fn project_without_subagents(fn_map: &mut Map<String, Value>) {
    let name = fn_map
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let rules: &[(&str, &str, &str)] = match name.as_str() {
        "poll" => &[
            (
                "description",
                "swarm sub-agents from spawn_agents, or ",
                "or ",
            ),
            (
                "id",
                "a bg_* command id, a swarm agent id, or a task id",
                "a bg_* command id or a task id",
            ),
            (
                "mode",
                "With multiple command ids or multiple swarm-agent ids:",
                "With multiple command ids:",
            ),
        ],
        "kill" => &[
            ("description", " or a RUNNING swarm sub-agent", ""),
            (
                "id",
                "a bg_* command id or a swarm agent id",
                "a bg_* command id",
            ),
        ],
        _ => &[],
    };
    for &(field, old, new) in rules {
        if field == "description" {
            if let Some(Value::String(desc)) = fn_map.get_mut("description") {
                *desc = desc.replace(old, new);
            }
        } else if let Some(prop_desc) = fn_map
            .get("parameters")
            .and_then(Value::as_object)
            .and_then(|p| p.get("properties"))
            .and_then(Value::as_object)
            .and_then(|props| props.get(field))
            .and_then(Value::as_object)
            .and_then(|prop| prop.get("description"))
            .and_then(Value::as_str)
            .map(String::from)
        {
            if let Some(prop) = fn_map
                .get_mut("parameters")
                .and_then(Value::as_object_mut)
                .and_then(|p| p.get_mut("properties"))
                .and_then(Value::as_object_mut)
                .and_then(|props| props.get_mut(field))
                .and_then(Value::as_object_mut)
            {
                prop.insert(
                    "description".into(),
                    Value::String(prop_desc.replace(old, new)),
                );
            }
        }
    }
}

pub fn project_no_saved_conversation_tools(tools: &[Value]) -> Vec<Value> {
    let mut projected = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = tool_schema_name(tool);
        if !matches!(name.as_str(), "run_command" | "poll" | "kill") {
            projected.push(tool.clone());
            continue;
        }
        let mut copy = replace_all(tool, RUN_REPLACEMENTS);
        let target = if copy.get("function").is_some_and(Value::is_object) {
            copy.get_mut("function").and_then(Value::as_object_mut)
        } else {
            copy.as_object_mut()
        };
        if let Some(fn_map) = target {
            if name == "run_command" {
                if let Some(bg) = fn_map
                    .get_mut("parameters")
                    .and_then(Value::as_object_mut)
                    .and_then(|p| p.get_mut("properties"))
                    .and_then(Value::as_object_mut)
                    .and_then(|props| props.get_mut("background"))
                    .and_then(Value::as_object_mut)
                {
                    bg.insert(
                        "description".into(),
                        Value::String(BACKGROUND_UNAVAILABLE.into()),
                    );
                }
            } else {
                project_without_subagents(fn_map);
            }
        }
        projected.push(copy);
    }
    projected
}

pub fn project_run_completion_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            let name = tool_schema_name(tool);
            if matches!(name.as_str(), "run_command" | "poll") {
                replace_all(tool, RUN_REPLACEMENTS)
            } else {
                tool.clone()
            }
        })
        .collect()
}

pub fn project_pull_only_completion_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            let name = tool_schema_name(tool);
            if matches!(name.as_str(), "run_command" | "poll") {
                replace_all(tool, PULL_REPLACEMENTS)
            } else {
                tool.clone()
            }
        })
        .collect()
}

pub fn project_pull_only_completion_documents(documents_by_name: &Value) -> Value {
    let Some(map) = documents_by_name.as_object() else {
        return documents_by_name.clone();
    };
    let mut out = Map::with_capacity(map.len());
    for (name, doc) in map {
        let projected = if matches!(name.as_str(), "run_command" | "poll") {
            replace_all(doc, PULL_REPLACEMENTS)
        } else {
            doc.clone()
        };
        out.insert(name.clone(), projected);
    }
    Value::Object(out)
}

fn project_text(text: &str, controls: &HashSet<String>) -> String {
    let stop = if controls.contains("kill") {
        RUN_COMMAND_STOP
    } else {
        STOP_WITHOUT_CONTROL
    };
    let mut out = text
        .replace(RUN_COMMAND_STOP, stop)
        .replace(STOP_WITHOUT_CONTROL, stop);
    if !controls.contains("poll") {
        out = out.replace(RUN_HANDOFF, "").replace(PULL_HANDOFF, "");
    }
    let has_both = controls.len() == 2 && controls.contains("poll") && controls.contains("kill");
    for (intro, delivery) in [
        (BACKGROUND_INTRO, "conversation"),
        (RUN_INTRO, "run"),
        (PULL_ONLY_INTRO, "poll"),
    ] {
        if out.starts_with(intro) {
            let tail = if has_both {
                BACKGROUND_CONTROLS.to_string()
            } else {
                control_guidance(controls, delivery)
            };
            return format!("{intro}{tail}");
        }
    }
    let advice = if has_both {
        BACKGROUND_CONTROLS.to_string()
    } else {
        control_guidance(controls, "conversation")
    };
    out.replace(BACKGROUND_CONTROLS, &advice)
}

fn project_parameters(parameters: Option<&mut Value>, controls: &HashSet<String>) {
    let Some(bg) = parameters
        .and_then(Value::as_object_mut)
        .and_then(|p| p.get_mut("properties"))
        .and_then(Value::as_object_mut)
        .and_then(|props| props.get_mut("background"))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if let Some(desc) = bg
        .get("description")
        .and_then(Value::as_str)
        .map(String::from)
    {
        bg.insert(
            "description".into(),
            Value::String(project_text(&desc, controls)),
        );
    }
}

pub fn project_background_tool_guidance(
    tools: &[Value],
    authority_catalog: &[Value],
) -> Vec<Value> {
    let controls = result_controls(authority_catalog);
    let mut projected = Vec::with_capacity(tools.len());
    for tool in tools {
        let is_run_cmd = tool
            .as_object()
            .map(|o| {
                let fn_obj = o.get("function").and_then(Value::as_object).unwrap_or(o);
                fn_obj.get("name").and_then(Value::as_str) == Some("run_command")
            })
            .unwrap_or(false);
        if !is_run_cmd {
            projected.push(tool.clone());
            continue;
        }
        let mut copy = tool.clone();
        let fn_obj = if copy.get("function").is_some_and(Value::is_object) {
            copy.get_mut("function").and_then(Value::as_object_mut)
        } else {
            copy.as_object_mut()
        };
        if let Some(fn_map) = fn_obj {
            if let Some(desc) = fn_map
                .get("description")
                .and_then(Value::as_str)
                .map(String::from)
            {
                fn_map.insert(
                    "description".into(),
                    Value::String(project_text(&desc, &controls)),
                );
            }
            project_parameters(fn_map.get_mut("parameters"), &controls);
        }
        projected.push(copy);
    }
    projected
}

pub fn project_background_search_document(document: &Value, authority_catalog: &[Value]) -> Value {
    let controls = result_controls(authority_catalog);
    let has_both = controls.len() == 2 && controls.contains("poll") && controls.contains("kill");
    if document.get("name").and_then(Value::as_str) != Some("run_command") || has_both {
        return document.clone();
    }
    let mut projected = document.clone();
    if let Some(map) = projected.as_object_mut() {
        for key in ["summary", "help"] {
            if let Some(val) = map.get(key).and_then(Value::as_str).map(String::from) {
                map.insert(key.into(), Value::String(project_text(&val, &controls)));
            }
        }
        project_parameters(map.get_mut("arguments_schema"), &controls);
    }
    projected
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn background_guidance_without_kill() {
        let catalog = vec![json!({"type": "function", "function": {"name": "poll"}})];
        let g = background_command_guidance(&catalog, "conversation", false, false);
        assert!(g.contains("Call `poll`"));
        assert!(g.contains("this task has no stop control"));
        assert!(g.contains("Do not emulate unavailable controls."));
    }
}
