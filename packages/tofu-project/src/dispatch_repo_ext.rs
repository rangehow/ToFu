//! Pure-Rust `lib/project_dispatch/` extended domain logic:
//! - `responsibilities.py` (envelope/allowance/occurrence validation, settlement state machine, reserve plan)
//! - `shared_files.py` (record check, cursor parsing/building, reference check, delivered check)
//! - `recovery.py` (filter/skip reasons, transitive dependents, log levels, grant selection)
//! - `segmented.py` (head validation, recovery candidates, delta commit planner, migration batch planner)

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::dispatch_core::{canonical_compact_json, scope_relative};
use crate::error::{ProjectError, ProjectResult};

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn is_strict_int(v: &Value) -> Option<i64> {
    if v.is_boolean() {
        None
    } else {
        v.as_i64()
    }
}

fn is_finite_pos_num(v: &Value) -> bool {
    if v.is_boolean() {
        return false;
    }
    match v.as_f64() {
        Some(n) => n.is_finite() && n > 0.0,
        None => false,
    }
}

fn check_bounded_id(v: &Value) -> ProjectResult<&str> {
    let Some(s) = v.as_str() else {
        return Err(ProjectError::ProjectDispatch(
            "A bounded nonempty identity is required".into(),
        ));
    };
    if s.is_empty() || s.chars().count() > 256 || s.trim().is_empty() {
        return Err(ProjectError::ProjectDispatch(
            "A bounded nonempty identity is required".into(),
        ));
    }
    Ok(s)
}

// ═══════════════════════════════════════════════════════════════════
//  Responsibilities (`responsibilities.py`)
// ═══════════════════════════════════════════════════════════════════

pub fn resp_digest(value: &Value) -> String {
    sha256_hex(canonical_compact_json(value).as_bytes())
}

pub fn resp_check_record(
    value: &Value,
    owner: i64,
    project: &str,
    max_rows: usize,
    max_bytes: usize,
) -> ProjectResult<()> {
    let Some(obj) = value.as_object() else {
        return Err(ProjectError::ProjectDispatch(
            "Responsibility record binding/capacity mismatch".into(),
        ));
    };
    let expected_keys: HashSet<&str> = ["owner", "projectPath", "responsibilities"]
        .into_iter()
        .collect();
    let actual_keys: HashSet<&str> = obj.keys().map(String::as_str).collect();
    let Some(rows) = obj.get("responsibilities").and_then(Value::as_array) else {
        return Err(ProjectError::ProjectDispatch(
            "Responsibility record binding/capacity mismatch".into(),
        ));
    };
    let encoded_len = canonical_compact_json(value).len();
    if actual_keys != expected_keys
        || obj.get("owner").and_then(is_strict_int) != Some(owner)
        || obj.get("projectPath").and_then(Value::as_str) != Some(project)
        || rows.len() > max_rows
        || encoded_len > max_bytes
    {
        return Err(ProjectError::ProjectDispatch(
            "Responsibility record binding/capacity mismatch".into(),
        ));
    }
    let env_keys: HashSet<&str> = [
        "view",
        "principal",
        "commandId",
        "createdAt",
        "bindingRevision",
    ]
    .into_iter()
    .collect();
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows {
        let Some(ro) = row.as_object() else {
            return Err(ProjectError::ProjectDispatch(
                "Invalid private responsibility envelope".into(),
            ));
        };
        let rkeys: HashSet<&str> = ro.keys().map(String::as_str).collect();
        let bind_rev = ro.get("bindingRevision").and_then(is_strict_int);
        if rkeys != env_keys || bind_rev.is_none_or(|n| n < 1) {
            return Err(ProjectError::ProjectDispatch(
                "Invalid private responsibility envelope".into(),
            ));
        }
        check_bounded_id(ro.get("commandId").unwrap_or(&Value::Null))?;
        let view = ro.get("view").unwrap_or(&Value::Null);
        if !is_finite_pos_num(ro.get("createdAt").unwrap_or(&Value::Null))
            || view.get("owner").and_then(is_strict_int) != Some(owner)
            || view.get("projectPath").and_then(Value::as_str) != Some(project)
            || view
                .get("request")
                .and_then(|q| q.get("projectPath"))
                .and_then(Value::as_str)
                != Some(project)
            || view
                .get("request")
                .and_then(|q| q.get("assignment"))
                .and_then(|a| a.get("projectPath"))
                .and_then(Value::as_str)
                != Some(project)
        {
            return Err(ProjectError::ProjectDispatch(
                "Responsibility identity changed".into(),
            ));
        }
        let tenant = view.get("tenant").cloned().unwrap_or(Value::Null);
        let principal = &row["principal"];
        if (!tenant.is_null() && !tenant.is_string())
            || principal["kind"] != "user"
            || principal["owner_user_id"] != owner
            || principal["tenant_id"] != tenant
        {
            return Err(ProjectError::ProjectDispatch("Responsibility principal changed".into()));
        }
        let cmd_id = ro.get("commandId").cloned().unwrap_or(Value::Null);
        let identity = format!(
            "pr_{}",
            resp_digest(&json!([owner, tenant, project, cmd_id]))
        );
        if view.get("responsibilityId").and_then(Value::as_str) != Some(identity.as_str())
            || view.get("automationId").and_then(Value::as_str) != Some(identity.as_str())
            || !seen.insert(identity.clone())
        {
            return Err(ProjectError::ProjectDispatch(
                "Responsibility command binding changed".into(),
            ));
        }
        let allowance = responsibility_allowance(&view["request"])?;
        responsibility_reservations(view, &identity, &allowance)?;
    }
    Ok(())
}

pub fn resp_check_project_record(value: &Value, owner: i64, project: &str) -> ProjectResult<()> {
    let limits = &responsibility_schema()["limits"];
    resp_check_record(
        value,
        owner,
        project,
        limits["responsibilitiesPerProject"].as_u64().expect("responsibility count limit") as usize,
        limits["maxRecordBytes"].as_u64().expect("responsibility record limit") as usize,
    )
}

pub fn resp_validate_create(
    request: &Value,
    owner: i64,
    tenant: &Value,
    project: &str,
    command_id: &Value,
) -> ProjectResult<String> {
    let cid = check_bounded_id(command_id)?;
    let assignment = request.get("assignment").unwrap_or(&Value::Null);
    responsibility_allowance(request)?;
    if request.get("projectPath").and_then(Value::as_str) != Some(project)
        || assignment.get("projectPath").and_then(Value::as_str) != Some(project)
        || !assignment["profile"].is_object()
        || assignment.get("reworkOf").is_some()
    {
        return Err(ProjectError::ProjectDispatch(
            "Explicit canonical scope and finite consistent budgets required".into(),
        ));
    }
    Ok(format!(
        "pr_{}",
        resp_digest(&json!([owner, tenant, project, cid]))
    ))
}

struct ResponsibilityAllowance {
    deadline: f64,
    max_runs: u64,
    total_tokens: u64,
    per_run_tokens: u64,
    per_run_seconds: u64,
}

fn responsibility_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!("../../../contracts/project_responsibility_v1.schema.json"))
            .expect("project responsibility schema")
    })
}

fn responsibility_allowance(request: &Value) -> ProjectResult<ResponsibilityAllowance> {
    let schema = responsibility_schema();
    let allowance = &request["allowance"];
    let budget = &request["assignment"]["budget"];
    let invalid = || ProjectError::ProjectDispatch("A finite consistent responsibility allowance is required".into());
    let bounded = |value: &Value, schema: &Value| {
        let max = schema["maximum"].as_u64().expect("responsibility maximum");
        value.as_u64().filter(|value| (1..=max).contains(value)).ok_or_else(invalid)
    };
    let fields = &schema["$defs"]["allowance"]["properties"];
    let create = &schema["$defs"]["create"]["properties"];
    let token_schema = &create["assignment"]["allOf"][1]["properties"]["budget"]["properties"]["maxTokens"];
    let limits = ResponsibilityAllowance {
        deadline: allowance["deadline"].as_f64().filter(|value| value.is_finite() && *value > 0.0).ok_or_else(invalid)?,
        max_runs: bounded(&allowance["maxRuns"], &fields["maxRuns"])?,
        total_tokens: bounded(&allowance["maxTotalTokens"], &fields["maxTotalTokens"])?,
        per_run_tokens: bounded(&budget["maxTokens"], token_schema)?,
        per_run_seconds: bounded(&request["perRunSeconds"], &create["perRunSeconds"])?,
    };
    if budget["deadline"].as_f64() != Some(limits.deadline) || limits.per_run_tokens > limits.total_tokens {
        return Err(invalid());
    }
    Ok(limits)
}

pub fn resp_project_stopped(row: &Value, scope_changes: &[Value]) -> bool {
    let coordinator = row
        .get("view")
        .and_then(|v| v.get("request"))
        .and_then(|q| q.get("assignment"))
        .and_then(|a| a.get("coordinatorId"));
    let tenant = row.get("view").and_then(|v| v.get("tenant"));
    let created_at = row
        .get("createdAt")
        .and_then(Value::as_f64)
        .unwrap_or(f64::INFINITY);
    scope_changes.iter().any(|change| {
        change
            .get("request")
            .and_then(|q| q.get("kind"))
            .and_then(Value::as_str)
            == Some("stop_project")
            && change.get("request").and_then(|q| q.get("coordinatorId")) == coordinator
            && change.get("tenant") == tenant
            && change
                .get("createdAt")
                .and_then(Value::as_f64)
                .is_some_and(|c| c >= created_at)
    })
}

pub fn resp_settlement(child: &Value, execution: &Value, cancelling: bool) -> &'static str {
    let Some(exec_obj) = execution.as_object() else {
        return "unknown";
    };
    let status = exec_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if status == "unknown" {
        return "unknown";
    }
    if !matches!(status, "completed" | "failed" | "cancelled" | "aborted") {
        return if cancelling { "unknown" } else { "active" };
    }
    let attempts = child
        .get("modelAttempts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let tools = child
        .get("toolAttempts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let uncertain = attempts.iter().any(|a| {
        let p = a.get("phase").and_then(Value::as_str);
        p == Some("dispatch_intent")
            || (p == Some("settled") && a.get("usage_complete") != Some(&Value::Bool(true)))
    }) || tools.iter().any(|t| {
        !matches!(
            t.get("phase").and_then(Value::as_str),
            Some("not_entered" | "executor_returned")
        )
    });
    if uncertain || (attempts.is_empty() && status == "completed") {
        return "unknown";
    }
    if cancelling || matches!(status, "cancelled" | "aborted") {
        return "cancelled";
    }
    if status == "completed" {
        "completed"
    } else {
        "failed"
    }
}

pub fn resp_build_definition(view: &Value, project: &str) -> Value {
    let req = view.get("request").unwrap_or(&Value::Null);
    json!({
        "schemaVersion": 1,
        "id": view.get("automationId").cloned().unwrap_or(Value::Null),
        "name": req.get("name").cloned().unwrap_or(Value::Null),
        "enabled": true,
        "trigger": req.get("trigger").cloned().unwrap_or(Value::Null),
        "steps": [{
            "id": "responsibility",
            "action": "project.responsibility.run",
            "after": [],
            "arguments": {
                "projectPath": project,
                "responsibilityId": view.get("responsibilityId").cloned().unwrap_or(Value::Null),
            },
        }],
        "policy": {
            "maxRuntimeSeconds": req.get("perRunSeconds").cloned().unwrap_or(Value::Null),
            "maxModelTokens": req
                .get("assignment")
                .and_then(|a| a.get("budget"))
                .and_then(|b| b.get("maxTokens"))
                .cloned()
                .unwrap_or(Value::Null),
            "overlap": "serialize",
            "permissionMode": "auto",
            "maxStepAttempts": 1,
        },
    })
}

fn responsibility_child_command(identity: &str, occurrence: &str) -> String {
    format!("responsibility-child:{}", resp_digest(&json!([identity, occurrence])))
}

fn responsibility_reservations<'a>(
    view: &'a Value,
    identity: &str,
    allowance: &ResponsibilityAllowance,
) -> ProjectResult<(&'a [Value], u64)> {
    let invalid = || ProjectError::ProjectDispatch("Invalid responsibility reservation evidence".into());
    let occurrences = view["occurrences"].as_array().ok_or_else(invalid)?;
    let runs = occurrences.len() as u64;
    let tokens = allowance.per_run_tokens;
    let reserved = runs.checked_mul(tokens).ok_or_else(invalid)?;
    if runs > allowance.max_runs || reserved > allowance.total_tokens
        || view["runsReserved"] != runs || view["tokensReserved"] != reserved
    {
        return Err(invalid());
    }

    let mut seen = HashSet::new();
    for occurrence in occurrences {
        let id = check_bounded_id(&occurrence["occurrenceId"])?;
        if !seen.insert(id) || occurrence["reservedTokens"] != tokens
            || occurrence["commandId"] != responsibility_child_command(identity, id)
            || !occurrence["deadline"].as_f64().is_some_and(|deadline| deadline > 0.0 && deadline <= allowance.deadline)
        {
            return Err(invalid());
        }
    }
    Ok((occurrences, reserved))
}

pub fn resp_reserve_plan(
    view: &Value,
    identity: &str,
    occurrence_id: &str,
    stopped: bool,
    now: f64,
) -> ProjectResult<Value> {
    let invalid = || ProjectError::ProjectDispatch("Invalid responsibility reservation evidence".into());
    check_bounded_id(&json!(occurrence_id))?;
    if view["responsibilityId"] != identity || !now.is_finite() || now <= 0.0 {
        return Err(invalid());
    }
    let allowance = responsibility_allowance(&view["request"])?;
    let (occurrences, reserved) = responsibility_reservations(view, identity, &allowance)?;
    if let Some(old) = occurrences.iter().find(|row| row["occurrenceId"] == occurrence_id) {
        return Ok(json!({"action": "existing", "occurrence": old}));
    }
    match view["state"].as_str() {
        Some("active") => {},
        Some("publishing" | "paused" | "cancelled" | "expired" | "exhausted") => {
            return Ok(json!({"action": "inactive"}));
        }
        _ => return Err(invalid()),
    }
    let tokens = allowance.per_run_tokens;
    let terminal_state = if stopped {
        Some("cancelled")
    } else if now >= allowance.deadline {
        Some("expired")
    } else if occurrences.len() as u64 >= allowance.max_runs || tokens > allowance.total_tokens - reserved {
        Some("exhausted")
    } else {
        None
    };
    if let Some(st) = terminal_state {
        return Ok(json!({"action": "terminate", "state": st}));
    }
    let deadline = allowance.deadline.min(now + allowance.per_run_seconds as f64);
    let occ = json!({
        "occurrenceId": occurrence_id,
        "commandId": responsibility_child_command(identity, occurrence_id),
        "reservedTokens": tokens,
        "deadline": deadline,
        "status": "reserved",
        "assignmentId": Value::Null,
    });
    Ok(json!({"action": "reserve", "occurrence": occ, "tokens": tokens}))
}

// ═══════════════════════════════════════════════════════════════════
//  Shared Files (`shared_files.py`)
// ═══════════════════════════════════════════════════════════════════

pub fn sf_check_record(
    value: &Value,
    owner: i64,
    project: &str,
    tenant: &Value,
    max_bytes: usize,
    max_path_bytes: usize,
) -> ProjectResult<()> {
    if value.get("owner").and_then(is_strict_int) != Some(owner)
        || value.get("projectPath").and_then(Value::as_str) != Some(project)
        || value.get("tenant") != Some(tenant)
    {
        return Err(ProjectError::Permission(
            "Shared-file owner/project/tenant mismatch".into(),
        ));
    }
    if canonical_compact_json(value).len() > max_bytes {
        return Err(ProjectError::value(
            "Shared-file record capacity exceeded; no evidence evicted",
        ));
    }
    let entries = value
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut ids: HashSet<&str> = HashSet::new();
    let mut cmds: HashSet<&str> = HashSet::new();
    for stored in entries {
        let entry = stored.get("entry").unwrap_or(&Value::Null);
        let p = scope_relative(entry.get("path").unwrap_or(&Value::Null), false)?;
        if p.len() > max_path_bytes {
            return Err(ProjectError::value("Shared-file path byte limit exceeded"));
        }
        if let Some(rep) = entry.get("replacementPath").filter(|v| !v.is_null()) {
            let rp = scope_relative(rep, false)?;
            if rp.len() > max_path_bytes {
                return Err(ProjectError::value("Shared-file path byte limit exceeded"));
            }
        }
        if stored.get("tenant") != Some(tenant) {
            return Err(ProjectError::Permission(
                "Shared-file tenant mismatch".into(),
            ));
        }
        let eid = entry.get("id").and_then(Value::as_str).unwrap_or("");
        let cid = stored
            .get("commandId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !ids.insert(eid) || !cmds.insert(cid) {
            return Err(ProjectError::value(
                "Duplicate shared-file reference or command",
            ));
        }
    }
    Ok(())
}

pub fn sf_parse_cursor(
    cursor: &Value,
    repo_key: &str,
    tenant: &Value,
    version: i64,
    total_entries: usize,
) -> ProjectResult<usize> {
    if cursor.is_null() {
        return Ok(0);
    }
    let Some(c) = cursor.as_str() else {
        return Err(ProjectError::value("Invalid shared-file cursor"));
    };
    if c.chars().count() > 256 {
        return Err(ProjectError::value("Invalid shared-file cursor"));
    }
    let parts: Vec<&str> = c.split(':').collect();
    let expected_prefix = &resp_digest(&json!([repo_key, tenant]))[..24];
    if parts.len() != 3
        || parts[0] != expected_prefix
        || !parts[1].bytes().all(|b| b.is_ascii_digit())
        || !parts[2].bytes().all(|b| b.is_ascii_digit())
        || parts[1].parse::<i64>().ok() != Some(version)
    {
        return Err(ProjectError::value(
            "Stale/foreign shared-file cursor; restart page",
        ));
    }
    let start = parts[2]
        .parse::<usize>()
        .map_err(|_| ProjectError::value("Invalid shared-file cursor offset"))?;
    if start == 0 || start >= total_entries {
        return Err(ProjectError::value("Invalid shared-file cursor offset"));
    }
    Ok(start)
}

pub fn sf_next_cursor(
    repo_key: &str,
    tenant: &Value,
    version: i64,
    end: usize,
    total_entries: usize,
) -> Option<String> {
    if end < total_entries {
        let prefix = &resp_digest(&json!([repo_key, tenant]))[..24];
        Some(format!("{prefix}:{version}:{end}"))
    } else {
        None
    }
}

pub fn sf_find_reference(value: &Value, reference: &Value) -> ProjectResult<Value> {
    let ref_id = reference.get("id").and_then(Value::as_str).unwrap_or("");
    let entries = value
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let Some(stored) = entries.iter().find(|s| {
        s.get("entry")
            .and_then(|e| e.get("id"))
            .and_then(Value::as_str)
            == Some(ref_id)
    }) else {
        return Err(ProjectError::value(
            "Shared-file reference not found in owned project",
        ));
    };
    let entry = stored.get("entry").unwrap_or(&Value::Null);
    if entry.get("revision") != reference.get("revision")
        || entry.get("digest") != reference.get("digest")
    {
        return Err(ProjectError::value("Stale shared-file version reference"));
    }
    Ok(stored.clone())
}

// ═══════════════════════════════════════════════════════════════════
//  Recovery (`recovery.py`)
// ═══════════════════════════════════════════════════════════════════

pub fn rec_filter_reason(
    assignment: &Value,
    owner: i64,
    project: &str,
    recipient_id: Option<&str>,
    coordinator_only: bool,
    affected: Option<&HashSet<String>>,
) -> &'static str {
    let req = assignment.get("request").unwrap_or(&Value::Null);
    let grant = assignment.get("grant").unwrap_or(&Value::Null);
    if coordinator_only
        || req
            .get("profile")
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            == Some("coordinator")
    {
        return "coordinator_profile";
    }
    if grant.get("lifecycleVersion").and_then(Value::as_i64) != Some(1) {
        return "grant_without_durable_stop_lifecycle";
    }
    if req.get("projectPath").and_then(Value::as_str) != Some(project)
        || grant.get("owner").and_then(is_strict_int) != Some(owner)
    {
        return "other_scope";
    }
    if let Some(rec) = recipient_id {
        if req.get("recipientId").and_then(Value::as_str) != Some(rec) {
            return "other_recipient";
        }
    }
    if let Some(aff) = affected {
        let aid = assignment.get("id").and_then(Value::as_str).unwrap_or("");
        if !aff.contains(aid) {
            return "not_a_dependent";
        }
    }
    ""
}

pub fn rec_post_filter_skip_reason(assignment: &Value, resume: &Value, now: f64) -> String {
    let req = assignment.get("request").unwrap_or(&Value::Null);
    let grant = assignment.get("grant").unwrap_or(&Value::Null);
    let revoked = grant
        .get("revoked")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !assignment.get("execution").is_none_or(Value::is_null) {
        if resume.is_null() {
            return "execution_not_restart_paused".to_owned();
        }
        if revoked {
            return "grant_revoked".to_owned();
        }
        if let Some(sup) = resume
            .get("verdict")
            .and_then(|v| v.get("supersededBy"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return format!("restart_paused_turn_superseded_by:{sup}");
        }
        let has_review = match resume.get("review") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(m)) => !m.is_empty(),
            Some(Value::String(s)) => !s.is_empty(),
            Some(_) => true,
        };
        if has_review {
            return "restart_paused_turn_effect_unknown".to_owned();
        }
        if resume.get("option").is_none_or(Value::is_null) {
            return "restart_paused_turn_offers_no_continue".to_owned();
        }
    }
    if revoked {
        return "grant_revoked".to_owned();
    }
    if let Some(dl) = req
        .get("budget")
        .and_then(|b| b.get("deadline"))
        .and_then(Value::as_f64)
    {
        if dl <= now {
            return "deadline_passed".to_owned();
        }
    }
    String::new()
}

pub fn rec_affected_dependents(rows: &[Value], prerequisite_id: &str) -> Vec<String> {
    let mut affected: HashSet<String> = HashSet::new();
    affected.insert(prerequisite_id.to_owned());
    for row in rows {
        let depends = row
            .get("request")
            .and_then(|q| q.get("dependencies"))
            .and_then(Value::as_array)
            .is_some_and(|deps| {
                deps.iter().any(|r| {
                    r.get("assignmentId")
                        .and_then(Value::as_str)
                        .is_some_and(|id| affected.contains(id))
                })
            });
        if depends {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                affected.insert(id.to_owned());
            }
        }
    }
    affected.remove(prerequisite_id);
    affected.into_iter().collect()
}

pub fn rec_log_level(has_execution: bool, reason: &str) -> &'static str {
    if !has_execution
        || matches!(
            reason,
            "coordinator_profile"
                | "other_scope"
                | "other_recipient"
                | "not_a_dependent"
                | "execution_not_restart_paused"
        )
    {
        "DEBUG"
    } else if matches!(
        reason,
        "grant_revoked" | "deadline_passed" | "restart_paused_turn_effect_unknown"
    ) {
        "WARNING"
    } else {
        "INFO"
    }
}

pub fn rec_referenced_grants(rows: &[Value], conversation_id: &str, timestamp: f64) -> Vec<Value> {
    rows.iter()
        .filter(|row| {
            let grant = row.get("grant").unwrap_or(&Value::Null);
            let req = row.get("request").unwrap_or(&Value::Null);
            !grant.get("revoked").and_then(Value::as_bool).unwrap_or(false)
                && grant
                    .get("createdAt")
                    .and_then(Value::as_f64)
                    .is_some_and(|c| c <= timestamp)
                && (req.get("coordinatorId").and_then(Value::as_str) == Some(conversation_id)
                    || req.get("recipientId").and_then(Value::as_str) == Some(conversation_id))
        })
        .map(|row| {
            json!({
                "id": row.get("id").cloned().unwrap_or(Value::Null),
                "revision": row.get("grant").and_then(|g| g.get("revision")).cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

// ═══════════════════════════════════════════════════════════════════
//  Segmented (`segmented.py`)
// ═══════════════════════════════════════════════════════════════════

use tofu_contracts::project_dispatch_cutover::{seg_collection, seg_identity, SEG_FIELDS};

pub fn seg_key(identity: &str) -> String {
    sha256_hex(identity.as_bytes())
}

pub fn seg_recovery_metadata(request: &Value) -> Value {
    tofu_contracts::project_dispatch_cutover::seg_recovery_metadata(request, seg_key)
}

pub fn seg_recovery_candidates(
    page: &[Value],
    recipient_key: Option<&str>,
    seen: &mut HashSet<String>,
) -> ProjectResult<Vec<Value>> {
    let mut out = Vec::new();
    for item in page {
        let ident = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !seen.insert(ident) {
            return Err(ProjectError::value("Duplicate dispatch assignment index"));
        }
        let meta = item.get("recovery").and_then(Value::as_object);
        let include = match (recipient_key, meta) {
            (None, _) => true,
            (Some(_), None) => true,
            (Some(rk), Some(m)) => {
                m.get("continuation") != Some(&Value::Bool(false))
                    || !m.get("recipientKey").is_some_and(Value::is_string)
                    || m.get("recipientKey").and_then(Value::as_str) == Some(rk)
            }
        };
        if include {
            out.push(item.clone());
        }
    }
    Ok(out)
}

pub fn seg_validate_head(
    row: &Value,
    owner: i64,
    project: &str,
    spec_format: &str,
    format_str: &str,
) -> ProjectResult<bool> {
    let value = row.get("value").unwrap_or(&Value::Null);
    if value.get("format").and_then(Value::as_str) != Some(spec_format)
        || value.get("owner").and_then(is_strict_int) != Some(owner)
        || value.get("projectPath").and_then(Value::as_str) != Some(project)
        || !value.get("state").is_some_and(Value::is_object)
        || row
            .get("version")
            .and_then(is_strict_int)
            .is_none_or(|v| v < 1)
    {
        return Err(ProjectError::value("Invalid owned dispatch head"));
    }
    let state = value.get("state").unwrap();
    let expected_fields: HashSet<&str> = SEG_FIELDS.iter().map(|(f, _)| *f).collect();
    let counts_ok = state
        .get("counts")
        .and_then(Value::as_object)
        .is_some_and(|counts| {
            let keys: HashSet<&str> = counts.keys().map(String::as_str).collect();
            keys == expected_fields
                && counts
                    .values()
                    .all(|v| is_strict_int(v).is_some_and(|n| n >= 0))
        });
    if state.get("format").and_then(Value::as_str) != Some(format_str)
        || !matches!(
            state.get("phase").and_then(Value::as_str),
            Some("copying" | "copied" | "ready")
        )
        || state
            .get("nextSequence")
            .and_then(is_strict_int)
            .is_none_or(|n| n < 0)
        || !counts_ok
    {
        return Err(ProjectError::value("Invalid dispatch migration state"));
    }
    Ok(true)
}

pub fn seg_build_changes(
    field: &str,
    row: &Value,
    sequence: i64,
    version: i64,
    is_new: bool,
    metadata: &Value,
) -> Vec<Value> {
    tofu_contracts::project_dispatch_cutover::seg_build_changes(
        field, row, sequence, version, is_new, metadata, seg_key,
    )
}

pub fn seg_plan_commit(
    original: &Value,
    value: &Value,
    snapshot_head: &Value,
    snapshot_docs: &HashMap<String, Value>,
    fence_docs: &[(String, String)],
) -> ProjectResult<Value> {
    let mut state = snapshot_head.clone();
    let mut changes: Vec<Value> = Vec::new();
    let mut budget_additions: HashMap<String, i64> = HashMap::new();
    let mut source_additions: HashMap<String, i64> = HashMap::new();

    for &(field, _) in SEG_FIELDS {
        let old_rows = original
            .get(field)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let new_rows = value
            .get(field)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let old_map: HashMap<&str, &Value> = old_rows
            .iter()
            .map(|r| (seg_identity(field, r), r))
            .collect();
        let new_ids: HashSet<&str> = new_rows.iter().map(|r| seg_identity(field, r)).collect();
        if old_map.keys().any(|k| !new_ids.contains(*k)) {
            return Err(ProjectError::value("Dispatch evidence cannot be removed"));
        }
        for row in new_rows {
            let ident = seg_identity(field, row);
            if old_map.get(ident).copied() == Some(row) {
                continue;
            }
            let doc_key = format!("{field}\x1f{ident}");
            let stored = snapshot_docs.get(&doc_key).filter(|v| !v.is_null());
            let (sequence, version, metadata, is_new) = if let Some(st) = stored {
                if field == "assignments"
                    && old_map
                        .get(ident)
                        .is_some_and(|o| row.get("request") != o.get("request"))
                {
                    return Err(ProjectError::value(
                        "Dispatch assignment request is immutable",
                    ));
                }
                let seq = st["value"]["sequence"].as_i64().unwrap_or(0);
                let ver = st["version"].as_i64().unwrap_or(0);
                (seq, ver, st["value"].clone(), false)
            } else {
                let next_seq = state["nextSequence"].as_i64().unwrap_or(0) + 1;
                state["nextSequence"] = json!(next_seq);
                let cur_cnt = state["counts"][field].as_i64().unwrap_or(0) + 1;
                state["counts"][field] = json!(cur_cnt);
                if field == "requestBudgets" {
                    state["latestBudgetId"] = Value::String(ident.to_owned());
                }
                if field == "assignments" {
                    if let Some(del) = row
                        .get("request")
                        .and_then(|q| q.get("delegation"))
                        .and_then(Value::as_object)
                    {
                        if let Some(src) = del.get("attemptId").and_then(Value::as_str) {
                            *source_additions.entry(src.to_owned()).or_insert(0) += 1;
                        }
                        if let Some(bud) = del
                            .get("policy")
                            .and_then(|p| p.get("requestBudgetId"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            *budget_additions.entry(bud.to_owned()).or_insert(0) += 1;
                        }
                    }
                }
                let meta = if field == "requestBudgets" {
                    json!({"assignmentCount": 0})
                } else {
                    json!({})
                };
                (next_seq, 0, meta, true)
            };
            changes.extend(seg_build_changes(
                field, row, sequence, version, is_new, &metadata,
            ));
        }
    }

    for (budget, count) in budget_additions {
        let doc_key = format!("requestBudgets\x1f{budget}");
        let Some(old) = snapshot_docs.get(&doc_key).filter(|v| !v.is_null()) else {
            return Err(ProjectError::value(
                "Delegation has no owned budget document",
            ));
        };
        let bkey = seg_key(&budget);
        let new_cnt = old["value"]["assignmentCount"].as_i64().unwrap_or(0) + count;
        if let Some(existing) = changes.iter_mut().find(|item| {
            item.get("collection").and_then(Value::as_str) == Some("requests")
                && item.get("id").and_then(Value::as_str) == Some(bkey.as_str())
        }) {
            existing["value"]["assignmentCount"] = json!(new_cnt);
        } else {
            let mut val = old["value"].clone();
            val["assignmentCount"] = json!(new_cnt);
            changes.push(json!({
                "collection": "requests",
                "id": bkey,
                "expected_version": old["version"],
                "value": val,
            }));
        }
    }

    let mut written: HashSet<(String, String)> = changes
        .iter()
        .filter_map(|item| {
            Some((
                item.get("collection")?.as_str()?.to_owned(),
                item.get("id")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    for (field, ident) in fence_docs {
        let Some(collection) = seg_collection(field) else {
            continue;
        };
        let doc_id = seg_key(ident);
        if written.insert((collection.to_owned(), doc_id.clone())) {
            let doc_key = format!("{field}\x1f{ident}");
            let Some(witness) = snapshot_docs.get(&doc_key) else {
                return Err(ProjectError::value("Missing fence witness document"));
            };
            changes.push(json!({
                "collection": collection,
                "id": doc_id,
                "expected_version": witness["version"],
                "value": witness["value"],
            }));
        }
    }

    let source_add_val: Map<String, Value> = source_additions
        .into_iter()
        .map(|(k, v)| (k, json!(v)))
        .collect();

    Ok(json!({
        "state": state,
        "changes": changes,
        "source_additions": Value::Object(source_add_val),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standing_view() -> Value {
        json!({
            "responsibilityId":"pr_fixture","state":"active","runsReserved":0,"tokensReserved":0,"occurrences":[],
            "request":{
                "assignment":{"budget":{"maxTokens":40,"deadline":500.0}},
                "allowance":{"maxRuns":2,"maxTotalTokens":70,"deadline":500.0},"perRunSeconds":20,
            },
        })
    }

    #[test]
    fn responsibility_reservations_are_permanent_and_keyed_by_occurrence() {
        let mut view = standing_view();
        let plan = resp_reserve_plan(&view, "pr_fixture", "first", false, 481.0).unwrap();
        assert_eq!(plan["action"], "reserve");
        assert_eq!(plan["tokens"], 40);
        assert_eq!(plan["occurrence"]["deadline"], 500.0);
        view["runsReserved"] = json!(1);
        view["tokensReserved"] = json!(40);
        view["occurrences"] = json!([plan["occurrence"]]);
        let replay = resp_reserve_plan(&view, "pr_fixture", "first", true, 501.0).unwrap();
        assert_eq!(replay, json!({"action":"existing","occurrence":plan["occurrence"]}));
        let next = resp_reserve_plan(&view, "pr_fixture", "second", false, 482.0).unwrap();
        assert_eq!(next, json!({"action":"terminate","state":"exhausted"}));
        let stopped = resp_reserve_plan(&view, "pr_fixture", "second", true, 482.0).unwrap();
        assert_eq!(stopped, json!({"action":"terminate","state":"cancelled"}));
    }

    #[test]
    fn responsibility_reservation_refuses_invalid_allowance_and_unbalanced_records() {
        let mut corrupt = standing_view();
        corrupt["tokensReserved"] = json!(u64::MAX);
        assert!(resp_reserve_plan(&corrupt, "pr_fixture", "first", false, 100.0).is_err());
        let mut invalid = standing_view();
        invalid["request"]["assignment"]["budget"]["maxTokens"] = json!(0);
        assert!(resp_reserve_plan(&invalid, "pr_fixture", "first", false, 100.0).is_err());
        let view = standing_view();
        assert!(resp_reserve_plan(&view, "different", "first", false, 100.0).is_err());
        assert!(resp_reserve_plan(&view, "pr_fixture", "first", false, f64::NAN).is_err());
    }

    #[test]
    fn test_rec_affected_and_settlement() {
        let rows = vec![
            json!({"id": "a1", "request": {"dependencies": []}}),
            json!({"id": "a2", "request": {"dependencies": [{"assignmentId": "a1"}]}}),
            json!({"id": "a3", "request": {"dependencies": [{"assignmentId": "a2"}]}}),
        ];
        let mut aff = rec_affected_dependents(&rows, "a1");
        aff.sort();
        assert_eq!(aff, vec!["a2".to_owned(), "a3".to_owned()]);
        assert_eq!(
            resp_settlement(
                &json!({"modelAttempts": [{"phase": "settled", "usage_complete": true}]}),
                &json!({"status": "completed"}),
                false
            ),
            "completed"
        );
    }
}
