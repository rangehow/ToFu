//! SQLite callbacks for native checkpoint rows, accepted-attempt handoff,
//! whole Goal transactions (13 nested IO operations), and logical outbox capture
//! (`native_checkpoint_rows.py`, `native_checkpoint_handoff.py`,
//! `native_checkpoint_goal.py`, `native_checkpoint_goal_reads.py`,
//! `native_checkpoint_outbox.py`).

use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::controller::ControllerCore;
use super::{CALLBACK_FORMAT, ENVELOPE_BYTES, FENCES_NS, HEADERS_NS, REPLAY_FORMAT, SNAPSHOTS_NS};
use crate::codec;
use crate::error::{Failure, OpResult, StorageError};
use crate::json as pyjson;
use crate::ops;
use crate::params;
use crate::session::{Session, SqlValue};

fn now_ms_positive() -> i64 {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    (ms.min(i64::MAX as u128) as i64).max(1)
}

fn refuse(code: &str) -> Failure {
    StorageError::new(code, "Native checkpoint storage request refused").into()
}

fn refuse_protocol() -> Failure {
    refuse("database_protocol_error")
}

fn refuse_integrity() -> Failure {
    refuse("database_integrity")
}

fn refuse_conflict() -> Failure {
    refuse("database_conflict")
}

fn strict_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) if number.is_u64() => number.as_u64(),
        _ => None,
    }
}

fn strict_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) if number.is_i64() => number.as_i64(),
        _ => None,
    }
}

fn owner_i64(owner: u64) -> OpResult<i64> {
    i64::try_from(owner).map_err(|_| refuse_protocol())
}

pub fn task_key(tenant: u64, owner: u64, task: &str) -> String {
    let encoded = pyjson::dumps(&json!([tenant, owner, task]));
    hex::encode(Sha256::digest(&encoded))
}

fn envelope(tenant: u64, owner: u64, task: &str, value: &Value) -> Value {
    json!({
        "format": CALLBACK_FORMAT,
        "tenant_id": tenant,
        "owner_user_id": owner,
        "task_id": task,
        "value": value,
    })
}

fn validate_value(owner: u64, value: &Value, task: &str, maximum: usize) -> OpResult<()> {
    let Some(map) = value.as_object() else {
        return Err(refuse_integrity());
    };
    if map.get("owner_user_id").and_then(strict_u64) != Some(owner)
        || map.get("task_id").and_then(Value::as_str) != Some(task)
    {
        return Err(refuse_integrity());
    }
    if pyjson::dumps(value).len() > maximum {
        return Err(refuse_integrity());
    }
    Ok(())
}

fn decode_envelope(tenant: u64, owner: u64, raw: &SqlValue, task: &str, maximum: usize) -> OpResult<Value> {
    let bytes = match raw {
        SqlValue::Blob(bytes) | SqlValue::JsonBytes(bytes) => bytes.as_slice(),
        SqlValue::Text(text) => text.as_bytes(),
        _ => return Err(refuse_integrity()),
    };
    let parsed = pyjson::loads(bytes).map_err(|_| refuse_integrity())?;
    let Some(map) = parsed.as_object() else {
        return Err(refuse_integrity());
    };
    if map.len() != 5
        || !["format", "tenant_id", "owner_user_id", "task_id", "value"].iter().all(|k| map.contains_key(*k))
        || map["format"].as_str() != Some(CALLBACK_FORMAT)
        || strict_u64(&map["tenant_id"]) != Some(tenant)
        || strict_u64(&map["owner_user_id"]) != Some(owner)
        || map["task_id"].as_str() != Some(task)
    {
        return Err(refuse_integrity());
    }
    let value = map["value"].clone();
    validate_value(owner, &value, task, maximum)?;
    Ok(value)
}

fn projection(alias: &str, maximum: usize, identity_bytes: usize) -> String {
    let limit = maximum.saturating_add(identity_bytes).saturating_mul(6).saturating_add(ENVELOPE_BYTES);
    format!("CASE WHEN LENGTH(CAST({alias}.value_json AS BLOB)) <= {limit} THEN {alias}.value_json ELSE NULL END")
}

fn read_header(
    core: &ControllerCore,
    session: &Session<'_>,
    task: &str,
    key: &str,
    maximum: usize,
) -> OpResult<Option<Value>> {
    let proj = projection("h", maximum, core.config.identity_bytes);
    let sql = format!(
        "SELECT {proj} AS value_json, h.version, \
         f.record_key IS NOT NULL AS native_replay_passive FROM (SELECT ? AS record_key) k \
         LEFT JOIN storage_records h ON h.namespace=? AND h.record_key=k.record_key \
         LEFT JOIN storage_records f ON f.namespace=? AND f.record_key=k.record_key"
    );
    let row = session.fetch_one(&sql, &params![key, HEADERS_NS, FENCES_NS])?.ok_or_else(refuse_integrity)?;
    if row.get("native_replay_passive").truthy() {
        return Err(refuse_conflict());
    }
    if row.get("version").is_null() {
        return Ok(None);
    }
    let value =
        decode_envelope(core.config.tenant_id, core.config.owner_user_id, row.get("value_json"), task, maximum)?;
    let version = match row.get("version") {
        SqlValue::Integer(v) if *v > 0 => *v,
        _ => return Err(refuse_integrity()),
    };
    Ok(Some(json!({"ok": true, "version": version, "value": value})))
}

fn capture_write_prefix(core: &ControllerCore, session: &Session<'_>, namespace: &str, key: &str) -> OpResult<()> {
    if session.is_checkpoint_capturing() {
        let proj = projection("r", core.config.document_bytes, core.config.identity_bytes);
        let sql = format!(
            "SELECT {proj} AS value_json, r.version, r.updated_at_ms \
             FROM storage_records r WHERE r.namespace=? AND r.record_key=?"
        );
        let row = session.fetch_one(&sql, &params![namespace, key])?;
        if let Some(row) = row {
            if row.get("value_json").is_null() {
                return Err(refuse_integrity());
            }
        }
    }
    Ok(())
}

fn delete_snapshot(core: &ControllerCore, session: &Session<'_>, key: &str) -> OpResult<()> {
    capture_write_prefix(core, session, SNAPSHOTS_NS, key)?;
    session.execute("DELETE FROM storage_records WHERE namespace=? AND record_key=?", &params![SNAPSHOTS_NS, key])?;
    Ok(())
}

fn write_record(
    core: &ControllerCore,
    session: &Session<'_>,
    namespace: &str,
    key: &str,
    encoded: &[u8],
    version: i64,
    now: i64,
) -> OpResult<()> {
    capture_write_prefix(core, session, namespace, key)?;
    let affected = session.execute(
        "INSERT INTO storage_records(namespace, record_key, value_json, version, updated_at_ms) \
         VALUES (?, ?, ?, ?, ?) ON CONFLICT(namespace, record_key) DO UPDATE SET \
         value_json=excluded.value_json, version=excluded.version, updated_at_ms=excluded.updated_at_ms",
        &params![namespace, key, encoded, version, now],
    )?;
    if affected != 1 {
        return Err(refuse_integrity());
    }
    Ok(())
}

fn checkpoint_command(
    core: &ControllerCore,
    request: &Value,
    operation_suffix: &str,
    header_bytes: usize,
    callback: &dyn Fn(&Session<'_>) -> OpResult<Value>,
    deadline: Instant,
) -> Result<Value, StorageError> {
    let operation = format!("native_checkpoint.{operation_suffix}");
    let pipeline = core.backend.logical_outbox.get();
    let Some(pipeline) = pipeline.filter(|p| p.policy.capture_enabled) else {
        return core.backend.command(&operation, "", None, callback, deadline, false, None);
    };
    if !pipeline.capture_enabled() {
        return Err(StorageError::new("database_conflict", "Native checkpoint replay capture is unavailable"));
    }
    let request_id = uuid::Uuid::new_v4().simple().to_string();
    let digest = hex::encode(Sha256::digest(pyjson::dumps_sorted(request)));
    let committed: Cell<Option<usize>> = Cell::new(None);
    let capture = |session: &Session<'_>| -> OpResult<Value> {
        committed.set(None);
        session.begin_checkpoint_capture();
        let response = callback(session);
        let (mutations, steps) = session.finish_checkpoint_capture();
        let response = response?;
        if mutations.iter().any(|m| m["rowcount"].as_u64().unwrap_or(0) > 0) {
            let capture_payload = json!({
                "tenant_id": core.config.tenant_id.to_string(),
                "owner_user_id": core.config.owner_user_id,
                "native_checkpoint_replay": {
                    "format": REPLAY_FORMAT,
                    "backend": session.backend,
                    "steps": steps,
                    "header_bytes": header_bytes,
                    "identity_bytes": core.config.identity_bytes,
                },
            });
            committed.set(pipeline.capture(
                session,
                &operation,
                &request_id,
                &digest,
                None,
                &capture_payload,
                &response,
                &mutations,
            )?);
        }
        Ok(response)
    };
    let response = core.backend.command(&operation, &digest, None, &capture, deadline, false, None)?;
    pipeline.notify(committed.get());
    Ok(response)
}

/// Top-level callback dispatcher (`NativeCheckpointRows.dispatch`).
pub fn dispatch(core: &ControllerCore, request: &Value, deadline: Instant) -> Result<Value, StorageError> {
    let Some(map) = request.as_object() else {
        return Err(StorageError::protocol("Native checkpoint storage request refused"));
    };
    let operation = map.get("operation").and_then(Value::as_str).unwrap_or("");
    if matches!(operation, "goal_claim" | "goal_handoff") {
        return execute_goal(core, request, map, operation, deadline);
    }

    const REQUIRED: [&str; 8] = [
        "format",
        "operation",
        "tenant_id",
        "owner_user_id",
        "task_id",
        "header_bytes",
        "snapshot_bytes",
        "expected_version",
    ];
    let allowed: &[&str] = match operation {
        "header" | "snapshot" => &REQUIRED,
        "cas" => &[
            "format",
            "operation",
            "tenant_id",
            "owner_user_id",
            "task_id",
            "header_bytes",
            "snapshot_bytes",
            "expected_version",
            "header",
            "snapshot",
        ],
        "handoff" => &[
            "format",
            "operation",
            "tenant_id",
            "owner_user_id",
            "task_id",
            "header_bytes",
            "snapshot_bytes",
            "expected_version",
            "header",
            "snapshot",
            "source",
            "resume",
        ],
        _ => return Err(StorageError::protocol("Native checkpoint storage request refused")),
    };
    if !REQUIRED.iter().all(|k| map.contains_key(*k))
        || !map.keys().all(|k| allowed.contains(&k.as_str()))
        || map["format"].as_str() != Some(CALLBACK_FORMAT)
        || strict_u64(&map["tenant_id"]) != Some(core.config.tenant_id)
        || strict_u64(&map["owner_user_id"]) != Some(core.config.owner_user_id)
    {
        return Err(StorageError::protocol("Native checkpoint storage request refused"));
    }
    let Some(task) = map["task_id"].as_str() else {
        return Err(StorageError::protocol("Native checkpoint storage request refused"));
    };
    if task.is_empty() || task.len() > core.config.identity_bytes {
        return Err(StorageError::protocol("Native checkpoint storage request refused"));
    }
    let header_bytes = strict_u64(&map["header_bytes"])
        .and_then(|v| usize::try_from(v).ok())
        .filter(|v| *v > 0 && *v <= core.config.document_bytes)
        .ok_or_else(|| StorageError::protocol("Native checkpoint storage request refused"))?;
    let snapshot_bytes = strict_u64(&map["snapshot_bytes"])
        .and_then(|v| usize::try_from(v).ok())
        .filter(|v| *v > 0 && *v <= core.config.document_bytes)
        .ok_or_else(|| StorageError::protocol("Native checkpoint storage request refused"))?;
    let expected = strict_i64(&map["expected_version"])
        .filter(|v| *v >= 0)
        .ok_or_else(|| StorageError::protocol("Native checkpoint storage request refused"))?;

    let key = task_key(core.config.tenant_id, core.config.owner_user_id, task);

    match operation {
        "handoff" => execute_handoff(core, request, map, task, &key, header_bytes, snapshot_bytes, expected, deadline),
        "header" => {
            if expected != 0 {
                return Err(StorageError::protocol("Native checkpoint storage request refused"));
            }
            core.backend.query(
                |session| {
                    Ok(read_header(core, session, task, &key, header_bytes)?
                        .unwrap_or_else(|| json!({"ok": true, "version": 0})))
                },
                deadline,
            )
        }
        "snapshot" => core.backend.query(
            |session| {
                let h_proj = projection("h", header_bytes, core.config.identity_bytes);
                let s_proj = projection("s", snapshot_bytes, core.config.identity_bytes);
                let sql = format!(
                    "SELECT {h_proj} AS header_json, {s_proj} AS snapshot_json, \
                     h.version AS header_version, s.version AS snapshot_version \
                     , f.record_key IS NOT NULL AS native_replay_passive \
                     FROM storage_records h LEFT JOIN storage_records s \
                     ON s.namespace=? AND s.record_key=h.record_key \
                     LEFT JOIN storage_records f ON f.namespace=? AND f.record_key=h.record_key \
                     WHERE h.namespace=? AND h.record_key=?"
                );
                let row = session.fetch_one(&sql, &params![SNAPSHOTS_NS, FENCES_NS, HEADERS_NS, key.as_str()])?;
                if let Some(ref r) = row {
                    if r.get("native_replay_passive").truthy() {
                        return Err(refuse_conflict());
                    }
                }
                let Some(row) = row else {
                    return Ok(json!({"ok": false, "error": "conflict"}));
                };
                if row.get("header_version") != &SqlValue::Integer(expected) {
                    return Ok(json!({"ok": false, "error": "conflict"}));
                }
                decode_envelope(
                    core.config.tenant_id,
                    core.config.owner_user_id,
                    row.get("header_json"),
                    task,
                    header_bytes,
                )?;
                if row.get("snapshot_version").is_null() {
                    return Ok(json!({"ok": true, "version": expected}));
                }
                let snap_ver = match row.get("snapshot_version") {
                    SqlValue::Integer(v) if *v > 0 && *v <= expected => *v,
                    _ => return Err(refuse_integrity()),
                };
                let _ = snap_ver;
                let value = decode_envelope(
                    core.config.tenant_id,
                    core.config.owner_user_id,
                    row.get("snapshot_json"),
                    task,
                    snapshot_bytes,
                )?;
                Ok(json!({"ok": true, "version": expected, "value": value}))
            },
            deadline,
        ),
        "cas" => {
            if expected == i64::MAX || !map.contains_key("header") {
                return Err(StorageError::protocol("Native checkpoint storage request refused"));
            }
            validate_value(core.config.owner_user_id, &map["header"], task, header_bytes)
                .map_err(|f| crate::error::map_failure(f, false))?;
            let header_bytes_encoded =
                pyjson::dumps(&envelope(core.config.tenant_id, core.config.owner_user_id, task, &map["header"]));
            let snapshot_encoded = if let Some(snapshot) = map.get("snapshot") {
                validate_value(core.config.owner_user_id, snapshot, task, snapshot_bytes)
                    .map_err(|f| crate::error::map_failure(f, false))?;
                Some(pyjson::dumps(&envelope(core.config.tenant_id, core.config.owner_user_id, task, snapshot)))
            } else {
                None
            };
            let compare_exchange = |session: &Session<'_>| -> OpResult<Value> {
                session.lock_key(HEADERS_NS, &key);
                let actual = read_header(core, session, task, &key, header_bytes)?;
                let actual_version = actual.as_ref().and_then(|v| v["version"].as_i64()).unwrap_or(0);
                if actual_version != expected {
                    return Ok(json!({"ok": false, "error": "conflict"}));
                }
                let now = now_ms_positive();
                write_record(core, session, HEADERS_NS, &key, &header_bytes_encoded, expected + 1, now)?;
                if let Some(ref snap_bytes) = snapshot_encoded {
                    write_record(core, session, SNAPSHOTS_NS, &key, snap_bytes, expected + 1, now)?;
                }
                Ok(json!({"ok": true, "version": expected + 1}))
            };
            checkpoint_command(core, request, "cas", header_bytes, &compare_exchange, deadline)
        }
        _ => Err(StorageError::protocol("Native checkpoint storage request refused")),
    }
}

// ── Accepted-attempt handoff (`native_checkpoint_handoff.py`) ───────────────

fn handoff_attempt(
    session: &Session<'_>,
    owner: i64,
    conversation: &str,
    turn: &str,
    attempt: &str,
    maximum: usize,
    include_config: bool,
) -> OpResult<Option<Value>> {
    let mut columns = String::from("a.attempt_id, a.task_id, a.conversation_id, a.turn_id, a.status, a.operation");
    if include_config {
        let limit = maximum.saturating_mul(6);
        columns.push_str(&format!(
            ", CASE WHEN LENGTH(CAST(a.config_json AS BLOB)) <= {limit} THEN a.config_json ELSE NULL END AS config_json"
        ));
    }
    let sql = format!(
        "SELECT {columns} FROM storage_generation_attempts a \
         WHERE a.attempt_id=? AND a.conversation_id=? AND a.turn_id=? \
         AND EXISTS (SELECT 1 FROM storage_conversation_turns t \
         WHERE t.conversation_id=a.conversation_id AND t.turn_id=a.turn_id AND t.user_id=?)"
    );
    let Some(row) = session.fetch_one_for_update(&sql, &params![attempt, conversation, turn, owner])? else {
        return Ok(None);
    };
    let mut result = Map::new();
    for (wire, column) in [
        ("attemptId", "attempt_id"),
        ("taskId", "task_id"),
        ("conversationId", "conversation_id"),
        ("turnId", "turn_id"),
        ("status", "status"),
        ("operation", "operation"),
    ] {
        result.insert(wire.into(), row.require(column)?.to_json()?);
    }
    if include_config {
        if row.get("config_json").is_null() {
            return Err(refuse_integrity());
        }
        let config = ops::turns::stored_object(row.get("config_json"), "native accepted attempt config")?;
        let config_val = Value::Object(config);
        if pyjson::dumps(&config_val).len() > maximum {
            return Err(refuse_integrity());
        }
        result.insert("config".into(), config_val);
    }
    Ok(Some(Value::Object(result)))
}

#[allow(clippy::too_many_arguments)]
fn execute_handoff(
    core: &ControllerCore,
    request: &Value,
    map: &Map<String, Value>,
    target: &str,
    target_key: &str,
    header_bytes: usize,
    snapshot_bytes: usize,
    expected_version: i64,
    deadline: Instant,
) -> Result<Value, StorageError> {
    let proto = || StorageError::protocol("Native checkpoint storage request refused");
    if !["header", "snapshot", "source", "resume"].iter().all(|k| map.contains_key(*k)) {
        return Err(proto());
    }
    let Some(source) = map["source"].as_object() else {
        return Err(proto());
    };
    let Some(resume) = map["resume"].as_object() else {
        return Err(proto());
    };
    if source.len() != 3
        || !["task_id", "expected_version", "header"].iter().all(|k| source.contains_key(*k))
        || resume.len() != 6
        || !["conversation_id", "turn_id", "source_attempt_id", "target_attempt_id", "source_task_id", "reserved_micro"]
            .iter()
            .all(|k| resume.contains_key(*k))
    {
        return Err(proto());
    }
    let source_expected =
        strict_i64(&source["expected_version"]).filter(|v| *v > 0 && *v < i64::MAX).ok_or_else(proto)?;
    let source_task = source["task_id"].as_str().ok_or_else(proto)?;
    let resume_source_task = resume["source_task_id"].as_str().ok_or_else(proto)?;
    if expected_version != 0 || source_task != resume_source_task || source_task == target {
        return Err(proto());
    }
    for name in ["conversation_id", "turn_id", "source_attempt_id", "target_attempt_id", "source_task_id"] {
        let Some(s) = resume[name].as_str() else {
            return Err(proto());
        };
        if s.is_empty() || s.len() > core.config.identity_bytes {
            return Err(proto());
        }
    }
    let conversation = resume["conversation_id"].as_str().ok_or_else(proto)?;
    let turn = resume["turn_id"].as_str().ok_or_else(proto)?;
    let source_attempt_id = resume["source_attempt_id"].as_str().ok_or_else(proto)?;
    let target_attempt_id = resume["target_attempt_id"].as_str().ok_or_else(proto)?;

    let owner = core.config.owner_user_id;
    let owner_sql = owner_i64(owner).map_err(|f| crate::error::map_failure(f, false))?;
    for (val, task_name, max_bytes) in [
        (&map["header"], target, header_bytes),
        (&map["snapshot"], target, snapshot_bytes),
        (&source["header"], source_task, header_bytes),
    ] {
        validate_value(owner, val, task_name, max_bytes).map_err(|f| crate::error::map_failure(f, false))?;
    }
    let source_key = task_key(core.config.tenant_id, owner, source_task);
    if target_key == source_key {
        return Err(StorageError::new("database_integrity", "Native checkpoint storage request refused"));
    }
    let enc_source_header = pyjson::dumps(&envelope(core.config.tenant_id, owner, source_task, &source["header"]));
    let enc_target_header = pyjson::dumps(&envelope(core.config.tenant_id, owner, target, &map["header"]));
    let enc_target_snapshot = pyjson::dumps(&envelope(core.config.tenant_id, owner, target, &map["snapshot"]));

    let transfer = |session: &Session<'_>| -> OpResult<Value> {
        session.lock_key("turn_conversation", &format!("{owner}:{conversation}"));
        let mut attempt_ids = BTreeSet::new();
        attempt_ids.insert(source_attempt_id);
        attempt_ids.insert(target_attempt_id);
        let mut attempts = std::collections::HashMap::new();
        for attempt_id in attempt_ids {
            let loaded = handoff_attempt(
                session,
                owner_sql,
                conversation,
                turn,
                attempt_id,
                core.config.document_bytes,
                attempt_id == target_attempt_id,
            )?;
            attempts.insert(attempt_id, loaded);
        }
        if attempts.values().any(Option::is_none) {
            return Ok(json!({"ok": false, "error": "ineligible"}));
        }
        let turn_row = session.fetch_one_for_update(
            "SELECT turn_id, conversation_id, current_attempt_id, status FROM storage_conversation_turns \
             WHERE conversation_id=? AND turn_id=? AND user_id=?",
            &params![conversation, turn, owner_sql],
        )?;
        let Some(turn_row) = turn_row else {
            return Ok(json!({"ok": false, "error": "ineligible"}));
        };
        let mut locked_keys = [source_key.as_str(), target_key];
        locked_keys.sort_unstable();
        for k in locked_keys {
            session.lock_key(HEADERS_NS, k);
        }
        if session
            .fetch_one(
                "SELECT 1 AS present FROM storage_records WHERE record_key=? AND namespace IN (?, ?)",
                &params![target_key, HEADERS_NS, SNAPSHOTS_NS],
            )?
            .is_some()
        {
            return Ok(json!({"ok": false, "error": "conflict"}));
        }
        let Some(current) = read_header(core, session, source_task, &source_key, header_bytes)? else {
            return Ok(json!({"ok": false, "error": "conflict"}));
        };
        let mut snapshot = Value::Null;
        if map["header"].get("phase").and_then(Value::as_str) == Some("tools_pending") {
            let proj = projection("s", snapshot_bytes, core.config.identity_bytes);
            let sql =
                format!("SELECT {proj} AS value_json FROM storage_records s WHERE s.namespace=? AND s.record_key=?");
            if let Some(saved) = session.fetch_one(&sql, &params![SNAPSHOTS_NS, source_key.as_str()])? {
                snapshot = decode_envelope(
                    core.config.tenant_id,
                    owner,
                    saved.get("value_json"),
                    source_task,
                    snapshot_bytes,
                )?;
            }
        }
        let mut turn_doc = Map::new();
        for (wire, column) in [
            ("turnId", "turn_id"),
            ("conversationId", "conversation_id"),
            ("currentAttemptId", "current_attempt_id"),
            ("status", "status"),
        ] {
            turn_doc.insert(wire.into(), turn_row.require(column)?.to_json()?);
        }
        let Some(accepted_attempt) = attempts.get(target_attempt_id).and_then(Option::as_ref) else {
            return Ok(json!({"ok": false, "error": "ineligible"}));
        };
        let Some(source_attempt) = attempts.get(source_attempt_id).and_then(Option::as_ref) else {
            return Ok(json!({"ok": false, "error": "ineligible"}));
        };
        let observations = json!({
            "accepted": accepted_attempt,
            "source_attempt": source_attempt,
            "turn": Value::Object(turn_doc),
            "source_header": current["value"],
            "source_version": current["version"],
            "source_snapshot": snapshot,
        });
        if let Some(error_name) = core.validate_handoff(request, &observations)? {
            return Ok(json!({"ok": false, "error": error_name}));
        }
        let now = now_ms_positive();
        write_record(core, session, HEADERS_NS, &source_key, &enc_source_header, source_expected + 1, now)?;
        delete_snapshot(core, session, &source_key)?;
        write_record(core, session, HEADERS_NS, target_key, &enc_target_header, 1, now)?;
        write_record(core, session, SNAPSHOTS_NS, target_key, &enc_target_snapshot, 1, now)?;
        Ok(json!({"ok": true, "version": 1}))
    };

    checkpoint_command(core, request, "handoff", header_bytes, &transfer, deadline)
}

// ── Whole Goal transaction & 13 nested IO ops (`native_checkpoint_goal*.py`) ─

pub struct GoalTransaction<'a, 'c> {
    core: &'a ControllerCore,
    session: &'a Session<'c>,
    header_bytes: usize,
    snapshot_bytes: usize,
    evidence_bytes: usize,
    owner_sql: i64,
    locked_runs: HashSet<(String, String)>,
}

impl<'a, 'c> GoalTransaction<'a, 'c> {
    pub fn new(
        core: &'a ControllerCore,
        session: &'a Session<'c>,
        header_bytes: usize,
        snapshot_bytes: usize,
        evidence_bytes: usize,
        owner_sql: i64,
    ) -> Self {
        Self { core, session, header_bytes, snapshot_bytes, evidence_bytes, owner_sql, locked_runs: HashSet::new() }
    }

    fn bounded(&self, column: &str) -> String {
        let limit = self.evidence_bytes.saturating_mul(6);
        format!("CASE WHEN LENGTH(CAST({column} AS BLOB)) <= {limit} THEN {column} ELSE NULL END AS {column}")
    }

    fn decoded(&self, raw: &SqlValue) -> OpResult<Value> {
        if raw.is_null() {
            return Err(refuse_integrity());
        }
        let value = codec::load(raw)?;
        if pyjson::dumps(&value).len() > self.evidence_bytes {
            return Err(refuse_integrity());
        }
        Ok(value)
    }

    fn lock_run(&mut self, run: &str, label: &str) -> OpResult<bool> {
        let identity = (run.to_owned(), label.to_owned());
        if !self.locked_runs.contains(&identity) {
            let found = self.session.fetch_one_for_update(
                "SELECT id FROM orchestration_runs WHERE id=? AND user_id=? AND tenant_id=?",
                &params![run, self.owner_sql, label],
            )?;
            if found.is_none() {
                return Ok(false);
            }
            self.locked_runs.insert(identity);
        }
        Ok(true)
    }

    fn cursor(&self, run: &str, label: &str) -> OpResult<i64> {
        let row = self
            .session
            .fetch_one(
                "SELECT COALESCE(MAX(seq), -1)+1 AS cursor FROM orchestration_run_events \
                 WHERE run_id=? AND user_id=? AND tenant_id=?",
                &params![run, self.owner_sql, label],
            )?
            .ok_or_else(refuse_integrity)?;
        row.int("cursor")
    }

    fn op_event(&mut self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 3 {
            return Err(refuse_protocol());
        }
        let run = payload.get("run").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let label = payload.get("label").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let sequence = payload.get("sequence").and_then(strict_i64).filter(|v| *v >= 0).ok_or_else(refuse_protocol)?;
        if !self.lock_run(run, label)? {
            return Ok(Value::Null);
        }
        let sql = format!(
            "SELECT {} FROM orchestration_run_events WHERE run_id=? AND user_id=? AND tenant_id=? AND seq=?",
            self.bounded("payload")
        );
        let Some(row) = self.session.fetch_one(&sql, &params![run, self.owner_sql, label, sequence])? else {
            return Ok(Value::Null);
        };
        self.decoded(row.get("payload"))
    }

    fn op_run(&mut self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 2 {
            return Err(refuse_protocol());
        }
        let run = payload.get("run").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let label = payload.get("label").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        if !self.lock_run(run, label)? {
            return Ok(Value::Null);
        }
        let fields = ["definition", "input", "error", "final"]
            .into_iter()
            .map(|col| self.bounded(col))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id, user_id, tenant_id, orch_id, name, {fields}, status, created_by, \
             created_at, updated_at, finished_at, continuity_pending, error IS NULL AS error_missing \
             FROM orchestration_runs WHERE id=? AND user_id=? AND tenant_id=?"
        );
        let Some(row) = self.session.fetch_one(&sql, &params![run, self.owner_sql, label])? else {
            return Ok(Value::Null);
        };
        if row.get("definition").is_null()
            || row.get("input").is_null()
            || row.get("final").is_null()
            || (row.get("error").is_null() && !row.get("error_missing").truthy())
        {
            return Err(refuse_integrity());
        }
        let mut events = Vec::with_capacity(2);
        for (predicate, order) in
            [("type IN ('goal_run_started','goal_run_transition')", "DESC"), ("type='goal_run_started'", "ASC")]
        {
            let ev_sql = format!(
                "SELECT {} FROM orchestration_run_events \
                 WHERE run_id=? AND user_id=? AND tenant_id=? AND {predicate} ORDER BY seq {order} LIMIT 1",
                self.bounded("payload")
            );
            let ev_row = self.session.fetch_one(&ev_sql, &params![run, self.owner_sql, label])?;
            let decoded = match ev_row {
                Some(r) => self.decoded(r.get("payload"))?,
                None => Value::Object(Map::new()),
            };
            events.push(decoded);
        }
        let event_obj = events[0].as_object();
        let started_obj = events[1].as_object();
        let core_doc = json!({
            "id": row.require("id")?.to_json()?,
            "owner": row.require("user_id")?.to_json()?,
            "tenant_label": row.require("tenant_id")?.to_json()?,
            "orch_id": row.require("orch_id")?.to_json()?,
            "name": row.require("name")?.to_json()?,
            "definition": self.decoded(row.get("definition"))?,
            "input": row.require("input")?.to_json()?,
            "created_by": row.require("created_by")?.to_json()?,
            "created_at": row.require("created_at")?.to_json()?,
        });
        let state_doc = json!({
            "continuity_pending": row.get("continuity_pending").truthy(),
            "status": row.require("status")?.to_json()?,
            "final_text": row.require("final")?.to_json()?,
            "error": ops::workflows::runs::decode_run_error(row.get("error"))?,
            "updated_at": row.require("updated_at")?.to_json()?,
            "finished_at": row.require("finished_at")?.to_json()?,
            "next_event_sequence": self.cursor(run, label)?,
            "goal_status": event_obj.and_then(|m| m.get("status")).cloned().unwrap_or_else(|| json!("")),
            "goal_reason": event_obj.and_then(|m| m.get("reason")).cloned().unwrap_or_else(|| json!("")),
            "goal_policy": started_obj.and_then(|m| m.get("policy")).cloned().unwrap_or_else(|| json!({})),
            "goal_outcome": event_obj.and_then(|m| m.get("outcome")).cloned().unwrap_or_else(|| json!({})),
            "goal_stop_report": event_obj.and_then(|m| m.get("stopReport")).cloned().unwrap_or_else(|| json!("")),
        });
        Ok(Value::Array(vec![core_doc, state_doc]))
    }

    fn op_attempt(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 1 {
            return Err(refuse_protocol());
        }
        let id = payload.get("id").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let sql = format!(
            "SELECT a.attempt_id, a.task_id, a.conversation_id, a.turn_id, a.status, a.operation, a.command_id, {} \
             FROM storage_generation_attempts a \
             WHERE a.attempt_id=? AND EXISTS (SELECT 1 FROM storage_conversation_turns t \
             WHERE t.turn_id=a.turn_id AND t.conversation_id=a.conversation_id AND t.user_id=?)",
            self.bounded("config_json")
        );
        let Some(row) = self.session.fetch_one_for_update(&sql, &params![id, self.owner_sql])? else {
            return Ok(Value::Null);
        };
        let mut doc = Map::new();
        for (wire, column) in [
            ("attemptId", "attempt_id"),
            ("taskId", "task_id"),
            ("conversationId", "conversation_id"),
            ("turnId", "turn_id"),
            ("status", "status"),
            ("operation", "operation"),
            ("commandId", "command_id"),
        ] {
            doc.insert(wire.into(), row.require(column)?.to_json()?);
        }
        doc.insert("config".into(), self.decoded(row.get("config_json"))?);
        Ok(Value::Object(doc))
    }

    fn op_turn(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 2 {
            return Err(refuse_protocol());
        }
        let conversation = payload.get("conversation").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let id = payload.get("id").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let Some(row) = self.session.fetch_one_for_update(
            "SELECT turn_id, conversation_id, parent_turn_id, current_attempt_id, status, lane_id, actor, kind \
             FROM storage_conversation_turns WHERE conversation_id=? AND turn_id=? AND user_id=?",
            &params![conversation, id, self.owner_sql],
        )?
        else {
            return Ok(Value::Null);
        };
        let mut doc = Map::new();
        for (wire, column) in [
            ("turnId", "turn_id"),
            ("conversationId", "conversation_id"),
            ("parentTurnId", "parent_turn_id"),
            ("currentAttemptId", "current_attempt_id"),
            ("status", "status"),
            ("laneId", "lane_id"),
            ("actor", "actor"),
            ("kind", "kind"),
        ] {
            doc.insert(wire.into(), row.require(column)?.to_json()?);
        }
        Ok(Value::Object(doc))
    }

    fn op_record(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 1 {
            return Err(refuse_protocol());
        }
        let task = payload.get("task").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let sql = format!(
            "SELECT {}, version, updated_at_ms FROM storage_records WHERE namespace=? AND record_key=?",
            self.bounded("value_json")
        );
        let Some(row) = self.session.fetch_one_for_update(&sql, &params!["task_results", task])? else {
            return Ok(Value::Null);
        };
        let raw = self.decoded(row.get("value_json"))?;
        let Some(raw_obj) = raw.as_object() else {
            return Ok(Value::Null);
        };
        if raw_obj.get("user_id").and_then(strict_u64) != Some(self.core.config.owner_user_id) {
            return Ok(Value::Null);
        }
        let value = ops::core::records::load_record_value("task_results", row.get("value_json"))?;
        Ok(json!({
            "value": value,
            "version": row.require("version")?.to_json()?,
            "updated_at_ms": row.require("updated_at_ms")?.to_json()?,
        }))
    }

    fn wallet_id(&self) -> OpResult<Option<String>> {
        let mut row = self
            .session
            .fetch_one_for_update("SELECT id FROM tenant_users WHERE owner_user_id=?", &params![self.owner_sql])?;
        if row.is_none() {
            self.session.lock_key("identity.owner.allocate", "owner_user_id");
            row = self
                .session
                .fetch_one_for_update("SELECT id FROM tenant_users WHERE owner_user_id=?", &params![self.owner_sql])?;
        }
        if let Some(row) = row {
            let id = row.require("id")?.text_or_empty();
            self.session.lock_key("billing.wallet", &id);
            return Ok(Some(id));
        }
        Ok(None)
    }

    fn op_wallet(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        if !payload.is_empty() {
            return Err(refuse_protocol());
        }
        Ok(match self.wallet_id()? {
            Some(id) => Value::String(id),
            None => Value::Null,
        })
    }

    fn op_ledger(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 4 {
            return Err(refuse_protocol());
        }
        let wallet = payload.get("wallet").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let kind = payload.get("kind").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let reference = payload.get("reference").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let root = payload.get("root").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        if self.wallet_id()?.as_deref() != Some(wallet) {
            return Err(refuse_protocol());
        }
        let sql = format!(
            "SELECT id, user_id, ts, amount_micro, kind, ref_type, ref_id, balance_after_micro, {} \
             FROM billing_ledger WHERE user_id=? AND kind=? AND ref_type=? AND ref_id=? LIMIT 1",
            self.bounded("note")
        );
        let Some(row) = self.session.fetch_one(&sql, &params![wallet, kind, reference, root])? else {
            return Ok(Value::Null);
        };
        if row.get("note").is_null() {
            return Err(refuse_integrity());
        }
        ops::billing::ledger_document(&row)
    }

    fn read_goal_header(&self, task: &str) -> OpResult<Option<Value>> {
        let key = task_key(self.core.config.tenant_id, self.core.config.owner_user_id, task);
        self.session.lock_key(HEADERS_NS, &key);
        let value = read_header(self.core, self.session, task, &key, self.header_bytes)?;
        Ok(value.map(|v| json!({"value": v["value"], "version": v["version"]})))
    }

    fn op_header(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 1 {
            return Err(refuse_protocol());
        }
        let task = payload.get("task").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        Ok(self.read_goal_header(task)?.unwrap_or(Value::Null))
    }

    fn op_snapshot(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 2 {
            return Err(refuse_protocol());
        }
        let task = payload.get("task").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let version = payload.get("version").and_then(strict_i64).filter(|v| *v >= 0).ok_or_else(refuse_protocol)?;
        let current = self.read_goal_header(task)?;
        if version != 0 && current.as_ref().and_then(|v| v["version"].as_i64()) != Some(version) {
            return Err(refuse_conflict());
        }
        let key = task_key(self.core.config.tenant_id, self.core.config.owner_user_id, task);
        let proj = projection("s", self.snapshot_bytes, self.core.config.identity_bytes);
        let sql =
            format!("SELECT {proj} AS value_json, version FROM storage_records s WHERE namespace=? AND record_key=?");
        let Some(row) = self.session.fetch_one(&sql, &params![SNAPSHOTS_NS, key.as_str()])? else {
            return Ok(Value::Null);
        };
        if version != 0 {
            match row.get("version") {
                SqlValue::Integer(v) if *v > 0 && *v <= version => {}
                _ => return Err(refuse_integrity()),
            }
        }
        decode_envelope(
            self.core.config.tenant_id,
            self.core.config.owner_user_id,
            row.get("value_json"),
            task,
            self.snapshot_bytes,
        )
    }

    fn op_put(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 4 {
            return Err(refuse_protocol());
        }
        let task = payload.get("task").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let namespace = payload.get("namespace").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let expected = payload.get("expected").and_then(strict_i64).ok_or_else(refuse_protocol)?;
        let value = payload.get("value").ok_or_else(refuse_protocol)?;
        let (private, maximum) = match namespace {
            "header" => (HEADERS_NS, self.header_bytes),
            "snapshot" => (SNAPSHOTS_NS, self.snapshot_bytes),
            _ => return Err(refuse_protocol()),
        };
        validate_value(self.core.config.owner_user_id, value, task, maximum)?;
        let key = task_key(self.core.config.tenant_id, self.core.config.owner_user_id, task);
        self.session.lock_key(HEADERS_NS, &key);
        let row = self.session.fetch_one(
            "SELECT version FROM storage_records WHERE namespace=? AND record_key=?",
            &params![private, key.as_str()],
        )?;
        let current_ver = row.as_ref().and_then(|r| r.opt_int("version")).unwrap_or(0);
        if current_ver != expected || !(0..i64::MAX).contains(&expected) {
            return Err(refuse_conflict());
        }
        let encoded = pyjson::dumps(&envelope(self.core.config.tenant_id, self.core.config.owner_user_id, task, value));
        write_record(self.core, self.session, private, &key, &encoded, expected + 1, now_ms_positive())?;
        Ok(Value::Bool(true))
    }

    fn op_delete_snapshot(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 1 {
            return Err(refuse_protocol());
        }
        let task = payload.get("task").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let key = task_key(self.core.config.tenant_id, self.core.config.owner_user_id, task);
        self.session.lock_key(HEADERS_NS, &key);
        delete_snapshot(self.core, self.session, &key)?;
        Ok(Value::Bool(true))
    }

    fn op_settle(&self, payload: &Map<String, Value>) -> OpResult<Value> {
        let user_id = payload.get("user_id").and_then(Value::as_str);
        if self.wallet_id()?.as_deref() != user_id || user_id.is_none() {
            return Err(refuse_protocol());
        }
        ops::billing::wallet_settle(self.session, payload)
    }

    fn op_append(&mut self, payload: &Map<String, Value>) -> OpResult<Value> {
        if payload.len() != 4 {
            return Err(refuse_protocol());
        }
        let run = payload.get("run").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let label = payload.get("label").and_then(Value::as_str).ok_or_else(refuse_protocol)?;
        let cursor = payload.get("cursor").and_then(strict_i64).filter(|v| *v >= 0).ok_or_else(refuse_protocol)?;
        let value = payload.get("value").ok_or_else(refuse_protocol)?;
        if !self.lock_run(run, label)? || self.cursor(run, label)? != cursor {
            return Err(refuse_conflict());
        }
        let mut append_payload = Map::new();
        append_payload.insert("run_id".into(), Value::String(run.to_owned()));
        append_payload.insert("user_id".into(), Value::from(self.owner_sql));
        append_payload.insert("tenant_id".into(), Value::String(label.to_owned()));
        append_payload.insert("sequence".into(), Value::from(cursor));
        append_payload.insert("event".into(), value.clone());
        let result = ops::workflows::runs::event_append(self.session, &append_payload)?;
        if result["inserted"] != Value::Bool(true) {
            return Err(refuse_conflict());
        }
        Ok(Value::Bool(true))
    }

    pub fn dispatch(&mut self, request: &Value) -> OpResult<Value> {
        let Some(map) = request.as_object() else {
            return Err(refuse_protocol());
        };
        if map.len() != 5
            || !["format", "operation", "tenant_id", "owner_user_id", "payload"].iter().all(|k| map.contains_key(*k))
            || map["format"].as_str() != Some(CALLBACK_FORMAT)
            || strict_u64(&map["tenant_id"]) != Some(self.core.config.tenant_id)
            || strict_u64(&map["owner_user_id"]) != Some(self.core.config.owner_user_id)
        {
            return Err(refuse_protocol());
        }
        let Some(operation) = map["operation"].as_str() else {
            return Err(refuse_protocol());
        };
        let Some(payload) = map["payload"].as_object() else {
            return Err(refuse_protocol());
        };
        let value = match operation {
            "goal.event" => self.op_event(payload)?,
            "goal.run" => self.op_run(payload)?,
            "goal.attempt" => self.op_attempt(payload)?,
            "goal.turn" => self.op_turn(payload)?,
            "goal.record" => self.op_record(payload)?,
            "goal.wallet" => self.op_wallet(payload)?,
            "goal.ledger" => self.op_ledger(payload)?,
            "goal.header" => self.op_header(payload)?,
            "goal.snapshot" => self.op_snapshot(payload)?,
            "goal.put" => self.op_put(payload)?,
            "goal.delete_snapshot" => self.op_delete_snapshot(payload)?,
            "goal.settle" => self.op_settle(payload)?,
            "goal.append" => self.op_append(payload)?,
            _ => return Err(refuse_protocol()),
        };
        if pyjson::dumps(&value).len() > self.evidence_bytes {
            return Err(refuse_integrity());
        }
        Ok(json!({"ok": true, "value": value}))
    }
}

fn execute_goal(
    core: &ControllerCore,
    request: &Value,
    map: &Map<String, Value>,
    operation: &str,
    deadline: Instant,
) -> Result<Value, StorageError> {
    let proto = || StorageError::protocol("Native checkpoint storage request refused");
    const FIELDS: [&str; 9] = [
        "format",
        "operation",
        "tenant_id",
        "owner_user_id",
        "header_bytes",
        "snapshot_bytes",
        "evidence_bytes",
        "authorization",
        "actors",
    ];
    if map.len() != FIELDS.len()
        || !FIELDS.iter().all(|k| map.contains_key(*k))
        || map["format"].as_str() != Some(CALLBACK_FORMAT)
        || strict_u64(&map["tenant_id"]) != Some(core.config.tenant_id)
        || strict_u64(&map["owner_user_id"]) != Some(core.config.owner_user_id)
    {
        return Err(proto());
    }
    let header_bytes = strict_u64(&map["header_bytes"])
        .and_then(|v| usize::try_from(v).ok())
        .filter(|v| *v > 0 && *v <= core.config.document_bytes)
        .ok_or_else(proto)?;
    let snapshot_bytes = strict_u64(&map["snapshot_bytes"])
        .and_then(|v| usize::try_from(v).ok())
        .filter(|v| *v > 0 && *v <= core.config.document_bytes)
        .ok_or_else(proto)?;
    let evidence_bytes = strict_u64(&map["evidence_bytes"])
        .and_then(|v| usize::try_from(v).ok())
        .filter(|v| *v > 0 && *v <= core.config.document_bytes)
        .ok_or_else(proto)?;
    let owner_sql = owner_i64(core.config.owner_user_id).map_err(|f| crate::error::map_failure(f, false))?;

    let policy_refusal: Cell<Option<&'static str>> = Cell::new(None);
    let transaction = |session: &Session<'_>| -> OpResult<Value> {
        policy_refusal.set(None);
        let authorization = &map["authorization"];
        let claim = if operation == "goal_claim" {
            authorization
        } else {
            authorization.get("claim_request").unwrap_or(&Value::Null)
        };
        let attempt_param = match claim.as_object().and_then(|c| c.get("target_attempt_id")) {
            Some(Value::String(s)) => SqlValue::Text(s.clone()),
            _ => SqlValue::Null,
        };
        let row = session.fetch_one(
            "SELECT a.conversation_id FROM storage_generation_attempts a \
             WHERE a.attempt_id=? AND EXISTS (SELECT 1 FROM storage_conversation_turns t \
             WHERE t.turn_id=a.turn_id AND t.conversation_id=a.conversation_id AND t.user_id=?)",
            &params![attempt_param, owner_sql],
        )?;
        if let Some(row) = row {
            let conv = row.require("conversation_id")?.text_or_empty();
            session.lock_key("turn_conversation", &format!("{}:{conv}", core.config.owner_user_id));
        }
        let mut goal_tx = GoalTransaction::new(core, session, header_bytes, snapshot_bytes, evidence_bytes, owner_sql);
        match core.goal_transaction(request, &mut goal_tx, deadline) {
            Ok(value) => Ok(json!({"ok": true, "value": value})),
            Err(super::controller::GoalTxError::PolicyRefusal(native_error)) => {
                policy_refusal.set(Some(native_error));
                let code = if native_error == "conflict" { "database_conflict" } else { "database_protocol_error" };
                Err(StorageError::new(code, "Native Goal transaction refused").into())
            }
            Err(super::controller::GoalTxError::Failure(failure)) => Err(failure),
        }
    };

    match checkpoint_command(core, request, operation, header_bytes, &transaction, deadline) {
        Ok(value) => Ok(value),
        Err(error) => {
            if let Some(native_error) = policy_refusal.get() {
                Ok(json!({"ok": false, "error": native_error}))
            } else {
                Err(error)
            }
        }
    }
}
