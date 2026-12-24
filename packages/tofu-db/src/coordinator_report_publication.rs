//! One native writer transaction validates a live Coordinator and publishes its report.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io;
use tofu_contracts::coordinator_report::{self, Publication, ReportScope};
use tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE;

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::conversation_header::TurnDefaults;
use crate::semantic_executor::conflict_fence;
use crate::turn::AppendSettledRequest;
use crate::versioned_document::{self, PutRequest};
use crate::worker_job::PublicationClaim;

const DENIED: &str = "Report publication requires the current bound Coordinator attempt";

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn integrity(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn create_files(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    report: &Publication,
    report_turn: &str,
    now_ms: u64,
) -> io::Result<Vec<Value>> {
    report
        .files
        .iter()
        .map(|file| {
            let id = digest(&format!("{report_turn}\0{}", file.path));
            let created = crate::artifact::create(
                database,
                tx,
                crate::artifact::CreateRequest {
                    artifact_id: format!("report-file-{}", &id[..48]),
                    conv_id: report.scope.coordinator_id.clone(),
                    task_id: report.task_id.clone(),
                    msg_id: report_turn.to_owned(),
                    source: "response_file".into(),
                    source_ref: json!({}),
                    format: file.stored_format().to_owned(),
                    title: file.info["filename"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    content: file.content.clone(),
                    parent_id: String::new(),
                    meta: file.metadata(report.scope.owner),
                    created_at: now_ms,
                },
            )?;
            let artifact: Value = serde_json::from_slice(&created)?;
            file.receipt(&artifact["artifact"], report.scope.owner)
                .ok_or_else(|| {
                    conflict_fence("Report file collided with incompatible artifact evidence")
                })
        })
        .collect()
}

pub(crate) fn require_scope(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    scope: &ReportScope,
) -> io::Result<()> {
    if !scope_is_current(database, tx, scope)? {
        return Err(conflict_fence(DENIED));
    }
    Ok(())
}

pub(crate) fn scope_is_current(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    scope: &ReportScope,
) -> io::Result<bool> {
    let owner = tx.owner_user_id();
    let tenant = tx.tenant_id();
    let conversation = &scope.coordinator_id;
    if scope.owner != owner {
        return Ok(false);
    }
    let Some((_, settings)) = crate::conversation_header::sync_header(database, tx, conversation)?
    else {
        return Ok(false);
    };
    if !scope.matches_conversation_settings(&Value::Object(settings)) {
        return Ok(false);
    }
    let binding_key = format!("{owner}:{}", digest(&scope.project_path));
    let binding_entity = versioned_document::record_key(
        tenant,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key,
    )?;
    let Some((binding, binding_version)) = versioned_document::get_value_with_version(
        database,
        tx,
        &binding_entity,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key,
    )?
    else {
        return Ok(false);
    };
    let binding: Value =
        serde_json::from_slice(&binding).map_err(|_| integrity("Invalid Coordinator binding"))?;
    Ok(scope.matches_binding(&binding, binding_version))
}

pub(crate) fn publish(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    report: &Publication,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let scope = &report.scope;
    let owner = tx.owner_user_id();
    let tenant = tx.tenant_id();
    let conversation = &scope.coordinator_id;
    let proof = PublicationClaim::parse(Some(&json!(report.worker_claim)))?;
    crate::worker_job::require_conversation_publication_claim(
        database,
        tx,
        &report.attempt_id,
        &report.task_id,
        proof.as_ref(),
        false,
        false,
    )?;
    let config = crate::turn::current_main_attempt_config(
        database,
        tx,
        conversation,
        &report.turn_id,
        &report.attempt_id,
        &report.task_id,
        Some("conversation_executor"),
    )?
    .filter(|config| report.authorized_attempt(config))
    .ok_or_else(|| conflict_fence(DENIED))?;
    require_scope(database, tx, scope)?;
    if !report.valid_files(
        |bytes| format!("{:x}", Sha256::digest(bytes)),
        |data| STANDARD.decode(data).ok(),
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid Coordinator report file snapshot",
        ));
    }
    let namespace = coordinator_report::head_namespace();
    let logical_key = coordinator_report::head_key(owner, &scope.project_path, digest);
    let key = versioned_document::record_key(tenant, owner, namespace, &logical_key)?;
    let (head, version) = match versioned_document::get_value_with_version(
        database,
        tx,
        &key,
        namespace,
        &logical_key,
    )? {
        Some((value, version)) => (
            serde_json::from_slice(&value)
                .map_err(|_| integrity(coordinator_report::INVALID_HEAD))?,
            version,
        ),
        None => (Value::Null, 0),
    };
    let report_turn = report.report_turn_id(digest);
    let existing = crate::turn::get(database, tx, conversation, &report_turn)?;
    let appended = existing.is_none();
    let (turn, files) = match existing {
        Some(bytes) => {
            let turn: Value = serde_json::from_slice(&bytes)
                .map_err(|_| integrity("Invalid Coordinator report Turn"))?;
            let ingest = turn["currentAttemptId"]
                .as_str()
                .ok_or_else(|| integrity("Missing Coordinator report ingest Attempt"))?;
            let attempt = crate::turn::attempt_get_with_config(database, tx, ingest, true)?
                .ok_or_else(|| integrity("Missing Coordinator report ingest Attempt"))?;
            let attempt: Value = serde_json::from_slice(&attempt)?;
            let files = report
                .replay_files(&attempt["config"], digest)
                .ok_or_else(|| {
                    conflict_fence("Report idempotency key conflicts with its original files")
                })?;
            (turn, files)
        }
        None => {
            let files = create_files(database, tx, report, &report_turn, now_ms)?;
            let bytes =
                crate::turn::append_settled_with_config(
                    database,
                    tx,
                    &AppendSettledRequest {
                        conversation_id: conversation.clone(),
                        actor: "assistant".into(),
                        status: "completed".into(),
                        projection_json: serde_json::to_vec(&report.projection())?,
                        projection_timestamp: None,
                        settlement_json:
                            br#"{"outcome":"completed","cause":"ingested","resumeOptions":[]}"#
                                .to_vec(),
                        lane_id: "main".into(),
                        command_id: report_turn.clone(),
                        kind: report.report_kind(),
                        run_id: String::new(),
                        turn_id: report_turn.clone(),
                        attempt_id: Some(format!("{report_turn}:attempt")),
                        created_at_ms: now_ms,
                        committed_at_ms: now_ms,
                        defaults: TurnDefaults {
                            allow_create: false,
                            title: String::new(),
                            settings_json: b"{}".to_vec(),
                            created_at_ms: now_ms,
                        },
                    },
                    report.file_config(&files, digest),
                )?
                .into_bytes();
            let result: Value = serde_json::from_slice(&bytes)
                .map_err(|_| integrity("Invalid appended Coordinator report Turn"))?;
            (result["turn"].clone(), files)
        }
    };
    let pointer = report.pointer(&turn, &report_turn).ok_or_else(|| {
        conflict_fence("Report idempotency key conflicts with its original message")
    })?;
    let change = report.advance_head(&head, &pointer).map_err(integrity)?;
    if appended {
        let value = change.ok_or_else(|| integrity(coordinator_report::INVALID_HEAD))?;
        versioned_document::put(
            database,
            tx,
            PutRequest {
                key,
                namespace: namespace.to_owned(),
                logical_key,
                expected_version: Some(version),
                value_json: serde_json::to_vec(&value)?,
                updated_at_ms: now_ms,
            },
        )?;
        crate::router_report_delivery::reserve(database, tx, scope, &report_turn, &config, now_ms)?;
    } else if change.is_some() {
        return Err(integrity(coordinator_report::INVALID_HEAD));
    }
    Ok(serde_json::to_vec(
        &report.receipt_with_files(&report_turn, files),
    )?)
}

/// A report acknowledgement advances the durable Office projection without
/// writing a conversation-sync sequence. Publish only its conversation scope.
pub(crate) fn note_read_acknowledgement(
    database: &crate::authority::AuthorityDatabase,
    transaction: &mut crate::authority::AuthorityTransaction,
    key: &crate::entity::EntityKey,
    logical_key: &str,
    value_json: &[u8],
    expected_version: Option<u64>,
) -> std::io::Result<()> {
    let Ok(proposed) = serde_json::from_slice::<Value>(value_json) else {
        return Ok(());
    };
    let Ok(scope) = serde_json::from_value::<ReportScope>(proposed["scope"].clone()) else {
        return Ok(());
    };
    if scope.owner != transaction.owner_user_id()
        || scope.coordinator_id.is_empty()
        || scope.binding_revision == 0
        || coordinator_report::head_key(scope.owner, &scope.project_path, digest) != logical_key
        || proposed["readOrdinal"] != proposed["latest"]["ordinal"]
    {
        return Ok(());
    }
    let Some((retained, version)) = crate::versioned_document::get_value_with_version(
        database,
        transaction,
        key,
        coordinator_report::head_namespace(),
        logical_key,
    )?
    else {
        return Ok(());
    };
    let retained = serde_json::from_slice::<Value>(&retained)
        .map_err(|_| integrity(coordinator_report::INVALID_HEAD))?;
    if expected_version == Some(version)
        && coordinator_report::advances_read_pointer(&retained, &proposed)
    {
        transaction.note_conversation_watch_hint(scope.coordinator_id);
    }
    Ok(())
}
