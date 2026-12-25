//! Owner-scoped assignment approval and file-delivery effects in SQL.

use super::*;
use crate::ops::{project_dispatch, turns::read, worker_jobs};
use sha2::{Digest, Sha256};
use tofu_contracts::assignment_publication::{
    authorize_file_publication, AssignmentPublication, Progress, Submission, JOB_KIND, PROGRESS_FIELD,
    SUBMISSION_FIELD, WORKSPACE_PUBLICATION_FIELD as FIELD,
};
use tofu_contracts::project_dispatch::{segmented_ready, DispatchDocument};

const DOCUMENTS: &str = "project.dispatch.documents.v2";
const HEADS: &str = "project.dispatch.heads.v2";

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn document(session: &Session<'_>, execution: &AssignmentPublication) -> OpResult<(DispatchDocument, String)> {
    let project = format!("{}:{}", execution.owner, digest(execution.project_path.as_bytes()));
    let hashed = digest(execution.assignment_id.as_bytes());
    let direct = format!("{project}:assignments:{}", execution.assignment_id);
    let segmented = format!("{project}:assignments:{hashed}");
    for key in [&direct, &segmented] {
        session.lock_key("record", &format!("{DOCUMENTS}:{key}"))?;
    }
    let doc = DispatchDocument::resolve_envelopes(
        &execution.assignment_id,
        &hashed,
        project_dispatch::record_get(session, DOCUMENTS, &direct)?,
        project_dispatch::record_get(session, DOCUMENTS, &segmented)?,
    )
    .map_err(|_| conflict("File publication assignment is ambiguous"))?
    .ok_or_else(|| conflict("File publication assignment is missing"))?;
    if doc.is_segmented() && !segmented_ready(&project_dispatch::record_get(session, HEADS, &project)?["value"]) {
        return Err(conflict("File publication migration is incomplete"));
    }
    Ok((doc, project))
}

fn has_execution(session: &Session<'_>, execution: &AssignmentPublication) -> OpResult<bool> {
    let turn_payload = json!({"user_id":execution.owner,"conversation_id":execution.conversation_id,
        "turn_id":execution.turn_id,"include_projection":false});
    let attempt_payload =
        json!({"user_id":execution.owner,"attempt_id":execution.attempt_id,"include_execution_config":true});
    let turn = read::turn_get(session, turn_payload.as_object().expect("Turn read payload"))?;
    let attempt = read::attempt_get(session, attempt_payload.as_object().expect("Attempt read payload"))?;
    Ok(execution.matches_execution(&attempt, &turn))
}

fn write_origin(
    session: &Session<'_>,
    row: &Row,
    execution: &AssignmentPublication,
    origin: &Value,
    now: f64,
) -> OpResult<()> {
    upsert_meta(
        session,
        execution.owner as i64,
        &execution.project_path,
        &execution.work_id,
        &origin.to_string(),
        now,
    )?;
    session.execute("UPDATE integration_workspaces SET updated_at = ? WHERE id = ?", &params![now, row.int("id")?])?;
    Ok(())
}

fn workspace(session: &Session<'_>, execution: &AssignmentPublication) -> OpResult<Row> {
    let owner = execution.owner as i64;
    let project = &execution.project_path;
    let work = &execution.work_id;
    session.lock_key("integration.workspace", &format!("{owner}|{project}|{work}"))?;
    required_workspace(session, owner, project, work)
}

pub(super) fn submit(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let submission: Submission = serde_json::from_value(payload[SUBMISSION_FIELD].clone())
        .map_err(|_| protocol("Invalid file publication submission"))?;
    let execution = submission.execution;
    let owner = integer(payload, "user_id", 1)? as u64;
    let now = number(payload, "now")?;
    if !execution.valid(owner) || execution.durable_key(digest) != execution.job_id {
        return Err(protocol("File publication escaped its submission scope"));
    }
    let (mut doc, project) = document(session, &execution)?;
    let row = workspace(session, &execution)?;
    let view = row_document(&row)?;
    let mut origin = view["origin"].clone();
    if execution.matches_approval(doc.record())
        && execution.matches_workspace(&view)
        && origin[FIELD]["jobId"] == execution.job_id
    {
        return Ok(json!({"ok":true,"jobId":execution.job_id,"phase":origin[FIELD]["phase"]}));
    }
    if doc.version != submission.assignment_version
        || !execution.matches_reviewed_assignment(doc.record())
        || !execution.no_unsettled_effects(doc.record())
        || !execution.ready_workspace(&view)
        || origin.get(FIELD).is_some()
        || !has_execution(session, &execution)?
    {
        return Err(conflict("The approved file publication changed"));
    }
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
    project_dispatch::record_put(
        session,
        DOCUMENTS,
        &format!("{project}:assignments:{}", doc.storage_id),
        doc.version as i64,
        doc.stored_value(),
    )?;
    let job = &execution.job_id;
    let job_args = json!({"task_id":job,"user_id":owner,"tenant_id":"","task_kind":JOB_KIND,
        "idempotency_key":job,"payload":execution,"now_ms":(now * 1000.0).round() as i64});
    worker_jobs::worker_job_enqueue_owned(session, job_args.as_object().expect("Publication job payload"))?;
    origin[FIELD] = json!({"jobId":job,"phase":"queued"});
    origin["delivery"]["state"] = json!("pending");
    origin["delivery"]["reason"] = json!("");
    write_origin(session, &row, &execution, &origin, now)?;
    Ok(json!({"ok":true,"jobId":job,"phase":"queued"}))
}

pub(super) fn advance(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let progress: Progress = serde_json::from_value(payload[PROGRESS_FIELD].clone())
        .map_err(|_| protocol("Invalid file publication progress"))?;
    let owner = integer(payload, "user_id", 1)?;
    let now = number(payload, "now")?;
    let lease = &progress.lease;
    let job = worker_jobs::claimed_job(
        session,
        &lease.job_id,
        owner,
        &json!({
            "worker_id":lease.worker_id,"fencing_token":lease.token,
        }),
    )?;
    let execution: AssignmentPublication =
        serde_json::from_value(job["payload"].clone()).map_err(|_| protocol("Invalid file publication job"))?;
    if !execution.valid(owner as u64)
        || execution.durable_key(digest) != lease.job_id
        || execution.job_id != lease.job_id
        || job["taskKind"] != JOB_KIND
    {
        return Err(conflict("File publication job escaped its owner"));
    }
    let row = workspace(session, &execution)?;
    let view = row_document(&row)?;
    let approved =
        if progress.receipt.is_none() && view["origin"][FIELD]["phase"] == "queued" && job["cancelSequence"] == 0 {
            let (doc, _) = document(session, &execution)?;
            execution.matches_approval(doc.record())
                && execution.no_unsettled_effects(doc.record())
                && has_execution(session, &execution)?
        } else {
            false
        };
    let Some(origin) = execution
        .advance_origin(&view, progress.receipt.as_ref(), approved, (now * 1000.0).round() as u64)
        .map_err(conflict)?
    else {
        return Ok(view);
    };
    write_origin(session, &row, &execution, &origin, now)?;
    let mut fresh = view;
    fresh["origin"] = origin;
    fresh["updated_at"] = json!(now);
    Ok(fresh)
}
