//! Transactional file-publication approval and lease-fenced effect receipts.

use super::*;
use crate::generated_project_dispatch_storage as dispatch;
use crate::{versioned_document, worker_job};
use tofu_contracts::assignment_publication::{
    authorize_file_publication, AssignmentPublication, Progress, Submission, JOB_KIND,
    PROGRESS_FIELD, SUBMISSION_FIELD, WORKSPACE_PUBLICATION_FIELD as FIELD,
};
use tofu_contracts::project_dispatch::{segmented_ready, DispatchDocument};

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn document(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    execution: &AssignmentPublication,
) -> io::Result<(DispatchDocument, String)> {
    let project = format!(
        "{}:{}",
        execution.owner,
        digest(execution.project_path.as_bytes())
    );
    let hashed = digest(execution.assignment_id.as_bytes());
    let mut get = |namespace, key: &str| -> io::Result<Value> {
        let entity =
            versioned_document::record_key(tx.tenant_id(), execution.owner, namespace, key)?;
        versioned_document::get(database, tx, &entity, namespace, key)?
            .map(|bytes| decode(&bytes, "project publication approval"))
            .transpose()
            .map(|value| value.unwrap_or(Value::Null))
    };
    let direct = get(
        dispatch::DOCUMENTS,
        &format!("{project}:assignments:{}", execution.assignment_id),
    )?;
    let segmented = get(
        dispatch::DOCUMENTS,
        &format!("{project}:assignments:{hashed}"),
    )?;
    let doc =
        DispatchDocument::resolve_envelopes(&execution.assignment_id, &hashed, direct, segmented)
            .map_err(|_| conflict("File publication assignment is ambiguous"))?
            .ok_or_else(|| conflict("File publication assignment is missing"))?;
    if doc.is_segmented() && !segmented_ready(&get(dispatch::HEADS, &project)?["value"]) {
        return Err(conflict("File publication migration is incomplete"));
    }
    Ok((doc, project))
}

fn has_execution(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    execution: &AssignmentPublication,
) -> io::Result<bool> {
    let turn = crate::turn::get_with_projection(
        database,
        tx,
        &execution.conversation_id,
        &execution.turn_id,
        false,
        None,
    )?;
    let attempt = crate::turn::attempt_get_with_config(database, tx, &execution.attempt_id, true)?;
    let (Some(turn), Some(attempt)) = (turn, attempt) else {
        return Ok(false);
    };
    Ok(execution.matches_execution(
        &decode(&attempt, "file publication attempt")?,
        &decode(&turn, "file publication turn")?,
    ))
}

pub(super) fn submit(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let submission: Submission = serde_json::from_value(request.payload[SUBMISSION_FIELD].clone())
        .map_err(|_| invalid_input("Invalid file publication submission"))?;
    let execution = submission.execution;
    if !execution.valid(tx.owner_user_id()) || execution.durable_key(digest) != execution.job_id {
        return Err(invalid_input(
            "File publication escaped its submission scope",
        ));
    }
    let (mut doc, project) = document(database, tx, &execution)?;
    let old = required_workspace(
        database,
        tx,
        execution.owner,
        &execution.project_path,
        &execution.work_id,
    )?;
    let workspace = workspace_projection(&old);
    let mut origin = workspace["origin"].clone();
    if execution.matches_approval(doc.record())
        && execution.matches_workspace(&workspace)
        && origin[FIELD]["jobId"] == execution.job_id
    {
        return bounded_response(
            &json!({"ok":true,"jobId":execution.job_id,"phase":origin[FIELD]["phase"]}),
        );
    }
    if doc.version != submission.assignment_version
        || !execution.matches_reviewed_assignment(doc.record())
        || !execution.no_unsettled_effects(doc.record())
        || !execution.ready_workspace(&workspace)
        || origin.get(FIELD).is_some()
        || !has_execution(database, tx, &execution)?
    {
        return Err(conflict("The approved file publication changed"));
    }
    let now = request.now_ms as f64 / 1000.0;
    let approved = authorize_file_publication(
        doc.record(),
        execution.grant_revision as i64,
        execution.result_revision as i64,
        &execution.checkpoint_sha,
        &execution.owner.to_string(),
        now,
    )
    .map_err(conflict)?;
    *doc.record_mut() = approved;
    let logical_key = format!("{project}:assignments:{}", doc.storage_id);
    let key = versioned_document::record_key(
        tx.tenant_id(),
        execution.owner,
        dispatch::DOCUMENTS,
        &logical_key,
    )?;
    versioned_document::put(
        database,
        tx,
        versioned_document::PutRequest {
            key,
            namespace: dispatch::DOCUMENTS.into(),
            logical_key,
            value_json: serde_json::to_vec(doc.stored_value())
                .map_err(|_| invalid_data("Cannot encode file publication approval"))?,
            expected_version: Some(doc.version),
            updated_at_ms: request.now_ms,
        },
    )?;
    let payload = json!(execution);
    let job = &execution.job_id;
    worker_job::enqueue(
        database,
        tx,
        worker_job::EnqueueRequest {
            task_id: job.clone(),
            user_id: execution.owner,
            tenant_id: String::new(),
            task_kind: JOB_KIND.into(),
            request_digest: digest(
                json!({"tenantId":"","taskKind":JOB_KIND,"payload":payload})
                    .to_string()
                    .as_bytes(),
            ),
            payload,
            idempotency_key: job.clone(),
            priority: 100,
            available_at_ms: request.now_ms,
            now_ms: request.now_ms,
        },
    )?;
    origin[FIELD] = json!({"jobId":job,"phase":"queued"});
    origin["delivery"]["state"] = json!("pending");
    origin["delivery"]["reason"] = json!("");
    let mut next = old.clone();
    next.origin_raw = origin.to_string();
    next.updated_at = now;
    write_workspace(database, tx, Some(&old), &next)?;
    bounded_response(&json!({"ok":true,"jobId":job,"phase":"queued"}))
}

pub(super) fn advance(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let progress: Progress = serde_json::from_value(request.payload[PROGRESS_FIELD].clone())
        .map_err(|_| invalid_input("Invalid file publication progress"))?;
    let lease = &progress.lease;
    let owner = tx.owner_user_id();
    let job = worker_job::get(database, tx, &lease.job_id, owner)?
        .ok_or_else(|| conflict("File publication job is outside the worker scope"))?;
    let job: Value = decode(&job, "file publication job")?;
    let execution: AssignmentPublication = serde_json::from_value(job["payload"].clone())
        .map_err(|_| invalid_data("Invalid file publication job"))?;
    if !execution.valid(tx.owner_user_id())
        || execution.durable_key(digest) != lease.job_id
        || execution.job_id != lease.job_id
        || job["taskKind"] != JOB_KIND
    {
        return Err(conflict("File publication job escaped its owner"));
    }
    let proof: Value = decode(
        &worker_job::claim_state(
            database,
            tx,
            &lease.job_id,
            &lease.worker_id,
            lease.token,
            request.now_ms,
        )?,
        "file publication lease",
    )?;
    if proof["ok"] != true {
        return Err(conflict("File publication worker lease elapsed"));
    }
    let old = required_workspace(
        database,
        tx,
        execution.owner,
        &execution.project_path,
        &execution.work_id,
    )?;
    let workspace = workspace_projection(&old);
    let approved = if progress.receipt.is_none()
        && workspace["origin"][FIELD]["phase"] == "queued"
        && proof["cancelSequence"] == 0
    {
        let (doc, _) = document(database, tx, &execution)?;
        execution.matches_approval(doc.record())
            && execution.no_unsettled_effects(doc.record())
            && has_execution(database, tx, &execution)?
    } else {
        false
    };
    let Some(origin) = execution
        .advance_origin(
            &workspace,
            progress.receipt.as_ref(),
            approved,
            request.now_ms,
        )
        .map_err(conflict)?
    else {
        return bounded_response(&workspace);
    };
    let mut next = old.clone();
    next.origin_raw = origin.to_string();
    next.updated_at = request.now_ms as f64 / 1000.0;
    write_workspace(database, tx, Some(&old), &next)?;
    bounded_response(&workspace_projection(&next))
}
