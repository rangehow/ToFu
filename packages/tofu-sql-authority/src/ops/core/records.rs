//! `operations_pkg/_records`: generic records and the task-result
//! projections stored in the `task_results` record namespace.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::{
    headless_client_sqlite as client_tools, headless_completion_sqlite as blocking_chat, scheduled_compaction,
};

use super::codecs::{encoded_task_result_document, hydrated_task_result_value, project_usage_container};
use super::invocations::{guard_child_record, starts_new_tool_effect, worker_root_for_task};
use super::py::{
    attr_get, eq_str, get, int, int_or_zero, map_get, require_hashable, str_or_empty, strict_int, truncate,
};
use crate::codec::{dump, dump_param, load, py_eq};
use crate::error::{fail, internal, Failure, OpResult, StorageError};
use crate::json::{self, truthy};
use crate::ops::worker_jobs::{AfterCancel, Publication};
use crate::params;
use crate::payload::{expected_version, integer, required_text, required_text_512, Payload};
use crate::session::{Session, SqlValue};

mod worker_assignments;

/// `generated_checkpoint_storage_contract.SPEC['namespaces']`.
const NATIVE_CHECKPOINT_NAMESPACES: [&str; 3] = [
    "native_sql_checkpoint_headers_v1",
    "native_sql_checkpoint_replay_fences_v1",
    "native_sql_checkpoint_snapshots_v1",
];
/// `generated_project_dispatch_contract.SPEC['namespaces']`.
const DISPATCH_NAMESPACES: [&str; 2] = ["project.dispatch.documents.v2", "project.dispatch.heads.v2"];
/// `lib.automations.contract.STORAGE_NAMESPACES` kinds owned by atomic
/// automation operations (run, active, history, subscription, eventFailure,
/// presentation, target, skillSource).
const AUTOMATION_ATOMIC_NAMESPACES: [&str; 8] = [
    "automation.runs.v1",
    "automation.active.v1",
    "automation.history.v1",
    "automation.subscriptions.v1",
    "automation.event-failures.v1",
    "automation.presentations.v1",
    "automation.targets.v1",
    "automation.skillSources.v1",
];
const AUTOMATION_DEFINITION_NAMESPACE: &str = "automation.definitions.v1";
pub(crate) const SWARM_MAILBOX_NAMESPACE: &str = "swarm.run_messages.v1";
pub(crate) const SWARM_RUN_RESULT_NAMESPACE: &str = "swarm.run_results.v1";

const TASK_RESULT_CHECKPOINT_GUARD_CONTRACT: &str = "tofu.task-results.checkpoint.guard/v1";
const TASK_RESULT_CACHE_SETTINGS_CONTRACT: &str = "tofu.task-results.checkpoint.cache-settings/v1";
const TASK_RESULT_CACHE_PREFIX_HWM_FIELD: &str = "cache_prefix_hwm";
const TASK_RESULT_LAST_TURN_CACHE_READ_FIELD: &str = "last_turn_cache_read";
const CONVERSATION_CACHE_PREFIX_HWM_SETTING: &str = "cachePrefixHWM";
const CONVERSATION_LAST_TURN_CACHE_READ_SETTING: &str = "lastTurnCacheRead";
const TASK_RESULT_CACHE_FACT_MAXIMUM: i64 = 2_147_483_647;
const TASK_RESULT_CACHE_BASELINE_FIELD: &str = "cache_baseline";
const CONVERSATION_CACHE_BASELINE_SETTING: &str = "cacheBaseline";
const TASK_RESULT_CACHE_BASELINE_MAXIMUM_BYTES: usize = 4096;

const COST_EXPERIMENT_SCAN_PAGE_ROWS: i64 = 8;
const COST_EXPERIMENT_SCAN_MAX_ROWS: i64 = 256;

const UPSERT_RECORD_SQL: &str =
    "INSERT INTO storage_records(namespace, record_key, value_json, version, updated_at_ms) \
VALUES (?, ?, ?, ?, ?) ON CONFLICT(namespace, record_key) DO UPDATE SET \
value_json = excluded.value_json, version = excluded.version, \
updated_at_ms = excluded.updated_at_ms";

fn protocol<T>(message: &str) -> OpResult<T> {
    fail("database_protocol_error", message)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Python `str(column)` for a TEXT key column.
pub fn column_str(value: &SqlValue) -> String {
    match value {
        SqlValue::Null => "None".into(),
        SqlValue::Bool(flag) => {
            if *flag {
                "True".into()
            } else {
                "False".into()
            }
        }
        SqlValue::Integer(integer) => integer.to_string(),
        SqlValue::Real(real) => json::python_float_repr(*real),
        SqlValue::Text(text) => text.clone(),
        SqlValue::Blob(_) | SqlValue::JsonBytes(_) => value.text_or_empty(),
    }
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

/// `_load` whose JSON-decode failure is the caller's to classify (`Err(None)`),
/// while a projection-codec StorageError keeps propagating (`Err(Some)`).
fn load_or_decode_error(value: &SqlValue) -> Result<Value, Option<Failure>> {
    match load(value) {
        Ok(value) => Ok(value),
        Err(Failure::Internal(_)) => Err(None),
        Err(other) => Err(Some(other)),
    }
}

/// `_load_record_value`.
pub fn load_record_value(namespace: &str, raw: &SqlValue) -> OpResult<Value> {
    let value = load(raw)?;
    if namespace == "task_results" {
        hydrated_task_result_value(value, None)
    } else {
        Ok(value)
    }
}

fn reserved_namespace(namespace: &str) -> bool {
    namespace == "tool_result_private" || NATIVE_CHECKPOINT_NAMESPACES.contains(&namespace)
}

/// `_guard_dispatch_namespace`.
fn guard_dispatch_namespace(payload: &Payload) -> OpResult<()> {
    if let Some(Value::String(namespace)) = payload.get("namespace") {
        use tofu_contracts::timer_management::{CREATOR_EVIDENCE_NAMESPACE, MODEL_TRANSPORT_NAMESPACE};
        if matches!(namespace.as_str(), CREATOR_EVIDENCE_NAMESPACE | MODEL_TRANSPORT_NAMESPACE) {
            return fail("database_forbidden", "Use the owned timer creator evidence read");
        }
        if namespace == tofu_contracts::desktop_device_waits::OBSERVATIONS {
            return fail("database_forbidden", "Use the active desktop bridge observation authority");
        }
        if DISPATCH_NAMESPACES.contains(&namespace.as_str()) {
            return protocol("Use owned project dispatch operations");
        }
    }
    Ok(())
}

pub(crate) fn authorize_tool_archive(session: &Session<'_>, operation: &str, payload: &Payload) -> OpResult<()> {
    use tofu_contracts::tool_archive_records;
    if !payload.contains_key(tool_archive_records::CONVERSATION) {
        return Ok(());
    }
    let owner = integer(payload, "user_id", None, Some(1), None)?;
    let Some(scope) =
        tool_archive_records::scope(owner as u64, operation, payload, |bytes| format!("{:x}", Sha256::digest(bytes)))
    else {
        return fail("database_forbidden", "Tool archive escaped its configured scope");
    };
    let owned = if let Some(task) = scope.task {
        session.fetch_one(
            "SELECT 1 FROM storage_generation_attempts a JOIN storage_conversation_turns t              ON t.turn_id=a.turn_id AND t.conversation_id=a.conversation_id              WHERE a.task_id=? AND a.conversation_id=? AND t.user_id=?              AND t.current_attempt_id=a.attempt_id AND a.status='running'",
            &params![task, scope.conversation, owner],
        )?.is_some()
    } else {
        session
            .fetch_one(
                "SELECT 1 FROM storage_conversations WHERE id=? AND user_id=?",
                &params![scope.conversation, owner],
            )?
            .is_some()
    };
    if !owned {
        return fail("database_not_found", "Tool archive owner scope is unavailable");
    }
    Ok(())
}

pub(crate) fn authorize_working_facts(session: &Session<'_>, operation: &str, payload: &Payload) -> OpResult<()> {
    use tofu_contracts::working_facts_records;
    if !working_facts_records::owns(payload) {
        return Ok(());
    }
    let owner = integer(payload, "user_id", None, Some(1), None)?;
    let Some((_, conversation)) = working_facts_records::sqlite_scope(owner as u64, operation, payload, |bytes| {
        format!("{:x}", Sha256::digest(bytes))
    }) else {
        return fail("database_forbidden", "Working facts record escaped its owner or conversation");
    };
    if session
        .fetch_one("SELECT 1 FROM storage_conversations WHERE id = ? AND user_id = ?", &params![conversation, owner])?
        .is_none()
    {
        return fail("database_not_found", "Working facts conversation is unavailable");
    }
    let Ok(admission) = working_facts_records::worker_admission(payload) else {
        return fail("database_forbidden", "Invalid working-fact Worker admission");
    };
    if let Some(admission) = admission {
        let task = admission.task_id();
        crate::ops::turns::require_owner_publication_claim(
            session,
            &admission.attempt_id,
            &task,
            owner,
            &admission.worker_claim,
        )?;
        let attempt = crate::ops::turns::current_main_attempt(
            session,
            owner,
            conversation,
            &admission.turn_id,
            &admission.attempt_id,
            &task,
        )?;
        let tenant = attempt
            .as_ref()
            .and_then(|(config, _, _)| config.as_object())
            .and_then(|config| working_facts_records::attempt_tenant(config, owner as u64, conversation));
        if tenant != Some(None) {
            return fail("database_conflict", "Working facts require the current scope of the running attempt");
        }
    }
    Ok(())
}

pub(crate) fn authorize_acceptance(session: &Session<'_>, operation: &str, payload: &Payload) -> OpResult<()> {
    use tofu_contracts::acceptance_records::{self, Target};
    if !acceptance_records::owns(payload) {
        return Ok(());
    }
    let owner = integer(payload, "user_id", None, Some(1), None)?;
    let Some((_, target)) = acceptance_records::sqlite_scope(owner as u64, operation, payload, |bytes| {
        format!("{:x}", Sha256::digest(bytes))
    }) else {
        return fail("database_forbidden", "Review record escaped its owner or target");
    };
    let owned = match target {
        Target::Artifact(artifact) => {
            let lookup = json!({"artifact_id":artifact,"user_id":owner,"include_content":false});
            let meta = crate::ops::artifacts::artifact_get(session, lookup.as_object().expect("artifact lookup"))?;
            meta["id"] == artifact && meta["source"] != "response_asset"
        }
        Target::Turn { conversation, turn } => session
            .fetch_one(
                "SELECT 1 FROM storage_conversation_turns WHERE user_id=? AND conversation_id=? \
                 AND turn_id=? AND actor='assistant' AND lane_id='main'",
                &params![owner, conversation, turn],
            )?
            .is_some(),
    };
    if !owned {
        return fail("database_not_found", "Review target is unavailable");
    }
    Ok(())
}

pub fn record_get(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    use crate::ops::workflows::text_role;
    if eq_str(map_get(payload, "namespace"), "task_results") {
        if let Some(key) = map_get(payload, "key").as_str().filter(|key| text_role::is_task_id(key)) {
            let owner = integer(payload, "user_id", None, Some(1), None)?;
            if text_role::owned_checkpoint(session, key, owner)?.is_null() {
                return Ok(Value::Null);
            }
        }
    }
    guard_dispatch_namespace(payload)?;
    if eq_str(payload.get("namespace").unwrap_or(&Value::Null), SWARM_RUN_RESULT_NAMESPACE) {
        return crate::ops::workflows::swarm_teardown::get_archive(session, payload);
    }
    record_get_owned(session, payload)
}

/// `_record_get(session, {'namespace': namespace, 'key': key})`.
pub fn record_get_value(session: &Session<'_>, namespace: &str, key: &str) -> OpResult<Value> {
    let mut payload = Map::new();
    payload.insert("namespace".into(), Value::from(namespace));
    payload.insert("key".into(), Value::from(key));
    if namespace == "task_results" {
        return record_get_owned(session, &payload);
    }
    record_get(session, &payload)
}

/// Rebuild the growing arrays of a segmented in-progress task record from
/// its append-only segment records (mirror of TofuDB
/// `task_result::assemble_segments`): versions at or below the head's
/// `_segmented.upto`, payloads placed at absolute `from` indices, a
/// `from == [0, 0, 0]` segment restarting the arrays. Incomplete coverage
/// is corruption, never a partial record.
fn assemble_task_segments(session: &Session<'_>, task_id: &str, value: &mut Map<String, Value>) -> OpResult<()> {
    let integrity = |message: &str| Failure::Storage(StorageError::new("database_integrity", message));
    let Some(marker) = value.get("_segmented").cloned() else {
        return Ok(());
    };
    let upto = marker
        .get("upto")
        .and_then(Value::as_i64)
        .filter(|n| *n >= 0)
        .ok_or_else(|| integrity("Task result segment marker is malformed"))?;
    let declared: Vec<usize> = marker
        .get("lens")
        .and_then(Value::as_array)
        .filter(|lens| lens.len() == 3)
        .ok_or_else(|| integrity("Task result segment marker is malformed"))?
        .iter()
        .map(|value| {
            value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| integrity("Task result segment marker is malformed"))
        })
        .collect::<Result<Vec<usize>, Failure>>()?;
    let prefix = format!("{task_id}:");
    let rows = session.fetch_all(
        "SELECT record_key, value_json FROM storage_records \
         WHERE namespace = 'task_results_segments' AND substr(record_key, 1, ?) = ? \
         ORDER BY record_key",
        &params![prefix.len() as i64, &prefix],
    )?;
    let mut segments: Vec<(i64, Value)> = Vec::new();
    for row in rows {
        let key = row.text("record_key");
        let version: i64 =
            key[prefix.len()..].parse().map_err(|_| integrity("Task result segment key is malformed"))?;
        if version > upto {
            continue;
        }
        let payload = match load_or_decode_error(row.get("value_json")) {
            Ok(value) => value,
            Err(Some(failure)) => return Err(failure),
            Err(None) => return Err(integrity("Stored task result segment is invalid")),
        };
        segments.push((version, payload));
    }
    fn place(target: &mut Vec<Value>, from: usize, items: &[Value]) {
        if target.len() < from + items.len() {
            target.resize(from + items.len(), Value::Null);
        }
        target[from..from + items.len()].clone_from_slice(items);
    }
    let mut rounds: Vec<Value> = Vec::new();
    let mut segs: Vec<Value> = Vec::new();
    let mut msgs: Vec<Value> = Vec::new();
    for (_, payload) in &segments {
        let from = payload
            .get("from")
            .and_then(Value::as_array)
            .ok_or_else(|| integrity("Task result segment origin is malformed"))?;
        let mut from3 = [0usize; 3];
        if from.len() != 3 {
            return Err(integrity("Task result segment origin is malformed"));
        }
        for (slot, value) in from3.iter_mut().zip(from) {
            *slot = value
                .as_i64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| integrity("Task result segment origin is malformed"))?;
        }
        if from3 == [0, 0, 0] {
            rounds.clear();
            segs.clear();
            msgs.clear();
        }
        let items = |field: &str| -> Result<Vec<Value>, Failure> {
            match payload.get(field) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(items)) => Ok(items.clone()),
                Some(_) => Err(integrity("Task result segment payload is malformed")),
            }
        };
        place(&mut rounds, from3[0], &items("rounds")?);
        place(&mut segs, from3[1], &items("segments")?);
        place(&mut msgs, from3[2], &items("messages")?);
    }
    for assembled in [&rounds, &segs, &msgs] {
        if assembled.iter().any(Value::is_null) {
            return Err(integrity("Task result segments are incomplete"));
        }
    }
    if [rounds.len(), segs.len(), msgs.len()] != declared[..] {
        return Err(integrity("Task result segments are incomplete"));
    }
    value.insert("toolRounds".into(), Value::Array(rounds));
    value.insert("segments".into(), Value::Array(segs));
    value.insert("messages_snapshot".into(), Value::Array(msgs));
    value.remove("_segmented");
    Ok(())
}

pub(crate) fn record_get_owned(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let namespace = required_text(payload, "namespace", 128)?;
    if reserved_namespace(&namespace) {
        return protocol("Reserved storage namespace");
    }
    let key = required_text_512(payload, "key")?;
    let assignment = worker_assignments::OwnerScope::for_namespace(&namespace, payload)?;
    if assignment.as_ref().is_some_and(|owner| !owner.accepts_key(&key)) {
        return Ok(Value::Null);
    }
    let row = session.fetch_one(
        "SELECT value_json, version, updated_at_ms FROM storage_records WHERE namespace = ? AND record_key = ?",
        &params![&namespace, &key],
    )?;
    let Some(row) = row else { return Ok(Value::Null) };
    let mut value = load_record_value(&namespace, row.get("value_json"))?;
    if assignment.is_some_and(|owner| !owner.owns(&key, &value)) {
        return Ok(Value::Null);
    }
    if namespace == "task_results" {
        if let Some(object) = value.as_object_mut() {
            assemble_task_segments(session, &key, object)?;
        }
    }
    Ok(json!({
        "value": value,
        "version": row.int("version")?,
        "updated_at_ms": row.int("updated_at_ms")?,
    }))
}

pub fn record_list(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    guard_dispatch_namespace(payload)?;
    record_list_owned(session, payload)
}

fn record_list_owned(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let namespace = required_text(payload, "namespace", 128)?;
    if reserved_namespace(&namespace) {
        return protocol("Reserved storage namespace");
    }
    let prefix = match payload.get("prefix") {
        None => String::new(),
        Some(Value::String(prefix)) if char_len(prefix) <= 512 => prefix.clone(),
        Some(_) => return protocol("Invalid prefix in storage request"),
    };
    let limit = integer(payload, "limit", Some(100), Some(1), Some(1000))?;
    let include_value = match payload.get("include_value") {
        None => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return protocol("include_value must be boolean"),
    };
    let cursor = |key: &str| -> Option<String> {
        match payload.get(key) {
            None => Some(String::new()),
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => None,
        }
    };
    let (after, before) = match (cursor("after_key"), cursor("before_key")) {
        (Some(after), Some(before)) => (after, before),
        _ => return protocol("Invalid record list cursor"),
    };
    let optional_timestamp = |field: &str| -> OpResult<Option<i64>> {
        match payload.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(_) => integer(payload, field, None, Some(0), None).map(Some),
        }
    };
    let updated_at_gte = optional_timestamp("updated_at_gte")?;
    let updated_at_lt = optional_timestamp("updated_at_lt")?;
    if char_len(&after) > 512
        || char_len(&before) > 512
        || (!after.is_empty() && !before.is_empty())
        || (!after.is_empty() && !after.starts_with(&prefix))
        || (!before.is_empty() && !before.starts_with(&prefix))
    {
        return protocol("Invalid record list cursor");
    }
    let escaped = prefix.replace('\\', "\\\\").replace('_', "\\_").replace('%', "\\%");
    let ordered_key = "record_key";
    let boundary = if !after.is_empty() {
        format!(" AND {ordered_key} > ?")
    } else if !before.is_empty() {
        format!(" AND {ordered_key} < ?")
    } else {
        String::new()
    };
    let direction = if !before.is_empty() { "DESC" } else { "ASC" };
    let mut parameters = vec![SqlValue::from(&namespace), SqlValue::from(escaped + "%")];
    if !boundary.is_empty() {
        parameters.push(SqlValue::from(if after.is_empty() { &before } else { &after }));
    }
    let mut updated_at_filters = String::new();
    if let Some(value) = updated_at_gte {
        updated_at_filters.push_str(" AND updated_at_ms >= ?");
        parameters.push(SqlValue::from(value));
    }
    if let Some(value) = updated_at_lt {
        updated_at_filters.push_str(" AND updated_at_ms < ?");
        parameters.push(SqlValue::from(value));
    }
    let assignment_scope = worker_assignments::OwnerScope::for_namespace(&namespace, payload)?
        .map_or_else(String::new, |owner| owner.list_predicate(session, &mut parameters));
    parameters.push(SqlValue::from(limit));
    let scope = "namespace = ? AND record_key LIKE ? ESCAPE '\\' ";
    let value_column = if include_value { "value_json, " } else { "" };
    let rows = session.fetch_all(
        &format!(
            "SELECT record_key, {value_column}version, updated_at_ms FROM storage_records WHERE {scope}{boundary}{updated_at_filters}{assignment_scope} \
             ORDER BY {ordered_key} {direction} LIMIT ?"
        ),
        &parameters,
    )?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let mut item = Map::new();
        item.insert("key".into(), row.require("record_key")?.to_json()?);
        if include_value {
            item.insert("value".into(), load_record_value(&namespace, row.get("value_json"))?);
        }
        item.insert("version".into(), Value::from(row.int("version")?));
        item.insert("updated_at_ms".into(), Value::from(row.int("updated_at_ms")?));
        result.push(Value::Object(item));
    }
    Ok(Value::Array(result))
}

/// `_guard_automation_draft`.
fn guard_automation_draft(session: &Session<'_>, payload: &Payload, writing: bool) -> OpResult<()> {
    let namespace = payload.get("namespace").unwrap_or(&Value::Null);
    require_hashable(namespace)?;
    if let Value::String(text) = namespace {
        if AUTOMATION_ATOMIC_NAMESPACES.contains(&text.as_str()) {
            return protocol("Automation records require their atomic authority");
        }
    }
    if !eq_str(namespace, AUTOMATION_DEFINITION_NAMESPACE) {
        return Ok(());
    }
    let key = required_text_512(payload, "key")?;
    session.lock_key("automation_definition", &key);
    let current = record_get_value(session, AUTOMATION_DEFINITION_NAMESPACE, &key)?;
    let reserved = ["grant", "triggerState", "publicationCommand"];
    if truthy(&current) {
        let value = &current["value"];
        for field in reserved {
            if !attr_get(value, field)?.is_null() {
                return protocol("Published automation definitions require atomic publication");
            }
        }
    }
    if writing {
        if let Some(Value::Object(value)) = payload.get("value") {
            if reserved.iter().any(|field| !map_get(value, field).is_null()) {
                return protocol("Published automation definitions require atomic publication");
            }
        }
    }
    Ok(())
}

/// `_project_task_result_experiment`.
pub fn project_task_result_experiment(value: &Value) -> Value {
    let Value::Object(source) = value else { return value.clone() };
    let mut projected = source.clone();
    let raw_metadata = projected.get("metadata").cloned().unwrap_or(Value::Null);
    let metadata_was_text = raw_metadata.is_string();
    let mut metadata = if let Value::String(text) = &raw_metadata {
        json::loads(text.as_bytes()).unwrap_or(Value::Null)
    } else {
        raw_metadata
    };
    if metadata.is_object() {
        if let Some(clean) = project_usage_container(&metadata) {
            let stored = if metadata_was_text {
                Value::String(String::from_utf8(json::dumps(&clean)).expect("orjson emits UTF-8"))
            } else {
                clean.clone()
            };
            projected.insert("metadata".into(), stored);
            metadata = clean;
        }
    }
    let outcome = if metadata.is_object() { get(&metadata, "costExperiment") } else { &Value::Null };
    let experiment_id = if outcome.is_object() {
        let primary = get(outcome, "experimentId");
        let chosen = if truthy(primary) { primary } else { get(outcome, "experiment_id") };
        str_or_empty(chosen)
    } else {
        String::new()
    };
    if !experiment_id.is_empty() {
        projected.insert("cost_experiment_id".into(), Value::String(truncate(&experiment_id, 128)));
    } else {
        projected.shift_remove("cost_experiment_id");
    }
    Value::Object(projected)
}

/// `_device_policy_commit`: validate registry witnesses and publish
/// policy/lifecycle in one transaction.
pub fn device_policy_commit(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let owner = integer(payload, "owner", None, Some(1), None)?;
    let version = integer(payload, "expected_version", None, Some(0), None)?;
    let (Some(Value::Object(policy)), Some(Value::Array(nodes))) = (payload.get("value"), payload.get("nodes")) else {
        return protocol("Invalid device policy commit");
    };
    if policy.get("owner").and_then(strict_int) != Some(owner) || !(1..=2).contains(&nodes.len()) {
        return protocol("Invalid device policy commit");
    }
    let Some(Value::Bool(check_only)) = payload.get("check_only") else {
        return protocol("Invalid device policy commit mode");
    };
    let check_only = *check_only;
    struct DevicePolicyGuard<'a> {
        node: &'a Map<String, Value>,
        expected: i64,
        state: Option<&'static str>,
    }

    let namespace = "desktop.node.v1";
    let mut guards: BTreeMap<String, DevicePolicyGuard<'_>> = BTreeMap::new();
    for raw_node in nodes {
        let Value::Object(node) = raw_node else {
            return protocol("Invalid device policy witness");
        };
        let node_id = required_text(node, "id", 128)?;
        let Some(credential_val) = node.get("credential") else {
            return protocol("Invalid device policy witness");
        };
        let credential = match credential_val {
            Value::Null => None,
            Value::String(text) => Some(text.as_str()),
            _ => return protocol("Invalid device policy witness"),
        };
        let Some(Value::Bool(active)) = node.get("active") else {
            return protocol("Invalid device policy witness");
        };
        let active = *active;
        if guards.contains_key(&node_id) {
            return protocol("Duplicate device policy witness");
        }
        let expected = integer(node, "version", None, Some(0), None)?;
        let mut state: Option<&'static str> = if active { Some("active") } else { None };
        if let Some(next_row) = node.get("next") {
            if check_only {
                let expected_state = if active { "active" } else { "pending" };
                state = Some(expected_state);
                let ok = match next_row {
                    Value::Object(next_map) if expected != 0 => {
                        next_map.get("state").and_then(Value::as_str) == Some(expected_state)
                            && (expected_state != "active"
                                || (credential.is_some()
                                    && next_map.get("credentialId").and_then(Value::as_str) == credential))
                    }
                    _ => false,
                };
                if !ok {
                    return protocol("Policy-preserving command cannot change active incarnation");
                }
            }
            if next_row.is_null() {
                if expected == 0 {
                    return protocol("Invalid device transition");
                }
            } else {
                let valid = match next_row {
                    Value::Object(next_map) => {
                        next_map.get("owner").and_then(strict_int) == Some(owner)
                            && next_map.get("nodeId").and_then(Value::as_str) == Some(node_id.as_str())
                    }
                    _ => false,
                };
                if !valid {
                    return protocol("Invalid device transition");
                }
            }
        }
        guards.insert(node_id, DevicePolicyGuard { node, expected, state });
    }
    for (node_id, DevicePolicyGuard { node, expected, state }) in guards {
        let key = format!("{owner}:{node_id}");
        session.lock_key("record", &format!("{namespace}:{key}"));
        let mut get_payload = Map::new();
        get_payload.insert("namespace".into(), Value::from(namespace));
        get_payload.insert("key".into(), Value::from(key.as_str()));
        let row = record_get_owned(session, &get_payload)?;
        let has_row = truthy(&row);
        let actual = if has_row { row["version"].as_i64().unwrap_or(0) } else { 0 };
        let empty = empty_object();
        let value = if has_row { &row["value"] } else { &empty };
        let cred_expected = node.get("credential").unwrap_or(&Value::Null);
        if actual != expected
            || !py_eq(attr_get(value, "credentialId")?, cred_expected)
            || (has_row
                && (!py_eq(attr_get(value, "owner")?, &Value::from(owner))
                    || !py_eq(attr_get(value, "nodeId")?, &Value::String(node_id.clone()))))
            || match state {
                Some(expected_state) => !py_eq(attr_get(value, "state")?, &Value::String(expected_state.into())),
                None => false,
            }
        {
            return fail("database_conflict", "Device incarnation changed");
        }
        if let Some(next_val) = node.get("next") {
            let mut update = Map::new();
            update.insert("namespace".into(), Value::from(namespace));
            update.insert("key".into(), Value::from(key.as_str()));
            update.insert("expected_version".into(), Value::from(expected));
            if next_val.is_null() {
                let deleted = record_delete_owned(session, &update)?;
                if !truthy(&deleted["deleted"]) {
                    return fail("database_conflict", "Device incarnation changed");
                }
            } else {
                update.insert("value".into(), next_val.clone());
                record_put_owned(session, &update)?;
            }
        }
    }
    if check_only {
        let policy_namespace = "desktop.device_policy.v1";
        session.lock_key("record", &format!("{policy_namespace}:{owner}"));
        let mut get_payload = Map::new();
        get_payload.insert("namespace".into(), Value::from(policy_namespace));
        get_payload.insert("key".into(), Value::from(owner.to_string()));
        let current = record_get_owned(session, &get_payload)?;
        let has_current = truthy(&current);
        let current_version = if has_current { current["version"].as_i64().unwrap_or(0) } else { 0 };
        if version != current_version
            || (has_current && !py_eq(attr_get(&current["value"], "owner")?, &Value::from(owner)))
        {
            return fail("database_conflict", "Device policy changed");
        }
        return Ok(json!({"version": version}));
    }
    let mut put_payload = Map::new();
    put_payload.insert("namespace".into(), Value::from("desktop.device_policy.v1"));
    put_payload.insert("key".into(), Value::from(owner.to_string()));
    put_payload.insert("expected_version".into(), Value::from(version));
    put_payload.insert("value".into(), Value::Object(policy.clone()));
    record_put_owned(session, &put_payload)
}

fn record_approve_channel_item(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if payload.keys().any(|key| !matches!(key.as_str(), "namespace" | "user_id" | "channels_approval")) {
        return protocol("Invalid channel approval request");
    }
    let owner = integer(payload, "user_id", None, Some(1), None)?;
    let Some(approval) = payload["channels_approval"].as_object() else {
        return protocol("Invalid channel approval");
    };
    let item_id = required_text_512(approval, "item_id")?;
    let Some(item) = approval.get("item").and_then(Value::as_object) else {
        return protocol("Invalid outbox item");
    };
    let Some(thread) = approval.get("thread").and_then(Value::as_object) else {
        return protocol("Invalid outbox thread");
    };
    let thread_id = required_text_512(item, "thread")?;
    let previous = integer(approval, "previous_queue_seq", None, Some(0), None)?;
    let item_version = integer(approval, "item_version", None, Some(1), None)?;
    let position = integer(item, "queueSeq", None, Some(1), None)?;
    if item_id.contains('/')
        || position <= previous
        || item.get("id").and_then(Value::as_str) != Some(&item_id)
        || item.get("state").and_then(Value::as_str) != Some("queued")
        || thread.get("key").and_then(Value::as_str) != Some(&thread_id)
        || thread.get("outboxSeq").and_then(Value::as_i64) != Some(position)
    {
        return protocol("Invalid queued channel approval");
    }
    let namespace = "channels.v1";
    let base = format!("u{owner}");
    let index_key = |sequence| format!("{base}/outbox-active/{thread_id}/{sequence:020}-{item_id}");
    let put = |key: String, value: Value, version: i64| {
        let payload = json!({"namespace":namespace,"key":key,"value":value,"expected_version":version});
        record_put_owned(session, payload.as_object().expect("record mutation is an object"))
    };
    put(
        format!("{base}/thread/{thread_id}"),
        Value::Object(thread.clone()),
        integer(approval, "thread_version", None, Some(0), None)?,
    )?;
    let receipt = put(format!("{base}/outbox/{item_id}"), Value::Object(item.clone()), item_version)?;
    put(index_key(position), json!({"itemId":item_id}), 0)?;
    let old_index = json!({"namespace":namespace,"key":index_key(previous)});
    record_delete_owned(session, old_index.as_object().expect("record mutation is an object"))?;
    Ok(receipt)
}

mod discovery_birth;
mod discovery_publication;
mod ideate_map;
mod survey_map;

fn put_research_resume(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let owner = crate::payload::integer(payload, "user_id", None, Some(1), None)?;
    let publication = payload.get("publication_pair");
    let budgeted = payload.get("expected_version").and_then(Value::as_str)
        == Some(tofu_contracts::research_discovery::publication_protocol());
    let expected_protocol = if budgeted && publication.is_some() {
        tofu_contracts::research_discovery::publication_protocol()
    } else if publication.is_some() {
        tofu_contracts::research_discovery::legacy_publication_protocol()
    } else {
        tofu_contracts::research_discovery::acknowledged_publication_protocol()
    };
    let key = required_text_512(payload, "key")?;
    let index_version = crate::payload::integer(payload, "research_resume_index_version", None, Some(0), None)?;
    let Some(record) = payload.get("value").and_then(Value::as_object) else {
        return protocol("Research resume requires a terminal record");
    };
    let task = required_text(record, "task_id", 160)?;
    let Some(created_at) =
        record.get("created_at").and_then(Value::as_u64).and_then(|value| 9_999_999_999_999u64.checked_sub(value))
    else {
        return protocol("Invalid Research resume timestamp");
    };
    if payload["namespace"] != "research.runs.v1"
        || key != format!("{owner}:{task}")
        || !task.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        || !matches!(record.get("status").and_then(Value::as_str), Some("done" | "degraded"))
        || record.get("published_resume_v1") != Some(&Value::Bool(true))
        || payload.get("expected_version").and_then(Value::as_str) != Some(expected_protocol)
    {
        return protocol("Invalid Research resume identity or version");
    }
    let budget_key = format!("{owner}:{:x}", Sha256::digest(task.as_bytes()));
    if budgeted {
        discovery_publication::verify(session, owner as u64, &task, &payload["value"])?;
    } else if !record_get_value(session, tofu_contracts::research_discovery::BUDGETS, &budget_key)?.is_null() {
        return fail("database_conflict", "Research recovery has a retained budget binding");
    }
    let mut summary = Map::new();
    for field in
        ["schema_version", "task_id", "direction", "lang", "status", "created_at", "updated_at", "research_progress"]
    {
        summary.insert(field.to_owned(), record.get(field).cloned().unwrap_or(Value::Null));
    }
    let record_version = crate::payload::integer(payload, "research_resume_record_version", None, Some(1), None)?;
    let mut record = payload.clone();
    record.insert("expected_version".to_owned(), json!(record_version));
    let result = record_put_owned(session, &record)?;
    let index = json!({
        "namespace":"research.run_index.v1","key":format!("{owner}:{created_at:013}:{task}"),
        "expected_version":index_version,"value":summary,
    });
    let index = record_put_owned(session, index.as_object().expect("research index payload"))?;
    if let Some(pair) = publication {
        let terminal = &payload["value"];
        let Some(rows) = pair.as_array() else {
            return protocol("Invalid research publication rows");
        };
        let Some(lang) = terminal["lang"].as_str() else {
            return protocol("Invalid terminal research language");
        };
        if rows.iter().any(|row| {
            row["meta"]["direction"] != terminal["direction"]
                || row["lang_key"].as_str().and_then(|key| key.split_once(':')).map(|(_, language)| language)
                    != Some(lang)
        }) {
            return protocol("Research publication does not belong to the terminal record");
        }
        let artifacts = crate::ops::research::publish_artifact_pair(session, owner, pair)?;
        return Ok(json!([result, index, artifacts[0], artifacts[1]]));
    }
    Ok(json!([result, index]))
}

pub fn record_put(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if payload.contains_key(tofu_contracts::coordinator_deadline::RECOVERY) {
        return crate::ops::turns::coordinator_deadline::recover(session, payload);
    }
    if payload.contains_key(tofu_contracts::coordinator_deadline::DELIVERY) {
        return crate::ops::turns::coordinator_deadline::deliver(session, payload);
    }
    if payload.contains_key(tofu_contracts::coordinator_board::WRITE) {
        return crate::ops::turns::coordinator_board::commit(session, payload);
    }
    if payload.contains_key(scheduled_compaction::CLAIM) {
        return claim_scheduled_compaction(session, payload);
    }
    if payload.get("namespace").and_then(Value::as_str) == Some(scheduled_compaction::NAMESPACE)
        && (payload.get("expected_version").and_then(Value::as_u64) != Some(0)
            || payload.get("value").is_some_and(|value| value.get("claim").is_some()))
    {
        return protocol("Only a fenced worker can update a scheduled compaction marker");
    }
    if payload.get("namespace").and_then(Value::as_str) == Some(tofu_contracts::desktop_pairing::RECORDS)
        && payload.contains_key(tofu_contracts::desktop_pairing::REPLACE)
    {
        return crate::ops::desktop_pairing::replace(session, payload);
    }
    if payload.get("namespace").and_then(Value::as_str) == Some(tofu_contracts::desktop_pairing::RECORDS)
        && payload.contains_key(tofu_contracts::desktop_pairing::DETACH)
    {
        return crate::ops::desktop_pairing::detach(session, payload);
    }
    if payload.get("namespace").and_then(Value::as_str) == Some(tofu_contracts::desktop_pairing::RECORDS)
        && payload.contains_key(tofu_contracts::desktop_pairing::REDEEM)
    {
        return crate::ops::desktop_pairing::redeem(session, payload);
    }
    if matches!(
        payload.get("expected_version").and_then(Value::as_str),
        Some(
            tofu_contracts::research_discovery_birth::BIRTH_PROTOCOL
                | tofu_contracts::research_discovery_birth::HARVEST_PROTOCOL
        )
    ) {
        return discovery_birth::transition(session, payload);
    }
    if payload.get("expected_version").and_then(Value::as_str) == Some(tofu_contracts::research_survey_map::PROTOCOL) {
        return survey_map::transition(session, payload);
    }
    if payload.get("expected_version").and_then(Value::as_str) == Some(tofu_contracts::research_ideate::PROTOCOL) {
        return ideate_map::transition(session, payload);
    }
    if payload.get("expected_version").and_then(Value::as_str)
        == Some(tofu_contracts::research_discovery_birth::SEEDS_PROTOCOL)
    {
        return discovery_birth::commit_seeds(session, payload);
    }
    use tofu_contracts::research_review_dispatch::{protocol as review_protocol, scoped_task, DispatchCommand};
    if payload.get("expected_version").and_then(Value::as_str) == Some(review_protocol()) {
        let owner = crate::payload::integer(payload, "user_id", None, Some(1), None)? as u64;
        let key = required_text_512(payload, "key")?;
        let Some(task) = scoped_task(owner, &key) else {
            return fail("database_forbidden", "Research review record escaped the configured owner");
        };
        if payload.get("namespace").and_then(Value::as_str) != Some(tofu_contracts::research_discovery::RUNS) {
            return protocol("Research review requires the discovery record namespace");
        }
        let Some(command) = payload
            .get("research_review")
            .and_then(|value| serde_json::from_value::<DispatchCommand>(value.clone()).ok())
        else {
            return protocol("Invalid Research review transition");
        };
        return discovery_publication::transition_review(session, owner, task, command);
    }
    if payload.contains_key("research_resume_index_version") {
        return put_research_resume(session, payload);
    }
    let namespace = payload.get("namespace").unwrap_or(&Value::Null);
    if eq_str(namespace, "channels.v1") && payload.contains_key("channels_approval") {
        return record_approve_channel_item(session, payload);
    }
    if eq_str(namespace, SWARM_MAILBOX_NAMESPACE) {
        return crate::ops::workflows::swarm_teardown::put_mailbox(session, payload);
    }
    if eq_str(namespace, SWARM_RUN_RESULT_NAMESPACE) {
        return crate::ops::workflows::swarm_teardown::put_archive(session, payload);
    }
    guard_dispatch_namespace(payload)?;
    guard_automation_draft(session, payload, true)?;
    record_put_owned(session, payload)
}

fn claim_scheduled_compaction(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let Some(claim) = scheduled_compaction::MarkerClaim::parse(payload) else {
        return protocol("Invalid scheduled compaction claim");
    };
    let key = format!("{}:{:x}", claim.owner, Sha256::digest(claim.conversation.as_bytes()));
    if session.sqlite_connection().is_none() || payload.get("key").and_then(Value::as_str) != Some(key.as_str()) {
        return fail("database_forbidden", "Scheduled compaction claim escaped its SQLite authority");
    }
    let Ok(owner) = i64::try_from(claim.owner) else {
        return protocol("Invalid scheduled compaction owner");
    };
    let task = format!("conversation-attempt:{}", claim.attempt);
    crate::ops::turns::require_owner_publication_claim(session, claim.attempt, &task, owner, claim.worker_claim)?;
    if crate::ops::turns::current_main_attempt(session, owner, claim.conversation, claim.turn, claim.attempt, &task)?
        .is_none()
    {
        return fail("database_conflict", "Scheduled compaction needs the current running Turn");
    }
    let namespace = scheduled_compaction::NAMESPACE;
    session.lock_key("record", &format!("{namespace}:{key}"));
    let current = record_get_owned(session, payload)?;
    if current["version"].as_u64() != Some(claim.version) || current.get("value") != Some(claim.expected) {
        return fail("database_conflict", "Scheduled compaction marker changed");
    }
    if scheduled_compaction_applying(session, claim.expected, &key)? {
        return fail("database_conflict", "Scheduled compaction is already applying");
    }
    let put = json!({
        "namespace": namespace, "key": key,
        "value": claim.claimed_value(), "expected_version": claim.version,
    });
    record_put_owned(session, put.as_object().expect("scheduled compaction put"))
}

fn scheduled_compaction_applying(session: &Session<'_>, marker: &Value, key: &str) -> OpResult<bool> {
    let claim = match scheduled_compaction::LiveClaim::from_marker(marker) {
        Ok(Some(claim)) => claim,
        Ok(None) => return Ok(false),
        Err(detail) => return protocol(detail),
    };
    let expected_key = format!("{}:{:x}", claim.owner, Sha256::digest(claim.conversation.as_bytes()));
    if key != expected_key {
        return protocol("Scheduled compaction claim key does not match its conversation");
    }
    let Ok(owner) = i64::try_from(claim.owner) else {
        return protocol("Invalid scheduled compaction owner");
    };
    let task = format!("conversation-attempt:{}", claim.attempt);
    let proof = json!({"worker_id":claim.worker,"fencing_token":claim.token});
    if !crate::ops::turns::owner_worker_can_settle(session, claim.attempt, &task, owner, &proof)? {
        return Ok(false);
    }
    Ok(crate::ops::turns::current_main_attempt(session, owner, claim.conversation, claim.turn, claim.attempt, &task)?
        .is_some())
}

pub(crate) fn record_put_owned(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let namespace = required_text(payload, "namespace", 128)?;
    if reserved_namespace(&namespace) {
        return protocol("Reserved storage namespace");
    }
    let key = required_text_512(payload, "key")?;
    let mut value = payload.get("value").cloned().unwrap_or(Value::Null);
    let assignment = worker_assignments::OwnerScope::for_namespace(&namespace, payload)?;
    if assignment.as_ref().is_some_and(|owner| !owner.owns(&key, &value)) {
        return fail("database_forbidden", "Worker assignment escaped its owner scope");
    }
    if namespace == "task_results" {
        if crate::ops::workflows::text_role::is_task_id(&key) {
            return protocol("Orchestration role records require the workflow authority");
        }
        value = project_task_result_experiment(&value);
        let user_id = if value.is_object() { Some(get(&value, "user_id")) } else { None };
        if worker_root_for_task(session, &key, user_id)?.is_some() {
            return protocol("Durable invocation writes require task_results.checkpoint");
        }
    }
    let encoded = if namespace == "task_results" { encoded_task_result_document(&value)? } else { dump(&value)? };
    let now = now_ms();
    session.lock_key("record", &format!("{namespace}:{key}"));
    if namespace == "task_results" {
        guard_child_record(session, &key, Some(&value))?;
    }
    let select_current = if assignment.is_some() {
        "SELECT version, value_json FROM storage_records WHERE namespace = ? AND record_key = ?"
    } else {
        "SELECT version FROM storage_records WHERE namespace = ? AND record_key = ?"
    };
    let current = session.fetch_one(select_current, &params![&namespace, &key])?;
    if let (Some(owner), Some(row)) = (&assignment, &current) {
        if !owner.owns(&key, &load(row.get("value_json"))?) {
            return fail("database_forbidden", "Worker assignment escaped its owner scope");
        }
    }
    let expected = expected_version(payload)?;
    let actual = match current {
        Some(row) => row.int("version")?,
        None => 0,
    };
    if expected.is_some_and(|expected| expected != actual) {
        return fail("database_conflict", "Storage record version conflict");
    }
    use tofu_contracts::coordinator_report;
    if let Some(flag) = payload.get(coordinator_report::mark_read_flag()) {
        let owner = payload.get("user_id").and_then(Value::as_u64).unwrap_or(0);
        if flag != &Value::Bool(true)
            || owner == 0
            || !coordinator_report::owned_read_update(owner, payload, |path| {
                format!("{:x}", Sha256::digest(path.as_bytes()))
            })
        {
            return fail("database_forbidden", "Invalid Coordinator report acknowledgement");
        }
        let head = record_get_value(session, &namespace, &key)?;
        if !coordinator_report::advances_read_pointer(&head["value"], &value) {
            return fail("database_forbidden", "Coordinator report acknowledgement changed stored evidence");
        }
        session.hint_conversation_change(
            owner as i64,
            value["scope"]["coordinatorId"].as_str().expect("validated report Coordinator"),
        );
    }
    if let Some(flag) = payload.get(coordinator_report::create_link_flag()) {
        let owner = payload.get("user_id").and_then(Value::as_u64).unwrap_or(0);
        if flag != &Value::Bool(true)
            || owner == 0
            || !coordinator_report::owned_link_create(owner, payload, |scope| {
                format!("{:x}", Sha256::digest(scope.as_bytes()))
            })
        {
            return fail("database_forbidden", "Invalid Coordinator report link");
        }
        let project = value["projectPath"].as_str().expect("validated project path");
        let binding_key = format!("{owner}:{:x}", Sha256::digest(project.as_bytes()));
        let binding = record_get_value(session, "project.coordination.binding.v1", &binding_key)?;
        if binding["value"]["user_id"].as_u64() != Some(owner)
            || binding["value"]["projectPath"] != value["projectPath"]
            || binding["value"]["conversationId"] != value["coordinatorId"]
        {
            return fail("database_forbidden", "Coordinator report link requires the current binding");
        }
        let turn_query = json!({
            "user_id": owner, "conversation_id": value["coordinatorId"],
            "turn_id": value["reportTurnId"], "include_projection": false,
        });
        let turn = crate::ops::turns::read::turn_get(session, turn_query.as_object().expect("Turn query object"))?;
        if !coordinator_report::is_report_turn(&turn) {
            return fail("database_forbidden", "Coordinator report link requires an owned report Turn");
        }
    }
    let version = actual + 1;
    session.execute(UPSERT_RECORD_SQL, &params![&namespace, &key, encoded, version, now])?;
    Ok(json!({"key": key, "version": version, "updated_at_ms": now}))
}

pub fn record_delete(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    guard_dispatch_namespace(payload)?;
    guard_automation_draft(session, payload, false)?;
    record_delete_owned(session, payload)
}

pub(crate) fn record_delete_owned(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let namespace = required_text(payload, "namespace", 128)?;
    if namespace == SWARM_MAILBOX_NAMESPACE {
        return protocol("Mailbox deletion requires its retention owner");
    }
    if namespace == SWARM_RUN_RESULT_NAMESPACE {
        let key = required_text_512(payload, "key")?;
        session.lock_key("record", &format!("{namespace}:{key}"));
        let current = record_get_owned(session, payload)?;
        if truthy(&current)
            && (attr_get(&current["value"], "sealedByTeardown")? == &Value::Bool(true)
                || current["value"]["swarmRunId"]
                    .as_str()
                    .and_then(tofu_contracts::swarm_native_dispatch::native_run_digest)
                    .is_some())
        {
            return fail("database_conflict", "Swarm archive is sealed");
        }
    }
    if namespace == "task_results" {
        let key = required_text_512(payload, "key")?;
        if crate::ops::workflows::text_role::is_task_id(&key) || worker_root_for_task(session, &key, None)?.is_some() {
            return protocol("Durable invocation deletion requires its domain owner");
        }
        guard_child_record(session, &key, None)?;
    }
    if reserved_namespace(&namespace) {
        return protocol("Reserved storage namespace");
    }
    let key = required_text_512(payload, "key")?;
    if namespace == "desktop.node.v1" {
        session.lock_key("record", &format!("{namespace}:{key}"));
    }
    if namespace == tofu_contracts::worker_assignment::NAMESPACE {
        session.lock_key("record", &format!("{namespace}:{key}"));
        if record_get_owned(session, payload)?.is_null() {
            return Ok(json!({"deleted":false}));
        }
    }
    let expected = expected_version(payload)?;
    if let Some(expected_value) = payload.get("expected_value") {
        let Some(version) = expected.filter(|version| *version > 0) else {
            return protocol("Conditional storage record deletion requires a positive version");
        };
        session.lock_key("record", &format!("{namespace}:{key}"));
        let current = session.fetch_one(
            "SELECT version, value_json FROM storage_records WHERE namespace = ? AND record_key = ?",
            &params![&namespace, &key],
        )?;
        let Some(current) = current else {
            return Ok(json!({"deleted":false}));
        };
        let raw = current.get("value_json");
        if current.int("version")? != version || load(raw)? != *expected_value {
            return fail("database_conflict", "Storage record witness conflict");
        }
        if namespace == scheduled_compaction::NAMESPACE && scheduled_compaction_applying(session, expected_value, &key)?
        {
            return Ok(json!({"deleted":false,"applying":true}));
        }
        // Compare the observed storage value in the write itself, including
        // when a delete/recreate has reused the same version.
        if session.execute(
            "DELETE FROM storage_records WHERE namespace = ? AND record_key = ? AND version = ? AND value_json = ?",
            &params![&namespace, &key, version, raw],
        )? == 0
        {
            return fail("database_conflict", "Storage record witness conflict");
        }
        return Ok(json!({"deleted":true}));
    }
    if namespace == scheduled_compaction::NAMESPACE {
        session.lock_key("record", &format!("{namespace}:{key}"));
        let row = record_get_owned(session, payload)?;
        if row["value"].get("claim").is_some() {
            return protocol("Claimed scheduled compaction requires an exact cancellation witness");
        }
    }
    let count = match expected {
        None => session.execute(
            "DELETE FROM storage_records WHERE namespace = ? AND record_key = ?",
            &params![&namespace, &key],
        )?,
        Some(expected) => {
            let count = session.execute(
                "DELETE FROM storage_records WHERE namespace = ? AND record_key = ? AND version = ?",
                &params![&namespace, &key, expected],
            )?;
            if count == 0 {
                let current = session.fetch_one(
                    "SELECT version FROM storage_records WHERE namespace = ? AND record_key = ?",
                    &params![&namespace, &key],
                )?;
                if current.is_some() {
                    return fail("database_conflict", "Storage record version conflict");
                }
            }
            count
        }
    };
    Ok(json!({"deleted": count > 0}))
}

/// Optional boolean flag with a `False` default.
fn bool_flag(payload: &Payload, key: &str, message: &str) -> OpResult<bool> {
    match payload.get(key) {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => protocol(message),
    }
}

/// `metadata` decoded from text when needed; malformed text maps to `fallback`.
fn metadata_mapping(metadata: &Value) -> Option<Value> {
    match metadata {
        Value::String(text) => json::loads(text.as_bytes()).ok(),
        other => Some(other.clone()),
    }
}

pub fn task_results_replay_get(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    replay_task_result(session, payload, false)
}

fn replay_task_result(session: &Session<'_>, payload: &Payload, headless: bool) -> OpResult<Value> {
    let key = required_text_512(payload, "key")?;
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let blocking_chat_scope = payload.contains_key(blocking_chat::REPLAY_SCOPE);
    if blocking_chat_scope && (map_get(payload, blocking_chat::REPLAY_SCOPE) != true || !blocking_chat::replay(payload))
    {
        return protocol("Invalid blocking completion replay");
    }
    let include_terminal_payload =
        bool_flag(payload, "include_terminal_payload", "include_terminal_payload must be boolean")?;
    let include_metadata = bool_flag(payload, "include_metadata", "include_metadata must be boolean")?;
    let row = session.fetch_one(
        "SELECT value_json, version, updated_at_ms FROM storage_records WHERE namespace=? AND record_key=?",
        &params!["task_results", &key],
    )?;
    let Some(row) = row else { return Ok(Value::Null) };
    let value = match load_or_decode_error(row.get("value_json")) {
        Ok(value) => value,
        Err(Some(failure)) => return Err(failure),
        Err(None) => return fail("database_integrity", "Stored task result is invalid"),
    };
    let Some(stored) = value.as_object() else {
        return fail("database_integrity", "Stored task result is not an object");
    };
    if blocking_chat_scope
        && (map_get(stored, blocking_chat::RECORD_SCOPE) != true
            || map_get(stored, "task_id").as_str() != Some(key.as_str())
            || map_get(stored, "user_id").as_i64() != Some(user_id)
            || map_get(stored, "conv_id") != "")
    {
        return Ok(Value::Null);
    }
    let raw_user_id = map_get(stored, "user_id");
    let row_user_id = if raw_user_id.is_boolean() {
        0
    } else {
        match int_or_zero(raw_user_id) {
            Ok(user) => user,
            Err(()) => return Ok(Value::Null),
        }
    };
    if row_user_id != user_id {
        return Ok(Value::Null);
    }
    let task_id_value = map_get(stored, "task_id");
    let stored_task_id = if truthy(task_id_value) { json::python_str(task_id_value) } else { key.clone() };
    if stored_task_id != key {
        return fail("database_integrity", "Stored task-result identity is invalid");
    }
    if headless && !tofu_contracts::headless_client_sqlite::owns_standalone_task(&value, &key, user_id as u64) {
        return Ok(Value::Null);
    }
    let fields: &[&str] =
        if include_terminal_payload { &["metadata", "error", "content", "thinking"] } else { &["metadata", "error"] };
    let Value::Object(value) = hydrated_task_result_value(value, Some(fields))? else {
        return fail("database_integrity", "Stored task result is not an object");
    };
    let metadata = metadata_mapping(map_get(&value, "metadata")).unwrap_or_else(empty_object);
    let metadata = match metadata {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let replay_metadata = if include_metadata {
        metadata
    } else {
        let mut selected = Map::new();
        for field in ["finishReason", "model", "requestId"] {
            if let Some(item) = metadata.get(field) {
                selected.insert(field.into(), item.clone());
            }
        }
        selected
    };
    let clocks = (int_or_zero(map_get(&value, "created_at")), int_or_zero(map_get(&value, "completed_at")));
    let (Ok(created_at), Ok(completed_at)) = clocks else {
        return fail("database_integrity", "Stored task-result clocks are invalid");
    };
    if map_get(&value, "created_at").is_boolean() || map_get(&value, "completed_at").is_boolean() {
        return fail("database_integrity", "Stored task-result clocks are invalid");
    }
    let status = map_get(&value, "status");
    let mut result = json!({
        "task_id": key,
        "conv_id": str_or_empty(map_get(&value, "conv_id")),
        "user_id": row_user_id,
        "status": if truthy(status) { json::python_str(status) } else { "running".to_owned() },
        "error": map_get(&value, "error").clone(),
        "metadata": Value::Object(replay_metadata),
        "created_at": created_at,
        "completed_at": completed_at,
        "version": row.int("version")?,
        "updated_at_ms": row.int("updated_at_ms")?,
    });
    if include_terminal_payload {
        let or_empty = |field: &str| {
            let item = map_get(&value, field);
            if truthy(item) {
                item.clone()
            } else {
                Value::from("")
            }
        };
        result["content"] = or_empty("content");
        result["thinking"] = or_empty("thinking");
    }
    Ok(result)
}

pub fn task_results_headless_replay_page(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let Ok(request) =
        serde_json::from_value::<tofu_contracts::headless_client_sqlite::ReplayPage>(Value::Object(payload.clone()))
    else {
        return protocol("Invalid headless task replay page");
    };
    if !request.valid_for(request.user_id) {
        return protocol("Invalid headless task replay page");
    }
    let key = &request.key;
    let selection = Payload::from_iter([("key".into(), json!(key)), ("user_id".into(), json!(request.user_id))]);
    let record = replay_task_result(session, &selection, true)?;
    if record.is_null() {
        return Ok(record);
    }
    let bounds_req = Payload::from_iter([("task_id".into(), json!(key))]);
    let bounds = super::events::event_bounds(session, &bounds_req)?;
    let rows = if let Some(after) = request.after_sequence(&bounds) {
        let page = Payload::from_iter([
            ("task_id".into(), json!(key)),
            ("after_sequence".into(), json!(after)),
            ("limit".into(), json!(request.limit)),
        ]);
        super::events::event_list(session, &page)?
    } else {
        Value::Array(Vec::new())
    };
    Ok(json!({"record":record,"bounds":bounds,"events":rows}))
}

/// Optional bounded text filter: `None` when absent/null.
fn optional_filter(payload: &Payload, key: &str, maximum: usize, message: &str) -> OpResult<Option<String>> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() && char_len(text) <= maximum => Ok(Some(text.clone())),
        Some(_) => protocol(message),
    }
}

fn optional_integer(payload: &Payload, key: &str) -> OpResult<Option<i64>> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => Ok(Some(integer(payload, key, None, Some(if key == "user_id" { 1 } else { 0 }), None)?)),
    }
}

pub fn task_results_summary_list(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let status = optional_filter(payload, "status", 64, "Invalid status in storage request")?;
    let conv_id = optional_filter(payload, "conv_id", 512, "Invalid conv_id in storage request")?;
    let user_id = optional_integer(payload, "user_id")?;
    let completed_before_ms = optional_integer(payload, "completed_before_ms")?;
    let limit = integer(payload, "limit", Some(100), Some(1), Some(1000))?;
    let scan_limit = integer(payload, "scan_limit", Some(1000), Some(1), Some(10_000))?;
    let order_value = payload.get("order_by").unwrap_or(&Value::Null);
    let order_by = if truthy(order_value) { json::python_str(order_value) } else { "created_at_desc".to_owned() };
    if !["created_at_desc", "completed_at_asc", "updated_at_asc"].contains(&order_by.as_str()) {
        return protocol("Invalid task-result summary order");
    }
    let page_size = 8i64;
    let mut after_key = match payload.get("after_key") {
        None => String::new(),
        Some(Value::String(text)) if char_len(text) <= 1024 => text.clone(),
        Some(_) => return protocol("Invalid task recovery cursor"),
    };
    let mut scanned = 0i64;
    let mut invalid = 0i64;
    let mut summaries: Vec<(i64, i64, i64, String, Value)> = Vec::new();
    let mut exhausted = false;
    let prefilter_sql = if conv_id.is_some() { " AND instr(value_json, ?) > 0" } else { "" };
    let sql = format!(
        "SELECT record_key, value_json, version, updated_at_ms FROM storage_records WHERE namespace=? AND record_key>? \
         {prefilter_sql} ORDER BY record_key LIMIT ?"
    );
    while scanned < scan_limit {
        let mut parameters = vec![SqlValue::from("task_results"), SqlValue::from(&after_key)];
        if let Some(conv_id) = &conv_id {
            parameters.push(SqlValue::from(conv_id));
        }
        parameters.push(SqlValue::from(page_size.min(scan_limit - scanned)));
        let rows = session.fetch_all(&sql, &parameters)?;
        if rows.is_empty() {
            exhausted = true;
            break;
        }
        for row in rows {
            after_key = column_str(row.get("record_key"));
            scanned += 1;
            let value = match load_or_decode_error(row.get("value_json")) {
                Ok(value) => value,
                Err(Some(failure)) => return Err(failure),
                Err(None) => {
                    invalid += 1;
                    continue;
                }
            };
            let Value::Object(value) = value else {
                invalid += 1;
                continue;
            };
            let row_status = str_or_empty(map_get(&value, "status"));
            let row_conv_id = str_or_empty(map_get(&value, "conv_id"));
            let Ok(row_user_id) = int_or_zero(map_get(&value, "user_id")) else {
                invalid += 1;
                continue;
            };
            let (Ok(created_at), Ok(completed_at)) =
                (int_or_zero(map_get(&value, "created_at")), int_or_zero(map_get(&value, "completed_at")))
            else {
                invalid += 1;
                continue;
            };
            if status.as_ref().is_some_and(|status| &row_status != status)
                || conv_id.as_ref().is_some_and(|conv| &row_conv_id != conv)
                || user_id.is_some_and(|user| row_user_id != user)
                || completed_before_ms.is_some_and(|before| completed_at == 0 || completed_at >= before)
            {
                continue;
            }
            let task_value = map_get(&value, "task_id");
            let task_id = if truthy(task_value) { json::python_str(task_value) } else { after_key.clone() };
            let updated_at_ms = row.int("updated_at_ms")?;
            summaries.push((
                created_at,
                completed_at,
                updated_at_ms,
                after_key.clone(),
                json!({
                    "key": after_key,
                    "task_id": task_id,
                    "conv_id": row_conv_id,
                    "user_id": row_user_id,
                    "status": row_status,
                    "created_at": created_at,
                    "completed_at": completed_at,
                    "version": row.int("version")?,
                    "updated_at_ms": updated_at_ms,
                }),
            ));
        }
    }
    match order_by.as_str() {
        "created_at_desc" => summaries.sort_by(|a, b| (b.0, &b.3).cmp(&(a.0, &a.3))),
        "completed_at_asc" => summaries.sort_by(|a, b| (a.1, &a.3).cmp(&(b.1, &b.3))),
        _ => summaries.sort_by(|a, b| (a.2, &a.3).cmp(&(b.2, &b.3))),
    }
    let records: Vec<Value> = summaries.into_iter().take(limit as usize).map(|item| item.4).collect();
    Ok(json!({"records": records, "scanned": scanned, "invalid": invalid, "capped": !exhausted}))
}

/// `_project_cost_experiment_candidate` -> (candidate, invalid-row bit).
/// `(completed_at, task_id, conv_id, outcome)` of one cost-experiment match.
type CostCandidate = (i64, String, String, Value);

fn project_cost_experiment_candidate(
    row: &crate::session::Row,
    cutoff: i64,
    experiment_id: &str,
    experiment_id_ascii: bool,
) -> OpResult<(Option<CostCandidate>, bool)> {
    let updated = match row.get("updated_at_ms") {
        SqlValue::Null => Some(0),
        value if !value.truthy() => Some(0),
        value => value.as_int(),
    };
    let Some(updated) = updated else { return Ok((None, true)) };
    if updated < cutoff {
        return Ok((None, false));
    }
    let raw = row.get("value_json");
    match raw {
        SqlValue::Text(text) if !text.contains(experiment_id) => return Ok((None, false)),
        SqlValue::Blob(bytes) if experiment_id_ascii && !contains_bytes(bytes, experiment_id.as_bytes()) => {
            return Ok((None, false));
        }
        _ => {}
    }
    let value = match load(raw).and_then(|value| hydrated_task_result_value(value, Some(&["metadata"]))) {
        Ok(value) => value,
        Err(Failure::Sqlite(error)) => return Err(Failure::Sqlite(error)),
        Err(_) => return Ok((None, true)),
    };
    let Value::Object(value) = value else { return Ok((None, true)) };
    let completed_at = match strict_int(map_get(&value, "completed_at")) {
        Some(completed_at) if completed_at >= cutoff => completed_at,
        _ => return Ok((None, false)),
    };
    let metadata = match map_get(&value, "metadata") {
        Value::String(text) => match json::loads(text.as_bytes()) {
            Ok(parsed) => parsed,
            Err(_) => return Ok((None, true)),
        },
        other => other.clone(),
    };
    let outcome = if metadata.is_object() { get(&metadata, "costExperiment").clone() } else { Value::Null };
    let Value::Object(outcome_map) = &outcome else { return Ok((None, false)) };
    if outcome_map.is_empty() {
        return Ok((None, false));
    }
    let primary = map_get(outcome_map, "experimentId");
    let chosen = if truthy(primary) { primary } else { map_get(outcome_map, "experiment_id") };
    if str_or_empty(chosen) != experiment_id {
        return Ok((None, false));
    }
    let task_id = column_str(row.get("record_key"));
    Ok((Some((completed_at, task_id, str_or_empty(map_get(&value, "conv_id")), outcome)), false))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|window| window == needle)
}

pub fn task_results_cost_experiment_scan(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let cutoff = integer(payload, "completed_at_gte", None, Some(0), None)?;
    let limit = integer(payload, "limit", Some(5000), Some(1), Some(10000))?;
    let scan_limit = integer(payload, "scan_limit", Some(256), Some(1), Some(COST_EXPERIMENT_SCAN_MAX_ROWS))?;
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let experiment_id = required_text(payload, "experiment_id", 128)?;
    let mut after_key = match payload.get("after_key") {
        None => String::new(),
        Some(Value::String(text)) if char_len(text) <= 1024 => text.clone(),
        Some(_) => return protocol("Invalid cost-experiment scan cursor"),
    };
    let mut parsed: Vec<(i64, String, String, Value)> = Vec::new();
    let mut invalid = 0i64;
    let mut conv_ids: BTreeSet<String> = BTreeSet::new();
    let ascii = experiment_id.is_ascii();
    let mut scanned = 0i64;
    let mut exhausted = false;
    while scanned < scan_limit {
        let page_limit = COST_EXPERIMENT_SCAN_PAGE_ROWS.min(scan_limit - scanned);
        let page = session.fetch_all(
            "SELECT record_key, value_json, updated_at_ms FROM storage_records \
             WHERE namespace = ? AND record_key > ? ORDER BY record_key LIMIT ?",
            &params!["task_results", &after_key, page_limit],
        )?;
        if page.is_empty() {
            exhausted = true;
            break;
        }
        let page_len = page.len() as i64;
        for row in &page {
            after_key = column_str(row.get("record_key"));
            scanned += 1;
            let (candidate, row_invalid) = project_cost_experiment_candidate(row, cutoff, &experiment_id, ascii)?;
            invalid += row_invalid as i64;
            let Some(candidate) = candidate else { continue };
            if !candidate.2.is_empty() {
                conv_ids.insert(candidate.2.clone());
            }
            parsed.push(candidate);
        }
        if page_len < page_limit {
            exhausted = true;
            break;
        }
    }
    if !exhausted {
        exhausted = session
            .fetch_all(
                "SELECT record_key FROM storage_records WHERE namespace = ? AND record_key > ? \
                 ORDER BY record_key LIMIT 1",
                &params!["task_results", &after_key],
            )?
            .is_empty();
    }
    let mut owned: BTreeSet<String> = BTreeSet::new();
    let sorted: Vec<String> = conv_ids.into_iter().collect();
    for chunk in sorted.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        let mut parameters = vec![SqlValue::from(user_id)];
        parameters.extend(chunk.iter().map(SqlValue::from));
        let owners = session.fetch_all(
            &format!("SELECT id FROM storage_conversations WHERE user_id = ? AND id IN ({marks})"),
            &parameters,
        )?;
        owned.extend(owners.iter().map(|item| item.get("id").text_or_empty()));
    }
    let mut records: Vec<(i64, String, String, Value)> =
        parsed.into_iter().filter(|item| !item.2.is_empty() && owned.contains(&item.2)).collect();
    records.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
    let capped = records.len() as i64 > limit;
    let records: Vec<Value> = records
        .into_iter()
        .take(limit as usize)
        .map(|(completed_at, task_id, conv_id, outcome)| {
            json!({"task_id": task_id, "conv_id": conv_id, "completed_at": completed_at, "outcome": outcome})
        })
        .collect();
    Ok(json!({
        "records": records,
        "invalid": invalid,
        "scanned": scanned,
        "capped": capped,
        "exhausted": exhausted,
        "next_cursor": if exhausted { String::new() } else { after_key },
    }))
}

/// `_task_result_writer_attempt`.
fn task_result_writer_attempt(value: &Value) -> OpResult<String> {
    let hydrated = hydrated_task_result_value(value.clone(), Some(&["metadata"]))?;
    let metadata = attr_get(&hydrated, "metadata")?.clone();
    let metadata = match metadata {
        Value::String(text) => match json::loads(text.as_bytes()) {
            Ok(parsed) => parsed,
            Err(_) => return Ok(String::new()),
        },
        other => other,
    };
    Ok(match get(&metadata, "attemptId") {
        Value::String(text) => text.clone(),
        _ => String::new(),
    })
}

/// `_current_attempt_bound_to_task`.
fn current_attempt_bound_to_task(
    session: &Session<'_>,
    attempt_id: &str,
    task_id: &str,
    user_id: i64,
) -> OpResult<bool> {
    let row = session.fetch_one(
        "SELECT a.task_id, t.current_attempt_id FROM storage_generation_attempts AS a \
         JOIN storage_conversation_turns AS t ON t.turn_id=a.turn_id \
         WHERE a.attempt_id=? AND t.user_id=?",
        &params![attempt_id, user_id],
    )?;
    Ok(row.is_some_and(|row| {
        matches!(row.get("task_id"), SqlValue::Text(text) if text == task_id)
            && matches!(row.get("current_attempt_id"), SqlValue::Text(text) if text == attempt_id)
    }))
}

struct CacheRequest {
    requested: bool,
    prefix_hwm: Option<i64>,
    last_read: Option<i64>,
    baseline: Option<Map<String, Value>>,
}

#[allow(clippy::too_many_arguments)]
fn guarded_result(
    key: &str,
    tool_effect_intent: Option<&str>,
    cache: &CacheRequest,
    owned: bool,
    version: i64,
    updated_at_ms: i64,
    committed: bool,
    values: Map<String, Value>,
) -> Value {
    let mut result = Map::new();
    result.insert("key".into(), Value::from(key));
    result.insert("version".into(), Value::from(version));
    result.insert("updated_at_ms".into(), Value::from(updated_at_ms));
    result.insert("owned".into(), Value::Bool(owned));
    result.insert("guard_contract".into(), Value::from(TASK_RESULT_CHECKPOINT_GUARD_CONTRACT));
    if owned {
        if let Some(intent) = tool_effect_intent {
            result.insert("tool_effect_intent".into(), Value::from(intent));
        }
    }
    if cache.requested {
        result.insert("cache_settings_contract".into(), Value::from(TASK_RESULT_CACHE_SETTINGS_CONTRACT));
        result.insert("cache_settings_committed".into(), Value::Bool(committed));
        if committed && !values.is_empty() {
            result.extend(values);
        }
    }
    Value::Object(result)
}

fn valid_cache_int(value: &Value, minimum: i64) -> Option<i64> {
    strict_int(value).filter(|value| minimum <= *value && *value <= TASK_RESULT_CACHE_FACT_MAXIMUM)
}

/// `commit_cache_settings` inside `_task_results_checkpoint`.
fn commit_cache_settings(
    session: &Session<'_>,
    cache: &CacheRequest,
    parent_settings: &mut Option<Map<String, Value>>,
    conversation_id: &str,
    user_id: i64,
    ambiguous_replay: bool,
) -> OpResult<Map<String, Value>> {
    let mut authoritative = Map::new();
    let Some(settings) = parent_settings.as_mut() else { return Ok(authoritative) };
    if !cache.requested {
        return Ok(authoritative);
    }
    let mut changed = false;
    if let Some(requested) = cache.prefix_hwm {
        let current = valid_cache_int(map_get(settings, CONVERSATION_CACHE_PREFIX_HWM_SETTING), 1).unwrap_or(0);
        let merged = current.max(requested);
        if merged != current {
            settings.insert(CONVERSATION_CACHE_PREFIX_HWM_SETTING.into(), Value::from(merged));
            changed = true;
        }
        authoritative.insert(TASK_RESULT_CACHE_PREFIX_HWM_FIELD.into(), Value::from(merged));
    }
    if let Some(requested) = cache.last_read {
        let mut current = valid_cache_int(map_get(settings, CONVERSATION_LAST_TURN_CACHE_READ_SETTING), 0);
        if !ambiguous_replay || current.is_none() {
            if current != Some(requested) {
                settings.insert(CONVERSATION_LAST_TURN_CACHE_READ_SETTING.into(), Value::from(requested));
                changed = true;
            }
            current = Some(requested);
            let current_baseline = map_get(settings, CONVERSATION_CACHE_BASELINE_SETTING).clone();
            let requested_baseline = cache.baseline.clone().map(Value::Object).unwrap_or(Value::Null);
            if !py_eq(&current_baseline, &requested_baseline) {
                if requested_baseline.is_null() {
                    settings.shift_remove(CONVERSATION_CACHE_BASELINE_SETTING);
                } else {
                    settings.insert(CONVERSATION_CACHE_BASELINE_SETTING.into(), requested_baseline);
                }
                changed = true;
            }
        }
        if let Value::Object(stored) = map_get(settings, CONVERSATION_CACHE_BASELINE_SETTING) {
            authoritative.insert(TASK_RESULT_CACHE_BASELINE_FIELD.into(), Value::Object(stored.clone()));
        }
        authoritative.insert(TASK_RESULT_LAST_TURN_CACHE_READ_FIELD.into(), Value::from(current.expect("last read")));
    }
    if changed {
        session.execute(
            "UPDATE storage_conversations SET settings_json=? WHERE id=? AND user_id=?",
            &params![dump_param(&Value::Object(settings.clone()))?, conversation_id, user_id],
        )?;
    }
    Ok(authoritative)
}

pub fn task_results_checkpoint(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if payload.contains_key(client_tools::CHECKPOINT_SCOPE) {
        let owner = integer(payload, "user_id", None, Some(1), None)? as u64;
        if !client_tools::checkpoint(payload, owner) {
            return protocol("Invalid headless client-tool checkpoint");
        }
        return checkpoint_with_event(session, payload, false);
    }
    if payload.contains_key(blocking_chat::CHECKPOINT_SCOPE) {
        let owner = integer(payload, "user_id", None, Some(1), None)? as u64;
        if !blocking_chat::checkpoint(payload, owner) {
            return protocol("Invalid blocking completion checkpoint");
        }
        return checkpoint_with_event(session, payload, false);
    }
    if map_get(payload, "key").as_str().is_some_and(crate::ops::workflows::text_role::is_task_id) {
        return checkpoint_orchestration_role(session, payload);
    }
    checkpoint_with_event(session, payload, false)
}

pub(crate) fn stage_orchestration_role_checkpoint(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    checkpoint_with_event(session, payload, true)
}

pub(super) fn require_live_chat_stream(session: &Session<'_>, task_id: &str, owner: i64) -> OpResult<()> {
    session.lock_key("task_result", task_id);
    let row = session.fetch_one(
        "SELECT value_json, version FROM storage_records WHERE namespace=? AND record_key=?",
        &params!["task_results", task_id],
    )?;
    if let Some(row) = row {
        let record = load(row.get("value_json"))?;
        if row.int("version")? == 1
            && record["status"] == "running"
            && blocking_chat::owns_stream(&record, task_id, owner)
        {
            return Ok(());
        }
    }
    fail("database_conflict", "Streaming completion checkpoint is no longer active")
}

pub(super) fn require_live_client_tool_task(session: &Session<'_>, task_id: &str, owner: u64) -> OpResult<()> {
    session.lock_key("task_result", task_id);
    if let Some(row) = session.fetch_one(
        "SELECT value_json FROM storage_records WHERE namespace=? AND record_key=?",
        &params!["task_results", task_id],
    )? {
        let record = load(row.get("value_json"))?;
        if record["status"] == "running" && client_tools::owns_record(&record, task_id, owner) {
            return Ok(());
        }
    }
    fail("database_conflict", "The headless client-tool task is no longer active")
}

fn checkpoint_with_event(session: &Session<'_>, payload: &Payload, role_birth: bool) -> OpResult<Value> {
    let Some(event) = payload.get("headless_event") else {
        if role_birth {
            return protocol("Orchestration role admission requires a start event");
        }
        return checkpoint_task_result(session, payload, false);
    };
    let key = required_text_512(payload, "key")?;
    let Some(version) = expected_version(payload)? else {
        return protocol("Task checkpoint event requires expected_version");
    };
    let value = map_get(payload, "value");
    let expected = match (value["status"].as_str(), version) {
        (Some("running"), 0) => "start",
        (Some(status @ ("done" | "error" | "aborted")), 1..) => status,
        _ => return protocol("Task checkpoint event does not match its status"),
    };
    if map_get(payload, "guard_contract") != TASK_RESULT_CHECKPOINT_GUARD_CONTRACT
        || map_get(payload, "require_parent") == true
        || payload.contains_key("worker_claim")
        || event["taskId"] != key
        || event["type"] != expected
        || event["seq"].as_u64().is_none_or(|seq| seq == 0 || (seq == 1) != (expected == "start"))
    {
        return protocol("Invalid task checkpoint event");
    }
    if role_birth && (expected != "start" || !crate::ops::workflows::text_role::is_task_id(&key)) {
        return protocol("Orchestration role admission requires its initial checkpoint");
    }
    let checkpoint = checkpoint_task_result(session, payload, false)?;
    if checkpoint["owned"] == true {
        let scoped_client = payload.contains_key(client_tools::CHECKPOINT_SCOPE);
        if scoped_client
            || (payload.contains_key(blocking_chat::CHECKPOINT_SCOPE)
                && value[blocking_chat::STREAM_RECORD_SCOPE] == true)
        {
            super::events::require_next_chat_sequence(session, &key, event["seq"].as_i64().unwrap_or_default())?;
        }
        let append = json!({
            "task_id":key, "user_id":value["user_id"], "sequence":event["seq"], "event":event
        });
        let append = append.as_object().expect("appended event");
        let result = if role_birth {
            super::events::append_orchestration_role_event(session, append)?
        } else {
            super::events::event_append(session, append)?
        };
        if result.get("rejected").is_some() {
            return fail("database_conflict", "Task event was fenced");
        }
        if (scoped_client || payload.contains_key(blocking_chat::CHECKPOINT_SCOPE)) && result["inserted"] != true {
            return fail("database_conflict", "The blocking completion event already exists");
        }
        if role_birth && result["inserted"] != true {
            return fail("database_conflict", "The initial orchestration replay event already exists");
        }
    }
    Ok(checkpoint)
}

fn checkpoint_orchestration_role(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    use crate::ops::workflows::text_role::checkpoint_for_claim;

    let key = required_text_512(payload, "key")?;
    let owner = integer(payload, "user_id", None, Some(1), None)?;
    let value = map_get(payload, "value");
    let status = value["status"].as_str().unwrap_or_default();
    let event = map_get(payload, "headless_event");
    if !matches!(status, "done" | "error" | "aborted")
        || map_get(payload, "_nativeRoleCheckpoint") != true
        || map_get(payload, "guard_contract") != TASK_RESULT_CHECKPOINT_GUARD_CONTRACT
        || payload.contains_key("tool_effect_intent")
        || payload.contains_key("cache_settings_contract")
        || map_get(payload, "require_parent") == true
        || value["user_id"] != owner
        || value["task_id"] != key
        || value["conv_id"] != ""
        || event["taskId"] != key
        || event["type"] != status
        || event["content"] != value["content"]
        || event["seq"].as_u64().is_none_or(|seq| seq < 2)
    {
        return protocol("Invalid orchestration role terminal checkpoint");
    }
    let accepted = checkpoint_for_claim(session, &key, owner, map_get(payload, "worker_claim"), status == "aborted")?;
    if accepted["status"] != "running"
        || expected_version(payload)? != accepted["version"].as_i64()
        || accepted["metadata"]["model"] != value["metadata"]["model"]
        || accepted["metadata"]["orchestrationTextRole"] != value["metadata"]["orchestrationTextRole"]
    {
        return fail("database_conflict", "Orchestration role checkpoint no longer matches its accepted state");
    }
    let result = checkpoint_task_result(session, payload, true)?;
    if result["owned"] != true {
        return fail("database_conflict", "The orchestration role terminal was not accepted");
    }
    let replay = json!({"task_id":key,"user_id":owner,"sequence":event["seq"],"event":event});
    let appended =
        super::events::append_orchestration_role_event(session, replay.as_object().expect("role replay event"))?;
    if appended["inserted"] != true {
        return fail("database_conflict", "The orchestration role terminal event already exists");
    }
    Ok(result)
}

fn checkpoint_task_result(session: &Session<'_>, payload: &Payload, role_fenced: bool) -> OpResult<Value> {
    let key = required_text_512(payload, "key")?;
    let Some(value @ Value::Object(_)) = payload.get("value") else {
        return protocol("Invalid task result checkpoint");
    };
    let guard_contract = payload.get("guard_contract").unwrap_or(&Value::Null);
    if !guard_contract.is_null() && !eq_str(guard_contract, TASK_RESULT_CHECKPOINT_GUARD_CONTRACT) {
        return protocol("Invalid task result checkpoint guard contract");
    }
    let guarded = eq_str(guard_contract, TASK_RESULT_CHECKPOINT_GUARD_CONTRACT);
    let require_parent = payload.get("require_parent").cloned().unwrap_or(Value::Bool(false));
    let require_parent_true = require_parent == Value::Bool(true);
    let tool_effect_intent = payload.get("tool_effect_intent").unwrap_or(&Value::Null);
    if payload.contains_key("tool_effect_intent")
        && (!guarded || !require_parent_true || !matches!(tool_effect_intent, Value::String(text) if !text.is_empty()))
    {
        return protocol("Invalid child tool effect admission");
    }
    let tool_effect_intent = tool_effect_intent.as_str();
    if guarded && !require_parent.is_boolean() {
        return protocol("Invalid task result parent requirement");
    }
    if !guarded && payload.contains_key("require_parent") {
        return protocol("Task result parent requirement needs a guard contract");
    }
    let Some(expected) = expected_version(payload)? else {
        return protocol("task_results.checkpoint requires expected_version");
    };
    let Value::Object(mut checkpoint_value) = project_task_result_experiment(value) else {
        return protocol("Invalid projected task result");
    };

    let cache_settings_contract = payload.get("cache_settings_contract").unwrap_or(&Value::Null);
    let hwm_present = checkpoint_value.contains_key(TASK_RESULT_CACHE_PREFIX_HWM_FIELD);
    let last_read_present = checkpoint_value.contains_key(TASK_RESULT_LAST_TURN_CACHE_READ_FIELD);
    let requested = hwm_present || last_read_present;
    if !cache_settings_contract.is_null() && !eq_str(cache_settings_contract, TASK_RESULT_CACHE_SETTINGS_CONTRACT) {
        return protocol("Invalid task result cache settings contract");
    }
    if requested {
        if !eq_str(cache_settings_contract, TASK_RESULT_CACHE_SETTINGS_CONTRACT) || !guarded || !require_parent_true {
            return protocol("Task result cache settings need a guarded parent");
        }
    } else if !cache_settings_contract.is_null() {
        return protocol("Task result cache settings contract has no facts");
    }
    let cache_fact = |field: &str, present: bool| -> OpResult<Option<i64>> {
        if !present {
            return Ok(None);
        }
        let minimum = if field == TASK_RESULT_LAST_TURN_CACHE_READ_FIELD { 0 } else { 1 };
        match valid_cache_int(map_get(&checkpoint_value, field), minimum) {
            Some(value) => Ok(Some(value)),
            None => protocol(&format!("Invalid task result cache fact: {field}")),
        }
    };
    let prefix_hwm = cache_fact(TASK_RESULT_CACHE_PREFIX_HWM_FIELD, hwm_present)?;
    let last_read = cache_fact(TASK_RESULT_LAST_TURN_CACHE_READ_FIELD, last_read_present)?;
    let mut baseline = None;
    if let Some(candidate) = checkpoint_value.get(TASK_RESULT_CACHE_BASELINE_FIELD) {
        match candidate {
            Value::Object(map)
                if last_read.is_some()
                    && json::dumps_sorted(candidate).len() <= TASK_RESULT_CACHE_BASELINE_MAXIMUM_BYTES =>
            {
                baseline = Some(map.clone());
            }
            _ => return protocol("Invalid task result cache baseline"),
        }
    }
    let cache = CacheRequest { requested, prefix_hwm, last_read, baseline };
    let result = |owned: bool, version: i64, updated: i64, committed: bool, values: Map<String, Value>| {
        guarded_result(&key, tool_effect_intent, &cache, owned, version, updated, committed, values)
    };

    let mut incoming_user_id = 0i64;
    let mut conversation_id = String::new();
    let mut parent_settings: Option<Map<String, Value>> = None;
    if guarded {
        incoming_user_id = match strict_int(map_get(&checkpoint_value, "user_id")) {
            Some(user) if user >= 1 => user,
            _ => return protocol("Guarded task result checkpoint requires a valid owner"),
        };
        if !eq_str(map_get(&checkpoint_value, "task_id"), &key) {
            return protocol("Guarded task result checkpoint identity is invalid");
        }
        if require_parent_true {
            conversation_id = match map_get(&checkpoint_value, "conv_id") {
                Value::String(text) if !text.is_empty() && char_len(text) <= 512 => text.clone(),
                _ => return protocol("Guarded task result checkpoint requires a parent"),
            };
            session.lock_key("conversation", &format!("{incoming_user_id}:{conversation_id}"));
            let columns = if requested { "settings_json" } else { "1 AS present" };
            let parent = session.fetch_one(
                &format!("SELECT {columns} FROM storage_conversations WHERE id=? AND user_id=?"),
                &params![&conversation_id, incoming_user_id],
            )?;
            let Some(parent) = parent else { return Ok(result(false, 0, 0, false, Map::new())) };
            if requested {
                let loaded = load(parent.get("settings_json"))?;
                let loaded = if truthy(&loaded) { loaded } else { empty_object() };
                let Value::Object(loaded) = loaded else {
                    return fail("database_integrity", "Conversation settings are malformed");
                };
                parent_settings = Some(loaded);
            }
        }
    }
    session.lock_key("task_result", &key);
    let worker_root = worker_root_for_task(session, &key, Some(map_get(&checkpoint_value, "user_id")))?;
    if tool_effect_intent.is_some() && worker_root.as_deref().is_none_or(|root| root == key) {
        return protocol("Tool admission requires a durable worker descendant");
    }
    let worker_claim = payload.get("worker_claim").unwrap_or(&Value::Null);
    if !role_fenced && (worker_root.is_some() || !worker_claim.is_null()) {
        let new_effect = match &worker_root {
            Some(root) if *root != key => starts_new_tool_effect(session, &key, &checkpoint_value, tool_effect_intent)?,
            _ => false,
        };
        let root = worker_root.clone().unwrap_or_else(|| key.clone());
        let attempt_id = root.strip_prefix("conversation-attempt:").unwrap_or(&root).to_owned();
        let owner = integer(&checkpoint_value, "user_id", None, Some(1), None)?;
        let status = map_get(&checkpoint_value, "status");
        let terminal = !new_effect
            && ["done", "error", "aborted", "interrupted"].iter().any(|candidate| eq_str(status, candidate));
        let after_cancel = if terminal {
            AfterCancel::Settle
        } else if new_effect {
            AfterCancel::Deny
        } else {
            AfterCancel::DrainEntered
        };
        Publication::Record.check(session, &attempt_id, &root, owner, worker_claim, after_cancel)?;
    }
    let current = session.fetch_one(
        "SELECT value_json, version, updated_at_ms FROM storage_records WHERE namespace = ? AND record_key = ?",
        &params!["task_results", &key],
    )?;
    guard_child_record(session, &key, Some(&Value::Object(checkpoint_value.clone())))?;
    let actual = match &current {
        Some(row) => row.int("version")?,
        None => 0,
    };
    if guarded {
        if let Some(row) = &current {
            let decoded_current = load(row.get("value_json"))?;
            let Value::Object(current_value) = &decoded_current else {
                return fail("database_integrity", "Task result checkpoint is malformed");
            };
            let Some(current_user_id) = strict_int(map_get(current_value, "user_id")) else {
                return fail("database_integrity", "Task result checkpoint owner is malformed");
            };
            if current_user_id != incoming_user_id {
                return Ok(result(false, 0, 0, false, Map::new()));
            }
            let current_status = map_get(current_value, "status").clone();
            if payload.contains_key(client_tools::CHECKPOINT_SCOPE)
                && (current_status != "running"
                    || !client_tools::owns_record(&decoded_current, &key, incoming_user_id as u64)
                    || map_get(current_value, "created_at") != map_get(&checkpoint_value, "created_at")
                    || current_value.get("metadata").and_then(|metadata| metadata.get("model"))
                        != checkpoint_value.get("metadata").and_then(|metadata| metadata.get("model")))
            {
                return Ok(result(false, 0, 0, false, Map::new()));
            }
            let scoped_chat = payload.contains_key(blocking_chat::CHECKPOINT_SCOPE);
            let accepted_stop = scoped_chat && truthy(map_get(current_value, "abort_requested_at"));
            let stop_terminal = accepted_stop
                && expected == 2
                && map_get(current_value, blocking_chat::STREAM_RECORD_SCOPE) == true
                && map_get(&checkpoint_value, "status") == "aborted";
            if scoped_chat
                && ((expected != 1 && !stop_terminal)
                    || (accepted_stop && !stop_terminal)
                    || current_status != "running"
                    || map_get(current_value, blocking_chat::RECORD_SCOPE) != true
                    || map_get(current_value, "task_id").as_str() != Some(key.as_str())
                    || map_get(current_value, "conv_id") != ""
                    || map_get(current_value, blocking_chat::STREAM_RECORD_SCOPE)
                        != map_get(&checkpoint_value, blocking_chat::STREAM_RECORD_SCOPE)
                    || map_get(current_value, blocking_chat::FREE_AGENT_RECORD_SCOPE)
                        != map_get(&checkpoint_value, blocking_chat::FREE_AGENT_RECORD_SCOPE)
                    || map_get(current_value, "created_at") != map_get(&checkpoint_value, "created_at"))
            {
                return Ok(result(false, 0, 0, false, Map::new()));
            }
            let incoming_status = map_get(&checkpoint_value, "status").clone();
            let writer = task_result_writer_attempt(&Value::Object(checkpoint_value.clone()))?;
            let holder = if writer.is_empty() { String::new() } else { task_result_writer_attempt(&decoded_current)? };
            let takeover = !writer.is_empty()
                && writer != holder
                && (!holder.is_empty() || eq_str(&current_status, "interrupted"));
            if takeover && !current_attempt_bound_to_task(session, &writer, &key, incoming_user_id)? {
                return Ok(result(false, 0, 0, false, Map::new()));
            }
            let recovered = eq_str(&current_status, "interrupted");
            let incoming_live = eq_str(&incoming_status, "pending") || eq_str(&incoming_status, "running");
            let current_live =
                current_status.is_null() || eq_str(&current_status, "pending") || eq_str(&current_status, "running");
            if (recovered && !takeover) || (incoming_live && !current_live && !(recovered && takeover)) {
                return Ok(result(false, 0, 0, false, Map::new()));
            }
            for tombstone in ["abort_requested_at", "abort_source"] {
                if let Some(item) = current_value.get(tombstone) {
                    checkpoint_value.insert(tombstone.into(), item.clone());
                }
            }
        }
    }

    let checkpoint = Value::Object(checkpoint_value);
    let encoded = encoded_task_result_document(&checkpoint)?;
    if let Some(row) = &current {
        let current_encoded = match row.get("value_json") {
            SqlValue::Blob(bytes) => Some(bytes.as_slice()),
            _ => None,
        };
        let same_bytes = current_encoded == Some(encoded.as_slice());
        let mut semantic_replay = false;
        if !same_bytes && expected != actual {
            let decoded = hydrated_task_result_value(load(row.get("value_json"))?, None)?;
            semantic_replay = dump(&decoded)? == dump(&checkpoint)?;
        }
        if same_bytes || semantic_replay {
            let updated = row.int("updated_at_ms")?;
            if guarded {
                let values = commit_cache_settings(
                    session,
                    &cache,
                    &mut parent_settings,
                    &conversation_id,
                    incoming_user_id,
                    true,
                )?;
                return Ok(result(true, actual, updated, cache.requested, values));
            }
            return Ok(json!({"key": key, "version": actual, "updated_at_ms": updated}));
        }
    }
    if expected != actual {
        return fail("database_conflict", "Storage record version conflict");
    }
    let now = now_ms();
    let version = actual + 1;
    session.execute(UPSERT_RECORD_SQL, &params!["task_results", &key, encoded, version, now])?;
    if guarded {
        let values =
            commit_cache_settings(session, &cache, &mut parent_settings, &conversation_id, incoming_user_id, false)?;
        return Ok(result(true, version, now, cache.requested, values));
    }
    Ok(json!({"key": key, "version": version, "updated_at_ms": now}))
}

/// `int(value.get("user_id") or 0)` after `_load`, classifying failures as
/// the ownership-metadata integrity error the abort handlers raise.
fn task_owner(raw: &SqlValue) -> OpResult<(Value, i64)> {
    let invalid = || fail("database_integrity", "Task result ownership metadata is invalid");
    let value = match load_or_decode_error(raw) {
        Ok(value) => value,
        Err(Some(failure)) => return Err(failure),
        Err(None) => return invalid(),
    };
    if !value.is_object() {
        return invalid();
    }
    match int_or_zero(get(&value, "user_id")) {
        Ok(owner) => Ok((value, owner)),
        Err(()) => invalid(),
    }
}

pub fn task_results_abort(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let key = required_text_512(payload, "task_id")?;
    if crate::ops::workflows::text_role::is_task_id(&key) {
        return Ok(json!({"signaled":false,"changed":false}));
    }
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let source = required_text(payload, "source", 128)?;
    let scoped_stream = payload.contains_key(blocking_chat::STOP_SCOPE);
    if scoped_stream
        && (map_get(payload, blocking_chat::STOP_SCOPE) != true || !blocking_chat::stop(payload, user_id as u64, true))
    {
        return protocol("Invalid streaming chat Stop");
    }
    session.lock_key("task_result", &key);
    let row = session.fetch_one(
        "SELECT value_json, version FROM storage_records WHERE namespace=? AND record_key=?",
        &params!["task_results", &key],
    )?;
    let Some(row) = row else { return Ok(json!({"signaled": false, "changed": false})) };
    let (value, record_user_id) = task_owner(row.get("value_json"))?;
    let status = get(&value, "status");
    if record_user_id != user_id
        || (scoped_stream && !blocking_chat::owns_stream(&value, &key, user_id))
        || !(eq_str(status, "pending") || eq_str(status, "running"))
    {
        return Ok(json!({"signaled": false, "changed": false}));
    }
    if truthy(get(&value, "abort_requested_at")) {
        return Ok(json!({"signaled": true, "changed": false}));
    }
    let Value::Object(mut updated) = value else {
        return Err(StorageError::new("database_integrity", "Task result record must be an object").into());
    };
    let requested_at = now_ms();
    updated.insert("abort_requested_at".into(), Value::from(requested_at));
    updated.insert("abort_source".into(), Value::from(source));
    let version = row.int("version")? + 1;
    session.execute(
        "UPDATE storage_records SET value_json=?, version=?, updated_at_ms=? WHERE namespace=? AND record_key=?",
        &params![dump_param(&Value::Object(updated))?, version, requested_at, "task_results", &key],
    )?;
    Ok(json!({"signaled": true, "changed": true, "version": version, "requested_at_ms": requested_at}))
}

pub fn task_results_abort_requested(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let key = required_text_512(payload, "task_id")?;
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let scoped_stream = payload.contains_key(blocking_chat::STOP_SCOPE);
    if scoped_stream
        && (map_get(payload, blocking_chat::STOP_SCOPE) != true || !blocking_chat::stop(payload, user_id as u64, false))
    {
        return protocol("Invalid streaming chat Stop read");
    }
    let row = session.fetch_one(
        "SELECT value_json FROM storage_records WHERE namespace=? AND record_key=?",
        &params!["task_results", &key],
    )?;
    let Some(row) = row else { return Ok(json!({"requested": false})) };
    let (value, record_user_id) = task_owner(row.get("value_json"))?;
    Ok(json!({
        "requested": record_user_id == user_id
            && (!scoped_stream || blocking_chat::owns_stream(&value, &key, user_id))
            && truthy(get(&value, "abort_requested_at")),
    }))
}

pub fn task_results_recovery_pending(session: &Session<'_>, _payload: &Payload) -> OpResult<Value> {
    let attempt = session.fetch_one(
        "SELECT 1 AS x FROM storage_generation_attempts \
         WHERE status IN ('pending','running') \
         AND COALESCE(task_id,'') NOT LIKE 'conversation-attempt:%' LIMIT 1",
        &[],
    )?;
    if attempt.is_some() {
        return Ok(json!({"pending": true}));
    }
    let row = session.fetch_one(
        "SELECT 1 AS x FROM storage_records WHERE namespace=? \
         AND record_key NOT LIKE 'conversation-attempt:%' AND record_key NOT LIKE 'orchestration-role:%' \
         AND record_key NOT LIKE 'orchestration-role-step:%' AND \
         json_extract(CAST(value_json AS TEXT), '$.status') IN ('pending','running') LIMIT 1",
        &params!["task_results"],
    )?;
    Ok(json!({"pending": row.is_some()}))
}

pub fn task_results_recover_running(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let reason_value = payload.get("interrupted_reason").unwrap_or(&Value::Null);
    let reason = if truthy(reason_value) { json::python_str(reason_value) } else { "server_restart".to_owned() };
    if !["server_restart", "process_killed", "manual_restart"].contains(&reason.as_str()) {
        return protocol("Invalid task recovery reason");
    }
    let max_rows = integer(payload, "max_rows", Some(32), Some(1), Some(500))?;
    let scan_limit = integer(payload, "scan_limit", Some(10_000), Some(1), Some(100_000))?;
    let now = now_ms();
    let mut after_key = String::new();
    let mut scanned = 0i64;
    let mut recovered: Vec<Value> = Vec::new();
    let mut exhausted = false;
    'scan: while scanned < scan_limit && (recovered.len() as i64) < max_rows {
        let rows = session.fetch_all(
            "SELECT record_key, value_json, version FROM storage_records \
             WHERE namespace=? AND record_key>? \
             AND record_key NOT LIKE 'conversation-attempt:%' AND record_key NOT LIKE 'orchestration-role:%' \
             AND record_key NOT LIKE 'orchestration-role-step:%' AND \
             json_extract(CAST(value_json AS TEXT), '$.status') IN ('pending','running') ORDER BY record_key LIMIT ?",
            &params!["task_results", &after_key, 8i64.min(scan_limit - scanned)],
        )?;
        if rows.is_empty() {
            exhausted = true;
            break;
        }
        for row in rows {
            after_key = column_str(row.get("record_key"));
            scanned += 1;
            let value = match load_or_decode_error(row.get("value_json")) {
                Ok(value) => value,
                Err(Some(failure)) => return Err(failure),
                Err(None) => continue,
            };
            let Value::Object(mut document) = value else { continue };
            let status = map_get(&document, "status");
            require_hashable(status)?;
            if !(eq_str(status, "pending") || eq_str(status, "running")) {
                continue;
            }
            document.insert("status".into(), Value::from("interrupted"));
            document.insert("interruptedReason".into(), Value::from(reason.as_str()));
            let completed = map_get(&document, "completed_at");
            let completed_at = if truthy(completed) {
                match int(completed) {
                    Ok(value) => value,
                    Err(()) => return internal("ValueError: invalid completed_at"),
                }
            } else {
                now
            };
            document.insert("completed_at".into(), Value::from(completed_at));
            let previous = row.int("version")?;
            let version = previous + 1;
            let task_value = map_get(&document, "task_id");
            let task_id = if truthy(task_value) { json::python_str(task_value) } else { after_key.clone() };
            let conversation_id = str_or_empty(map_get(&document, "conv_id"));
            session.execute(
                "UPDATE storage_records SET value_json=?, version=?, \
                 updated_at_ms=? WHERE namespace=? AND record_key=? AND version=?",
                &params![dump_param(&Value::Object(document))?, version, now, "task_results", &after_key, previous],
            )?;
            recovered.push(json!({"taskId": task_id, "conversationId": conversation_id}));
            if recovered.len() as i64 >= max_rows {
                break 'scan;
            }
        }
    }
    Ok(json!({"recovered": recovered, "scanned": scanned, "nextKey": after_key, "remaining": !exhausted}))
}

fn hybrid_tokenize_sql(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let flush = |buf: &mut String, out: &mut Vec<String>| {
        if !buf.is_empty() {
            out.push(buf.to_lowercase());
            buf.clear();
        }
    };
    let mut cjk_chars: Vec<char> = Vec::new();
    let flush_cjk = |cjk: &mut Vec<char>, out: &mut Vec<String>| {
        if cjk.is_empty() {
            return;
        }
        if cjk.len() == 1 {
            out.push(cjk[0].to_string());
        } else {
            for w in cjk.windows(2) {
                let mut s = String::with_capacity(8);
                s.push(w[0]);
                s.push(w[1]);
                out.push(s);
            }
            for &ch in cjk.iter() {
                out.push(ch.to_string());
            }
        }
        cjk.clear();
    };
    for ch in text.chars() {
        let is_cjk = ('\u{4E00}'..='\u{9FFF}').contains(&ch)
            || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            || ('\u{3040}'..='\u{30FF}').contains(&ch)
            || ('\u{AC00}'..='\u{D7AF}').contains(&ch);
        if is_cjk {
            flush(&mut current, &mut tokens);
            cjk_chars.push(ch);
        } else if ch.is_alphanumeric() {
            flush_cjk(&mut cjk_chars, &mut tokens);
            if ch.is_uppercase() && current.chars().last().is_some_and(char::is_lowercase) {
                flush(&mut current, &mut tokens);
            }
            current.push(ch);
        } else {
            flush(&mut current, &mut tokens);
            flush_cjk(&mut cjk_chars, &mut tokens);
        }
    }
    flush(&mut current, &mut tokens);
    flush_cjk(&mut cjk_chars, &mut tokens);
    tokens
}

fn cosine_similarity_sql(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let mut dot = 0.0_f64;
    let mut na = 0.0_f64;
    let mut nb = 0.0_f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= 0.0 || !denom.is_finite() {
        return None;
    }
    Some((dot / denom) as f32)
}

/// `hybrid_index.search` — SQL-authority BM25 + cosine + RRF + TemporalBoost search
/// over owner-scoped versioned records (mirroring TofuDB's persistent `harness_index_v1`).
pub fn hybrid_index_search(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let owner_id = match payload.get("user_id") {
        None | Some(Value::Null) => None,
        Some(_) => Some(integer(payload, "user_id", None, Some(1), None)? as u64),
    };
    let namespace = match payload.get("namespace") {
        None | Some(Value::Null) => "owner_memory_v1".to_owned(),
        Some(Value::String(ns)) if !ns.is_empty() && char_len(ns) <= 128 => ns.clone(),
        Some(_) => return protocol("Invalid hybrid_index.search namespace"),
    };
    let query_text = match payload.get("query").or_else(|| payload.get("text")) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if char_len(trimmed) > tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS {
                return protocol("Invalid hybrid_index.search query");
            }
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => return protocol("Invalid hybrid_index.search query"),
    };
    let query_embedding = match payload.get("embedding") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) if arr.is_empty() => None,
        Some(Value::Array(arr)) if arr.len() <= 8192 => {
            let mut vec = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(v) = item.as_f64().map(|n| n as f32).filter(|v| v.is_finite()) else {
                    return protocol("Invalid hybrid_index.search embedding");
                };
                vec.push(v);
            }
            Some(vec)
        }
        Some(_) => return protocol("Invalid hybrid_index.search embedding"),
    };
    let scope_filter = match payload.get("scope") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if char_len(s) <= 256 => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => return protocol("Invalid hybrid_index.search scope"),
    };
    let limit = integer(payload, "limit", Some(20), Some(1), Some(1000))? as usize;
    let rrf_k = match payload.get("rrf_k") {
        None | Some(Value::Null) => 60.0_f64,
        Some(v) => match v.as_f64().filter(|n| n.is_finite() && *n > 0.0) {
            Some(n) => n,
            None => return protocol("Invalid hybrid_index.search rrf_k"),
        },
    };
    let include_records = match payload.get("include_records") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return protocol("include_records must be boolean"),
    };
    let temporal_boost = match payload.get("temporal_boost") {
        None | Some(Value::Null) => None,
        Some(Value::Object(tb)) => {
            let ref_ms = tb.get("reference_time_ms").and_then(Value::as_u64).unwrap_or_else(|| now_ms().max(0) as u64);
            let Some(half_life_ms) = tb.get("half_life_ms").and_then(Value::as_u64) else {
                return protocol("Invalid hybrid_index.search temporal_boost.half_life_ms");
            };
            let Some(weight) = tb.get("weight").and_then(Value::as_f64).filter(|w| w.is_finite() && *w >= 0.0) else {
                return protocol("Invalid hybrid_index.search temporal_boost.weight");
            };
            Some((ref_ms, half_life_ms, weight))
        }
        Some(_) => return protocol("Invalid hybrid_index.search temporal_boost"),
    };

    if query_text.is_none() && query_embedding.is_none() {
        return Ok(json!({"mode": "empty", "count": 0, "hits": []}));
    }

    let owner_prefix = owner_id.map(|id| format!("{id}:"));
    let rows = if let Some(prefix) = &owner_prefix {
        // Scope to owner-prefixed keys AND any legacy unprefixed rows belonging to this owner.
        session.fetch_all(
            "SELECT record_key, value_json, version, updated_at_ms FROM storage_records \
             WHERE namespace = ? AND (substr(record_key, 1, ?) = ? OR instr(record_key, ':') = 0) \
             ORDER BY record_key",
            &params![&namespace, prefix.len() as i64, prefix],
        )?
    } else {
        session.fetch_all(
            "SELECT record_key, value_json, version, updated_at_ms FROM storage_records \
             WHERE namespace = ? ORDER BY record_key",
            &params![&namespace],
        )?
    };

    struct SqlDoc {
        doc_id: String,
        key: String,
        scope: String,
        tags: Vec<String>,
        tokens: Vec<String>,
        embedding: Option<Vec<f32>>,
        created_at_ms: u64,
        record: Value,
        version: i64,
        updated_at_ms: i64,
    }

    let mut docs = Vec::new();
    for row in rows {
        let key = column_str(row.get("record_key"));
        let version = row.int("version")?;
        let updated_at_ms = row.int("updated_at_ms")?;
        let Ok(record) = load(row.get("value_json")) else { continue };
        let Some(obj) = record.as_object() else { continue };
        if namespace == "owner_memory_v1" {
            if obj.get("enabled").and_then(Value::as_bool) == Some(false)
                || matches!(
                    obj.get("status").and_then(Value::as_str),
                    Some("superseded" | "disproved" | "archived" | "deleted" | "inactive")
                )
                || obj.get("invalidated_at_ms").and_then(Value::as_u64).is_some()
            {
                continue;
            }
            if let Some(uid) = owner_id {
                if let Some(rec_owner) = obj.get("owner_user_id").and_then(Value::as_u64) {
                    if rec_owner != uid {
                        continue;
                    }
                }
            }
        }
        let scope = obj
            .get("scope")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("global")
            .to_owned();
        if let Some(ref wanted_scope) = scope_filter {
            if scope != *wanted_scope {
                continue;
            }
        }
        let mut parts = Vec::new();
        for field in ["name", "title", "description", "body", "content"] {
            if let Some(s) = obj.get(field).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                parts.push(s.to_owned());
            }
        }
        let mut tags = Vec::new();
        if let Some(arr) = obj.get("tags").and_then(Value::as_array) {
            for t in arr {
                if let Some(s) = t.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    tags.push(s.to_owned());
                }
            }
        }
        if !tags.is_empty() {
            parts.push(tags.join(" "));
        }
        let text = parts.join("\n");
        let tokens = hybrid_tokenize_sql(&text);
        let embedding = obj.get("embedding").and_then(Value::as_array).filter(|a| !a.is_empty()).and_then(|arr| {
            let mut v = Vec::with_capacity(arr.len());
            for x in arr {
                let f = x.as_f64()? as f32;
                if !f.is_finite() {
                    return None;
                }
                v.push(f);
            }
            Some(v)
        });
        let stripped_key =
            owner_prefix.as_deref().and_then(|p| key.strip_prefix(p)).filter(|rest| !rest.is_empty()).unwrap_or(&key);
        let doc_id = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(stripped_key).to_owned();
        let created_at_ms = obj
            .get("updated_at_ms")
            .and_then(Value::as_u64)
            .or_else(|| obj.get("created_at_ms").and_then(Value::as_u64))
            .unwrap_or(updated_at_ms.max(0) as u64);
        docs.push(SqlDoc {
            doc_id,
            key,
            scope,
            tags,
            tokens,
            embedding,
            created_at_ms,
            record,
            version,
            updated_at_ms,
        });
    }

    if docs.is_empty() {
        let mode = match (query_text.is_some(), query_embedding.is_some()) {
            (true, true) => "hybrid",
            (false, true) => "vector",
            (true, false) => "bm25",
            (false, false) => "empty",
        };
        return Ok(json!({"mode": mode, "count": 0, "hits": []}));
    }

    // BM25 ranking leg
    let q_terms: Vec<String> = query_text
        .as_deref()
        .map(|q| {
            let mut seen = BTreeSet::new();
            hybrid_tokenize_sql(q).into_iter().filter(|t| seen.insert(t.clone())).collect()
        })
        .unwrap_or_default();
    let mut bm25_scored: Vec<(usize, f64, Vec<String>)> = Vec::new();
    if !q_terms.is_empty() {
        let n = docs.len() as f64;
        let avgdl = (docs.iter().map(|d| d.tokens.len()).sum::<usize>() as f64 / n).max(1.0);
        let mut df: BTreeMap<&str, usize> = BTreeMap::new();
        for term in &q_terms {
            let count = docs.iter().filter(|d| d.tokens.iter().any(|t| t == term)).count();
            df.insert(term.as_str(), count);
        }
        let k1 = 1.2_f64;
        let b = 0.75_f64;
        for (idx, doc) in docs.iter().enumerate() {
            let dl = doc.tokens.len() as f64;
            let mut score = 0.0_f64;
            let mut matched = Vec::new();
            for term in &q_terms {
                let tf = doc.tokens.iter().filter(|t| *t == term).count() as f64;
                if tf <= 0.0 {
                    continue;
                }
                matched.push(term.clone());
                let doc_freq = *df.get(term.as_str()).unwrap_or(&0) as f64;
                let idf = ((n - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
                score += idf * ((tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * dl / avgdl)));
            }
            if score > 0.0 {
                bm25_scored.push((idx, score, matched));
            }
        }
        bm25_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| docs[a.0].doc_id.cmp(&docs[b.0].doc_id)));
    }

    // Vector cosine similarity leg
    let mut vec_scored: Vec<(usize, f32)> = Vec::new();
    let mut used_vector = false;
    if let Some(ref qemb) = query_embedding {
        for (idx, doc) in docs.iter().enumerate() {
            if let Some(ref demb) = doc.embedding {
                if let Some(sim) = cosine_similarity_sql(qemb, demb) {
                    used_vector = true;
                    vec_scored.push((idx, sim));
                }
            }
        }
        vec_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| docs[a.0].doc_id.cmp(&docs[b.0].doc_id)));
    }

    let mut bm25_map: BTreeMap<usize, (usize, f64, Vec<String>)> = BTreeMap::new();
    for (rank0, (idx, score, matched)) in bm25_scored.into_iter().enumerate() {
        bm25_map.insert(idx, (rank0 + 1, score, matched));
    }
    let mut vec_map: BTreeMap<usize, (usize, f32)> = BTreeMap::new();
    for (rank0, (idx, sim)) in vec_scored.into_iter().enumerate() {
        vec_map.insert(idx, (rank0 + 1, sim));
    }

    let mut candidate_indices: BTreeSet<usize> = BTreeSet::new();
    candidate_indices.extend(bm25_map.keys().copied());
    candidate_indices.extend(vec_map.keys().copied());

    let mut ranked: Vec<(usize, f64, f64)> = Vec::with_capacity(candidate_indices.len());
    for idx in candidate_indices {
        let mut rrf = 0.0_f64;
        if let Some((r, _, _)) = bm25_map.get(&idx) {
            rrf += 1.0 / (rrf_k + *r as f64);
        }
        if let Some((r, _)) = vec_map.get(&idx) {
            rrf += 1.0 / (rrf_k + *r as f64);
        }
        let score = if let Some((ref_ms, half_life_ms, weight)) = temporal_boost {
            if half_life_ms > 0 && weight > 0.0 {
                let age_ms = ref_ms.saturating_sub(docs[idx].created_at_ms) as f64;
                rrf * (1.0 + weight * 0.5_f64.powf(age_ms / half_life_ms as f64))
            } else {
                rrf
            }
        } else {
            rrf
        };
        ranked.push((idx, score, rrf));
    }
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| docs[a.0].doc_id.cmp(&docs[b.0].doc_id)));
    ranked.truncate(limit);

    let mode = match (query_text.is_some(), used_vector) {
        (true, true) => "hybrid",
        (false, true) => "vector",
        (true, false) => "bm25",
        (false, false) => "empty",
    };

    let mut hits = Vec::with_capacity(ranked.len());
    for (idx, score, rrf) in ranked {
        let doc = &docs[idx];
        let bm25_info = bm25_map.get(&idx);
        let vec_info = vec_map.get(&idx);
        let mut entry = Map::new();
        entry.insert("doc_id".into(), Value::String(doc.doc_id.clone()));
        entry.insert("key".into(), Value::String(doc.key.clone()));
        entry.insert("score".into(), json!(score));
        entry.insert("rrf_score".into(), json!(rrf));
        entry.insert("bm25_score".into(), json!(bm25_info.map(|b| b.1)));
        entry.insert("bm25_rank".into(), json!(bm25_info.map(|b| b.0)));
        entry.insert("vector_score".into(), json!(vec_info.map(|v| v.1)));
        entry.insert("vector_distance".into(), json!(vec_info.map(|v| 1.0_f32 - v.1)));
        entry.insert("vector_rank".into(), json!(vec_info.map(|v| v.0)));
        entry.insert("matched_terms".into(), json!(bm25_info.map(|b| b.2.clone()).unwrap_or_default()));
        entry.insert("namespace".into(), Value::String(doc.scope.clone()));
        entry.insert(
            "metadata".into(),
            json!({
                "key": doc.key,
                "scope": doc.scope,
                "tags": doc.tags,
                "updated_at_ms": doc.created_at_ms,
            }),
        );
        entry.insert("created_at_ms".into(), json!(doc.created_at_ms));
        if include_records {
            entry.insert("record".into(), doc.record.clone());
            entry.insert("version".into(), json!(doc.version));
            entry.insert("updated_at_ms".into(), json!(doc.updated_at_ms));
        }
        hits.push(Value::Object(entry));
    }

    Ok(json!({
        "mode": mode,
        "count": hits.len(),
        "hits": hits,
    }))
}

#[cfg(test)]
mod hybrid_index_tests {
    use super::hybrid_index_search;
    use crate::error::Failure;
    use crate::session::Session;
    use serde_json::{json, Map, Value};
    use tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS;

    fn run_query(query: &str) -> crate::error::OpResult<Value> {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        {
            let session = Session::new(&connection, "test", None, true);
            crate::schema::initialize_schema(&session).unwrap();
        }
        let session = Session::new(&connection, "test", None, false);
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), json!(1));
        payload.insert("query".to_owned(), Value::String(query.to_owned()));
        hybrid_index_search(&session, &payload)
    }

    #[test]
    fn hybrid_index_search_validates_query_bound_after_trim() {
        let padded_4097 = format!(" {} ", "a".repeat(HYBRID_INDEX_MAX_QUERY_CHARS - 1));
        assert_eq!(padded_4097.chars().count(), HYBRID_INDEX_MAX_QUERY_CHARS + 1);
        let ok_padded = run_query(&padded_4097).unwrap();
        assert_eq!(ok_padded["count"], 0);

        let exact_padded = format!("  {}  ", "中".repeat(HYBRID_INDEX_MAX_QUERY_CHARS));
        let ok_exact = run_query(&exact_padded).unwrap();
        assert_eq!(ok_exact["count"], 0);

        let whitespace_only = " ".repeat(HYBRID_INDEX_MAX_QUERY_CHARS + 10);
        let ok_empty = run_query(&whitespace_only).unwrap();
        assert_eq!(ok_empty["mode"], "empty");
        assert_eq!(ok_empty["count"], 0);

        let too_long = format!(" {} ", "a".repeat(HYBRID_INDEX_MAX_QUERY_CHARS + 1));
        let err = run_query(&too_long).unwrap_err();
        assert!(matches!(err, Failure::Storage(ref s) if s.code == "database_protocol_error"));
    }
}
