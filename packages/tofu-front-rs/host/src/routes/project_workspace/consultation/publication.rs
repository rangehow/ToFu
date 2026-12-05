//! Exact file-delivery reads and explicit human publication admission.

use super::*;
use tofu_contracts::assignment_publication::{
    AssignmentPublication, Submission, JOB_CONTRACT, SUBMISSION_FIELD,
};
use tofu_project::delivery_verify_core::del_canonical_delivery;
use tofu_project::dispatch_changes_budget::{pub_project_delivery_view, pub_require_publishable};

pub(super) fn attempt_is_scoped(ctx: &Dispatch<'_>, row: &Value, attempt: &Value) -> bool {
    let admission = &attempt["config"]["_projectDispatchAdmission"];
    admission["assignmentId"] == row["id"]
        && admission["owner"] == ctx.principal.owner
        && admission["tenant"].as_str().unwrap_or_default()
            == ctx.principal.tenant.unwrap_or_default()
        && admission["projectPath"] == ctx.project
        && admission["revision"] == row["grant"]["revision"]
        && admission["recipientId"] == row["request"]["recipientId"]
}

pub(super) async fn read_workspace(
    ctx: &Dispatch<'_>,
    row: &Value,
    attempt: &Value,
) -> Result<Option<Value>, Error> {
    if row["request"]["profile"]["mode"] != "files" || ctx.principal.tenant.is_some() {
        return Ok(None);
    }
    let Some(task) = row["execution"]["taskId"]
        .as_str()
        .or_else(|| attempt["taskId"].as_str())
    else {
        return Ok(None);
    };
    let workspace = ctx
        .routes
        .query(
            "integration.workspace.get",
            object(json!({
                "user_id":ctx.principal.owner,"project_root":ctx.project,"task_id":task,
            })),
        )
        .await?;
    let binding = &workspace["origin"]["_projectDispatchAdmission"];
    if workspace["user_id"] != ctx.principal.owner
        || workspace["project_root"] != ctx.project
        || workspace["task_id"] != task
        || binding["assignmentId"] != row["id"]
        || binding["owner"] != ctx.principal.owner
        || binding["projectPath"] != ctx.project
        || binding["revision"] != row["grant"]["revision"]
        || binding["recipientId"] != row["request"]["recipientId"]
    {
        return Ok(None);
    }
    Ok(Some(workspace))
}

fn delivery(row: &Value, workspace: &Value) -> Value {
    let Some(task) = workspace["task_id"].as_str() else {
        return Value::Null;
    };
    let origin = &workspace["origin"];
    let receipt = &origin["delivery"];
    if !receipt.is_object() {
        return Value::Null;
    }
    pub_project_delivery_view(
        task,
        workspace,
        receipt,
        row,
        false,
        del_canonical_delivery(origin),
        false,
    )
}

pub(super) async fn view(
    ctx: &Dispatch<'_>,
    row: &Value,
    attempt: &Value,
    execution: &Value,
) -> Result<Value, Error> {
    let delivery = read_workspace(ctx, row, attempt)
        .await?
        .map_or(Value::Null, |workspace| delivery(row, &workspace));
    Ok(svc_build_view(
        row, execution, &delivery, None, None, false, false,
    ))
}

async fn submit(ctx: &Dispatch<'_>, input: &Map<String, Value>) -> Result<Value, Error> {
    let refused = || Error::Refused(RetryRefusal::InvalidRecord);
    let id = identity(&input["assignmentId"])?;
    let expected = positive_revision(&input["expectedRevision"])? as u64;
    let result = positive_revision(&input["resultRevision"])? as u64;
    let checkpoint = input["expectedCheckpointSha"]
        .as_str()
        .ok_or(Error::InvalidInput)?;
    if ctx.principal.tenant.is_some() {
        return Err(Error::Refused(RetryRefusal::Forbidden));
    }
    ctx.ensure_legacy_cutover().await?;
    let document = ctx.active_document("assignments", id).await?;
    let row = document.record();
    ctx.require_owner(row)?;
    let Some((attempt, turn)) = ctx.execution(row, true).await? else {
        return Err(refused());
    };
    if !attempt_is_scoped(ctx, row, &attempt) {
        return Err(refused());
    }
    let Some(workspace) = read_workspace(ctx, row, &attempt).await? else {
        return Err(refused());
    };
    let fields = |value: &Value| value.as_str().map(str::to_owned).ok_or_else(refused);
    let paths: Vec<String> =
        serde_json::from_value(row["request"]["profile"]["writePaths"].clone())
            .map_err(|_| refused())?;
    let write_paths = paths.iter().map(|path| json!(path)).collect::<Vec<_>>();
    if write_paths.iter().any(|path| {
        path != "." && tofu_project::dispatch_core::scope_relative(path, false).is_err()
    }) {
        return Err(refused());
    }
    let mut execution = AssignmentPublication {
        contract: JOB_CONTRACT.into(),
        job_id: String::new(),
        owner: ctx.principal.owner as u64,
        project_path: ctx.project.clone(),
        assignment_id: id.to_owned(),
        grant_revision: expected,
        result_revision: result,
        conversation_id: fields(&attempt["conversationId"])?,
        turn_id: fields(&attempt["turnId"])?,
        attempt_id: fields(&attempt["attemptId"])?,
        executor_task_id: fields(&attempt["taskId"])?,
        workspace_id: workspace["id"].as_u64().ok_or_else(refused)?,
        work_id: fields(&workspace["task_id"])?,
        base_sha: fields(&workspace["base_sha"])?,
        checkpoint_sha: checkpoint.to_owned(),
        write_paths: paths,
    };
    execution.job_id = execution.durable_key(|bytes| format!("{:x}", Sha256::digest(bytes)));
    if !execution.valid(execution.owner)
        || !execution.matches_reviewed_assignment(row)
        || !execution.matches_workspace(&workspace)
        || !execution.matches_execution(&attempt, &turn)
        || !execution.no_unsettled_effects(row)
    {
        return Err(refused());
    }
    let queued =
        &workspace["origin"][tofu_contracts::assignment_publication::WORKSPACE_PUBLICATION_FIELD];
    let exec = execution_view(&attempt, &turn);
    if execution.matches_approval(row) && queued["jobId"] == execution.job_id {
        return view(ctx, row, &attempt, &exec).await;
    }
    let view_before = svc_build_view(
        row,
        &exec,
        &delivery(row, &workspace),
        None,
        None,
        false,
        false,
    );
    tofu_project::deep_retire_core::pd_svc_validate_publish_precheck(
        &view_before,
        &json!(result),
        Some(checkpoint),
    )
    .map_err(|_| refused())?;
    pub_require_publishable(&workspace, &execution.executor_task_id).map_err(|_| refused())?;
    let job_id = execution.job_id.clone();
    let command = format!("assignment-publication:{}:{}", job_id, document.version);
    let receipt = ctx
        .routes
        .command(
            "integration.workspace.submit",
            object(json!({
                "user_id":ctx.principal.owner,"now":now_seconds(),
                (SUBMISSION_FIELD): Submission { execution, assignment_version: document.version },
            })),
            Some(command),
        )
        .await?;
    if receipt["ok"] != true || receipt["jobId"] != job_id {
        return Err(refused());
    }
    let updated = ctx.active_document("assignments", id).await?;
    view(ctx, updated.record(), &attempt, &exec).await
}

pub(in crate::routes::project_workspace) async fn publish(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    auth: &AuthContext,
    input: &Map<String, Value>,
    request_id: &str,
) -> Response<BoxBody> {
    let result = async {
        let ctx = context(routes, auth, input)?;
        submit(&ctx, input).await
    }
    .await;
    match result {
        Ok(value) => v4_json_response(method, StatusCode::OK, &value, request_id),
        Err(error) => error.problem(method, path, request_id),
    }
}
