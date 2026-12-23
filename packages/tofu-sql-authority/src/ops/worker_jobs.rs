//! `operation_domains/worker_jobs`: durable worker-job claims, leases,
//! fencing, cancellation and settlement (`operations_pkg/_worker_jobs`).
//!
//! The database is the task authority: every execution starts with
//! `worker_job.claim_next` and every later write proves the returned fencing
//! token. SQLite serializes claims through its one writer.

mod process;
mod publication;

pub(super) use publication::{starts_tool_effect, AfterCancel, Publication};

use std::collections::BTreeSet;
use std::sync::OnceLock;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use self::process::process_claim_protected;
use super::timers::py::{column_str, column_text, load_or_empty};
use super::{register as add, OperationSpec, Registry};
use crate::codec::dump;
use crate::error::{fail, internal, OpResult, StorageError};
use crate::params;
use crate::payload::{char_len, integer, required_text, Payload};
use crate::session::{LeaseSnapshot, Row, Session, SqlValue};

pub fn register(registry: &mut Registry) {
    add(registry, "worker_job.active.list", OperationSpec::query(worker_job_active_list));
    add(registry, "worker_job.get", OperationSpec::query(worker_job_get));
    add(registry, "worker_job.enqueue", OperationSpec::command(true, worker_job_enqueue));
    // A retained claim ACK resolves one acquisition, never grants execution:
    // the runner revalidates the current token before entering any handler.
    add(
        registry,
        "worker_job.claim_next",
        OperationSpec::command(false, worker_job_claim_next).with_receipt_when_true("retain_claim"),
    );
    add(registry, "worker_job.claim_horizon", OperationSpec::query(worker_job_claim_horizon));
    add(registry, "worker_job.defer", OperationSpec::command(false, worker_job_defer));
    add(registry, "worker_job.heartbeat", OperationSpec::command(false, worker_job_heartbeat));
    add(registry, "worker_job.claim_state", OperationSpec::query(worker_job_claim_state));
    add(registry, "worker_job.request_cancel", OperationSpec::command(true, worker_job_request_cancel));
    add(registry, "worker_job.complete", OperationSpec::command(true, worker_job_complete));
}

const WORKER_JOB_COLUMNS: &str = "task_id, user_id, tenant_id, task_kind, payload_json, idempotency_key, \
     request_digest, status, priority, available_at_ms, claim_owner, \
     lease_deadline_ms, lease_authority_epoch, fencing_token, attempt_no, heartbeat_at_ms, \
     cancel_sequence, wake_sequence, cancel_requested_at_ms, cancel_reason, replay_cursor, \
     result_ref, error_json, created_at_ms, updated_at_ms, terminal_at_ms";

/// `generated_worker_job_contract` (source `contracts/worker_job_lifecycle_v1.json`).
const TERMINAL_STATUSES: &[&str] = &["succeeded", "failed", "cancelled"];
const MAX_CLOCK_MS: i64 = 9_223_372_036_854_775_000;
const WORKER_LEASE_MAX_NOW_MS: i64 = 9_223_372_036_854_475_000;
const WORKER_LEASE_MAX_MS: i64 = 300_000;
const WORKER_LEASE_EPOCH_CHARACTERS: usize = 32;

const MAX_JOB_PAYLOAD_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BYTES: usize = 64 * 1024;
// Caller clocks are bounded observation/evidence, never lease authority.
const MAX_CLOCK_SKEW_MS: i64 = 24 * 60 * 60 * 1000;

/// `packages/tofu-business-domains/src/automations`.
fn reserved_task_kinds() -> &'static BTreeSet<String> {
    static KINDS: OnceLock<BTreeSet<String>> = OnceLock::new();
    KINDS.get_or_init(|| {
        let schema: Value =
            serde_json::from_str(include_str!("../../../../contracts/automation_storage_v1.schema.json"))
                .expect("automation storage schema");
        schema["x-reservedTaskKinds"].as_object().expect("x-reservedTaskKinds").keys().cloned().collect()
    })
}

fn protocol(message: &str) -> crate::error::Failure {
    StorageError::protocol(message).into()
}

fn optional_text(payload: &Payload, key: &str, maximum: usize) -> OpResult<String> {
    match payload.get(key) {
        None => Ok(String::new()),
        Some(Value::String(text)) if char_len(text) <= maximum => Ok(text.clone()),
        Some(_) => Err(protocol(&format!("Invalid {key} in storage request"))),
    }
}

fn job_owner(payload: &Payload) -> OpResult<i64> {
    integer(payload, "user_id", None, Some(1), None)
}

fn optional_job_owner(payload: &Payload) -> OpResult<Option<i64>> {
    payload.get("user_id").map(|_| job_owner(payload)).transpose()
}

/// Add an owner predicate in the same order as its bound parameter.
fn owner_clause(owner: Option<i64>, parameters: &mut Vec<SqlValue>) -> &'static str {
    if let Some(owner) = owner {
        parameters.push(SqlValue::Integer(owner));
        " AND user_id=? "
    } else {
        ""
    }
}

fn wall_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `_job_now`: validate the bounded caller observation.
fn job_now(payload: &Payload) -> OpResult<i64> {
    let client_now = integer(payload, "now_ms", None, Some(0), Some(MAX_CLOCK_MS))?;
    if client_now - wall_ms() > MAX_CLOCK_SKEW_MS {
        return fail("database_protocol_error", "Worker job clock is too far ahead of the server clock");
    }
    Ok(client_now)
}

/// `_lease_authority`: fail closed on an invalid lifecycle clock.
fn lease_authority(session: &Session<'_>) -> OpResult<LeaseSnapshot> {
    let snapshot = session.worker_lease_authority()?;
    let valid = snapshot.epoch.len() == WORKER_LEASE_EPOCH_CHARACTERS
        && snapshot.epoch.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && 0 < snapshot.lease_now_ms
        && snapshot.lease_now_ms <= WORKER_LEASE_MAX_NOW_MS
        && 0 < snapshot.utc_now_ms
        && snapshot.utc_now_ms <= snapshot.lease_now_ms;
    if !valid {
        return fail("database_internal", "Worker lease authority clock is invalid");
    }
    Ok(snapshot)
}

fn col_int(row: &Row, column: &str) -> OpResult<i64> {
    row.int(column)
}

fn col_str(row: &Row, column: &str) -> OpResult<String> {
    Ok(column_str(row.require(column)?))
}

/// `_live_claim`.
fn live_claim(row: Option<&Row>, worker_id: &str, fence: i64, epoch: &str, now: i64) -> OpResult<bool> {
    let Some(row) = row else { return Ok(false) };
    Ok(col_str(row, "status")? == "running"
        && col_str(row, "claim_owner")? == worker_id
        && col_int(row, "fencing_token")? == fence
        && col_str(row, "lease_authority_epoch")? == epoch
        && (col_int(row, "lease_deadline_ms")? > now || process_claim_protected(worker_id)))
}

/// `_job_document`.
pub(crate) fn job_document(row: &Row) -> OpResult<Value> {
    Ok(json!({
        "taskId": col_str(row, "task_id")?,
        "userId": col_int(row, "user_id")?,
        "tenantId": column_text(row.require("tenant_id")?),
        "taskKind": col_str(row, "task_kind")?,
        "payload": load_or_empty(row.require("payload_json")?)?,
        "idempotencyKey": col_str(row, "idempotency_key")?,
        "status": col_str(row, "status")?,
        "priority": col_int(row, "priority")?,
        "availableAtMs": col_int(row, "available_at_ms")?,
        "claimOwner": column_text(row.require("claim_owner")?),
        "leaseDeadlineMs": col_int(row, "lease_deadline_ms")?,
        "fencingToken": col_int(row, "fencing_token")?,
        "attempt": col_int(row, "attempt_no")?,
        "heartbeatAtMs": col_int(row, "heartbeat_at_ms")?,
        "cancelSequence": col_int(row, "cancel_sequence")?,
        "wakeSequence": col_int(row, "wake_sequence")?,
        "cancelRequestedAtMs": col_int(row, "cancel_requested_at_ms")?,
        "cancelReason": column_text(row.require("cancel_reason")?),
        "replayCursor": col_int(row, "replay_cursor")?,
        "resultRef": column_text(row.require("result_ref")?),
        "error": load_or_empty(row.require("error_json")?)?,
        "createdAtMs": col_int(row, "created_at_ms")?,
        "updatedAtMs": col_int(row, "updated_at_ms")?,
        "terminalAtMs": col_int(row, "terminal_at_ms")?,
    }))
}

fn job_row(session: &Session<'_>, task_id: &str) -> OpResult<Option<Row>> {
    session.fetch_one(
        &format!("SELECT {WORKER_JOB_COLUMNS} FROM storage_worker_jobs WHERE task_id = ?"),
        &params![task_id],
    )
}

fn scoped_job_row(session: &Session<'_>, task_id: &str, owner: Option<i64>, lock: bool) -> OpResult<Option<Row>> {
    let mut parameters = vec![SqlValue::from(task_id)];
    let owner = owner_clause(owner, &mut parameters);
    let sql = format!("SELECT {WORKER_JOB_COLUMNS} FROM storage_worker_jobs WHERE task_id=?{owner}");
    if lock {
        session.fetch_one_for_update(&sql, &parameters)
    } else {
        session.fetch_one(&sql, &parameters)
    }
}

fn existing_document(row: Option<Row>, missing: &str) -> OpResult<Value> {
    match row {
        Some(row) => job_document(&row),
        None => internal(missing.to_owned()),
    }
}

pub(crate) fn worker_job_get(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let task_id = required_text(payload, "task_id", 256)?;
    let user_id = job_owner(payload)?;
    let row = session.fetch_one(
        &format!("SELECT {WORKER_JOB_COLUMNS} FROM storage_worker_jobs WHERE task_id = ? AND user_id = ?"),
        &params![&task_id, user_id],
    )?;
    match row {
        None => Ok(Value::Null),
        Some(row) => job_document(&row),
    }
}

/// `_claim_kind_filter`: the deduplicated advertised kinds.
fn claim_kinds(payload: &Payload) -> OpResult<Vec<String>> {
    let values = match payload.get("task_kinds") {
        None | Some(Value::Null) => {
            return fail("database_protocol_error", "worker_job.claim_next requires explicit task_kinds")
        }
        Some(Value::Array(values)) if (1..=32).contains(&values.len()) => values,
        Some(_) => return fail("database_protocol_error", "Invalid task_kinds in storage request"),
    };
    let mut kinds: Vec<String> = Vec::new();
    for value in values {
        let Value::String(kind) = value else {
            return fail("database_protocol_error", "Invalid task_kinds in storage request");
        };
        if kind.is_empty() || char_len(kind) > 128 {
            return fail("database_protocol_error", "Invalid task_kinds in storage request");
        }
        if !kinds.contains(kind) {
            kinds.push(kind.clone());
        }
    }
    Ok(kinds)
}

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

fn worker_job_active_list(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let Some(raw_owner) = payload.get("user_id") else {
        return fail("database_protocol_error", "Worker activity requires an explicit owner scope");
    };
    let owner = if raw_owner.is_null() { None } else { Some(job_owner(payload)?) };
    let kinds = claim_kinds(payload)?;
    let owner_clause = if owner.is_some() { " AND user_id=?" } else { "" };
    let mut parameters: Vec<SqlValue> = kinds.iter().map(SqlValue::from).collect();
    if let Some(owner) = owner {
        parameters.push(SqlValue::Integer(owner));
    }
    let rows = session.fetch_all(
        &format!(
            "SELECT task_id,user_id,task_kind,status,created_at_ms,payload_json \
             FROM storage_worker_jobs WHERE status IN ('queued','running','suspended') \
             AND task_kind IN ({}){owner_clause} \
             ORDER BY created_at_ms,task_id",
            placeholders(kinds.len())
        ),
        &parameters,
    )?;
    let mut projected = Vec::with_capacity(rows.len());
    for row in &rows {
        let loaded = load_or_empty(row.require("payload_json")?)?;
        let Value::Object(document) = loaded else {
            return internal("'payload' object has no attribute 'get'");
        };
        let conversation_id = match document.get("conversationId") {
            Some(Value::String(text)) => text.clone(),
            _ => String::new(),
        };
        projected.push(json!({
            "taskId": row.require("task_id")?.to_json()?,
            "userId": row.require("user_id")?.to_json()?,
            "taskKind": row.require("task_kind")?.to_json()?,
            "conversationId": conversation_id,
            "status": row.require("status")?.to_json()?,
            "createdAtMs": row.require("created_at_ms")?.to_json()?,
        }));
    }
    Ok(Value::Array(projected))
}

/// Generic producers cannot bypass automation's atomic job owners.
fn worker_job_enqueue(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    use crate::ops::workflows::text_role;
    let kind = required_text(payload, "task_kind", 128)?;
    if kind == tofu_contracts::router_report_notice::JOB_KIND
        || payload
            .get("task_id")
            .and_then(Value::as_str)
            .is_some_and(|task| task.starts_with(tofu_contracts::router_report_notice::RELAY_PREFIX))
    {
        return fail("database_protocol_error", "Router report jobs require their report publication");
    }
    if kind == text_role::TASK_KIND || payload.get("task_id").and_then(Value::as_str).is_some_and(text_role::is_task_id)
    {
        return fail("database_protocol_error", "Orchestration role jobs require their workflow authority");
    }
    if kind == tofu_contracts::swarm_native_dispatch::WORKER_JOB_KIND
        || payload
            .get("task_id")
            .and_then(Value::as_str)
            .is_some_and(|task| task.starts_with(tofu_contracts::swarm_native_dispatch::WORKER_TASK_PREFIX))
    {
        return fail("database_protocol_error", "Native Swarm jobs require their exact launch");
    }
    if reserved_task_kinds().contains(&kind) {
        return fail("database_protocol_error", "Automation jobs require their atomic owner");
    }
    if kind == tofu_contracts::integration_execution::JOB_KIND
        || kind == tofu_contracts::assignment_publication::JOB_KIND
    {
        return fail("database_protocol_error", "Integration jobs require a checkpoint submission");
    }
    worker_job_enqueue_owned(session, payload)
}

pub(crate) fn worker_job_enqueue_owned(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let task_id = required_text(payload, "task_id", 256)?;
    let user_id = job_owner(payload)?;
    let tenant_id = optional_text(payload, "tenant_id", 256)?;
    let task_kind = required_text(payload, "task_kind", 128)?;
    let idempotency_key = required_text(payload, "idempotency_key", 256)?;
    let priority = integer(payload, "priority", Some(100), Some(0), Some(1000))?;
    let now_ms = job_now(payload)?;
    let available_at_ms = integer(payload, "available_at_ms", Some(now_ms), Some(0), Some(MAX_CLOCK_MS))?;
    let job_payload = match payload.get("payload") {
        None => Value::Object(Default::default()),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => return fail("database_protocol_error", "Invalid payload in worker job"),
    };
    let encoded_payload = dump(&job_payload)?;
    if encoded_payload.len() > MAX_JOB_PAYLOAD_BYTES {
        return fail("storage_payload_too_large", format!("Worker job payload exceeds {MAX_JOB_PAYLOAD_BYTES} bytes"));
    }
    let request_digest = hex::encode(Sha256::digest(dump(&json!({
        "tenantId": tenant_id,
        "taskKind": task_kind,
        "payload": job_payload,
    }))?));

    session.lock_key("worker_job_idempotency", &format!("{user_id}:{idempotency_key}"));
    let existing = session.fetch_one(
        &format!("SELECT {WORKER_JOB_COLUMNS} FROM storage_worker_jobs WHERE user_id = ? AND idempotency_key = ?"),
        &params![user_id, &idempotency_key],
    )?;
    if let Some(existing) = existing {
        if col_str(&existing, "request_digest")? != request_digest {
            return fail("database_conflict", "Worker job idempotency key was reused for another request");
        }
        return Ok(json!({"created": false, "job": job_document(&existing)?}));
    }
    if job_row(session, &task_id)?.is_some() {
        return fail("database_conflict", "Worker job task_id already exists");
    }
    session.execute(
        "INSERT INTO storage_worker_jobs(\
         task_id, user_id, tenant_id, task_kind, payload_json, \
         idempotency_key, request_digest, status, priority, available_at_ms, \
         created_at_ms, updated_at_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'queued', ?, ?, ?, ?)",
        &params![
            &task_id,
            user_id,
            &tenant_id,
            &task_kind,
            encoded_payload,
            &idempotency_key,
            &request_digest,
            priority,
            available_at_ms,
            now_ms,
            now_ms,
        ],
    )?;
    session.hint_queue_changed();
    let created = job_row(session, &task_id)?;
    let Some(created) = created else { return fail("database_internal", "Worker job insert was not visible") };
    Ok(json!({"created": true, "job": job_document(&created)?}))
}

const LEASE_ORDER: [&str; 4] = ["lease_deadline_ms", "priority", "created_at_ms", "task_id"];

/// `_current_lease_candidate`: traverse only expired active holders; skip
/// live processes, never jobs. Returns `(row, recheck)`.
fn current_lease_candidate(
    session: &Session<'_>,
    kind: &str,
    epoch: &str,
    now_ms: i64,
    lock: bool,
    owner: Option<i64>,
) -> OpResult<(Option<Row>, Option<i64>)> {
    let mut after: Option<Vec<SqlValue>> = None;
    let mut recheck: Option<i64> = None;
    loop {
        let mut parameters = vec![SqlValue::from(kind), SqlValue::from(epoch)];
        let owner = owner_clause(owner, &mut parameters);
        let sql = format!(
            "SELECT task_id, claim_owner, lease_authority_epoch, lease_deadline_ms, \
             heartbeat_at_ms, priority, created_at_ms, fencing_token FROM storage_worker_jobs \
             WHERE status='running' AND task_kind=? AND lease_authority_epoch=? \
             {owner} {}ORDER BY lease_deadline_ms, priority, created_at_ms, task_id LIMIT 1",
            if after.is_some() {
                "AND (lease_deadline_ms, priority, created_at_ms, task_id) > (?, ?, ?, ?) "
            } else {
                ""
            }
        );
        if let Some(after) = &after {
            parameters.extend(after.iter().cloned());
        }
        let row = if lock {
            session.fetch_one_for_update_skip_locked(&sql, &parameters)?
        } else {
            session.fetch_one(&sql, &parameters)?
        };
        let Some(row) = row else { return Ok((None, recheck)) };
        if col_int(&row, "lease_deadline_ms")? > now_ms {
            return Ok((Some(row), recheck));
        }
        if !process_claim_protected(&col_str(&row, "claim_owner")?) {
            return Ok((Some(row), recheck));
        }
        let delay = col_int(&row, "lease_deadline_ms")? - col_int(&row, "heartbeat_at_ms")?;
        if delay <= 0 {
            return fail("database_integrity", "Invalid process liveness interval");
        }
        recheck = Some(recheck.map_or(delay, |current| current.min(delay)));
        after = Some(LEASE_ORDER.iter().map(|key| row.get(key).clone()).collect::<Vec<_>>());
    }
}

fn same_epoch(row: &Row, epoch: &str) -> bool {
    row.get("lease_authority_epoch").as_str() == Some(epoch)
}

/// Python tuple ordering of `(int, int, int, str)` sort keys.
type SortKey = (i128, i64, i64, String);

fn ordered_min(candidates: Vec<(Row, SortKey)>) -> Option<Row> {
    let mut best: Option<(Row, SortKey)> = None;
    for (row, key) in candidates {
        if best.as_ref().is_none_or(|(_, best_key)| key < *best_key) {
            best = Some((row, key));
        }
    }
    best.map(|(row, _)| row)
}

/// `_claim_candidate`: old epochs always fence; current holders need
/// process-death evidence.
fn claim_candidate(
    session: &Session<'_>,
    now_ms: i64,
    utc_now_ms: i64,
    epoch: &str,
    kinds: &[String],
    owner: Option<i64>,
) -> OpResult<Option<Row>> {
    let mut expired = Vec::new();
    for kind in kinds {
        for relation in ["<", ">"] {
            let mut parameters = params![kind, epoch].to_vec();
            let owner = owner_clause(owner, &mut parameters);
            let row = session.fetch_one_for_update_skip_locked(
                &format!(
                    "SELECT {WORKER_JOB_COLUMNS} FROM storage_worker_jobs \
                     WHERE status='running' AND task_kind=? \
                     AND lease_authority_epoch {relation} ? {owner} \
                     ORDER BY lease_authority_epoch, lease_deadline_ms, priority, \
                     created_at_ms, task_id LIMIT 1"
                ),
                &parameters,
            )?;
            if let Some(row) = row {
                expired.push(row);
            }
        }
        let (row, _) = current_lease_candidate(session, kind, epoch, now_ms, true, owner)?;
        if let Some(row) = row {
            if col_int(&row, "lease_deadline_ms")? <= now_ms {
                expired.push(row);
            }
        }
    }
    let mut parameters = vec![SqlValue::Integer(utc_now_ms)];
    parameters.extend(kinds.iter().map(SqlValue::from));
    let owner = owner_clause(owner, &mut parameters);
    let queued = session.fetch_one_for_update_skip_locked(
        &format!(
            "SELECT {WORKER_JOB_COLUMNS} FROM storage_worker_jobs \
             WHERE status IN ('queued', 'suspended') AND available_at_ms <= ? \
             AND task_kind IN ({}) {owner} \
             ORDER BY priority, available_at_ms, created_at_ms, task_id LIMIT 1",
            placeholders(kinds.len())
        ),
        &parameters,
    )?;
    if expired.is_empty() {
        return Ok(queued);
    }
    let mut keyed = Vec::with_capacity(expired.len());
    for row in expired {
        let deadline = if same_epoch(&row, epoch) { col_int(&row, "lease_deadline_ms")? } else { 0 };
        let key = (
            i128::from(deadline),
            col_int(&row, "priority")?,
            col_int(&row, "created_at_ms")?,
            col_str(&row, "task_id")?,
        );
        keyed.push((row, key));
    }
    let Some(lease) = ordered_min(keyed) else {
        return Ok(queued);
    };
    let Some(queued) = queued else { return Ok(Some(lease)) };
    // One order across both sets, as in the native engine: the candidate
    // claimable for longer wins, each wait read on its own clock. A lease
    // from another lifecycle has waited since before this one began
    // (`math.inf`). Ties use priority, creation, ID.
    let leased_for = if same_epoch(&lease, epoch) {
        i128::from(now_ms) - i128::from(col_int(&lease, "lease_deadline_ms")?)
    } else {
        i128::MAX
    };
    let waited_for = i128::from(utc_now_ms) - i128::from(col_int(&queued, "available_at_ms")?);
    let lease_key =
        (-leased_for, col_int(&lease, "priority")?, col_int(&lease, "created_at_ms")?, col_str(&lease, "task_id")?);
    let queued_key =
        (-waited_for, col_int(&queued, "priority")?, col_int(&queued, "created_at_ms")?, col_str(&queued, "task_id")?);
    Ok(ordered_min(vec![(lease, lease_key), (queued, queued_key)]))
}

fn worker_job_claim_next(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let worker_id = required_text(payload, "worker_id", 256)?;
    job_now(payload)?;
    let lease_ms = integer(payload, "lease_ms", Some(60_000), Some(10_000), Some(WORKER_LEASE_MAX_MS))?;
    let kinds = claim_kinds(payload)?;
    let authority = lease_authority(session)?;
    let owner = optional_job_owner(payload)?;
    let row = claim_candidate(session, authority.lease_now_ms, authority.utc_now_ms, &authority.epoch, &kinds, owner)?;
    let Some(row) = row else { return Ok(Value::Null) };
    claim_job(session, &row, &worker_id, lease_ms)
}

fn claim_job(session: &Session<'_>, row: &Row, worker_id: &str, lease_ms: i64) -> OpResult<Value> {
    // Candidate acquisition may block behind another transaction. Read
    // authority again after the row is owned, so the new lease starts here.
    let authority = lease_authority(session)?;
    let now_ms = authority.lease_now_ms;
    let task_id = col_str(row, "task_id")?;
    let old_fence = col_int(row, "fencing_token")?;
    let new_fence = old_fence + 1;
    let changed = session.execute(
        "UPDATE storage_worker_jobs SET status='running', claim_owner=?, \
         lease_deadline_ms=?, lease_authority_epoch=?, fencing_token=?, \
         attempt_no=attempt_no+1, heartbeat_at_ms=?, updated_at_ms=? \
         WHERE task_id=? AND fencing_token=?",
        &params![worker_id, now_ms + lease_ms, &authority.epoch, new_fence, now_ms, now_ms, &task_id, old_fence],
    )?;
    if changed != 1 {
        return fail("database_conflict", "Worker job claim lost its fence");
    }
    let claimed = job_row(session, &task_id)?;
    let Some(claimed) = claimed else { return fail("database_internal", "Claimed worker job disappeared") };
    job_document(&claimed)
}

pub(crate) fn start_timer_check(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    poll_count: i64,
    worker_id: &str,
    payer: Option<tofu_contracts::timer_management::ModelCheckPayer>,
) -> OpResult<tofu_contracts::timer_management::EvaluationAdmission> {
    use tofu_contracts::timer_management::{
        evaluation_job_id, EvaluationAdmission, EvaluationClaim, EVALUATION_JOB_KIND, EVALUATION_WORKER_LEASE_MS,
    };
    let task_id = evaluation_job_id(owner as u64, timer, poll_count);
    let mut payload = json!({"timerId":timer,"pollCount":poll_count});
    if let Some(payer) = &payer {
        payload["payer"] = json!(payer);
    }
    let body = Payload::from_iter([
        ("task_id".into(), json!(&task_id)),
        ("user_id".into(), json!(owner)),
        ("task_kind".into(), json!(EVALUATION_JOB_KIND)),
        ("idempotency_key".into(), json!(&task_id)),
        ("now_ms".into(), json!(wall_ms())),
        ("payload".into(), payload),
    ]);
    if worker_job_enqueue_owned(session, &body)?["created"] != true {
        return fail("database_conflict", "Timer evaluation Worker already exists");
    }
    session.lock_key("worker_job", &task_id);
    let Some(row) = scoped_job_row(session, &task_id, Some(owner), true)? else {
        return fail("database_internal", "Timer evaluation Worker disappeared");
    };
    let job = claim_job(session, &row, worker_id, EVALUATION_WORKER_LEASE_MS as i64)?;
    let Some(fencing_token) = job["fencingToken"].as_u64() else {
        return fail("database_internal", "Timer evaluation Worker lost its fence");
    };
    let admission = EvaluationAdmission {
        poll_count,
        worker_claim: EvaluationClaim { worker_id: worker_id.to_owned(), fencing_token },
        payer,
    };
    if admission.payer.is_none() && !admit_timer_evaluation(session, owner, timer, &admission)? {
        return fail("database_conflict", "Timer evaluation was already admitted");
    }
    Ok(admission)
}

/// Read-only answer to: when can `worker_job.claim_next` claim these kinds?
fn worker_job_claim_horizon(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let owner = optional_job_owner(payload)?;
    let kinds = claim_kinds(payload)?;
    let authority = lease_authority(session)?;
    let (epoch, now_ms, utc_now_ms) = (authority.epoch.as_str(), authority.lease_now_ms, authority.utc_now_ms);
    let mut delays: Vec<i64> = Vec::new();
    for kind in &kinds {
        for relation in ["<", ">"] {
            let mut parameters = params![kind, epoch].to_vec();
            let owner = owner_clause(owner, &mut parameters);
            let row = session.fetch_one(
                &format!(
                    "SELECT task_id FROM storage_worker_jobs WHERE status='running' \
                     AND task_kind=? AND lease_authority_epoch {relation} ? {owner} LIMIT 1"
                ),
                &parameters,
            )?;
            if row.is_some() {
                return Ok(json!({"claimableInMs": 0}));
            }
        }
        let (lease, recheck) = current_lease_candidate(session, kind, epoch, now_ms, false, owner)?;
        if let Some(recheck) = recheck {
            delays.push(recheck);
        }
        if let Some(lease) = lease {
            delays.push((col_int(&lease, "lease_deadline_ms")? - now_ms).max(0));
        }
    }
    for status in ["queued", "suspended"] {
        let mut parameters = vec![SqlValue::from(status)];
        parameters.extend(kinds.iter().map(SqlValue::from));
        let owner = owner_clause(owner, &mut parameters);
        let queued = session.fetch_one(
            &format!(
                "SELECT available_at_ms FROM storage_worker_jobs WHERE status=? \
                 AND task_kind IN ({}) {owner} \
                 ORDER BY available_at_ms LIMIT 1",
                placeholders(kinds.len())
            ),
            &parameters,
        )?;
        if let Some(queued) = queued {
            delays.push((col_int(&queued, "available_at_ms")? - utc_now_ms).max(0));
        }
    }
    Ok(json!({"claimableInMs": delays.into_iter().min()}))
}

const DEFER_FIELDS: &[&str] = &[
    "task_id",
    "worker_id",
    "fencing_token",
    "now_ms",
    "available_at_ms",
    "replay_cursor",
    "observed_cancel_sequence",
];

/// Release a proved claim into indexed durable nonterminal waiting. An exact
/// lost-ACK replay performs no write.
pub(crate) fn worker_job_defer(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    defer_job(session, payload, false)
}

pub(crate) fn defer_router_report(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    defer_job(session, payload, true)
}

fn defer_job(session: &Session<'_>, payload: &Payload, router_report: bool) -> OpResult<Value> {
    let fields: BTreeSet<&str> = payload
        .keys()
        .map(String::as_str)
        .filter(|key| !matches!(*key, "observed_wake_sequence" | "user_id" | "automation_clock"))
        .collect();
    if fields != DEFER_FIELDS.iter().copied().collect::<BTreeSet<&str>>() {
        return fail("database_protocol_error", "Invalid worker defer fields");
    }
    let task_id = required_text(payload, "task_id", 256)?;
    let worker_id = required_text(payload, "worker_id", 256)?;
    let fence = integer(payload, "fencing_token", None, Some(1), None)?;
    let now_ms = job_now(payload)?;
    let available = integer(payload, "available_at_ms", None, Some(now_ms), Some(MAX_CLOCK_MS))?;
    let cursor = integer(payload, "replay_cursor", None, Some(0), None)?;
    let automation_clock = match payload.get("automation_clock") {
        None => false,
        Some(Value::Bool(true)) => true,
        _ => return fail("database_protocol_error", "Invalid automation clock marker"),
    };
    if !router_report && !automation_clock && available - now_ms > MAX_CLOCK_SKEW_MS {
        return fail("database_protocol_error", "Worker defer exceeds its scheduling bound");
    }
    session.lock_key("worker_job", &task_id);
    let Some(row) = scoped_job_row(session, &task_id, optional_job_owner(payload)?, true)? else {
        return Ok(json!({"ok": false, "error": "stale_fence"}));
    };
    let task_kind = col_str(&row, "task_kind")?;
    if router_report && task_kind != tofu_contracts::router_report_notice::JOB_KIND {
        return fail("database_conflict", "Worker claim cannot defer a non-Router job");
    }
    if automation_clock && (task_kind != "automation-clock" || cursor > now_ms) {
        return fail("database_protocol_error", "Calendar horizon requires an owned clock job");
    }
    if task_kind == tofu_contracts::timer_management::EVALUATION_JOB_KIND && cursor > col_int(&row, "replay_cursor")? {
        return fail("database_protocol_error", "Timer evaluation cursor requires timer admission");
    }
    let observed_cancel = integer(payload, "observed_cancel_sequence", None, Some(0), None)?;
    let observed_wake = integer(payload, "observed_wake_sequence", Some(0), Some(0), None)?;
    if observed_wake > col_int(&row, "wake_sequence")? {
        return fail("database_protocol_error", "Worker cannot acknowledge a future wakeup");
    }
    if observed_cancel > col_int(&row, "cancel_sequence")? {
        return fail("database_protocol_error", "Worker cannot acknowledge a future cancellation");
    }
    let mut effective_available = if col_int(&row, "cancel_sequence")? > observed_cancel { now_ms } else { available };
    if col_int(&row, "wake_sequence")? > observed_wake {
        effective_available = now_ms.min(col_int(&row, "available_at_ms")?);
    }
    if col_str(&row, "status")? == "suspended"
        && col_str(&row, "claim_owner")? == worker_id
        && col_int(&row, "fencing_token")? == fence
        && col_int(&row, "available_at_ms")? == effective_available
        && col_int(&row, "replay_cursor")? >= cursor
    {
        return Ok(json!({"ok": true, "replayed": true, "job": job_document(&row)?}));
    }
    let authority = lease_authority(session)?;
    if !live_claim(Some(&row), &worker_id, fence, &authority.epoch, authority.lease_now_ms)? {
        return Ok(json!({"ok": false, "error": "stale_fence"}));
    }
    let count = session.execute(
        "UPDATE storage_worker_jobs SET status=?, lease_deadline_ms=0, \
         available_at_ms=?, replay_cursor=?, updated_at_ms=? \
         WHERE task_id=? AND status='running' AND claim_owner=? \
         AND fencing_token=? AND lease_authority_epoch=?",
        &params![
            "suspended",
            effective_available,
            cursor.max(col_int(&row, "replay_cursor")?),
            now_ms,
            &task_id,
            &worker_id,
            fence,
            &authority.epoch,
        ],
    )?;
    if count == 0 {
        return Ok(json!({"ok": false, "error": "stale_fence"}));
    }
    session.hint_queue_changed();
    Ok(json!({
        "ok": true,
        "replayed": false,
        "job": existing_document(job_row(session, &task_id)?, "'NoneType' object is not subscriptable")?,
    }))
}

fn worker_job_heartbeat(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let task_id = required_text(payload, "task_id", 256)?;
    let worker_id = required_text(payload, "worker_id", 256)?;
    let fence = integer(payload, "fencing_token", None, Some(1), None)?;
    let now_ms = job_now(payload)?;
    let lease_ms = integer(payload, "lease_ms", Some(60_000), Some(10_000), Some(WORKER_LEASE_MAX_MS))?;
    let replay_cursor = integer(payload, "replay_cursor", Some(0), Some(0), None)?;
    session.lock_key("worker_job", &task_id);
    let row = scoped_job_row(session, &task_id, optional_job_owner(payload)?, true)?;
    let authority = lease_authority(session)?;
    let authority_now = authority.lease_now_ms;
    let Some(current) = row.as_ref() else {
        return Ok(json!({"ok": false, "error": "stale_fence"}));
    };
    if !live_claim(Some(current), &worker_id, fence, &authority.epoch, authority_now)? {
        return Ok(json!({"ok": false, "error": "stale_fence"}));
    }
    if col_str(current, "task_kind")? == tofu_contracts::timer_management::EVALUATION_JOB_KIND
        && replay_cursor > col_int(current, "replay_cursor")?
    {
        return fail("database_protocol_error", "Timer evaluation cursor requires timer admission");
    }
    let deadline = authority_now + lease_ms;
    let changed = session.execute(
        "UPDATE storage_worker_jobs SET \
         lease_deadline_ms=CASE WHEN lease_deadline_ms > ? \
         THEN lease_deadline_ms ELSE ? END, \
         heartbeat_at_ms=CASE WHEN heartbeat_at_ms > ? \
         THEN heartbeat_at_ms ELSE ? END, \
         replay_cursor=CASE WHEN replay_cursor > ? \
         THEN replay_cursor ELSE ? END, updated_at_ms=? \
         WHERE task_id=? AND status='running' AND claim_owner=? \
         AND fencing_token=? AND lease_authority_epoch=?",
        &params![
            deadline,
            deadline,
            authority_now,
            authority_now,
            replay_cursor,
            replay_cursor,
            now_ms,
            &task_id,
            &worker_id,
            fence,
            &authority.epoch,
        ],
    )?;
    if changed != 1 {
        return Ok(json!({"ok": false, "error": "stale_fence"}));
    }
    Ok(
        json!({"ok": true, "job": existing_document(job_row(session, &task_id)?, "'NoneType' object is not subscriptable")?}),
    )
}

/// Pin the current SQL worker epoch and job in the caller's write transaction.
pub(crate) fn claimed_job(session: &Session<'_>, task_id: &str, owner: i64, proof: &Value) -> OpResult<Value> {
    let Some(proof) = proof.as_object().filter(|proof| proof.len() == 2) else {
        return fail("database_protocol_error", "Invalid worker publication claim");
    };
    let worker_id = required_text(proof, "worker_id", 256)?;
    let fence = integer(proof, "fencing_token", None, Some(1), None)?;
    session.lock_key("worker_job", task_id);
    let row = scoped_job_row(session, task_id, Some(owner), true)?;
    let authority = lease_authority(session)?;
    let Some(current) = row.as_ref() else {
        return fail("database_conflict", "Worker claim cannot publish this job");
    };
    if !live_claim(Some(current), &worker_id, fence, &authority.epoch, authority.lease_now_ms)? {
        return fail("database_conflict", "Worker claim cannot publish this job");
    }
    job_document(current)
}

/// Pin the destination incarnation without accepting its lease from the relay caller.
pub(crate) fn has_live_router_attempt_job(
    session: &Session<'_>,
    owner: i64,
    task: &str,
    conversation: &str,
    turn: &str,
    attempt: &str,
) -> OpResult<bool> {
    session.lock_key("worker_job", task);
    let Some(row) = scoped_job_row(session, task, Some(owner), true)? else {
        return Ok(false);
    };
    let job = job_document(&row)?;
    let Some(worker) = job["claimOwner"].as_str().filter(|worker| !worker.is_empty()) else {
        return Ok(false);
    };
    let Some(fence) = job["fencingToken"].as_i64().filter(|fence| *fence > 0) else {
        return Ok(false);
    };
    if job["tenantId"] != ""
        || job["taskKind"] != "conversation-attempt"
        || job["cancelRequestedAtMs"] != 0
        || !tofu_contracts::router_report_notice::matches_attempt_job(&job["payload"], conversation, turn, attempt)
    {
        return Ok(false);
    }
    let authority = lease_authority(session)?;
    live_claim(Some(&row), worker, fence, &authority.epoch, authority.lease_now_ms)
}

fn worker_job_claim_state(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let task_id = required_text(payload, "task_id", 256)?;
    let worker_id = required_text(payload, "worker_id", 256)?;
    let fence = integer(payload, "fencing_token", None, Some(1), None)?;
    job_now(payload)?;
    let row = scoped_job_row(session, &task_id, optional_job_owner(payload)?, false)?;
    let authority = lease_authority(session)?;
    let Some(current) = row.as_ref() else {
        return Ok(json!({"ok": false, "error": "stale_fence"}));
    };
    if !live_claim(Some(current), &worker_id, fence, &authority.epoch, authority.lease_now_ms)? {
        return Ok(json!({"ok": false, "error": "stale_fence"}));
    }
    let job = job_document(current)?;
    Ok(json!({
        "ok": true,
        "cancelSequence": job["cancelSequence"],
        "cancelRequestedAtMs": job["cancelRequestedAtMs"],
        "cancelReason": job["cancelReason"],
        "leaseDeadlineMs": job["leaseDeadlineMs"],
        "replayCursor": job["replayCursor"],
    }))
}

fn timer_evaluation_job(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
    cancelled: bool,
) -> OpResult<(String, Value)> {
    use tofu_contracts::timer_management::evaluation_job_id;

    let job_id = evaluation_job_id(owner as u64, timer, admission.poll_count);
    let job = claimed_job(
        session,
        &job_id,
        owner,
        &json!({
            "worker_id": admission.worker_claim.worker_id,
            "fencing_token": admission.worker_claim.fencing_token,
        }),
    )?;
    if !timer_evaluation_identity(&job, timer, admission) || (job["cancelRequestedAtMs"] != 0) != cancelled {
        return fail("database_conflict", "Worker claim cannot evaluate this timer");
    }
    Ok((job_id, job))
}

fn timer_evaluation_identity(
    job: &Value,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
) -> bool {
    job["taskKind"] == tofu_contracts::timer_management::EVALUATION_JOB_KIND
        && job["payload"]["timerId"] == timer
        && job["payload"]["pollCount"] == admission.poll_count
        && job["payload"]["payer"] == json!(&admission.payer)
}

/// Retire the exact original Worker after its durable observation was verified.
pub(crate) fn retire_recovered_timer(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
    poll_id: Option<&str>,
) -> OpResult<()> {
    let task = tofu_contracts::timer_management::evaluation_job_id(owner as u64, timer, admission.poll_count);
    session.lock_key("worker_job", &task);
    let Some(row) = scoped_job_row(session, &task, Some(owner), true)? else {
        return fail("database_conflict", "Recovered timer Worker is missing");
    };
    let job = job_document(&row)?;
    let claim = &admission.worker_claim;
    if admission.payer.is_none()
        || !timer_evaluation_identity(&job, timer, admission)
        || job["claimOwner"] != claim.worker_id
        || job["fencingToken"] != claim.fencing_token
        || job["replayCursor"] != claim.fencing_token
        || (job["cancelRequestedAtMs"] != 0) != poll_id.is_none()
    {
        return fail("database_conflict", "Recovered timer Worker claim changed");
    }
    if job["status"] == "cancelled" && poll_id.is_none() {
        return Ok(());
    }
    let request = Payload::from_iter([
        ("task_id".into(), json!(&task)),
        ("user_id".into(), json!(owner)),
        ("worker_id".into(), json!(&claim.worker_id)),
        ("fencing_token".into(), json!(claim.fencing_token)),
        ("terminal_status".into(), json!(if poll_id.is_some() { "succeeded" } else { "cancelled" })),
        ("result_ref".into(), json!(poll_id.unwrap_or_default())),
        ("replay_cursor".into(), json!(claim.fencing_token)),
        ("now_ms".into(), json!(wall_ms())),
    ]);
    let epoch = col_str(&row, "lease_authority_epoch")?;
    if complete_job_with_claim(session, &request, Some(&epoch))?["ok"] != true {
        return fail("database_conflict", "Recovered timer Worker claim changed");
    }
    Ok(())
}

pub(crate) fn admit_timer_evaluation(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
) -> OpResult<bool> {
    let (job_id, job) = timer_evaluation_job(session, owner, timer, admission, false)?;
    if job["replayCursor"] != 0 {
        return Ok(false);
    }
    let fence = admission.worker_claim.fencing_token as i64;
    let changed = session.execute(
        "UPDATE storage_worker_jobs SET replay_cursor=? \
         WHERE task_id=? AND user_id=? AND fencing_token=? AND replay_cursor=0",
        &params![fence, &job_id, owner, fence],
    )?;
    if changed != 1 {
        return fail("database_conflict", "Timer evaluation admission lost its worker claim");
    }
    Ok(true)
}

pub(crate) fn timer_evaluation_cursor(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
) -> OpResult<u64> {
    timer_model_transport_cursor(session, owner, timer, admission, false)
}

pub(crate) fn timer_model_transport_cursor(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
    cancelled: bool,
) -> OpResult<u64> {
    let (_, job) = timer_evaluation_job(session, owner, timer, admission, cancelled)?;
    job["replayCursor"]
        .as_u64()
        .ok_or_else(|| crate::error::StorageError::new("database_integrity", "Invalid timer evaluation cursor").into())
}

pub(crate) fn settle_timer_evaluation(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    admission: &tofu_contracts::timer_management::EvaluationAdmission,
    result_ref: &str,
) -> OpResult<()> {
    let (job_id, job) = timer_evaluation_job(session, owner, timer, admission, false)?;
    let claim = &admission.worker_claim;
    if job["replayCursor"] != claim.fencing_token {
        return fail("database_conflict", "Worker did not admit this timer evaluation");
    }
    let request = json!({
        "task_id":job_id, "user_id":owner, "worker_id":claim.worker_id,
        "fencing_token":claim.fencing_token, "now_ms":wall_ms(),
        "terminal_status":"succeeded", "result_ref":result_ref,
        "replay_cursor":claim.fencing_token,
    });
    if complete_job(session, request.as_object().expect("completion request object"))?["ok"] != true {
        return fail("database_conflict", "Timer evaluation Worker lost its fence");
    }
    Ok(())
}

pub(crate) fn timer_evaluation_admitted(session: &Session<'_>, owner: i64, timer: &str, count: i64) -> OpResult<bool> {
    use tofu_contracts::timer_management::{evaluation_job_id, EVALUATION_JOB_KIND};
    let id = evaluation_job_id(owner as u64, timer, count);
    let Some(row) = scoped_job_row(session, &id, Some(owner), false)? else {
        return Ok(false);
    };
    Ok(col_str(&row, "task_kind")? == EVALUATION_JOB_KIND && col_int(&row, "replay_cursor")? != 0)
}

pub(crate) fn request_timer_evaluation_cancel(
    session: &Session<'_>,
    owner: i64,
    timer: &str,
    count: i64,
) -> OpResult<()> {
    use tofu_contracts::timer_management::{
        evaluation_job_id, evaluation_job_identity, EVALUATION_CANCEL_REASON, EVALUATION_JOB_KIND,
    };
    let task = evaluation_job_id(owner as u64, timer, count);
    session.lock_key("worker_job", &task);
    let Some(row) = scoped_job_row(session, &task, Some(owner), true)? else {
        return Ok(());
    };
    let job = job_document(&row)?;
    if job["taskKind"] == EVALUATION_JOB_KIND
        && evaluation_job_identity(owner as u64, &task, &job["payload"]) == Some((timer, count))
    {
        let request = Payload::from_iter([
            ("task_id".into(), json!(&task)),
            ("user_id".into(), json!(owner)),
            ("now_ms".into(), json!(wall_ms())),
            ("reason".into(), json!(EVALUATION_CANCEL_REASON)),
        ]);
        worker_job_request_cancel(session, &request)?;
    }
    Ok(())
}

pub(crate) fn worker_job_request_cancel(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let task_id = required_text(payload, "task_id", 256)?;
    let user_id = job_owner(payload)?;
    let now_ms = job_now(payload)?;
    let reason = optional_text(payload, "reason", 1000)?;
    session.lock_key("worker_job", &task_id);
    let row = session.fetch_one_for_update(
        &format!("SELECT {WORKER_JOB_COLUMNS} FROM storage_worker_jobs WHERE task_id=? AND user_id=?"),
        &params![&task_id, user_id],
    )?;
    let Some(row) = row else { return Ok(Value::Null) };
    let status = col_str(&row, "status")?;
    let job_kind = col_str(&row, "task_kind")?;
    let chain_role = tofu_contracts::orchestration_role_chain::is_role_chain_job_kind(&job_kind)
        && tofu_contracts::orchestration_role_chain::task_identity(&task_id).is_some();
    let role = job_kind == crate::ops::workflows::text_role::TASK_KIND
        && crate::ops::workflows::text_role::is_task_id(&task_id);
    if role {
        let checkpoint = crate::ops::workflows::text_role::owned_checkpoint(session, &task_id, user_id)?;
        if matches!(checkpoint["status"].as_str(), Some("done" | "error" | "aborted")) {
            return Ok(json!({
                "accepted":false,"alreadyTerminal":true,"taskStatus":checkpoint["status"],
                "job":job_document(&row)?,
            }));
        }
    }
    if TERMINAL_STATUSES.contains(&status.as_str()) {
        return Ok(json!({"accepted": false, "alreadyTerminal": true, "job": job_document(&row)?}));
    }
    if col_int(&row, "cancel_requested_at_ms")? > 0 {
        return Ok(json!({"accepted": true, "alreadyRequested": true, "job": job_document(&row)?}));
    }
    let queued = status == "queued";
    // Conversation cancellation still owes a terminal Turn. Keep its queued
    // job claimable for the domain cancel handler; transport is not settlement.
    let domain_cancel =
        queued && (tofu_contracts::conversation_dispatch::is_conversation_job(&job_kind) || role || chain_role);
    let next_status = if queued && !domain_cancel { "cancelled".to_owned() } else { status.clone() };
    let terminal_at_ms = if queued && !domain_cancel { now_ms } else { 0 };
    let cancel_sequence = col_int(&row, "cancel_sequence")? + 1;
    let available_at_ms =
        if status == "suspended" || domain_cancel { now_ms } else { col_int(&row, "available_at_ms")? };
    session.execute(
        "UPDATE storage_worker_jobs SET status=?, cancel_sequence=?, \
         cancel_requested_at_ms=?, cancel_reason=?, updated_at_ms=?, \
         terminal_at_ms=?, available_at_ms=? WHERE task_id=? AND user_id=?",
        &params![
            &next_status,
            cancel_sequence,
            now_ms,
            &reason,
            now_ms,
            terminal_at_ms,
            available_at_ms,
            &task_id,
            user_id,
        ],
    )?;
    session.hint_queue_changed();
    session.hint_cancelled_task(user_id, &task_id);
    let updated = job_row(session, &task_id)?;
    Ok(json!({
        "accepted": true,
        "alreadyRequested": false,
        "job": existing_document(updated, "'NoneType' object is not subscriptable")?,
    }))
}

fn worker_job_complete(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if payload
        .get("task_id")
        .and_then(Value::as_str)
        .is_some_and(|task| task.starts_with(tofu_contracts::swarm_native_dispatch::WORKER_TASK_PREFIX))
    {
        return fail("database_protocol_error", "Native Swarm jobs finish with their exact agent result");
    }
    if payload
        .get("task_id")
        .and_then(Value::as_str)
        .is_some_and(|task| task.starts_with(tofu_contracts::orchestration_role_chain::TASK_PREFIX))
    {
        return fail("database_protocol_error", "Orchestration role chain jobs finish with graph settlement");
    }
    use tofu_contracts::timer_management::EVALUATION_JOB_PREFIX;
    if payload.get("task_id").and_then(Value::as_str).is_some_and(|task| task.starts_with(EVALUATION_JOB_PREFIX)) {
        return complete_timer_evaluation_cancellation(session, payload);
    }
    complete_job(session, payload)
}

fn complete_timer_evaluation_cancellation(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    use tofu_contracts::timer_management::{evaluation_job_identity, EVALUATION_JOB_KIND};

    let task = required_text(payload, "task_id", 256)?;
    if payload.get("terminal_status") != Some(&json!("cancelled"))
        || !optional_text(payload, "result_ref", 1024)?.is_empty()
        || payload.get("error").is_some_and(|value| value != &json!({}))
    {
        return fail("database_protocol_error", "Timer evaluation jobs finish with their poll ledger");
    }
    let owner = job_owner(payload)?;
    let stale = || Ok(json!({"ok":false,"error":"stale_fence_or_cancelled"}));
    // Timer cancellation and result publication both lock the timer before its
    // Worker. This first read only identifies which timer to lock.
    let Some(row) = scoped_job_row(session, &task, Some(owner), false)? else {
        return stale();
    };
    let job = job_document(&row)?;
    let Some((timer, count)) = evaluation_job_identity(owner as u64, &task, &job["payload"]) else {
        return stale();
    };
    if job["taskKind"] != EVALUATION_JOB_KIND
        || job["cancelRequestedAtMs"] == 0
        || integer(payload, "replay_cursor", Some(0), Some(0), None)? > col_int(&row, "replay_cursor")?
        || !super::timers::cancelled_evaluation_frontier(session, owner, timer, count)?
    {
        return stale();
    }
    // The existing completion transaction verifies the live owner and fence.
    if job["replayCursor"] != 0 && job["payload"]["payer"]["price"].is_object() {
        return fail("database_protocol_error", "Priced timer cancellation requires its transport receipt");
    }
    complete_job(session, payload)
}

pub(crate) fn complete_job(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    complete_job_with_claim(session, payload, None)
}

fn complete_job_with_claim(session: &Session<'_>, payload: &Payload, recovered_epoch: Option<&str>) -> OpResult<Value> {
    let task_id = required_text(payload, "task_id", 256)?;
    let worker_id = required_text(payload, "worker_id", 256)?;
    let fence = integer(payload, "fencing_token", None, Some(1), None)?;
    let now_ms = job_now(payload)?;
    let terminal_status = required_text(payload, "terminal_status", 32)?;
    if !TERMINAL_STATUSES.contains(&terminal_status.as_str()) {
        return fail("database_protocol_error", "Invalid terminal_status in storage request");
    }
    let result_ref = optional_text(payload, "result_ref", 1024)?;
    let replay_cursor = integer(payload, "replay_cursor", Some(0), Some(0), None)?;
    let error = match payload.get("error") {
        None => Value::Object(Default::default()),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => return fail("database_protocol_error", "Invalid worker job error document"),
    };
    let encoded_error = dump(&error)?;
    if encoded_error.len() > MAX_ERROR_BYTES {
        return fail("storage_payload_too_large", format!("Worker job error exceeds {MAX_ERROR_BYTES} bytes"));
    }
    session.lock_key("worker_job", &task_id);
    let row = scoped_job_row(session, &task_id, optional_job_owner(payload)?, true)?;
    let Some(current) = row.as_ref() else {
        return Ok(json!({"ok":false,"error":"stale_fence_or_cancelled"}));
    };
    let epoch = if let Some(epoch) = recovered_epoch {
        epoch.to_owned()
    } else {
        let authority = lease_authority(session)?;
        if !live_claim(Some(current), &worker_id, fence, &authority.epoch, authority.lease_now_ms)? {
            return Ok(json!({"ok":false,"error":"stale_fence_or_cancelled"}));
        }
        authority.epoch
    };
    if col_str(current, "task_kind")? == crate::ops::workflows::text_role::TASK_KIND {
        let owner = col_int(current, "user_id")?;
        let Some(run_id) = task_id.strip_prefix("orchestration-role:") else {
            return fail("database_conflict", "Orchestration worker job has no role run");
        };
        let expected = match terminal_status.as_str() {
            "succeeded" => "done",
            "cancelled" => "aborted",
            _ => "error",
        };
        let settled = session.fetch_one(
            "SELECT 1 AS ready FROM orchestration_runs WHERE id=? AND user_id=? AND tenant_id='' AND status=?",
            &params![run_id, owner, expected],
        )?;
        if settled.is_none() || result_ref != task_id {
            return fail("database_conflict", "Orchestration worker completion requires its settled run");
        }
    }
    let changed = session.execute(
        "UPDATE storage_worker_jobs SET status=?, result_ref=?, error_json=?, \
         replay_cursor=CASE WHEN replay_cursor > ? \
         THEN replay_cursor ELSE ? END, lease_deadline_ms=0, \
         updated_at_ms=?, terminal_at_ms=? \
         WHERE task_id=? AND status='running' AND claim_owner=? \
         AND fencing_token=? AND lease_authority_epoch=? \
         AND (cancel_requested_at_ms=0 OR ?='cancelled')",
        &params![
            &terminal_status,
            &result_ref,
            encoded_error,
            replay_cursor,
            replay_cursor,
            now_ms,
            now_ms,
            &task_id,
            &worker_id,
            fence,
            &epoch,
            &terminal_status,
        ],
    )?;
    if changed != 1 {
        return Ok(json!({"ok": false, "error": "stale_fence_or_cancelled"}));
    }
    if task_id.starts_with("conversation-attempt:") {
        let Some(row) = row.as_ref() else {
            return fail("database_integrity", "Validated live worker row disappeared");
        };
        let scheduler_status = if terminal_status == "succeeded" { "ok" } else { "error" };
        crate::ops::scheduler::settle_worker_execution(session, col_int(row, "user_id")?, &task_id, scheduler_status)?;
    }
    Ok(
        json!({"ok": true, "job": existing_document(job_row(session, &task_id)?, "'NoneType' object is not subscriptable")?}),
    )
}
