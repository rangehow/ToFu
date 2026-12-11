//! Pure-Rust core logic for project dispatch service, admission, and repository.
//!
//! Covers:
//! - `service`: rework verification, bound execution checks, view & result projections
//! - `admission`: task/carrier/config/workspace validation, model/tool occurrence state
//!   machines, interrupted-tool settlement, acknowledgement, watermarks, unconfirmed messages
//! - `repository`: continuation gap diagnosis, batch request derivation, deterministic
//!   identities, stop keys, record/batch semantic verification, update immutability, wake
//!   predecessor verification, publication & review mutation rules.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::dispatch_changes_budget::uuidv5_ns;
use crate::dispatch_core::{
    acct_fold_settled_models, acct_fold_settled_tools, acct_folded_model_event,
    acct_folded_tool_event, acct_holder_consumption, acct_record_model_event,
    acct_tool_operation_id, dep_check_graph, scope_coordinator_grant_scope,
    scope_validate_profile_rules,
};
use crate::error::{ProjectError, ProjectResult};

const INTERRUPTED_TOOL_PHASE: &str = "interrupted_effect_unknown";
const ACKNOWLEDGED_TOOL_PHASE: &str = "effect_unknown_acknowledged";
const UNKNOWN_TOOL_PHASES: &[&str] = &[INTERRUPTED_TOOL_PHASE, ACKNOWLEDGED_TOOL_PHASE];

fn profile_for(assignment: &Value) -> Value {
    if let Some(p) = assignment
        .get("request")
        .and_then(|r| r.get("profile"))
        .filter(|p| !p.is_null())
    {
        return p.clone();
    }
    json!({"mode": "consult", "tools": [], "readPaths": [], "writePaths": [], "maxToolCalls": 0})
}

const COORDINATOR_RESULT_FIELDS: &[&str] = &["content", "_bgCommandInjects", "modelFallback"];
const HISTORY_REQUEST_FIELDS: &[&str] = &[
    "projectPath",
    "coordinatorId",
    "recipientId",
    "brief",
    "boardTaskKeys",
    "acceptance",
    "profile",
    "reworkOf",
    "reviewLoopId",
    "dependencies",
];
const COORDINATOR_REQUEST_FIELDS: &[&str] = &[
    "projectPath",
    "coordinatorId",
    "recipientId",
    "authorizationSource",
    "brief",
    "boardTaskKeys",
    "acceptance",
    "model",
    "budget",
    "reworkOf",
    "reviewLoopId",
    "dependencies",
    "coordinatorWake",
    "attachments",
];
const REQUEST_SELECTION_FIELDS: &[&str] = &[
    "chatMode",
    "memoryEnabled",
    "thinkingEnabled",
    "defaultThinkingDepth",
];
const REQUEST_ROUTE_FIELDS: &[&str] = &[
    "modelRef",
    "preferredProviderId",
    "routing",
    "preset",
    "provider_id",
    "providerId",
];

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn check_positive_revision(value: &Value) -> ProjectResult<i64> {
    if value.is_boolean() {
        return Err(ProjectError::ProjectDispatch(
            "A positive expected revision is required".into(),
        ));
    }
    match value.as_i64() {
        Some(n) if n >= 1 => Ok(n),
        _ => Err(ProjectError::ProjectDispatch(
            "A positive expected revision is required".into(),
        )),
    }
}

fn check_identifier(value: &Value) -> ProjectResult<&str> {
    let Some(s) = value.as_str() else {
        return Err(ProjectError::ProjectDispatch(
            "A bounded nonempty identity is required".into(),
        ));
    };
    let len = s.chars().count();
    if !(1..=256).contains(&len) || s.trim().is_empty() {
        return Err(ProjectError::ProjectDispatch(
            "A bounded nonempty identity is required".into(),
        ));
    }
    Ok(s)
}

fn is_json_int(v: &Value) -> bool {
    !v.is_boolean() && v.as_i64().is_some()
}

fn py_repr_str(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

fn py_repr_value(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(s) => py_repr_str(s),
        Value::Number(n) => n.to_string(),
        _ => v.to_string(),
    }
}

// ═══════════════════════════════════════════════════════════════════
//  Service (`service`)
// ═══════════════════════════════════════════════════════════════════

pub fn svc_validate_bound_exec(
    turn: &Value,
    attempt: &Value,
    association: &Value,
    recipient_id: &str,
) -> ProjectResult<()> {
    let turn_id = association.get("turnId").and_then(Value::as_str);
    let attempt_id = association.get("attemptId").and_then(Value::as_str);
    if turn.get("turnId").and_then(Value::as_str) != turn_id
        || turn.get("conversationId").and_then(Value::as_str) != Some(recipient_id)
        || turn.get("actor").and_then(Value::as_str) != Some("assistant")
        || attempt.get("attemptId").and_then(Value::as_str) != attempt_id
        || attempt.get("turnId").and_then(Value::as_str) != turn_id
        || attempt.get("conversationId").and_then(Value::as_str) != Some(recipient_id)
    {
        return Err(ProjectError::value(
            "Bound project execution association changed",
        ));
    }
    Ok(())
}

pub fn svc_project_result(
    projection: &Value,
    coordinator: bool,
    model_fallback: Option<&Value>,
) -> Value {
    let Some(obj) = projection.as_object() else {
        return json!({});
    };
    let mut out = if coordinator {
        let mut m = Map::new();
        for &field in COORDINATOR_RESULT_FIELDS {
            if let Some(v) = obj.get(field) {
                m.insert(field.to_owned(), v.clone());
            }
        }
        m
    } else {
        obj.clone()
    };
    if coordinator {
        if let Some(fb) = model_fallback {
            if !fb.is_null()
                && !fb.as_object().is_some_and(Map::is_empty)
                && !fb.as_array().is_some_and(Vec::is_empty)
            {
                out.insert("modelFallback".to_owned(), fb.clone());
            }
        }
    }
    Value::Object(out)
}

#[allow(clippy::too_many_arguments)]
pub fn svc_build_view(
    assignment: &Value,
    execution: &Value,
    delivery: &Value,
    dependency_states: Option<&Value>,
    acceptance_counts: Option<&Value>,
    previews_mode: bool,
    coordinator_mode: bool,
) -> Value {
    let mut out = Map::new();
    if let Some(dep) = dependency_states {
        out.insert("dependencyStates".into(), dep.clone());
    }
    if let Some(br) = assignment
        .get("grant")
        .and_then(|g| g.get("bindingRevision"))
    {
        out.insert("bindingRevision".into(), br.clone());
    }
    let req_src = assignment
        .get("request")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let req_out = if previews_mode {
        let mut m = Map::new();
        for &f in HISTORY_REQUEST_FIELDS {
            if let Some(v) = req_src.get(f) {
                m.insert(f.to_owned(), v.clone());
            }
        }
        Value::Object(m)
    } else if coordinator_mode {
        let mut m = Map::new();
        for &f in COORDINATOR_REQUEST_FIELDS {
            if let Some(v) = req_src.get(f) {
                m.insert(f.to_owned(), v.clone());
            }
        }
        Value::Object(m)
    } else {
        Value::Object(req_src)
    };
    let mut review = assignment.get("review").cloned().unwrap_or(Value::Null);
    if let (Some(rev_obj), Some(counts)) = (review.as_object_mut(), acceptance_counts) {
        if !counts.is_null() {
            rev_obj.insert("acceptanceCounts".into(), counts.clone());
        }
    }
    let canonical_delivery = delivery
        .as_object()
        .and_then(|d| d.get("status"))
        .and_then(Value::as_str)
        == Some("delivered");
    out.insert(
        "assignmentId".into(),
        assignment.get("id").cloned().unwrap_or(Value::Null),
    );
    out.insert("request".into(), req_out);
    out.insert(
        "grantRevision".into(),
        assignment
            .get("grant")
            .and_then(|g| g.get("revision"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "revoked".into(),
        assignment
            .get("grant")
            .and_then(|g| g.get("revoked"))
            .cloned()
            .unwrap_or(Value::Bool(false)),
    );
    out.insert("execution".into(), execution.clone());
    out.insert("review".into(), review);
    out.insert(
        "publication".into(),
        assignment
            .get("publication")
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("delivery".into(), delivery.clone());
    out.insert("canonicalDelivery".into(), Value::Bool(canonical_delivery));
    Value::Object(out)
}

pub fn svc_check_rework(rework_of: &Value, predecessor: &Value) -> ProjectResult<()> {
    let review = predecessor.get("review").and_then(Value::as_object);
    let Some(rev) = review else {
        return Err(ProjectError::ProjectDispatch(
            "Rework requires a recorded rework review of that exact result revision".into(),
        ));
    };
    if rev.get("decision").and_then(Value::as_str) != Some("rework")
        || rev.get("resultRevision") != rework_of.get("resultRevision")
    {
        return Err(ProjectError::ProjectDispatch(
            "Rework requires a recorded rework review of that exact result revision".into(),
        ));
    }
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════
//  Admission (`admission`)
// ═══════════════════════════════════════════════════════════════════

pub fn adm_asks_human(profile: &Value) -> bool {
    if profile.get("mode").and_then(Value::as_str) != Some("coordinator") {
        return false;
    }
    profile
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|t| t.as_str() == Some("ask_human")))
}

pub fn adm_execution_limits(assignment: &Value) -> Value {
    let budget = assignment
        .get("request")
        .and_then(|r| r.get("budget"))
        .and_then(Value::as_object);
    let profile = profile_for(assignment);
    json!({
        "max_tokens": budget.and_then(|b| b.get("maxTokens")).cloned().unwrap_or(Value::Null),
        "max_tool_calls": profile.get("maxToolCalls").cloned().unwrap_or(Value::Null),
        "deadline": budget.and_then(|b| b.get("deadline")).cloned().unwrap_or(Value::Null),
    })
}

pub fn adm_unbounded_dispatch(assignment: &Value) -> bool {
    let profile = profile_for(assignment);
    let mode_ok = matches!(
        profile.get("mode").and_then(Value::as_str),
        Some("project" | "coordinator")
    );
    if !mode_ok {
        return false;
    }
    let limits = adm_execution_limits(assignment);
    limits
        .as_object()
        .is_some_and(|m| m.values().all(Value::is_null))
}

pub fn adm_is_dispatch_task(
    has_key_in_config: bool,
    has_binding_on_task: bool,
    principal_payload: &Value,
) -> bool {
    if has_key_in_config || has_binding_on_task {
        return true;
    }
    if let Some(p) = principal_payload.as_object() {
        if p.get("kind").and_then(Value::as_str) == Some("system") {
            let sid = p.get("subject_id").and_then(Value::as_str).unwrap_or("");
            if sid.starts_with("project-dispatch:") {
                return true;
            }
        }
    }
    false
}

pub fn adm_check_owned_workspace(
    row: &Value,
    owner: i64,
    work_id: &str,
    project_root: &str,
    cfg_project_path: Option<&str>,
    exec_repos: &[Value],
) -> bool {
    let Some(obj) = row.as_object() else {
        return false;
    };
    if obj.get("user_id").and_then(Value::as_i64) != Some(owner)
        || obj.get("user_id").is_some_and(Value::is_boolean)
        || obj.get("task_id").and_then(Value::as_str) != Some(work_id)
        || obj.get("project_root").and_then(Value::as_str) != Some(project_root)
        || obj.get("state").and_then(Value::as_str) == Some("discarded")
    {
        return false;
    }
    let ws_path = obj.get("workspace_path").and_then(Value::as_str);
    if ws_path.is_none() || ws_path != cfg_project_path || ws_path == Some(project_root) {
        return false;
    }
    exec_repos.iter().any(|item| {
        item.get("canonicalRoot").and_then(Value::as_str) == Some(project_root)
            && item.get("workspacePath").and_then(Value::as_str) == ws_path
            && item.get("workId").and_then(Value::as_str) == Some(work_id)
    })
}

pub fn adm_request_selection(
    accepted: &Value,
    normalized_flags: &Value,
    model: &str,
    composer_route: &Value,
) -> Value {
    let mut selection = Map::new();
    if let Some(acc) = accepted.as_object() {
        for &key in REQUEST_SELECTION_FIELDS {
            if let Some(v) = acc.get(key) {
                selection.insert(key.to_owned(), v.clone());
            }
        }
    }
    if let Some(flags) = normalized_flags.as_object() {
        for (k, v) in flags {
            if k != "tools" {
                selection.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(cr) = composer_route.as_object() {
        if !cr.is_empty() {
            for (k, v) in cr {
                selection.insert(k.clone(), v.clone());
            }
            return Value::Object(selection);
        }
    }
    if let Some(acc) = accepted.as_object() {
        let route_model = match acc.get("modelRef") {
            Some(Value::Object(mr)) => mr.get("model_id").and_then(Value::as_str),
            _ => acc.get("model").and_then(Value::as_str),
        };
        if route_model == Some(model) {
            for &key in REQUEST_ROUTE_FIELDS {
                if let Some(v) = acc.get(key) {
                    selection.insert(key.to_owned(), v.clone());
                }
            }
        }
    }
    Value::Object(selection)
}

pub fn adm_validate_restored_config(
    config: &Value,
    binding: &Value,
    assignment: &Value,
    model_admitted: bool,
    has_task: bool,
    reasoning_fields: &[String],
) -> Value {
    let Some(cfg) = config.as_object() else {
        return json!({"ok": false, "error": "Project dispatch config differs from its accepted grant"});
    };
    let profile = profile_for(assignment);
    let mode = profile.get("mode").and_then(Value::as_str).unwrap_or("");
    let expected_ro = if mode == "consult" {
        json!([binding.get("projectPath").cloned().unwrap_or(Value::Null)])
    } else {
        json!([])
    };
    let expected_tenant = binding.get("tenant").and_then(Value::as_str).unwrap_or("");
    let cfg_tenant = cfg
        .get("_turnPrincipalTenantId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let active_flow_truthy = match cfg.get("activeFlow") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        _ => true,
    };
    let asks = adm_asks_human(&profile);
    if cfg.get("_turnOwnerUserId") != binding.get("owner")
        || cfg_tenant != expected_tenant
        || cfg.get("projectPaths") != Some(&json!([]))
        || cfg.get("readOnlyPaths") != Some(&expected_ro)
        || cfg.get("canonicalProjectPath") != binding.get("projectPath")
        || cfg.get("executionLimits") != Some(&adm_execution_limits(assignment))
        || !model_admitted
        || cfg.get("autopilot") != Some(&Value::Bool(false))
        || cfg.get("planMode") != Some(&Value::Bool(false))
        || active_flow_truthy
        || cfg.get("humanGuidanceEnabled") != Some(&Value::Bool(asks))
        || cfg.get("autoTranslate") != Some(&Value::Bool(false))
        || cfg.contains_key("_conversationExecutionIdentity")
    {
        return json!({"ok": false, "error": "Project dispatch config differs from its accepted grant"});
    }

    let need_owned_workspace = if cfg.get("projectPath") != binding.get("projectPath") {
        if !has_task || !matches!(mode, "files" | "project") {
            return json!({"ok": false, "error": "Project dispatch project path differs from its accepted grant"});
        }
        true
    } else {
        false
    };

    if matches!(mode, "project" | "coordinator") {
        let original = assignment
            .get("request")
            .and_then(|r| r.get("delegation"))
            .and_then(|d| d.get("policy"))
            .and_then(|p| p.get("config"))
            .and_then(Value::as_object);
        if let Some(orig) = original {
            let skip: HashSet<&str> = reasoning_fields
                .iter()
                .map(String::as_str)
                .chain(["tools", "humanGuidanceEnabled"])
                .collect();
            for (k, v) in orig {
                if !skip.contains(k.as_str()) && cfg.get(k) != Some(v) {
                    return json!({"ok": false, "error": "Project worker capability policy changed after admission"});
                }
            }
            let mut expected_tools = orig
                .get("tools")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if mode != "project" {
                expected_tools.insert("programmaticCalling".into(), Value::String("off".into()));
            }
            let actual_tools = cfg
                .get("tools")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if actual_tools != expected_tools {
                return json!({"ok": false, "error": "Project worker programmatic policy changed after admission"});
            }
        }
    }

    json!({"ok": true, "needOwnedWorkspace": need_owned_workspace})
}

#[allow(clippy::too_many_arguments)]
pub fn adm_validate_task_binding(
    task_fields: &Value,
    principal_payload: &Value,
    attended: bool,
    binding: &Value,
    assignment: &Value,
    attempt_opt: Option<&Value>,
    check_attempt: bool,
    check_account: bool,
    has_account: bool,
    account_bound: bool,
) -> Value {
    let execution = assignment.get("execution").and_then(Value::as_object);
    let Some(exec) = execution else {
        return json!({
            "ok": false,
            "errorKind": "aborted",
            "message": "Project dispatch execution does not match its immutable birth association",
        });
    };
    if task_fields.get("_turnId") != exec.get("turnId")
        || task_fields.get("_attemptId") != exec.get("attemptId")
    {
        return json!({
            "ok": false,
            "errorKind": "aborted",
            "message": "Project dispatch execution does not match its immutable birth association",
        });
    }
    if task_fields.get("_principalContext") != Some(principal_payload) {
        return json!({
            "ok": false,
            "errorKind": "mismatch",
            "mismatchKind": "principal",
            "message": "the task principal differs from the principal its grant admitted",
        });
    }
    let task_attended = task_fields.get("_attended");
    if task_attended != Some(&Value::Bool(attended)) {
        let repr_got = task_attended
            .map(py_repr_value)
            .unwrap_or_else(|| "None".into());
        let repr_exp = if attended { "True" } else { "False" };
        return json!({
            "ok": false,
            "errorKind": "mismatch",
            "mismatchKind": "attended",
            "message": format!("the task is attended={repr_got}, its grant admits attended={repr_exp}"),
        });
    }
    if task_fields.get("convId") != binding.get("recipientId") {
        let got = task_fields
            .get("convId")
            .map(py_repr_value)
            .unwrap_or_else(|| "None".into());
        let exp = binding
            .get("recipientId")
            .map(py_repr_value)
            .unwrap_or_else(|| "None".into());
        return json!({
            "ok": false,
            "errorKind": "mismatch",
            "mismatchKind": "recipient",
            "message": format!("the task runs in conversation {got}, not its grant recipient {exp}"),
        });
    }
    let parent = task_fields.get("_parentTaskId");
    let parent_truthy = match parent {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        _ => true,
    };
    if parent_truthy {
        let p_repr = parent.map(py_repr_value).unwrap_or_else(|| "None".into());
        return json!({
            "ok": false,
            "errorKind": "mismatch",
            "mismatchKind": "parent_task",
            "message": format!("a child task (parent {p_repr}) holds no grant of its own; only the bound Worker task does"),
        });
    }
    if check_attempt {
        let att_ok = attempt_opt.and_then(Value::as_object).is_some_and(|att| {
            att.get("taskId") == task_fields.get("id")
                && att.get("attemptId") == exec.get("attemptId")
                && att.get("turnId") == exec.get("turnId")
                && att.get("conversationId") == binding.get("recipientId")
                && matches!(
                    att.get("status").and_then(Value::as_str),
                    Some("pending" | "running")
                )
        });
        if !att_ok {
            return json!({
                "ok": false,
                "errorKind": "aborted",
                "message": "Project dispatch physical task is not the current bound executor",
            });
        }
    }
    if check_account && (!has_account || !account_bound) {
        return json!({
            "ok": false,
            "errorKind": "aborted",
            "message": "Project dispatch requires its bound conserved execution account",
        });
    }
    json!({"ok": true})
}

/// The pre-storage model-admission gate of a bound task.
///
/// `allow` is the grant's own model; `deny` a model no grant of this kind may
/// run; `defer` means the caller must check the owner's current session choice
/// and the accepted attempt's durable config, in that order.
pub fn adm_model_admitted_gate(model: &Value, request_model: &Value, mode: &str) -> &'static str {
    if model == request_model {
        return "allow";
    }
    let valid = model.as_str().is_some_and(|m| !m.is_empty());
    if !valid || !matches!(mode, "project" | "coordinator") {
        return "deny";
    }
    "defer"
}

/// Whether the association a presentation located belongs to this exact Turn.
pub fn adm_turn_dispatch_matches(
    assignment: &Value,
    conversation_id: &str,
    turn_id: &Value,
) -> bool {
    let Some(row) = assignment.as_object() else {
        return false;
    };
    let recipient = row
        .get("request")
        .and_then(|r| r.get("recipientId"))
        .and_then(Value::as_str);
    let execution_turn = row.get("execution").and_then(|e| e.get("turnId"));
    recipient == Some(conversation_id) && execution_turn == Some(turn_id)
}

pub fn adm_check_continued_predecessor(
    predecessor: &Value,
    resume: &Value,
    execution: &Value,
    recipient_id: &str,
    is_follow_up: bool,
    live_statuses: &[String],
) -> ProjectResult<()> {
    let expected_turn = if is_follow_up {
        resume.get("turnId")
    } else {
        execution.get("turnId")
    };
    let ok = predecessor.as_object().is_some_and(|p| {
        let status = p.get("status").and_then(Value::as_str).unwrap_or("");
        p.get("attemptId") == resume.get("attemptId")
            && p.get("taskId") == resume.get("taskId")
            && p.get("turnId") == expected_turn
            && p.get("conversationId").and_then(Value::as_str) == Some(recipient_id)
            && !status.is_empty()
            && !live_statuses.iter().any(|s| s == status)
            && p.get("status") == resume.get("status")
    });
    if !ok {
        let label = if is_follow_up { "follow-up" } else { "resume" };
        return Err(ProjectError::value(format!(
            "Project dispatch {label} source differs from its settled predecessor"
        )));
    }
    Ok(())
}

pub fn adm_record_model_occurrence(
    assignment: &Value,
    event: &Value,
    binding_revision: i64,
    limited: bool,
    retained: usize,
) -> Value {
    if acct_folded_model_event(assignment, event) {
        return json!({"ok": true, "assignment": assignment});
    }
    let phase = event.get("phase").and_then(Value::as_str).unwrap_or("");
    if phase == "dispatch_intent" {
        let revoked = assignment
            .get("grant")
            .and_then(|g| g.get("revoked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rev = assignment
            .get("grant")
            .and_then(|g| g.get("revision"))
            .and_then(Value::as_i64);
        if revoked || rev != Some(binding_revision) {
            return json!({
                "ok": false,
                "errorKind": "revoked",
                "message": "Project dispatch revocation refuses a new request",
            });
        }
    }
    let mut row = assignment.clone();
    let attempts = row
        .get("modelAttempts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if phase == "dispatch_intent" && limited && !attempts.iter().any(|a| a == event) {
        let policy = row
            .get("request")
            .and_then(|r| r.get("budget"))
            .and_then(Value::as_object);
        let max_req = policy
            .and_then(|p| p.get("maxModelRequests"))
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX) as usize;
        let max_tok = policy
            .and_then(|p| p.get("maxTokens"))
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX);
        let reported_sum: i64 = attempts
            .iter()
            .filter_map(|a| a.get("reported_tokens").and_then(Value::as_i64))
            .sum();
        let reserved = event
            .get("reserved_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let event_root = event.get("root_task_id");
        let unconfirmed = attempts.iter().any(|a| {
            !a.get("usage_complete")
                .and_then(Value::as_bool)
                .unwrap_or(true)
                && a.get("root_task_id") == event_root
                && a.get("phase").and_then(Value::as_str) != Some("dispatch_intent")
        });
        if attempts.len() >= max_req
            || reported_sum.saturating_add(reserved) > max_tok
            || unconfirmed
        {
            return json!({
                "ok": false,
                "errorKind": "aborted",
                "message": "Model allowance exhausted or prior consumption is unconfirmed",
            });
        }
    }
    let updated_attempts = match acct_record_model_event(attempts, event, false) {
        Ok(v) => v,
        Err(e) => {
            return json!({
                "ok": false,
                "errorKind": "value",
                "message": e.to_string(),
            });
        }
    };
    if let Some(obj) = row.as_object_mut() {
        obj.insert("modelAttempts".into(), Value::Array(updated_attempts));
    }
    if !limited {
        let folded = acct_fold_settled_models(&row, retained);
        if folded.get("changed").and_then(Value::as_bool) == Some(true) {
            if let Some(obj) = row.as_object_mut() {
                if let Some(ma) = folded.get("modelAttempts") {
                    obj.insert("modelAttempts".into(), ma.clone());
                }
                if let Some(sm) = folded.get("settledModelUsage") {
                    obj.insert("settledModelUsage".into(), sm.clone());
                }
            }
        }
    }
    json!({"ok": true, "assignment": row})
}

#[allow(clippy::too_many_arguments)]
pub fn adm_record_tool_occurrence(
    row: &Value,
    selected: &Value,
    binding_revision: i64,
    account_nonce: &str,
    granted_tools: &[String],
    active_tools: &[i64],
    limited: bool,
    terminal_tool_phases: &[String],
    retained: usize,
) -> Value {
    if acct_folded_tool_event(row, selected) {
        return json!({"ok": true, "row": row});
    }
    let profile = profile_for(row);
    let mut updated = row.clone();
    let mut attempts = updated
        .get("toolAttempts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let sel_root = selected.get("root_task_id");
    let sel_ord = selected.get("tool_ordinal");
    let sel_phase = selected.get("phase").and_then(Value::as_str).unwrap_or("");
    let existing_idx = attempts.iter().position(|item| {
        item.get("root_task_id") == sel_root && item.get("tool_ordinal") == sel_ord
    });
    if let Some(idx) = existing_idx {
        let old = &attempts[idx];
        let nonce_mismatch =
            old.get("account_nonce").and_then(Value::as_str) != Some(account_nonce);
        let field_mismatch = ["task_id", "tool_call_id", "tool_name"]
            .iter()
            .any(|k| old.get(*k) != selected.get(*k));
        if nonce_mismatch || field_mismatch {
            return json!({
                "ok": false,
                "errorKind": "aborted",
                "message": "Tool settlement belongs to another immutable account occurrence",
            });
        }
        let old_phase = old.get("phase").and_then(Value::as_str).unwrap_or("");
        let mutable_phase = old_phase == "intent" || UNKNOWN_TOOL_PHASES.contains(&old_phase);
        if !mutable_phase && old != selected {
            return json!({
                "ok": false,
                "errorKind": "aborted",
                "message": "Tool occurrence is already terminal",
            });
        }
        if let (Some(old_obj), Some(sel_obj)) =
            (attempts[idx].as_object_mut(), selected.as_object())
        {
            for (k, v) in sel_obj {
                old_obj.insert(k.clone(), v.clone());
            }
        }
    } else if sel_phase == "intent" {
        let revoked = row
            .get("grant")
            .and_then(|g| g.get("revoked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rev = row
            .get("grant")
            .and_then(|g| g.get("revision"))
            .and_then(Value::as_i64);
        if revoked || rev != Some(binding_revision) {
            let aid = row.get("id").and_then(Value::as_str).unwrap_or("");
            let cid = row
                .get("request")
                .and_then(|r| r.get("coordinatorId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            return json!({
                "ok": false,
                "errorKind": "revoked",
                "message": format!("Grant revoked (assignment {aid}, Coordinator conversation {cid})"),
            });
        }
        let tool_name = selected
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !granted_tools.iter().any(|g| g == tool_name) {
            return json!({
                "ok": false,
                "errorKind": "aborted",
                "message": format!("Tool {} is not in this Worker's grant", py_repr_str(tool_name)),
            });
        }
        if let Some(max_calls) = profile.get("maxToolCalls").and_then(Value::as_u64) {
            if attempts.len() >= max_calls as usize {
                return json!({
                    "ok": false,
                    "errorKind": "aborted",
                    "message": format!("Tool call limit reached: maxToolCalls={max_calls}"),
                });
            }
        }
        let mode = profile.get("mode").and_then(Value::as_str).unwrap_or("");
        let active_set: HashSet<i64> = active_tools.iter().copied().collect();
        let blocking = attempts.iter().find(|item| {
            if item.get("root_task_id") != sel_root {
                return true;
            }
            if item.get("phase").and_then(Value::as_str) == Some("intent") {
                let same_active = matches!(mode, "project" | "coordinator")
                    && item.get("account_nonce").and_then(Value::as_str) == Some(account_nonce)
                    && item
                        .get("tool_ordinal")
                        .and_then(Value::as_i64)
                        .is_some_and(|o| active_set.contains(&o));
                return !same_active;
            }
            false
        });
        if let Some(b) = blocking {
            return json!({
                "ok": false,
                "errorKind": "unconfirmed",
                "blocking": b,
            });
        }
        attempts.push(selected.clone());
    } else if sel_phase != "not_entered" {
        return json!({
            "ok": false,
            "errorKind": "aborted",
            "message": "Cannot settle an unrecorded tool occurrence",
        });
    }

    if let Some(obj) = updated.as_object_mut() {
        obj.insert("toolAttempts".into(), Value::Array(attempts));
    }
    if !limited {
        let term_set: HashSet<String> = terminal_tool_phases.iter().cloned().collect();
        let folded = acct_fold_settled_tools(&updated, &term_set, retained);
        if folded.get("changed").and_then(Value::as_bool) == Some(true) {
            if let Some(obj) = updated.as_object_mut() {
                if let Some(ta) = folded.get("toolAttempts") {
                    obj.insert("toolAttempts".into(), ta.clone());
                }
                if let Some(st) = folded.get("settledToolUsage") {
                    obj.insert("settledToolUsage".into(), st.clone());
                }
            }
        }
    }
    json!({"ok": true, "row": updated})
}

pub fn adm_unconfirmed_effect_message(
    row: &Value,
    turn_id: Option<&str>,
    repeatable_exempt: bool,
) -> String {
    let operation = acct_tool_operation_id(row);
    let target = match turn_id.filter(|s| !s.is_empty()) {
        Some(tid) => format!("operation_id={operation}, turn_id={tid}"),
        None => format!("operation_id={operation}"),
    };
    let tool_name = row.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let tool_ordinal = row.get("tool_ordinal").and_then(Value::as_i64).unwrap_or(0);
    let tool_call_id = row
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let phase = row.get("phase").and_then(Value::as_str).unwrap_or("");
    let tid_str = turn_id.filter(|s| !s.is_empty()).unwrap_or("unknown");
    let suffix = if repeatable_exempt {
        ". Read-only and idempotent calls are not fenced"
    } else {
        ""
    };
    format!(
        "Prior tool effect remains unconfirmed (not a call budget): {tool_name} #{tool_ordinal} {tool_call_id} phase={phase}; \
         its completion was never durably recorded, so further effects are refused. \
         operation_id={operation} turn_id={tid_str}. Verify what that call changed, then call \
         inspect_tool_effect({target}) to acknowledge its unknown outcome; continuing the Turn \
         also settles it{suffix}."
    )
}

pub fn adm_settle_interrupted_tools(
    row: &Value,
    work_id: &str,
    fold: bool,
    terminal_tool_phases: &[String],
    retained: usize,
) -> Value {
    let mut updated = row.clone();
    let mut settled = Vec::new();
    if let Some(attempts) = updated
        .get_mut("toolAttempts")
        .and_then(Value::as_array_mut)
    {
        for item in attempts.iter_mut() {
            if item.get("phase").and_then(Value::as_str) == Some("intent")
                && item.get("root_task_id").and_then(Value::as_str) == Some(work_id)
            {
                if let Some(obj) = item.as_object_mut() {
                    obj.insert(
                        "phase".into(),
                        Value::String(INTERRUPTED_TOOL_PHASE.to_owned()),
                    );
                }
                let op_id = acct_tool_operation_id(item);
                settled.push(json!({
                    "tool_name": item.get("tool_name").cloned().unwrap_or(Value::Null),
                    "tool_call_id": item.get("tool_call_id").cloned().unwrap_or(Value::Null),
                    "tool_ordinal": item.get("tool_ordinal").cloned().unwrap_or(Value::Null),
                    "operation_id": op_id,
                }));
            }
        }
    }
    if !settled.is_empty() && fold {
        let term_set: HashSet<String> = terminal_tool_phases.iter().cloned().collect();
        let folded = acct_fold_settled_tools(&updated, &term_set, retained);
        if folded.get("changed").and_then(Value::as_bool) == Some(true) {
            if let Some(obj) = updated.as_object_mut() {
                if let Some(ta) = folded.get("toolAttempts") {
                    obj.insert("toolAttempts".into(), ta.clone());
                }
                if let Some(st) = folded.get("settledToolUsage") {
                    obj.insert("settledToolUsage".into(), st.clone());
                }
            }
        }
    }
    json!({"row": updated, "settled": settled})
}

pub fn adm_acknowledge_tool_effect(row: &Value, operation_id: &str) -> Value {
    let mut updated = row.clone();
    if let Some(attempts) = updated
        .get_mut("toolAttempts")
        .and_then(Value::as_array_mut)
    {
        for item in attempts.iter_mut() {
            let phase = item.get("phase").and_then(Value::as_str).unwrap_or("");
            if (phase == "intent" || UNKNOWN_TOOL_PHASES.contains(&phase))
                && acct_tool_operation_id(item) == operation_id
            {
                if phase == "intent" {
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert(
                            "phase".into(),
                            Value::String(ACKNOWLEDGED_TOOL_PHASE.to_owned()),
                        );
                    }
                    return json!({"found": true, "mutated": true, "item": item.clone(), "row": updated});
                }
                return json!({"found": true, "mutated": false, "item": item.clone(), "row": updated});
            }
        }
    }
    json!({"found": false, "mutated": false, "item": Value::Null, "row": updated})
}

pub fn adm_continuation_watermarks(assigned: &Value) -> Value {
    let mut ordinal = 0i64;
    if let Some(arr) = assigned.get("modelAttempts").and_then(Value::as_array) {
        for r in arr {
            if let Some(v) = r.get("attempt_ordinal").and_then(Value::as_i64) {
                ordinal = ordinal.max(v);
            }
        }
    }
    if let Some(wm) = assigned
        .get("settledModelUsage")
        .and_then(|s| s.get("watermarks"))
        .and_then(Value::as_object)
    {
        for v in wm.values() {
            if let Some(n) = v.as_i64() {
                ordinal = ordinal.max(n);
            }
        }
    }
    let mut tool_ordinal = 0i64;
    if let Some(arr) = assigned.get("toolAttempts").and_then(Value::as_array) {
        for r in arr {
            if let Some(v) = r.get("tool_ordinal").and_then(Value::as_i64) {
                tool_ordinal = tool_ordinal.max(v);
            }
        }
    }
    if let Some(wm) = assigned
        .get("settledToolUsage")
        .and_then(|s| s.get("watermarks"))
        .and_then(Value::as_object)
    {
        for v in wm.values() {
            if let Some(n) = v.as_i64() {
                tool_ordinal = tool_ordinal.max(n);
            }
        }
    }
    json!({"ordinal": ordinal, "tool_ordinal": tool_ordinal})
}

fn value_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
    }
}

/// The immutable role and continuation-account plan of one bound dispatch task.
///
/// `bind_account` applies this plan and performs the storage effects; every
/// scalar decision (the frozen role, the follow-up/resume source, whether this
/// attempt continues a predecessor, the request-budget identity and the
/// predecessor's watermarks) is computed here from the accepted row.
pub fn adm_bind_account_plan(
    assigned: &Value,
    binding: &Value,
    config: &Value,
    follow_up_key: &str,
) -> ProjectResult<Value> {
    let Some(cfg) = config.as_object() else {
        return Err(ProjectError::value(
            "Malformed project dispatch authorization",
        ));
    };
    let resume_source = cfg.get("_resumeSource");
    let has_resume_source = resume_source.is_some_and(value_truthy);
    let follow_up = if has_resume_source {
        Value::Null
    } else {
        cfg.get(follow_up_key).cloned().unwrap_or(Value::Null)
    };
    let is_follow_up = !has_resume_source && value_truthy(&follow_up);
    let resume = if has_resume_source {
        resume_source.cloned().unwrap_or(Value::Null)
    } else if value_truthy(&follow_up) {
        follow_up
    } else {
        json!({})
    };
    let execution = assigned
        .get("execution")
        .filter(|value| !value.is_null())
        .unwrap_or(&Value::Null);
    let continued = resume.get("attemptId").is_some_and(value_truthy)
        && resume.get("attemptId") != execution.get("attemptId");
    let shared_id = assigned
        .pointer("/request/delegation/policy/requestBudgetId")
        .cloned()
        .unwrap_or(Value::Null);
    let limited = !adm_unbounded_dispatch(assigned);
    let profile = profile_for(assigned);
    let role = json!({
        "binding": binding,
        "coordinatorScope": scope_coordinator_grant_scope(assigned),
        "mode": profile.get("mode").cloned().unwrap_or(Value::Null),
    });
    let restore = if continued {
        let (tokens, _requests, complete) = acct_holder_consumption(assigned);
        let watermarks = adm_continuation_watermarks(assigned);
        json!({
            "tokens": tokens,
            "ordinal": watermarks.get("ordinal").cloned().unwrap_or(json!(0)),
            "tool_ordinal": watermarks.get("tool_ordinal").cloned().unwrap_or(json!(0)),
            "complete": complete,
        })
    } else {
        Value::Null
    };
    Ok(json!({
        "role": role,
        "resume": resume,
        "is_resume": value_truthy(&resume),
        "is_follow_up": is_follow_up,
        "continued": continued,
        "shared_id": shared_id,
        "limited": limited,
        "restore": restore,
    }))
}

// ═══════════════════════════════════════════════════════════════════
//  Repository (`repository`)
// ═══════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
pub fn repo_continuation_gap(
    previous: &Value,
    predecessor: &Value,
    successor: &Value,
    recipient: &str,
    turn_id: &str,
    attempt_id: &str,
    task_id: &str,
) -> String {
    let reread = " Read get_conversation_status and pin the Worker's latest settled Turn.";
    let prev_aid = previous
        .get("attemptId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prev_tid = previous.get("turnId").and_then(Value::as_str).unwrap_or("");
    let Some(pred) = predecessor.as_object() else {
        return format!("predecessor attempt {prev_aid} was not found.{reread}");
    };
    if pred.get("attemptId").and_then(Value::as_str) != Some(prev_aid) {
        return format!("predecessor attempt {prev_aid} was not found.{reread}");
    }
    if pred.get("turnId").and_then(Value::as_str) != Some(prev_tid)
        || pred.get("conversationId").and_then(Value::as_str) != Some(recipient)
    {
        let pt = pred
            .get("turnId")
            .map(py_repr_value)
            .unwrap_or_else(|| "None".into());
        let pc = pred
            .get("conversationId")
            .map(py_repr_value)
            .unwrap_or_else(|| "None".into());
        // Match Python f"{predecessor.get('turnId')}" -> raw string if str, else None
        let pt_disp = pred
            .get("turnId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or(pt);
        let pc_disp = pred
            .get("conversationId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or(pc);
        return format!(
            "predecessor attempt {prev_aid} belongs to Turn {pt_disp} of {pc_disp}, not to the association's Turn {prev_tid} of {recipient}.{reread}"
        );
    }
    let pred_status = pred.get("status").and_then(Value::as_str).unwrap_or("");
    if matches!(pred_status, "pending" | "running") {
        return format!(
            "predecessor attempt {prev_aid} is still {pred_status}; a continuation starts only from a settled attempt. Wait until it settles; send_project_message reaches a running Worker."
        );
    }
    let succ_ok = successor.as_object().is_some_and(|s| {
        s.get("attemptId").and_then(Value::as_str) == Some(attempt_id)
            && s.get("turnId").and_then(Value::as_str) == Some(turn_id)
            && s.get("conversationId").and_then(Value::as_str) == Some(recipient)
    });
    if !succ_ok {
        return format!(
            "successor attempt {attempt_id} is not an attempt of Turn {turn_id} in {recipient}.{reread}"
        );
    }
    let succ_task = successor.get("taskId");
    let start_claim = format!("@dispatching:{attempt_id}");
    let claimed = succ_task
        .and_then(Value::as_str)
        .is_some_and(|st| st == start_claim || st.starts_with(&format!("{start_claim}:")));
    let worker_bound =
        succ_task.and_then(Value::as_str) == Some(&format!("conversation-attempt:{attempt_id}"));
    let pred_task = pred.get("taskId");
    let allowed_task = succ_task == Some(&Value::String(String::new()))
        || succ_task == Some(&Value::String(task_id.to_owned()))
        || (pred_task.is_some() && succ_task == pred_task);
    if !allowed_task && !claimed && !worker_bound {
        let st_repr = succ_task
            .map(py_repr_value)
            .unwrap_or_else(|| "None".into());
        return format!(
            "successor attempt {attempt_id} is bound to task {st_repr}, not to this execution ({task_id}); only an unbound attempt, its own start claim or its own durable-worker binding continues it.{reread}"
        );
    }
    let prev_task_eff = previous
        .get("taskId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(task_id);
    if prev_task_eff != task_id {
        let pt_disp = previous
            .get("taskId")
            .and_then(Value::as_str)
            .unwrap_or("None");
        return format!(
            "the pinned association names task {pt_disp}, but the assignment continues task {task_id}.{reread}"
        );
    }
    String::new()
}

pub fn repo_batch_assignment_id(batch_id: &str, ordinal: usize) -> ProjectResult<String> {
    uuidv5_ns(batch_id, &format!("worker:{ordinal}"))
        .map_err(|_| ProjectError::ProjectDispatch("Invalid dispatch batch identity".into()))
}

pub fn repo_batch_requests_derive(request: &Value) -> ProjectResult<Vec<Value>> {
    let workers = request
        .get("workers")
        .and_then(Value::as_array)
        .ok_or_else(|| ProjectError::ProjectDispatch("Batch requires workers".into()))?;
    let coord_id = request
        .get("coordinatorId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut recipients = HashSet::new();
    for w in workers {
        let r = w.get("recipientId").and_then(Value::as_str).unwrap_or("");
        if !recipients.insert(r) || r == coord_id {
            return Err(ProjectError::ProjectDispatch(
                "Batch requires distinct non-coordinator recipients".into(),
            ));
        }
    }
    if request
        .get("authorizationSource")
        .and_then(|s| s.get("conversationId"))
        .and_then(Value::as_str)
        != Some(coord_id)
    {
        return Err(ProjectError::ProjectDispatch(
            "Authorization source must be in coordinator".into(),
        ));
    }
    let budget = request.get("budget").and_then(Value::as_object);
    if let Some(b) = budget {
        for cap in ["maxTokens", "maxModelRequests"] {
            if let Some(agg) = b.get(cap).and_then(Value::as_i64) {
                let mut sum = 0i64;
                for w in workers {
                    let Some(val) = w
                        .get("budget")
                        .and_then(|wb| wb.get(cap))
                        .and_then(Value::as_i64)
                    else {
                        return Err(ProjectError::ProjectDispatch(format!(
                            "Batch child budgets exceed aggregate {cap}"
                        )));
                    };
                    sum = sum.saturating_add(val);
                }
                if sum > agg {
                    return Err(ProjectError::ProjectDispatch(format!(
                        "Batch child budgets exceed aggregate {cap}"
                    )));
                }
            }
        }
        if let Some(agg_dl) = b.get("deadline").and_then(Value::as_f64) {
            for w in workers {
                let dl = w
                    .get("budget")
                    .and_then(|wb| wb.get("deadline"))
                    .and_then(Value::as_f64)
                    .unwrap_or(f64::INFINITY);
                if dl > agg_dl {
                    return Err(ProjectError::ProjectDispatch(
                        "Batch child deadline exceeds aggregate deadline".into(),
                    ));
                }
            }
        }
    }
    let objective = request
        .get("objective")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut children = Vec::with_capacity(workers.len());
    for w in workers {
        let mut child = Map::new();
        for k in ["projectPath", "coordinatorId", "authorizationSource"] {
            if let Some(v) = request.get(k) {
                child.insert(k.to_owned(), v.clone());
            }
        }
        if let Some(wo) = w.as_object() {
            for (k, v) in wo {
                child.insert(k.clone(), v.clone());
            }
        }
        let wbrief = w.get("brief").and_then(Value::as_str).unwrap_or("");
        child.insert(
            "brief".into(),
            Value::String(format!(
                "Original batch objective:\n{objective}\n\nWorker responsibility:\n{wbrief}"
            )),
        );
        children.push(Value::Object(child));
    }
    Ok(children)
}

pub fn repo_evidence_owner_matches(value: &Value, owner: i64) -> bool {
    let Some(obj) = value.as_object() else {
        return true;
    };
    for key in ["user_id", "owner_user_id"] {
        if let Some(v) = obj.get(key) {
            if v.is_boolean() {
                return false;
            }
            match v.as_i64() {
                Some(n) if n > 0 && n == owner => {}
                _ => return false,
            }
        }
    }
    true
}

pub fn repo_stop_key(owner: i64, conversation_id: &str) -> ProjectResult<String> {
    check_identifier(&Value::String(conversation_id.to_owned()))?;
    Ok(format!(
        "{owner}:{}",
        sha256_hex(conversation_id.as_bytes())
    ))
}

pub fn repo_command_identity(
    namespace: &str,
    repo_key: &str,
    command_id: &str,
) -> ProjectResult<String> {
    check_identifier(&Value::String(command_id.to_owned()))?;
    Ok(crate::dispatch_changes_budget::uuidv5_url(&format!(
        "{namespace}:{repo_key}:{command_id}"
    )))
}

pub fn repo_batch_identity(
    namespace: &str,
    repo_key: &str,
    command_id: &str,
) -> ProjectResult<String> {
    check_identifier(&Value::String(command_id.to_owned()))?;
    Ok(crate::dispatch_changes_budget::uuidv5_url(&format!(
        "{namespace}:batch:{repo_key}:{command_id}"
    )))
}

pub fn repo_admission_dict(owner: i64, project: &str, assignment: &Value) -> Value {
    let grant = assignment.get("grant").unwrap_or(&Value::Null);
    let req = assignment.get("request").unwrap_or(&Value::Null);
    json!({
        "version": 1,
        "owner": owner,
        "tenant": grant.get("tenant").cloned().unwrap_or(Value::Null),
        "projectPath": project,
        "assignmentId": assignment.get("id").cloned().unwrap_or(Value::Null),
        "revision": grant.get("revision").cloned().unwrap_or(Value::Null),
        "recipientId": req.get("recipientId").cloned().unwrap_or(Value::Null),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn repo_check_record_semantics(
    value: &Value,
    project: &str,
    owner: i64,
    binding: &Value,
    segmented: bool,
    assignments_limit: usize,
    batches_limit: usize,
    dep_graph_limit: usize,
) -> ProjectResult<()> {
    let Some(obj) = value.as_object() else {
        return Err(ProjectError::ProjectDispatch(
            "Invalid dispatch record binding/capacity".into(),
        ));
    };
    let Some(assignments) = obj.get("assignments").and_then(Value::as_array) else {
        return Err(ProjectError::ProjectDispatch(
            "Invalid dispatch record binding/capacity".into(),
        ));
    };
    if obj.get("binding") != Some(binding) || (!segmented && assignments.len() > assignments_limit)
    {
        return Err(ProjectError::ProjectDispatch(
            "Invalid dispatch record binding/capacity".into(),
        ));
    }

    let settlements = obj
        .get("coordinatorSettlements")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let budgets = obj
        .get("requestBudgets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut budget_ids = HashSet::new();
    for row in budgets {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        if !budget_ids.insert(id) {
            return Err(ProjectError::ProjectDispatch(
                "Duplicate original request budget".into(),
            ));
        }
        let acc_arr = row
            .get("accounts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut accounts: HashMap<&str, &Value> = HashMap::new();
        for a in acc_arr {
            let tid = a.get("taskId").and_then(Value::as_str).unwrap_or("");
            accounts.insert(tid, a);
        }
        let auth_conv = row
            .get("authorizationSource")
            .and_then(|s| s.get("conversationId"))
            .and_then(Value::as_str);
        let coord_id = row.get("coordinatorId").and_then(Value::as_str);
        if accounts.len() != acc_arr.len() || auth_conv != coord_id {
            return Err(ProjectError::ProjectDispatch(
                "Invalid original request account identity".into(),
            ));
        }
        let ma = row
            .get("modelAttempts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut seen_ev = HashSet::new();
        for ev in ma {
            let rt = ev.get("root_task_id").and_then(Value::as_str).unwrap_or("");
            let Some(acc) = accounts.get(rt) else {
                return Err(ProjectError::ProjectDispatch(
                    "Original request occurrence belongs to another account".into(),
                ));
            };
            if ev.get("account_nonce") != acc.get("nonce") {
                return Err(ProjectError::ProjectDispatch(
                    "Original request occurrence belongs to another account".into(),
                ));
            }
            let ord = ev
                .get("attempt_ordinal")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            if !seen_ev.insert((rt, ord)) {
                return Err(ProjectError::ProjectDispatch(
                    "Duplicate original request occurrence".into(),
                ));
            }
        }
    }

    let sources: HashSet<Option<&str>> = assignments
        .iter()
        .map(|row| {
            row.get("request")
                .and_then(|r| r.get("delegation"))
                .and_then(|d| d.get("attemptId"))
                .and_then(Value::as_str)
        })
        .collect();
    let mut seen_settle = HashSet::new();
    for s in settlements {
        let sid = s.get("sourceAttemptId").and_then(Value::as_str);
        if !seen_settle.insert(sid) || !sources.contains(&sid) {
            return Err(ProjectError::ProjectDispatch(
                "Coordinator settlement requires one exact retained request".into(),
            ));
        }
    }

    let mut seen_ids = HashSet::new();
    for assignment in assignments {
        let Some(a_obj) = assignment.as_object() else {
            return Err(ProjectError::ProjectDispatch(
                "Invalid dispatch assignment".into(),
            ));
        };
        let aid = check_identifier(a_obj.get("id").unwrap_or(&Value::Null))?;
        if !seen_ids.insert(aid) {
            return Err(ProjectError::ProjectDispatch(
                "Duplicate dispatch identity".into(),
            ));
        }
        let req = a_obj.get("request").unwrap_or(&Value::Null);
        let profile_opt = req.get("profile").filter(|p| !p.is_null());
        if let Some(p) = profile_opt {
            scope_validate_profile_rules(p)?;
        }
        let tools = a_obj
            .get("toolAttempts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let tool_limit = match profile_opt {
            Some(p) => p.get("maxToolCalls").and_then(Value::as_u64),
            None => Some(0),
        };
        if let Some(limit) = tool_limit {
            if tools.len() > limit as usize {
                return Err(ProjectError::ProjectDispatch(
                    "Dispatch tool-attempt capacity exceeded".into(),
                ));
            }
        }
        let mut seen_tools = HashSet::new();
        for item in tools {
            let rt = item
                .get("root_task_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ord = item
                .get("tool_ordinal")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            if !seen_tools.insert((rt, ord)) {
                return Err(ProjectError::ProjectDispatch(
                    "Duplicate dispatch tool occurrence".into(),
                ));
            }
        }

        let grant = a_obj.get("grant").and_then(Value::as_object);
        let grant_ok = grant.is_some_and(|g| {
            req.get("projectPath").and_then(Value::as_str) == Some(project)
                && g.get("owner").is_some_and(is_json_int)
                && g.get("owner").and_then(Value::as_i64) == Some(owner)
                && g.get("subject")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                && g.get("revoked").is_some_and(Value::is_boolean)
                && g.get("createdAt")
                    .and_then(|c| if c.is_boolean() { None } else { c.as_f64() })
                    .is_some_and(f64::is_finite)
                && a_obj.get("modelAttempts").is_some_and(Value::is_array)
                && a_obj.contains_key("execution")
                && a_obj.contains_key("review")
        });
        if !grant_ok {
            return Err(ProjectError::ProjectDispatch(
                "Invalid dispatch grant/assignment".into(),
            ));
        }
        let g = grant.expect("checked");
        check_positive_revision(g.get("revision").unwrap_or(&Value::Null))?;
        if let Some(br) = g.get("bindingRevision") {
            check_positive_revision(br)?;
        }
        let attempts = a_obj
            .get("modelAttempts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if let Some(ml) = req
            .get("budget")
            .and_then(|b| b.get("maxModelRequests"))
            .and_then(Value::as_u64)
        {
            if attempts.len() > ml as usize {
                return Err(ProjectError::ProjectDispatch(
                    "Dispatch model-attempt capacity exceeded".into(),
                ));
            }
        }
        let mut seen_occ = HashSet::new();
        for att in attempts {
            let rt = att
                .get("root_task_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ord = att
                .get("attempt_ordinal")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            if !seen_occ.insert((rt, ord)) {
                return Err(ProjectError::ProjectDispatch(
                    "Duplicate model occurrence".into(),
                ));
            }
        }

        if let Some(exec) = a_obj.get("execution").filter(|e| !e.is_null()) {
            let Some(eo) = exec.as_object() else {
                return Err(ProjectError::ProjectDispatch(
                    "Invalid dispatch execution association".into(),
                ));
            };
            if !eo.contains_key("turnId")
                || !eo.contains_key("attemptId")
                || eo
                    .keys()
                    .any(|k| !matches!(k.as_str(), "turnId" | "attemptId" | "taskId"))
            {
                return Err(ProjectError::ProjectDispatch(
                    "Invalid dispatch execution association".into(),
                ));
            }
            check_identifier(eo.get("turnId").unwrap_or(&Value::Null))?;
            check_identifier(eo.get("attemptId").unwrap_or(&Value::Null))?;
            if let Some(tid) = eo.get("taskId") {
                check_identifier(tid)?;
            }
        }

        if let Some(rev) = a_obj.get("review").filter(|r| !r.is_null()) {
            let Some(ro) = rev.as_object() else {
                return Err(ProjectError::ProjectDispatch(
                    "Invalid dispatch review".into(),
                ));
            };
            let dec_ok = matches!(
                ro.get("decision").and_then(Value::as_str),
                Some("accept" | "rework" | "reject")
            );
            let note_ok = ro
                .get("note")
                .and_then(Value::as_str)
                .is_some_and(|s| s.chars().count() <= 2048);
            if !dec_ok || !note_ok {
                return Err(ProjectError::ProjectDispatch(
                    "Invalid dispatch review".into(),
                ));
            }
            check_positive_revision(ro.get("resultRevision").unwrap_or(&Value::Null))?;
        }
    }

    repo_check_batches(value, project, segmented, batches_limit)?;

    let effective_limit = if segmented {
        assignments.len().max(dep_graph_limit)
    } else {
        dep_graph_limit
    };
    dep_check_graph(assignments, effective_limit, segmented)?;
    Ok(())
}

pub fn repo_check_batches(
    value: &Value,
    project: &str,
    segmented: bool,
    batches_limit: usize,
) -> ProjectResult<()> {
    let batches = value
        .get("batches")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !segmented && batches.len() > batches_limit {
        return Err(ProjectError::ProjectDispatch(
            "Dispatch batch capacity reached; no evidence evicted".into(),
        ));
    }
    let rows: HashMap<&str, &Value> = value
        .get("assignments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| Some((r.get("id")?.as_str()?, r)))
                .collect()
        })
        .unwrap_or_default();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut members: HashSet<String> = HashSet::new();
    for batch in batches {
        let bid = check_identifier(batch.get("id").unwrap_or(&Value::Null))?;
        if !seen.insert(bid) || rows.contains_key(bid) {
            return Err(ProjectError::ProjectDispatch(
                "Duplicate dispatch batch identity".into(),
            ));
        }
        let breq = batch.get("request").unwrap_or(&Value::Null);
        let workers_len = breq
            .get("workers")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let mut expected_ids = Vec::with_capacity(workers_len);
        for ord in 0..workers_len {
            expected_ids.push(repo_batch_assignment_id(bid, ord)?);
        }
        let children = repo_batch_requests_derive(breq)?;
        let actual_ids: Vec<String> = batch
            .get("assignmentIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if breq.get("projectPath").and_then(Value::as_str) != Some(project)
            || actual_ids != expected_ids
            || expected_ids.iter().any(|id| members.contains(id))
        {
            return Err(ProjectError::ProjectDispatch(
                "Batch member identities differ or are duplicated".into(),
            ));
        }
        for id in &expected_ids {
            members.insert(id.clone());
        }
        let mut authority: Option<Vec<Option<&Value>>> = None;
        for (id, child) in expected_ids.iter().zip(children.iter()) {
            let Some(row) = rows.get(id.as_str()) else {
                return Err(ProjectError::ProjectDispatch(
                    "Batch child request differs or is dangling".into(),
                ));
            };
            if row.get("request") != Some(child) {
                return Err(ProjectError::ProjectDispatch(
                    "Batch child request differs or is dangling".into(),
                ));
            }
            let grant = row.get("grant").unwrap_or(&Value::Null);
            check_positive_revision(grant.get("bindingRevision").unwrap_or(&Value::Null))?;
            if grant.get("lifecycleVersion") != Some(&json!(1)) {
                return Err(ProjectError::ProjectDispatch(
                    "Batch child lacks versioned authority".into(),
                ));
            }
            let current = vec![
                grant.get("subject"),
                grant.get("tenant"),
                grant.get("owner"),
                grant.get("bindingRevision"),
                grant.get("createdAt"),
                grant.get("lifecycleVersion"),
            ];
            if let Some(prev) = &authority {
                if prev != &current {
                    return Err(ProjectError::ProjectDispatch(
                        "Batch child granter/binding epoch differs".into(),
                    ));
                }
            }
            authority = Some(current);
        }
    }
    Ok(())
}

pub fn repo_check_update_immutability(original: &Value, value: &Value) -> ProjectResult<()> {
    let orig_batches = original
        .get("batches")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let new_batches = value
        .get("batches")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if new_batches.len() < orig_batches.len() || &new_batches[..orig_batches.len()] != orig_batches
    {
        return Err(ProjectError::ProjectDispatch(
            "Batch manifest is immutable".into(),
        ));
    }

    let orig_settle = original
        .get("coordinatorSettlements")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let new_settle = value
        .get("coordinatorSettlements")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if new_settle.len() < orig_settle.len() {
        return Err(ProjectError::ProjectDispatch(
            "Coordinator settlement is immutable".into(),
        ));
    }
    for (old, new) in orig_settle.iter().zip(new_settle.iter()) {
        if new != old {
            let allowed = old.as_object().is_some_and(|oo| {
                oo.get("stopReport").is_some_and(|sr| {
                    !sr.is_null() && sr != &Value::Bool(false) && sr != &json!("")
                }) && !oo.contains_key("reportTurnId")
            }) && new.as_object().is_some_and(|no| {
                if !no.contains_key("reportTurnId") {
                    return false;
                }
                let mut stripped = no.clone();
                stripped.remove("reportTurnId");
                &Value::Object(stripped) == old
            });
            if !allowed {
                return Err(ProjectError::ProjectDispatch(
                    "Coordinator settlement is immutable".into(),
                ));
            }
        }
    }

    let orig_budgets = original
        .get("requestBudgets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let new_budgets = value
        .get("requestBudgets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for old in orig_budgets {
        let Some(old_obj) = old.as_object() else {
            continue;
        };
        let old_id = old_obj.get("id");
        let Some(cur_obj) = new_budgets
            .iter()
            .find(|r| r.get("id") == old_id)
            .and_then(Value::as_object)
        else {
            return Err(ProjectError::ProjectDispatch(
                "Original request budget authority is immutable".into(),
            ));
        };
        for (k, v) in old_obj {
            if !matches!(
                k.as_str(),
                "accounts" | "modelAttempts" | "settledModelUsage" | "pendingDecision"
            ) && cur_obj.get(k) != Some(v)
            {
                return Err(ProjectError::ProjectDispatch(
                    "Original request budget authority is immutable".into(),
                ));
            }
        }
        let cur_accounts = cur_obj
            .get("accounts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if let Some(old_accounts) = old_obj.get("accounts").and_then(Value::as_array) {
            for acc in old_accounts {
                let Some(ao) = acc.as_object() else {
                    continue;
                };
                let tid = ao.get("taskId");
                let Some(actual) = cur_accounts
                    .iter()
                    .find(|r| r.get("taskId") == tid)
                    .and_then(Value::as_object)
                else {
                    return Err(ProjectError::ProjectDispatch(
                        "Original request account cannot be reset".into(),
                    ));
                };
                for (k, v) in ao {
                    if k != "toolCalls" && actual.get(k) != Some(v) {
                        return Err(ProjectError::ProjectDispatch(
                            "Original request account cannot be reset".into(),
                        ));
                    }
                }
                let old_tc = ao.get("toolCalls").and_then(Value::as_i64).unwrap_or(0);
                let new_tc = actual.get("toolCalls").and_then(Value::as_i64).unwrap_or(0);
                if new_tc < old_tc {
                    return Err(ProjectError::ProjectDispatch(
                        "Original request account cannot be reset".into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn repo_check_wake_predecessor(
    assignment: &Value,
    prior: &Value,
    turn_current_attempt: Option<&str>,
) -> ProjectResult<Option<String>> {
    let req = assignment.get("request").unwrap_or(&Value::Null);
    let Some(wake) = req.get("coordinatorWake").filter(|w| !w.is_null()) else {
        return Ok(None);
    };
    let pin = wake.get("predecessor").filter(|p| !p.is_null());
    if prior.is_null() {
        if let Some(cur) = turn_current_attempt.filter(|s| !s.is_empty()) {
            if Some(cur) != wake.get("previousAttemptId").and_then(Value::as_str) {
                return Err(ProjectError::ProjectDispatch(
                    "Coordinator wake source Attempt advanced".into(),
                ));
            }
        }
        return Ok(None);
    }
    let revoked = prior
        .get("grant")
        .and_then(|g| g.get("revoked"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pin_rev_mismatch = pin.is_some_and(|p| {
        prior.get("grant").and_then(|g| g.get("revision")) != p.get("grantRevision")
    });
    let prev_att_mismatch =
        prior.get("execution").and_then(|e| e.get("attemptId")) != wake.get("previousAttemptId");
    let coord_mismatch =
        prior.get("request").and_then(|r| r.get("coordinatorId")) != req.get("coordinatorId");
    let del_mismatch =
        prior.get("request").and_then(|r| r.get("delegation")) != req.get("delegation");
    if revoked || pin_rev_mismatch || prev_att_mismatch || coord_mismatch || del_mismatch {
        return Err(ProjectError::ProjectDispatch(
            "Coordinator wake predecessor was withdrawn or advanced".into(),
        ));
    }
    Ok(prior.get("id").and_then(Value::as_str).map(str::to_owned))
}

#[allow(clippy::too_many_arguments)]
pub fn repo_validate_publication_checks(
    row: &Value,
    binding_revision: i64,
    owner: i64,
    task_id: &str,
    workspace_task_id: &str,
    attempt: &Value,
    turn: &Value,
    model_ctx_rev: &Value,
    blocking_tool: Option<&Value>,
) -> Value {
    let req = row.get("request").unwrap_or(&Value::Null);
    let mode = req
        .get("profile")
        .and_then(|p| p.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let review = row.get("review").and_then(Value::as_object);
    let decision = review
        .and_then(|r| r.get("decision"))
        .and_then(Value::as_str);
    if matches!(decision, Some("reject" | "rework")) {
        let d = decision.unwrap();
        return json!({
            "ok": false,
            "errorKind": "publication_closed",
            "reason": format!("{d}ed"),
            "assignmentId": row.get("id").cloned().unwrap_or(Value::Null),
        });
    }
    let publication = row.get("publication").and_then(Value::as_object);
    let awaits_human = !matches!(mode, "files" | "project")
        || publication.is_none()
        || publication
            .and_then(|p| p.get("grantRevision"))
            .and_then(Value::as_i64)
            != Some(binding_revision)
        || review.is_none()
        || decision != Some("accept")
        || review.and_then(|r| r.get("resultRevision"))
            != publication.and_then(|p| p.get("resultRevision"));
    if awaits_human {
        return json!({
            "ok": false,
            "errorKind": "awaits_review",
            "message": "Project publication requires explicit human authorization",
        });
    }
    let pub_obj = publication.expect("checked");
    let rev_obj = review.expect("checked");
    if mode == "project" {
        let del_tid = req
            .get("delegation")
            .and_then(|d| d.get("taskId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if rev_obj.get("actor").and_then(Value::as_str) != Some("coordinator")
            || pub_obj.get("subject").and_then(Value::as_str)
                != Some(&format!("coordinator:{del_tid}"))
        {
            return json!({
                "ok": false,
                "errorKind": "awaits_review",
                "message": "Project worker publication requires its source Coordinator review",
            });
        }
    }
    if let Some(blocking) = row
        .get("modelAttempts")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|a| a.get("phase").and_then(Value::as_str) == Some("dispatch_intent"))
        })
    {
        let rt = blocking
            .get("root_task_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ord = blocking
            .get("attempt_ordinal")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let atid = blocking
            .get("attempt_task_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ph = blocking.get("phase").and_then(Value::as_str).unwrap_or("");
        return json!({
            "ok": false,
            "errorKind": "dispatch",
            "message": format!("In-flight paid execution cannot publish: model attempt {rt}#{ord} (task {atid}) phase={ph}"),
        });
    }
    if let Some(blocking) = blocking_tool.filter(|v| !v.is_null()) {
        let rt = blocking
            .get("root_task_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ord = blocking
            .get("tool_ordinal")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let tname = blocking
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tcid = blocking
            .get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ph = blocking.get("phase").and_then(Value::as_str).unwrap_or("");
        let op = acct_tool_operation_id(blocking);
        return json!({
            "ok": false,
            "errorKind": "dispatch",
            "message": format!(
                "Unconfirmed tool execution cannot publish: tool attempt {rt}#{ord} {tname} {tcid} phase={ph} \
                 operation_id={op}; the Worker settles it by verifying the effect and calling \
                 inspect_tool_effect, or by continuing its Turn"
            ),
        });
    }
    let Some(exec) = row.get("execution").and_then(Value::as_object) else {
        return json!({
            "ok": false,
            "errorKind": "dispatch",
            "message": "Publication has no execution association",
        });
    };
    let recipient = req.get("recipientId");
    let identity_ok = attempt.as_object().is_some_and(|ao| {
        ao.get("attemptId") == exec.get("attemptId")
            && ao.get("turnId") == exec.get("turnId")
            && ao.get("conversationId") == recipient
            && ao.get("status").and_then(Value::as_str) == Some("completed")
    }) && turn.as_object().is_some_and(|to| {
        to.get("turnId") == exec.get("turnId")
            && to.get("actor").and_then(Value::as_str) == Some("assistant")
            && to.get("conversationId") == recipient
            && to.get("projectionRevision").is_some_and(is_json_int)
    }) && workspace_task_id == task_id
        && repo_evidence_owner_matches(turn, owner)
        && repo_evidence_owner_matches(attempt, owner);
    if !identity_ok {
        return json!({
            "ok": false,
            "errorKind": "dispatch",
            "message": "Publication execution/result identity changed",
        });
    }
    if Some(model_ctx_rev) != pub_obj.get("resultRevision") {
        let accepted = pub_obj
            .get("resultRevision")
            .map(ToString::to_string)
            .unwrap_or_else(|| "None".into());
        let current = if model_ctx_rev.is_null() {
            "None".to_owned()
        } else {
            model_ctx_rev.to_string()
        };
        return json!({
            "ok": false,
            "errorKind": "result_changed",
            "message": format!("Publication result revision changed: accepted {accepted}, current {current}"),
        });
    }
    json!({"ok": true})
}

pub fn repo_record_review_apply(
    assignment: &Value,
    decision: &str,
    note: &str,
    result_revision: i64,
    expected_revision: i64,
) -> ProjectResult<Value> {
    if !matches!(decision, "accept" | "rework" | "reject") || note.chars().count() > 2048 {
        return Err(ProjectError::ProjectDispatch(
            "Invalid report review".into(),
        ));
    }
    let review = json!({
        "decision": decision,
        "note": note,
        "resultRevision": result_revision,
    });
    let mut updated = assignment.clone();
    if let Some(existing) = updated.get("review").filter(|r| !r.is_null()) {
        if existing != &review {
            return Err(ProjectError::ProjectDispatch(
                "Report review/result revision is immutable".into(),
            ));
        }
        return Ok(updated);
    }
    if updated
        .get("grant")
        .and_then(|g| g.get("revision"))
        .and_then(Value::as_i64)
        != Some(expected_revision)
    {
        return Err(ProjectError::ProjectDispatch(
            "Grant revision changed".into(),
        ));
    }
    if updated.get("execution").is_none_or(Value::is_null) {
        return Err(ProjectError::ProjectDispatch(
            "Review requires an execution association".into(),
        ));
    }
    if let Some(obj) = updated.as_object_mut() {
        obj.insert("review".into(), review);
    }
    Ok(updated)
}

pub fn repo_request_publication_apply(
    assignment: &Value,
    expected_revision: i64,
    result_revision: i64,
    expected_checkpoint_sha: &str,
    subject_id: &str,
    now: f64,
) -> ProjectResult<Value> {
    tofu_contracts::assignment_publication::authorize_file_publication(
        assignment,
        expected_revision,
        result_revision,
        expected_checkpoint_sha,
        subject_id,
        now,
    )
    .map_err(ProjectError::project_dispatch)
}

pub fn pd_sf_check_candidate_workspace(
    row: &Value,
    owner: i64,
    project: &str,
    task_id: &str,
    stored_root: &str,
) -> ProjectResult<()> {
    let Some(r) = row.as_object() else {
        return Err(ProjectError::permission(
            "Candidate workspace ownership changed",
        ));
    };
    if r.get("user_id").and_then(Value::as_i64) != Some(owner)
        || r.get("project_root").and_then(Value::as_str) != Some(project)
        || r.get("task_id").and_then(Value::as_str) != Some(task_id)
        || r.get("workspace_path").and_then(Value::as_str) != Some(stored_root)
        || r.get("state").and_then(Value::as_str) == Some("discarded")
    {
        return Err(ProjectError::permission(
            "Candidate workspace ownership changed",
        ));
    }
    Ok(())
}

pub fn pd_repo_check_conversation(
    metadata: &Value,
    normalized_project_path: &str,
    expected_project: &str,
    owner_matches: bool,
) -> ProjectResult<()> {
    let mobj = metadata.as_object();
    let settings = mobj
        .and_then(|m| m.get("settings"))
        .and_then(Value::as_object);
    let flag = |m: Option<&Map<String, Value>>, k: &str| {
        m.and_then(|o| o.get(k))
            .map(|v| match v {
                Value::Null => false,
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_i64() != Some(0),
                Value::String(s) => !s.is_empty(),
                _ => true,
            })
            .unwrap_or(false)
    };
    if settings.is_none()
        || normalized_project_path != expected_project
        || flag(settings, "archived")
        || flag(settings, "readOnly")
        || flag(mobj, "archived")
        || flag(mobj, "readOnly")
    {
        return Err(ProjectError::project_dispatch(
            "Conversation unavailable in owned project",
        ));
    }
    if !owner_matches {
        return Err(ProjectError::project_dispatch("Conversation owner changed"));
    }
    Ok(())
}

pub fn pd_repo_check_binding(
    binding: &Value,
    project: &str,
    coordinator_id: &str,
    expected_revision: Option<&Value>,
) -> ProjectResult<i64> {
    let Some(b) = binding.as_object() else {
        return Err(ProjectError::project_dispatch(
            "Current coordination binding epoch does not authorize dispatch",
        ));
    };
    let rev = b.get("revision").and_then(|v| {
        if v.is_i64() || v.is_u64() {
            v.as_i64()
        } else {
            None
        }
    });
    let exp_bad = match expected_revision {
        None | Some(Value::Null) => false,
        Some(ev) => !(ev.is_i64() || ev.is_u64()) || ev.as_i64() != rev,
    };
    if b.get("projectPath").and_then(Value::as_str) != Some(project)
        || b.get("conversationId").and_then(Value::as_str) != Some(coordinator_id)
        || b.get("availability").and_then(Value::as_str) != Some("available")
        || rev.map(|r| r < 1).unwrap_or(true)
        || exp_bad
    {
        return Err(ProjectError::project_dispatch(
            "Current coordination binding epoch does not authorize dispatch",
        ));
    }
    Ok(rev.unwrap())
}

pub fn pd_repo_check_live_request(
    request: &Value,
    project: &str,
    check_deadline: bool,
    now: f64,
) -> ProjectResult<()> {
    if request.get("projectPath").and_then(Value::as_str) != Some(project) {
        return Err(ProjectError::project_dispatch(
            "Dispatch project must match canonical project exactly",
        ));
    }
    let mode = request
        .get("profile")
        .and_then(|p| p.get("mode"))
        .and_then(Value::as_str);
    if request.get("coordinatorId") == request.get("recipientId") && mode != Some("coordinator") {
        return Err(ProjectError::project_dispatch(
            "Coordinator and recipient must be distinct",
        ));
    }
    if check_deadline {
        if let Some(deadline) = request
            .get("budget")
            .and_then(|b| b.get("deadline"))
            .and_then(Value::as_f64)
        {
            if deadline <= now {
                return Err(ProjectError::project_dispatch("Dispatch grant expired"));
            }
        }
    }
    Ok(())
}

pub fn pd_repo_check_source_turn(
    source: &Value,
    turn: &Value,
    owner_matches: bool,
    kind: &str,
) -> Value {
    let Some(tobj) = turn.as_object() else {
        return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source changed or is not human"});
    };
    if kind == "steered" {
        if tobj.get("conversationId") != source.get("conversationId")
            || tobj.get("turnId") != source.get("turnId")
            || tobj.get("actor").and_then(Value::as_str) != Some("assistant")
        {
            return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source changed or is not human"});
        }
        if !owner_matches {
            return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source owner changed"});
        }
        return json!({"ok": true});
    }
    let proj_rev_ok = tobj
        .get("projectionRevision")
        .map(|v| (v.is_i64() || v.is_u64()) && Some(v) == source.get("projectionRevision"))
        .unwrap_or(false);
    if tobj.get("conversationId") != source.get("conversationId")
        || tobj.get("turnId") != source.get("turnId")
        || !proj_rev_ok
    {
        return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source changed or is not human"});
    }
    if tobj.get("actor").and_then(Value::as_str) != Some("human") {
        return json!({"ok": false, "err_kind": "synthetic", "message": "Authorization source changed or is not human"});
    }
    if !owner_matches {
        return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source owner changed"});
    }
    json!({"ok": true})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_batch_assignment_id_uuidv5() {
        let id = repo_batch_assignment_id("6ba7b811-9dad-11d1-80b4-00c04fd430c8", 0).unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "5");
    }

    #[test]
    fn test_continuation_gap_clean() {
        let prev = json!({"attemptId": "a1", "turnId": "t1", "taskId": "w1"});
        let pred = json!({"attemptId": "a1", "turnId": "t1", "conversationId": "c1", "status": "completed", "taskId": "w1"});
        let succ = json!({"attemptId": "a2", "turnId": "t2", "conversationId": "c1", "taskId": "conversation-attempt:a2"});
        assert_eq!(
            repo_continuation_gap(&prev, &pred, &succ, "c1", "t2", "a2", "w1"),
            ""
        );
    }

    #[test]
    fn test_unconfirmed_effect_message() {
        let row = json!({
            "root_task_id": "w1",
            "tool_ordinal": 2,
            "tool_name": "write_file",
            "tool_call_id": "tc_1",
            "phase": "intent",
        });
        let msg = adm_unconfirmed_effect_message(&row, Some("turn-9"), true);
        assert!(msg.contains("write_file #2 tc_1 phase=intent"));
        assert!(msg.contains("turn_id=turn-9"));
        assert!(msg.contains("Read-only and idempotent calls are not fenced"));
    }

    #[test]
    fn test_bind_account_plan_resume_and_follow_up() {
        let assigned = json!({
            "request": {
                "profile": {"mode": "project"},
                "delegation": {"policy": {"requestBudgetId": "budget-1"}},
            },
            "execution": {"turnId": "t2", "attemptId": "a2"},
            "modelAttempts": [{"attempt_ordinal": 3}],
            "toolAttempts": [{"tool_ordinal": 4}],
        });
        let binding = json!({"assignmentId": "x"});
        let plan = adm_bind_account_plan(
            &assigned,
            &binding,
            &json!({"_resumeSource": {"turnId": "t1", "attemptId": "a1"}}),
            "_followUp",
        )
        .unwrap();
        assert_eq!(plan["is_resume"], true);
        assert_eq!(plan["continued"], true);
        assert_eq!(plan["is_follow_up"], false);
        assert_eq!(plan["shared_id"], "budget-1");
        assert_eq!(plan["limited"], false);
        assert_eq!(plan["role"]["mode"], "project");
        assert_eq!(plan["role"]["binding"], binding);
        assert_eq!(plan["restore"]["ordinal"], 3);
        assert_eq!(plan["restore"]["tool_ordinal"], 4);

        let follow = adm_bind_account_plan(
            &assigned,
            &binding,
            &json!({"_followUp": {"turnId": "t1", "attemptId": "a1"}}),
            "_followUp",
        )
        .unwrap();
        assert_eq!(follow["is_resume"], true);
        assert_eq!(follow["is_follow_up"], true);
        assert_eq!(follow["continued"], true);

        let plain = adm_bind_account_plan(&assigned, &binding, &json!({}), "_followUp").unwrap();
        assert_eq!(plain["is_resume"], false);
        assert_eq!(plain["continued"], false);
        assert_eq!(plain["restore"], Value::Null);
    }

    #[test]
    fn test_admission_model_and_turn_gates() {
        assert_eq!(
            adm_model_admitted_gate(&json!("m"), &json!("m"), "project"),
            "allow"
        );
        assert_eq!(
            adm_model_admitted_gate(&json!("other"), &json!("m"), "files"),
            "deny"
        );
        assert_eq!(
            adm_model_admitted_gate(&json!(""), &json!("m"), "project"),
            "deny"
        );
        assert_eq!(
            adm_model_admitted_gate(&json!("other"), &json!("m"), "project"),
            "defer"
        );
        let assignment = json!({
            "id": "x",
            "request": {"recipientId": "c1"},
            "execution": {"turnId": "t1", "attemptId": "a1"},
        });
        assert!(adm_turn_dispatch_matches(&assignment, "c1", &json!("t1")));
        assert!(!adm_turn_dispatch_matches(&assignment, "c2", &json!("t1")));
        assert!(!adm_turn_dispatch_matches(&assignment, "c1", &json!("t2")));
        assert!(!adm_turn_dispatch_matches(&Value::Null, "c1", &json!("t1")));
    }

    #[test]
    fn test_task_binding_account_fence() {
        let principal = json!({"kind": "system", "subject_id": "s"});
        let task_fields = json!({
            "id": "task-1",
            "_turnId": "t1",
            "_attemptId": "a1",
            "_principalContext": principal,
            "_attended": true,
            "convId": "c1",
            "_parentTaskId": null,
        });
        let binding = json!({"recipientId": "c1"});
        let assignment = json!({"execution": {"turnId": "t1", "attemptId": "a1"}});
        let denied = adm_validate_task_binding(
            &task_fields,
            &principal,
            true,
            &binding,
            &assignment,
            None,
            false,
            true,
            false,
            false,
        );
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["errorKind"], "aborted");
        assert!(denied["message"]
            .as_str()
            .unwrap()
            .contains("conserved execution account"));
        let allowed = adm_validate_task_binding(
            &task_fields,
            &principal,
            true,
            &binding,
            &assignment,
            None,
            false,
            true,
            true,
            true,
        );
        assert_eq!(allowed["ok"], true);
    }
}
