//! One native writer transaction validates a live Coordinator and publishes its report.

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
    let Some((_, settings)) = crate::conversation_header::sync_header(database, tx, conversation)? else {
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
    )? else { return Ok(false); };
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
    )?.filter(|config| report.authorized_attempt(config)).ok_or_else(|| conflict_fence(DENIED))?;
    require_scope(database, tx, scope)?;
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
    let turn = match existing {
        Some(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| integrity("Invalid Coordinator report Turn"))?,
        None => {
            let bytes =
                crate::turn::append_settled_with_receipt_proof(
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
                )?
                .into_bytes();
            let result: Value = serde_json::from_slice(&bytes)
                .map_err(|_| integrity("Invalid appended Coordinator report Turn"))?;
            result["turn"].clone()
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
    Ok(serde_json::to_vec(&report.receipt(&report_turn))?)
}
