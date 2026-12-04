//! `operations_pkg/_research_workspace.py`: versioned Research Foundry
//! workspaces on `storage_records` with optimistic revision CAS.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::json_text;
use crate::codec::py_eq;
use crate::error::{fail, internal, OpResult};
use crate::json::truthy;
use crate::ops::core::records::{record_get_value, record_put_owned};
use crate::ops::paper_artifacts::retain_research_build;
use crate::params;
use crate::payload::{get, integer, required_text, Payload};
use crate::session::{Session, SqlValue};

const NAMESPACE: &str = "research.workspace.v1";
const TERMINAL: &str = "research.action_terminal.v1";

fn record_key(user_id: i64, paper_hash: &str, lang: &str) -> String {
    format!("{user_id}:{paper_hash}:{lang}")
}

/// `orjson.loads(value_json)`; `None` where orjson raises.
fn decode(value: &SqlValue) -> Option<Value> {
    match value {
        SqlValue::Text(text) => serde_json::from_str(text).ok(),
        SqlValue::Blob(bytes) => serde_json::from_slice(bytes).ok(),
        _ => None,
    }
}

/// `_research_workspace_get`.
pub(crate) fn research_workspace_get(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let paper_hash = required_text(payload, "paper_hash", 128)?;
    let lang = required_text(payload, "lang", 8)?;
    let row = session.fetch_one(
        "SELECT value_json, version, updated_at_ms FROM storage_records WHERE namespace = ? AND record_key = ?",
        &params![NAMESPACE, record_key(user_id, &paper_hash, &lang)],
    )?;
    let Some(row) = row else { return Ok(Value::Null) };
    let Some(workspace) = decode(row.get("value_json")) else {
        return fail("database_integrity", "Stored research workspace is invalid");
    };
    if !workspace.is_object() {
        return fail("database_integrity", "Stored research workspace is not a document");
    }
    Ok(json!({
        "workspace": workspace,
        "revision": row.get("version").as_int().unwrap_or(0),
        "updated_at_ms": row.get("updated_at_ms").as_int().unwrap_or(0),
    }))
}

/// `compilation.get('build') if isinstance(compilation, Mapping) else None`
/// with `compilation = document.get('compilation') or {}`.
fn compilation_of(document: &Map<String, Value>) -> Value {
    match document.get("compilation") {
        Some(value) if truthy(value) => value.clone(),
        _ => Value::Object(Map::new()),
    }
}

fn build_reference(compilation: &Value) -> Value {
    match compilation {
        Value::Object(map) => map.get("build").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

fn read_journal_for_update(session: &Session<'_>, namespace: &str, key: &str) -> OpResult<Value> {
    let row = session.fetch_one_for_update(
        "SELECT value_json, version FROM storage_records WHERE namespace = ? AND record_key = ?",
        &params![namespace, key],
    )?;
    let Some(row) = row else {
        return Ok(Value::Null);
    };
    let Some(value) = decode(row.get("value_json")) else {
        return fail("database_integrity", "Stored Research journal is invalid");
    };
    Ok(json!({"value":value, "version":row.int("version")?}))
}

struct ManuscriptSettlement<'a> {
    terminal: &'a Value,
    response_digest: &'a str,
}

impl<'a> ManuscriptSettlement<'a> {
    fn from_payload(payload: &'a Payload) -> OpResult<Option<Self>> {
        let Some(value) = payload.get("manuscript_settlement") else {
            return Ok(None);
        };
        let Some(response_digest) = value["response_digest"].as_str().filter(|digest| {
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        }) else {
            return fail("database_protocol_error", "Invalid Research response digest");
        };
        if get(payload, "expected_revision") != "research-manuscript-resume/v1"
            || payload.contains_key("artifact_proof")
            || !value["terminal"].is_object()
        {
            return fail("database_protocol_error", "Invalid Research manuscript settlement");
        }
        Ok(Some(Self { terminal: &value["terminal"], response_digest }))
    }

    fn terminal_key(
        &self,
        session: &Session<'_>,
        user_id: i64,
        paper_hash: &str,
        lang: &str,
        expected_revision: i64,
        next_revision: i64,
        workspace: &Map<String, Value>,
    ) -> OpResult<String> {
        let terminal = self.terminal;
        let Some(task) = terminal["task_id"].as_str().filter(|task| {
            !task.is_empty()
                && task.len() <= 160
                && task.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        }) else {
            return fail("database_protocol_error", "Invalid Research manuscript task");
        };
        if terminal["schema_version"] != 1
            || terminal["action"] != "manuscript"
            || terminal["status"] != "done"
            || terminal["user_id"] != user_id
            || terminal["direction_hash"] != paper_hash
            || terminal["lang"] != lang
            || terminal["expected_revision"] != expected_revision
            || terminal["committed_workspace_revision"] != next_revision
            || terminal["replay_allowed"] != false
            || terminal["result"]["workspace"].as_object() != Some(workspace)
        {
            return fail("database_protocol_error", "Invalid Research manuscript terminal identity");
        }
        let key = format!("{user_id}:{:x}:", Sha256::digest(json!({"task_id": task}).to_string()));
        let first_call = format!("{key}1");
        let second_call = format!("{key}2");

        // Match the advisory keys used by the ordinary record writer so an
        // absent head, successor or effect cannot change during settlement.
        for (namespace, record) in [
            ("research.action_observation_intents.v1", &first_call),
            (TERMINAL, &key),
            ("research.execution_owner_heads.v1", &key),
            ("research.execution_owners.v1", &key),
            ("research.model_call_intents.v1", &second_call),
            ("research.model_call_usage.v1", &first_call),
        ] {
            session.lock_key("record", &format!("{namespace}:{record}"));
        }
        let claim = read_journal_for_update(session, "research.execution_owners.v1", &key)?;
        let actor = &claim["value"];
        let binding = &actor["binding"];
        if claim["version"] != 1
            || actor["schema_version"] != 1
            || actor["replay_allowed"] != false
            || binding["user_id"] != user_id
            || binding["task_id"] != task
            || binding["direction_hash"] != paper_hash
            || binding["lang"] != lang
            || binding["revision"] != expected_revision
            || !record_get_value(session, "research.execution_owner_heads.v1", &key)?.is_null()
            || !record_get_value(session, TERMINAL, &key)?.is_null()
        {
            return fail("database_conflict", "Research executor or terminal claim changed");
        }
        if !tofu_process_identity::checkpoint_writer::legacy_research_writer_quiescent(&actor["process"])
            .unwrap_or(false)
        {
            return fail("database_conflict", "Research executor death is not established");
        }
        let usage = read_journal_for_update(session, "research.model_call_usage.v1", &first_call)?;
        if usage["version"] != 1
            || usage["value"]["binding"] != *binding
            || usage["value"]["response_digest"] != self.response_digest
            || usage["value"]["usage_snapshot"] != terminal["usage_snapshot"]
            || !record_get_value(session, "research.model_call_intents.v1", &second_call)?.is_null()
            || !record_get_value(session, "research.action_observation_intents.v1", &first_call)?.is_null()
        {
            return fail("database_conflict", "Research response accounting or action effects changed");
        }
        Ok(key)
    }
}

/// `_research_workspace_put`.
pub(super) fn research_workspace_put(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let paper_hash = required_text(payload, "paper_hash", 128)?;
    let lang = required_text(payload, "lang", 8)?;
    let manuscript = ManuscriptSettlement::from_payload(payload)?;
    let revision_field = if manuscript.is_some() { "manuscript_expected_revision" } else { "expected_revision" };
    let expected_revision = integer(payload, revision_field, None, Some(0), None)?;
    let updated_at = integer(payload, "updated_at", None, Some(0), None)?;
    let Value::Object(workspace) = get(payload, "workspace") else {
        return fail("database_protocol_error", "Invalid research workspace");
    };

    let key = record_key(user_id, &paper_hash, &lang);
    session.lock_key(NAMESPACE, &key);
    let current = session.fetch_one(
        "SELECT version, value_json FROM storage_records WHERE namespace = ? AND record_key = ?",
        &params![NAMESPACE, &key],
    )?;
    let current_revision = current.as_ref().map(|row| row.get("version").as_int().unwrap_or(0)).unwrap_or(0);
    if current_revision != expected_revision {
        return fail("database_conflict", format!("Research workspace revision advanced to {current_revision}"));
    }
    let compilation = compilation_of(workspace);
    let reference = build_reference(&compilation);
    let previous = match &current {
        Some(row) => match decode(row.get("value_json")) {
            Some(value) => value,
            None => return internal("orjson.JSONDecodeError"),
        },
        None => Value::Object(Map::new()),
    };
    let Value::Object(previous) = previous else { return internal("AttributeError: get") };
    let previous_reference = build_reference(&compilation_of(&previous));
    let proof = get(payload, "artifact_proof");
    if !proof.is_null() {
        let Value::Object(compilation) = &compilation else { return internal("AttributeError: get") };
        let null = Value::Null;
        if compilation.get("mode").unwrap_or(&null) != "paper_build"
            || compilation.get("status").unwrap_or(&null) != "passing"
        {
            return fail("database_protocol_error", "Retained compilation must be verified and passing");
        }
        retain_research_build(session, user_id, &reference, proof)?;
    } else if !py_eq(&reference, &previous_reference) {
        return fail("database_protocol_error", "Research PDF reference requires retained artifact evidence");
    }
    let Some(next_revision) = current_revision.checked_add(1) else {
        return fail("database_conflict", "Research workspace revision overflow");
    };
    let Some(updated_at_ms) = updated_at.checked_mul(1000) else {
        return fail("database_protocol_error", "Research workspace timestamp overflow");
    };
    let terminal = manuscript
        .as_ref()
        .map(|settlement| {
            settlement
                .terminal_key(session, user_id, &paper_hash, &lang, expected_revision, next_revision, workspace)
                .map(|key| (key, settlement.terminal))
        })
        .transpose()?;
    let encoded = json_text(&Value::Object(workspace.clone()))?;
    if current.is_none() {
        session.execute(
            "INSERT INTO storage_records(namespace, record_key, value_json, version, updated_at_ms) VALUES (?, ?, ?, ?, ?)",
            &params![NAMESPACE, &key, encoded, next_revision, updated_at_ms],
        )?;
    } else {
        let changed = session.execute(
            "UPDATE storage_records SET value_json = ?, version = ?, updated_at_ms = ? WHERE namespace = ? AND record_key = ? AND version = ?",
            &params![encoded, next_revision, updated_at_ms, NAMESPACE, &key, current_revision],
        )?;
        if changed != 1 {
            return fail("database_conflict", "Research workspace changed concurrently");
        }
    }
    if let Some((key, terminal)) = terminal {
        let payload = json!({"namespace":TERMINAL,"key":key,"expected_version":0,"value":terminal});
        record_put_owned(session, payload.as_object().expect("terminal mutation is an object"))?;
    }
    Ok(json!({"workspace": workspace, "revision": next_revision, "updated_at_ms": updated_at_ms}))
}
