//! Pure-Rust scheduler-manager validation, payload builders, due-task batch
//! evaluation, listing enrichment, built-in task specifications, and system
//! result formatters.

use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};
use serde_json::{json, Map, Value};

use crate::authority::{attribution, encode_json_value, json_truthy, row_scope};
use crate::contract::{
    RpcError, CODE_EXEC_TASK_TYPES, CREATOR_GRANT_KEY, OWNER_PAUSE_KEY, ROLE_CREATE_TASK_TYPES,
    SCHEDULABLE_TASK_TYPES,
};
use crate::cron::{
    cron_matches_fields, describe_cron, next_cron_run_naive, scheduled_occurrence_parts,
};
use crate::proactive::{
    derive_scheduled_condition_kind, parse_naive_iso, validate_condition_regex,
};

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
pub(crate) const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn sha256_lower_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    format!("{:x}", Sha256::digest(bytes))
}

/// Build a content-addressed, receipt-bounded (`<= MAX_RECEIPT_COMMAND_ID_BYTES`),
/// ASCII-control-free `command_id` over canonical sorted JSON
/// `{operation, owner_user_id, payload}` (plus optional `claimant` for claims).
pub(crate) fn content_addressed_command_id(
    operation: &str,
    owner_user_id: i64,
    candidate_prefix: &str,
    fallback_kind: &str,
    scope_parts: &[&str],
    payload: Value,
    claimant: Option<&str>,
) -> (Value, String) {
    let mut envelope = Map::with_capacity(if claimant.is_some() { 4 } else { 3 });
    envelope.insert("operation".to_owned(), Value::String(operation.to_owned()));
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    if let Some(claimant) = claimant {
        envelope.insert("claimant".to_owned(), Value::String(claimant.to_owned()));
    }
    envelope.insert("payload".to_owned(), payload);
    let envelope = Value::Object(envelope);
    let canonical = format_python_sorted_json(&envelope, true);
    let digest = sha256_lower_hex(canonical.as_bytes());
    let payload_out = match envelope {
        Value::Object(mut map) => map.remove("payload").unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let candidate = format!("{candidate_prefix}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        let scope_json = format_python_sorted_json(&json!(scope_parts), true);
        let scope_digest = sha256_lower_hex(scope_json.as_bytes());
        let fallback = format!("{fallback_kind}:{owner_user_id}:{scope_digest}:{digest}");
        if fallback.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
            && !fallback.bytes().any(|b| b.is_ascii_control())
        {
            fallback
        } else {
            let full_scope = format_python_sorted_json(
                &json!([fallback_kind, candidate_prefix, scope_parts]),
                true,
            );
            let full_scope_digest = sha256_lower_hex(full_scope.as_bytes());
            format!("scheduler:{owner_user_id}:{full_scope_digest}:{digest}")
        }
    };
    (payload_out, cmd_id)
}

pub const TASK_UPDATE_ALLOWED_FIELDS: [&str; 22] = [
    "name",
    "schedule",
    "command",
    "task_type",
    "description",
    "enabled",
    "notify_on_failure",
    "notify_on_success",
    "max_runtime",
    "target_conv_id",
    "source_conv_id",
    "tools_config",
    "poll_count",
    "last_poll_at",
    "last_poll_decision",
    "last_poll_reason",
    "last_execution_at",
    "last_execution_task_id",
    "last_execution_status",
    "execution_count",
    "max_executions",
    "expires_at",
];

pub fn claim_column(task_type: Option<&str>) -> &'static str {
    if task_type == Some("agent") {
        "last_poll_at"
    } else {
        "last_run"
    }
}

pub fn owner_user_id(value: &str) -> Result<i64, String> {
    let owner: i64 = value
        .trim()
        .parse()
        .map_err(|_| "scheduled task is missing a numeric owner".to_owned())?;
    if owner < 1 {
        return Err("scheduled task owner must be positive".to_owned());
    }
    Ok(owner)
}

pub fn task_owner_user_id_from_value(task: &Value) -> Result<i64, RpcError> {
    let Some(val) = task.get("user_id") else {
        return Err(RpcError::value("scheduled task is missing a numeric owner"));
    };
    let owner = match val {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| {
                        f.is_finite()
                            && f.fract() == 0.0
                            && *f >= i64::MIN as f64
                            && *f < 9_223_372_036_854_775_808.0
                    })
                    .map(|f| f as i64)
            })
            .ok_or_else(|| RpcError::value("scheduled task is missing a numeric owner"))?,
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| RpcError::value("scheduled task is missing a numeric owner"))?,
        Value::Bool(b) => i64::from(*b),
        _ => return Err(RpcError::value("scheduled task is missing a numeric owner")),
    };
    if owner < 1 {
        return Err(RpcError::value("scheduled task owner must be positive"));
    }
    Ok(owner)
}

pub fn require_agent_command(command: &str) -> Result<(), String> {
    if command.trim().is_empty() {
        return Err(
            "task_type='agent' requires a non-empty command: it is the instruction the agent \
             executes when ready (condition_command only decides when), so an agent without one \
             could never act."
                .to_owned(),
        );
    }
    Ok(())
}

pub fn require_code_exec_allowed(task_type: &str, allow_code_exec: bool) -> Result<(), String> {
    if CODE_EXEC_TASK_TYPES.contains(&task_type) && !allow_code_exec {
        return Err(format!(
            "task_type='{task_type}' is disabled on this deployment \
             (SCHEDULER_ALLOW_CODE_EXEC is off). Use task_type='prompt' or 'agent' for \
             LLM-driven tasks."
        ));
    }
    Ok(())
}

pub fn require_schedulable_type_change(
    current_type: &str,
    new_type: &str,
    allow_code_exec: bool,
) -> Result<(), String> {
    if !SCHEDULABLE_TASK_TYPES.contains(&current_type)
        || !SCHEDULABLE_TASK_TYPES.contains(&new_type)
    {
        return Err(format!(
            "task_type cannot change from '{current_type}' to '{new_type}': only {} are \
             interchangeable; built-in and service tasks keep the type their owner created.",
            SCHEDULABLE_TASK_TYPES.join(", ")
        ));
    }
    require_code_exec_allowed(new_type, allow_code_exec)
}

pub fn validate_cron_schedule(
    expression: &str,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
) -> Result<(), String> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "Invalid cron expression (need 5 fields): {expression}"
        ));
    }
    crate::cron::validate_cron_expression(expression)?;
    cron_matches_fields(
        expression,
        minute as i32,
        hour as i32,
        day as i32,
        month as i32,
        0,
    )?;
    let now = NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|date| date.and_hms_opt(hour, minute, 0))
        .ok_or("invalid cron clock")?;
    match next_cron_run_naive(expression, now, 366)? {
        Some(_) => Ok(()),
        None => Err(format!(
            "Cron expression '{expression}' does not match any date in the next year — check \
             the day-of-month / month fields."
        )),
    }
}

/// Validate either a `once:YYYY-MM-DD HH:MM` schedule or a 5-field cron schedule.
pub fn validate_schedule(schedule: &str, now_iso: &str) -> Result<(), String> {
    let now = parse_naive_iso(now_iso).ok_or_else(|| format!("invalid clock: {now_iso}"))?;
    if let Some(raw_once) = schedule.strip_prefix("once:") {
        let raw = raw_once.trim();
        let Some(target) = parse_naive_iso(raw) else {
            return Err(format!(
                "Invalid one-time schedule '{raw}': expected 'once:YYYY-MM-DD HH:MM'. (Invalid isoformat string: '{raw}')"
            ));
        };
        if target <= now {
            return Err(format!(
                "One-time schedule '{raw}' is in the past — it would never fire. Pick a future time."
            ));
        }
        return Ok(());
    }
    validate_cron_schedule(
        schedule,
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
    )
    .map_err(|e| {
        if e.contains("does not match any date") {
            e
        } else {
            format!("Invalid schedule: {e}")
        }
    })
}

pub fn claim_request(
    task: &Value,
    now_text: &str,
    claimant: &str,
    minimum_interval: &Value,
) -> Result<(String, Value, String), RpcError> {
    let task_id = task
        .get("id")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .ok_or_else(|| RpcError::key_error("id"))?;
    let user_id = task_owner_user_id_from_value(task)?;
    let task_type = task.get("task_type").and_then(Value::as_str).unwrap_or("");
    let lane = if task_type == "agent" { "poll" } else { "run" };
    let payload = json!({
        "task_id": task_id,
        "user_id": user_id,
        "lane": lane,
        "now": now_text,
        "minimum_interval_seconds": minimum_interval,
    });
    let candidate_prefix = format!("scheduler.claim:{task_id}:{now_text}:{claimant}");
    let (payload, command_id) = content_addressed_command_id(
        "scheduler.task.claim_due",
        user_id,
        &candidate_prefix,
        "scheduler.claim",
        &[&task_id, now_text, claimant],
        payload,
        Some(claimant),
    );
    Ok(("scheduler.task.claim_due".to_owned(), payload, command_id))
}

pub fn claim_outcome(result: &Value) -> bool {
    result.get("claimed").is_some_and(json_truthy)
}

pub fn run_claimed_kind(task_type: &str) -> &'static str {
    if task_type == "agent" {
        "proactive"
    } else {
        "record"
    }
}

pub fn thread_name(task_id: &str) -> String {
    format!("tofu-scheduled-{task_id}")
}

pub fn run_result_request(
    task: &Value,
    success: bool,
    result: &str,
    now_text: &str,
) -> Result<(String, Value, String), RpcError> {
    let task_id = task
        .get("id")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .ok_or_else(|| RpcError::key_error("id"))?;
    let user_id = task_owner_user_id_from_value(task)?;
    let payload = json!({
        "task_id": task_id,
        "user_id": user_id,
        "now": now_text,
        "result": result,
        "success": success,
    });
    let candidate_prefix = format!("scheduler.result:{task_id}:{now_text}");
    let (payload, command_id) = content_addressed_command_id(
        "scheduler.task.record_result",
        user_id,
        &candidate_prefix,
        "scheduler.result",
        &[&task_id, now_text],
        payload,
        None,
    );
    Ok((
        "scheduler.task.record_result".to_owned(),
        payload,
        command_id,
    ))
}

pub fn execution_log_entry(
    task: &Value,
    success: bool,
    result: &str,
    now_text: &str,
) -> Result<Value, RpcError> {
    let task_id = task
        .get("id")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .ok_or_else(|| RpcError::key_error("id"))?;
    let user_id = task_owner_user_id_from_value(task)?;
    let task_name = task
        .get("name")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Null => "None".to_owned(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    let truncated: String = result.chars().take(2000).collect();
    Ok(json!({
        "task_id": task_id,
        "user_id": user_id,
        "task_name": task_name,
        "time": now_text,
        "success": success,
        "result": truncated,
    }))
}

pub fn format_code_output(
    task_type: &str,
    stdout: &str,
    stderr: &str,
    returncode: i64,
    error: Option<&str>,
) -> (bool, String) {
    if let Some(err) = error {
        if !err.is_empty() {
            return (false, err.to_owned());
        }
    }
    let mut output = stdout.to_owned();
    if !stderr.is_empty() {
        output.push_str("\n[stderr] ");
        output.push_str(stderr);
    }
    let text = if task_type == "command" {
        if output.trim().is_empty() {
            format!("(exit code: {returncode})")
        } else {
            output
        }
    } else if output.is_empty() {
        format!("(exit code: {returncode})")
    } else {
        output
    };
    (returncode == 0, text)
}

pub fn format_storage_backup(summary: &Value) -> Result<String, RpcError> {
    let err = || RpcError::runtime("storage backup returned an invalid result");
    let Some(obj) = summary.as_object() else {
        return Err(err());
    };
    if obj.get("ok") != Some(&Value::Bool(true)) {
        return Err(err());
    }
    let backup = obj
        .get("backup")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(err)?;
    let manifest = obj
        .get("manifest")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(err)?;
    let bytes = obj
        .get("bytes")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .filter(|&b| b >= 0)
        .ok_or_else(err)?;
    let size_mib = bytes as f64 / (1024.0 * 1024.0);
    Ok(format!(
        "backup ok: {backup} ({size_mib:.1} MiB; manifest {manifest})"
    ))
}

pub fn format_storage_reclaim(result: &Value) -> Result<String, RpcError> {
    let Some(obj) = result.as_object() else {
        return Err(RpcError::runtime(
            "storage reclaim returned an invalid result",
        ));
    };
    let reclaimed = obj.get("reclaimed").and_then(Value::as_i64).unwrap_or(0);
    let reclaimed_bytes = obj
        .get("reclaimed_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let freed_mib = reclaimed_bytes as f64 / (1024.0 * 1024.0);
    let epochs = obj
        .get("epochs_completed")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut summary = format!(
        "reclaim requested: {reclaimed} blocks ({freed_mib:.1} MiB) freed over {epochs} passes since the storage engine started"
    );
    if obj.get("epoch_in_progress").is_some_and(json_truthy) {
        summary.push_str("; a pass is running");
    }
    Ok(summary)
}

pub fn format_reserve_reclaim(result: &Value) -> String {
    let field = |k: &str| match result.get(k) {
        None => "0".to_owned(),
        Some(Value::Null) => "None".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    format!(
        "reclaimed {}/{} hold(s), {}µ (errors={})",
        field("reclaimed"),
        field("candidates"),
        field("reclaimed_micro"),
        field("errors"),
    )
}

/// Format sorted JSON matching Python's `json.dumps(val, sort_keys=True, ensure_ascii=...)`.
pub fn format_python_sorted_json(value: &Value, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_python_json(value, ensure_ascii, &mut out);
    out
}

fn write_python_json(value: &Value, ensure_ascii: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_python_string(s, ensure_ascii, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_python_json(item, ensure_ascii, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            out.push('{');
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_python_string(k, ensure_ascii, out);
                out.push_str(": ");
                write_python_json(v, ensure_ascii, out);
            }
            out.push('}');
        }
    }
}

fn write_python_string(text: &str, ensure_ascii: bool, out: &mut String) {
    if !ensure_ascii {
        out.push_str(&serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned()));
        return;
    }
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) <= 0x7f => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

pub fn daily_report_result(summary: &Value) -> (bool, String) {
    let ok = summary.get("ok").is_some_and(json_truthy);
    (ok, format_python_sorted_json(summary, false))
}

pub fn sorted_json_result(summary: &Value) -> String {
    format_python_sorted_json(summary, true)
}

/// Validate and build the `scheduler.task.create` payload.
pub fn prepare_create_task(
    user_id: i64,
    task_id: &str,
    name: &str,
    schedule: &str,
    command: &str,
    task_type: &str,
    description: &str,
    notify_on_failure: bool,
    notify_on_success: bool,
    max_runtime: i64,
    target_conv_id: &str,
    source_conv_id: &str,
    tools_config: &Value,
    max_executions: i64,
    expires_at: &str,
    condition_command: &str,
    condition_regex: &str,
    creator_grant: Option<&Value>,
    allow_code_exec: bool,
    now_iso: &str,
) -> Result<Value, RpcError> {
    require_code_exec_allowed(task_type, allow_code_exec).map_err(RpcError::value)?;

    let mut cfg = tools_config.as_object().cloned().unwrap_or_default();
    let mut reserved = Vec::new();
    for key in [CREATOR_GRANT_KEY, OWNER_PAUSE_KEY] {
        if cfg.contains_key(key) {
            reserved.push(key);
        }
    }
    reserved.sort_unstable();
    if !reserved.is_empty() {
        return Err(RpcError::value(format!(
            "tools_config cannot set {}: the scheduler records an agent task's creator grant and the owner's pause itself",
            reserved.join(", ")
        )));
    }
    if let Some(grant) = creator_grant {
        if !grant.is_null() {
            if !ROLE_CREATE_TASK_TYPES.contains(&task_type) || task_type == "project_wake" {
                return Err(RpcError::value(format!(
                    "a creator grant attributes a prompt or code task, not '{task_type}'"
                )));
            }
            cfg.insert(CREATOR_GRANT_KEY.to_owned(), grant.clone());
        }
    }
    if task_type == "agent" {
        require_agent_command(command).map_err(RpcError::value)?;
        validate_condition_regex(condition_command, condition_regex).map_err(RpcError::value)?;
    }
    validate_schedule(schedule, now_iso).map_err(RpcError::value)?;

    let condition_kind = derive_scheduled_condition_kind(task_type, condition_command);
    Ok(json!({
        "task_id": task_id,
        "user_id": user_id,
        "name": name,
        "schedule": schedule,
        "task_type": task_type,
        "command": command,
        "description": description,
        "enabled": true,
        "notify_on_failure": notify_on_failure,
        "notify_on_success": notify_on_success,
        "max_runtime": max_runtime,
        "created_at": now_iso,
        "updated_at": now_iso,
        "target_conv_id": target_conv_id,
        "source_conv_id": source_conv_id,
        "tools_config": Value::Object(cfg),
        "max_executions": max_executions,
        "expires_at": expires_at,
        "condition_kind": condition_kind,
        "condition_command": condition_command,
        "condition_regex": condition_regex,
    }))
}

/// Filter, validate, and build the `scheduler.task.update` payload.
pub fn prepare_update_task(
    task_id: &str,
    user_id: i64,
    kwargs: &Value,
    current: Option<&Value>,
    allow_code_exec: bool,
    now_iso: &str,
) -> Result<Option<Value>, RpcError> {
    let Some(map) = kwargs.as_object() else {
        return Ok(None);
    };
    let mut updates = Map::new();
    for (k, v) in map {
        if TASK_UPDATE_ALLOWED_FIELDS.contains(&k.as_str()) {
            updates.insert(k.clone(), v.clone());
        }
    }
    if updates.is_empty() {
        return Ok(None);
    }
    if updates.contains_key("command") || updates.contains_key("task_type") {
        let Some(curr) = current else {
            return Ok(None);
        };
        let curr_type = curr.get("task_type").and_then(Value::as_str).unwrap_or("");
        let new_type = updates
            .get("task_type")
            .and_then(Value::as_str)
            .unwrap_or(curr_type);
        if new_type != curr_type {
            require_schedulable_type_change(curr_type, new_type, allow_code_exec)
                .map_err(RpcError::value)?;
        }
        if new_type == "agent" {
            let cmd = updates
                .get("command")
                .or_else(|| curr.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("");
            require_agent_command(cmd).map_err(RpcError::value)?;
        }
        if new_type != curr_type {
            let cond_cmd = curr
                .get("condition_command")
                .and_then(Value::as_str)
                .unwrap_or("");
            let kind = derive_scheduled_condition_kind(new_type, cond_cmd);
            updates.insert("condition_kind".into(), json!(kind));
        }
    }
    if let Some(sched_val) = updates.get("schedule") {
        let sched_str = sched_val
            .as_str()
            .ok_or_else(|| RpcError::value("Invalid schedule: must be a string"))?;
        validate_schedule(sched_str, now_iso).map_err(RpcError::value)?;
    }
    updates.insert("updated_at".into(), json!(now_iso));
    if let Some(Value::String(raw_cfg)) = updates.get("tools_config").cloned() {
        let parsed = serde_json::from_str::<Value>(&raw_cfg)
            .map_err(|e| RpcError::value(format!("invalid tools_config JSON: {e}")))?;
        updates.insert("tools_config".into(), parsed);
    }
    updates.insert("task_id".into(), json!(task_id));
    updates.insert("user_id".into(), json!(user_id));
    Ok(Some(Value::Object(updates)))
}

/// Plan an owner `control_task` action (`disable`, `enable`, `delete`).
pub fn prepare_control_task(action: &str, row: &Value) -> Result<Value, RpcError> {
    if !matches!(action, "disable" | "enable" | "delete") {
        return Err(RpcError::value(format!(
            "unknown owner control: '{action}'"
        )));
    }
    let scope = row_scope(row)?;
    if action == "delete" {
        return Ok(json!({
            "mode": "delete",
            "scope": scope,
        }));
    }
    let enabled = action == "enable";
    if scope == "project" && row.get("task_type").and_then(Value::as_str) != Some("project_wake") {
        let mut cfg = match row.get("tools_config") {
            Some(Value::String(s)) => {
                let source = if s.is_empty() { "{}" } else { s.as_str() };
                serde_json::from_str::<Value>(source)
                    .map_err(|e| RpcError::value(e.to_string()))?
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
            }
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        if action == "disable" {
            cfg.insert(OWNER_PAUSE_KEY.into(), Value::Bool(true));
        } else {
            cfg.remove(OWNER_PAUSE_KEY);
        }
        return Ok(json!({
            "mode": "update_with_config",
            "scope": scope,
            "enabled": enabled,
            "tools_config": Value::Object(cfg),
        }));
    }
    Ok(json!({
        "mode": "update",
        "scope": scope,
        "enabled": enabled,
    }))
}

pub fn validate_settle_execution(status: &str, now: &Value) -> Result<(), String> {
    if !matches!(status, "ok" | "error") {
        return Err("Invalid execution settlement".to_owned());
    }
    let Some(now_str) = now.as_str() else {
        return Err("Invalid execution settlement".to_owned());
    };
    if now_str.is_empty() || now_str.chars().count() > 64 {
        return Err("Invalid execution settlement".to_owned());
    }
    Ok(())
}

pub fn validate_execution_lookup(lookup: &Value) -> Result<bool, String> {
    let Some(obj) = lookup.as_object() else {
        return Err("Invalid execution lookup response".to_owned());
    };
    if obj.len() != 2 || !obj.contains_key("indexed") || !obj.contains_key("matched") {
        return Err("Invalid execution lookup response".to_owned());
    }
    let Some(indexed) = obj.get("indexed").and_then(Value::as_bool) else {
        return Err("Invalid execution lookup response".to_owned());
    };
    let Some(matched) = obj.get("matched").and_then(Value::as_bool) else {
        return Err("Invalid execution lookup response".to_owned());
    };
    if !indexed && matched {
        return Err("Invalid execution lookup response".to_owned());
    }
    Ok(indexed && !matched)
}

/// Enrich listed task rows with `next_run`, `schedule_human`, and `attribution`
/// in one batch call.
pub fn enrich_listed_tasks(rows: &[Value], now_iso: &str) -> Result<Vec<Value>, RpcError> {
    let now = parse_naive_iso(now_iso).ok_or_else(|| RpcError::value("invalid clock"))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut obj = row.as_object().cloned().unwrap_or_default();
        if let Some(cfg) = obj.get("tools_config") {
            if cfg.is_object() || cfg.is_array() {
                obj.insert("tools_config".into(), Value::String(encode_json_value(cfg)));
            }
        }
        let schedule = obj
            .get("schedule")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let enabled = obj.get("enabled").is_some_and(json_truthy);
        let next_run = if !schedule.starts_with("once:") && enabled {
            match next_cron_run_naive(&schedule, now, 366) {
                Ok(Some(dt)) => Value::String(dt.format("%Y-%m-%dT%H:%M:%S").to_string()),
                _ => Value::Null,
            }
        } else {
            Value::Null
        };
        let schedule_human = if let Some(rest) = schedule.strip_prefix("once:") {
            format!("once at {rest}")
        } else {
            describe_cron(&schedule)
        };
        obj.insert("next_run".into(), next_run);
        obj.insert("schedule_human".into(), Value::String(schedule_human));
        let row_val = Value::Object(obj);
        let attr = attribution(&row_val)?;
        out.push(json!({
            "task": row_val,
            "attribution": attr,
        }));
    }
    Ok(out)
}

/// Evaluate all enabled scheduled tasks for a single tick (`_check_and_run_due_tasks`)
/// in one pure-Rust pass. Returns an ordered list of actions:
///   - `startup_claim`
///   - `once_due`
///   - `once_invalid`
///   - `cron_due`
///   - `cron_invalid`
pub fn evaluate_due_tasks(
    tasks: &[Value],
    startup_task_ids: &[String],
    now_iso: &str,
) -> Result<Vec<Value>, RpcError> {
    let now: NaiveDateTime =
        parse_naive_iso(now_iso).ok_or_else(|| RpcError::value("invalid clock"))?;
    let mut actions = Vec::new();

    for (index, task) in tasks.iter().enumerate() {
        let task_id = task
            .get("id")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let schedule = task.get("schedule").and_then(Value::as_str).unwrap_or("");
        let occ = scheduled_occurrence_parts(
            schedule,
            now.year(),
            now.month(),
            now.day(),
            now.hour(),
            now.minute(),
        )
        .ok();
        if startup_task_ids.iter().any(|id| id == &task_id) {
            actions.push(json!({"index": index, "kind": "startup_claim", "occurrence": occ}));
            continue;
        }
        if let Some(raw_once) = schedule.strip_prefix("once:") {
            let Some(target) = parse_naive_iso(raw_once.trim()) else {
                actions.push(json!({
                    "index": index,
                    "kind": "once_invalid",
                    "schedule": schedule,
                }));
                continue;
            };
            if now >= target {
                let run_count = task.get("run_count").and_then(Value::as_i64).unwrap_or(0);
                if run_count > 0 {
                    continue;
                }
                let col = claim_column(task.get("task_type").and_then(Value::as_str));
                if task.get(col).is_some_and(json_truthy) {
                    continue;
                }
                actions.push(json!({"index": index, "kind": "once_due", "occurrence": occ}));
            }
            continue;
        }
        match cron_matches_fields(
            schedule,
            now.minute() as i32,
            now.hour() as i32,
            now.day() as i32,
            now.month() as i32,
            now.weekday().num_days_from_monday() as i32,
        ) {
            Ok(true) => {
                actions.push(json!({"index": index, "kind": "cron_due", "occurrence": occ}))
            }
            Ok(false) => {}
            Err(err) => actions.push(json!({
                "index": index,
                "kind": "cron_invalid",
                "schedule": schedule,
                "error": err,
            })),
        }
    }
    Ok(actions)
}

/// Canonical built-in default task specifications registered by `ScheduledTaskManager`.
pub fn builtin_task_spec(key: &str) -> Option<Value> {
    match key {
        "storage-backup" => Some(json!({
            "name": "Storage Backup",
            "schedule": "0 2 * * *",
            "command": "storage.system.backup",
            "task_type": "storage_backup",
            "description": "Nightly verified Sidecar snapshot with a durable checksum manifest under data/backups/. Auto-registered by lib.scheduler.manager.",
            "enabled": true,
            "reconcile_enabled": false,
        })),
        "storage-reclaim" => Some(json!({
            "name": "Storage Reclaim",
            "schedule": "30 3 * * *",
            "command": "storage.system.reclaim",
            "task_type": "storage_reclaim",
            "description": "Frees disk space the database no longer needs. The cleanup runs on its own in the background; this daily run asks it to check now and records how much space it has freed. Turn this task off to pause the cleanup at once: work in progress stops at its next step. Turn it on to resume. The choice stays in effect across restarts. Auto-registered by lib.scheduler.manager.",
            "max_runtime": 300,
            "enabled": true,
            "reconcile_enabled": false,
        })),
        "daily-provider-probe" => Some(json!({
            "system_key": "daily-provider-probe",
            "name": "Daily Provider Detection",
            "schedule": "0 8 * * *",
            "command": "Fresh detection and recommended grant removal",
            "task_type": "provider_probe_daily",
            "description": "Daily 08:00 server-local detection and automatic recommended disables.",
            "enabled": true,
            "reconcile_enabled": false,
        })),
        "model-intelligence-update" => Some(json!({
            "system_key": "model-intelligence-update",
            "name": "Model Intelligence Update",
            "schedule": "30 8 * * *",
            "command": "Refresh model registry, scores, and prices",
            "task_type": "model_intelligence_daily",
            "description": "Daily 08:30 server-local world-catalog sync, OpenRouter pricing fills, and Artificial Analysis score refresh.",
            "enabled": true,
            "reconcile_enabled": false,
        })),
        "daily-report-backfill" => Some(json!({
            "system_key": "daily-report-backfill",
            "name": "Daily Report Backfill",
            "schedule": "0 */6 * * *",
            "command": "lib.daily_report._backfill_yesterday_if_missing()",
            "task_type": "daily_report_backfill",
            "description": "Generates yesterday's owner-scoped report only when it is missing. Auto-registered by lib.scheduler.manager.",
            "max_runtime": 900,
            "enabled": true,
            "reconcile_enabled": true,
        })),
        "proactive-digest" => Some(json!({
            "system_key": "proactive-digest",
            "name": "Proactive Digest",
            "schedule": "0 21 * * *",
            "command": "Deterministic daily digest for the owner",
            "task_type": "proactive_digest",
            "description": "Assembles open decisions, overdue commitments, faults and deliveries from durable records; no model request. Skipped when empty.",
            "max_runtime": 300,
            "enabled": true,
            "reconcile_enabled": false,
        })),
        "proactive-quiet-release" => Some(json!({
            "system_key": "proactive-quiet-release",
            "name": "Quiet-Hours Release",
            "schedule": "0 8 * * *",
            "command": "Release relays held during quiet hours",
            "task_type": "proactive_quiet_release",
            "description": "Releases report and question relays held during quiet hours as one deterministic owner message and one Router notice.",
            "max_runtime": 300,
            "enabled": true,
            "reconcile_enabled": false,
        })),
        "billing-reserve-reclaim" => Some(json!({
            "system_key": "billing-reserve-reclaim",
            "name": "Billing Reserve Reclaim",
            "schedule": "*/5 * * * *",
            "command": "lib.billing.wallet_janitor.sweep_stale_reserves()",
            "task_type": "reserve_reclaim",
            "description": "Releases billing reservations orphaned by a crash/abort before settle (older than TOFU_BILLING_RESERVE_TTL, default 30 min). Money-correctness safety net. Auto-registered by lib.scheduler.manager.",
            "max_runtime": 300,
            "reconcile_enabled": true,
        })),
        _ => None,
    }
}

pub fn service_task_metadata() -> Value {
    json!({
        "failures": {
            "router_watchdog_review": "Router Watchdog review failed (see logs)",
            "proactive_digest": "Proactive digest failed (see logs)",
            "router_portfolio_review": "Portfolio review failed (see logs)",
            "proactive_quiet_release": "Quiet-hours release failed (see logs)",
            "project_wake": "Project wake failed (see logs)",
            "coordinator_commitment_due": "Coordinator commitment-due wake failed (see logs)",
        },
        "log_messages": {
            "router_watchdog_review": "[Scheduler] Router Watchdog review failed",
            "proactive_digest": "[Scheduler] Proactive digest failed",
            "router_portfolio_review": "[Scheduler] Portfolio review failed",
            "proactive_quiet_release": "[Scheduler] Quiet-hours release failed",
            "project_wake": "[Scheduler] Project wake failed",
            "coordinator_commitment_due": "[Scheduler] Coordinator commitment-due wake failed",
        }
    })
}

/// Stable command identity of one Watchdog review occurrence.
///
/// A retry of the same scheduler occurrence passes the same `occurrence`, so
/// the conversation command service replays the first Turn instead of opening
/// another one; the next cron point passes a different occurrence.
pub fn watchdog_review_command_id(owner: i64, task_id: &str, occurrence: &str) -> String {
    use sha2::{Digest, Sha256};

    let identity = serde_json::json!([owner, task_id, occurrence]).to_string();
    let mut hasher = Sha256::new();
    hasher.update(identity.as_bytes());
    format!("router-watchdog-review:{:x}", hasher.finalize())
}

/// Build the `scheduler.task.ensure` command tuple for `_ensure_keyed_task`.
pub fn prepare_ensure_keyed_task(
    owner_user_id: i64,
    system_key: &str,
    name: &str,
    schedule: &str,
    command: &str,
    task_type: &str,
    description: &str,
    max_runtime: i64,
    enabled: bool,
    reconcile_enabled: bool,
    now_iso: &str,
    cmd_suffix: &str,
) -> Value {
    let payload = json!({
        "system_key": system_key,
        "task_id": format!("system-{owner_user_id}-{system_key}"),
        "user_id": owner_user_id,
        "name": name,
        "schedule": schedule,
        "task_type": task_type,
        "command": command,
        "description": description,
        "enabled": enabled,
        "reconcile_enabled": reconcile_enabled,
        "notify_on_failure": true,
        "notify_on_success": false,
        "max_runtime": max_runtime,
        "created_at": now_iso,
        "updated_at": now_iso,
        "tools_config": {},
        "condition_kind": "llm",
    });
    let candidate_prefix = format!("scheduler.ensure:{system_key}:{cmd_suffix}");
    let (payload, command_id) = content_addressed_command_id(
        "scheduler.task.ensure",
        owner_user_id,
        &candidate_prefix,
        "scheduler.ensure",
        &[system_key, cmd_suffix],
        payload,
        None,
    );
    json!({
        "operation": "scheduler.task.ensure",
        "payload": payload,
        "command_id": command_id,
    })
}

/// Validate `lookup` and build the `scheduler.task.settle_execution` command.
pub fn finalize_settle_execution(
    user_id: i64,
    execution_task_id: &Value,
    status: &str,
    now: &str,
    lookup: &Value,
    cmd_suffix: &str,
) -> Result<Value, String> {
    if validate_execution_lookup(lookup)? {
        return Ok(json!({"short_circuit": true, "result": {"changed": 0}}));
    }
    let exec_str = match execution_task_id {
        Value::String(s) => s.clone(),
        Value::Object(_) | Value::Array(_) => {
            // Keep the compact ID spelling stable even with serde_json's
            // preserve_order feature. The submitted payload keeps its order.
            let mut id = execution_task_id.clone();
            id.sort_all_objects();
            id.to_string()
        }
        other => other.to_string(),
    };
    let payload = json!({
        "user_id": user_id,
        "execution_task_id": execution_task_id,
        "status": status,
        "now": now,
    });
    let candidate_prefix = format!("scheduler.settle:{user_id}:{exec_str}:{cmd_suffix}");
    let (payload, command_id) = content_addressed_command_id(
        "scheduler.task.settle_execution",
        user_id,
        &candidate_prefix,
        "scheduler.settle",
        &[&exec_str, cmd_suffix],
        payload,
        None,
    );
    Ok(json!({
        "short_circuit": false,
        "operation": "scheduler.task.settle_execution",
        "payload": payload,
        "command_id": command_id,
    }))
}

/// Combine `run_result_request`, `execution_log_entry`, and log preview in one RPC.
pub fn prepare_run_record(
    task: &Value,
    success: bool,
    result: &str,
    now_text: &str,
) -> Result<Value, RpcError> {
    let (operation, payload, command_id) = run_result_request(task, success, result, now_text)?;
    let log_entry = execution_log_entry(task, success, result, now_text)?;
    let preview: String = result.chars().take(200).collect();
    Ok(json!({
        "operation": operation,
        "payload": payload,
        "command_id": command_id,
        "log_entry": log_entry,
        "preview": preview,
    }))
}

/// Filter in-memory execution log entries by owner (and optional task_id) with
/// exact Python `visible[-limit:]` slicing semantics.
pub fn filter_execution_log(
    entries: &[Value],
    user_id: i64,
    task_id: Option<&str>,
    limit: i64,
) -> Vec<Value> {
    let visible: Vec<Value> = entries
        .iter()
        .filter(|entry| {
            let entry_uid = match entry.get("user_id") {
                Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
                Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
                Some(Value::Bool(b)) => i64::from(*b),
                _ => 0,
            };
            if entry_uid != user_id {
                return false;
            }
            if let Some(tid) = task_id {
                return entry.get("task_id").and_then(Value::as_str) == Some(tid);
            }
            true
        })
        .cloned()
        .collect();
    let len = visible.len();
    if limit <= 0 {
        // Match Python: visible[-0:] == visible[:] when limit == 0;
        // for negative limit, Python visible[-(-k):] == visible[k:].
        let skip = usize::try_from(limit.unsigned_abs()).unwrap_or(usize::MAX);
        return visible.into_iter().skip(skip).collect();
    }
    let keep = limit as usize;
    if keep >= len {
        visible
    } else {
        visible.into_iter().skip(len - keep).collect()
    }
}

/// Build the `PrincipalContext` specification for a task process.
pub fn task_principal_spec(
    task: &Value,
    system_scope: Option<&str>,
    process_tenant_id: Option<&Value>,
) -> Result<Value, RpcError> {
    let owner = task_owner_user_id_from_value(task)?;
    let tenant = process_tenant_id.cloned().unwrap_or(Value::Null);
    if let Some(scope) = system_scope {
        Ok(json!({
            "kind": "system",
            "subject_id": format!("scheduler.{scope}"),
            "owner_user_id": owner,
            "tenant_id": tenant,
            "scopes": [scope],
        }))
    } else {
        Ok(json!({
            "kind": "user",
            "subject_id": format!("scheduled-user:{owner}"),
            "owner_user_id": owner,
            "tenant_id": tenant,
            "scopes": ["agents:scheduler"],
        }))
    }
}

/// Pure preflight routing & policy check for `ScheduledTaskManager._execute_task`.
pub fn plan_task_execution(
    task_type: &str,
    task_id: &str,
    task_name: &str,
    allow_code_exec: bool,
    backups_enabled: bool,
    grant_workspace: Option<&str>,
    workspace_exists: bool,
    service_task_types: &[String],
) -> Value {
    if task_type == "storage_backup" && !backups_enabled {
        return json!({
            "action": "return",
            "ok": false,
            "text": "Blocked: application-managed database backups are unavailable on this deployment.",
            "log_level": "warning",
            "log_message": format!(
                "[Scheduler] Blocked application-managed database maintenance task type={task_type} id={task_id} on this deployment"
            ),
        });
    }
    if CODE_EXEC_TASK_TYPES.contains(&task_type) {
        if !allow_code_exec {
            return json!({
                "action": "return",
                "ok": false,
                "text": "Blocked: code execution disabled on this deployment.",
                "log_level": "warning",
                "log_message": format!(
                    "[Scheduler] Blocked {task_type} task \"{task_name}\" — SCHEDULER_ALLOW_CODE_EXEC is off"
                ),
            });
        }
        if let Some(cwd) = grant_workspace {
            if !workspace_exists {
                return json!({
                    "action": "return",
                    "ok": false,
                    "text": format!(
                        "The creator's workspace {cwd} no longer exists; nothing ran. The owner or the creator's lead can delete this task, or an agent holding code execution can schedule it again from its own project."
                    ),
                });
            }
        }
        let error_text = "Command execution error (see logs)";
        return json!({
            "action": "code_exec",
            "cwd": grant_workspace,
            "error_text": error_text,
        });
    }
    match task_type {
        "prompt"
        | "storage_backup"
        | "storage_reclaim"
        | "provider_probe_daily"
        | "model_intelligence_daily"
        | "daily_report_backfill"
        | "reserve_reclaim" => json!({"action": task_type}),
        _ if service_task_types.iter().any(|s| s == task_type) => json!({"action": "service"}),
        _ => json!({
            "action": "return",
            "ok": false,
            "text": format!("Unknown task type: {task_type}"),
        }),
    }
}

/// Evaluate `run_task_now` detect eligibility and build manual occurrence token.
pub fn plan_run_task_now(task: &Value, detect_only: bool, now_iso: &str) -> Value {
    let detect = task.get("task_type").and_then(Value::as_str) == Some("provider_probe_daily");
    let sys_key = task.get("system_key").and_then(Value::as_str).unwrap_or("");
    if detect_only && (!detect || sys_key != "daily-provider-probe") {
        return json!({"found": false});
    }
    json!({
        "found": true,
        "detect": detect,
        "occurrence": format!("manual:{now_iso}"),
    })
}

/// Parse and clamp `ScheduledTaskManager.stop(timeout=...)`.
pub fn parse_stop_timeout(raw: Option<&Value>) -> (f64, bool) {
    let parsed = match raw {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    };
    match parsed {
        Some(v) if v.is_finite() => (v.max(0.0), false),
        _ => (2.0, true),
    }
}

/// Ordered list of built-in bootstrap method keys for `start_scheduler_worker`.
pub fn bootstrap_plan(has_owner: bool, backups_enabled: bool) -> Vec<&'static str> {
    if !has_owner {
        return Vec::new();
    }
    let mut keys = vec!["daily_report", "provider_probe", "model_intelligence"];
    if backups_enabled {
        keys.push("storage_backup");
        keys.push("storage_reclaim");
    }
    keys.extend([
        "reserve_reclaim",
        "proactive_digest",
        "proactive_quiet_release",
        "router_portfolio_review",
        "router_health_checks",
    ]);
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_column_follows_the_task_lane() {
        assert_eq!(claim_column(Some("agent")), "last_poll_at");
        assert_eq!(claim_column(Some("prompt")), "last_run");
        assert_eq!(claim_column(None), "last_run");
    }

    #[test]
    fn owner_and_command_validation_enforce_positive_numeric_owners_and_agent_instructions() {
        assert_eq!(owner_user_id(" 7 "), Ok(7));
        assert_eq!(
            owner_user_id("0"),
            Err("scheduled task owner must be positive".to_owned())
        );
        assert_eq!(
            owner_user_id("-3"),
            Err("scheduled task owner must be positive".to_owned())
        );
        assert_eq!(
            owner_user_id("x"),
            Err("scheduled task is missing a numeric owner".to_owned())
        );
        assert_eq!(require_agent_command("do work"), Ok(()));
        let blank_err = require_agent_command("  \t\n ").unwrap_err();
        assert!(
            blank_err.contains("task_type='agent' requires a non-empty command"),
            "unexpected error: {blank_err}"
        );

        assert_eq!(
            task_owner_user_id_from_value(&json!({"user_id": 12})),
            Ok(12)
        );
        assert_eq!(
            task_owner_user_id_from_value(&json!({"user_id": " 9 "})),
            Ok(9)
        );
        assert_eq!(
            task_owner_user_id_from_value(&json!({"user_id": true})),
            Ok(1)
        );
        assert_eq!(
            task_owner_user_id_from_value(&json!({"user_id": false})),
            Err(RpcError::value("scheduled task owner must be positive"))
        );
        assert_eq!(
            task_owner_user_id_from_value(&json!({})),
            Err(RpcError::value("scheduled task is missing a numeric owner"))
        );
        assert_eq!(
            task_owner_user_id_from_value(&json!({"user_id": null})),
            Err(RpcError::value("scheduled task is missing a numeric owner"))
        );
    }

    #[test]
    fn type_changes_require_schedulable_types_and_code_permission() {
        assert_eq!(
            require_schedulable_type_change("prompt", "agent", false),
            Ok(())
        );
        assert_eq!(
            require_schedulable_type_change("prompt", "command", true),
            Ok(())
        );

        let code_exec_err =
            require_schedulable_type_change("prompt", "command", false).unwrap_err();
        assert!(
            code_exec_err.contains("SCHEDULER_ALLOW_CODE_EXEC is off"),
            "expected code-exec refusal, got: {code_exec_err}"
        );

        for (from, to, allow_code) in [
            ("command", "python", false),
            ("command", "python", true),
            ("project_wake", "prompt", true),
            ("storage_backup", "prompt", true),
        ] {
            let err = require_schedulable_type_change(from, to, allow_code).unwrap_err();
            assert!(
                err.contains(&format!("task_type cannot change from '{from}' to '{to}'"))
                    && err.contains("only command, prompt, agent are interchangeable"),
                "unexpected error for {from}->{to}: {err}"
            );
        }
    }

    #[test]
    fn cron_and_once_validation_report_exact_reasons() {
        assert_eq!(
            validate_cron_schedule("*/5 * * * *", 2026, 11, 30, 9, 0),
            Ok(())
        );
        let impossible = validate_cron_schedule("0 0 31 2 *", 2026, 1, 1, 0, 0).unwrap_err();
        assert!(
            impossible.contains("does not match any date in the next year"),
            "unexpected error: {impossible}"
        );

        let too_few = validate_cron_schedule("* * * *", 2026, 1, 1, 0, 0).unwrap_err();
        assert_eq!(too_few, "Invalid cron expression (need 5 fields): * * * *");

        assert_eq!(
            validate_schedule("once:2026-12-01 09:00", "2026-11-30T09:00:00"),
            Ok(())
        );
        let past_err =
            validate_schedule("once:2026-11-29 09:00", "2026-11-30T09:00:00").unwrap_err();
        assert!(
            past_err.contains("is in the past"),
            "unexpected past-schedule error: {past_err}"
        );
        let equal_now_err =
            validate_schedule("once:2026-11-30 09:00", "2026-11-30T09:00:00").unwrap_err();
        assert!(
            equal_now_err.contains("is in the past"),
            "exact current timestamp must be rejected as non-future: {equal_now_err}"
        );
        let malformed_once =
            validate_schedule("once:not-a-timestamp", "2026-11-30T09:00:00").unwrap_err();
        assert!(
            malformed_once.contains("Invalid one-time schedule 'not-a-timestamp'"),
            "unexpected malformed once error: {malformed_once}"
        );
        let bad_clock = validate_schedule("*/5 * * * *", "not-a-clock").unwrap_err();
        assert_eq!(bad_clock, "invalid clock: not-a-clock");
        let wrapped_cron = validate_schedule("*/0 * * * *", "2026-11-30T09:00:00").unwrap_err();
        assert!(
            wrapped_cron.starts_with("Invalid schedule: "),
            "expected wrapped cron error, got: {wrapped_cron}"
        );
        let impossible_minute = validate_schedule("60 * * * *", "2026-11-30T09:00:00").unwrap_err();
        assert!(
            impossible_minute.contains("Cron field must stay within 0..59"),
            "expected out-of-bounds minute error, got: {impossible_minute}"
        );
        let oom_range =
            validate_schedule("0-2147483647 * * * *", "2026-11-30T09:00:00").unwrap_err();
        assert!(
            oom_range.contains("Cron field must stay within 0..59"),
            "expected OOM range rejection, got: {oom_range}"
        );
        let neg_step =
            validate_schedule("2147483647-0/-1 * * * *", "2026-11-30T09:00:00").unwrap_err();
        assert!(
            neg_step.contains("Cron step must be a positive integer"),
            "expected negative step rejection, got: {neg_step}"
        );
    }

    #[test]
    fn due_task_batch_evaluator_enforces_startup_priority_duplicate_exclusion_and_fault_isolation()
    {
        let tasks = vec![
            json!({"id": "bad-once", "schedule": "once:garbage", "run_count": 0, "task_type": "command"}),
            json!({"id": "due-once", "schedule": "once:2026-01-01T00:00:00", "run_count": 0, "task_type": "command"}),
            json!({"id": "already-ran", "schedule": "once:2026-01-01T00:00:00", "run_count": 1, "task_type": "command"}),
            json!({"id": "already-claimed-run", "schedule": "once:2026-01-01T00:00:00", "run_count": 0, "last_run": "2026-11-30T08:59:00", "task_type": "prompt"}),
            json!({"id": "already-claimed-poll", "schedule": "once:2026-01-01T00:00:00", "run_count": 0, "last_poll_at": "2026-11-30T08:59:00", "task_type": "agent"}),
            json!({"id": "future-once", "schedule": "once:2026-12-01T00:00:00", "run_count": 0, "task_type": "prompt"}),
            json!({"id": "startup-1", "schedule": "0 0 1 1 *", "run_count": 0, "task_type": "prompt"}),
            json!({"id": "bad-cron", "schedule": "bad * * * *", "run_count": 0, "task_type": "prompt"}),
            // 2026-11-30 is Monday (cron weekday 1); 09:00 matches
            json!({"id": "cron-match", "schedule": "0 9 * * 1", "run_count": 0, "task_type": "prompt"}),
            // cron weekday 0 = Sunday; must not match Monday
            json!({"id": "cron-sunday-only", "schedule": "0 9 * * 0", "run_count": 0, "task_type": "prompt"}),
        ];
        let actions =
            evaluate_due_tasks(&tasks, &["startup-1".to_owned()], "2026-11-30T09:00:00").unwrap();
        assert_eq!(actions.len(), 5);
        assert_eq!(actions[0]["index"], 0);
        assert_eq!(actions[0]["kind"], "once_invalid");
        assert_eq!(actions[1]["index"], 1);
        assert_eq!(actions[1]["kind"], "once_due");
        assert_eq!(actions[2]["index"], 6);
        assert_eq!(actions[2]["kind"], "startup_claim");
        assert_eq!(actions[3]["index"], 7);
        assert_eq!(actions[3]["kind"], "cron_invalid");
        assert!(actions[3]["error"].as_str().unwrap().contains("0..59"));
        assert_eq!(actions[4]["index"], 8);
        assert_eq!(actions[4]["kind"], "cron_due");
        assert_eq!(actions[4]["occurrence"], "2026-11-30T09:00");

        let bad_clock = evaluate_due_tasks(&tasks, &[], "not-a-date").unwrap_err();
        assert_eq!(bad_clock, RpcError::value("invalid clock"));
    }

    #[test]
    fn prepare_create_task_enforces_reserved_keys_grants_agent_rules_and_code_exec() {
        let valid_agent = prepare_create_task(
            7,
            "task-agent-1",
            "Build Watcher",
            "*/15 * * * *",
            "Inspect failing builds",
            "agent",
            "Watch CI",
            true,
            false,
            120,
            "conv-target",
            "conv-source",
            &json!({"model": "fast"}),
            5,
            "2026-12-31T00:00:00",
            "git status",
            "^modified:",
            None,
            false,
            "2026-11-30T09:00:00",
        )
        .unwrap();
        assert_eq!(valid_agent["condition_kind"], "code");
        assert_eq!(valid_agent["enabled"], true);
        assert_eq!(valid_agent["tools_config"], json!({"model": "fast"}));

        // Reserved tools_config keys are rejected with deterministic sorted key names.
        let reserved_err = prepare_create_task(
            7,
            "t-res",
            "Bad",
            "*/5 * * * *",
            "prompt body",
            "prompt",
            "",
            true,
            false,
            60,
            "",
            "",
            &json!({"ownerPaused": true, "creatorGrant": {}}),
            0,
            "",
            "",
            "",
            None,
            false,
            "2026-11-30T09:00:00",
        )
        .unwrap_err();
        assert_eq!(reserved_err.error_type, "ValueError");
        assert!(
            reserved_err
                .message
                .contains("tools_config cannot set creatorGrant, ownerPaused"),
            "unexpected reserved key error: {}",
            reserved_err.message
        );

        // Code-exec refusal when disabled.
        let code_err = prepare_create_task(
            7,
            "t-cmd",
            "Shell",
            "*/5 * * * *",
            "echo hi",
            "command",
            "",
            true,
            false,
            60,
            "",
            "",
            &json!({}),
            0,
            "",
            "",
            "",
            None,
            false,
            "2026-11-30T09:00:00",
        )
        .unwrap_err();
        assert_eq!(code_err.error_type, "ValueError");
        assert!(code_err
            .message
            .contains("SCHEDULER_ALLOW_CODE_EXEC is off"));

        // Creator grant is allowed on prompt and attached under creatorGrant,
        // but refused on project_wake and agent.
        let grant = json!({"version": 1, "scope": "project"});
        let prompt_with_grant = prepare_create_task(
            7,
            "t-grant",
            "Prompt",
            "*/5 * * * *",
            "Summarize",
            "prompt",
            "",
            true,
            false,
            60,
            "",
            "",
            &json!({}),
            0,
            "",
            "",
            "",
            Some(&grant),
            false,
            "2026-11-30T09:00:00",
        )
        .unwrap();
        assert_eq!(prompt_with_grant["tools_config"][CREATOR_GRANT_KEY], grant);

        for disallowed_type in ["project_wake", "agent"] {
            let grant_err = prepare_create_task(
                7,
                "t-bad-grant",
                "BadGrant",
                "*/5 * * * *",
                "do work",
                disallowed_type,
                "",
                true,
                false,
                60,
                "",
                "",
                &json!({}),
                0,
                "",
                "",
                "",
                Some(&grant),
                true,
                "2026-11-30T09:00:00",
            )
            .unwrap_err();
            assert_eq!(grant_err.error_type, "ValueError");
            assert!(grant_err
                .message
                .contains(&format!("not '{disallowed_type}'")));
        }

        // Agent task rejects invalid condition_regex and blank command.
        let regex_err = prepare_create_task(
            7,
            "t-bad-rx",
            "BadRegex",
            "*/5 * * * *",
            "act",
            "agent",
            "",
            true,
            false,
            60,
            "",
            "",
            &json!({}),
            0,
            "",
            "echo ok",
            "[unclosed",
            None,
            false,
            "2026-11-30T09:00:00",
        )
        .unwrap_err();
        assert_eq!(regex_err.error_type, "ValueError");
        assert!(regex_err.message.contains("invalid condition_regex"));
    }

    #[test]
    fn prepare_update_and_control_task_enforce_lifecycle_transitions() {
        // Non-object or unknown-only kwargs produce None (no-op update).
        assert_eq!(
            prepare_update_task("t1", 7, &json!("bad"), None, false, "2026-11-30T09:00:00")
                .unwrap(),
            None
        );
        assert_eq!(
            prepare_update_task(
                "t1",
                7,
                &json!({"unknown_field": 123, "system_key": "hack"}),
                None,
                false,
                "2026-11-30T09:00:00",
            )
            .unwrap(),
            None
        );
        // Changing task_type without current row returns None.
        assert_eq!(
            prepare_update_task(
                "t1",
                7,
                &json!({"task_type": "agent"}),
                None,
                false,
                "2026-11-30T09:00:00",
            )
            .unwrap(),
            None
        );

        let current_prompt = json!({
            "task_type": "prompt",
            "command": "check repo",
            "condition_command": "git status --short",
        });
        // Upgrading prompt -> agent recomputes condition_kind and parses stringified tools_config.
        let updated = prepare_update_task(
            "t1",
            7,
            &json!({
                "task_type": "agent",
                "tools_config": "{\"model\":\"fast\"}",
                "ignored": true,
            }),
            Some(&current_prompt),
            false,
            "2026-11-30T09:05:00",
        )
        .unwrap()
        .unwrap();
        assert_eq!(updated["task_type"], "agent");
        assert_eq!(updated["condition_kind"], "code");
        assert_eq!(updated["tools_config"], json!({"model": "fast"}));
        assert_eq!(updated["updated_at"], "2026-11-30T09:05:00");
        assert!(updated.get("ignored").is_none());

        // Blank command on agent update is refused.
        let blank_err = prepare_update_task(
            "t1",
            7,
            &json!({"task_type": "agent", "command": "   "}),
            Some(&current_prompt),
            false,
            "2026-11-30T09:05:00",
        )
        .unwrap_err();
        assert_eq!(blank_err.error_type, "ValueError");
        assert!(blank_err.message.contains("requires a non-empty command"));

        // Owner control lifecycle: pause/resume on project-scoped prompt toggles ownerPaused.
        let project_prompt = json!({
            "id": "p1",
            "task_type": "prompt",
            "tools_config": serde_json::to_string(&json!({
                "creatorGrant": {
                    "version": 1,
                    "scope": "project",
                    "projectPath": "/work/proj",
                    "coordinatorId": "c1",
                    "bindingRevision": 1,
                    "creator": {
                        "role": "worker",
                        "conversationId": "c",
                        "taskId": "t",
                        "turnId": "turn-1",
                        "attemptId": "att-1",
                        "assignmentId": "assign-1",
                        "requestAttemptId": null
                    },
                    "reason": "check"
                }
            })).unwrap()
        });
        let paused = prepare_control_task("disable", &project_prompt).unwrap();
        assert_eq!(paused["mode"], "update_with_config");
        assert_eq!(paused["scope"], "project");
        assert_eq!(paused["enabled"], false);
        assert_eq!(paused["tools_config"][OWNER_PAUSE_KEY], true);

        let paused_row = json!({
            "id": "p1",
            "task_type": "prompt",
            "tools_config": paused["tools_config"],
        });
        let resumed = prepare_control_task("enable", &paused_row).unwrap();
        assert_eq!(resumed["mode"], "update_with_config");
        assert_eq!(resumed["enabled"], true);
        assert!(resumed["tools_config"].get(OWNER_PAUSE_KEY).is_none());

        // Delete returns delete mode without mutating tools_config.
        assert_eq!(
            prepare_control_task("delete", &paused_row).unwrap(),
            json!({"mode": "delete", "scope": "project"})
        );

        // User-scoped task uses plain update mode.
        let user_row = json!({"id": "u1", "task_type": "prompt", "tools_config": "{}"});
        assert_eq!(
            prepare_control_task("disable", &user_row).unwrap(),
            json!({"mode": "update", "scope": "owner", "enabled": false})
        );

        // Unknown action returns ValueError.
        assert_eq!(
            prepare_control_task("purge", &user_row).unwrap_err(),
            RpcError::value("unknown owner control: 'purge'")
        );
    }

    #[test]
    fn claim_leasing_settlement_log_filtering_and_preflight_enforce_contracts() {
        let agent_task =
            json!({"id": "t-agent", "user_id": 4, "task_type": "agent", "name": "Watch"});
        let (op, payload, cmd_id) =
            claim_request(&agent_task, "2026-11-30T09:00:00", "node-1", &json!(55)).unwrap();
        assert_eq!(op, "scheduler.task.claim_due");
        assert_eq!(payload["lane"], "poll");
        assert_eq!(payload["user_id"], 4);
        let expected_claim_digest = expected_envelope_digest(&json!({
            "operation": "scheduler.task.claim_due",
            "owner_user_id": 4,
            "claimant": "node-1",
            "payload": payload,
        }));
        assert_eq!(
            cmd_id,
            format!(
                "scheduler.claim:t-agent:2026-11-30T09:00:00:node-1:{}",
                &expected_claim_digest[..16]
            )
        );
        assert_command_id_hygiene(&cmd_id);
        assert_eq!(run_claimed_kind("agent"), "proactive");
        assert_eq!(run_claimed_kind("prompt"), "record");
        assert_eq!(thread_name("t-agent"), "tofu-scheduled-t-agent");
        assert!(claim_outcome(&json!({"claimed": true})));
        assert!(!claim_outcome(&json!({"claimed": false})));
        assert!(!claim_outcome(&json!({})));

        let missing_id = claim_request(
            &json!({"user_id": 4}),
            "2026-11-30T09:00:00",
            "n",
            &json!(55),
        )
        .unwrap_err();
        assert_eq!(missing_id, RpcError::key_error("id"));

        // Settlement validation and lookup short-circuiting.
        assert_eq!(
            validate_settle_execution("ok", &json!("2026-11-30T09:00:00")),
            Ok(())
        );
        assert_eq!(
            validate_settle_execution("pending", &json!("2026-11-30T09:00:00")),
            Err("Invalid execution settlement".to_owned())
        );
        assert_eq!(
            validate_settle_execution("error", &json!("")),
            Err("Invalid execution settlement".to_owned())
        );
        assert_eq!(
            validate_settle_execution("error", &json!("x".repeat(65))),
            Err("Invalid execution settlement".to_owned())
        );
        assert_eq!(
            validate_execution_lookup(&json!({"indexed": false, "matched": true})),
            Err("Invalid execution lookup response".to_owned())
        );
        assert_eq!(
            validate_execution_lookup(&json!({"indexed": true, "matched": false, "extra": 1})),
            Err("Invalid execution lookup response".to_owned())
        );

        let short_circuit = finalize_settle_execution(
            4,
            &json!("exec-1"),
            "ok",
            "2026-11-30T09:00:00",
            &json!({"indexed": true, "matched": false}),
            "s1",
        )
        .unwrap();
        assert_eq!(short_circuit["short_circuit"], true);
        let settle = finalize_settle_execution(
            4,
            &json!("exec-1"),
            "ok",
            "2026-11-30T09:00:00",
            &json!({"indexed": true, "matched": true}),
            "s1",
        )
        .unwrap();
        assert_eq!(settle["short_circuit"], false);
        assert_eq!(settle["operation"], "scheduler.task.settle_execution");
        let expected_settle_digest = expected_envelope_digest(&json!({
            "operation": "scheduler.task.settle_execution",
            "owner_user_id": 4,
            "payload": settle["payload"],
        }));
        let settle_cmd = settle["command_id"].as_str().unwrap();
        assert_eq!(
            settle_cmd,
            format!(
                "scheduler.settle:4:exec-1:s1:{}",
                &expected_settle_digest[..16]
            )
        );
        assert_command_id_hygiene(settle_cmd);

        // Execution log truncation & owner isolation filtering.
        let long_result = "中".repeat(2500);
        let record =
            prepare_run_record(&agent_task, true, &long_result, "2026-11-30T09:00:00").unwrap();
        assert_eq!(
            record["log_entry"]["result"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            2000
        );
        assert_eq!(record["preview"].as_str().unwrap().chars().count(), 200);

        let entries = vec![
            json!({"user_id": 1, "task_id": "a", "seq": 1}),
            json!({"user_id": 2, "task_id": "a", "seq": 2}),
            json!({"user_id": 1, "task_id": "b", "seq": 3}),
            json!({"user_id": 1, "task_id": "a", "seq": 4}),
            json!({"user_id": "1", "task_id": "a", "seq": 5}),
        ];
        let last_two = filter_execution_log(&entries, 1, Some("a"), 2);
        assert_eq!(
            last_two
                .iter()
                .map(|e| e["seq"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![4, 5]
        );
        let zero_limit = filter_execution_log(&entries, 1, None, 0);
        assert_eq!(zero_limit.len(), 4);
        let negative_limit = filter_execution_log(&entries, 1, None, -2);
        assert_eq!(
            negative_limit
                .iter()
                .map(|e| e["seq"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            vec![4, 5]
        );

        // Preflight execution policy checks.
        let blocked_backup = plan_task_execution(
            "storage_backup",
            "b1",
            "Backup",
            true,
            false,
            None,
            true,
            &[],
        );
        assert_eq!(blocked_backup["action"], "return");
        assert_eq!(blocked_backup["ok"], false);
        let blocked_cmd = plan_task_execution("command", "c1", "Cmd", false, true, None, true, &[]);
        assert_eq!(blocked_cmd["ok"], false);
        let missing_ws = plan_task_execution(
            "command",
            "c1",
            "Cmd",
            true,
            true,
            Some("/gone"),
            false,
            &[],
        );
        assert_eq!(missing_ws["ok"], false);
        assert!(missing_ws["text"].as_str().unwrap().contains("/gone"));
        let allowed_cmd =
            plan_task_execution("command", "c1", "Cmd", true, true, Some("/ok"), true, &[]);
        assert_eq!(allowed_cmd["action"], "code_exec");
        assert_eq!(allowed_cmd["cwd"], "/ok");
        let svc = plan_task_execution(
            "router_watchdog_review",
            "s1",
            "Watchdog",
            false,
            false,
            None,
            false,
            &["router_watchdog_review".to_owned()],
        );
        assert_eq!(svc["action"], "service");
        let unknown =
            plan_task_execution("unknown_kind", "u1", "U", false, false, None, false, &[]);
        assert_eq!(unknown["ok"], false);
        assert_eq!(unknown["text"], "Unknown task type: unknown_kind");
    }

    #[test]
    fn enrich_listed_tasks_principals_formatting_and_bootstrap_plan_match_contract() {
        let rows = vec![
            json!({
                "id": "cron-on",
                "schedule": "0 9 * * *",
                "enabled": true,
                "task_type": "prompt",
                "tools_config": {"k": 1},
            }),
            json!({
                "id": "once-on",
                "schedule": "once:2026-12-05 10:00",
                "enabled": true,
                "task_type": "prompt",
                "tools_config": "{}",
            }),
            json!({
                "id": "cron-off",
                "schedule": "0 9 * * *",
                "enabled": false,
                "task_type": "prompt",
                "tools_config": "{}",
            }),
        ];
        let enriched = enrich_listed_tasks(&rows, "2026-11-30T08:00:00").unwrap();
        assert_eq!(enriched.len(), 3);
        assert_eq!(enriched[0]["task"]["next_run"], "2026-11-30T09:00:00");
        assert_eq!(enriched[0]["task"]["schedule_human"], "at 09:00, daily");
        assert_eq!(enriched[0]["task"]["tools_config"], "{\"k\":1}");
        assert_eq!(enriched[1]["task"]["next_run"], Value::Null);
        assert_eq!(
            enriched[1]["task"]["schedule_human"],
            "once at 2026-12-05 10:00"
        );
        assert_eq!(enriched[2]["task"]["next_run"], Value::Null);

        // Principal spec for user vs system scopes.
        let user_spec =
            task_principal_spec(&json!({"user_id": 5}), None, Some(&json!("t-1"))).unwrap();
        assert_eq!(user_spec["kind"], "user");
        assert_eq!(user_spec["subject_id"], "scheduled-user:5");
        assert_eq!(user_spec["tenant_id"], "t-1");
        let sys_spec = task_principal_spec(&json!({"user_id": 5}), Some("backup"), None).unwrap();
        assert_eq!(sys_spec["kind"], "system");
        assert_eq!(sys_spec["subject_id"], "scheduler.backup");
        assert_eq!(sys_spec["scopes"], json!(["backup"]));

        // Stop timeout clamping and invalid fallback.
        assert_eq!(parse_stop_timeout(Some(&json!(5.5))), (5.5, false));
        assert_eq!(parse_stop_timeout(Some(&json!(-3.0))), (0.0, false));
        assert_eq!(parse_stop_timeout(Some(&json!(" 1.25 "))), (1.25, false));
        assert_eq!(parse_stop_timeout(Some(&json!("NaN"))), (2.0, true));
        assert_eq!(parse_stop_timeout(None), (2.0, true));

        // Bootstrap plan gating.
        assert!(bootstrap_plan(false, true).is_empty());
        let with_backups = bootstrap_plan(true, true);
        let without_backups = bootstrap_plan(true, false);
        assert!(with_backups.contains(&"storage_backup"));
        assert!(with_backups.contains(&"storage_reclaim"));
        assert!(!without_backups.contains(&"storage_backup"));
        assert!(!without_backups.contains(&"storage_reclaim"));

        // Output formatting, sorted JSON escaping, and built-in task specs.
        assert_eq!(
            format_code_output("command", "", "oops", 2, None),
            (false, "\n[stderr] oops".to_owned())
        );
        assert_eq!(
            format_code_output("command", "   ", "", 0, None),
            (true, "(exit code: 0)".to_owned())
        );
        assert_eq!(
            format_code_output("command", "out", "", 0, Some("timed out")),
            (false, "timed out".to_owned())
        );
        assert_eq!(
            format_reserve_reclaim(
                &json!({"reclaimed": 3, "candidates": 5, "reclaimed_micro": 1200, "errors": 0})
            ),
            "reclaimed 3/5 hold(s), 1200µ (errors=0)"
        );
        assert_eq!(
            sorted_json_result(&json!({"b": "中", "a": [1, "x\n"]})),
            "{\"a\": [1, \"x\\n\"], \"b\": \"\\u4e2d\"}"
        );
        assert_eq!(
            daily_report_result(&json!({"ok": true, "b": "中", "a": 1})),
            (true, "{\"a\": 1, \"b\": \"中\", \"ok\": true}".to_owned())
        );
        assert_eq!(
            plan_run_task_now(
                &json!({"task_type": "provider_probe_daily", "system_key": "daily-provider-probe"}),
                true,
                "2026-11-30T09:00:00"
            ),
            json!({"found": true, "detect": true, "occurrence": "manual:2026-11-30T09:00:00"})
        );
        assert_eq!(
            plan_run_task_now(
                &json!({"task_type": "prompt", "system_key": ""}),
                true,
                "2026-11-30T09:00:00"
            ),
            json!({"found": false})
        );
        assert_eq!(
            builtin_task_spec("storage-backup").unwrap()["task_type"],
            "storage_backup"
        );
        assert_eq!(builtin_task_spec("nonexistent"), None);
        assert_eq!(
            service_task_metadata()["failures"]["project_wake"],
            "Project wake failed (see logs)"
        );
    }

    #[test]
    fn format_storage_backup_and_reclaim_match_contract() {
        let ok = format_storage_backup(&json!({
            "ok": true,
            "backup": "b",
            "manifest": "m",
            "bytes": 3 * 1024 * 1024,
        }))
        .unwrap();
        assert_eq!(ok, "backup ok: b (3.0 MiB; manifest m)");
        let expected_backup_err = RpcError::runtime("storage backup returned an invalid result");
        for invalid in [
            json!({"ok": true, "backup": "b", "manifest": "m", "bytes": true}),
            json!({"ok": false, "backup": "b", "manifest": "m", "bytes": 10}),
            json!({"ok": true, "backup": "  ", "manifest": "m", "bytes": 10}),
            json!({"ok": true, "backup": "b", "manifest": "m", "bytes": -1}),
            json!("not-an-object"),
        ] {
            assert_eq!(
                format_storage_backup(&invalid).unwrap_err(),
                expected_backup_err
            );
        }
        let reclaim = format_storage_reclaim(&json!({
            "reclaimed": 2,
            "reclaimed_bytes": 1024 * 1024,
            "epochs_completed": 3,
            "epoch_in_progress": true,
        }))
        .unwrap();
        assert_eq!(
            reclaim,
            "reclaim requested: 2 blocks (1.0 MiB) freed over 3 passes since the storage engine started; a pass is running"
        );
        assert_eq!(
            format_storage_reclaim(&json!(null)).unwrap_err(),
            RpcError::runtime("storage reclaim returned an invalid result")
        );
    }

    #[test]
    fn watchdog_review_command_id_is_stable_for_one_occurrence() {
        let first = watchdog_review_command_id(7, "review-task", "2026-12-01T23:07");
        let retry = watchdog_review_command_id(7, "review-task", "2026-12-01T23:07");
        assert_eq!(first, retry);
        assert!(first.starts_with("router-watchdog-review:"));
        assert_eq!(first.rsplit(':').next().unwrap().len(), 64);
    }

    #[test]
    fn watchdog_review_command_id_changes_at_the_next_occurrence() {
        assert_ne!(
            watchdog_review_command_id(7, "review-task", "2026-12-01T23:07"),
            watchdog_review_command_id(7, "review-task", "2026-12-01T23:37")
        );
        assert_ne!(
            watchdog_review_command_id(7, "review-task", "2026-12-01T23:07"),
            watchdog_review_command_id(8, "review-task", "2026-12-01T23:07")
        );
    }

    fn is_lower_hex_len(value: &str, len: usize) -> bool {
        value.len() == len
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    fn expected_envelope_digest(envelope: &Value) -> String {
        use sha2::{Digest, Sha256};

        let canonical = format_python_sorted_json(envelope, true);
        format!("{:x}", Sha256::digest(canonical.as_bytes()))
    }

    fn assert_command_id_hygiene(cmd_id: &str) {
        assert!(
            cmd_id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES,
            "command_id exceeded 200 bytes ({}): {cmd_id:?}",
            cmd_id.len()
        );
        assert!(
            !cmd_id.bytes().any(|b| b.is_ascii_control()),
            "command_id contained ASCII control byte: {cmd_id:?}"
        );
    }

    fn assert_fallback_digest(cmd_id: &str, expected_kind_prefix: &str, expected_digest: &str) {
        assert_command_id_hygiene(cmd_id);
        assert!(
            cmd_id.starts_with(expected_kind_prefix),
            "expected fallback prefix {expected_kind_prefix:?}, got {cmd_id:?}"
        );
        assert_eq!(
            cmd_id.rsplit(':').next(),
            Some(expected_digest),
            "expected trailing 64-hex digest in fallback {cmd_id:?}"
        );
    }

    #[test]
    fn command_id_hygiene_claim_request() {
        let mut t1 = Map::new();
        t1.insert("id".into(), json!("t-agent"));
        t1.insert("user_id".into(), json!(4));
        t1.insert("task_type".into(), json!("agent"));
        let mut t2 = Map::new();
        t2.insert("task_type".into(), json!("agent"));
        t2.insert("user_id".into(), json!(4));
        t2.insert("id".into(), json!("t-agent"));

        let mut iv1 = Map::new();
        iv1.insert("b".into(), json!(2));
        iv1.insert("a".into(), json!(1));
        let mut iv2 = Map::new();
        iv2.insert("a".into(), json!(1));
        iv2.insert("b".into(), json!(2));

        let now = "2026-11-30T09:00:00";
        let (op1, p1, id1) = claim_request(
            &Value::Object(t1.clone()),
            now,
            "node-1",
            &Value::Object(iv1),
        )
        .unwrap();
        let (_, _, id2) =
            claim_request(&Value::Object(t2), now, "node-1", &Value::Object(iv2)).unwrap();
        assert_eq!(op1, "scheduler.task.claim_due");
        assert!(p1.get("claimant").is_none(), "wire payload stays clean");
        assert_eq!(id1, id2, "key order must not change claim command_id");

        let digest = expected_envelope_digest(&json!({
            "operation": "scheduler.task.claim_due",
            "owner_user_id": 4,
            "claimant": "node-1",
            "payload": p1,
        }));
        let suffix = id1
            .strip_prefix("scheduler.claim:t-agent:2026-11-30T09:00:00:node-1:")
            .expect("short claim command_id keeps readable prefix and appends digest");
        assert!(is_lower_hex_len(suffix, 16));
        assert_eq!(suffix, &digest[..16]);
        assert_command_id_hygiene(&id1);

        // Distinct claimant changes both prefix and digest; same claimant retries match.
        let (_, p_other_c, id_other_c) = claim_request(
            &Value::Object(t1.clone()),
            now,
            "node-2",
            &json!({"a": 1, "b": 2}),
        )
        .unwrap();
        assert_ne!(id1, id_other_c);
        assert_ne!(id1.rsplit(':').next(), id_other_c.rsplit(':').next());
        let (_, _, id_retry) = claim_request(
            &Value::Object(t1.clone()),
            now,
            "node-2",
            &json!({"b": 2, "a": 1}),
        )
        .unwrap();
        assert_eq!(id_other_c, id_retry);
        assert_eq!(p1, p_other_c);

        // Payload diff (different lane or minimum_interval) changes digest.
        let (_, _, id_diff_iv) =
            claim_request(&Value::Object(t1.clone()), now, "node-1", &json!(99)).unwrap();
        assert_ne!(id1, id_diff_iv);
        let (_, _, id_diff_lane) = claim_request(
            &json!({"id": "t-agent", "user_id": 4, "task_type": "prompt"}),
            now,
            "node-1",
            &json!({"a": 1, "b": 2}),
        )
        .unwrap();
        assert_ne!(id1, id_diff_lane);

        // Exact 200 vs 201 byte boundary and extreme overflow with distinct claimants.
        let fixed_len = "scheduler.claim::2026-11-30T09:00:00:n:".len() + 16;
        let task_200 = json!({"id": "x".repeat(200 - fixed_len), "user_id": 4});
        let (_, _, id_200) = claim_request(&task_200, now, "n", &json!(55)).unwrap();
        assert_eq!(id_200.len(), 200);
        assert!(is_lower_hex_len(id_200.rsplit(':').next().unwrap(), 16));

        let task_201 = json!({"id": "x".repeat(201 - fixed_len), "user_id": 4});
        let (_, p_201, id_201) = claim_request(&task_201, now, "n", &json!(55)).unwrap();
        let d_201 = expected_envelope_digest(&json!({
            "operation": "scheduler.task.claim_due",
            "owner_user_id": 4,
            "claimant": "n",
            "payload": p_201,
        }));
        assert_fallback_digest(&id_201, "scheduler.claim:4:", &d_201);

        let huge_task = json!({"id": "t".repeat(400), "user_id": i64::MAX});
        let (_, p_huge_1, id_huge_1) =
            claim_request(&huge_task, &"z".repeat(300), &"c1".repeat(200), &json!(55)).unwrap();
        let (_, p_huge_2, id_huge_2) =
            claim_request(&huge_task, &"z".repeat(300), &"c2".repeat(200), &json!(55)).unwrap();
        assert_eq!(p_huge_1, p_huge_2);
        assert_command_id_hygiene(&id_huge_1);
        assert_command_id_hygiene(&id_huge_2);
        assert_ne!(
            id_huge_1, id_huge_2,
            "distinct claimants must not collide even on fallback"
        );
        assert_ne!(id_huge_1.rsplit(':').next(), id_huge_2.rsplit(':').next());

        // Multi-byte UTF-8 > 200 bytes triggers fallback.
        let utf8_task = json!({"id": "中".repeat(70), "user_id": 4});
        let (_, p_utf8, id_utf8) = claim_request(&utf8_task, now, "n", &json!(55)).unwrap();
        assert_fallback_digest(
            &id_utf8,
            "scheduler.claim:4:",
            &expected_envelope_digest(&json!({
                "operation": "scheduler.task.claim_due",
                "owner_user_id": 4,
                "claimant": "n",
                "payload": p_utf8,
            })),
        );

        // ASCII control bytes (incl. NUL and DEL) trigger fallback.
        for bad in ["a\0b", "a\nb", "a\rb", "a\tb", "a\x1fb", "a\x7fb"] {
            let (_, _, id_bad_t) =
                claim_request(&json!({"id": bad, "user_id": 4}), now, "node-1", &json!(55))
                    .unwrap();
            let (_, _, id_bad_c) =
                claim_request(&json!({"id": "t-1", "user_id": 4}), now, bad, &json!(55)).unwrap();
            let (_, _, id_bad_n) = claim_request(
                &json!({"id": "t-1", "user_id": 4}),
                bad,
                "node-1",
                &json!(55),
            )
            .unwrap();
            assert_command_id_hygiene(&id_bad_t);
            assert_command_id_hygiene(&id_bad_c);
            assert_command_id_hygiene(&id_bad_n);
            assert!(id_bad_t.starts_with("scheduler.claim:4:"));
            assert!(id_bad_c.starts_with("scheduler.claim:4:"));
            assert!(id_bad_n.starts_with("scheduler.claim:4:"));
        }
    }

    #[test]
    fn command_id_hygiene_run_result_request() {
        let mut t1 = Map::new();
        t1.insert("id".into(), json!("t-res"));
        t1.insert("user_id".into(), json!(5));
        let mut t2 = Map::new();
        t2.insert("user_id".into(), json!(5));
        t2.insert("id".into(), json!("t-res"));

        let now = "2026-12-01T08:00:00";
        let (op, p1, id1) =
            run_result_request(&Value::Object(t1.clone()), true, "ok", now).unwrap();
        let (_, _, id2) = run_result_request(&Value::Object(t2), true, "ok", now).unwrap();
        assert_eq!(op, "scheduler.task.record_result");
        assert_eq!(id1, id2);
        let digest = expected_envelope_digest(&json!({
            "operation": "scheduler.task.record_result",
            "owner_user_id": 5,
            "payload": p1,
        }));
        assert_eq!(
            id1,
            format!("scheduler.result:t-res:{now}:{}", &digest[..16])
        );
        assert_command_id_hygiene(&id1);

        let (_, _, id_diff_body) =
            run_result_request(&Value::Object(t1.clone()), true, "changed", now).unwrap();
        let (_, _, id_diff_ok) = run_result_request(&Value::Object(t1), false, "ok", now).unwrap();
        assert_ne!(id1, id_diff_body);
        assert_ne!(id1, id_diff_ok);

        let rec =
            prepare_run_record(&json!({"id": "t-res", "user_id": 5}), true, "ok", now).unwrap();
        assert_eq!(rec["command_id"], id1);

        let fixed_len = "scheduler.result::2026-12-01T08:00:00:".len() + 16;
        let (_, _, id_200) = run_result_request(
            &json!({"id": "r".repeat(200 - fixed_len), "user_id": 5}),
            true,
            "ok",
            now,
        )
        .unwrap();
        assert_eq!(id_200.len(), 200);
        let (_, p_201, id_201) = run_result_request(
            &json!({"id": "r".repeat(201 - fixed_len), "user_id": 5}),
            true,
            "ok",
            now,
        )
        .unwrap();
        assert_fallback_digest(
            &id_201,
            "scheduler.result:5:",
            &expected_envelope_digest(&json!({
                "operation": "scheduler.task.record_result",
                "owner_user_id": 5,
                "payload": p_201,
            })),
        );

        let (_, _, id_ctrl) = run_result_request(
            &json!({"id": "bad\0\n\x7f", "user_id": i64::MAX}),
            true,
            "ok",
            now,
        )
        .unwrap();
        assert_command_id_hygiene(&id_ctrl);
        assert!(id_ctrl.starts_with(&format!("scheduler.result:{}:", i64::MAX)));
    }

    #[test]
    fn command_id_hygiene_prepare_ensure_keyed_task() {
        let now = "2026-12-01T00:00:00";
        let e1 = prepare_ensure_keyed_task(
            7,
            "proactive-digest",
            "Proactive Digest",
            "0 21 * * *",
            "cmd",
            "proactive_digest",
            "desc",
            300,
            true,
            false,
            now,
            "boot-1",
        );
        let e2 = prepare_ensure_keyed_task(
            7,
            "proactive-digest",
            "Proactive Digest",
            "0 21 * * *",
            "cmd",
            "proactive_digest",
            "desc",
            300,
            true,
            false,
            now,
            "boot-1",
        );
        assert_eq!(e1["command_id"], e2["command_id"]);
        let digest = expected_envelope_digest(&json!({
            "operation": "scheduler.task.ensure",
            "owner_user_id": 7,
            "payload": e1["payload"],
        }));
        assert_eq!(
            e1["command_id"],
            format!("scheduler.ensure:proactive-digest:boot-1:{}", &digest[..16])
        );
        assert_command_id_hygiene(e1["command_id"].as_str().unwrap());

        let e_diff = prepare_ensure_keyed_task(
            7,
            "proactive-digest",
            "Proactive Digest",
            "0 22 * * *",
            "cmd",
            "proactive_digest",
            "desc",
            300,
            true,
            false,
            now,
            "boot-1",
        );
        assert_ne!(e1["command_id"], e_diff["command_id"]);

        let e_owner = prepare_ensure_keyed_task(
            8,
            "proactive-digest",
            "Proactive Digest",
            "0 21 * * *",
            "cmd",
            "proactive_digest",
            "desc",
            300,
            true,
            false,
            now,
            "boot-1",
        );
        assert_ne!(e1["command_id"], e_owner["command_id"]);

        let long_key = "k".repeat(300);
        let e_long_1 = prepare_ensure_keyed_task(
            7,
            &long_key,
            "N",
            "0 1 * * *",
            "c",
            "t",
            "d",
            60,
            true,
            false,
            now,
            "boot-1",
        );
        let e_long_2 = prepare_ensure_keyed_task(
            7,
            &long_key,
            "N",
            "0 1 * * *",
            "c",
            "t",
            "d",
            60,
            true,
            false,
            now,
            "boot-2",
        );
        assert_fallback_digest(
            e_long_1["command_id"].as_str().unwrap(),
            "scheduler.ensure:7:",
            &expected_envelope_digest(&json!({
                "operation": "scheduler.task.ensure",
                "owner_user_id": 7,
                "payload": e_long_1["payload"],
            })),
        );
        assert_ne!(e_long_1["command_id"], e_long_2["command_id"]);

        let e_ctrl = prepare_ensure_keyed_task(
            7,
            "sys\0key",
            "N",
            "0 1 * * *",
            "c",
            "t",
            "d",
            60,
            true,
            false,
            now,
            "s\r\n1",
        );
        assert_command_id_hygiene(e_ctrl["command_id"].as_str().unwrap());
        assert!(e_ctrl["command_id"]
            .as_str()
            .unwrap()
            .starts_with("scheduler.ensure:7:"));
    }

    #[test]
    fn settlement_replays_nested_execution_ids_without_reordering_the_payload() {
        let left = json!([{"z":1, "a":{"y":2, "b":3}}]);
        let right = json!([{"a":{"b":3, "y":2}, "z":1}]);
        for suffix in ["run".to_owned(), "x".repeat(MAX_RECEIPT_COMMAND_ID_BYTES)] {
            let settle = |id: &Value| {
                finalize_settle_execution(
                    4,
                    id,
                    "ok",
                    "2026-11-30T09:00:00",
                    &json!({"indexed":true,"matched":true}),
                    &suffix,
                )
                .unwrap()
            };
            let request = settle(&left);
            assert_eq!(request["command_id"], settle(&right)["command_id"]);
            assert_eq!(
                request["payload"]["execution_task_id"].to_string(),
                left.to_string()
            );
            assert_command_id_hygiene(request["command_id"].as_str().unwrap());
        }
    }

    #[test]
    fn command_id_hygiene_finalize_settle_execution() {
        let lookup = json!({"indexed": true, "matched": true});
        let now = "2026-11-30T09:00:00";

        let mut exec1 = Map::new();
        exec1.insert("z".into(), json!(1));
        exec1.insert("a".into(), json!(2));
        let mut exec2 = Map::new();
        exec2.insert("a".into(), json!(2));
        exec2.insert("z".into(), json!(1));

        let s1 =
            finalize_settle_execution(4, &Value::Object(exec1), "ok", now, &lookup, "s1").unwrap();
        let s2 =
            finalize_settle_execution(4, &Value::Object(exec2), "ok", now, &lookup, "s1").unwrap();
        assert_eq!(s1["command_id"], s2["command_id"]);

        let s_str =
            finalize_settle_execution(4, &json!("exec-1"), "ok", now, &lookup, "s1").unwrap();
        let digest = expected_envelope_digest(&json!({
            "operation": "scheduler.task.settle_execution",
            "owner_user_id": 4,
            "payload": s_str["payload"],
        }));
        assert_eq!(
            s_str["command_id"],
            format!("scheduler.settle:4:exec-1:s1:{}", &digest[..16])
        );
        assert_command_id_hygiene(s_str["command_id"].as_str().unwrap());

        let s_err =
            finalize_settle_execution(4, &json!("exec-1"), "error", now, &lookup, "s1").unwrap();
        assert_ne!(s_str["command_id"], s_err["command_id"]);

        let s_long = finalize_settle_execution(
            4,
            &json!("e".repeat(350)),
            "ok",
            now,
            &lookup,
            &"s".repeat(250),
        )
        .unwrap();
        assert_fallback_digest(
            s_long["command_id"].as_str().unwrap(),
            "scheduler.settle:4:",
            &expected_envelope_digest(&json!({
                "operation": "scheduler.task.settle_execution",
                "owner_user_id": 4,
                "payload": s_long["payload"],
            })),
        );

        let s_ctrl =
            finalize_settle_execution(4, &json!("exec\0\x1b1"), "ok", now, &lookup, "suf\n1")
                .unwrap();
        assert_command_id_hygiene(s_ctrl["command_id"].as_str().unwrap());
        assert!(s_ctrl["command_id"]
            .as_str()
            .unwrap()
            .starts_with("scheduler.settle:4:"));
    }

    #[test]
    fn command_id_helper_bounds_untrusted_fallback_kind_and_min_owner() {
        assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, 200);
        let (_, id_over) = content_addressed_command_id(
            "scheduler.op",
            i64::MIN,
            &"c".repeat(250),
            &"k".repeat(200),
            &["scope"],
            json!({"a": 1}),
            None,
        );
        let (_, id_ctrl) = content_addressed_command_id(
            "scheduler.op",
            i64::MIN,
            "bad\0cand",
            "bad\0kind",
            &["scope"],
            json!({"a": 1}),
            None,
        );
        let expected_prefix = format!("scheduler:{}:", i64::MIN);
        assert_command_id_hygiene(&id_over);
        assert_command_id_hygiene(&id_ctrl);
        assert!(id_over.starts_with(&expected_prefix));
        assert!(id_ctrl.starts_with(&expected_prefix));
        assert_ne!(id_over, id_ctrl);
    }

    #[test]
    fn update_validation_fractional_owner_and_i64_min_log_limit_are_safe() {
        // Non-integral float owner ID is rejected instead of truncated.
        assert_eq!(
            task_owner_user_id_from_value(&json!({"user_id": 1.9})),
            Err(RpcError::value("scheduled task is missing a numeric owner"))
        );
        assert_eq!(
            task_owner_user_id_from_value(&json!({"user_id": 2.0})),
            Ok(2)
        );

        // prepare_update_task validates schedule and rejects malformed JSON string tools_config.
        let bad_sched = prepare_update_task(
            "t1",
            7,
            &json!({"schedule": "99 * * * *"}),
            None,
            false,
            "2026-11-30T09:00:00",
        )
        .unwrap_err();
        assert_eq!(bad_sched.error_type, "ValueError");

        let bad_cfg = prepare_update_task(
            "t1",
            7,
            &json!({"tools_config": "{not-json"}),
            None,
            false,
            "2026-11-30T09:00:00",
        )
        .unwrap_err();
        assert_eq!(bad_cfg.error_type, "ValueError");
        assert!(bad_cfg.message.contains("invalid tools_config JSON"));

        // filter_execution_log handles i64::MIN without overflowing `-limit`.
        let entries = vec![
            json!({"user_id": 7, "task_id": "t1"}),
            json!({"user_id": 7, "task_id": "t1"}),
        ];
        assert!(filter_execution_log(&entries, 7, Some("t1"), i64::MIN).is_empty());
    }
}
