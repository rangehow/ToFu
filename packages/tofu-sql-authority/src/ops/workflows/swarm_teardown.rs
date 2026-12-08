//! `operations_pkg/_swarm_teardown.py`: SQL exact-run teardown, lifecycle
//! receipts, and shared mailbox/archive fences.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::swarm::{
    marked_state, session_delete_rows, SWARM_MARKER_COLUMNS, SWARM_MARKER_JOIN, SWARM_SESSION_WRITABLE_STATUSES,
};
use super::{json_text, protocol, py_strip};
use crate::codec::{self, py_eq};
use crate::error::{fail, OpResult};
use crate::json::{self, truthy};
use crate::ops::core::records::{
    record_get_owned, record_put_owned, SWARM_MAILBOX_NAMESPACE, SWARM_RUN_RESULT_NAMESPACE,
};
use crate::params;
use crate::payload::{char_len, integer, required_text, required_text_512, Payload};
use crate::session::{Row, Session};

pub(super) const SWARM_MAILBOX_DISPOSITION_FIELD: &str = "runDisposition";
pub(super) const SWARM_RUN_RESULT_FORMAT: &str = "tofu.swarm-run-result/v1";

const SWARM_RUN_RESULT_FIELDS: [&str; 12] = [
    "status",
    "final_answer",
    "error_message",
    "contract_error",
    "recovery_reason",
    "elapsed_seconds",
    "rounds_used",
    "tool_calls_made",
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "cost_usd",
];

const BINDING_FIELDS: [(&str, &str); 6] = [
    ("swarm_key", "swarmKey"),
    ("run_id", "swarmRunId"),
    ("owner_id", "owner"),
    ("tenant_id", "tenant"),
    ("conversation_id", "conversationId"),
    ("project_path", "projectPath"),
];

pub(super) fn disposition_priority(disposition: &str) -> Option<i64> {
    match disposition {
        "ordinary_retirement" => Some(0),
        "stop" | "replacement" => Some(1),
        _ => None,
    }
}

/// `lib/conversations/project_identity.py::normalize_project_path`.
pub(super) fn normalize_project_path(project_path: &str) -> &str {
    project_path.trim_end_matches(['/', '\\'])
}

/// Parse `lib/identity.py::require_user_id` into `Ok(Some(i64))` if positive and
/// fits i64, `Ok(None)` if positive integer string/u64 exceeds i64::MAX, or
/// `Err(())` if invalid.
pub(super) fn parse_require_user_id(value: Option<&Value>) -> Result<Option<i64>, ()> {
    match value {
        Some(Value::Number(number)) => {
            if let Some(i) = number.as_i64() {
                if i > 0 {
                    Ok(Some(i))
                } else {
                    Err(())
                }
            } else if number.as_u64().is_some() {
                Ok(None)
            } else {
                Err(())
            }
        }
        Some(Value::String(text)) => {
            let text = py_strip(text);
            let (negative, digits) = match text.as_bytes().first() {
                Some(b'-') => (true, &text[1..]),
                Some(b'+') => (false, &text[1..]),
                _ => (false, text),
            };
            let valid = !digits.is_empty()
                && !digits.starts_with('_')
                && !digits.ends_with('_')
                && !digits.contains("__")
                && digits.chars().all(|c| c.is_ascii_digit() || c == '_');
            if !valid || negative || !digits.chars().any(|c| c.is_ascii_digit() && c != '0') {
                return Err(());
            }
            let cleaned: String = digits.chars().filter(|&c| c != '_').collect();
            match cleaned.parse::<i64>() {
                Ok(i) if i > 0 => Ok(Some(i)),
                _ => Ok(None),
            }
        }
        _ => Err(()),
    }
}

/// Python `json.dumps(s, ensure_ascii=True)` for one string.
fn py_json_escape_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if c.is_ascii() => out.push(c),
            c if (c as u32) <= 0xFFFF => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => {
                use std::fmt::Write;
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// `lib/swarm/persistence_contract.py::swarm_mailbox_key`.
pub(super) fn swarm_mailbox_key(owner: i64, tenant: &str, conversation: &str, run: &str, agent: &str) -> String {
    let mut encoded = String::new();
    encoded.push('[');
    encoded.push_str(&owner.to_string());
    for part in [tenant, conversation, run, agent] {
        encoded.push(',');
        py_json_escape_str(part, &mut encoded);
    }
    encoded.push(']');
    hex::encode(Sha256::digest(encoded.as_bytes()))
}

/// `lib/swarm/persistence_contract.py::swarm_run_result_key`.
pub(super) fn swarm_run_result_key(owner: i64, run: &str, agent: &str) -> String {
    let run_hex = hex::encode(Sha256::digest(run.as_bytes()));
    let agent_hex = hex::encode(Sha256::digest(agent.as_bytes()));
    format!("{owner}:{run_hex}:{agent_hex}")
}

/// `lib/swarm/persistence_contract.py::swarm_archive_result`.
fn swarm_archive_result(result: &Map<String, Value>, rounds_used: Option<i64>) -> Value {
    let mut value = Map::new();
    for name in SWARM_RUN_RESULT_FIELDS {
        if let Some(item) = result.get(name) {
            value.insert(name.into(), item.clone());
        }
    }
    if let Some(rounds) = rounds_used {
        if rounds != 0 || value.contains_key("rounds_used") {
            value.insert("rounds_used".into(), Value::from(rounds));
        }
    }
    Value::Object(value)
}

pub(super) fn run_digest(run: &str) -> Vec<u8> {
    Sha256::digest(run.as_bytes()).to_vec()
}

pub(super) fn lock_run(session: &Session<'_>, run: &str) {
    session.lock_key("swarm.run", &hex::encode(run_digest(run)));
}

#[derive(Clone, Debug)]
pub(super) struct SwarmIdentity {
    pub swarm_key: String,
    pub run_id: String,
    pub owner_id: i64,
    pub tenant_id: String,
    pub conversation_id: String,
    pub project_path: String,
}

impl SwarmIdentity {
    pub fn to_value(&self) -> Value {
        json!({
            "swarm_key": self.swarm_key,
            "run_id": self.run_id,
            "owner_id": self.owner_id,
            "tenant_id": self.tenant_id,
            "conversation_id": self.conversation_id,
            "project_path": self.project_path,
        })
    }

    pub fn field(&self, name: &str) -> Value {
        match name {
            "swarm_key" => Value::String(self.swarm_key.clone()),
            "run_id" => Value::String(self.run_id.clone()),
            "owner_id" => Value::from(self.owner_id),
            "tenant_id" => Value::String(self.tenant_id.clone()),
            "conversation_id" => Value::String(self.conversation_id.clone()),
            "project_path" => Value::String(self.project_path.clone()),
            _ => Value::Null,
        }
    }
}

fn run_address(payload: &Payload) -> OpResult<(i64, String)> {
    let raw_owner = payload.get("owner_id");
    let owner = match parse_require_user_id(raw_owner) {
        Ok(Some(owner)) => owner,
        _ => return protocol("Invalid swarm owner"),
    };
    if raw_owner.and_then(json::as_strict_int) != Some(owner) {
        return protocol("Invalid swarm owner");
    }
    let run = required_text(payload, "run_id", 4096)?;
    if run.contains('\0') {
        return protocol("Invalid swarm run");
    }
    Ok((owner, run))
}

pub(super) fn parse_identity(payload: &Payload) -> OpResult<SwarmIdentity> {
    let (owner_id, run_id) = run_address(payload)?;
    let swarm_key = required_text(payload, "swarm_key", 512)?;
    if swarm_key.contains('\0') {
        return protocol("Invalid swarm key or run");
    }
    let mut fields = [String::new(), String::new(), String::new()];
    for (slot, (name, limit)) in
        [("tenant_id", 256usize), ("conversation_id", 4096), ("project_path", 4096)].into_iter().enumerate()
    {
        match payload.get(name) {
            Some(Value::String(text)) if char_len(text) <= limit && !text.contains('\0') => {
                fields[slot] = text.clone();
            }
            _ => return protocol(&format!("Invalid swarm {name}")),
        }
    }
    let [tenant_id, conversation_id, project_path] = fields;
    if project_path != normalize_project_path(&project_path) {
        return protocol("Expected canonical swarm project path");
    }
    Ok(SwarmIdentity { swarm_key, run_id, owner_id, tenant_id, conversation_id, project_path })
}

pub(super) fn session_header(session: &Session<'_>, key: &str) -> OpResult<Option<Row>> {
    session.lock_key("swarm.session", key);
    session.fetch_one(
        "SELECT conv_id, task_id, config_json, specs_json, status, updated_at FROM swarm_sessions WHERE swarm_key = ?",
        &params![key],
    )
}

pub(super) fn session_identity(key: &str, run: &str, conversation: &str, config: &Value) -> OpResult<SwarmIdentity> {
    let Value::Object(config_map) = config else {
        return fail("database_integrity", "Invalid swarm session config");
    };
    let empty = Map::new();
    let parent = match config_map.get("parent_cfg") {
        None => &empty,
        Some(value) if !truthy(value) => &empty,
        Some(Value::Object(map)) => map,
        Some(_) => return fail("database_integrity", "Invalid swarm parent config"),
    };
    let owner = match parse_require_user_id(config_map.get("user_id")) {
        Ok(Some(owner)) => Value::from(owner),
        Ok(None) => return protocol("Invalid swarm owner"),
        Err(()) => return protocol("Invalid swarm session owner"),
    };
    let project_val = parent
        .get("canonicalProjectPath")
        .filter(|v| truthy(v))
        .or_else(|| parent.get("projectPath").filter(|v| truthy(v)))
        .or_else(|| config_map.get("project_path").filter(|v| truthy(v)));
    let project = match project_val {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return protocol("Invalid swarm project path"),
    };
    let tenant = match parent.get("_tenant_id") {
        None | Some(Value::Null) => Value::String(String::new()),
        Some(other) => other.clone(),
    };
    let mut payload = Map::new();
    payload.insert("swarm_key".into(), Value::String(key.to_owned()));
    payload.insert("run_id".into(), Value::String(run.to_owned()));
    payload.insert("conversation_id".into(), Value::String(conversation.to_owned()));
    payload.insert("owner_id".into(), owner);
    payload.insert("tenant_id".into(), tenant);
    payload.insert("project_path".into(), Value::String(normalize_project_path(project).to_owned()));
    parse_identity(&payload)
}

pub(super) fn matches_header(header: Option<&Row>, identity: &SwarmIdentity) -> OpResult<bool> {
    let Some(header) = header else { return Ok(false) };
    let task_id = header.get("task_id").as_str().unwrap_or("");
    let conv_id = header.text("conv_id");
    let status = header.get("status").as_str().unwrap_or("");
    if task_id != identity.run_id
        || conv_id != identity.conversation_id
        || !SWARM_SESSION_WRITABLE_STATUSES.contains(&status)
    {
        return Ok(false);
    }
    let config = codec::load(header.get("config_json"))?;
    match session_identity(&identity.swarm_key, task_id, &conv_id, &config) {
        Ok(found) => Ok(py_eq(&found.to_value(), &identity.to_value())),
        Err(crate::error::Failure::Storage(err)) if err.code == "database_protocol_error" => Ok(false),
        Err(err) => Err(err),
    }
}

pub(super) fn lifecycle_row(
    session: &Session<'_>,
    run: &str,
    owner: Option<i64>,
) -> OpResult<Option<Map<String, Value>>> {
    let row = match owner {
        Some(owner) => session.fetch_one(
            "SELECT receipt_json FROM swarm_run_lifecycle WHERE run_identity = ? AND owner_id = ?",
            &params![run_digest(run), owner],
        )?,
        None => session.fetch_one(
            "SELECT receipt_json FROM swarm_run_lifecycle WHERE run_identity = ?",
            &params![run_digest(run)],
        )?,
    };
    match row {
        None => Ok(None),
        Some(row) => match codec::load(row.get("receipt_json"))? {
            Value::Object(map) => Ok(Some(map)),
            Value::Null => Ok(None),
            _ => fail("database_integrity", "Invalid swarm lifecycle receipt"),
        },
    }
}

/// `swarm.session.lifecycle.get` (`_swarm_teardown.py::read_lifecycle`).
pub(super) fn read_lifecycle(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if payload.len() == 2 && payload.contains_key("owner_id") && payload.contains_key("run_id") {
        let (owner, run) = run_address(payload)?;
        let receipt = lifecycle_row(session, &run, Some(owner))?;
        if let Some(receipt) = receipt {
            if receipt.get("disposition").and_then(Value::as_str) == Some("stop") {
                if let Some(Value::Object(id)) = receipt.get("identity") {
                    if py_eq(id.get("owner_id").unwrap_or(&Value::Null), &Value::from(owner))
                        && id.get("run_id").and_then(Value::as_str) == Some(run.as_str())
                    {
                        return Ok(json!({"disposition": "stop"}));
                    }
                }
            }
        }
        return Ok(Value::Null);
    }
    let identity = parse_identity(payload)?;
    let receipt = lifecycle_row(session, &identity.run_id, Some(identity.owner_id))?;
    match receipt {
        Some(receipt) if py_eq(receipt.get("identity").unwrap_or(&Value::Null), &identity.to_value()) => {
            Ok(Value::Object(receipt))
        }
        _ => Ok(Value::Null),
    }
}

pub(super) fn key_has_lifecycle(session: &Session<'_>, key: &str) -> OpResult<bool> {
    Ok(session
        .fetch_one("SELECT 1 AS present FROM swarm_run_lifecycle WHERE swarm_key = ? LIMIT 1", &params![key])?
        .is_some())
}

pub(super) fn parent_identity(config: &Value) -> OpResult<Map<String, Value>> {
    let empty = Map::new();
    let config_map = config.as_object().unwrap_or(&empty);
    let parent = match config_map.get("parent_cfg") {
        None => &empty,
        Some(value) if !truthy(value) => &empty,
        Some(Value::Object(map)) => map,
        Some(_) => return fail("database_integrity", "Invalid swarm parent config"),
    };
    let mut fields = Map::new();
    for (name, key) in
        [("turn_id", "_swarmParentTurnId"), ("task_id", "_swarmParentTaskId"), ("attempt_id", "_swarmParentAttemptId")]
    {
        let value = match parent.get(key) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) if char_len(s) <= 4096 && !s.contains('\0') => s.clone(),
            Some(_) => return protocol("Invalid swarm parent identity"),
        };
        fields.insert(name.into(), Value::String(value));
    }
    Ok(fields)
}

/// `validate_roster(roster)`: preserves insertion order of unique agent IDs.
pub(super) fn validate_roster(roster: Option<&Value>) -> OpResult<Vec<(String, Value)>> {
    let Some(Value::Array(items)) = roster else {
        return protocol("Invalid swarm roster");
    };
    let mut by_id: Vec<(String, Value)> = Vec::with_capacity(items.len());
    for spec in items {
        let Value::Object(spec_map) = spec else {
            return protocol("Invalid swarm roster agent");
        };
        let agent = required_text(spec_map, "id", 512)?;
        if agent.contains('\0') || by_id.iter().any(|(existing, _)| existing == &agent) {
            return protocol("Invalid swarm roster agent");
        }
        by_id.push((agent, spec.clone()));
    }
    Ok(by_id)
}

pub(super) fn reserve_lifecycle(
    session: &Session<'_>,
    identity: &SwarmIdentity,
    config: &Value,
    roster: &Value,
) -> OpResult<Map<String, Value>> {
    validate_roster(Some(roster))?;
    let mut receipt = Map::new();
    receipt.insert("identity".into(), identity.to_value());
    receipt.insert("parent".into(), Value::Object(parent_identity(config)?));
    receipt.insert("roster".into(), roster.clone());
    receipt.insert("disposition".into(), Value::Null);
    let receipt_text = json_text(&Value::Object(receipt.clone()))?;
    let count = session.execute(
        "INSERT INTO swarm_run_lifecycle(run_identity, swarm_key, owner_id, receipt_json) \
         VALUES (?, ?, ?, ?) ON CONFLICT(run_identity) DO NOTHING",
        &params![run_digest(&identity.run_id), identity.swarm_key.as_str(), identity.owner_id, receipt_text],
    )?;
    if count == 0 {
        return fail("database_conflict", "Swarm launch identity already consumed");
    }
    Ok(receipt)
}

pub(super) fn update_lifecycle(session: &Session<'_>, receipt: &Map<String, Value>) -> OpResult<()> {
    let run_id = receipt
        .get("identity")
        .and_then(Value::as_object)
        .and_then(|id| id.get("run_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let receipt_text = json_text(&Value::Object(receipt.clone()))?;
    session.execute(
        "UPDATE swarm_run_lifecycle SET receipt_json = ? WHERE run_identity = ?",
        &params![receipt_text, run_digest(run_id)],
    )?;
    Ok(())
}

fn mailbox_address(binding: &Map<String, Value>, identity: &SwarmIdentity) -> OpResult<String> {
    let agent = required_text(binding, "agentId", 512)?;
    Ok(swarm_mailbox_key(identity.owner_id, &identity.tenant_id, &identity.conversation_id, &identity.run_id, &agent))
}

/// `_swarm_teardown.py::put_mailbox`.
pub(crate) fn put_mailbox(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let value = payload.get("value").and_then(Value::as_object);
    let binding = value.and_then(|v| v.get("binding")).and_then(Value::as_object);
    if binding.is_none()
        || value.is_some_and(|v| v.contains_key(SWARM_MAILBOX_DISPOSITION_FIELD))
        || payload.get("expected_version").and_then(json::as_strict_int).is_none()
    {
        return protocol("Mailbox mutation requires an exact binding and CAS");
    }
    let binding = binding.expect("checked binding");
    let mut id_payload = Map::new();
    for (key, field) in BINDING_FIELDS {
        id_payload.insert(key.into(), binding.get(field).cloned().unwrap_or(Value::Null));
    }
    let identity = parse_identity(&id_payload)?;
    let key = mailbox_address(binding, &identity)?;
    if payload.get("key").and_then(Value::as_str) != Some(key.as_str()) {
        return protocol("Invalid exact-run mailbox address");
    }
    let header = session_header(session, &identity.swarm_key)?;
    if !matches_header(header.as_ref(), &identity)? {
        return fail("database_not_found", "Mailbox run is not current");
    }
    let receipt = lifecycle_row(session, &identity.run_id, Some(identity.owner_id))?.unwrap_or_default();
    let epoch = integer(payload, "checkpoint_writer_epoch", Some(0), Some(0), None)?;
    let receipt_epoch = receipt.get("checkpoint_writer_epoch").cloned().unwrap_or(Value::from(0));
    if !py_eq(&Value::from(epoch), &receipt_epoch) {
        return fail("database_conflict", "Mailbox writer epoch changed");
    }
    session.lock_key("record", &format!("{SWARM_MAILBOX_NAMESPACE}:{key}"));
    let current = record_get_owned(session, payload)?;
    if truthy(&current) {
        let valid = match current.get("value") {
            Some(Value::Object(cur_val)) => {
                !cur_val.contains_key(SWARM_MAILBOX_DISPOSITION_FIELD)
                    && py_eq(cur_val.get("binding").unwrap_or(&Value::Null), &Value::Object(binding.clone()))
            }
            _ => false,
        };
        if !valid {
            return fail("database_conflict", "Mailbox run is disposed or binding changed");
        }
    }
    record_put_owned(session, payload)
}

fn archive_address_matches(key: &str, value: Option<&Value>) -> bool {
    let Some(Value::Object(map)) = value else {
        return false;
    };
    if map.get("format").and_then(Value::as_str) != Some(SWARM_RUN_RESULT_FORMAT) {
        return false;
    }
    let Some(owner) = map.get("ownerId").and_then(json::as_strict_int).filter(|&o| o > 0) else {
        return false;
    };
    let Some(run) = map.get("swarmRunId").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(agent) = map.get("agentId").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return false;
    };
    key == swarm_run_result_key(owner, run, agent)
}

/// `_swarm_teardown.py::put_archive`.
pub(crate) fn put_archive(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if payload
        .get("value")
        .and_then(|value| value["swarmRunId"].as_str())
        .and_then(tofu_contracts::swarm_native_dispatch::native_run_digest)
        .is_some()
    {
        return fail("database_conflict", "Native Swarm archive requires its fenced worker outcome");
    }
    put_archive_owned(session, payload)
}

pub(super) fn put_native_worker_archive(
    session: &Session<'_>,
    identity: &Value,
    agent_id: &str,
    status: &str,
    result: &Value,
    now_ms: i64,
) -> OpResult<()> {
    let owner = identity["owner_id"].as_i64().unwrap_or(0);
    let run = identity["run_id"].as_str().unwrap_or("");
    let swarm = identity["swarm_key"].as_str().unwrap_or("");
    let stored = session.fetch_one(
        "SELECT role, objective, status, rounds_used FROM swarm_agents WHERE swarm_key=? AND agent_id=?",
        &params![swarm, agent_id],
    )?;
    let Some(agent) = stored.filter(|agent| agent.text("status") == status) else {
        return fail("database_conflict", "Native Swarm archive requires its exact terminal agent");
    };
    let result =
        result.as_object().ok_or_else(|| crate::error::StorageError::protocol("Invalid Swarm archive result"))?;
    let value = json!({
        "format":SWARM_RUN_RESULT_FORMAT,"ownerId":owner,"tenantId":identity["tenant_id"],
        "swarmRunId":run,"swarmKey":swarm,"conversationId":identity["conversation_id"],
        "agentId":agent_id,"role":agent.text("role"),"objective":agent.text("objective"),
        "status":status,"result":swarm_archive_result(result,Some(agent.int("rounds_used")?)),
    });
    let request = json!({
        "namespace":SWARM_RUN_RESULT_NAMESPACE,"key":swarm_run_result_key(owner,run,agent_id),
        "user_id":owner,"value":value,"expected_version":0,"now_ms":now_ms,
    });
    put_archive_owned(session, request.as_object().expect("Swarm archive request object"))?;
    if let Some(scope) = identity["conversation_id"]
        .as_str()
        .and_then(|conversation| tofu_contracts::swarm_result_watch::Scope::new(owner as u64, conversation, run))
    {
        session.hint_swarm_result(scope);
    }
    Ok(())
}

/// Exact archived prerequisite evidence for the native Worker release.
pub(super) fn native_dependency_archive(session: &Session<'_>, identity: &Value, agent: &str) -> OpResult<Value> {
    let owner = identity["owner_id"].as_i64().unwrap_or(0);
    let run = identity["run_id"].as_str().unwrap_or("");
    let key = swarm_run_result_key(owner, run, agent);
    let params = json!({"namespace":SWARM_RUN_RESULT_NAMESPACE,"key":key,"user_id":owner});
    let row = record_get_owned(session, params.as_object().expect("Swarm record read payload"))?;
    let value = &row["value"];
    if value["format"] != SWARM_RUN_RESULT_FORMAT
        || value["ownerId"] != owner
        || value["tenantId"] != identity["tenant_id"]
        || value["swarmRunId"] != run
        || value["conversationId"] != identity["conversation_id"]
        || value["swarmKey"] != identity["swarm_key"]
        || value["agentId"] != agent
        || !value["result"].is_object()
        || !matches!(value["status"].as_str(), Some("completed" | "failed" | "cancelled"))
    {
        return fail("database_conflict", "Exact Swarm dependency archive is missing or stale");
    }
    Ok(value.clone())
}

pub(super) fn native_live_roster(session: &Session<'_>, identity: &Value) -> OpResult<Vec<Value>> {
    let identity = parse_identity(identity.as_object().expect("Swarm identity object"))?;
    let header = session_header(session, &identity.swarm_key)?;
    if !matches_header(header.as_ref(), &identity)? {
        return fail("database_conflict", "Native Swarm has no exact roster");
    }
    let stored = codec::load(header.as_ref().expect("matched header").get("specs_json"))?;
    let Some(specs) = stored.as_array() else {
        return fail("database_integrity", "Native Swarm roster is malformed");
    };
    specs
        .iter()
        .map(|spec| {
            let Some(agent_id) = spec["id"].as_str() else {
                return fail("database_integrity", "Native Swarm roster agent is malformed");
            };
            let Some(state) = session.fetch_one(
                "SELECT status FROM swarm_agents WHERE swarm_key=? AND agent_id=?",
                &params![&identity.swarm_key, agent_id],
            )?
            else {
                return fail("database_conflict", "Native Swarm roster agent is missing");
            };
            Ok(json!({"agent_id":agent_id,"role":spec["role"],"status":state.text("status")}))
        })
        .collect()
}

/// Advance only after the caller has settled one exact live Worker in this transaction.
pub(super) fn finish_native_member(session: &Session<'_>, identity: &Value) -> OpResult<bool> {
    let run = identity["run_id"].as_str().unwrap_or("");
    let owner = identity["owner_id"].as_i64().unwrap_or(0);
    lock_run(session, run);
    let Some(mut receipt) = lifecycle_row(session, run, Some(owner))?.filter(|receipt| {
        receipt.get("identity") == Some(identity) && receipt.get("disposition").is_none_or(Value::is_null)
    }) else {
        return fail("database_conflict", "Native Swarm has no exact active receipt");
    };
    let Some(expected) = receipt.get("roster").and_then(Value::as_array).map(|roster| roster.len() as u64) else {
        return fail("database_integrity", "Native Swarm roster is malformed");
    };
    let Some(completed) = receipt
        .get("native_terminal_workers")
        .map_or(Some(0), Value::as_u64)
        .and_then(|count| count.checked_add(1))
        .filter(|count| *count <= expected)
    else {
        return fail("database_conflict", "Native Swarm terminal Worker count is inconsistent");
    };
    receipt.insert("native_terminal_workers".into(), json!(completed));
    update_lifecycle(session, &receipt)?;
    Ok(completed == expected)
}

fn put_archive_owned(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let key = required_text_512(payload, "key")?;
    let value = payload.get("value");
    if !archive_address_matches(&key, value)
        || value.and_then(Value::as_object).is_some_and(|m| m.contains_key("sealedByTeardown"))
    {
        return fail("database_conflict", "Swarm archive address or seal is invalid");
    }
    let run = value.and_then(|v| v.get("swarmRunId")).and_then(Value::as_str).unwrap_or("");
    lock_run(session, run);
    let receipt = lifecycle_row(session, run, None)?;
    if let Some(ref receipt) = receipt {
        if !receipt.get("disposition").unwrap_or(&Value::Null).is_null() {
            return fail("database_conflict", "Swarm run is disposed");
        }
    }
    let epoch = integer(payload, "checkpoint_writer_epoch", Some(0), Some(0), None)?;
    let receipt_epoch =
        receipt.as_ref().and_then(|r| r.get("checkpoint_writer_epoch")).cloned().unwrap_or(Value::from(0));
    if !py_eq(&Value::from(epoch), &receipt_epoch) {
        return fail("database_conflict", "Swarm archive requires its exact current swarm writer");
    }
    session.lock_key("record", &format!("{SWARM_RUN_RESULT_NAMESPACE}:{key}"));
    let current = record_get_owned(session, payload)?;
    if truthy(&current) && current["value"].get("sealedByTeardown") == Some(&Value::Bool(true)) {
        return fail("database_conflict", "Swarm archive is sealed");
    }
    record_put_owned(session, payload)
}

/// `_swarm_teardown.py::get_archive`.
pub(crate) fn get_archive(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let key = required_text_512(payload, "key")?;
    let parts: Vec<&str> = key.split(':').collect();
    let run_digest_param: Option<Vec<u8>> =
        if parts.len() == 3 && parts[1].len() == 64 { hex::decode(parts[1]).ok() } else { None };
    let row = session.fetch_one(
        "SELECT r.value_json, r.version, r.updated_at_ms, l.receipt_json \
         FROM storage_records AS r LEFT JOIN swarm_run_lifecycle AS l ON l.run_identity = ? \
         WHERE r.namespace = ? AND r.record_key = ?",
        &params![run_digest_param, SWARM_RUN_RESULT_NAMESPACE, key.as_str()],
    )?;
    let Some(row) = row else {
        return Ok(Value::Null);
    };
    let value = codec::load(row.get("value_json"))?;
    if !archive_address_matches(&key, Some(&value)) {
        return fail("database_integrity", "Invalid swarm archive address");
    }
    let receipt = codec::load(row.get("receipt_json"))?;
    if let Value::Object(receipt_map) = receipt {
        if !receipt_map.get("disposition").unwrap_or(&Value::Null).is_null() {
            let empty = Map::new();
            let id = receipt_map.get("identity").and_then(Value::as_object).unwrap_or(&empty);
            let tenant = value.get("tenantId").filter(|v| !v.is_null());
            let tenant_val = match tenant {
                None => Value::String(String::new()),
                Some(v) => v.clone(),
            };
            let ok = value.get("sealedByTeardown") == Some(&Value::Bool(true))
                && py_eq(value.get("ownerId").unwrap_or(&Value::Null), id.get("owner_id").unwrap_or(&Value::Null))
                && py_eq(value.get("swarmRunId").unwrap_or(&Value::Null), id.get("run_id").unwrap_or(&Value::Null))
                && py_eq(value.get("swarmKey").unwrap_or(&Value::Null), id.get("swarm_key").unwrap_or(&Value::Null))
                && py_eq(
                    value.get("conversationId").unwrap_or(&Value::Null),
                    id.get("conversation_id").unwrap_or(&Value::Null),
                )
                && py_eq(&tenant_val, id.get("tenant_id").unwrap_or(&Value::Null));
            if !ok {
                return fail("database_integrity", "Disposed swarm archive is unsealed or misbound");
            }
        }
    }
    Ok(json!({
        "value": value,
        "version": row.int("version")?,
        "updated_at_ms": row.int("updated_at_ms")?,
    }))
}

fn verify_archives(session: &Session<'_>, identity: &SwarmIdentity) -> OpResult<()> {
    let rows = session.fetch_all(
        &format!(
            "SELECT a.agent_id, a.role, a.objective, a.status, a.result_json, a.rounds_used, a.updated_at, \
             {SWARM_MARKER_COLUMNS} FROM swarm_agents AS a {SWARM_MARKER_JOIN} \
             WHERE a.swarm_key = ? ORDER BY a.agent_id"
        ),
        &params![identity.swarm_key.as_str()],
    )?;
    for agent in rows {
        let (marker, rounds, _) = marked_state(&agent)?;
        let Value::Object(mut checkpoint) = codec::load(agent.get("result_json"))? else {
            return fail("database_integrity", "Invalid swarm agent result");
        };
        for (k, v) in marker {
            checkpoint.insert(k, v);
        }
        let agent_id = agent.text("agent_id");
        let key = swarm_run_result_key(identity.owner_id, &identity.run_id, &agent_id);
        session.lock_key("record", &format!("{SWARM_RUN_RESULT_NAMESPACE}:{key}"));
        let mut get_payload = Map::new();
        get_payload.insert("namespace".into(), Value::from(SWARM_RUN_RESULT_NAMESPACE));
        get_payload.insert("key".into(), Value::from(key.as_str()));
        let row = record_get_owned(session, &get_payload)?;
        let result_obj = if truthy(&row) { row.get("value").and_then(Value::as_object) } else { None };
        let Some(result) = result_obj else {
            return fail("database_conflict", "Exact swarm agent archive is missing or stale");
        };
        let tenant = match result.get("tenantId") {
            None | Some(Value::Null) => Value::String(String::new()),
            Some(v) => v.clone(),
        };
        let role_str = agent.text("role");
        let obj_str = agent.text("objective");
        let status_str = if agent.get("status").truthy() { agent.text("status") } else { "pending".into() };
        let expected_archive = swarm_archive_result(&checkpoint, Some(rounds));
        let stored_result = result.get("result").unwrap_or(&Value::Null);
        let valid = result.get("format").and_then(Value::as_str) == Some(SWARM_RUN_RESULT_FORMAT)
            && result.get("agentId").and_then(Value::as_str) == Some(agent_id.as_str())
            && result.get("ownerId").and_then(json::as_strict_int) == Some(identity.owner_id)
            && py_eq(&tenant, &Value::String(identity.tenant_id.clone()))
            && result.get("conversationId").and_then(Value::as_str) == Some(identity.conversation_id.as_str())
            && result.get("swarmKey").and_then(Value::as_str) == Some(identity.swarm_key.as_str())
            && result.get("swarmRunId").and_then(Value::as_str) == Some(identity.run_id.as_str())
            && result.get("role").and_then(Value::as_str) == Some(role_str.as_str())
            && result.get("objective").and_then(Value::as_str) == Some(obj_str.as_str())
            && result.get("status").and_then(Value::as_str) == Some(status_str.as_str())
            && json::dumps_sorted(stored_result) == json::dumps_sorted(&expected_archive);
        if !valid {
            return fail("database_conflict", "Exact swarm agent archive is missing or stale");
        }
        if result.get("sealedByTeardown") != Some(&Value::Bool(true)) {
            let mut sealed = result.clone();
            sealed.insert("sealedByTeardown".into(), Value::Bool(true));
            let mut put_payload = Map::new();
            put_payload.insert("namespace".into(), Value::from(SWARM_RUN_RESULT_NAMESPACE));
            put_payload.insert("key".into(), Value::from(key.as_str()));
            put_payload.insert("value".into(), Value::Object(sealed));
            put_payload.insert("expected_version".into(), row["version"].clone());
            record_put_owned(session, &put_payload)?;
        }
    }
    Ok(())
}

/// `swarm.session.delete_exact` (`_swarm_teardown.py::delete_exact`).
pub(super) fn delete_exact(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let identity = parse_identity(payload)?;
    let Some(disposition) = payload.get("disposition").and_then(Value::as_str) else {
        return protocol("Invalid trusted swarm disposition");
    };
    let Some(new_priority) = disposition_priority(disposition) else {
        return protocol("Invalid trusted swarm disposition");
    };
    let header = session_header(session, &identity.swarm_key)?;
    lock_run(session, &identity.run_id);
    let mut receipt = lifecycle_row(session, &identity.run_id, None)?;
    let exact = matches_header(header.as_ref(), &identity)?;
    let unchanged = json!({"deleted": false, "mailboxes_changed": 0});
    if let Some(ref existing) = receipt {
        if !py_eq(existing.get("identity").unwrap_or(&Value::Null), &identity.to_value()) {
            return Ok(unchanged);
        }
    }
    if disposition != "stop" {
        let epoch = integer(payload, "checkpoint_writer_epoch", Some(0), Some(0), None)?;
        let receipt_epoch =
            receipt.as_ref().and_then(|r| r.get("checkpoint_writer_epoch")).cloned().unwrap_or(Value::from(0));
        if !py_eq(&Value::from(epoch), &receipt_epoch) {
            return fail("database_conflict", "Swarm retirement requires its exact current swarm writer");
        }
    }
    if exact {
        if session
            .fetch_one(
                "SELECT 1 AS present FROM swarm_sessions WHERE task_id = ? AND swarm_key <> ? LIMIT 1",
                &params![identity.run_id.as_str(), identity.swarm_key.as_str()],
            )?
            .is_some()
        {
            return fail("database_conflict", "Ambiguous legacy swarm run");
        }
        if receipt.is_none() {
            let hdr = header.as_ref().expect("exact implies header");
            let config = codec::load(hdr.get("config_json"))?;
            let specs = codec::load(hdr.get("specs_json"))?;
            receipt = Some(reserve_lifecycle(session, &identity, &config, &specs)?);
        }
        let rec = receipt.as_ref().expect("reserved receipt");
        if !rec.get("disposition").unwrap_or(&Value::Null).is_null() {
            return fail("database_integrity", "Disposed swarm run still has a live session");
        }
        verify_archives(session, &identity)?;
    } else if receipt.is_none()
        || receipt.as_ref().is_some_and(|r| r.get("disposition").unwrap_or(&Value::Null).is_null())
        || header.as_ref().is_some_and(|h| h.get("task_id").as_str() == Some(identity.run_id.as_str()))
    {
        return Ok(unchanged);
    }
    let mut rec = receipt.expect("receipt exists");
    let previous_disposition = rec.get("disposition").and_then(Value::as_str);
    if let Some(prev) = previous_disposition {
        if disposition_priority(prev).unwrap_or(-1) >= new_priority {
            return Ok(unchanged);
        }
    }
    rec.insert("disposition".into(), Value::String(disposition.to_owned()));
    update_lifecycle(session, &rec)?;

    let run_selector = if session.backend == "postgres" {
        "(value_json -> 'binding' ->> 'swarmRunId')"
    } else {
        "CASE WHEN json_valid(CAST(value_json AS TEXT)) THEN json_extract(CAST(value_json AS TEXT), '$.binding.swarmRunId') END"
    };
    let rows = session.fetch_all(
        &format!(
            "SELECT record_key, value_json, version FROM storage_records WHERE namespace = '{SWARM_MAILBOX_NAMESPACE}' \
             AND ({run_selector}) = ?"
        ),
        &params![identity.run_id.as_str()],
    )?;
    let mut changed = 0i64;
    for row in rows {
        let Value::Object(mut value) = codec::load(row.get("value_json"))? else {
            continue;
        };
        let Some(Value::Object(binding)) = value.get("binding") else {
            continue;
        };
        if BINDING_FIELDS
            .iter()
            .any(|(key, field)| !py_eq(binding.get(*field).unwrap_or(&Value::Null), &identity.field(key)))
        {
            continue;
        }
        let key = row.text("record_key");
        if key != mailbox_address(binding, &identity)? {
            return fail("database_integrity", "Invalid stored exact-run mailbox address");
        }
        let previous = match value.get(SWARM_MAILBOX_DISPOSITION_FIELD) {
            None | Some(Value::Null) => None,
            Some(Value::String(prev)) if disposition_priority(prev).is_some() => Some(prev.clone()),
            Some(_) => return fail("database_integrity", "Invalid stored swarm disposition"),
        };
        if (previous.is_none() && !exact)
            || previous.as_deref().and_then(disposition_priority).is_some_and(|prev_prio| prev_prio >= new_priority)
        {
            continue;
        }
        value.insert(SWARM_MAILBOX_DISPOSITION_FIELD.into(), Value::String(disposition.to_owned()));
        let mut put_payload = Map::new();
        put_payload.insert("namespace".into(), Value::from(SWARM_MAILBOX_NAMESPACE));
        put_payload.insert("key".into(), Value::from(key));
        put_payload.insert("value".into(), Value::Object(value));
        put_payload.insert("expected_version".into(), Value::from(row.int("version")?));
        record_put_owned(session, &put_payload)?;
        changed += 1;
    }
    if exact {
        session_delete_rows(session, &identity.swarm_key)?;
    }
    Ok(json!({"deleted": exact, "mailboxes_changed": changed}))
}

/// `_swarm_teardown.py::guard_legacy_delete`.
pub(super) fn guard_legacy_delete(session: &Session<'_>, swarm_key: &str) -> OpResult<()> {
    if key_has_lifecycle(session, swarm_key)? {
        return fail("database_conflict", "Swarm key requires exact-run teardown");
    }
    let (key_selector, disposed_pred) = if session.backend == "postgres" {
        (
            "(value_json -> 'binding' ->> 'swarmKey')",
            format!(
                "namespace = '{SWARM_MAILBOX_NAMESPACE}' AND \
                 ((value_json ->> '{SWARM_MAILBOX_DISPOSITION_FIELD}')) IS NOT NULL"
            ),
        )
    } else {
        (
            "CASE WHEN json_valid(CAST(value_json AS TEXT)) THEN json_extract(CAST(value_json AS TEXT), '$.binding.swarmKey') END",
            format!(
                "namespace = '{SWARM_MAILBOX_NAMESPACE}' AND \
                 (CASE WHEN json_valid(CAST(value_json AS TEXT)) THEN json_extract(CAST(value_json AS TEXT), '$.{SWARM_MAILBOX_DISPOSITION_FIELD}') END) IS NOT NULL"
            ),
        )
    };
    if session
        .fetch_one(
            &format!("SELECT 1 AS present FROM storage_records WHERE {disposed_pred} AND ({key_selector}) = ? LIMIT 1"),
            &params![swarm_key],
        )?
        .is_some()
    {
        return fail("database_conflict", "Swarm key requires exact-run teardown");
    }
    Ok(())
}
