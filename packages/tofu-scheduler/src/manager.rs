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
    // Cover a full 4-year leap cycle (+ margin) so Feb 29 schedules validate in non-leap years.
    match next_cron_run_naive(expression, now, 1466)? {
        Some(_) => Ok(()),
        None => Err(format!(
            "Cron expression '{expression}' does not match any date in the next 4 years — check \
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

/// Compare a `once:` schedule timestamp against `now_iso`.
/// When both carry RFC 3339 timezone offsets (`Z` / `+HH:MM`), comparison uses
/// exact UTC epoch milliseconds (immune to DST fall-back / local-offset drift);
/// otherwise falls back to naive ISO wall-clock parsing.
fn parse_utc_epoch_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let with_t = if let Some((d, t)) = trimmed.split_once(' ') {
        format!("{d}T{t}")
    } else {
        trimmed.to_owned()
    };
    let normalized = if let Some(prefix) = with_t.strip_suffix('z') {
        format!("{prefix}+00:00")
    } else {
        with_t
    };
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// Evaluate whether `minimum_interval_secs` has elapsed between two UTC epoch ms
/// timestamps (always monotonic across DST fall-back).
pub fn claim_interval_elapsed_utc_ms(
    last_claimed_utc_ms: i64,
    now_utc_ms: i64,
    minimum_interval_secs: i64,
) -> bool {
    if minimum_interval_secs <= 0 {
        return true;
    }
    let min_ms = minimum_interval_secs.saturating_mul(1000);
    now_utc_ms.saturating_sub(last_claimed_utc_ms) >= min_ms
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
    let now_utc_ms = parse_utc_epoch_ms(now_iso);
    let now: NaiveDateTime = parse_naive_iso(now_iso)
        .or_else(|| {
            let trimmed = now_iso.trim();
            let with_t = if trimmed.contains(' ') && !trimmed.contains('T') {
                trimmed.replacen(' ', "T", 1)
            } else {
                trimmed.to_owned()
            };
            let normalized = if let Some(prefix) = with_t.strip_suffix('z') {
                format!("{prefix}+00:00")
            } else {
                with_t
            };
            chrono::DateTime::parse_from_rfc3339(&normalized)
                .ok()
                .map(|dt| dt.naive_local())
        })
        .ok_or_else(|| RpcError::value("invalid clock"))?;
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
            let trimmed = raw_once.trim();
            let is_due = if let (Some(now_ms), Some(target_ms)) =
                (now_utc_ms, parse_utc_epoch_ms(trimmed))
            {
                now_ms >= target_ms
            } else {
                let Some(target) = parse_naive_iso(trimmed) else {
                    actions.push(json!({
                        "index": index,
                        "kind": "once_invalid",
                        "schedule": schedule,
                    }));
                    continue;
                };
                now >= target
            };
            if is_due {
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
#[path = "manager_tests.rs"]
mod tests;
