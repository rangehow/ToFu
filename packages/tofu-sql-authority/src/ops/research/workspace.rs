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

struct ActionSettlement<'a> {
    terminal: &'a Value,
    response_digest: &'a str,
    analysis: Option<AnalysisEvidence<'a>>,
}

struct AnalysisEvidence<'a> {
    request_digest: &'a str,
    experiment_task: &'a str,
    run_id: &'a str,
}

impl<'a> ActionSettlement<'a> {
    fn from_payload(payload: &'a Payload) -> OpResult<Option<Self>> {
        let (value, action) = match (payload.get("manuscript_settlement"), payload.get("analysis_settlement")) {
            (None, None) => return Ok(None),
            (Some(value), None) if get(payload, "expected_revision") == "research-manuscript-resume/v1" => (value, "manuscript"),
            (None, Some(value)) if get(payload, "expected_revision") == "research-analysis-resume/v1" => (value, "analyze"),
            _ => return fail("database_protocol_error", "Invalid Research settlement selector"),
        };
        let Some(response_digest) = value["response_digest"].as_str().filter(|digest| {
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        }) else {
            return fail("database_protocol_error", "Invalid Research response digest");
        };
        if payload.contains_key("artifact_proof")
            || !value["terminal"].is_object()
            || value["terminal"]["action"] != action
        {
            return fail("database_protocol_error", "Invalid Research manuscript settlement");
        }
        let analysis = if action == "analyze" {
            let evidence = &value["evidence"];
            let Some(request_digest) = evidence["request_digest"].as_str().filter(|value| value.len() == 64
                && value.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))) else {
                return fail("database_protocol_error", "Invalid Research analysis request digest");
            };
            let Some(experiment_task) = evidence["experiment_task"].as_str().filter(|task| {
                !task.is_empty() && task.len() <= 160
                    && task.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
            }) else { return fail("database_protocol_error", "Invalid Research experiment identity"); };
            let Some(run_id) = evidence["run_id"].as_str().filter(|id| !id.is_empty() && id.chars().count() <= 96) else {
                return fail("database_protocol_error", "Invalid Research source run");
            };
            let terminal = &value["terminal"];
            if terminal["result"]["action"] != "analyze"
                || !terminal["result"]["tool_receipts"].as_array().is_some_and(Vec::is_empty)
                || !terminal["result"]["usage_snapshot"].is_object()
                || terminal["result"]["usage_snapshot"] != terminal["usage_snapshot"]
            {
                return fail("database_protocol_error", "Invalid Research analysis terminal");
            }
            Some(AnalysisEvidence { request_digest, experiment_task, run_id })
        } else {
            None
        };
        Ok(Some(Self { terminal: &value["terminal"], response_digest, analysis }))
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
        previous: &Map<String, Value>,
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
        if let Some(analysis) = &self.analysis {
            self.validate_analysis(session, &key, binding, &usage["value"], previous, analysis)?;
        }
        Ok(key)
    }

    fn validate_analysis(
        &self,
        session: &Session<'_>,
        key: &str,
        binding: &Value,
        usage: &Value,
        previous: &Map<String, Value>,
        analysis: &AnalysisEvidence<'_>,
    ) -> OpResult<()> {
        let conflict = || fail("database_conflict", "Research analysis source or request evidence changed");
        let call = format!("{key}1");
        let request_key = format!("{key}{}", analysis.request_digest);
        let experiment_key = format!("{}:{:x}:", self.terminal["user_id"],
            Sha256::digest(json!({"task_id":analysis.experiment_task}).to_string()));
        for (namespace, key) in [
            (TERMINAL, &experiment_key),
            ("research.model_call_intents.v1", &call),
            ("research.model_responses.v1", &call),
            ("research.request_contexts.v1", &request_key),
        ] {
            session.lock_key("record", &format!("{namespace}:{key}"));
        }
        let intent = read_journal_for_update(session, "research.model_call_intents.v1", &call)?;
        let response = read_journal_for_update(session, "research.model_responses.v1", &call)?;
        let request = read_journal_for_update(session, "research.request_contexts.v1", &request_key)?;
        let prior = read_journal_for_update(session, TERMINAL, &experiment_key)?;
        let definition = &request["value"]["action_definition"];
        if [usage, &intent["value"], &request["value"], &response["value"]].iter().any(|row| row["schema_version"] != 1)
            || usage["usage_mapping_received"] != true || usage["ordinal"] != 1
            || usage["admission_id"] != intent["value"]["admission_id"]
            || intent["version"] != 1 || response["version"] != 1 || request["version"] != 1 || prior["version"] != 1
            || intent["value"]["binding"] != *binding || intent["value"]["request_digest"] != analysis.request_digest
            || intent["value"]["ordinal"] != 1 || intent["value"]["round_index"] != 0
            || request["value"]["binding"] != *binding || request["value"]["request_digest"] != analysis.request_digest
            || definition["action"] != "analyze" || definition["confirm_external_writes"] != false
            || definition["expected_revision"] != binding["revision"] || definition["lang"] != binding["lang"]
            || response["value"]["binding"] != *binding || response["value"]["ordinal"] != 1
            || response["value"]["admission_id"] != intent["value"]["admission_id"]
            || response["value"]["response_digest"] != self.response_digest
            || binding["task_id"] == analysis.experiment_task
        {
            return conflict();
        }
        let terminal = &prior["value"];
        if terminal["schema_version"] != 1 || terminal["user_id"] != self.terminal["user_id"]
            || terminal["task_id"] != analysis.experiment_task || terminal["direction_hash"] != binding["direction_hash"]
            || terminal["lang"] != binding["lang"] || terminal["action"] != "experiment"
            || terminal["status"] != "done" || terminal["replay_allowed"] != false
            || terminal["result"]["action"] != "experiment"
        {
            return conflict();
        }
        let runs = previous.get("runs").unwrap_or(&Value::Null);
        let Some(run) = runs.as_array().into_iter().flatten().find(|run| {
            run["id"] == analysis.run_id && run["task_id"] == analysis.experiment_task
                && run["execution_status"] == "completed"
        }) else { return conflict(); };
        let updated = &self.terminal["result"]["workspace"];
        if updated["stage"] != "evidence" || ["runs", "figures", "tables", "hypothesis", "protocol", "source_files", "manuscript",
            "compilation", "publication", "capability_bindings"].iter()
            .any(|field| updated[field] != *previous.get(*field).unwrap_or(&Value::Null))
            || !terminal["result"]["workspace"]["runs"].as_array().is_some_and(|runs| runs.contains(run))
            || !run["tool_receipts"].as_array().is_some_and(|receipts| receipts.iter().any(|row| {
                row["status"] == "done" && row["result_digest"].as_str().is_some_and(|digest| digest.len() == 64
                    && digest.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')))
                    && row["artifact_ref"].as_str().is_some_and(|path| !path.is_empty())
                    && run["artifact_refs"].as_array().is_some_and(|refs| refs.contains(&row["artifact_ref"]))
            }))
        {
            return conflict();
        }
        Ok(())
    }
}

/// `_research_workspace_put`.
pub(super) fn research_workspace_put(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let paper_hash = required_text(payload, "paper_hash", 128)?;
    let lang = required_text(payload, "lang", 8)?;
    let settlement = ActionSettlement::from_payload(payload)?;
    let revision_field = match &settlement {
        Some(settlement) if settlement.analysis.is_some() => "analysis_expected_revision",
        Some(_) => "manuscript_expected_revision",
        None => "expected_revision",
    };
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
    let terminal = settlement
        .as_ref()
        .map(|settlement| {
            settlement
                .terminal_key(session, user_id, &paper_hash, &lang, expected_revision, next_revision, workspace, &previous)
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
