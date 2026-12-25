//! Publish a live Coordinator's report, attachments and attention head in one SQL transaction.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_report::{self, Publication, ReportScope};
use tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE;

use crate::error::{fail, OpResult};
use crate::ops::project_dispatch::{record_get, record_put};
use crate::payload::Payload;
use crate::session::Session;

const DENIED: &str = "Report publication requires the current bound Coordinator attempt";

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

pub(super) fn locked_record(session: &Session<'_>, namespace: &str, key: &str) -> OpResult<Value> {
    session.lock_key("record", &format!("{namespace}:{key}"))?;
    record_get(session, namespace, key)
}

fn create_files(session: &Session<'_>, report: &Publication, report_turn: &str) -> OpResult<Vec<Value>> {
    let now = super::core::now_ms();
    report
        .files
        .iter()
        .map(|file| {
            let id = digest(&format!("{report_turn}\0{}", file.path));
            let input = json!({
                "user_id": report.scope.owner, "artifact_id": format!("report-file-{}", &id[..48]),
                "conv_id": report.scope.coordinator_id, "task_id": report.task_id, "msg_id": report_turn,
                "source": "response_file", "format": file.stored_format(),
                "title": file.info["filename"], "content": file.content,
                "meta": file.metadata(report.scope.owner), "created_at": now,
            });
            let artifact = crate::ops::artifacts::artifact_create(
                session,
                input.as_object().expect("Coordinator file publication payload"),
            )?;
            file.receipt(&artifact["artifact"], report.scope.owner).map_or_else(
                || fail("database_conflict", "Report file collided with incompatible artifact evidence"),
                Ok,
            )
        })
        .collect()
}

pub(crate) fn require_scope(session: &Session<'_>, scope: &ReportScope) -> OpResult<()> {
    if !scope_is_current(session, scope)? {
        return fail("database_conflict", DENIED);
    }
    Ok(())
}

pub(super) fn scope_is_current(session: &Session<'_>, scope: &ReportScope) -> OpResult<bool> {
    let Ok(owner) = i64::try_from(scope.owner) else {
        return fail("database_protocol_error", "Invalid Coordinator owner");
    };
    let Some(row) = session.fetch_one_for_update(
        "SELECT settings_json FROM storage_conversations WHERE id=? AND user_id=?",
        &crate::params![&scope.coordinator_id, owner],
    )?
    else {
        return Ok(false);
    };
    if !scope.matches_conversation_settings(&crate::codec::load(row.get("settings_json"))?) {
        return Ok(false);
    }
    let binding_key = format!("{owner}:{}", digest(&scope.project_path));
    let binding = locked_record(session, COORDINATION_BINDING_NAMESPACE, &binding_key)?;
    Ok(scope.matches_binding(&binding["value"], binding["version"].as_u64().unwrap_or(0)))
}

pub(super) fn publish(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let report: Publication = serde_json::from_value(Value::Object(payload.clone()))
        .map_err(|_| crate::error::StorageError::protocol("Invalid Coordinator report publication"))?;
    if !report.valid() {
        return fail("database_protocol_error", "Invalid Coordinator report publication");
    }
    let scope = &report.scope;
    let Ok(owner) = i64::try_from(scope.owner) else {
        return fail("database_protocol_error", "Invalid Coordinator owner");
    };
    let conversation = &scope.coordinator_id;
    super::require_owner_publication_claim(
        session,
        &report.attempt_id,
        &report.task_id,
        owner,
        &json!(report.worker_claim),
    )?;
    let Some((config, _, _)) = super::current_main_attempt(
        session,
        owner,
        conversation,
        &report.turn_id,
        &report.attempt_id,
        &report.task_id,
    )?
    .filter(|(config, _, mode)| mode == "conversation_executor" && report.authorized_attempt(config)) else {
        return fail("database_conflict", DENIED);
    };
    require_scope(session, scope)?;
    if !report.valid_files(|bytes| format!("{:x}", Sha256::digest(bytes)), |data| STANDARD.decode(data).ok()) {
        return fail("database_protocol_error", "Invalid Coordinator report file snapshot");
    }
    let namespace = coordinator_report::head_namespace();
    let key = coordinator_report::head_key(scope.owner, &scope.project_path, digest);
    let head = locked_record(session, namespace, &key)?;
    let report_turn = report.report_turn_id(digest);
    let existing = super::read::turn_get(
        session,
        json!({
            "conversation_id":conversation, "user_id":owner, "turn_id":report_turn,
        })
        .as_object()
        .expect("Turn read payload"),
    )?;
    let (appended, files) = if existing.is_null() {
        let files = create_files(session, &report, &report_turn)?;
        let committed = super::append_settled_with_change(
            session,
            json!({
                "conversation_id":conversation, "user_id":owner, "turn_id":report_turn,
                "command_id":report_turn, "actor":"assistant", "kind":report.report_kind(),
                "projection":report.projection(),
                "config":report.file_config(&files, digest),
            })
            .as_object()
            .expect("Turn append payload"),
        )?;
        (Some(committed), files)
    } else {
        let ingest = existing["currentAttemptId"].as_str();
        let query = json!({"user_id": owner, "attempt_id": ingest, "include_execution_config": true});
        let attempt = super::read::attempt_get(session, query.as_object().expect("report ingest Attempt read"))?;
        if attempt.is_null() {
            return fail("database_integrity", "Missing Coordinator report ingest Attempt");
        }
        let Some(files) = report.replay_files(&attempt["config"], digest) else {
            return fail("database_conflict", "Report idempotency key conflicts with its original files");
        };
        (None, files)
    };
    let turn = appended.as_ref().map_or(&existing, |result| &result["value"]["turn"]);
    let Some(pointer) = report.pointer(turn, &report_turn) else {
        if appended.is_some() {
            return fail("database_integrity", "The appended Coordinator report Turn is invalid");
        }
        return fail("database_conflict", "Report idempotency key conflicts with its original message");
    };
    let change = report
        .advance_head(&head["value"], &pointer)
        .map_err(|message| crate::error::StorageError::new("database_integrity", message))?;
    let receipt = report.receipt_with_files(&report_turn, files);
    if let Some(mut committed) = appended {
        let Some(value) = change else {
            return fail("database_integrity", coordinator_report::INVALID_HEAD);
        };
        let version = head["version"].as_i64().unwrap_or(0);
        record_put(session, namespace, &key, version, &value)?;
        super::router_report_notice::reserve(session, scope, &report_turn, &config)?;
        committed["value"] = receipt;
        return Ok(committed);
    } else if change.is_some() {
        return fail("database_integrity", coordinator_report::INVALID_HEAD);
    }
    Ok(receipt)
}
