//! Fenced Coordinator deadline reservations and atomic scheduled Turn delivery.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io;
use tofu_contracts::coordinator_board as board;
use tofu_contracts::coordinator_deadline::{
    self as deadline, Delivery, Job, ProposedWake, Recovery, JOB_KIND,
};
use tofu_contracts::coordinator_report::ReportScope;
use tofu_contracts::utc::format_utc_iso8601;

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::conversation_header::TurnDefaults;
use crate::scheduler::{self, Request as Scheduler};
use crate::semantic_executor::{conflict_fence, scheduler_create_document};
use crate::turn::CreatePairRequest;
use crate::worker_job::{self, CompleteRequest, DeferRequest, EnqueueRequest, PublicationClaim};

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn invalid() -> io::Error {
    conflict_fence("The Coordinator deadline differs from its owned board or schedule")
}

pub(crate) fn require_due_witness(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    proposal: &ProposedWake,
    now_ms: u64,
) -> io::Result<()> {
    use crate::coordinator_board::get;
    use crate::generated_project_dispatch_storage::DOCUMENTS;

    let witness = &proposal.witness;
    let scope = &witness.scope;
    let changed = || conflict_fence("Coordinator continuation due evidence changed");
    if !crate::coordinator_report_publication::scope_is_current(database, tx, scope)? {
        return Err(changed());
    }
    let (head, version) = get(
        database,
        tx,
        board::namespace(),
        &board::head_key(scope, digest),
    )?;
    if !witness.matches_board(&head, version, now_ms) {
        return Err(changed());
    }
    let project = format!("{}:{}", scope.owner, digest(&scope.project_path));
    let source_key = format!(
        "{project}:assignments:{}",
        digest(&witness.source_assignment_id)
    );
    let settlement_key = format!(
        "{project}:settlements:{}",
        digest(&witness.source_attempt_id)
    );
    let (source, _) = get(database, tx, DOCUMENTS, &source_key)?;
    let (settlement, _) = get(database, tx, DOCUMENTS, &settlement_key)?;
    if !settlement.is_null() || !proposal.source_matches(&source["record"]) {
        return Err(changed());
    }
    Ok(())
}

fn schedule(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: Scheduler,
) -> io::Result<Value> {
    scheduler::execute(database, tx, &request)?
        .map(|raw| serde_json::from_slice(&raw).map_err(Into::into))
        .unwrap_or(Ok(Value::Null))
}

pub(crate) fn reserve(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    scope: &ReportScope,
    head: &Value,
    model: &str,
    now_ms: u64,
) -> io::Result<()> {
    reserve_at(database, tx, scope, head, model, now_ms, 0)
}

fn reserve_at(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    scope: &ReportScope,
    head: &Value,
    model: &str,
    now_ms: u64,
    scheduled_at: u64,
) -> io::Result<()> {
    let Some(due_ms) = deadline::next(head).ok_or_else(invalid)? else {
        return Ok(());
    };
    let job = Job::new(scope, due_ms, model).ok_or_else(invalid)?;
    let id = job.id(digest);
    let row = schedule(
        database,
        tx,
        Scheduler::Get {
            task_id: id.clone(),
        },
    )?;
    if !row.is_null() {
        if !job.matches_scheduler(&row) {
            return Err(invalid());
        }
        let stored = worker_job::get(database, tx, &id, scope.owner)?.ok_or_else(invalid)?;
        let stored: Value = serde_json::from_slice(&stored)?;
        if stored["taskKind"] != JOB_KIND
            || stored["payload"]["scope"] != json!(scope)
            || stored["payload"]["minute_ms"] != job.minute_ms
        {
            return Err(invalid());
        }
        return Ok(());
    }
    let schedule_at = job.minute_ms.max(scheduled_at);
    let mut payload = job.scheduler_row(&id, now_ms);
    if schedule_at != job.minute_ms {
        payload["schedule"] = json!(job.schedule(schedule_at));
    }
    let document = scheduler_create_document(
        payload.as_object().expect("deadline scheduler row"),
        &id,
        scope.owner,
    )
    .map_err(|_| invalid())?;
    schedule(
        database,
        tx,
        Scheduler::Create {
            task_id: id.clone(),
            document,
            updated_at_ms: now_ms,
        },
    )?;
    let payload = serde_json::to_value(&job)?;
    let tenant_id = tx.tenant_id().to_string();
    worker_job::enqueue(
        database,
        tx,
        EnqueueRequest {
            task_id: id.clone(),
            user_id: scope.owner,
            tenant_id,
            task_kind: JOB_KIND.into(),
            request_digest: digest(&payload.to_string()),
            payload,
            idempotency_key: id,
            priority: 100,
            available_at_ms: schedule_at.max(now_ms),
            now_ms,
        },
    )?;
    Ok(())
}

pub(crate) fn recover(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Recovery,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let task_id = &request.task_id;
    let row = schedule(
        database,
        tx,
        Scheduler::Get {
            task_id: task_id.clone(),
        },
    )?;
    let unchanged = || Ok(br#"{"changed":false}"#.to_vec());
    let Some((scope, scheduled_at)) = deadline::retained_schedule(&row, tx.owner_user_id(), digest)
    else {
        return unchanged();
    };
    if !crate::coordinator_report_publication::scope_is_current(database, tx, &scope)? {
        return unchanged();
    }
    let (head, _) = crate::coordinator_board::get(
        database,
        tx,
        board::namespace(),
        &board::head_key(&scope, digest),
    )?;
    if head["scope"] != json!(scope) {
        return unchanged();
    }
    let Some((_, settings)) =
        crate::conversation_header::sync_header(database, tx, &scope.coordinator_id)?
    else {
        return unchanged();
    };
    let settings = Value::Object(settings);
    let model = deadline::recovery_model(&settings, &request.default_model);
    reserve_at(database, tx, &scope, &head, model, now_ms, scheduled_at)?;
    let updated = json!({"enabled":0, "updated_at":format_utc_iso8601((now_ms / 1000) as i64)});
    schedule(
        database,
        tx,
        Scheduler::Update {
            task_id: task_id.clone(),
            updates: updated
                .as_object()
                .expect("retained deadline update")
                .clone(),
            updated_at_ms: now_ms,
        },
    )?;
    Ok(br#"{"changed":true}"#.to_vec())
}

pub(crate) fn deliver(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    delivery: &Delivery,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let task = &delivery.task_id;
    let proof =
        PublicationClaim::parse(Some(&json!(delivery.worker_claim)))?.ok_or_else(invalid)?;
    let claimed = worker_job::require_coordinator_deadline_job(database, tx, task, &proof)?;
    let job: Job = serde_json::from_value(claimed["payload"].clone())?;
    let scope = &job.scope;
    if !job.valid()
        || scope.owner != tx.owner_user_id()
        || job.id(digest) != *task
        || job.minute_ms > now_ms
    {
        return Err(invalid());
    }
    let row = schedule(
        database,
        tx,
        Scheduler::Get {
            task_id: task.clone(),
        },
    )?;
    if !row.is_null() && !job.matches_scheduler(&row) {
        return Err(invalid());
    }
    let current = crate::coordinator_report_publication::scope_is_current(database, tx, scope)?
        && (row["enabled"] == true || row["enabled"] == 1);
    let (mut head, version) = if current {
        crate::coordinator_board::get(
            database,
            tx,
            board::namespace(),
            &board::head_key(scope, digest),
        )?
    } else {
        (Value::Null, 0)
    };
    let pending = if head["scope"] == json!(scope) {
        deadline::pending(&head).ok_or_else(invalid)?
    } else {
        Vec::new()
    };
    let due: Vec<_> = pending
        .iter()
        .copied()
        .filter(|(_, at)| *at <= now_ms)
        .collect();
    let result = if due.is_empty() {
        json!({"outcome":"no_due_commitment"})
    } else {
        let conversation = &scope.coordinator_id;
        if crate::turn::lane_has_live_attempt(database, tx, conversation, "main")?
            || crate::queue::contains_kind(database, tx, conversation, "real")?
        {
            return defer(database, tx, delivery, &claimed, now_ms);
        }
        let (command, input) = deadline::notice(&head, &due, scope.owner, conversation, digest);
        let identifier = |part| format!("{command}:{part}");
        let pair = CreatePairRequest {
            automation_agent: None,
            project_birth: None,
            require_new_conversation: false,
            dispatch_worker: true,
            dispatch_principal: Some((job.principal(None), String::new())),
            conversation_id: conversation.clone(),
            command_id: command.clone(),
            dispatch_mode: "conversation_executor".into(),
            lane_id: "main".into(),
            input_actor: "virtual_user".into(),
            output_actor: "assistant".into(),
            input_projection: input
                .as_object()
                .expect("deadline notice projection")
                .clone(),
            input_presentation_id: identifier("input"),
            output_presentation_id: identifier("output"),
            input_kind: "input".into(),
            output_kind: "reply".into(),
            run_id: String::new(),
            config: job.reply_config(),
            parent_turn_id: None,
            require_lane_idle: true,
            require_parent_is_lane_tail: false,
            expected_parent_projection_revision: None,
            expected_conversation_revision: None,
            require_parent_not_stopped: false,
            reject_if_human_queued: true,
            input_turn_id: identifier("in"),
            output_turn_id: identifier("out"),
            input_attempt_id: Some(identifier("input-attempt")),
            output_attempt_id: identifier("attempt"),
            queue_binding: None,
            created_at_ms: now_ms,
            committed_at_ms: now_ms,
            defaults: TurnDefaults {
                allow_create: false,
                title: String::new(),
                settings_json: b"{}".to_vec(),
                created_at_ms: now_ms,
            },
        };
        let published: Value =
            serde_json::from_slice(&crate::turn::create_pair(database, tx, &pair)?)?;
        if published["aborted"] == true {
            return defer(database, tx, delivery, &claimed, now_ms);
        }
        if published["attempt"]["attemptId"] != pair.output_attempt_id
            || !deadline::matches_notice(&published["submittedTurn"], &input)
        {
            return Err(invalid());
        }
        deadline::mark_started(&mut head, &due, now_ms, &command);
        crate::coordinator_board::put(
            database,
            tx,
            board::namespace(),
            board::head_key(scope, digest),
            version,
            &head,
            now_ms,
        )?;
        tx.note_conversation_watch_hint(conversation.clone());
        json!({"outcome":"started","turnId":pair.output_turn_id,"taskId":published["attempt"]["taskId"]})
    };
    if head["scope"] == json!(scope) {
        reserve(database, tx, scope, &head, &job.model, now_ms)?;
    }
    if !row.is_null() {
        let now = format_utc_iso8601((now_ms / 1000) as i64);
        let updates = json!({"enabled":0,"last_run":now,"updated_at":now,"last_result":result["outcome"],"last_execution_task_id":result["taskId"].as_str().unwrap_or_default()});
        schedule(
            database,
            tx,
            Scheduler::Update {
                task_id: task.clone(),
                updates: updates
                    .as_object()
                    .expect("scheduler result update")
                    .clone(),
                updated_at_ms: now_ms,
            },
        )?;
    }
    let completion: Value = serde_json::from_slice(&worker_job::complete(
        database,
        tx,
        CompleteRequest {
            task_id: task,
            worker_id: &proof.worker_id,
            fence: proof.fencing_token,
            now_ms,
            terminal_status: "succeeded",
            result_ref: result["turnId"].as_str().unwrap_or_default(),
            replay_cursor: claimed["replayCursor"].as_u64().unwrap_or(0),
            error: json!({}),
        },
    )?)?;
    if completion["ok"] != true {
        return Err(invalid());
    }
    Ok(serde_json::to_vec(&result)?)
}

fn defer(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    delivery: &Delivery,
    job: &Value,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let next = deadline::minute(now_ms.checked_add(1).ok_or_else(invalid)?).ok_or_else(invalid)?;
    let saved: Value = serde_json::from_slice(&worker_job::defer(
        database,
        tx,
        DeferRequest {
            task_id: &delivery.task_id,
            worker_id: &delivery.worker_claim.worker_id,
            fence: delivery.worker_claim.fencing_token,
            now_ms,
            available_at_ms: next,
            automation_clock: false,
            replay_cursor: job["replayCursor"].as_u64().unwrap_or(0),
            observed_cancel_sequence: job["cancelSequence"].as_u64().unwrap_or(0),
            observed_wake_sequence: job["wakeSequence"].as_u64().unwrap_or(0),
        },
    )?)?;
    if saved["ok"] != true {
        return Err(invalid());
    }
    Ok(serde_json::to_vec(
        &json!({"outcome":"deferred","availableAtMs":next}),
    )?)
}
