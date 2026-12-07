//! Exact-run Swarm lifecycle: durable run receipts, writer-epoch fences and
//! exact teardown, mirroring the SQL authority (`_runs.py`,
//! `_swarm_admission.py`, `_swarm_teardown.py`) so both backends settle
//! identically. A run receipt is tenant-global keyed by the SHA-256 of its run
//! id (the SQL `swarm_run_lifecycle.run_identity` BLOB primary key); reads stay
//! owner fenced. A per-swarm-key index supports the legacy "key requires exact
//! teardown" guard without scanning every receipt.

use super::*;
use crate::generated_tofudb_ir::{
    MAX_ENTITY_INLINE_VALUE_BYTES, RECORD_DOCUMENT_NAMESPACE,
    SWARM_RUN_LIFECYCLE_KEY_INDEX_NAMESPACE, SWARM_RUN_LIFECYCLE_NAMESPACE,
    SWARM_RUN_LIFECYCLE_RECEIPT_NAMESPACE,
};

/// Application record namespaces shared verbatim with the SQL authority
/// (`lib/swarm/message_contract.NAMESPACE`, `persistence_contract`).
const MAILBOX_NAMESPACE: &str = "swarm.run_messages.v1";
const RUN_RESULT_NAMESPACE: &str = "swarm.run_results.v1";
const RUN_RESULT_FORMAT: &str = "tofu.swarm-run-result/v1";
const MAILBOX_DISPOSITION_FIELD: &str = "runDisposition";
const RUN_RESULT_FIELDS: &[&str] = &[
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(bytes);
    hex(&hash.finalize())
}

/// `swarm_mailbox_key`: sha256 of the compact JSON identity array.
fn mailbox_key(owner: u64, tenant: &str, conversation: &str, run: &str, agent: &str) -> String {
    let array = json!([owner, tenant, conversation, run, agent]);
    let raw = serde_json::to_vec(&array).unwrap_or_default();
    sha256_hex(&raw)
}

/// `swarm_run_result_key`: `owner:sha256(run):sha256(agent)`.
fn run_result_key(owner: u64, run: &str, agent: &str) -> String {
    format!(
        "{owner}:{}:{}",
        sha256_hex(run.as_bytes()),
        sha256_hex(agent.as_bytes())
    )
}

/// `swarm_archive_result`: project the durable outcome fields.
fn archive_result(result: &Value, rounds_used: u64) -> Value {
    let mut value = Map::new();
    if let Some(obj) = result.as_object() {
        for field in RUN_RESULT_FIELDS {
            if let Some(entry) = obj.get(*field) {
                value.insert((*field).to_owned(), entry.clone());
            }
        }
    }
    if rounds_used != 0 || value.contains_key("rounds_used") {
        value.insert("rounds_used".to_owned(), json!(rounds_used));
    }
    Value::Object(value)
}

/// Ordinary record writers cannot mint, alter, or drop a native worker archive.
pub(crate) fn guard_run_result_write(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    namespace: &str,
    key: &str,
    incoming: Option<&[u8]>,
) -> io::Result<()> {
    if namespace != RUN_RESULT_NAMESPACE {
        return Ok(());
    }
    let native = |value: &Value| {
        value["swarmRunId"].as_str().and_then(tofu_contracts::swarm_native_dispatch::native_run_digest).is_some()
    };
    let incoming = incoming.map(serde_json::from_slice::<Value>).transpose()?;
    if incoming.as_ref().is_some_and(native)
        || record_read(database, tx, namespace, key)?.is_some_and(|(value, _)| native(&value))
    {
        return Err(conflict("Native Swarm archives require their fenced worker outcome"));
    }
    Ok(())
}

pub(super) fn archive_native_agent(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    identity: &Value,
    agent_id: &str,
    now_ms: u64,
) -> io::Result<()> {
    let owner = tx.owner_user_id();
    let run = identity["run_id"].as_str().ok_or_else(|| invalid_data("missing Swarm run"))?;
    let swarm = identity["swarm_key"].as_str().ok_or_else(|| invalid_data("missing Swarm key"))?;
    let core = read_agent_core(database, tx, swarm, agent_id)?
        .ok_or_else(|| conflict("Native Swarm archive requires the exact agent core"))?;
    let state = read_agent_state(database, tx, swarm, agent_id)?
        .ok_or_else(|| conflict("Native Swarm archive requires the exact agent state"))?;
    if core.swarm_key != swarm || core.agent_id != agent_id
        || !matches!(state.status.as_str(), "completed" | "failed" | "cancelled")
    {
        return Err(conflict("Native Swarm archive requires a terminal accepted agent"));
    }
    let agent = project_agent(&core, &state);
    let value = json!({
        "format":RUN_RESULT_FORMAT,"ownerId":owner,"tenantId":identity["tenant_id"],
        "swarmRunId":run,"swarmKey":swarm,"conversationId":identity["conversation_id"],
        "agentId":agent_id,"role":agent["role"],"objective":agent["objective"],
        "status":agent["status"],"result":archive_result(&agent["result"], agent["rounds_used"].as_u64().unwrap_or(0)),
    });
    record_put(database, tx, RUN_RESULT_NAMESPACE, &run_result_key(owner, run, agent_id), &value, 0, now_ms)?;
    if let Some(scope) = identity["conversation_id"].as_str()
        .and_then(|conversation| crate::swarm_result_watch::Scope::new(owner, conversation, run))
    {
        tx.note_swarm_result(scope);
    }
    Ok(())
}

/// Exact archive evidence used only inside a fenced dependency transition.
pub(super) fn native_dependency_archive(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    identity: &Value,
    agent: &str,
) -> io::Result<Value> {
    let owner = tx.owner_user_id();
    let run = identity["run_id"].as_str().ok_or_else(|| invalid_data("missing Swarm run"))?;
    let value = record_read(database, tx, RUN_RESULT_NAMESPACE, &run_result_key(owner, run, agent))?
        .map(|(value, _)| value)
        .filter(|value| {
            value["format"] == RUN_RESULT_FORMAT && value["ownerId"] == owner
                && value["tenantId"] == identity["tenant_id"]
                && value["swarmRunId"] == run && value["swarmKey"] == identity["swarm_key"]
                && value["conversationId"] == identity["conversation_id"]
                && value["agentId"] == agent && value["result"].is_object()
                && matches!(value["status"].as_str(), Some("completed" | "failed" | "cancelled"))
        })
        .ok_or_else(|| conflict("Exact Swarm dependency archive is missing or stale"))?;
    Ok(value)
}

pub(super) fn native_live_roster(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    identity: &Value,
) -> io::Result<Vec<Value>> {
    let swarm = identity["swarm_key"].as_str().ok_or_else(|| invalid_data("missing Swarm key"))?;
    let header = session_header(database, tx, swarm)?;
    let header = header.filter(|header| header_matches(Some(header), identity))
        .ok_or_else(|| conflict("Native Swarm has no exact roster"))?;
    let specs = header.document.specs.as_array()
        .ok_or_else(|| invalid_data("Native Swarm roster is malformed"))?;
    specs.iter().map(|spec| {
        let agent_id = spec["id"].as_str().ok_or_else(|| invalid_data("Swarm roster agent is malformed"))?;
        let state = read_agent_state(database, tx, swarm, agent_id)?
            .ok_or_else(|| conflict("Native Swarm roster agent is missing"))?;
        Ok(json!({"agent_id":agent_id,"role":spec["role"],"status":state.status}))
    }).collect()
}

/// Called after exactly one fenced Worker reached its terminal transition in
/// the same transaction. The exact receipt avoids rescanning the other jobs.
pub(super) fn finish_native_member(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    identity: &Value,
) -> io::Result<bool> {
    let owner = tx.owner_user_id();
    let run = identity["run_id"].as_str().ok_or_else(|| invalid_data("missing Swarm run"))?;
    let receipt = lifecycle_row(database, tx, run, Some(owner))?
        .filter(|receipt| receipt_current(receipt, identity))
        .ok_or_else(|| conflict("Native Swarm has no exact active receipt"))?;
    let expected = receipt["roster"].as_array()
        .ok_or_else(|| invalid_data("Native Swarm roster is malformed"))?.len() as u64;
    let completed = receipt.get("native_terminal_workers").map_or(Some(0), Value::as_u64)
        .and_then(|count| count.checked_add(1)).filter(|count| *count <= expected)
        .ok_or_else(|| conflict("Native Swarm terminal Worker count is inconsistent"))?;
    update_lifecycle(database, tx, &receipt_with(&receipt, "native_terminal_workers", json!(completed)))?;
    Ok(completed == expected)
}

fn record_read(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    namespace: &str,
    logical_key: &str,
) -> io::Result<Option<(Value, u64)>> {
    let key = crate::versioned_document::record_key(
        tx.tenant_id(),
        tx.owner_user_id(),
        namespace,
        logical_key,
    )?;
    versioned_document::get_value_with_version(database, tx, &key, namespace, logical_key)?
        .map(|(raw, version)| {
            let value: Value = serde_json::from_slice(&raw)
                .map_err(|_| invalid_data("swarm record value is malformed"))?;
            Ok((value, version))
        })
        .transpose()
}

fn record_put(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    namespace: &str,
    logical_key: &str,
    value: &Value,
    expected_version: u64,
    now_ms: u64,
) -> io::Result<()> {
    let key = crate::versioned_document::record_key(
        tx.tenant_id(),
        tx.owner_user_id(),
        namespace,
        logical_key,
    )?;
    versioned_document::put_with_blob_owner_bounded(
        database,
        tx,
        PutRequest {
            key,
            namespace: namespace.to_owned(),
            logical_key: logical_key.to_owned(),
            value_json: encode(value, "swarm record")?,
            expected_version: Some(expected_version),
            updated_at_ms: now_ms.max(1),
        },
        tx.owner_user_id(),
        MAX_SWARM_AGENT_CORE_BYTES,
    )?;
    Ok(())
}

/// Mirror `_runs._guard_swarm_checkpoint_run`: the writer-epoch fence shared by
/// agent save/append/checkpoint.mark. Legacy writers without a managed run pass
/// through unchanged.
pub(super) fn guard_checkpoint_run(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    payload: &Map<String, Value>,
    swarm_key: &str,
) -> io::Result<()> {
    if !payload.contains_key("run_id") && !key_has_lifecycle(database, tx, swarm_key)? {
        return Ok(());
    }
    let run = required_text(payload, "run_id", 4096)?;
    let Some(header) = session_header(database, tx, swarm_key)? else {
        return Err(conflict("checkpoint requires its exact current swarm run"));
    };
    if header.document.task_id != run || !writable_status(&header.state.status) {
        return Err(conflict("checkpoint requires its exact current swarm run"));
    }
    let receipt = lifecycle_row(database, tx, run, None)?;
    let epoch = payload
        .get("checkpoint_writer_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let current = receipt
        .as_ref()
        .and_then(|r| r.get("checkpoint_writer_epoch"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if epoch != current {
        return Err(conflict(
            "checkpoint requires its exact current swarm writer",
        ));
    }
    Ok(())
}

/// Mirror `_runs._advance_swarm_checkpoint_revision`: a managed run's session
/// revision advances on every checkpoint write so a backdated wall-clock cannot
/// evade the rebind CAS.
pub(super) fn advance_checkpoint_revision(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    swarm_key: &str,
) -> io::Result<()> {
    if !key_has_lifecycle(database, tx, swarm_key)? {
        return Ok(());
    }
    let Some(header) = session_header(database, tx, swarm_key)? else {
        return Ok(());
    };
    let mut state = header.state.clone();
    state.updated_at += 1;
    replace_resumable_index(database, tx, swarm_key, Some(&header.state), Some(&state))?;
    database.entity_put(
        tx,
        session_state_key(tx, swarm_key)?,
        encode(&state, "swarm session state")?,
    )
}

/// Exact `swarm.agents.mark_delivered` (task_id fenced). Unlike legacy
/// acknowledge_results the writer epoch must equal the receipt's, not zero.
pub(super) fn mark_delivered_exact(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let p = &request.payload;
    let swarm_key = required_text(p, "swarm_key", MAX_SWARM_KEY_CHARACTERS)?;
    let task_id = required_text(p, "task_id", 4096)?;
    let Some(header) = session_header(database, tx, swarm_key)? else {
        return bounded_response(&json!({"changed":0}));
    };
    if header.document.task_id != task_id {
        return bounded_response(&json!({"changed":0}));
    }
    let receipt = lifecycle_row(database, tx, task_id, None)?;
    let epoch = p
        .get("checkpoint_writer_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let current = receipt
        .as_ref()
        .and_then(|r| r.get("checkpoint_writer_epoch"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if epoch != current {
        return bounded_response(&json!({"changed":0}));
    }
    let ids = p
        .get("agent_ids")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_input("invalid swarm agent_ids"))?;
    if ids.len() > MAX_SWARM_AGENT_IDS_PER_DELIVERY {
        return Err(invalid_input("invalid swarm agent_ids"));
    }
    let mut unique = BTreeSet::new();
    for value in ids {
        let id = value
            .as_str()
            .filter(|id| !id.is_empty() && id.chars().count() <= MAX_SWARM_AGENT_ID_CHARACTERS)
            .ok_or_else(|| invalid_input("invalid swarm agent_ids"))?;
        unique.insert(id.to_owned());
    }
    let mut changed = 0_u64;
    let mut resumable_delta = 0_u64;
    for agent_id in unique {
        let Some(mut state) = read_agent_state(database, tx, swarm_key, &agent_id)? else {
            continue;
        };
        changed += 1;
        if state.status == "completed" && !state.delivered {
            resumable_delta += 1;
        }
        state.delivered = true;
        database.entity_put(
            tx,
            agent_key(tx, SWARM_AGENT_STATE_NAMESPACE, swarm_key, &agent_id)?,
            encode(&state, "swarm agent state")?,
        )?;
    }
    if resumable_delta > 0 {
        update_session_state(database, tx, swarm_key, |session| {
            session.resumable_agents = session
                .resumable_agents
                .checked_sub(resumable_delta)
                .ok_or_else(|| invalid_data("swarm resumable count underflow"))?;
            Ok(())
        })?;
    }
    bounded_response(&json!({"changed":changed}))
}

/// Agent writes always pass the writer-epoch fence (legacy keys without a
/// managed run pass through unchanged) and advance a managed run's revision.
pub(super) fn agent_save_fenced(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let swarm_key = required_text(&request.payload, "swarm_key", MAX_SWARM_KEY_CHARACTERS)?;
    guard_checkpoint_run(database, tx, &request.payload, swarm_key)?;
    let result = super::agent_save(database, tx, request)?;
    advance_checkpoint_revision(database, tx, swarm_key)?;
    Ok(result)
}

pub(super) fn agent_append_fenced(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let swarm_key = required_text(&request.payload, "swarm_key", MAX_SWARM_KEY_CHARACTERS)?;
    guard_checkpoint_run(database, tx, &request.payload, swarm_key)?;
    let result = super::agent_append(database, tx, request)?;
    advance_checkpoint_revision(database, tx, swarm_key)?;
    Ok(result)
}

pub(super) fn agent_checkpoint_mark_fenced(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let swarm_key = required_text(&request.payload, "swarm_key", MAX_SWARM_KEY_CHARACTERS)?;
    guard_checkpoint_run(database, tx, &request.payload, swarm_key)?;
    let result = super::agent_checkpoint_mark(database, tx, request)?;
    advance_checkpoint_revision(database, tx, swarm_key)?;
    Ok(result)
}

fn binding_matches(binding: &Value, ident: &Value) -> bool {
    let Some(binding) = binding.as_object() else {
        return false;
    };
    for (key, field) in [
        ("swarm_key", "swarmKey"),
        ("run_id", "swarmRunId"),
        ("owner_id", "owner"),
        ("tenant_id", "tenant"),
        ("conversation_id", "conversationId"),
        ("project_path", "projectPath"),
    ] {
        if binding.get(field) != ident.get(key) {
            return false;
        }
    }
    true
}

/// Mirror `_swarm_teardown._verify_archives`: every roster agent must already
/// have a matching durable run-result archive; seal any unsealed one.
fn verify_archives(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    ident: &Value,
    swarm_key: &str,
    now_ms: u64,
) -> io::Result<()> {
    let owner = ident["owner_id"].as_u64().unwrap_or(0);
    let run = ident["run_id"].as_str().unwrap_or("");
    for agent in load_agents(database, tx, swarm_key)? {
        let agent_id = agent["agent_id"].as_str().unwrap_or("");
        let rounds = agent["rounds_used"].as_u64().unwrap_or(0);
        let key = run_result_key(owner, run, agent_id);
        let Some((mut value, version)) = record_read(database, tx, RUN_RESULT_NAMESPACE, &key)?
        else {
            return Err(conflict("exact swarm agent archive is missing or stale"));
        };
        let expected_result = archive_result(&agent["result"], rounds);
        let result_matches = value.get("result").map(|r| canonical_bytes(r).ok())
            == Some(canonical_bytes(&expected_result).ok());
        if value.get("format") != Some(&json!(RUN_RESULT_FORMAT))
            || value.get("agentId") != Some(&json!(agent_id))
            || value.get("ownerId") != Some(&json!(owner))
            || value.get("swarmRunId") != Some(&json!(run))
            || value.get("swarmKey") != ident.get("swarm_key")
            || value.get("conversationId") != ident.get("conversation_id")
            || value.get("role") != Some(&agent["role"])
            || value.get("objective") != Some(&agent["objective"])
            || value.get("status") != Some(&agent["status"])
            || !result_matches
        {
            return Err(conflict("exact swarm agent archive is missing or stale"));
        }
        if value.get("sealedByTeardown") != Some(&json!(true)) {
            value["sealedByTeardown"] = json!(true);
            record_put(
                database,
                tx,
                RUN_RESULT_NAMESPACE,
                &key,
                &value,
                version,
                now_ms,
            )?;
        }
    }
    Ok(())
}

/// Exact `swarm.session.delete_exact`: disposition upgrade, mailbox disposal,
/// archive sealing and (for the current session) row deletion. Mirrors
/// `_swarm_teardown.delete_exact`.
pub(super) fn delete_exact(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let p = &request.payload;
    let ident = identity(p)?;
    let disposition = p
        .get("disposition")
        .and_then(Value::as_str)
        .filter(|d| disposition_priority(d).is_some())
        .ok_or_else(|| invalid_input("invalid trusted swarm disposition"))?;
    let swarm_key = ident["swarm_key"].as_str().unwrap_or("");
    let run = ident["run_id"].as_str().unwrap_or("");
    let owner = ident["owner_id"].as_u64().unwrap_or(0);
    let header = session_header(database, tx, swarm_key)?;
    let mut receipt = lifecycle_row(database, tx, run, None)?;
    let exact = header_matches(header.as_ref(), &ident);
    let unchanged = json!({"deleted":false, "mailboxes_changed":0});
    if let Some(receipt) = &receipt {
        if receipt.get("identity") != Some(&ident) {
            return bounded_response(&unchanged);
        }
    }
    if disposition != "stop" {
        let epoch = p
            .get("checkpoint_writer_epoch")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let current = receipt
            .as_ref()
            .and_then(|r| r.get("checkpoint_writer_epoch"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if epoch != current {
            return Err(conflict(
                "swarm retirement requires its exact current swarm writer",
            ));
        }
    }
    if exact {
        let header = header.as_ref().unwrap();
        if read_lifecycle_row(database, tx, run)?.is_none() {
            receipt = Some(reserve_lifecycle(
                database,
                tx,
                &ident,
                &header.document.config,
                &header.document.specs,
            )?);
        }
        let receipt = receipt.as_ref().unwrap();
        if !receipt["disposition"].is_null() {
            return Err(invalid_data("disposed swarm run still has a live session"));
        }
        verify_archives(database, tx, &ident, swarm_key, request.now_ms)?;
    } else {
        let dispose_ready = receipt
            .as_ref()
            .is_some_and(|r| !r["disposition"].is_null());
        let header_is_run = header.as_ref().is_some_and(|h| h.document.task_id == run);
        if !dispose_ready || header_is_run {
            return bounded_response(&unchanged);
        }
    }
    let receipt = receipt.as_ref().unwrap();
    let previous = receipt["disposition"].as_str();
    if let Some(previous) = previous {
        if disposition_priority(previous) >= disposition_priority(disposition) {
            return bounded_response(&unchanged);
        }
    }
    update_lifecycle(
        database,
        tx,
        &receipt_with(receipt, "disposition", json!(disposition)),
    )?;

    // Dispose the run's mailboxes. Keys are derived from the accepted roster so
    // no full mailbox scan is needed; each binding is re-verified before write.
    let mut mailboxes_changed = 0_u64;
    let tenant = ident["tenant_id"].as_str().unwrap_or("");
    let conversation = ident["conversation_id"].as_str().unwrap_or("");
    let roster = receipt["roster"].as_array().cloned().unwrap_or_default();
    for spec in roster {
        let Some(agent_id) = spec.get("id").and_then(Value::as_str) else {
            continue;
        };
        let key = mailbox_key(owner, tenant, conversation, run, agent_id);
        let Some((mut value, version)) = record_read(database, tx, MAILBOX_NAMESPACE, &key)? else {
            continue;
        };
        let Some(binding) = value.get("binding").cloned() else {
            continue;
        };
        if !binding_matches(&binding, &ident) {
            continue;
        }
        if value.get("agentId").and_then(Value::as_str) != Some(agent_id) {
            continue;
        }
        let previous = value.get(MAILBOX_DISPOSITION_FIELD).and_then(Value::as_str);
        if let Some(previous) = previous {
            if disposition_priority(previous).is_none() {
                return Err(invalid_data("invalid stored swarm disposition"));
            }
            if disposition_priority(previous) >= disposition_priority(disposition) {
                continue;
            }
        } else if !exact {
            continue;
        }
        value[MAILBOX_DISPOSITION_FIELD] = json!(disposition);
        record_put(
            database,
            tx,
            MAILBOX_NAMESPACE,
            &key,
            &value,
            version,
            request.now_ms,
        )?;
        mailboxes_changed += 1;
    }
    if exact {
        super::session_delete(database, tx, request)?;
    }
    bounded_response(&json!({"deleted":exact, "mailboxes_changed":mailboxes_changed}))
}

/// Restart causes that make an interrupted predecessor resumable
/// (`lib/swarm/restart_recovery._RESTART_REASONS`).
const RESTART_REASONS: &[&str] = &[
    "server_restart",
    "server_shutdown",
    "process_restart",
    "process_killed",
    "manual_restart",
    "boot_recovery",
];

fn caller_parent(payload: &Map<String, Value>) -> io::Result<Value> {
    Ok(json!({
        "turn_id": required_text(payload, "turn_id", 128)?,
        "attempt_id": required_text(payload, "attempt_id", 128)?,
        "task_id": required_text(payload, "caller_task_id", 4096)?,
    }))
}

fn status_allowed(status: Option<&str>, allow_completed: bool) -> bool {
    match status {
        Some("pending") | Some("running") => true,
        Some("completed") => allow_completed,
        _ => false,
    }
}

/// Mirror `_swarm_admission._continue_authority`: the caller must be the current
/// accepted Continue/checkpoint_resume attempt on the main lane head, with a
/// live, uncancelled worker job in the same scope. Returns `_resumeSource`.
fn continue_authority(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    ident: &Value,
    parent: &Value,
    allow_completed: bool,
) -> io::Result<Value> {
    let owner = ident["owner_id"].as_u64().unwrap_or(0);
    let conv = ident["conversation_id"].as_str().unwrap_or("");
    let turn_id = parent["turn_id"].as_str().unwrap_or("");
    let attempt_id = parent["attempt_id"].as_str().unwrap_or("");
    let task_id = parent["task_id"].as_str().unwrap_or("");
    let turn = crate::turn::swarm_read_turn_document(database, tx, conv, turn_id)?;
    let attempt = crate::turn::swarm_read_attempt_document(database, tx, attempt_id)?;
    let (Some(turn), Some(attempt)) = (turn, attempt) else {
        return Err(conflict(
            "swarm Continue is not the current accepted attempt",
        ));
    };
    let not_current = || conflict("swarm Continue is not the current accepted attempt");
    if turn.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id)
        || turn.get("laneId").and_then(Value::as_str) != Some("main")
        || attempt.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || attempt.get("conversationId").and_then(Value::as_str) != Some(conv)
        || attempt.get("taskId").and_then(Value::as_str) != Some(task_id)
        || !status_allowed(turn.get("status").and_then(Value::as_str), allow_completed)
        || !status_allowed(
            attempt.get("status").and_then(Value::as_str),
            allow_completed,
        )
        || !matches!(
            attempt.get("operation").and_then(Value::as_str),
            Some("continue") | Some("checkpoint_resume")
        )
    {
        return Err(not_current());
    }
    let job = crate::worker_job::get(database, tx, task_id, owner)?
        .map(|raw| serde_json::from_slice::<Value>(&raw))
        .transpose()
        .map_err(|_| invalid_data("swarm Continue worker job is malformed"))?;
    if task_id.starts_with("conversation-attempt:") && job.is_none() {
        return Err(conflict(
            "swarm Continue worker job is cancelled or unavailable",
        ));
    }
    if let Some(job) = &job {
        let cancelled = job
            .get("cancelRequestedAtMs")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            != 0;
        let terminal = matches!(
            job.get("status").and_then(Value::as_str),
            Some("completed") | Some("failed") | Some("cancelled")
        );
        if job.get("tenantId") != ident.get("tenant_id") || cancelled || terminal {
            return Err(conflict(
                "swarm Continue worker job is cancelled or unavailable",
            ));
        }
    }
    let config = attempt
        .get("config")
        .and_then(Value::as_object)
        .ok_or_else(not_current)?;
    let project = config
        .get("canonicalProjectPath")
        .and_then(Value::as_str)
        .or_else(|| config.get("projectPath").and_then(Value::as_str))
        .unwrap_or("");
    if config
        .get("_turnPrincipalTenantId")
        .and_then(Value::as_str)
        .unwrap_or("")
        != ident["tenant_id"].as_str().unwrap_or("")
        || normalize_project_path(project) != ident["project_path"].as_str().unwrap_or("")
    {
        return Err(conflict("swarm Continue scope changed"));
    }
    if attempt.get("status").and_then(Value::as_str) != Some("completed") {
        let head = crate::turn::read_lane_state(database, tx, conv, "main")?
            .map(|lane| lane.head)
            .unwrap_or(0);
        if head > turn.get("ordinal").and_then(Value::as_u64).unwrap_or(0) {
            return Err(conflict("swarm Continue Turn is not the current main head"));
        }
    }
    Ok(config.get("_resumeSource").cloned().unwrap_or(Value::Null))
}

/// Exact `swarm.session.save` save_mode=admit. Mirrors `_swarm_admission.admit`.
pub(super) fn admit(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let p = &request.payload;
    let ident = identity(p)?;
    let caller = required_text(p, "caller_task_id", 4096)?;
    let stage = p.get("stage").and_then(Value::as_str).unwrap_or("");
    let continuing = p.get("continue_binding") == Some(&json!(true));
    if !matches!(stage, "restore" | "enqueue" | "worker_start")
        || (stage == "restore" && !continuing)
    {
        return Err(invalid_input("invalid Swarm admission stage"));
    }
    let turn_id = p.get("turn_id").and_then(Value::as_str);
    let attempt_id = p.get("attempt_id").and_then(Value::as_str);
    let owner = ident["owner_id"].as_u64().unwrap_or(0);
    let conv = ident["conversation_id"].as_str().unwrap_or("");
    let parent = if continuing {
        Some(caller_parent(p)?)
    } else {
        None
    };
    if continuing {
        continue_authority(
            database,
            tx,
            &ident,
            parent.as_ref().unwrap(),
            stage == "worker_start",
        )?;
    } else if turn_id.is_some()
        || attempt_id.is_some()
        || caller.starts_with("conversation-attempt:")
    {
        let turn_id = required_text(p, "turn_id", 128)?;
        let attempt_id = required_text(p, "attempt_id", 128)?;
        let turn = crate::turn::swarm_read_turn_document(database, tx, conv, turn_id)?;
        let attempt = crate::turn::swarm_read_attempt_document(database, tx, attempt_id)?;
        let ok = match (turn, attempt) {
            (Some(turn), Some(attempt)) => {
                turn.get("currentAttemptId").and_then(Value::as_str) == Some(attempt_id)
                    && attempt.get("turnId").and_then(Value::as_str) == Some(turn_id)
                    && attempt.get("conversationId").and_then(Value::as_str) == Some(conv)
                    && attempt.get("taskId").and_then(Value::as_str) == Some(caller)
                    && status_allowed(
                        turn.get("status").and_then(Value::as_str),
                        stage == "worker_start",
                    )
                    && status_allowed(
                        attempt.get("status").and_then(Value::as_str),
                        stage == "worker_start",
                    )
            }
            _ => false,
        };
        if !ok {
            return Err(conflict("swarm caller is not the current accepted attempt"));
        }
    }
    let swarm_key = ident["swarm_key"].as_str().unwrap_or("");
    let run = ident["run_id"].as_str().unwrap_or("");
    let header = session_header(database, tx, swarm_key)?;
    let mut receipt = lifecycle_row(database, tx, run, Some(owner))?;
    let runnable = header_matches(header.as_ref(), &ident)
        && header
            .as_ref()
            .is_some_and(|h| h.state.status == SESSION_RUNNING)
        && receipt.as_ref().is_some_and(|r| receipt_current(r, &ident));
    if !runnable {
        return Err(conflict("swarm run is not current and runnable"));
    }
    let receipt = receipt.as_mut().unwrap();
    let epoch = p
        .get("checkpoint_writer_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if epoch
        != receipt
            .get("checkpoint_writer_epoch")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    {
        return Err(conflict("swarm handoff writer epoch changed"));
    }
    let has_continue_parent = receipt.get("continue_parent").is_some_and(|v| !v.is_null());
    if has_continue_parent && (turn_id.is_none() || attempt_id.is_none()) {
        return Err(conflict(
            "rebound Swarm run requires a current accepted caller",
        ));
    }
    if continuing {
        let parent = parent.as_ref().unwrap();
        let header_parent = parent_identity(&header.as_ref().unwrap().document.config)?;
        if receipt.get("continue_parent") != Some(parent) || header_parent != *parent {
            return Err(conflict("swarm Continue binding is no longer current"));
        }
    }
    if receipt
        .get("activation_failed")
        .is_some_and(|v| !v.is_null())
    {
        return Err(conflict("swarm Continue activation already failed"));
    }
    if continuing && stage == "restore" {
        if receipt.get("restore_claimed") == Some(&json!(true)) {
            return Err(conflict("swarm checkpoint restore was already admitted"));
        }
        *receipt = receipt_with(receipt, "restore_claimed", json!(true));
        update_lifecycle(database, tx, receipt)?;
    } else if continuing && receipt.get("restore_claimed") != Some(&json!(true)) {
        return Err(conflict("swarm checkpoint restore has not been admitted"));
    }
    if has_continue_parent
        && stage == "worker_start"
        && receipt.get("worker_admitted") != Some(&json!(true))
    {
        *receipt = receipt_with(receipt, "worker_admitted", json!(true));
        update_lifecycle(database, tx, receipt)?;
    }
    bounded_response(&json!({"admitted":true}))
}

fn parent_binding_eq(a: Option<&Value>, b: &Value) -> bool {
    a == Some(b)
}

/// Exact `swarm.session.save` save_mode=continue_rebind. Mirrors
/// `_swarm_admission.rebind_continue`: bind a settled predecessor's frozen run
/// without touching child evidence, bumping the writer epoch.
pub(super) fn rebind_continue(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let p = &request.payload;
    let ident = identity(p)?;
    let parent = caller_parent(p)?;
    let source = continue_authority(database, tx, &ident, &parent, false)?;
    let swarm_key = ident["swarm_key"].as_str().unwrap_or("");
    let run = ident["run_id"].as_str().unwrap_or("");
    let owner = ident["owner_id"].as_u64().unwrap_or(0);
    let header = session_header(database, tx, swarm_key)?;
    let receipt = lifecycle_row(database, tx, run, Some(owner))?;
    let undisposed = header_matches(header.as_ref(), &ident)
        && receipt.as_ref().is_some_and(|r| receipt_current(r, &ident))
        && receipt.as_ref().zip(header.as_ref()).is_some_and(|(r, h)| {
            canonical_bytes(&r["roster"]).ok() == canonical_bytes(&h.document.specs).ok()
        });
    if !undisposed {
        return Err(conflict("swarm Continue requires an undisposed exact run"));
    }
    let receipt = receipt.unwrap();
    let header = header.unwrap();
    let config = header.document.config.clone();
    if config
        .get("native_execution_required")
        .is_some_and(|v| v != &json!(false))
    {
        return Err(conflict(
            "native actor recovery is unsupported by SQL Swarm Continue",
        ));
    }
    let bound = parent_identity(&config)?;
    let replacement = p.get("config").cloned();
    let expected_revision = p
        .get("expected_updated_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_input("invalid swarm expected_updated_at"))?;
    let failed = p.get("activation_failed") == Some(&json!(true));
    let activation_failed = receipt
        .get("activation_failed")
        .filter(|v| !v.is_null())
        .cloned();
    if failed && parent_binding_eq(activation_failed.as_ref(), &parent) {
        return bounded_response(&json!({"failed_activation_recorded":true}));
    }
    let continue_parent = receipt
        .get("continue_parent")
        .filter(|v| !v.is_null())
        .cloned();
    if parent_binding_eq(Some(&bound), &parent)
        && parent_binding_eq(continue_parent.as_ref(), &parent)
    {
        if failed
            && p.get("unbound_only") != Some(&json!(true))
            && receipt.get("worker_admitted") != Some(&json!(true))
        {
            update_lifecycle(
                database,
                tx,
                &receipt_with(&receipt, "activation_failed", parent.clone()),
            )?;
            return bounded_response(&json!({"failed_activation_recorded":true}));
        }
        let replacement_differs = replacement.as_ref().map(|r| canonical_bytes(r).ok())
            != Some(canonical_bytes(&config).ok());
        if failed
            || parent_binding_eq(activation_failed.as_ref(), &parent)
            || receipt.get("worker_admitted") == Some(&json!(true))
            || replacement_differs
            || header.state.updated_at != expected_revision
            || header.state.status != SESSION_RUNNING
        {
            return Err(conflict("swarm Continue binding is no longer runnable"));
        }
        let epoch = receipt
            .get("checkpoint_writer_epoch")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        return bounded_response(&json!({"rebound":true, "checkpoint_writer_epoch":epoch}));
    }
    let predecessor_binding = activation_failed.clone().unwrap_or_else(|| bound.clone());
    let expected_continue_parent = continue_parent
        .clone()
        .unwrap_or_else(|| receipt.get("parent").cloned().unwrap_or(Value::Null));
    let source_obj = source.as_object();
    let predecessor_ok = parent_binding_eq(Some(&bound), &expected_continue_parent)
        && parent["turn_id"] == predecessor_binding["turn_id"]
        && parent["attempt_id"] != predecessor_binding["attempt_id"]
        && source_obj.is_some_and(|s| {
            s.get("attemptId") == predecessor_binding.get("attempt_id")
                && s.get("taskId") == predecessor_binding.get("task_id")
        })
        && (failed || header.state.updated_at == expected_revision);
    if !predecessor_ok {
        return Err(conflict(
            "swarm Continue predecessor or frozen revision changed",
        ));
    }
    let predecessor = crate::turn::swarm_read_attempt_document(
        database,
        tx,
        predecessor_binding["attempt_id"].as_str().unwrap_or(""),
    )?;
    let status = source_obj
        .and_then(|s| s.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let cause = source_obj
        .and_then(|s| s.get("cause"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let unentered = parent_binding_eq(activation_failed.as_ref(), &predecessor_binding)
        || (parent_binding_eq(continue_parent.as_ref(), &predecessor_binding)
            && receipt.get("worker_admitted") == Some(&json!(false)));
    let predecessor_status = predecessor
        .as_ref()
        .and_then(|a| a.get("status"))
        .and_then(Value::as_str);
    let resumable = predecessor_status == Some(status)
        && ((activation_failed.is_none()
            && status == "interrupted"
            && RESTART_REASONS.contains(&cause)
            && header.state.status == SESSION_RUNNING)
            || (matches!(status, "interrupted" | "cancelled") && cause == "user_abort")
            || (status == "failed" && !cause.is_empty() && unentered));
    if predecessor.is_none() || !resumable {
        return Err(conflict("swarm Continue predecessor is not resumable"));
    }
    if failed {
        update_lifecycle(
            database,
            tx,
            &receipt_with(&receipt, "activation_failed", parent.clone()),
        )?;
        return bounded_response(&json!({"failed_activation_recorded":true}));
    }
    let replacement = replacement
        .as_ref()
        .and_then(Value::as_object)
        .ok_or_else(|| conflict("swarm Continue replacement config changed scope"))?;
    let replacement_value = Value::Object(replacement.clone());
    let replacement_parent = parent_identity(&replacement_value)?;
    let replacement_identity = session_identity(
        swarm_key,
        run,
        ident["conversation_id"].as_str().unwrap_or(""),
        &replacement_value,
    )?;
    if replacement_parent != parent
        || replacement_identity != ident
        || replacement
            .get("native_execution_required")
            .is_some_and(|v| v != &json!(false))
    {
        return Err(conflict("swarm Continue replacement config changed scope"));
    }
    let epoch = receipt
        .get("checkpoint_writer_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    let mut updated = receipt.clone();
    for (field, value) in [
        ("continue_parent", parent.clone()),
        ("checkpoint_writer_epoch", json!(epoch)),
        ("continue_source", predecessor_binding.clone()),
        ("continue_source_failed", json!(status == "failed")),
        ("activation_failed", Value::Null),
        ("restore_claimed", json!(false)),
        ("worker_admitted", json!(false)),
    ] {
        updated = receipt_with(&updated, field, value);
    }
    update_lifecycle(database, tx, &updated)?;
    let mut document = header.document.clone();
    document.config = replacement_value;
    put_document(
        database,
        tx,
        PutRequest {
            key: session_document_key(tx, swarm_key)?,
            namespace: SESSION_LOGICAL_NAMESPACE.to_owned(),
            logical_key: swarm_key.to_owned(),
            value_json: Vec::new(),
            expected_version: None,
            updated_at_ms: request.now_ms.max(1),
        },
        &document,
        MAX_SWARM_SESSION_DOCUMENT_BYTES,
    )?;
    let mut state = header.state.clone();
    state.status = SESSION_RUNNING.to_owned();
    state.updated_at = header.state.updated_at + 1;
    replace_resumable_index(database, tx, swarm_key, Some(&header.state), Some(&state))?;
    database.entity_put(
        tx,
        session_state_key(tx, swarm_key)?,
        encode(&state, "swarm session state")?,
    )?;
    bounded_response(&json!({"rebound":true, "checkpoint_writer_epoch":epoch}))
}

/// Disposition upgrade priority, identical to SWARM_DISPOSITION_PRIORITY.
fn disposition_priority(disposition: &str) -> Option<u64> {
    match disposition {
        "ordinary_retirement" => Some(0),
        "stop" | "replacement" => Some(1),
        _ => None,
    }
}

/// Canonical sorted-key JSON bytes, matching the SQL authority's
/// `orjson.OPT_SORT_KEYS` comparison of accepted config/specs/roster.
pub(super) fn canonical_bytes(value: &Value) -> io::Result<Vec<u8>> {
    let raw = serde_json::to_vec(value).map_err(|_| invalid_data("swarm canonical json"))?;
    crate::canonical_json_bytes::canonicalize_with_depth(&raw)
        .map(|body| body.bytes().to_vec())
        .map_err(|_| invalid_data("swarm canonical json"))
}

/// Clone a receipt object and replace one field (the SQL `{**receipt, ...}`).
fn receipt_with(receipt: &Value, field: &str, value: Value) -> Value {
    let mut obj = receipt.as_object().cloned().unwrap_or_default();
    obj.insert(field.to_owned(), value);
    Value::Object(obj)
}

fn run_digest(run: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(run.as_bytes());
    hash.finalize().into()
}

fn normalize_project_path(path: &str) -> String {
    path.trim_end_matches(['/', '\\']).to_owned()
}

fn lifecycle_receipt_key(tx: &AuthorityTransaction, run: &str) -> io::Result<EntityKey> {
    global_key(tx, SWARM_RUN_LIFECYCLE_NAMESPACE, &run_digest(run))
}

/// A per-swarm-key presence marker (point read, like the session key claim):
/// owner transactions may point-read tenant-global claims but not scan them.
fn lifecycle_index_key(tx: &AuthorityTransaction, swarm_key: &str) -> io::Result<EntityKey> {
    global_key(
        tx,
        SWARM_RUN_LIFECYCLE_KEY_INDEX_NAMESPACE,
        swarm_key.as_bytes(),
    )
}

/// Mirror `guard_legacy_delete`'s second clause: a disposed run mailbox bound to
/// this swarm key refuses key-only legacy teardown so it cannot bypass exact-run
/// settlement.
pub(super) fn has_disposed_mailbox(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    swarm_key: &str,
) -> io::Result<bool> {
    let prefix = crate::versioned_document::record_composite_key(MAILBOX_NAMESPACE, "")?;
    let (start, end) = EntityKey::prefix_range(
        tx.tenant_id(),
        tx.owner_user_id(),
        RECORD_DOCUMENT_NAMESPACE,
        &prefix,
    )?;
    let rows = scan_paged(database, tx, start, &end, MAX_ENTITY_RANGE_ROWS)?;
    for (key, _) in rows {
        let composite = key.key_bytes();
        let logical = std::str::from_utf8(&composite[prefix.len()..])
            .map_err(|_| invalid_data("swarm mailbox catalog key is malformed"))?;
        if let Some((value, _)) = record_read(database, tx, MAILBOX_NAMESPACE, logical)? {
            if value
                .get(MAILBOX_DISPOSITION_FIELD)
                .is_some_and(|v| !v.is_null())
                && value
                    .get("binding")
                    .and_then(|binding| binding.get("swarmKey"))
                    .and_then(Value::as_str)
                    == Some(swarm_key)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The stored row mirrors the SQL columns: swarm_key, owner_id, receipt_json.
#[derive(Serialize, Deserialize)]
struct LifecycleRow {
    swarm_key: String,
    owner_id: u64,
    receipt: Value,
}

/// On-disk shape of a lifecycle row. Small receipts keep the exact inline
/// `{swarm_key, owner_id, receipt}` document. A receipt whose row would cross
/// the 8 KiB entity bound is published as an owner-bound versioned document at
/// `sha256(run) || 0`, and the row retains only the identity needed to find it.
enum StoredLifecycleRow {
    Inline(LifecycleRow),
    Document {
        swarm_key: String,
        owner_id: u64,
        run_id: String,
    },
}

fn lifecycle_document_key(tx: &AuthorityTransaction, run: &str) -> io::Result<EntityKey> {
    global_key(tx, SWARM_RUN_LIFECYCLE_RECEIPT_NAMESPACE, &run_digest(run))
}

fn decode_stored_row(raw: &[u8]) -> io::Result<StoredLifecycleRow> {
    let value: Value = decode(raw, "swarm run lifecycle")?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid_data("swarm run lifecycle is not an object"))?;
    let swarm_key = object
        .get("swarm_key")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_data("swarm run lifecycle key is malformed"))?
        .to_owned();
    let owner_id = object
        .get("owner_id")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| invalid_data("swarm run lifecycle owner is malformed"))?;
    if let Some(receipt) = object.get("receipt") {
        if !receipt.is_object() {
            return Err(invalid_data("swarm run lifecycle receipt is malformed"));
        }
        return Ok(StoredLifecycleRow::Inline(LifecycleRow {
            swarm_key,
            owner_id,
            receipt: receipt.clone(),
        }));
    }
    let run_id = object
        .get("runId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid_data("swarm run lifecycle document identity is malformed"))?
        .to_owned();
    Ok(StoredLifecycleRow::Document {
        swarm_key,
        owner_id,
        run_id,
    })
}

fn put_lifecycle_row(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &str,
    row: &LifecycleRow,
) -> io::Result<()> {
    let inline = encode(
        &json!({
            "swarm_key": &row.swarm_key,
            "owner_id": row.owner_id,
            "receipt": &row.receipt,
        }),
        "swarm run lifecycle",
    )?;
    let row_key = lifecycle_receipt_key(tx, run)?;
    if inline.len() <= MAX_ENTITY_INLINE_VALUE_BYTES {
        let document_key = lifecycle_document_key(tx, run)?;
        if database.entity_get(tx, &document_key)?.is_some() {
            database.entity_delete(tx, document_key)?;
        }
        return database.entity_put(tx, row_key, inline);
    }
    let receipt_json = encode(&row.receipt, "swarm run lifecycle receipt")?;
    let updated_at_ms = row
        .receipt
        .get("updated_at")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .unwrap_or(1);
    versioned_document::put_with_blob_owner_bounded(
        database,
        tx,
        PutRequest {
            key: lifecycle_document_key(tx, run)?,
            namespace: SWARM_RUN_LIFECYCLE_RECEIPT_NAMESPACE.to_owned(),
            logical_key: run.to_owned(),
            value_json: receipt_json,
            expected_version: None,
            updated_at_ms,
        },
        crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
        MAX_SWARM_AGENT_CORE_BYTES,
    )?;
    let compact = encode(
        &json!({
            "swarm_key": &row.swarm_key,
            "owner_id": row.owner_id,
            "runId": run,
        }),
        "swarm run lifecycle",
    )?;
    if compact.len() > MAX_ENTITY_INLINE_VALUE_BYTES {
        return Err(invalid_data(
            "swarm run lifecycle identity exceeds its bound",
        ));
    }
    database.entity_put(tx, row_key, compact)
}

fn read_lifecycle_row(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &str,
) -> io::Result<Option<LifecycleRow>> {
    Ok(read_lifecycle_row_with_form(database, tx, run)?.map(|(row, _)| row))
}

/// Returns the row and whether it was read through the legacy owner-scoped
/// receipt blob. A restore of that form must rewrite and commit.
fn read_lifecycle_row_with_form(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &str,
) -> io::Result<Option<(LifecycleRow, bool)>> {
    let Some(raw) = database.entity_get(tx, &lifecycle_receipt_key(tx, run)?)? else {
        return Ok(None);
    };
    match decode_stored_row(&raw)? {
        StoredLifecycleRow::Inline(row) => Ok(Some((row, false))),
        StoredLifecycleRow::Document {
            swarm_key,
            owner_id,
            run_id,
        } => {
            if run_id != run {
                return Err(invalid_data(
                    "swarm run lifecycle document identity differs",
                ));
            }
            let key = lifecycle_document_key(tx, run)?;
            // Current rows publish a tenant-global receipt blob. Rows written
            // before that ownership rule (2026-11-30 migration repair) carry
            // an owner-scoped blob; read them through the transaction owner
            // until restore rewrites the document.
            let mut normalized = false;
            let receipt = match versioned_document::get_value_with_version_for_owner(
                database,
                tx,
                &key,
                SWARM_RUN_LIFECYCLE_RECEIPT_NAMESPACE,
                run,
                crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
                MAX_SWARM_AGENT_CORE_BYTES,
            ) {
                Ok(Some((receipt, _))) => receipt,
                Ok(None) => {
                    return Err(invalid_data(
                        "swarm run lifecycle receipt document is missing",
                    ))
                }
                Err(global_error) => {
                    match versioned_document::get_value_with_version_for_owner(
                        database,
                        tx,
                        &key,
                        SWARM_RUN_LIFECYCLE_RECEIPT_NAMESPACE,
                        run,
                        tx.owner_user_id(),
                        MAX_SWARM_AGENT_CORE_BYTES,
                    ) {
                        Ok(Some((receipt, _))) => {
                            normalized = true;
                            receipt
                        }
                        _ => return Err(global_error),
                    }
                }
            };
            let receipt = serde_json::from_slice(&receipt)
                .map_err(|_| invalid_data("swarm run lifecycle receipt document is malformed"))?;
            Ok(Some((
                LifecycleRow {
                    swarm_key,
                    owner_id,
                    receipt,
                },
                normalized,
            )))
        }
    }
}

/// Owner-fenced receipt read, mirroring `_swarm_teardown.lifecycle_row`.
pub(super) fn lifecycle_row(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &str,
    owner: Option<u64>,
) -> io::Result<Option<Value>> {
    let Some(row) = read_lifecycle_row(database, tx, run)? else {
        return Ok(None);
    };
    if let Some(owner) = owner {
        if row.owner_id != owner {
            return Ok(None);
        }
    }
    Ok(Some(row.receipt))
}

pub(super) fn key_has_lifecycle(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    swarm_key: &str,
) -> io::Result<bool> {
    Ok(database
        .entity_get(tx, &lifecycle_index_key(tx, swarm_key)?)?
        .is_some())
}

/// Whether a different session of this owner already claims the run id (the
/// SQL `swarm_sessions WHERE task_id = ? AND swarm_key <> ?` launch fence).
pub(super) fn other_session_has_task(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    task_id: &str,
    exclude_key: &str,
) -> io::Result<bool> {
    let (start, end) = EntityKey::prefix_range(
        tx.tenant_id(),
        tx.owner_user_id(),
        SWARM_SESSION_STATE_NAMESPACE,
        b"",
    )?;
    let rows = scan_paged(database, tx, start, &end, MAX_SWARM_SESSIONS_PER_OWNER + 1)?;
    for (key, _) in rows {
        let swarm_key = std::str::from_utf8(key.key_bytes())
            .map_err(|_| invalid_data("swarm session catalog key is malformed"))?;
        if swarm_key == exclude_key {
            continue;
        }
        if let Some(document) = read_session_document(database, tx, swarm_key)? {
            if document.task_id == task_id {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn required_identity_text(
    payload: &Map<String, Value>,
    field: &str,
    maximum: usize,
) -> io::Result<String> {
    let value = payload
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_input("invalid swarm identity field"))?;
    if value.len() > maximum || value.contains('\0') {
        return Err(invalid_input("invalid swarm identity field"));
    }
    Ok(value.to_owned())
}

/// Mirror `_swarm_teardown._identity`: owner, run, key and the canonical
/// tenant/conversation/project scope fields.
pub(super) fn identity(payload: &Map<String, Value>) -> io::Result<Value> {
    let owner = payload
        .get("owner_id")
        .and_then(Value::as_u64)
        .filter(|owner| *owner > 0 && *owner <= i64::MAX as u64)
        .ok_or_else(|| invalid_input("invalid swarm owner"))?;
    let run = required_identity_text(payload, "run_id", 4096)?;
    if run.is_empty() {
        return Err(invalid_input("invalid swarm run"));
    }
    let swarm_key = required_identity_text(payload, "swarm_key", 512)?;
    if swarm_key.is_empty() {
        return Err(invalid_input("invalid swarm key or run"));
    }
    let tenant_id = required_identity_text(payload, "tenant_id", 256)?;
    let conversation_id = required_identity_text(payload, "conversation_id", 4096)?;
    let project_path = required_identity_text(payload, "project_path", 4096)?;
    if project_path != normalize_project_path(&project_path) {
        return Err(invalid_input("expected canonical swarm project path"));
    }
    Ok(json!({
        "swarm_key": swarm_key, "run_id": run, "owner_id": owner,
        "tenant_id": tenant_id, "conversation_id": conversation_id,
        "project_path": project_path,
    }))
}

/// SQL `config.get('parent_cfg') or {}`: a missing/null parent defaults to an
/// empty object; a present non-object is an integrity error.
fn parent_cfg_map(config: &Map<String, Value>) -> io::Result<Map<String, Value>> {
    match config.get("parent_cfg") {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(parent)) => Ok(parent.clone()),
        _ => Err(invalid_data("invalid swarm parent config")),
    }
}

fn parent_identity(config: &Value) -> io::Result<Value> {
    let config = config
        .as_object()
        .ok_or_else(|| invalid_data("invalid swarm parent config"))?;
    let parent = parent_cfg_map(config)?;
    let mut fields = Map::new();
    for (name, key) in [
        ("turn_id", "_swarmParentTurnId"),
        ("task_id", "_swarmParentTaskId"),
        ("attempt_id", "_swarmParentAttemptId"),
    ] {
        let value = parent.get(key).and_then(Value::as_str).unwrap_or("");
        if value.len() > 4096 || value.contains('\0') {
            return Err(invalid_input("invalid swarm parent identity"));
        }
        fields.insert(name.to_owned(), json!(value));
    }
    Ok(Value::Object(fields))
}

/// Mirror `_swarm_teardown.session_identity`: derive the run identity from the
/// session header's config rather than caller-supplied scope fields.
pub(super) fn session_identity(
    swarm_key: &str,
    run: &str,
    conversation: &str,
    config: &Value,
) -> io::Result<Value> {
    let config = config
        .as_object()
        .ok_or_else(|| invalid_data("invalid swarm session config"))?;
    let parent = parent_cfg_map(config)?;
    let owner = config
        .get("user_id")
        .and_then(Value::as_u64)
        .filter(|owner| *owner > 0)
        .ok_or_else(|| invalid_input("invalid swarm session owner"))?;
    let project = parent
        .get("canonicalProjectPath")
        .or_else(|| parent.get("projectPath"))
        .and_then(Value::as_str)
        .or_else(|| config.get("project_path").and_then(Value::as_str))
        .unwrap_or("");
    let tenant = parent
        .get("_tenant_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    identity(&Map::from_iter([
        ("swarm_key".to_owned(), json!(swarm_key)),
        ("run_id".to_owned(), json!(run)),
        ("conversation_id".to_owned(), json!(conversation)),
        ("owner_id".to_owned(), json!(owner)),
        ("tenant_id".to_owned(), json!(tenant)),
        (
            "project_path".to_owned(),
            json!(normalize_project_path(project)),
        ),
    ]))
}

fn validate_roster(roster: &Value) -> io::Result<Map<String, Value>> {
    let roster = roster
        .as_array()
        .ok_or_else(|| invalid_input("invalid swarm roster"))?;
    let mut by_id = Map::new();
    for spec in roster {
        let agent = spec
            .as_object()
            .and_then(|spec| spec.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && !id.contains('\0') && id.chars().count() <= 512)
            .ok_or_else(|| invalid_input("invalid swarm roster agent"))?;
        if by_id.contains_key(agent) {
            return Err(invalid_input("invalid swarm roster agent"));
        }
        by_id.insert(agent.to_owned(), spec.clone());
    }
    Ok(by_id)
}

/// Mirror `reserve_lifecycle`: insert-or-conflict on the global run identity.
pub(super) fn reserve_lifecycle(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    identity: &Value,
    config: &Value,
    roster: &Value,
) -> io::Result<Value> {
    validate_roster(roster)?;
    let receipt = json!({
        "identity": identity, "parent": parent_identity(config)?,
        "roster": roster, "disposition": Value::Null,
    });
    let run = identity["run_id"].as_str().unwrap_or("");
    let swarm_key = identity["swarm_key"].as_str().unwrap_or("");
    let owner = identity["owner_id"].as_u64().unwrap_or(0);
    let key = lifecycle_receipt_key(tx, run)?;
    if database.entity_get(tx, &key)?.is_some() {
        return Err(conflict("swarm launch identity already consumed"));
    }
    let row = LifecycleRow {
        swarm_key: swarm_key.to_owned(),
        owner_id: owner,
        receipt: receipt.clone(),
    };
    put_lifecycle_row(database, tx, run, &row)?;
    database.entity_put(tx, lifecycle_index_key(tx, swarm_key)?, vec![1])?;
    Ok(receipt)
}

pub(super) fn update_lifecycle(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    receipt: &Value,
) -> io::Result<()> {
    let run = receipt["identity"]["run_id"].as_str().unwrap_or("");
    let Some(mut row) = read_lifecycle_row(database, tx, run)? else {
        return Err(invalid_data("swarm run lifecycle is missing"));
    };
    row.receipt = receipt.clone();
    put_lifecycle_row(database, tx, run, &row)
}

/// Migration insert-or-match restore of a durable run receipt. The run digest
/// is recomputed from the receipt's own run id, so the source BLOB primary key
/// need not cross the wire. A divergent occupant fails closed.
pub(super) fn restore_receipt(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    swarm_key: &str,
    owner: u64,
    receipt: &Value,
) -> io::Result<bool> {
    let run = receipt["identity"]["run_id"]
        .as_str()
        .filter(|run| !run.is_empty())
        .ok_or_else(|| invalid_data("swarm lifecycle receipt lacks run identity"))?;
    if receipt["identity"]["swarm_key"].as_str() != Some(swarm_key)
        || receipt["identity"]["owner_id"].as_u64() != Some(owner)
    {
        return Err(invalid_data("swarm lifecycle receipt identity mismatch"));
    }
    if let Some((row, normalized)) = read_lifecycle_row_with_form(database, tx, run)? {
        if row.swarm_key == swarm_key && row.owner_id == owner && row.receipt == *receipt {
            if normalized {
                // Rewrite the legacy owner-scoped receipt blob as the current
                // tenant-global document and let the caller commit the repair.
                put_lifecycle_row(database, tx, run, &row)?;
                return Ok(true);
            }
            return Ok(false);
        }
        return Err(conflict("swarm run lifecycle snapshot conflict"));
    }
    let row = LifecycleRow {
        swarm_key: swarm_key.to_owned(),
        owner_id: owner,
        receipt: receipt.clone(),
    };
    put_lifecycle_row(database, tx, run, &row)?;
    database.entity_put(tx, lifecycle_index_key(tx, swarm_key)?, vec![1])?;
    Ok(true)
}

/// Independent run catalog for the operator importer (tenant-global receipts).
pub(super) fn scan_receipts(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    cursor: Option<&str>,
) -> io::Result<Value> {
    let suffix = match cursor {
        None => Vec::new(),
        Some(cursor) => {
            let run = cursor
                .strip_prefix("swarm_lifecycle:")
                .ok_or_else(|| invalid_data("swarm lifecycle catalog cursor is malformed"))?;
            let mut raw = run_digest(run).to_vec();
            raw.push(0); // resume strictly after the cursor digest
            raw
        }
    };
    let start = global_key(tx, SWARM_RUN_LIFECYCLE_NAMESPACE, &suffix)?;
    let (_, end) = EntityKey::prefix_range(
        tx.tenant_id(),
        crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
        SWARM_RUN_LIFECYCLE_NAMESPACE,
        b"",
    )?;
    let page = database.entity_scan(tx, &start, &end, MAX_ENTITY_RANGE_ROWS)?;
    let mut rows = Vec::with_capacity(page.len());
    for (_, raw) in &page {
        let run = match decode_stored_row(raw)? {
            StoredLifecycleRow::Inline(row) => row.receipt["identity"]["run_id"]
                .as_str()
                .ok_or_else(|| invalid_data("swarm lifecycle catalog receipt is malformed"))?
                .to_owned(),
            StoredLifecycleRow::Document { run_id, .. } => run_id,
        };
        rows.push(json!({"run_id": run}));
    }
    let cursor = if page.len() == MAX_ENTITY_RANGE_ROWS {
        let last = rows
            .last()
            .and_then(|row| row.get("run_id").and_then(Value::as_str))
            .ok_or_else(|| invalid_data("swarm lifecycle catalog page is malformed"))?;
        Some(format!("swarm_lifecycle:{last}"))
    } else {
        None
    };
    Ok(json!({"rows": rows, "cursor": cursor}))
}

/// The session header witness used by `_matches`: document plus compact state.
pub(super) struct Header {
    pub document: SessionDocument,
    pub state: SessionState,
}

pub(super) fn session_header(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    swarm_key: &str,
) -> io::Result<Option<Header>> {
    let document = read_session_document(database, tx, swarm_key)?;
    let state = read_session_state(database, tx, swarm_key)?;
    match (document, state) {
        (Some(document), Some(state)) => Ok(Some(Header { document, state })),
        (None, None) => Ok(None),
        _ => Err(invalid_data("swarm session document/state split")),
    }
}

fn writable_status(status: &str) -> bool {
    matches!(status, SESSION_RUNNING | SESSION_TERMINATED)
}

/// Mirror `_swarm_teardown._matches`.
pub(super) fn header_matches(header: Option<&Header>, identity: &Value) -> bool {
    let Some(header) = header else {
        return false;
    };
    let run = identity["run_id"].as_str().unwrap_or("");
    let conversation = identity["conversation_id"].as_str().unwrap_or("");
    if header.document.task_id != run
        || header.document.conv_id != conversation
        || !writable_status(&header.state.status)
    {
        return false;
    }
    match session_identity(
        identity["swarm_key"].as_str().unwrap_or(""),
        &header.document.task_id,
        &header.document.conv_id,
        &header.document.config,
    ) {
        Ok(derived) => derived == *identity,
        Err(_) => false,
    }
}

fn receipt_current(receipt: &Value, identity: &Value) -> bool {
    receipt.get("identity") == Some(identity) && receipt["disposition"].is_null()
}

/// `swarm.session.lifecycle.get`: owner Stop retries see only the committed
/// stop outcome; a full identity read returns the matching receipt.
pub(super) fn lifecycle_get(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let p = &request.payload;
    let only_owner_run = p.len() == 2 && p.contains_key("owner_id") && p.contains_key("run_id");
    if only_owner_run {
        let owner = p
            .get("owner_id")
            .and_then(Value::as_u64)
            .filter(|owner| *owner > 0 && *owner <= i64::MAX as u64)
            .ok_or_else(|| invalid_input("invalid swarm owner"))?;
        let run = required_identity_text(p, "run_id", 4096)?;
        if run.is_empty() {
            return Err(invalid_input("invalid swarm run"));
        }
        if let Some(receipt) = lifecycle_row(database, tx, &run, Some(owner))? {
            if receipt["disposition"] == json!("stop")
                && receipt["identity"]["owner_id"] == json!(owner)
                && receipt["identity"]["run_id"] == json!(run)
            {
                return bounded_response(&json!({"disposition":"stop"}));
            }
        }
        return bounded_response(&Value::Null);
    }
    let ident = identity(p)?;
    let run = ident["run_id"].as_str().unwrap_or("");
    let owner = ident["owner_id"].as_u64().unwrap_or(0);
    let receipt = lifecycle_row(database, tx, run, Some(owner))?;
    match receipt {
        Some(receipt) if receipt.get("identity") == Some(&ident) => bounded_response(&receipt),
        _ => bounded_response(&Value::Null),
    }
}

/// Exact `swarm.session.save` modes launch/update/roster (admit and continue
/// rebind are handled by `admission`). Mirrors `_runs._swarm_session_save`.
pub(super) fn session_save_exact(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let p = &request.payload;
    let mode = p
        .get("save_mode")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_input("invalid swarm save mode"))?;
    if !matches!(mode, "launch" | "update" | "roster") {
        return Err(invalid_input("unsupported swarm session save mode"));
    }
    let swarm_key = required_text(p, "swarm_key", MAX_SWARM_KEY_CHARACTERS)?;
    let run = required_text(p, "task_id", 4096)?;
    let specs = p
        .get("specs")
        .filter(|value| value.is_array())
        .cloned()
        .ok_or_else(|| invalid_input("invalid swarm specs"))?;
    let config = p
        .get("config")
        .filter(|value| value.is_object())
        .cloned()
        .ok_or_else(|| invalid_input("invalid swarm config"))?;
    let now = required_u64(p, "now_ms")?;
    let status = optional_text(p, "status", SESSION_RUNNING, 64)?;
    if !writable_status(&status) {
        return Err(invalid_input("invalid swarm session status"));
    }
    let conv_id = optional_text(p, "conv_id", "", 4096)?;
    let ident = session_identity(swarm_key, run, &conv_id, &config)?;
    let header = session_header(database, tx, swarm_key)?;

    if mode == "launch" {
        if header.is_some() {
            return Err(conflict(
                "existing swarm session requires exact update or teardown",
            ));
        }
        if !load_agent_state_rows(database, tx, swarm_key)?.is_empty() {
            return Err(conflict("unreclaimed swarm agents prevent launch"));
        }
        if read_lifecycle_row(database, tx, run)?.is_some() {
            return Err(conflict("swarm launch identity already consumed"));
        }
        ensure_claim(database, tx, swarm_key)?;
        reserve_lifecycle(database, tx, &ident, &config, &specs)?;
        let count_key = session_count_key(tx)?;
        let count = read_count(database, tx, &count_key)?;
        if count >= MAX_SWARM_SESSIONS_PER_OWNER as u64 {
            return Err(crate::resource_exhaustion::capacity_quota(
                "swarm session capacity reached",
            ));
        }
        write_count(database, tx, count_key, count + 1)?;
        let state = SessionState {
            status: status.clone(),
            created_at: now,
            updated_at: now,
            resumable_agents: 0,
        };
        let document = SessionDocument {
            swarm_key: swarm_key.to_owned(),
            conv_id,
            task_id: run.to_owned(),
            specs,
            config,
        };
        put_document(
            database,
            tx,
            PutRequest {
                key: session_document_key(tx, swarm_key)?,
                namespace: SESSION_LOGICAL_NAMESPACE.to_owned(),
                logical_key: swarm_key.to_owned(),
                value_json: Vec::new(),
                expected_version: None,
                updated_at_ms: request.now_ms.max(1),
            },
            &document,
            MAX_SWARM_SESSION_DOCUMENT_BYTES,
        )?;
        replace_resumable_index(database, tx, swarm_key, None, Some(&state))?;
        database.entity_put(
            tx,
            session_state_key(tx, swarm_key)?,
            encode(&state, "swarm session state")?,
        )?;
        return bounded_response(&json!({"saved":true}));
    }

    // update / roster
    let mut receipt = lifecycle_row(database, tx, run, None)?;
    if mode == "roster" && receipt.is_none() {
        if let Some(header) = header.as_ref() {
            if header_matches(Some(header), &ident)
                && header.state.status == SESSION_RUNNING
                && canonical_bytes(&config)? == canonical_bytes(&header.document.config)?
            {
                receipt = Some(reserve_lifecycle(
                    database,
                    tx,
                    &ident,
                    &config,
                    &header.document.specs,
                )?);
            }
        }
    }
    let Some(receipt) = receipt else {
        return Err(conflict("swarm update requires its exact current session"));
    };
    if !header_matches(header.as_ref(), &ident) || !receipt_current(&receipt, &ident) {
        return Err(conflict("swarm update requires its exact current session"));
    }
    let epoch = p
        .get("checkpoint_writer_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if epoch
        != receipt
            .get("checkpoint_writer_epoch")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    {
        return Err(conflict(
            "swarm update requires its exact current swarm writer",
        ));
    }
    let header = header.as_ref().unwrap();
    if canonical_bytes(&config)? != canonical_bytes(&header.document.config)? {
        return Err(conflict(
            "swarm update cannot replace accepted parent config",
        ));
    }
    let revision = now.max(header.state.updated_at + 1);
    if mode == "roster" {
        if header.state.status != SESSION_RUNNING
            || receipt
                .get("activation_failed")
                .is_some_and(|value| !value.is_null())
        {
            return Err(conflict("swarm roster requires a running session"));
        }
        let mut roster = validate_roster(&receipt["roster"])?;
        let additions = p.get("roster_additions").unwrap_or(&specs);
        for (agent_id, spec) in validate_roster(additions)? {
            if let Some(existing) = roster.get(&agent_id) {
                if canonical_bytes(existing)? != canonical_bytes(&spec)? {
                    return Err(conflict("swarm roster agent ID already exists"));
                }
            } else {
                roster.insert(agent_id, spec);
            }
        }
        let accepted: Vec<Value> = roster.into_values().collect();
        update_lifecycle(
            database,
            tx,
            &receipt_with(&receipt, "roster", json!(accepted)),
        )?;
        let mut document = header.document.clone();
        document.specs = Value::Array(accepted);
        put_document(
            database,
            tx,
            PutRequest {
                key: session_document_key(tx, swarm_key)?,
                namespace: SESSION_LOGICAL_NAMESPACE.to_owned(),
                logical_key: swarm_key.to_owned(),
                value_json: Vec::new(),
                expected_version: None,
                updated_at_ms: request.now_ms.max(1),
            },
            &document,
            MAX_SWARM_SESSION_DOCUMENT_BYTES,
        )?;
        let mut state = header.state.clone();
        state.updated_at = revision;
        replace_resumable_index(database, tx, swarm_key, Some(&header.state), Some(&state))?;
        database.entity_put(
            tx,
            session_state_key(tx, swarm_key)?,
            encode(&state, "swarm session state")?,
        )?;
    } else {
        let expected = p
            .get("expected_updated_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid_input("invalid swarm expected_updated_at"))?;
        if expected != header.state.updated_at {
            return Err(conflict("swarm session revision changed"));
        }
        if canonical_bytes(&specs)? != canonical_bytes(&receipt["roster"])? {
            return Err(conflict("swarm update cannot replace accepted roster"));
        }
        let mut state = header.state.clone();
        if state.status != SESSION_TERMINATED {
            state.status = status.clone();
        }
        state.updated_at = revision;
        replace_resumable_index(database, tx, swarm_key, Some(&header.state), Some(&state))?;
        database.entity_put(
            tx,
            session_state_key(tx, swarm_key)?,
            encode(&state, "swarm session state")?,
        )?;
    }
    bounded_response(&json!({"saved":true, "updated_at":revision}))
}

/// Exact `swarm.session.terminate` (run_id fenced). Mirrors the SQL exact path.
pub(super) fn session_terminate_exact(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let p = &request.payload;
    let swarm_key = required_text(p, "swarm_key", MAX_SWARM_KEY_CHARACTERS)?;
    let run = required_text(p, "run_id", 4096)?;
    let now = required_u64(p, "now_ms")?;
    let Some(header) = session_header(database, tx, swarm_key)? else {
        return bounded_response(&json!({"changed":false}));
    };
    if header.document.task_id != run {
        return bounded_response(&json!({"changed":false}));
    }
    let receipt = lifecycle_row(database, tx, run, None)?;
    let epoch = p
        .get("checkpoint_writer_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if epoch
        != receipt
            .as_ref()
            .and_then(|r| r.get("checkpoint_writer_epoch"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    {
        return bounded_response(&json!({"changed":false}));
    }
    let mut changed = false;
    if header.state.status == SESSION_RUNNING {
        let mut state = header.state.clone();
        state.status = SESSION_TERMINATED.to_owned();
        state.updated_at = now.max(header.state.updated_at + 1);
        replace_resumable_index(database, tx, swarm_key, Some(&header.state), Some(&state))?;
        database.entity_put(
            tx,
            session_state_key(tx, swarm_key)?,
            encode(&state, "swarm session state")?,
        )?;
        changed = true;
    }
    bounded_response(&json!({"changed":changed}))
}
