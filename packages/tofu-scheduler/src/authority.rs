//! Pure-Rust scheduler authority: canonical grant JSON encoding, grant
//! validation, row scope classification, creator attribution, idempotency
//! task-ID derivation, owner pause checks, and role control enforcement.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::contract::{
    RpcError, CREATOR_GRANT_KEY, CREATOR_ROLES, GRANT_VERSION, OWNER_PAUSE_KEY, PROJECT_WAKE_TYPE,
    ROLE_CREATE_TASK_TYPES, SCHEDULABLE_TASK_TYPES, SERVICE_TASK_TYPES,
};

/// One JSON value with Python's literal spelling already chosen.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonNode {
    Null,
    Bool(bool),
    Text(String),
    /// A number literal to emit verbatim (Python `int`/`float` spelling).
    Number(String),
    Array(Vec<JsonNode>),
    /// Entries already in Python `sort_keys` order.
    Object(Vec<(String, JsonNode)>),
}

/// `json.dumps(node, sort_keys=True, separators=(',', ':'), ensure_ascii=False)`.
pub fn encode(node: &JsonNode) -> String {
    let mut out = String::new();
    write(node, &mut out);
    out
}

/// Canonical JSON serialization of a `serde_json::Value` (sorted keys, compact
/// separators, raw Unicode).
pub fn encode_json_value(value: &Value) -> String {
    let node = value_to_node(value);
    encode(&node)
}

fn value_to_node(value: &Value) -> JsonNode {
    match value {
        Value::Null => JsonNode::Null,
        Value::Bool(b) => JsonNode::Bool(*b),
        Value::Number(n) => JsonNode::Number(n.to_string()),
        Value::String(s) => JsonNode::Text(s.clone()),
        Value::Array(items) => JsonNode::Array(items.iter().map(value_to_node).collect()),
        Value::Object(map) => {
            let mut entries: Vec<(String, JsonNode)> = map
                .iter()
                .map(|(k, v)| (k.clone(), value_to_node(v)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            JsonNode::Object(entries)
        }
    }
}

/// Parse a tagged JSON representation of `JsonNode` (used over JSONL RPC to
/// preserve exact Python numeric/NaN/Infinity/bigint literals and sorted keys).
pub fn parse_tagged_json_node(value: &Value) -> Result<JsonNode, RpcError> {
    let Some(obj) = value.as_object() else {
        return Ok(value_to_node(value));
    };
    let Some(tag) = obj.get("t").and_then(Value::as_str) else {
        return Ok(value_to_node(value));
    };
    match tag {
        "null" => Ok(JsonNode::Null),
        "bool" => Ok(JsonNode::Bool(
            obj.get("v").and_then(Value::as_bool).unwrap_or(false),
        )),
        "str" => Ok(JsonNode::Text(
            obj.get("v")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        )),
        "num" => Ok(JsonNode::Number(
            obj.get("v")
                .and_then(Value::as_str)
                .unwrap_or("0")
                .to_owned(),
        )),
        "arr" => {
            let items = obj
                .get("v")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value("invalid arr node"))?;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(parse_tagged_json_node(item)?);
            }
            Ok(JsonNode::Array(out))
        }
        "obj" => {
            let pairs = obj
                .get("v")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value("invalid obj node"))?;
            let mut out = Vec::with_capacity(pairs.len());
            for pair in pairs {
                let arr = pair
                    .as_array()
                    .filter(|a| a.len() == 2)
                    .ok_or_else(|| RpcError::value("invalid obj pair"))?;
                let key = arr[0]
                    .as_str()
                    .ok_or_else(|| RpcError::type_error("json object key must be string"))?
                    .to_owned();
                let val = parse_tagged_json_node(&arr[1])?;
                out.push((key, val));
            }
            Ok(JsonNode::Object(out))
        }
        _ => Ok(value_to_node(value)),
    }
}

fn write(node: &JsonNode, out: &mut String) {
    match node {
        JsonNode::Null => out.push_str("null"),
        JsonNode::Bool(true) => out.push_str("true"),
        JsonNode::Bool(false) => out.push_str("false"),
        JsonNode::Number(literal) => out.push_str(literal),
        JsonNode::Text(text) => write_text(text, out),
        JsonNode::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        JsonNode::Object(entries) => {
            out.push('{');
            for (index, (key, value)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_text(key, out);
                out.push(':');
                write(value, out);
            }
            out.push('}');
        }
    }
}

fn write_text(text: &str, out: &mut String) {
    out.push_str(&serde_json::to_string(text).expect("a str always serializes"));
}

pub fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn parse_tools_config(row: &Value) -> Option<Map<String, Value>> {
    let config = row.as_object()?.get("tools_config")?;
    match config {
        Value::String(s) => {
            let source = if s.is_empty() { "{}" } else { s.as_str() };
            serde_json::from_str::<Value>(source)
                .ok()
                .and_then(|v| v.as_object().cloned())
        }
        Value::Object(map) => Some(map.clone()),
        _ => None,
    }
}

fn version_matches(value: &Value, expected: i64) -> bool {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i == expected
            } else if let Some(f) = n.as_f64() {
                f == expected as f64
            } else {
                false
            }
        }
        // Python `True == 1` and `False == 0`
        Value::Bool(b) => i64::from(*b) == expected,
        _ => false,
    }
}

pub fn validate_grant_value(grant: &Value, grant_version: i64, creator_roles: &[&str]) -> bool {
    let Some(dict) = grant.as_object() else {
        return false;
    };
    let Some(creator) = dict.get("creator").and_then(Value::as_object) else {
        return false;
    };
    if !dict
        .get("version")
        .is_some_and(|v| version_matches(v, grant_version))
    {
        return false;
    }
    if dict.get("scope").and_then(Value::as_str) != Some("project") {
        return false;
    }
    let Some(role) = creator.get("role").and_then(Value::as_str) else {
        return false;
    };
    if !creator_roles.contains(&role) {
        return false;
    }
    for key in ["projectPath", "coordinatorId"] {
        if !dict
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return false;
        }
    }
    if !dict.get("reason").is_some_and(Value::is_string) {
        return false;
    }
    if role == "worker" && !creator.get("assignmentId").is_some_and(json_truthy) {
        return false;
    }
    true
}

/// Extract and validate a project grant from a scheduler task row.
pub fn read_grant_with_config(
    row: &Value,
    project_wake_type: &str,
    role_create_task_types: &[&str],
    creator_grant_key: &str,
    grant_version: i64,
    creator_roles: &[&str],
) -> Result<Option<Value>, RpcError> {
    let Some(obj) = row.as_object() else {
        return Err(RpcError::attribute("row object has no attribute 'get'"));
    };
    let task_type_val = obj.get("task_type").unwrap_or(&Value::Null);
    let grant = if task_type_val.as_str() == Some(project_wake_type) {
        let Some(cmd) = obj.get("command").and_then(Value::as_str) else {
            return Ok(None);
        };
        if cmd.is_empty() {
            return Ok(None);
        }
        match serde_json::from_str::<Value>(cmd) {
            Ok(v) => v,
            Err(_) => return Ok(None),
        }
    } else if task_type_val
        .as_str()
        .is_some_and(|t| role_create_task_types.contains(&t))
    {
        let Some(config) = parse_tools_config(row) else {
            return Ok(None);
        };
        let Some(val) = config.get(creator_grant_key) else {
            return Ok(None);
        };
        val.clone()
    } else {
        return Ok(None);
    };

    // Match Python membership error for unhashable creator.role (array/object)
    if let Some(role_val) = grant
        .as_object()
        .and_then(|g| g.get("creator"))
        .and_then(Value::as_object)
        .and_then(|c| c.get("role"))
    {
        if role_val.is_array() || role_val.is_object() {
            return Err(RpcError::type_error("unhashable type: 'list'"));
        }
    }

    if !validate_grant_value(&grant, grant_version, creator_roles) {
        return Ok(None);
    }
    Ok(Some(grant))
}

pub fn read_grant(row: &Value) -> Result<Option<Value>, RpcError> {
    read_grant_with_config(
        row,
        PROJECT_WAKE_TYPE,
        &ROLE_CREATE_TASK_TYPES,
        CREATOR_GRANT_KEY,
        GRANT_VERSION,
        &CREATOR_ROLES,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn row_scope_with_config(
    row: &Value,
    project_wake_type: &str,
    service_task_types: &[&str],
    schedulable_task_types: &[&str],
    role_create_task_types: &[&str],
    creator_grant_key: &str,
    grant_version: i64,
    creator_roles: &[&str],
) -> Result<&'static str, RpcError> {
    let Some(obj) = row.as_object() else {
        return Err(RpcError::attribute("row object has no attribute 'get'"));
    };
    let task_type_val = obj.get("task_type").unwrap_or(&Value::Null);
    if task_type_val.is_array() || task_type_val.is_object() {
        return Err(RpcError::type_error("unhashable type: 'list'"));
    }
    let Some(task_type) = task_type_val.as_str() else {
        return Ok("system");
    };
    if task_type == project_wake_type {
        return Ok("project");
    }
    if service_task_types.contains(&task_type) {
        return Ok("service");
    }
    if schedulable_task_types.contains(&task_type) {
        let grant = read_grant_with_config(
            row,
            project_wake_type,
            role_create_task_types,
            creator_grant_key,
            grant_version,
            creator_roles,
        )?;
        return Ok(if grant.is_some() { "project" } else { "owner" });
    }
    Ok("system")
}

pub fn row_scope(row: &Value) -> Result<&'static str, RpcError> {
    row_scope_with_config(
        row,
        PROJECT_WAKE_TYPE,
        &SERVICE_TASK_TYPES,
        &SCHEDULABLE_TASK_TYPES,
        &ROLE_CREATE_TASK_TYPES,
        CREATOR_GRANT_KEY,
        GRANT_VERSION,
        &CREATOR_ROLES,
    )
}

pub fn owner_paused_with_key(row: &Value, owner_pause_key: &str) -> Result<bool, RpcError> {
    if !row.is_object() {
        return Err(RpcError::attribute("row object has no attribute 'get'"));
    }
    let Some(config) = parse_tools_config(row) else {
        return Ok(false);
    };
    Ok(matches!(
        config.get(owner_pause_key),
        Some(Value::Bool(true))
    ))
}

pub fn owner_paused(row: &Value) -> Result<bool, RpcError> {
    owner_paused_with_key(row, OWNER_PAUSE_KEY)
}

pub fn attribution_with_config(
    row: &Value,
    project_wake_type: &str,
    role_create_task_types: &[&str],
    creator_grant_key: &str,
    grant_version: i64,
    creator_roles: &[&str],
) -> Result<Option<Value>, RpcError> {
    if row.is_null() {
        return Ok(None);
    }
    let Some(grant) = read_grant_with_config(
        row,
        project_wake_type,
        role_create_task_types,
        creator_grant_key,
        grant_version,
        creator_roles,
    )?
    else {
        return Ok(None);
    };
    let Some(dict) = grant.as_object() else {
        return Ok(None);
    };
    let Some(creator) = dict.get("creator").and_then(Value::as_object) else {
        return Ok(None);
    };
    let mut created_by = Map::new();
    for key in [
        "role",
        "conversationId",
        "turnId",
        "attemptId",
        "assignmentId",
        "requestAttemptId",
    ] {
        created_by.insert(
            key.to_owned(),
            creator.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    created_by.insert(
        "projectPath".to_owned(),
        dict.get("projectPath").cloned().unwrap_or(Value::Null),
    );
    created_by.insert(
        "leadConversationId".to_owned(),
        dict.get("coordinatorId").cloned().unwrap_or(Value::Null),
    );
    Ok(Some(json!({
        "created_by": Value::Object(created_by),
        "purpose": dict.get("reason").cloned().unwrap_or(Value::Null),
    })))
}

pub fn attribution(row: &Value) -> Result<Option<Value>, RpcError> {
    attribution_with_config(
        row,
        PROJECT_WAKE_TYPE,
        &ROLE_CREATE_TASK_TYPES,
        CREATOR_GRANT_KEY,
        GRANT_VERSION,
        &CREATOR_ROLES,
    )
}

pub fn creator_fields_with_config(
    row: Option<&Value>,
    project_wake_type: &str,
    role_create_task_types: &[&str],
    creator_grant_key: &str,
    grant_version: i64,
    creator_roles: &[&str],
) -> Result<Value, RpcError> {
    let Some(row) = row else {
        return Ok(json!({}));
    };
    if row.is_null() {
        return Ok(json!({}));
    }
    let Some(described) = attribution_with_config(
        row,
        project_wake_type,
        role_create_task_types,
        creator_grant_key,
        grant_version,
        creator_roles,
    )?
    else {
        return Ok(json!({}));
    };
    let Some(created_by) = described.get("created_by").and_then(Value::as_object) else {
        return Ok(json!({}));
    };
    let assignment = match created_by.get("assignmentId") {
        Some(v) if json_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    Ok(json!({
        "created_by_role": created_by.get("role").cloned().unwrap_or(Value::Null),
        "created_by_conversation": created_by.get("conversationId").cloned().unwrap_or(Value::Null),
        "created_by_assignment": assignment,
        "purpose": described.get("purpose").cloned().unwrap_or(Value::Null),
    }))
}

pub fn creator_fields(row: Option<&Value>) -> Result<Value, RpcError> {
    creator_fields_with_config(
        row,
        PROJECT_WAKE_TYPE,
        &ROLE_CREATE_TASK_TYPES,
        CREATOR_GRANT_KEY,
        GRANT_VERSION,
        &CREATOR_ROLES,
    )
}

pub fn creation_digest(owner: i64, creator_conversation_id: &str, idempotency_key: &str) -> String {
    let encoded = encode_json_value(&json!([owner, creator_conversation_id, idempotency_key]));
    let mut hasher = Sha256::new();
    hasher.update(encoded.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub fn project_wake_task_id(
    owner: i64,
    creator_conversation_id: &str,
    idempotency_key: &str,
) -> String {
    let digest = creation_digest(owner, creator_conversation_id, idempotency_key);
    format!("project-wake-{}", &digest[..24])
}

pub fn agent_task_id(owner: i64, creator_conversation_id: &str, idempotency_key: &str) -> String {
    let digest = creation_digest(owner, creator_conversation_id, idempotency_key);
    format!("agent-task-{}", &digest[..24])
}

#[derive(Clone, Debug)]
pub struct ActorSummary {
    pub role: String,
    pub conversation_id: String,
    pub task_id: String,
    pub turn_id: Option<String>,
    pub attempt_id: Option<String>,
    pub project_path: Option<String>,
    pub coordinator_id: Option<String>,
    pub binding_revision: Option<i64>,
    pub assignment_id: Option<String>,
    pub request_attempt_id: Option<String>,
}

pub fn project_grant(
    actor: &ActorSummary,
    reason: &str,
    workspace: Option<&str>,
) -> Result<Value, RpcError> {
    if !CREATOR_ROLES.contains(&actor.role.as_str()) {
        return Err(RpcError::refused(
            "scheduler_role_unsupported",
            "Only project roles create project tasks.",
        ));
    }
    let mut grant = Map::new();
    grant.insert("version".into(), json!(GRANT_VERSION));
    grant.insert("scope".into(), json!("project"));
    grant.insert("projectPath".into(), json!(actor.project_path));
    grant.insert("coordinatorId".into(), json!(actor.coordinator_id));
    grant.insert("bindingRevision".into(), json!(actor.binding_revision));
    grant.insert(
        "creator".into(),
        json!({
            "role": actor.role,
            "conversationId": actor.conversation_id,
            "taskId": actor.task_id,
            "turnId": actor.turn_id,
            "attemptId": actor.attempt_id,
            "assignmentId": actor.assignment_id,
            "requestAttemptId": actor.request_attempt_id,
        }),
    );
    grant.insert("reason".into(), json!(reason));
    if let Some(ws) = workspace {
        grant.insert("workspace".into(), json!(ws));
    }
    Ok(Value::Object(grant))
}

pub fn owner_row_remedy(role: &str) -> &'static str {
    match role {
        "worker" => {
            "Ask your Coordinator; only the owner, or the Global Router under the owner\u{2019}s delegation, controls it."
        }
        "coordinator" => {
            "Ask the owner, or the Global Router, which may pause or resume it under the owner\u{2019}s standing delegation."
        }
        "router" => {
            "Pause or resume it under the owner\u{2019}s delegation: pass owner_delegation (the reason and the owner trigger) and an idempotency_key."
        }
        _ => "Only the owner controls this task.",
    }
}

fn value_display(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

/// Enforce role control over a scheduler row.
///
/// `same_project` is pre-evaluated by the caller using the repo's canonical
/// `normalize_project_path` when `actor_role != "router"`, or fallback exact
/// comparison if not provided.
pub fn require_control(
    actor_role: &str,
    actor_project_path: Option<&str>,
    actor_assignment_id: Option<&str>,
    row: &Value,
    same_project_override: Option<bool>,
) -> Result<Value, RpcError> {
    let scope = row_scope(row)?;
    let row_id = value_display(row.get("id"));
    if scope != "project" {
        return Err(RpcError::refused(
            format!("scheduler_{scope}_scope"),
            format!(
                "Task {row_id} is a {scope} task; your grant does not cover it. {}",
                owner_row_remedy(actor_role)
            ),
        ));
    }
    let Some(grant) = read_grant(row)? else {
        return Err(RpcError::refused(
            "scheduler_grant_invalid",
            format!(
                "Task {row_id} carries no readable project grant. Only the owner can change or delete it, in the scheduler panel."
            ),
        ));
    };
    if actor_role != "router" {
        let grant_project = grant
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or("");
        let same = same_project_override.unwrap_or_else(|| {
            !grant_project.is_empty()
                && actor_project_path
                    .is_some_and(|p| p.trim_end_matches('/') == grant_project.trim_end_matches('/'))
        });
        if !same {
            return Err(RpcError::refused(
                "scheduler_out_of_project",
                format!(
                    "Task {row_id} belongs to another project ({grant_project}); only that project\u{2019}s Coordinator, the Global Router or the owner controls it."
                ),
            ));
        }
    }
    if actor_role == "worker" {
        let grant_assignment = grant
            .get("creator")
            .and_then(|c| c.get("assignmentId"))
            .and_then(Value::as_str);
        if grant_assignment != actor_assignment_id {
            return Err(RpcError::refused(
                "scheduler_out_of_grant",
                format!(
                    "Task {row_id} was created under another grant; a Worker controls only the wakes it created. Ask your Coordinator to change it."
                ),
            ));
        }
    }
    Ok(grant)
}

/// Evaluate live creator state from fetched assignment or binding record.
pub fn evaluate_creator_state(
    role: &str,
    record: &Value,
    creator_conversation_id: Option<&str>,
) -> Value {
    if role == "worker" {
        if record
            .get("grant")
            .and_then(|g| g.get("revoked"))
            .is_some_and(json_truthy)
        {
            return json!({"state": "ended", "reason": "grant_revoked"});
        }
        if let Some(decision) = record
            .get("review")
            .and_then(|r| r.get("decision"))
            .and_then(Value::as_str)
        {
            if matches!(decision, "accept" | "reject") {
                return json!({"state": "ended", "reason": format!("reviewed_{decision}")});
            }
        }
        return json!({"state": "active"});
    }
    let available = record.get("availability").and_then(Value::as_str) == Some("available");
    let conv_matches =
        record.get("conversationId").and_then(Value::as_str) == creator_conversation_id;
    if !available || !conv_matches {
        return json!({"state": "ended", "reason": "binding_changed"});
    }
    json!({"state": "active"})
}

/// Resolve actor role, project/coordinator fields, and refusals from live lookup facts.
pub fn resolve_actor(facts: &Value) -> Result<Value, RpcError> {
    let is_dispatch = facts.get("is_dispatch").is_some_and(json_truthy);
    if is_dispatch {
        if !facts.get("dispatch_valid").is_some_and(json_truthy) {
            return Err(RpcError::refused(
                "scheduler_grant_unavailable",
                "This task has no project dispatch grant to schedule under. Ask your Coordinator to schedule it.",
            ));
        }
        let mode = facts
            .get("dispatch_mode")
            .and_then(Value::as_str)
            .unwrap_or("");
        if mode == "project" {
            let req = facts.get("dispatch_request").unwrap_or(&Value::Null);
            let grant = facts.get("dispatch_grant").unwrap_or(&Value::Null);
            let binding = facts.get("dispatch_binding").unwrap_or(&Value::Null);
            let req_attempt = req
                .get("delegation")
                .and_then(|d| d.get("attemptId"))
                .cloned()
                .unwrap_or(Value::Null);
            return Ok(json!({
                "role": "worker",
                "project_path": req.get("projectPath").cloned().unwrap_or(Value::Null),
                "coordinator_id": req.get("coordinatorId").cloned().unwrap_or(Value::Null),
                "binding_revision": grant.get("bindingRevision").cloned().unwrap_or(Value::Null),
                "assignment_id": binding.get("assignmentId").cloned().unwrap_or(Value::Null),
                "code_execution": facts.get("dispatch_code_execution").is_some_and(json_truthy),
                "request_attempt_id": req_attempt,
                "override_conversation_id": Value::Null,
                "keep_scope": false,
                "keep_manual_detect": false,
            }));
        }
        if mode != "coordinator" {
            return Err(RpcError::refused(
                "scheduler_role_unsupported",
                format!(
                    "A {mode} assignment cannot use the scheduler. Ask your Coordinator to schedule it."
                ),
            ));
        }
    }
    let scope = facts.get("coordinator_scope").filter(|v| json_truthy(v));
    let Some(scope_obj) = scope.and_then(Value::as_object) else {
        return Ok(json!({
            "role": "owner",
            "project_path": Value::Null,
            "coordinator_id": Value::Null,
            "binding_revision": Value::Null,
            "assignment_id": Value::Null,
            "code_execution": false,
            "request_attempt_id": Value::Null,
            "override_conversation_id": Value::Null,
            "keep_scope": false,
            "keep_manual_detect": facts.get("manual_detect_valid").is_some_and(json_truthy),
        }));
    };
    if facts.get("is_watchdog").is_some_and(json_truthy) {
        return Err(RpcError::refused(
            "scheduler_role_unsupported",
            "The Watchdog arms its re-checks with watchdog_schedule_recheck.",
        ));
    }
    let role = if facts.get("is_router").is_some_and(json_truthy) {
        "router"
    } else {
        "coordinator"
    };
    let conv_id = scope_obj
        .get("conversation_id")
        .cloned()
        .unwrap_or(Value::Null);
    Ok(json!({
        "role": role,
        "project_path": scope_obj.get("project_path").cloned().unwrap_or(Value::Null),
        "coordinator_id": conv_id,
        "binding_revision": scope_obj.get("binding_revision").cloned().unwrap_or(Value::Null),
        "assignment_id": Value::Null,
        "code_execution": facts.get("coordinator_code_execution").is_some_and(json_truthy),
        "request_attempt_id": Value::Null,
        "override_conversation_id": conv_id,
        "keep_scope": true,
        "keep_manual_detect": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_grant(role: &str) -> Value {
        json!({
            "version": 1,
            "scope": "project",
            "projectPath": "/work/project",
            "coordinatorId": "coord-1",
            "bindingRevision": 1,
            "creator": {
                "role": role,
                "conversationId": "worker-conv",
                "taskId": "task-1",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "assignmentId": if role == "worker" { json!("assign-1") } else { Value::Null },
                "requestAttemptId": Value::Null,
            },
            "reason": "Check build"
        })
    }

    #[test]
    fn compact_nodes_use_python_separators() {
        let node = JsonNode::Object(vec![
            (
                "a".to_owned(),
                JsonNode::Array(vec![
                    JsonNode::Number("1e+16".to_owned()),
                    JsonNode::Bool(true),
                    JsonNode::Null,
                ]),
            ),
            ("b".to_owned(), JsonNode::Text("中".to_owned())),
        ]);
        assert_eq!(encode(&node), "{\"a\":[1e+16,true,null],\"b\":\"中\"}");
    }

    #[test]
    fn text_escapes_match_python_ensure_ascii_false() {
        let node = JsonNode::Text("é\u{1f}\u{7f}\"\\\n".to_owned());
        assert_eq!(encode(&node), "\"é\\u001f\u{7f}\\\"\\\\\\n\"");
    }

    #[test]
    fn numbers_keep_their_python_literal() {
        let node = JsonNode::Array(vec![
            JsonNode::Number("-0.0".to_owned()),
            JsonNode::Number("NaN".to_owned()),
            JsonNode::Number("Infinity".to_owned()),
            JsonNode::Number("1208925819614629174706176".to_owned()),
        ]);
        assert_eq!(
            encode(&node),
            "[-0.0,NaN,Infinity,1208925819614629174706176]"
        );
    }

    #[test]
    fn empty_containers_stay_compact() {
        assert_eq!(encode(&JsonNode::Array(Vec::new())), "[]");
        assert_eq!(encode(&JsonNode::Object(Vec::new())), "{}");
    }

    #[test]
    fn scope_grant_and_control_enforce_project_boundaries() {
        let grant = sample_grant("worker");
        let row = json!({
            "id": "wake-1",
            "task_type": "project_wake",
            "command": encode_json_value(&grant),
        });
        assert_eq!(row_scope(&row).unwrap(), "project");
        assert_eq!(read_grant(&row).unwrap(), Some(grant.clone()));
        assert_eq!(
            require_control(
                "worker",
                Some("/work/project"),
                Some("assign-1"),
                &row,
                Some(true)
            )
            .unwrap(),
            grant
        );
        let err = require_control(
            "worker",
            Some("/work/project"),
            Some("other"),
            &row,
            Some(true),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "SchedulerRefused");
        assert_eq!(err.code.as_deref(), Some("scheduler_out_of_grant"));
        let err = require_control("coordinator", Some("/work/other"), None, &row, Some(false))
            .unwrap_err();
        assert_eq!(err.error_type, "SchedulerRefused");
        assert_eq!(err.code.as_deref(), Some("scheduler_out_of_project"));
        assert_eq!(
            require_control("router", Some("/router"), None, &row, Some(false)).unwrap(),
            grant
        );
    }

    #[test]
    fn task_ids_are_deterministic_sha256_prefixes() {
        let wake_id = project_wake_task_id(7, "conv-a", "k1");
        let agent_id = agent_task_id(7, "conv-a", "k1");
        assert!(wake_id.starts_with("project-wake-"));
        assert!(agent_id.starts_with("agent-task-"));
        assert_eq!(wake_id.len(), "project-wake-".len() + 24);
        assert_eq!(
            &wake_id["project-wake-".len()..],
            &agent_id["agent-task-".len()..]
        );
    }

    #[test]
    fn owner_paused_requires_exact_boolean_true() {
        assert!(owner_paused(&json!({"tools_config": {"ownerPaused": true}})).unwrap());
        assert!(!owner_paused(&json!({"tools_config": {"ownerPaused": 1}})).unwrap());
        assert!(!owner_paused(&json!({"tools_config": {"ownerPaused": "true"}})).unwrap());
    }
}
