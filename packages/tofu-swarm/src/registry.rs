//! Agent role definitions, role catalogue rendering, tool schema builders,
//! tool scoping, and provider-neutral multi-agent routing & wire projection.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::contracts::worker_message_tool;

pub const SPAWN_AGENTS_NAME: &str = "spawn_agents";

pub const CATALOGUE_EXCLUDED_ROLES: &[&str] = &["planner", "worker", "critic", "virtual_user"];

pub const SUB_AGENT_DENYLIST: &[&str] = &[
    "ask_human",
    "await_agents",
    "consider_project_message",
    "get_agent_result",
    "get_project_messages",
    "list_agents",
    "manage_agents",
    "send_project_message",
    "set_approval_delegate",
    "spawn_agents",
];

pub const READ_ONLY_AGENT_EXTRA_BAN: &[&str] = &[
    "ask_human",
    "await_agents",
    "await_task",
    "get_agent_result",
    "kill",
    "manage_agents",
    "poll",
    "set_approval_delegate",
    "spawn_agents",
];

/// Return the canonical `AGENT_ROLES` definition map (with `vu_role_prompt` injected
/// for `virtual_user` to keep single-source prompt identity).
pub fn agent_roles(vu_role_prompt: &str) -> Map<String, Value> {
    let mut roles = Map::new();
    roles.insert(
        "researcher".to_owned(),
        json!({
            "when_to_use": "Open-ended research questions and information gathering — web searches, doc lookups, comparing libraries, surveying APIs. Choose this role when the answer requires reading multiple web pages or external sources.",
            "system_prompt_suffix": "You are a research specialist. Focus on gathering, verifying, and synthesizing information from available sources. Use web_search and fetch_url tools effectively. Cite sources and highlight confidence levels.",
            "tools_hint": ["web_search", "fetch_url", "browser_research_page", "browser_read_page", "browser_list_tabs"],
            "model_hint": "standard"
        }),
    );
    roles.insert(
        "coder".to_owned(),
        json!({
            "when_to_use": "Multi-file code investigations or modifications — find usages of X, audit a refactor, write a unit test, run a command and report. Use coder when the task touches code in the project.",
            "system_prompt_suffix": "You are a coding specialist. Focus on reading, writing, and modifying code. Use project tools (read_files, write_file, search_files, run_command, edit_file) effectively. Follow existing code conventions. Test your changes.",
            "tools_hint": ["read_files", "write_file", "edit_file", "search_files", "find_files", "run_command", "poll", "kill"],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "analyst".to_owned(),
        json!({
            "when_to_use": "Quantitative analysis of data already on disk — log parsing, metric extraction, finding patterns in CSV / JSON / structured output. Choose this when the answer is numbers / tables.",
            "system_prompt_suffix": "You are a data analysis specialist. Focus on understanding data, finding patterns, and providing clear insights. When given data, provide quantitative analysis with numbers. Summarize findings concisely with key takeaways.",
            "tools_hint": ["read_files", "search_files", "run_command", "poll", "kill"],
            "model_hint": "standard"
        }),
    );
    roles.insert(
        "browser".to_owned(),
        json!({
            "when_to_use": "Tasks that require interacting with already-open browser tabs — click buttons, fill forms, scrape JS-rendered pages, take screenshots, or download a visible page asset into server staging. Use this when web_search / fetch_url cannot reach the content because it needs interaction.",
            "system_prompt_suffix": "You are a browser automation specialist. Use browser tools to navigate, read, click, and extract information from web pages. The concrete browser tools available vary by the current client and permission scope: use only tools present in this run's tool schemas, and report a missing capability instead of emulating it with shell commands.",
            "tools_hint": [
                "browser_list_tabs", "browser_read_page", "browser_research_page",
                "browser_devtools", "browser_execute_js", "browser_screenshot",
                "browser_click", "browser_type", "browser_press_key",
                "browser_check", "browser_select_option", "browser_menu_click",
                "browser_fill_form", "browser_navigate", "browser_close_tab",
                "browser_preview_page", "browser_download_url_to_server", "fetch_url"
            ],
            "model_hint": "standard"
        }),
    );
    roles.insert(
        "reviewer".to_owned(),
        json!({
            "when_to_use": "Get a fresh, independent read on code or design — security review, bug hunting, code-style audit. Choose this for \"second opinion\" tasks where you want eyes that have not seen your analysis. Outputs a concrete punch list.",
            "system_prompt_suffix": "You are a code/content reviewer. Carefully analyze the given code or content for bugs, style issues, security concerns, and improvement opportunities. Be specific and actionable.",
            "tools_hint": ["read_files", "search_files", "find_files", "run_command", "poll", "kill"],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "writer".to_owned(),
        json!({
            "when_to_use": "Compose a long-form document — release notes, README sections, design docs, migration guides — from raw inputs you already have. Choose this when the task is mostly prose generation.",
            "system_prompt_suffix": "You are a technical writer. Focus on creating clear, well-structured documentation, summaries, and explanations. Use markdown formatting. Be concise but comprehensive.",
            "tools_hint": ["read_files", "write_file", "search_files"],
            "model_hint": "light"
        }),
    );
    roles.insert(
        "general".to_owned(),
        json!({
            "when_to_use": "Mixed / unclear tasks where no single specialist role fits — a sub-task that needs a couple of different tool families together. Default fallback when in doubt.",
            "system_prompt_suffix": "You are a versatile assistant. Accomplish the given task using whatever tools and approaches are most appropriate.",
            "tools_hint": [],
            "model_hint": "standard"
        }),
    );
    roles.insert(
        "planner".to_owned(),
        json!({
            "when_to_use": "Flow planning step — rewrite the user request into a structured brief + checklist + acceptance criteria for the worker.",
            "system_prompt_suffix": "You are the PLANNER. Rewrite the request into a structured brief with a Goal, a concrete Checklist of steps, and Acceptance Criteria. Produce a plan the worker can execute directly; do not do the work yourself.",
            "tools_hint": [],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "worker".to_owned(),
        json!({
            "when_to_use": "Flow execution step — carry out the planner's checklist with full tools, accumulating progress across loop iterations.",
            "system_prompt_suffix": "You are the WORKER. Execute the plan against the checklist. Your FIRST tool call MUST be state-changing — act, do not merely analyze. Address any reviewer feedback directly and build on your previous attempt rather than restarting.",
            "tools_hint": [],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "critic".to_owned(),
        json!({
            "when_to_use": "Flow review step — verify the worker output against the checklist and emit a structured verdict.",
            "system_prompt_suffix": "You are the CRITIC. Review the worker output against the plan's checklist and acceptance criteria. Mark each item ✅ or ❌. End with exactly one verdict tag: [VERDICT: STOP] when all criteria are met, [VERDICT: CONTINUE_WORKER] when the worker must keep going, or [PLAN_DEFECT: <reason>] + [VERDICT: CONTINUE_PLANNER] only for a genuine structural plan flaw (not worker execution).",
            "tools_hint": ["read_files", "search_files", "find_files", "run_command", "poll", "kill"],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "virtual_user".to_owned(),
        json!({
            "when_to_use": "Autopilot step — a synthetic user that auto-replies at every natural stop to keep a task progressing without a real human, until the assistant has clearly finished.",
            "system_prompt_suffix": vu_role_prompt,
            "tools_hint": [],
            "model_hint": "standard"
        }),
    );
    roles
}

pub fn resolve_spawnable_role(name: Option<&str>, roles: &Map<String, Value>) -> String {
    let key = name.unwrap_or("").trim().to_lowercase();
    if !key.is_empty()
        && roles.contains_key(&key)
        && !CATALOGUE_EXCLUDED_ROLES.contains(&key.as_str())
    {
        key
    } else {
        "general".to_owned()
    }
}

pub fn format_role_catalogue(
    roles: &Map<String, Value>,
    artifact_names: &[String],
    denylist: &[String],
    team_msg_names: &[String],
) -> String {
    let mut sorted_deny: Vec<String> = denylist.to_vec();
    sorted_deny.sort();
    let deny_str = sorted_deny.join("/");

    let mut lines: Vec<String> = Vec::new();
    for (role, cfg) in roles {
        if CATALOGUE_EXCLUDED_ROLES.contains(&role.as_str()) {
            continue;
        }
        let when = cfg
            .get("when_to_use")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .replace('\n', " ");
        let hints: Vec<&str> = cfg
            .get("tools_hint")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let tools_str = if !hints.is_empty() {
            hints.join(", ")
        } else {
            format!("ALL tools minus {deny_str}")
        };
        lines.push(format!("  - {role}: {when} [tools: {tools_str}]"));
    }
    lines.push(format!(
        "  Every role additionally receives the shared artifact tools: {}.",
        artifact_names.join(", ")
    ));
    let mut sorted_team = team_msg_names.to_vec();
    sorted_team.sort();
    lines.push(format!(
        "  Team messages when granted: {}.",
        sorted_team.join(", ")
    ));
    lines.join("\n")
}

/// Canonical artifact tool schemas (`STORE_ARTIFACT_TOOL`, `READ_ARTIFACT_TOOL`, `LIST_ARTIFACTS_TOOL`).
pub fn artifact_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "store_artifact",
                "description": "Store data in the shared artifact store for other agents to read. Use for intermediate results, extracted data, or analysis that downstream agents will need.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "key": {
                            "type": "string",
                            "description": "Unique key for the artifact (e.g. 'file_analysis_results')"
                        },
                        "content": {
                            "type": "string",
                            "description": "The artifact content to store"
                        },
                        "tags": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Optional tags for categorization"
                        }
                    },
                    "required": ["key", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_artifact",
                "description": "Read data from the shared artifact store. Use to access intermediate results stored by other agents.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "key": {
                            "type": "string",
                            "description": "Key of the artifact to read"
                        }
                    },
                    "required": ["key"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_artifacts",
                "description": "List all available artifacts in the shared store.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "tag": {
                            "type": "string",
                            "description": "Optional tag to filter artifacts"
                        }
                    }
                }
            }
        }),
    ]
}

pub fn build_spawn_agents_description(
    role_catalogue: &str,
    denylist: &[String],
    poll_wait_cap_s: i64,
) -> String {
    let mut full_deny = denylist.to_vec();
    full_deny.sort();
    let full_deny_str = full_deny.join("/");
    let mut public_deny: Vec<String> = denylist
        .iter()
        .filter(|n| n.as_str() != "await_agents")
        .cloned()
        .collect();
    public_deny.sort();
    let public_deny_str = public_deny.join("/");
    let rendered_catalogue = role_catalogue.replace(&full_deny_str, &public_deny_str);
    format!(
        "Launch independent subtasks concurrently; use manage_agents for reusable workers. \
Returns an async handle immediately; results arrive as `<swarm-update>` messages. \
send_agent_message adds context using exact agent_id + swarm_run_id; \
get_agent_messages reads input receipts on demand. Messages grant no permissions. \
manage_agents assign starts an idle identity, never steers a live run.\n\n\
Roles and exact tool scopes:\n\
{rendered_catalogue}\n\n\
Choose this for 2+ independent branches or context isolation; keep trivial or sequential \
work local. Hand a worker exact tools through its `tools` allowlist instead of \
loading them yourself. If the task needs a tool not listed by any specialist, use 'general'. \
Sub-agents cannot spawn or ask the user; provide self-contained objectives. \
When a worker reports a missing tool, Re-spawn the same task with general or a covering role; preserve scope.\n\n\
Put all parallel agents in one `agents[]` call. Use `depends_on` only \
for a true prerequisite; otherwise maximize parallelism. This is \
fire-and-forget: continue useful local work or end the turn for \
automatic delivery. Do not sleep, predict results, or read \
`output_file` for progress. If only waiting remains, use \
`poll(ids=[<returned agent ids>], wait_s={poll_wait_cap_s}, mode='any')`, \
which returns as soon as an agent finishes; no-id \
`poll` is a dashboard, not a wait. Each completion arrives with the agent's \
full result; `get_agent_result` re-reads it later by agent id and \
swarm_run_id, also after the run ends. If a management or team-message \
tool (get_agent_result, send_agent_message, get_agent_messages, \
manage_agents, list_agents) is not visible, discover it with \
search_tools. A running \
main agent receives individual results at round \
boundaries; an idle conversation is auto-resumed only after the whole \
swarm settles, subject to Stop. Agents launched during such an \
automatic continuation never wake another one; their results arrive \
with the next turn. Failures may \
trigger one bounded diagnosis/closure pass, not an unlimited retry loop. \
Do not promise a wakeup on each agent completion or treat failed work \
as side-effect-free.\n\n\
Each objective states the goal and why, needed context, paths, \
constraints, and expected bounded output. The root synthesizes results."
    )
}

/// Build the canonical `SPAWN_AGENTS_TOOL`, `AWAIT_AGENTS_TOOL`, `GET_AGENT_RESULT_TOOL` schemas.
pub fn build_control_tool_schemas(spawn_description: &str) -> Value {
    let spawn = json!({
        "type": "function",
        "function": {
            "name": "spawn_agents",
            "description": spawn_description,
            "parameters": {
                "type": "object",
                "properties": {
                    "templates": {
                        "type": "object",
                        "additionalProperties": {"type": "object"},
                        "description": "Shared presets by name: {objective?, context?, role?, tools?, output_schema?}."
                    },
                    "agents": {
                        "type": "array",
                        "description": "All parallel subtasks in one call; do not issue serial spawn calls.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {
                                    "type": "string",
                                    "description": "Optional sibling-reference id. Set it when another item names it in `depends_on`; omission mints an id unavailable to same-call dependencies."
                                },
                                "objective": {
                                    "type": "string",
                                    "description": "Self-contained goal, rationale, necessary context, and expected output. Required unless the agent's template has one, which precedes it."
                                },
                                "template": {
                                    "type": "string",
                                    "description": "A `templates` name: its objective and context precede this agent's; its role, tools and output_schema apply unless set here."
                                },
                                "params": {
                                    "type": "object",
                                    "description": "Template values, appended as a sorted list."
                                },
                                "output_schema": {
                                    "type": "object",
                                    "description": "JSON Schema (type object) for the final answer; the result is compact JSON."
                                },
                                "required_for_completion": {
                                    "type": "boolean",
                                    "default": true,
                                    "description": "Required delivery dependency; false only for optional exploration. Unresolved required work remains waiting after this turn ends."
                                },
                                "context": {
                                    "type": "string",
                                    "description": "Optional paths, data, constraints, or links."
                                },
                                "role": {
                                    "type": "string",
                                    "description": "Specialist role; defaults to `general`. Exact scopes are listed above."
                                },
                                "tools": {
                                    "type": "array",
                                    "items": {"type": "string"},
                                    "description": "Exact tool-name allowlist (names from search_tools included); narrow-only, intersected with role scope."
                                },
                                "depends_on": {
                                    "type": "array",
                                    "items": {"type": "string"},
                                    "description": "Sibling ids that must finish first. Use only for true prerequisites."
                                }
                            }
                        }
                    }
                },
                "required": ["agents"]
            }
        }
    });

    let await_tool = json!({
        "type": "function",
        "function": {
            "name": "await_agents",
            "description": "Block this turn until sub-agents spawned via spawn_agents complete (hard cap 60s per call; on timeout agents keep running — call again). Errors immediately when no swarm is running; it never waits for background commands. Use ONLY when you have no other work to do.",
            "parameters": {
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Optional: specific agent ids to wait on. If omitted, waits for ALL currently-running agents."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["any", "all"],
                        "description": "'any' returns when at least one matching agent completes (default). 'all' waits for every match."
                    },
                    "timeout_seconds": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 60,
                        "default": 60,
                        "description": "Max wait in seconds (default and hard cap 60). On timeout, returns partial results + still-running list."
                    }
                }
            }
        }
    });

    let get_result = json!({
        "type": "function",
        "function": {
            "name": "get_agent_result",
            "description": "Fetch the FULL final answer of one or more completed sub-agents again. Completion updates already carry the full result — use this to re-read an earlier result after it aged out of your context.\n\nResults are durable per run: pass `swarm_run_id` (from the spawn_agents handle or a `<swarm-update>`) to read a run of this conversation that has ended, was evicted after inactivity, or was replaced by a later wave. Without it, ids resolve in the current swarm.\n\nFor MULTIPLE agents in one call, provide an `agent_ids` array — all results come back together in a single `results` list. This is much better than issuing several separate get_agent_result calls: prefer ONE batched call when you want the full bodies of the agents a `spawn_agents` wave produced.\n\nFor agents that are still running, the entry reports a running-status notice; for unknown ids it reports an error — neither aborts the rest of the batch.",
            "parameters": {
                "type": "object",
                "properties": {
                    "swarm_run_id": {
                        "type": "string",
                        "description": "Exact run handle: `swarm_run_id` of the spawn_agents handle or `<swarm-run-id>` of a `<swarm-update>`. Needed for an ended, evicted or earlier wave; omit for the current swarm."
                    },
                    "agent_id": {
                        "type": "string",
                        "description": "A single agent id from a `<swarm-update>` payload or the spawn_agents handle. Single-fetch mode; omit when using `agent_ids`."
                    },
                    "agent_ids": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Array of agent ids to fetch in ONE call (batch mode). All results are returned together in the `results` field. Use INSTEAD of `agent_id` when you need several agents' full bodies — do NOT issue N separate get_agent_result calls."
                    }
                }
            }
        }
    });

    json!({
        "spawn_agents": spawn,
        "await_agents": await_tool,
        "get_agent_result": get_result,
        "artifact_tools": artifact_tool_schemas(),
    })
}

fn tool_schema_name(tool: &Value) -> &str {
    let Some(obj) = tool.as_object() else {
        return "";
    };
    if let Some(name) = obj
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
    {
        return name;
    }
    obj.get("name").and_then(Value::as_str).unwrap_or("")
}

fn function_name(tool: &Value) -> &str {
    tool.as_object()
        .and_then(|m| m.get("function"))
        .and_then(Value::as_object)
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// Filter a full tool list for a role (matches `lib/swarm/registry.py:scope_tools_for_role`).
pub fn scope_tools_for_role(
    hints: &[String],
    all_tools: &[Value],
    denylist: &[String],
    team_msg_names: &[String],
    message_contract: &Value,
) -> Result<Vec<Value>, String> {
    let deny_set: HashSet<&str> = denylist.iter().map(String::as_str).collect();
    let scoped: Vec<&Value> = if !hints.is_empty() {
        let mut hint_set: HashSet<&str> = hints.iter().map(String::as_str).collect();
        hint_set.extend(team_msg_names.iter().map(String::as_str));
        all_tools
            .iter()
            .filter(|t| t.is_object() && hint_set.contains(function_name(t)))
            .collect()
    } else {
        all_tools.iter().collect()
    };

    let mut out = Vec::with_capacity(scoped.len());
    for tool in scoped {
        if tool.is_object() && deny_set.contains(function_name(tool)) {
            continue;
        }
        if tool.is_object() {
            out.push(worker_message_tool(tool, message_contract)?);
        } else {
            out.push(tool.clone());
        }
    }
    Ok(out)
}

/// Intersect role-scoped tools with a spec's explicit narrow-only `tools` allowlist.
pub fn filter_scoped_tools_for_spec(
    scoped: &[Value],
    spec_tools: &[String],
    renamed_tool_names: &HashMap<String, String>,
    background_tool_names: &[String],
) -> Vec<Value> {
    let mut explicit: HashSet<String> = spec_tools
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|name| {
            renamed_tool_names
                .get(name)
                .cloned()
                .unwrap_or_else(|| name.to_owned())
        })
        .collect();
    if explicit.is_empty() {
        return scoped.to_vec();
    }
    if explicit.contains("run_command") {
        for bg in background_tool_names {
            explicit.insert(bg.clone());
        }
    }
    scoped
        .iter()
        .filter(|t| t.is_object() && explicit.contains(function_name(t)))
        .cloned()
        .collect()
}

/// Resolve `read_only | full` into `native_openai | local_swarm | off`
/// (matches `lib/swarm/routing.py:resolve_multi_agent_backend`).
#[allow(clippy::too_many_arguments)]
pub fn resolve_multi_agent_backend(
    requested: &str,
    protocol: &str,
    profile: &str,
    oauth: &str,
    local_swarm_available: bool,
    has_inference_profile: bool,
    route_feature_responses_multi_agent: bool,
    is_official_gpt56: bool,
) -> &'static str {
    let req = requested.trim().to_ascii_lowercase();
    if req != "read_only" && req != "full" {
        return "off";
    }
    if req == "full" {
        return if local_swarm_available {
            "local_swarm"
        } else {
            "off"
        };
    }
    if has_inference_profile {
        return if route_feature_responses_multi_agent {
            "native_openai"
        } else if local_swarm_available {
            "local_swarm"
        } else {
            "off"
        };
    }
    if protocol.trim().eq_ignore_ascii_case("responses")
        && profile.trim().eq_ignore_ascii_case("openai")
        && !oauth.trim().eq_ignore_ascii_case("codex")
        && is_official_gpt56
    {
        return "native_openai";
    }
    if local_swarm_available {
        "local_swarm"
    } else {
        "off"
    }
}

/// Project model-visible wire tools for one resolved multi-agent backend
/// (matches `lib/swarm/routing.py:project_multi_agent_wire_tools`).
pub fn project_multi_agent_wire_tools(
    tools: &[Value],
    authority_catalog: &[Value],
    backend: &str,
) -> Vec<Value> {
    let visible: Vec<Value> = tools.iter().filter(|t| t.is_object()).cloned().collect();
    if backend == "native_openai" {
        return visible
            .into_iter()
            .filter(|t| tool_schema_name(t) != SPAWN_AGENTS_NAME)
            .collect();
    }
    if backend != "local_swarm" {
        return visible;
    }

    let source = authority_catalog
        .iter()
        .find(|t| t.is_object() && tool_schema_name(t) == SPAWN_AGENTS_NAME);
    let Some(source) = source else {
        return visible;
    };

    let mut spawn = source.clone();
    if let Some(spawn_obj) = spawn.as_object_mut() {
        let fn_target = if spawn_obj
            .get("function")
            .map(Value::is_object)
            .unwrap_or(false)
        {
            spawn_obj.get_mut("function").and_then(Value::as_object_mut)
        } else {
            Some(spawn_obj)
        };
        if let Some(function) = fn_target {
            if let Some(agents_obj) = function
                .get_mut("parameters")
                .and_then(Value::as_object_mut)
                .and_then(|p| p.get_mut("properties"))
                .and_then(Value::as_object_mut)
                .and_then(|props| props.get_mut("agents"))
                .and_then(Value::as_object_mut)
            {
                agents_obj.remove("maxItems");
            }
        }
    }

    let mut out = Vec::with_capacity(visible.len() + 1);
    let mut inserted = false;
    for tool in visible {
        if tool_schema_name(&tool) == SPAWN_AGENTS_NAME {
            if !inserted {
                out.push(spawn.clone());
                inserted = true;
            }
            continue;
        }
        out.push(tool);
    }
    if !inserted {
        out.push(spawn);
    }
    out
}

/// Filter tools through the strict read-only authority banned set.
pub fn filter_read_only_swarm_tools(tools: &[Value], banned_names: &[String]) -> Vec<Value> {
    let mut banned: HashSet<&str> = banned_names.iter().map(String::as_str).collect();
    banned.extend(READ_ONLY_AGENT_EXTRA_BAN.iter().copied());
    tools
        .iter()
        .filter(|t| t.is_object() && !banned.contains(tool_schema_name(t)))
        .cloned()
        .collect()
}

pub fn catalog_has_spawn_agents(catalog: &[Value]) -> bool {
    catalog
        .iter()
        .any(|t| tool_schema_name(t) == SPAWN_AGENTS_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_roles_and_strips_denylist() {
        let roles = agent_roles("VU");
        assert_eq!(
            resolve_spawnable_role(Some("Researcher"), &roles),
            "researcher"
        );
        assert_eq!(resolve_spawnable_role(Some("planner"), &roles), "general");
        assert_eq!(resolve_spawnable_role(None, &roles), "general");

        let tools = vec![
            json!({"type": "function", "function": {"name": "read_files", "parameters": {}}}),
            json!({"type": "function", "function": {"name": "spawn_agents", "parameters": {}}}),
        ];
        let deny: Vec<String> = SUB_AGENT_DENYLIST.iter().map(|s| (*s).to_owned()).collect();
        let scoped = scope_tools_for_role(&[], &tools, &deny, &[], &json!({})).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(function_name(&scoped[0]), "read_files");
    }
}
