//! Canonical LLM tool schema definitions and role/headless surface projections
//! for the ToFu scheduler.

use serde_json::{json, Map, Value};

use crate::contract::{
    ROLE_CODE_TASK_TYPES, ROLE_CREATE_TASK_TYPES, ROLE_MANAGE_ACTIONS, ROLE_UPDATABLE_FIELDS,
    SCHEDULABLE_TASK_TYPES, TOOL_UPDATABLE_FIELDS,
};

const ROLE_WITHHELD_TOOLS: [&str; 3] = ["timer_create", "timer_manage", "await_task"];
const ROLE_NAME_MAPS: [&str; 5] = [
    "_toolNamespaceByName",
    "_executableToolNamespaceByName",
    "_toolDiscoveryPolicyByName",
    "_toolScriptSafeByName",
    "_executableToolSearchTextByName",
];

pub fn schedule_tool_create() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "schedule_create",
            "description": concat!(
                "Register a calendar job that fires on a clock. ",
                "Waiters use timer_create. Use local-time five-field cron ",
                "`minute hour day month weekday` for recurrence, or ",
                "`once:YYYY-MM-DD HH:MM` for one run and auto-disable. ",
                "Examples: `*/5 * * * *`, `0 9 * * 1-5`. Cron repeats until ",
                "disabled; max_executions=1 also makes it one-shot. For ",
                "approximate times avoid :00/:30 contention and choose an ",
                "off-minute such as :07; honor an exact user-specified time.\n",
                "Types: command=shell and python=code (either may be disabled by ",
                "deployment), prompt=one LLM call without tools, ",
                "agent=clock-triggered independent polls followed by a visible ",
                "full-tool turn in the target conversation. Use agent for ",
                "monitoring, recurring analysis, or event triggers."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Short human-readable task name."
                    },
                    "schedule": {
                        "type": "string",
                        "description": "Clock cron or once:YYYY-MM-DD HH:MM."
                    },
                    "command": {
                        "type": "string",
                        "description": concat!(
                            "Shell/Python/prompt payload. For agent: required, never ",
                            "empty; the instruction its turn executes when ready. Without ",
                            "condition_command the poll LLM also decides readiness from it."
                        )
                    },
                    "task_type": {
                        "type": "string",
                        "enum": SCHEDULABLE_TASK_TYPES,
                        "description": "command (default), python, prompt, or proactive agent."
                    },
                    "description": {
                        "type": "string",
                        "description": "Optional documentation."
                    },
                    "max_runtime": {
                        "type": "integer",
                        "description": "Max seconds before killing (default 300, not used for 'agent')",
                        "default": 300
                    },
                    "target_conv_id": {
                        "type": "string",
                        "description": concat!(
                            "Required for agent: target conversation ID; use current ",
                            "for this conversation."
                        )
                    },
                    "tools_config": {
                        "type": "object",
                        "description": concat!(
                            "Agent tool settings. Keys: ",
                            "searchMode, fetchEnabled, projectPath, codeExecEnabled, ",
                            "browserEnabled, memoryEnabled, imageGenEnabled. ",
                            "Missing keys inherit target-conversation settings; ",
                            "the model always follows the target conversation."
                        )
                    },
                    "max_executions": {
                        "type": "integer",
                        "description": "Agent auto-disable count; 0=unlimited (default), 1=one-shot.",
                        "default": 0
                    },
                    "expires_at": {
                        "type": "string",
                        "description": "Agent auto-disable ISO datetime."
                    },
                    "condition_command": {
                        "type": "string",
                        "description": concat!(
                            "Agent-only decisive shell predicate, zero-LLM polls: exit 0 ",
                            "(and a condition_regex stdout match, if set) runs command; ",
                            "exit 1 or no match waits; other errors never act, and ",
                            "sustained errors hand readiness to the poll LLM (hybrid). ",
                            "Prefer for deterministic triggers."
                        )
                    },
                    "condition_regex": {
                        "type": "string",
                        "description": concat!(
                            "Agent-only readiness regex over predicate stdout; omit to ",
                            "use exit code 0."
                        )
                    }
                },
                "required": ["name", "schedule", "command"]
            }
        }
    })
}

pub fn schedule_tool_list() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "schedule_list",
            "description": "List all scheduled tasks with their status, next run time, and execution history.",
            "parameters": {
                "type": "object",
                "properties": {
                    "include_disabled": {
                        "type": "boolean",
                        "description": "Include disabled tasks (default false)",
                        "default": false
                    }
                }
            }
        }
    })
}

pub fn schedule_tool_manage() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "schedule_manage",
            "description": concat!(
                "Manage a scheduled task: run immediately, enable/disable, delete, or update.\n",
                "Actions: 'run' (trigger now), 'enable', 'disable', 'delete', 'update', 'log' (view execution log)"
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["run", "enable", "disable", "delete", "update", "log"],
                        "description": "Management action"
                    },
                    "task_id": {
                        "type": "string",
                        "description": "Task ID (not needed for 'log' action)"
                    },
                    "updates": {
                        "type": "object",
                        "description": format!("Fields to update (for 'update' action): {}", TOOL_UPDATABLE_FIELDS.join(", "))
                    }
                },
                "required": ["action"]
            }
        }
    })
}

pub fn await_task_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "await_task",
            "description": concat!(
                "Wait for another conversation's task to finish before continuing. ",
                "Use this when you need to block until a long-running task in another ",
                "conversation completes.\n\n",
                "You can also list all currently active (running) tasks to discover ",
                "which conversations are busy.\n\n",
                "Actions:\n",
                "  'list'  — show all currently running tasks (no task_id needed)\n",
                "  'wait'  — block until the specified task finishes (requires task_id)\n",
                "  'status' — check status of a task without blocking (requires task_id)"
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "wait", "status"],
                        "description": "Action to perform"
                    },
                    "task_id": {
                        "type": "string",
                        "description": "Task ID to wait for or check (not needed for 'list')"
                    },
                    "timeout": {
                        "type": "integer",
                        "description": "Maximum seconds to wait (default 600, max 3600)",
                        "default": 600
                    },
                    "poll_interval": {
                        "type": "integer",
                        "description": "Seconds between status checks (default 5)",
                        "default": 5
                    }
                },
                "required": ["action"]
            }
        }
    })
}

pub fn timer_tool_create() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "timer_create",
            "description": concat!(
                "Start a readiness watcher that injects one continuation. ",
                "For deferred follow-ups. Cron/once jobs use `schedule_create`, and ",
                "`timer_manage` exposes evidence; find either with `search_tools` if ",
                "it is not directly visible. Durable single-shot: return immediately; ",
                "do not wait or poll manually. Survives tasks and server restarts. ",
                "Ready starts a fresh authoritative turn with continuation_message ",
                "and auto-disables when ready.\n",
                "Only self-resolving external conditions (CI/job/file/download), ",
                "never a human-only action such as restarting/redeploying this Tofu ",
                "server; stop and ask the user, verify after they act. Polls are ",
                "independent with no cross-poll history and can use the same search, ",
                "shell, and file tools as this task."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "check_instruction": {
                        "type": "string",
                        "description": concat!(
                            "Optional tool-capable poll LLM instruction: exact target/source, ",
                            "ready/error criteria. Omit only with condition_command."
                        )
                    },
                    "continuation_message": {
                        "type": "string",
                        "description": concat!(
                            "Required user message injected when ready for a full tool-capable turn. ",
                            "Specify the next action."
                        )
                    },
                    "check_command": {
                        "type": "string",
                        "description": "Optional evidence command; output informs but does not decide readiness."
                    },
                    "condition_command": {
                        "type": "string",
                        "description": concat!(
                            "Decisive shell predicate: exit 0 is ready, 1 waits, other exits error; ",
                            "condition_regex matches successful stdout instead. Cheapest zero-LLM ",
                            "for deterministic conditions. With check_instruction: hybrid ",
                            "retains model verification."
                        )
                    },
                    "condition_regex": {
                        "type": "string",
                        "description": concat!(
                            "Readiness regex over successful condition_command stdout; omit to ",
                            "use exit code 0."
                        )
                    },
                    "max_polls": {
                        "type": "integer",
                        "description": "Polls before exhausted; default 120, 0=unlimited (caution).",
                        "default": 120
                    }
                },
                "required": ["continuation_message"]
            }
        }
    })
}

pub fn timer_tool_manage() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "timer_manage",
            "description": concat!(
                "Manage Timer Watchers — cancel, check status, list active timers, ",
                "or view the poll log."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["cancel", "status", "list", "log"],
                        "description": concat!(
                            "'cancel' — cancel an active timer\n",
                            "'status' — get details of a specific timer\n",
                            "'list' — list all timers\n",
                            "'log' — view poll log for a timer"
                        )
                    },
                    "timer_id": {
                        "type": "string",
                        "description": "Timer ID (required for cancel/status/log)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max log entries to return (default 20)",
                        "default": 20
                    }
                },
                "required": ["action"]
            }
        }
    })
}

pub fn all_tool_definitions() -> Value {
    json!({
        "SCHEDULE_TOOL_CREATE": schedule_tool_create(),
        "SCHEDULE_TOOL_LIST": schedule_tool_list(),
        "SCHEDULE_TOOL_MANAGE": schedule_tool_manage(),
        "AWAIT_TASK_TOOL": await_task_tool(),
        "TIMER_TOOL_CREATE": timer_tool_create(),
        "TIMER_TOOL_MANAGE": timer_tool_manage(),
    })
}

fn role_create_schema(role: &str, code_execution: bool) -> Value {
    let wake = if role == "worker" {
        "project_wake (default) wakes your project's Coordinator once (once: only) with your purpose as its note"
    } else {
        "project_wake (default) wakes this conversation, your project's Coordinator, with its purpose as a nonhuman note at each due time"
    };
    let code = if code_execution {
        "; command (shell) and python run code like your run_command, in your project root"
    } else {
        "; code tasks (command, python) need code execution, which you do not hold: delegate a Worker that holds run_command to schedule one"
    };
    let description = format!(
        "Schedule recurring or one-time work on the owner's scheduler, under your own grant. task_type: {wake}; prompt runs one model call without tools{code}. The task records you, your request and its purpose, appears in the owner's scheduled-task list, and runs until the owner, your lead or you stop it, also after your work ends. A retry with the same idempotency_key never schedules twice."
    );
    let types: Vec<&str> = ROLE_CREATE_TASK_TYPES
        .iter()
        .copied()
        .filter(|kind| code_execution || !ROLE_CODE_TASK_TYPES.contains(kind))
        .collect();
    json!({
        "type": "function",
        "function": {
            "name": "schedule_create",
            "description": description,
            "parameters": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": {"type": "string", "description": "Short title the owner and your lead see."},
                    "schedule": {
                        "type": "string",
                        "description": "Local-time five-field cron `minute hour day month weekday`, or once:YYYY-MM-DD HH:MM."
                    },
                    "task_type": {
                        "type": "string",
                        "enum": types,
                        "description": "What runs when due (default project_wake)."
                    },
                    "purpose": {
                        "type": "string",
                        "description": "Required: why this task exists and what it checks, for which request. The owner sees it beside your name; a wake delivers it as its note."
                    },
                    "command": {
                        "type": "string",
                        "description": "The prompt, shell command or Python code that runs; omit for a wake."
                    },
                    "max_runtime": {
                        "type": "integer",
                        "description": "Seconds before a code task is killed (default 300)."
                    },
                    "idempotency_key": {
                        "type": "string",
                        "description": "Stable key of this task; a retry returns the same task."
                    }
                },
                "required": ["name", "schedule", "purpose", "idempotency_key"]
            }
        }
    })
}

fn role_manage_schema(role: &str, owner_delegation_schema: Option<&Value>) -> Value {
    let subject = match role {
        "worker" => "a task you created",
        "coordinator" => "every agent-created task of your project, yours and your Workers'",
        "router" => {
            "every agent-created task of the owner's projects (you lead their Coordinators)"
        }
        _ => "",
    };
    let mut description = format!(
        "Manage a scheduled task you control: {subject}. Actions: disable (pause), enable (resume), delete (cancel), run (fire now), update ({}), log (recent runs). Other tasks are read-only for you; schedule_list marks the ones you control. A refusal changes nothing.",
        ROLE_UPDATABLE_FIELDS.join(", ")
    );
    let mut properties = Map::new();
    properties.insert(
        "action".into(),
        json!({"type": "string", "enum": ROLE_MANAGE_ACTIONS}),
    );
    properties.insert(
        "task_id".into(),
        json!({"type": "string", "description": "Task ID from schedule_list."}),
    );
    properties.insert(
        "updates".into(),
        json!({
            "type": "object",
            "description": format!("For update: {}", ROLE_UPDATABLE_FIELDS.join(", "))
        }),
    );
    if role == "router" {
        description.push_str(
            " The owner's own, service and system tasks (such as the nightly storage backup) accept only disable and enable, under the owner\u{2019}s delegation: pass owner_delegation (the reason and the owner trigger, exactly as restart_server takes them) and idempotency_key. Without the grant it is refused; every call is in the owner's audit log and a retry with the same key never acts twice.",
        );
        if let Some(schema) = owner_delegation_schema {
            properties.insert("owner_delegation".into(), schema.clone());
        }
        properties.insert(
            "idempotency_key".into(),
            json!({"type": "string", "description": "Required with owner_delegation."}),
        );
    }
    json!({
        "type": "function",
        "function": {
            "name": "schedule_manage",
            "description": description,
            "parameters": {
                "type": "object",
                "additionalProperties": false,
                "properties": Value::Object(properties),
                "required": ["action", "task_id"]
            }
        }
    })
}

pub fn role_scheduler_tools(
    role: &str,
    code_execution: bool,
    owner_delegation_schema: Option<&Value>,
) -> Result<Value, String> {
    if !matches!(role, "worker" | "coordinator" | "router") {
        return Err(format!("not a project role: '{role}'"));
    }
    Ok(json!({
        "schedule_create": role_create_schema(role, code_execution),
        "schedule_list": schedule_tool_list(),
        "schedule_manage": role_manage_schema(role, owner_delegation_schema),
    }))
}

fn tool_name(tool: &Value) -> Option<&str> {
    tool.get("function")
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
}

fn project_catalog(catalog: &[Value], projected: &Map<String, Value>) -> Vec<Value> {
    let mut result = Vec::with_capacity(catalog.len());
    for tool in catalog {
        let name = tool_name(tool);
        if name.is_some_and(|n| ROLE_WITHHELD_TOOLS.contains(&n)) {
            continue;
        }
        if let Some(replacement) = name.and_then(|n| projected.get(n)) {
            result.push(replacement.clone());
        } else {
            result.push(tool.clone());
        }
    }
    result
}

/// Project a project role's scheduler surface onto `cfg_updates` and `tools`.
pub fn project_role_scheduler_surface(
    cfg: &Value,
    tools: &[Value],
    role: &str,
    owner_delegation_schema: Option<&Value>,
) -> Result<Value, String> {
    let admitted = cfg
        .get("_executableToolCatalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(tools);
    let code_execution = admitted.iter().any(|t| tool_name(t) == Some("run_command"));
    let projected_val = role_scheduler_tools(role, code_execution, owner_delegation_schema)?;
    let projected = projected_val.as_object().cloned().unwrap_or_default();

    let mut cfg_updates = Map::new();
    if let Some(exec_catalog) = cfg.get("_executableToolCatalog").and_then(Value::as_array) {
        cfg_updates.insert(
            "_executableToolCatalog".into(),
            Value::Array(project_catalog(exec_catalog, &projected)),
        );
    }
    if let Some(docs) = cfg
        .get("_toolContractDocumentsByName")
        .and_then(Value::as_object)
    {
        let mut next_docs = Map::new();
        for (name, val) in docs {
            if ROLE_WITHHELD_TOOLS.contains(&name.as_str()) {
                continue;
            }
            if let (Some(schema), Some(doc_obj)) = (projected.get(name), val.as_object()) {
                let mut doc = doc_obj.clone();
                if let Some(function) = schema.get("function") {
                    if let Some(params) = function.get("parameters") {
                        doc.insert("arguments_schema".into(), params.clone());
                    }
                    if let Some(desc) = function.get("description") {
                        doc.insert("summary".into(), desc.clone());
                        doc.insert("help".into(), desc.clone());
                    }
                }
                next_docs.insert(name.clone(), Value::Object(doc));
            } else {
                next_docs.insert(name.clone(), val.clone());
            }
        }
        cfg_updates.insert(
            "_toolContractDocumentsByName".into(),
            Value::Object(next_docs),
        );
    }
    for key in ROLE_NAME_MAPS {
        if let Some(map) = cfg.get(key).and_then(Value::as_object) {
            let filtered: Map<String, Value> = map
                .iter()
                .filter(|(k, _)| !ROLE_WITHHELD_TOOLS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            cfg_updates.insert(key.into(), Value::Object(filtered));
        }
    }
    if let Some(req) = cfg
        .get("_requiredDirectToolNames")
        .and_then(Value::as_array)
    {
        let filtered: Vec<Value> = req
            .iter()
            .filter(|v| !v.as_str().is_some_and(|n| ROLE_WITHHELD_TOOLS.contains(&n)))
            .cloned()
            .collect();
        cfg_updates.insert("_requiredDirectToolNames".into(), Value::Array(filtered));
    }

    let projected_tools = project_catalog(tools, &projected);
    Ok(json!({
        "tools": projected_tools,
        "cfg_updates": Value::Object(cfg_updates),
    }))
}

pub fn schedule_tools_without_current_conversation(tools: &[Value], reason: &str) -> Vec<Value> {
    let mut projected = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = tool_name(tool);
        if name == Some("timer_create") {
            continue;
        }
        if name == Some("schedule_create") {
            let mut copy = tool.clone();
            if let Some(target_prop) = copy
                .get_mut("function")
                .and_then(|f| f.get_mut("parameters"))
                .and_then(|p| p.get_mut("properties"))
                .and_then(|pr| pr.get_mut("target_conv_id"))
                .and_then(Value::as_object_mut)
            {
                target_prop.insert(
                    "description".into(),
                    Value::String(format!(
                        "Required for agent: an existing conversation ID. `current` is unavailable: {reason}."
                    )),
                );
            }
            projected.push(copy);
        } else {
            projected.push(tool.clone());
        }
    }
    projected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_preserve_core_contracts() {
        let create = schedule_tool_create();
        assert_eq!(create["function"]["name"], "schedule_create");
        assert_eq!(
            create["function"]["parameters"]["required"],
            json!(["name", "schedule", "command"])
        );
        let timer = timer_tool_create();
        assert_eq!(
            timer["function"]["parameters"]["required"],
            json!(["continuation_message"])
        );
        assert!(timer["function"]["parameters"]["properties"]
            .get("poll_interval")
            .is_none());
    }

    #[test]
    fn role_projection_filters_withheld_tools_and_respects_code_execution() {
        let without = role_scheduler_tools("worker", false, None).unwrap();
        assert_eq!(
            without["schedule_create"]["function"]["parameters"]["properties"]["task_type"]["enum"],
            json!(["project_wake", "prompt"])
        );
        let with_code = role_scheduler_tools("worker", true, None).unwrap();
        assert_eq!(
            with_code["schedule_create"]["function"]["parameters"]["properties"]["task_type"]
                ["enum"],
            json!(["project_wake", "prompt", "command", "python"])
        );
    }
}
