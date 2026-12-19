//! Authoritative same-owner reservation and Router notice delivery.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io;
use tofu_contracts::coordinator_report::ReportScope;
use tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE;
use tofu_contracts::router_report_notice::{
    self, Delivery, Reservation, SteerWitness, JOB_KIND,
};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::conversation_header::TurnDefaults;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE;
use crate::semantic_executor::conflict_fence;
use crate::turn::{self, AppendSettledRequest, SteerCommitRequest};
use crate::versioned_document;
use crate::worker_job::{self, CompleteRequest, DeferRequest, EnqueueRequest, PublicationClaim};

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn invalid_binding() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Project report relay Router binding is invalid",
    )
}

fn unavailable_destination() -> io::Error {
    conflict_fence("Project report relay destination is unavailable")
}

/// Resolve the owner's current Global Router binding authoritatively from
/// durable state, independent of any optional per-attempt config key.
fn resolve_router_destination(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    source: &ReportScope,
) -> io::Result<Option<ReportScope>> {
    let owner = source.owner;
    let prefix = format!("{owner}:");
    let composite = versioned_document::record_composite_key(
        COORDINATION_BINDING_NAMESPACE,
        &prefix,
    )?;
    let (start, end) = EntityKey::prefix_range(
        tx.tenant_id(),
        owner,
        RECORD_DOCUMENT_NAMESPACE,
        &composite,
    )?;
    let raw = versioned_document::list(
        database,
        tx,
        &start,
        &end,
        COORDINATION_BINDING_NAMESPACE,
        usize::MAX,
    )?;
    let rows: Value = serde_json::from_slice(&raw)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid Router binding list"))?;
    let mut explicit = Vec::new();
    let mut shaped = Vec::new();
    for row in rows.as_array().into_iter().flatten() {
        let key = row["key"].as_str().unwrap_or("");
        let version = row.get("version").and_then(Value::as_u64).unwrap_or(0);
        let binding = row.get("value").cloned().unwrap_or(Value::Null);
        let project_path = binding
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or("");
        let conv_id = binding
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let settings = if conv_id.is_empty() {
            None
        } else {
            crate::conversation_header::sync_header(database, tx, conv_id)?
                .map(|(_, settings)| Value::Object(settings))
        };
        if !router_report_notice::is_global_router_binding(
            &binding,
            settings.as_ref(),
            project_path,
            owner,
        ) {
            continue;
        }
        if project_path.is_empty()
            || conv_id.is_empty()
            || version == 0
            || key != format!("{owner}:{}", digest(project_path))
            || binding.get("user_id").and_then(Value::as_u64) != Some(owner)
        {
            return Err(invalid_binding());
        }
        if conv_id == source.coordinator_id || project_path == source.project_path {
            continue;
        }
        let destination = ReportScope {
            owner,
            project_path: project_path.to_owned(),
            coordinator_id: conv_id.to_owned(),
            binding_revision: version,
        };
        if binding
            .get("availability")
            .is_some_and(|availability| availability != "available")
            || !settings
                .as_ref()
                .is_some_and(|settings| destination.matches_conversation_settings(settings))
        {
            return Err(unavailable_destination());
        }
        let marked = binding
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|role| role.eq_ignore_ascii_case("global_router_l0"))
            || settings
                .as_ref()
                .is_some_and(router_report_notice::settings_mark_global_router);
        if marked {
            explicit.push(destination);
        } else {
            shaped.push(destination);
        }
    }
    let candidates = if !explicit.is_empty() { explicit } else { shaped };
    match candidates.len() {
        0 => Ok(None),
        1 => Ok(candidates.into_iter().next()),
        _ => Err(conflict_fence("Project report relay destination is ambiguous")),
    }
}

fn steer_running_router(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    reservation: &Reservation,
    command: &str,
    text: &str,
    now_ms: u64,
) -> io::Result<()> {
    let conversation = &reservation.destination.coordinator_id;
    let Some((attempt, turn)) =
        turn::dispatchable_index::single_live_main_attempt(database, tx, conversation)?
    else {
        return Ok(());
    };
    let task = format!("conversation-attempt:{attempt}");
    let config = turn::current_main_attempt_config(
        database,
        tx,
        conversation,
        &turn,
        &attempt,
        &task,
        Some("conversation_executor"),
    )?;
    if !config
        .as_ref()
        .is_some_and(|config| reservation.matches_running_router(config))
        || !worker_job::has_live_router_attempt_job(
            database,
            tx,
            &task,
            conversation,
            &turn,
            &attempt,
        )?
    {
        return Ok(());
    }
    turn::steer_commit(
        database,
        tx,
        &SteerCommitRequest {
            conversation_id: conversation.clone(),
            attempt_id: attempt,
            command_id: command.to_owned(),
            text: text.to_owned(),
            images: Vec::new(),
            author: None,
            router_report_notice: SteerWitness::for_text(&reservation.source, text, digest),
            updated_at_ms: now_ms,
            committed_at_ms: now_ms,
        },
    )?;
    Ok(())
}

pub(crate) fn reserve(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    scope: &ReportScope,
    report_turn: &str,
    _config: &Value,
    now_ms: u64,
) -> io::Result<()> {
    let Some(destination) = resolve_router_destination(database, tx, scope)? else {
        return Ok(());
    };
    let Some(reservation) = Reservation::from_destination(scope, report_turn, destination) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Project report relay reservation is invalid",
        ));
    };
    let task = reservation.task_id(digest);
    let payload = serde_json::to_value(&reservation)?;
    let request_digest = digest(&payload.to_string());
    let user_id = tx.owner_user_id();
    let tenant_id = tx.tenant_id().to_string();
    worker_job::enqueue(
        database,
        tx,
        EnqueueRequest {
            task_id: task.clone(),
            user_id,
            tenant_id,
            task_kind: JOB_KIND.into(),
            payload,
            idempotency_key: task,
            request_digest,
            priority: 100,
            available_at_ms: now_ms,
            now_ms,
        },
    )?;
    Ok(())
}

pub(crate) fn deliver(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Delivery,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let refused = || conflict_fence("Router report reservation does not match the live Worker");
    let claim = PublicationClaim::parse(Some(&json!(request.worker_claim)))?.ok_or_else(refused)?;
    let job = worker_job::require_router_notice_job(database, tx, &request.task_id, &claim)?;
    let reservation: Reservation = serde_json::from_value(job["payload"].clone())?;
    if !reservation.valid(tx.owner_user_id()) || reservation.task_id(digest) != request.task_id {
        return Err(refused());
    }
    if let Some(quiet_until) = request.quiet_until_ms {
        let quiet_until = quiet_until.max(now_ms);
        let deferred = worker_job::defer(
            database,
            tx,
            DeferRequest {
                task_id: &request.task_id,
                worker_id: &request.worker_claim.worker_id,
                fence: request.worker_claim.fencing_token,
                now_ms,
                available_at_ms: quiet_until,
                automation_clock: false,
                replay_cursor: job["replayCursor"].as_u64().unwrap_or(0),
                observed_cancel_sequence: job["cancelSequence"].as_u64().unwrap_or(0),
                observed_wake_sequence: job["wakeSequence"].as_u64().unwrap_or(0),
            },
        )?;
        if serde_json::from_slice::<Value>(&deferred)?["ok"] != true {
            return Err(refused());
        }
        return Ok(serde_json::to_vec(
            &json!({"outcome":"held","availableAtMs":quiet_until}),
        )?);
    }
    let result = if crate::coordinator_report_publication::scope_is_current(
        database,
        tx,
        &reservation.destination,
    )? {
        let source = crate::turn::get(
            database,
            tx,
            &reservation.source.coordinator_id,
            &reservation.report_turn_id,
        )?;
        match source {
            Some(bytes) => {
                let turn: Value = serde_json::from_slice(&bytes)?;
                let projection = reservation.notice_projection(&turn).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Stored report does not match the Router reservation",
                    )
                })?;
                crate::turn::append_settled_with_receipt_proof(
                    database,
                    tx,
                    &AppendSettledRequest {
                        conversation_id: reservation.destination.coordinator_id.clone(),
                        actor: "human".into(),
                        status: "completed".into(),
                        projection_json: serde_json::to_vec(&projection)?,
                        projection_timestamp: None,
                        settlement_json:
                            br#"{"outcome":"completed","cause":"ingested","resumeOptions":[]}"#
                                .to_vec(),
                        lane_id: "main".into(),
                        command_id: request.task_id.clone(),
                        kind: "router_report_notice".into(),
                        run_id: String::new(),
                        turn_id: request.task_id.clone(),
                        attempt_id: None,
                        created_at_ms: now_ms,
                        committed_at_ms: now_ms,
                        defaults: TurnDefaults {
                            allow_create: false,
                            title: String::new(),
                            settings_json: b"{}".to_vec(),
                            created_at_ms: now_ms,
                        },
                    },
                )?;
                let text = projection["content"].as_str().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Router notice content is missing",
                    )
                })?;
                steer_running_router(database, tx, &reservation, &request.task_id, text, now_ms)?;
                json!({"outcome":"delivered","turnId":request.task_id})
            }
            None => json!({"outcome":"source_missing"}),
        }
    } else {
        json!({"outcome":"destination_changed"})
    };
    let completed = worker_job::complete_job(
        database,
        tx,
        CompleteRequest {
            task_id: &request.task_id,
            worker_id: &request.worker_claim.worker_id,
            fence: request.worker_claim.fencing_token,
            now_ms,
            terminal_status: "succeeded",
            result_ref: result["turnId"].as_str().unwrap_or(""),
            replay_cursor: 0,
            error: json!({}),
        },
    )?;
    if serde_json::from_slice::<Value>(&completed)?["ok"] != true {
        return Err(refused());
    }
    Ok(serde_json::to_vec(&result)?)
}
