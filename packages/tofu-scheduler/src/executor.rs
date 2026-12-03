//! Pure-Rust scheduler tool argument validation, role governance checks, and
//! human/model response rendering for owner tools, role tools, and await_task.

use serde_json::{json, Map, Value};

use crate::authority::{
    agent_task_id, attribution, encode_json_value, json_truthy, owner_paused, project_grant,
    project_wake_task_id, read_grant, require_control, row_scope, ActorSummary,
};
use crate::contract::{
    RpcError, DELEGATED_MANAGE_ACTIONS, PROJECT_WAKE_TYPE, ROLE_CODE_TASK_TYPES,
    ROLE_CREATE_TASK_TYPES, ROLE_MANAGE_ACTIONS, ROLE_UPDATABLE_FIELDS, SCHEDULABLE_TASK_TYPES,
    TOOL_UPDATABLE_FIELDS,
};
use crate::cron::{describe_cron, next_cron_run_naive};
use crate::manager::validate_schedule;
use crate::proactive::parse_naive_iso;

const AGENT_TURN_REMEDY: &str = "An agent task runs a full-tool Turn with its target conversation\u{2019}s capabilities, which your grant does not hold. Schedule a project_wake: its Turn runs in your Coordinator under that Coordinator\u{2019}s own grant.";

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn str_or(val: Option<&Value>, default: &str) -> String {
    match val {
        None | Some(Value::Null) => default.to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

fn str_field_nonempty(map: &Value, key: &str, default: &str) -> String {
    match map.get(key) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(v) if json_truthy(v) => str_or(Some(v), default),
        _ => default.to_owned(),
    }
}

/// Coerce an LLM-supplied numeric tool argument to `i64`, rejecting booleans.
pub fn coerce_int_arg(name: &str, raw: Option<&Value>, default: i64) -> (i64, Option<String>) {
    let Some(val) = raw else {
        return (
            default,
            Some(format!(
                "[Timer] Non-integer {name}=None — coerced to default {default} (reason: int() argument must be a string, a bytes-like object or a real number, not 'NoneType')"
            )),
        );
    };
    match val {
        Value::Bool(b) => (
            default,
            Some(format!(
                "[Timer] Boolean {name}={} passed as numeric — coerced to default {default}",
                if *b { "True" } else { "False" }
            )),
        ),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                (i, None)
            } else if let Some(f) = n.as_f64() {
                (f as i64, None)
            } else {
                (
                    default,
                    Some(format!(
                        "[Timer] Non-integer {name}={val} — coerced to default {default}"
                    )),
                )
            }
        }
        Value::String(s) => match s.trim().parse::<i64>() {
            Ok(i) => (i, None),
            Err(e) => (
                default,
                Some(format!(
                    "[Timer] Non-integer {name}='{s}' — coerced to default {default} (reason: {e})"
                )),
            ),
        },
        _ => (
            default,
            Some(format!(
                "[Timer] Non-integer {name}={val} — coerced to default {default}"
            )),
        ),
    }
}

pub fn attribution_lines(row: &Value) -> Result<Vec<String>, RpcError> {
    let Some(described) = attribution(row)? else {
        return Ok(Vec::new());
    };
    let Some(created_by) = described.get("created_by").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let assignment = match created_by.get("assignmentId") {
        Some(v) if json_truthy(v) => format!(" (assignment {})", str_or(Some(v), "")),
        _ => String::new(),
    };
    let mut lines = vec![
        format!(
            "    Type: {} | Project: {} | lead {}",
            str_or(row.get("task_type"), "None"),
            str_or(created_by.get("projectPath"), "None"),
            str_or(created_by.get("leadConversationId"), "None"),
        ),
        format!(
            "    Created by: {} {}{assignment}",
            str_or(created_by.get("role"), "None"),
            str_or(created_by.get("conversationId"), "None"),
        ),
        format!("    Purpose: {}", str_or(described.get("purpose"), "")),
    ];
    if let Some(state) = row.get("creator_state").and_then(Value::as_object) {
        let mut line = format!("    Creator: {}", str_or(state.get("state"), ""));
        if let Some(reason) = state.get("reason") {
            if json_truthy(reason) {
                line.push_str(&format!(" ({})", str_or(Some(reason), "")));
            }
        }
        lines.push(line);
    }
    if owner_paused(row)? {
        lines.push("    Paused by the owner: only the owner resumes it.".to_owned());
    }
    Ok(lines)
}

// ── Owner scheduler tool helpers ─────────────────────────────────────────────

pub fn validate_owner_schedule_create(fn_args: &Value) -> Result<Value, String> {
    let task_type = fn_args
        .get("task_type")
        .and_then(Value::as_str)
        .unwrap_or("command");
    if !SCHEDULABLE_TASK_TYPES.contains(&task_type) {
        return Err(format!(
            "Error: task_type must be one of {}; built-in and service tasks are created by their owning service.",
            SCHEDULABLE_TASK_TYPES.join(", ")
        ));
    }
    let mut target_conv_id = str_or(fn_args.get("target_conv_id"), "");
    let source_conv_id = str_or(fn_args.get("_source_conv_id"), "");
    if target_conv_id == "current" && !source_conv_id.is_empty() {
        target_conv_id = source_conv_id.clone();
    }
    let mut kwargs = Map::new();
    kwargs.insert(
        "name".into(),
        fn_args.get("name").cloned().unwrap_or(Value::Null),
    );
    kwargs.insert(
        "schedule".into(),
        fn_args.get("schedule").cloned().unwrap_or(Value::Null),
    );
    kwargs.insert(
        "command".into(),
        fn_args.get("command").cloned().unwrap_or(Value::Null),
    );
    kwargs.insert("task_type".into(), json!(task_type));
    kwargs.insert(
        "description".into(),
        fn_args
            .get("description")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    kwargs.insert(
        "max_runtime".into(),
        fn_args
            .get("max_runtime")
            .cloned()
            .unwrap_or_else(|| json!(300)),
    );
    kwargs.insert(
        "condition_command".into(),
        fn_args
            .get("condition_command")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    kwargs.insert(
        "condition_regex".into(),
        fn_args
            .get("condition_regex")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    if task_type == "agent" {
        if target_conv_id.is_empty() {
            return Err(
                "Error: target_conv_id is required for agent tasks. Use \"current\" for this conversation."
                    .to_owned(),
            );
        }
        kwargs.insert("target_conv_id".into(), json!(target_conv_id));
        kwargs.insert("source_conv_id".into(), json!(source_conv_id));
        kwargs.insert(
            "tools_config".into(),
            fn_args.get("tools_config").cloned().unwrap_or(Value::Null),
        );
        kwargs.insert(
            "max_executions".into(),
            fn_args
                .get("max_executions")
                .cloned()
                .unwrap_or_else(|| json!(0)),
        );
        kwargs.insert(
            "expires_at".into(),
            fn_args
                .get("expires_at")
                .cloned()
                .unwrap_or_else(|| json!("")),
        );
    }
    Ok(json!({
        "create_kwargs": Value::Object(kwargs),
        "task_type": task_type,
        "target_conv_id": target_conv_id,
    }))
}

pub fn format_schedule_create_result(
    task: &Value,
    task_type: &str,
    target_conv_id: &str,
    max_executions: i64,
    expires_at: &str,
    now_iso: &str,
) -> String {
    let schedule = str_or(task.get("schedule"), "");
    let next_run = if !schedule.starts_with("once:") {
        parse_naive_iso(now_iso)
            .and_then(|now| next_cron_run_naive(&schedule, now, 366).ok().flatten())
            .map(|nxt| format!("\n  Next run: {}", nxt.format("%Y-%m-%d %H:%M")))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let command_preview = truncate_chars(&str_or(task.get("command"), ""), 80);
    let mut result = format!(
        "Task created successfully.\n  ID: {}\n  Name: {}\n  Schedule: {}\n  Type: {}\n  Instruction: {command_preview}{next_run}",
        str_or(task.get("id"), ""),
        str_or(task.get("name"), ""),
        describe_cron(&schedule),
        str_or(task.get("task_type"), ""),
    );
    if task_type == "agent" {
        result.push_str(&format!(
            "\n  Target conv: {}\n  Mode: Proactive Agent (poll->decide->execute)",
            truncate_chars(target_conv_id, 12),
        ));
        if max_executions > 0 {
            result.push_str(&format!("\n  Max executions: {max_executions}"));
        }
        if !expires_at.is_empty() {
            result.push_str(&format!("\n  Expires: {expires_at}"));
        }
    }
    result
}

pub fn format_owner_schedule_list(tasks: &[Value]) -> Result<String, RpcError> {
    if tasks.is_empty() {
        return Ok("No scheduled tasks found. Use schedule_create to create one.".to_owned());
    }
    let mut lines = vec![
        format!("Scheduled Tasks ({}):", tasks.len()),
        "-".repeat(60),
    ];
    for t in tasks {
        let status = if t.get("enabled").is_some_and(json_truthy) {
            "enabled"
        } else {
            "disabled"
        };
        let last = match t.get("last_status") {
            Some(v) => str_or(Some(v), "never"),
            None => "never".to_owned(),
        };
        let ttype = str_or(t.get("task_type"), "");
        let is_agent = ttype == "agent";
        let type_label = if is_agent { "Proactive Agent" } else { &ttype };
        let schedule_human = match t.get("schedule_human") {
            Some(v) => str_or(Some(v), ""),
            None => str_or(t.get("schedule"), ""),
        };
        let last_run = match t.get("last_run") {
            Some(v) => str_or(Some(v), "never"),
            None => "never".to_owned(),
        };
        let next_run = match t.get("next_run") {
            Some(v) => str_or(Some(v), "N/A"),
            None => "N/A".to_owned(),
        };
        lines.push(format!(
            "[{status}] [{}] {}\n    Schedule: {schedule_human}\n    Type: {type_label} | Runs: {} | Fails: {}\n    Last: {last} {last_run}\n    Next: {next_run}\n    Command: {}",
            str_or(t.get("id"), ""),
            str_or(t.get("name"), ""),
            str_or(t.get("run_count"), "0"),
            str_or(t.get("fail_count"), "0"),
            truncate_chars(&str_or(t.get("command"), ""), 100),
        ));
        lines.extend(attribution_lines(t)?);
        if is_agent {
            let max_exec_suffix = match t.get("max_executions") {
                Some(v) if json_truthy(v) => format!(" / {}", str_or(Some(v), "")),
                _ => String::new(),
            };
            let last_poll_decision = match t.get("last_poll_decision") {
                Some(v) => str_or(Some(v), "none"),
                None => "none".to_owned(),
            };
            let last_poll_reason = truncate_chars(
                &match t.get("last_poll_reason") {
                    Some(v) => str_or(Some(v), ""),
                    None => String::new(),
                },
                80,
            );
            let target_conv = truncate_chars(
                &match t.get("target_conv_id") {
                    Some(v) => str_or(Some(v), "?"),
                    None => "?".to_owned(),
                },
                12,
            );
            lines.push(format!(
                "    Polls: {} | Executions: {}{max_exec_suffix}\n    Last poll: {last_poll_decision} ({last_poll_reason})\n    Target conv: {target_conv}",
                str_or(t.get("poll_count"), "0"),
                str_or(t.get("execution_count"), "0"),
            ));
        }
        lines.push(String::new());
    }
    Ok(lines.join("\n"))
}

pub fn format_owner_execution_log(entries: &[Value]) -> String {
    if entries.is_empty() {
        return "No execution log entries yet.".to_owned();
    }
    let mut lines = vec!["Recent Execution Log:".to_owned()];
    for entry in entries.iter().rev() {
        let status = if entry.get("success").is_some_and(json_truthy) {
            "OK"
        } else {
            "FAIL"
        };
        lines.push(format!(
            "  [{status}] [{}] {}: {}",
            str_or(entry.get("time"), ""),
            str_or(entry.get("task_name"), ""),
            truncate_chars(&str_or(entry.get("result"), ""), 200),
        ));
    }
    lines.join("\n")
}

pub fn validate_owner_schedule_update(updates: Option<&Value>) -> Result<(), String> {
    let Some(obj) = updates.and_then(Value::as_object) else {
        return Err("Error: No updates provided".to_owned());
    };
    if obj.is_empty() {
        return Err("Error: No updates provided".to_owned());
    }
    let refused: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !TOOL_UPDATABLE_FIELDS.contains(k))
        .collect();
    if !refused.is_empty() {
        return Err(format!(
            "Error: schedule_manage update cannot set {}; updatable fields: {}.",
            refused.join(", "),
            TOOL_UPDATABLE_FIELDS.join(", ")
        ));
    }
    Ok(())
}

// ── Await task snapshot/list formatting ──────────────────────────────────────

pub fn format_await_task_snapshot(
    task: &Value,
    now_epoch: f64,
    terminal_statuses: &[String],
) -> String {
    let status = str_field_nonempty(task, "status", "unknown");
    let content = str_field_nonempty(task, "content", "");
    let created_at = task
        .get("created_at")
        .and_then(Value::as_f64)
        .unwrap_or(now_epoch);
    let elapsed = (now_epoch - created_at).round() as i64;
    let content_len = content.chars().count();
    let error = str_field_nonempty(task, "error", "none");
    let mut snapshot = format!(
        "Task Status:\n  ID: {}\n  Conversation: {}\n  Status: {status}\n  Elapsed: {elapsed}s\n  Output: {content_len} chars\n  Error: {error}",
        str_or(task.get("id"), ""),
        match task.get("convId") {
            Some(v) => str_or(Some(v), "?"),
            None => "?".to_owned(),
        },
    );
    if terminal_statuses.iter().any(|s| s == &status) {
        let has_error = task.get("error").is_some_and(json_truthy);
        let label = if status == "done" && !has_error {
            "Final output"
        } else {
            "Partial output"
        };
        let body = if content.is_empty() {
            "(empty)"
        } else {
            &content
        };
        snapshot.push_str(&format!("\n  {label} ({content_len} chars):\n{body}"));
    }
    snapshot
}

pub fn format_await_running_list(running: &[Value]) -> String {
    if running.is_empty() {
        return "No tasks currently running. This is a status snapshot, not verified completion."
            .to_owned();
    }
    let mut lines = vec![
        format!("Currently Running Tasks ({}):", running.len()),
        "-".repeat(50),
    ];
    for row in running {
        let conv = truncate_chars(&str_or(row.get("conv_id"), "?"), 12);
        lines.push(format!(
            "  Task: {}\n     Conversation: {conv}...\n     Running for: {}s\n     Output so far: {} chars\n",
            str_or(row.get("task_id"), ""),
            str_or(row.get("elapsed"), "0"),
            str_or(row.get("content_len"), "0"),
        ));
    }
    lines.join("\n")
}

// ── Role scheduler tool validation & rendering ───────────────────────────────

fn required_text(arguments: &Value, name: &str) -> Result<String, RpcError> {
    let Some(text) = arguments.get(name).and_then(Value::as_str) else {
        return Err(RpcError::value(format!("{name} is required")));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(RpcError::value(format!("{name} is required")));
    }
    Ok(trimmed.to_owned())
}

pub fn same_task(
    row: &Value,
    stored: Option<&Value>,
    name: &str,
    schedule: &str,
    grant: &Value,
    command: Option<&str>,
) -> bool {
    let Some(stored) = stored else {
        return false;
    };
    if row.get("name").and_then(Value::as_str) != Some(name) {
        return false;
    }
    if row.get("schedule").and_then(Value::as_str) != Some(schedule) {
        return false;
    }
    if let Some(cmd) = command {
        if row.get("command").and_then(Value::as_str) != Some(cmd) {
            return false;
        }
    }
    for key in ["reason", "projectPath", "coordinatorId"] {
        if stored.get(key) != grant.get(key) {
            return false;
        }
    }
    let Some(stored_creator) = stored.get("creator") else {
        return false;
    };
    let Some(grant_creator) = grant.get("creator") else {
        return false;
    };
    for key in ["role", "conversationId", "assignmentId"] {
        if stored_creator.get(key) != grant_creator.get(key) {
            return false;
        }
    }
    true
}

pub fn format_role_schedule_list(
    tasks: &[Value],
    controlled_flags: &[bool],
) -> Result<String, RpcError> {
    if tasks.is_empty() {
        return Ok("No scheduled tasks found. Schedule one with schedule_create.".to_owned());
    }
    let mut lines = vec![
        format!(
            "Scheduled Tasks ({}); [yours] marks the ones you control:",
            tasks.len()
        ),
        "-".repeat(60),
    ];
    for (idx, row) in tasks.iter().enumerate() {
        let scope = row_scope(row)?;
        let grant = if scope == "project" {
            read_grant(row)?
        } else {
            None
        };
        let controlled = controlled_flags.get(idx).copied().unwrap_or(false);
        let mine = if grant.is_some() && controlled {
            " [yours]"
        } else {
            ""
        };
        let status = if row.get("enabled").is_some_and(json_truthy) {
            "enabled"
        } else {
            "disabled"
        };
        let schedule_human = match row.get("schedule_human") {
            Some(v) => str_or(Some(v), ""),
            None => str_or(row.get("schedule"), ""),
        };
        let last_status = str_field_nonempty(row, "last_status", "never");
        let last_run = str_field_nonempty(row, "last_run", "");
        let next_run = str_field_nonempty(row, "next_run", "N/A");
        lines.push(format!(
            "[{status}] [{}] {} \u{2014} {scope}{mine}\n    Schedule: {schedule_human}\n    Runs: {} | Last: {last_status} {last_run} | Next: {next_run}",
            str_or(row.get("id"), ""),
            str_or(row.get("name"), ""),
            str_or(row.get("run_count"), "0"),
        ));
        if grant.is_some() {
            lines.extend(attribution_lines(row)?);
        } else {
            lines.push(format!(
                "    Command: {}",
                truncate_chars(&str_field_nonempty(row, "command", ""), 100)
            ));
        }
        lines.push(String::new());
    }
    Ok(lines.join("\n"))
}

pub fn validate_role_create(
    actor_role: &str,
    actor_code_execution: bool,
    arguments: &Value,
) -> Result<Value, RpcError> {
    let name = required_text(arguments, "name")?;
    let schedule = required_text(arguments, "schedule")?;
    let purpose = required_text(arguments, "purpose")?;
    let key = required_text(arguments, "idempotency_key")?;
    let task_type = match arguments.get("task_type") {
        Some(v) if json_truthy(v) => str_or(Some(v), PROJECT_WAKE_TYPE),
        _ => PROJECT_WAKE_TYPE.to_owned(),
    };
    if !ROLE_CREATE_TASK_TYPES.contains(&task_type.as_str()) {
        let extra = if task_type == "agent" {
            AGENT_TURN_REMEDY
        } else {
            ""
        };
        return Err(RpcError::refused(
            "scheduler_task_type",
            format!(
                "task_type must be one of {}. {extra}",
                ROLE_CREATE_TASK_TYPES.join(", ")
            ),
        ));
    }
    if ROLE_CODE_TASK_TYPES.contains(&task_type.as_str()) && !actor_code_execution {
        return Err(RpcError::refused(
            "scheduler_capability_code_execution",
            format!(
                "A {task_type} task runs code, and your grant holds no code execution (run_command). Delegate a Worker that holds run_command to schedule it, or schedule a prompt or project_wake."
            ),
        ));
    }
    if task_type == PROJECT_WAKE_TYPE {
        if arguments.get("command").is_some_and(json_truthy) {
            return Err(RpcError::value(
                "a project_wake runs nothing, so it takes no command; its purpose is its note",
            ));
        }
        if actor_role == "worker" && !schedule.starts_with("once:") {
            return Err(RpcError::refused(
                "scheduler_worker_one_shot",
                "A Worker wake is one-shot: use once:YYYY-MM-DD HH:MM. Recurring check-ins belong to your Coordinator.",
            ));
        }
        return Ok(json!({
            "name": name,
            "schedule": schedule,
            "purpose": purpose,
            "idempotency_key": key,
            "task_type": task_type,
            "command": Value::Null,
            "max_runtime": 300,
        }));
    }
    let command = required_text(arguments, "command")?;
    let max_runtime = match arguments.get("max_runtime") {
        None => 300i64,
        Some(Value::Bool(_)) => {
            return Err(RpcError::value(
                "max_runtime must be a whole number of seconds",
            ))
        }
        Some(Value::Number(n)) if n.is_i64() => n.as_i64().unwrap(),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| RpcError::value("max_runtime must be a whole number of seconds"))?,
        Some(_) => {
            return Err(RpcError::value(
                "max_runtime must be a whole number of seconds",
            ))
        }
    };
    Ok(json!({
        "name": name,
        "schedule": schedule,
        "purpose": purpose,
        "idempotency_key": key,
        "task_type": task_type,
        "command": command,
        "max_runtime": max_runtime,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn format_role_create_result(
    created: bool,
    task_type: &str,
    task_id: &str,
    row: &Value,
    actor_role: &str,
    actor_coordinator_id: &str,
    actor_project_path: &str,
    workspace: Option<&str>,
) -> String {
    let header = if created {
        if task_type == PROJECT_WAKE_TYPE {
            "Wake scheduled"
        } else {
            "Task scheduled"
        }
    } else {
        "Already scheduled with this idempotency_key; nothing changed"
    };
    let mut lines = vec![
        format!("{header}."),
        format!("  ID: {task_id}"),
        format!("  Name: {}", str_or(row.get("name"), "")),
        format!("  Schedule: {}", str_or(row.get("schedule"), "")),
        format!("  Type: {task_type}"),
    ];
    if task_type == PROJECT_WAKE_TYPE {
        lines.push(format!(
            "  Wakes: {actor_coordinator_id} (project {actor_project_path})"
        ));
        lines.push(
            "  It delivers one nonhuman notice with your purpose and grants no authority."
                .to_owned(),
        );
    } else {
        if ROLE_CODE_TASK_TYPES.contains(&task_type) {
            lines.push(format!("  Runs in: {}", workspace.unwrap_or("")));
        } else {
            lines.push("  Runs: one model call without tools".to_owned());
        }
        let lead = if actor_role == "worker" {
            actor_coordinator_id
        } else {
            "the Global Router"
        };
        lines.push(format!(
            "  It is in the owner\u{2019}s scheduled-task list under your name and purpose; the owner, your lead ({lead}) and you can pause or delete it with schedule_manage. Its runs: schedule_manage(action=\"log\", task_id=\"{task_id}\")."
        ));
    }
    lines.join("\n")
}

pub fn validate_role_manage_action(arguments: &Value) -> Result<(String, String), RpcError> {
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !ROLE_MANAGE_ACTIONS.contains(&action) {
        return Err(RpcError::refused(
            "scheduler_invalid_action",
            format!("action must be one of {}.", ROLE_MANAGE_ACTIONS.join(", ")),
        ));
    }
    let task_id = required_text(arguments, "task_id")?;
    Ok((action.to_owned(), task_id))
}

#[allow(clippy::too_many_arguments)]
pub fn validate_role_manage_control(
    actor_role: &str,
    actor_project_path: Option<&str>,
    actor_assignment_id: Option<&str>,
    actor_code_execution: bool,
    action: &str,
    task_id: &str,
    row: &Value,
    same_project_override: Option<bool>,
) -> Result<Value, RpcError> {
    let grant = require_control(
        actor_role,
        actor_project_path,
        actor_assignment_id,
        row,
        same_project_override,
    )?;
    let scope = row_scope(row)?;
    if matches!(action, "enable" | "run") && owner_paused(row)? {
        return Err(RpcError::refused(
            "scheduler_owner_paused",
            format!(
                "The owner paused task {task_id}; only the owner resumes or fires it, in the scheduled-task list. Ask the owner if it should run again."
            ),
        ));
    }
    let row_type = row.get("task_type").and_then(Value::as_str).unwrap_or("");
    if action == "run" && ROLE_CODE_TASK_TYPES.contains(&row_type) && !actor_code_execution {
        return Err(RpcError::refused(
            "scheduler_capability_code_execution",
            format!(
                "Task {task_id} runs code and you hold no code execution (run_command), so you cannot fire it now; it runs at its schedule. The owner, or a Worker holding run_command that controls it, can fire it."
            ),
        ));
    }
    Ok(json!({"grant": grant, "scope": scope}))
}

pub fn validate_role_update(
    updates: Option<&Value>,
    row: &Value,
    grant: &Value,
    now_iso: &str,
) -> Result<(), RpcError> {
    let Some(obj) = updates.and_then(Value::as_object) else {
        return Err(RpcError::value(format!(
            "update needs updates with {}",
            ROLE_UPDATABLE_FIELDS.join(", ")
        )));
    };
    if obj.is_empty() {
        return Err(RpcError::value(format!(
            "update needs updates with {}",
            ROLE_UPDATABLE_FIELDS.join(", ")
        )));
    }
    let mut refused: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !ROLE_UPDATABLE_FIELDS.contains(k))
        .collect();
    refused.sort_unstable();
    if !refused.is_empty() {
        return Err(RpcError::refused(
            "scheduler_update_field",
            format!(
                "update cannot set {}; a wake\u{2019}s grant never changes. Updatable: {}.",
                refused.join(", "),
                ROLE_UPDATABLE_FIELDS.join(", ")
            ),
        ));
    }
    if let Some(sched_val) = obj.get("schedule") {
        let sched = str_or(Some(sched_val), "");
        let is_wake = row.get("task_type").and_then(Value::as_str) == Some(PROJECT_WAKE_TYPE);
        let is_worker = grant
            .get("creator")
            .and_then(|c| c.get("role"))
            .and_then(Value::as_str)
            == Some("worker");
        if is_wake && is_worker && !sched.starts_with("once:") {
            return Err(RpcError::refused(
                "scheduler_worker_one_shot",
                "A Worker wake stays one-shot (once:).",
            ));
        }
        validate_schedule(&sched, now_iso).map_err(RpcError::value)?;
    }
    Ok(())
}

pub fn format_role_log(task_id: &str, history: &[Value]) -> String {
    if history.is_empty() {
        return format!("No execution log entries for task {task_id} in this server process.");
    }
    let mut lines = vec![format!("Recent runs of {task_id}:")];
    for entry in history.iter().rev() {
        let status = if entry.get("success").is_some_and(json_truthy) {
            "OK"
        } else {
            "FAIL"
        };
        lines.push(format!(
            "  [{status}] [{}] {}",
            str_or(entry.get("time"), ""),
            truncate_chars(&str_or(entry.get("result"), ""), 200),
        ));
    }
    lines.join("\n")
}

pub fn validate_role_delegated_precheck(
    actor_role: &str,
    row: &Value,
    action: &str,
    arguments: &Value,
) -> Result<Value, RpcError> {
    if actor_role != "router" {
        return Err(RpcError::refused(
            "scheduler_delegation_router_only",
            "Only the owner\u{2019}s Global Router acts under the owner\u{2019}s delegation. Ask the owner, or the Global Router, to pause or resume it.",
        ));
    }
    let scope = row_scope(row)?;
    if scope == "project" {
        return Err(RpcError::refused(
            "scheduler_delegation_project_row",
            "A project wake is controlled by its project\u{2019}s Coordinator under its own grant, not under the owner\u{2019}s delegation: call schedule_manage without owner_delegation.",
        ));
    }
    if !DELEGATED_MANAGE_ACTIONS.contains(&action) {
        return Err(RpcError::refused(
            "scheduler_delegation_action",
            format!(
                "Under the owner\u{2019}s delegation only disable and enable are available; {action} needs the owner."
            ),
        ));
    }
    let key = required_text(arguments, "idempotency_key")?;
    Ok(json!({
        "scope": scope,
        "idempotency_key": key,
    }))
}

/// Combine role-create validation, grant assembly, task-id derivation, and
/// `manager.create_task` kwargs in one RPC.
pub fn prepare_role_create(
    actor_owner: i64,
    actor: &ActorSummary,
    actor_code_execution: bool,
    arguments: &Value,
) -> Result<Value, RpcError> {
    let plan = validate_role_create(&actor.role, actor_code_execution, arguments)?;
    let name = str_or(plan.get("name"), "");
    let schedule = str_or(plan.get("schedule"), "");
    let purpose = str_or(plan.get("purpose"), "");
    let key = str_or(plan.get("idempotency_key"), "");
    let task_type = str_or(plan.get("task_type"), "");
    let command = plan
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let max_runtime = plan
        .get("max_runtime")
        .and_then(Value::as_i64)
        .unwrap_or(300);

    if task_type == PROJECT_WAKE_TYPE {
        let grant = project_grant(actor, &purpose, None)?;
        let task_id = project_wake_task_id(actor_owner, &actor.conversation_id, &key);
        let encoded_grant = encode_json_value(&grant);
        Ok(json!({
            "name": name,
            "schedule": schedule,
            "purpose": purpose,
            "idempotency_key": key,
            "task_type": task_type,
            "command": command,
            "grant": grant,
            "task_id": task_id,
            "create_args": [name, schedule, encoded_grant],
            "create_kwargs": {
                "task_type": PROJECT_WAKE_TYPE,
                "description": purpose,
                "target_conv_id": actor.coordinator_id,
                "source_conv_id": actor.conversation_id,
                "task_id": task_id,
            },
        }))
    } else {
        let workspace = if ROLE_CODE_TASK_TYPES.contains(&task_type.as_str()) {
            actor.project_path.as_deref()
        } else {
            None
        };
        let grant = project_grant(actor, &purpose, workspace)?;
        let task_id = agent_task_id(actor_owner, &actor.conversation_id, &key);
        let cmd_str = command.clone().unwrap_or_default();
        Ok(json!({
            "name": name,
            "schedule": schedule,
            "purpose": purpose,
            "idempotency_key": key,
            "task_type": task_type,
            "command": command,
            "grant": grant,
            "task_id": task_id,
            "create_args": [name, schedule, cmd_str],
            "create_kwargs": {
                "task_type": task_type,
                "description": purpose,
                "max_runtime": max_runtime,
                "source_conv_id": actor.conversation_id,
                "creator_grant": grant,
                "task_id": task_id,
            },
        }))
    }
}

pub fn role_not_found_msg(task_id: &str) -> String {
    format!("Task {task_id} not found; schedule_list shows the tasks and their IDs.")
}

/// Format role manage outcomes (`disable`, `enable`, `delete`, `run`, `update`).
pub fn format_role_manage_outcome(
    action: &str,
    task_id: &str,
    changed: bool,
    run_success: Option<bool>,
    run_result: &str,
    update_keys: &[String],
) -> Result<Value, RpcError> {
    if action == "run" {
        if run_success.is_none() {
            return Err(RpcError::refused(
                "scheduler_task_not_found",
                role_not_found_msg(task_id),
            ));
        }
        let preview = truncate_chars(run_result, 2000);
        if run_success == Some(false) {
            return Ok(json!({
                "failed": true,
                "audit_outcome": "failed",
                "text": format!("Error: task {task_id} ran and failed: {preview}"),
            }));
        }
        return Ok(json!({
            "failed": false,
            "audit_outcome": "applied",
            "text": format!("Task {task_id} fired now: {preview}"),
        }));
    }
    if !changed {
        return Err(RpcError::refused(
            "scheduler_task_not_found",
            role_not_found_msg(task_id),
        ));
    }
    let text = match action {
        "enable" => format!("Task {task_id} resumed."),
        "disable" => format!("Task {task_id} paused."),
        "delete" => format!("Task {task_id} cancelled."),
        "update" => format!("Task {task_id} updated: {}.", update_keys.join(", ")),
        _ => format!("Task {task_id} updated."),
    };
    Ok(json!({
        "failed": false,
        "audit_outcome": "applied",
        "text": text,
    }))
}

/// Evaluate prior delegated action record and build target dict.
pub fn role_delegated_check_prior(
    task_id: &str,
    scope: &str,
    action: &str,
    prior: Option<&Value>,
) -> Result<Value, RpcError> {
    let target = json!({
        "kind": "scheduled_task",
        "taskId": task_id,
        "taskScope": scope,
        "action": action,
    });
    if let Some(p) = prior.filter(|v| v.is_object()) {
        let status = str_or(p.get("status"), "");
        if status != "completed" {
            let code = p
                .get("code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("scheduler_delegation_replayed");
            let detail = p
                .get("detail")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("no detail");
            return Err(RpcError::refused(
                code,
                format!("This idempotency_key already ended {status} ({detail})."),
            ));
        }
        let pid = str_or(p.get("id"), "");
        return Ok(json!({
            "target": target,
            "replayed": true,
            "text": format!("Already done under the owner\u{2019}s delegation (record {pid}); nothing changed."),
        }));
    }
    Ok(json!({
        "target": target,
        "replayed": false,
    }))
}

/// Format completion/replay/not_found messages for `_delegated`.
pub fn format_role_delegated_outcome(
    kind: &str,
    task_id: &str,
    action: &str,
    record_id: &str,
) -> Result<String, RpcError> {
    match kind {
        "replayed" => Ok(format!(
            "Already recorded under the owner\u{2019}s delegation (record {record_id}); nothing changed."
        )),
        "completed" => {
            let verb = if action == "enable" {
                "resumed"
            } else {
                "paused"
            };
            Ok(format!(
                "Task {task_id} {verb} under the owner\u{2019}s delegation; audit record {record_id}."
            ))
        }
        "not_found" => Err(RpcError::refused(
            "scheduler_task_not_found",
            role_not_found_msg(task_id),
        )),
        other => Err(RpcError::value(format!("unknown delegated outcome: {other}"))),
    }
}

/// Format refusal code, audit detail, and model-visible error text for role tools.
pub fn role_refusal_format(
    explicit_code: Option<&str>,
    is_value_error: bool,
    message: &str,
) -> Value {
    let code = match explicit_code {
        Some(c) if !c.is_empty() => c,
        _ if is_value_error => "scheduler_invalid_argument",
        _ => "scheduler_refused",
    };
    json!({
        "code": code,
        "detail": truncate_chars(message, 300),
        "text": format!("Error: {message} Nothing changed. (code: {code})"),
    })
}

/// Validate `_user_id` for owner scheduler tools and derive principal subject.
pub fn validate_owner_tool(fn_args: &Value) -> Value {
    let uid = match fn_args.get("_user_id") {
        Some(Value::Number(n)) => n.as_i64().filter(|&v| v >= 1),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok().filter(|&v| v >= 1),
        _ => None,
    };
    let Some(user_id) = uid else {
        return json!({
            "ok": false,
            "error_text": "Error: Scheduler tools require an authenticated owner.",
        });
    };
    json!({
        "ok": true,
        "user_id": user_id,
        "subject_id": format!("scheduler-tool:user:{user_id}"),
    })
}

/// Format owner `schedule_manage` responses (`run`, `enable`/`disable`/`delete`, `update`).
pub fn format_owner_manage_result(
    action: &str,
    task_id: &str,
    run_success: Option<bool>,
    run_result: &str,
    changed: bool,
    update_keys: &[String],
) -> String {
    match action {
        "run" => match run_success {
            None => format!("Error: Task {task_id} not found"),
            Some(ok) => {
                let status = if ok { "OK" } else { "FAIL" };
                format!(
                    "[{status}] Task executed:\n{}",
                    truncate_chars(run_result, 5000)
                )
            }
        },
        "enable" | "disable" | "delete" => {
            if changed {
                format!("Task {task_id} {action}d")
            } else {
                "Error: Task not found".to_owned()
            }
        }
        "update" => {
            if changed {
                format!("Task {task_id} updated: {}", update_keys.join(", "))
            } else {
                "Error: Task not found".to_owned()
            }
        }
        _ => format!("Error: Unknown scheduler tool: {action}"),
    }
}

/// Validate `await_task` args and compute clamped `timeout` and `poll_interval`.
pub fn prepare_await_action(fn_args: &Value, max_wait_s: i64) -> Value {
    let action = fn_args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("list");
    if action == "list" {
        return json!({"ok": true, "action": "list", "warnings": []});
    }
    let task_id = str_or(fn_args.get("task_id"), "");
    if task_id.is_empty() {
        return json!({
            "ok": false,
            "text": "Error: a task handle is required. Use poll() for a snapshot of accessible handles.",
        });
    }
    if action == "status" {
        return json!({
            "ok": true,
            "action": "status",
            "task_id": task_id,
            "unavailable": format!("Task {task_id} is unavailable; no terminal outcome is verified."),
            "warnings": [],
        });
    }
    if action == "wait" {
        let mut warnings = Vec::new();
        let (t_raw, w1) = match fn_args.get("timeout") {
            Some(v) => coerce_int_arg("timeout", Some(v), 60),
            None => (60, None),
        };
        if let Some(w) = w1 {
            warnings.push(w);
        }
        let (p_raw, w2) = match fn_args.get("poll_interval") {
            Some(v) => coerce_int_arg("poll_interval", Some(v), 5),
            None => (5, None),
        };
        if let Some(w) = w2 {
            warnings.push(w);
        }
        let timeout = t_raw.min(max_wait_s).max(0);
        let poll_interval = p_raw.max(2);
        return json!({
            "ok": true,
            "action": "wait",
            "task_id": task_id,
            "timeout": timeout,
            "poll_interval": poll_interval,
            "unavailable": format!("Task {task_id} is unavailable; no terminal outcome is verified."),
            "warnings": warnings,
        });
    }
    json!({
        "ok": false,
        "text": format!("Error: Unknown task polling action: {action}. Use list/wait/status."),
    })
}

/// Format `await_task` non-terminal outcome text (`interrupted`, `timeout`).
pub fn format_await_outcome(
    kind: &str,
    task_id: &str,
    timeout: i64,
    snapshot: &str,
    poll_wait_cap_s: i64,
) -> String {
    match kind {
        "interrupted" => format!(
            "Wait ended early: new input is waiting for this turn and is delivered right after this tool call; no terminal outcome is verified.\n{snapshot}"
        ),
        "timeout" => format!(
            "Wait bound reached after {timeout}s; no terminal outcome is verified.\n{snapshot}\nUse poll(id='{task_id}', wait_s={poll_wait_cap_s}) only when no useful work remains."
        ),
        _ => snapshot.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coerce_int_rejects_booleans_and_parses_strings() {
        assert_eq!(coerce_int_arg("timeout", Some(&json!("60")), 5).0, 60);
        assert_eq!(coerce_int_arg("timeout", Some(&json!(true)), 5).0, 5);
        assert!(coerce_int_arg("timeout", Some(&json!(true)), 5).1.is_some());
    }

    #[test]
    fn owner_schedule_update_validation_catches_disallowed_fields() {
        assert!(validate_owner_schedule_update(Some(&json!({"name": "ok"}))).is_ok());
        assert!(validate_owner_schedule_update(Some(&json!({"enabled": false}))).is_err());
        assert!(validate_owner_schedule_update(Some(&json!({}))).is_err());
    }

    #[test]
    fn role_create_enforces_worker_one_shot_and_code_execution() {
        let err = validate_role_create(
            "worker",
            false,
            &json!({"name": "n", "schedule": "*/5 * * * *", "purpose": "p", "idempotency_key": "k"}),
        )
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("scheduler_worker_one_shot"));
        let err = validate_role_create(
            "coordinator",
            false,
            &json!({"name": "n", "schedule": "*/5 * * * *", "task_type": "command", "command": "ls", "purpose": "p", "idempotency_key": "k"}),
        )
        .unwrap_err();
        assert_eq!(
            err.code.as_deref(),
            Some("scheduler_capability_code_execution")
        );
    }
}
