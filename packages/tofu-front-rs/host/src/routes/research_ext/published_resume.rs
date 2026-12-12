//! Recover the terminal projection after a confirmed discovery publication.
//! Reads and writes the same owner-scoped Research records and compact index.

use super::RUNS_NAMESPACE;
use crate::routes::execution::DurableJobAvailability;
use crate::routes::{
    now_millis, random_hex, v4_internal_error, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::research_ideate::{
    ideate_job_id, snapshot as ideate_snapshot, JOB_KIND as IDEATE_JOB_KIND,
};
use tofu_contracts::research_review_dispatch::{review_job_id, JOB_KIND};
use tofu_contracts::research_survey_map::{self as survey_map, Phase as SurveyPhase};
use tofu_research::research::evaluation_resume::{retained_review_progress, ReviewProgress};
use tofu_research::research::published_resume::{
    prepare_atomic_publication, publication_write, published_discovery_result, PublishedResumeError,
};

const INDEX_NAMESPACE: &str = "research.run_index.v1";
const BUDGET_NAMESPACE: &str = "research.model_budget_bindings.v1";

fn unsupported(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::NOT_IMPLEMENTED,
        "research_resume_runtime_required",
        "This Research checkpoint still requires the native discovery execution owner",
        path,
        request_id,
    )
}

fn conflict(method: &Method, path: &str, request_id: &str, detail: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "research_resume_conflict",
        detail,
        path,
        request_id,
    )
}

fn lookup(namespace: &str, key: &str) -> Map<String, Value> {
    Map::from_iter([
        ("namespace".into(), json!(namespace)),
        ("key".into(), json!(key)),
    ])
}

fn acknowledged(row: &Value, task: &str) -> bool {
    row["value"]["task_id"] == task
        && row["value"]["published_resume_v1"] == true
        && matches!(row["value"]["status"].as_str(), Some("done" | "degraded"))
}

pub(super) async fn resume(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    task: &str,
) -> Response<BoxBody> {
    let key = format!("{owner}:{task}");
    let record_lookup = || lookup(RUNS_NAMESPACE, &key);
    let success = |deduped| {
        v4_json_response(
            method,
            StatusCode::OK,
            &json!({"task_id":task,"deduped":deduped}),
            request_id,
        )
    };
    let row = match routes.query("record.get", record_lookup()).await {
        Ok(row) if !row.is_null() => row,
        Ok(_) => return v4_not_found(method, "Research record not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    if acknowledged(&row, task) {
        return success(true);
    }
    let Some(version) = row["version"].as_u64().filter(|version| *version > 0) else {
        return conflict(
            method,
            path,
            request_id,
            "Research record has no version receipt",
        );
    };
    let mut record = row["value"].clone();
    if record["schema_version"] != 1 || record["task_id"] != task {
        return conflict(method, path, request_id, "Research record identity changed");
    }
    if survey_map::admission(task, &record).is_some() {
        if survey_map::retained_synthesis_candidate(task, &record).is_none() {
            return resume_survey(routes, method, path, request_id, owner, task, &record).await;
        }
        // Survey synthesis is settled. Until the ideate stage materializes,
        // resume stays a recorded replay unless ideation can dispatch; an
        // unbudgeted/legacy record keeps the recorded response instead of
        // falling into publication recovery.
        if record["checkpoint"]["stages"]["ideate"].is_null() && !ideate_snapshot(&record).finalized
        {
            let budget_key_early = format!("{owner}:{:x}", Sha256::digest(task.as_bytes()));
            let budgeted_early = match routes
                .query("record.get", lookup(BUDGET_NAMESPACE, &budget_key_early))
                .await
            {
                Ok(row) => !row.is_null(),
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
            if let Some(response) = maybe_enqueue_ideate(
                routes,
                method,
                path,
                request_id,
                owner,
                task,
                &record,
                budgeted_early,
            )
            .await
            {
                return response;
            }
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({"task_id":task,"stage":"survey","survey_synthesis":"recorded","deduped":true}),
                request_id,
            );
        }
    }
    match record["status"].as_str() {
        Some("error" | "aborted" | "interrupted" | "pending" | "running") => {}
        Some("done" | "degraded") => {
            return conflict(
                method,
                path,
                request_id,
                "Completed Research cannot be resumed",
            );
        }
        _ => return unsupported(method, path, request_id),
    }

    let budget_key = format!("{owner}:{:x}", Sha256::digest(task.as_bytes()));
    let budgeted = match routes
        .query("record.get", lookup(BUDGET_NAMESPACE, &budget_key))
        .await
    {
        Ok(row) => !row.is_null(),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let active = matches!(record["status"].as_str(), Some("pending" | "running"));
    let publish = &record["checkpoint"]["stages"]["publish"];
    // Legacy discovery could checkpoint an acknowledged publication before
    // its final record write. Only that completed checkpoint permits an
    // active, non-budgeted record to enter deterministic recovery.
    if (budgeted && (!active || !publish.is_null()))
        || (active && !budgeted && publish["ok"] != true)
    {
        return unsupported(method, path, request_id);
    }
    if let Some(response) = maybe_enqueue_ideate(
        routes, method, path, request_id, owner, task, &record, budgeted,
    )
    .await
    {
        return response;
    }
    if budgeted && record["checkpoint"]["stages"]["evaluate"].is_null() {
        match retained_review_progress(&record) {
            Ok(ReviewProgress::Checkpoint(checkpoint)) => {
                record["checkpoint"]["stages"]["evaluate"] = checkpoint;
            }
            Ok(progress @ (ReviewProgress::Invoke(_) | ReviewProgress::AwaitingSettlement)) => {
                let queued = |deduped| {
                    v4_json_response(
                        method,
                        StatusCode::ACCEPTED,
                        &json!({"task_id":task,"queued":true,"deduped":deduped}),
                        request_id,
                    )
                };
                let lookup = Map::from_iter([
                    ("user_id".into(), json!(owner)),
                    ("task_kinds".into(), json!([JOB_KIND])),
                ]);
                let active = match routes.query("worker_job.active.list", lookup).await {
                    Ok(active) => active,
                    Err(error) => {
                        return v4_storage_problem(method, &error, path, request_id, false)
                    }
                };
                if active.as_array().is_some_and(|jobs| {
                    jobs.iter().any(|job| {
                        job["userId"] == owner
                            && job["taskKind"] == JOB_KIND
                            && job["taskId"].as_str().is_some_and(|id| {
                                id.rsplit_once(':')
                                    .and_then(|(_, version)| version.parse::<u64>().ok())
                                    .is_some_and(|version| {
                                        version > 0
                                            && id == review_job_id(owner as u64, task, version)
                                    })
                            })
                    })
                }) {
                    return queued(true);
                }
                if progress == ReviewProgress::AwaitingSettlement {
                    if routes
                        .query("record.get", record_lookup())
                        .await
                        .is_ok_and(|row| acknowledged(&row, task))
                    {
                        return success(true);
                    }
                    return conflict(
                        method,
                        path,
                        request_id,
                        "The Research review has an intent with unconfirmed usage",
                    );
                }
                let availability = match routes.task_execution().cloned() {
                    Some(port) => tokio::task::spawn_blocking(move || {
                        port.research_review_worker_availability(owner)
                    })
                    .await
                    .unwrap_or(DurableJobAvailability::ProbeUnavailable),
                    None => DurableJobAvailability::Unsupported,
                };
                match availability {
                    DurableJobAvailability::Available => {}
                    DurableJobAvailability::Unsupported => return unsupported(method, path, request_id),
                    DurableJobAvailability::ProbeUnavailable => return v4_problem_with_code(
                        method, StatusCode::SERVICE_UNAVAILABLE, "research_review_runtime_unavailable",
                        "Cannot confirm the live Research review execution owner. Resume can be retried.",
                        path, request_id,
                    ),
                }
                let job_id = review_job_id(owner as u64, task, version);
                let payload = json!({
                    "task_id":job_id,"user_id":owner,"task_kind":JOB_KIND,"idempotency_key":job_id,
                    "now_ms":now_millis(),"payload":{"researchTaskId":task,"recordVersion":version}
                });
                let command = match random_hex(16) {
                    Ok(nonce) => format!("research-review-enqueue:{nonce}"),
                    Err(_) => {
                        return v4_internal_error(
                            method,
                            "Cannot identify Research review dispatch",
                            path,
                            request_id,
                        )
                    }
                };
                return match routes
                    .command(
                        "worker_job.enqueue",
                        payload.as_object().cloned().expect("job payload"),
                        Some(command),
                    )
                    .await
                {
                    Ok(receipt)
                        if receipt["job"]["taskId"] == job_id
                            && matches!(
                                receipt["job"]["status"].as_str(),
                                Some("queued" | "running")
                            ) =>
                    {
                        queued(receipt["created"] == false)
                    }
                    Ok(_)
                        if routes
                            .query("record.get", record_lookup())
                            .await
                            .is_ok_and(|row| acknowledged(&row, task)) =>
                    {
                        success(true)
                    }
                    Ok(_) => conflict(
                        method,
                        path,
                        request_id,
                        "The resident Research review has no active job or published receipt",
                    ),
                    Err(error) => v4_storage_problem(method, &error, path, request_id, false),
                };
            }
            _ => {}
        }
    }
    let mutation_time = now_millis();
    let mut publication = None;
    let result = match published_discovery_result(&record) {
        Err(PublishedResumeError::UnsupportedCheckpoint)
            if record["checkpoint"]["stages"]["publish"]["ok"] != true =>
        {
            match prepare_atomic_publication(
                &record,
                owner as u64,
                mutation_time.max(0) as u64 / 1000,
            ) {
                Ok(prepared) => {
                    publication = Some(prepared.artifacts);
                    record["checkpoint"]["stages"]["publish"] = prepared.checkpoint;
                    Ok(prepared.result)
                }
                Err(error) => Err(error),
            }
        }
        result => result,
    };
    let result = match result {
        Ok(result) => result,
        Err(PublishedResumeError::UnsupportedCheckpoint) => {
            return unsupported(method, path, request_id)
        }
        Err(PublishedResumeError::InvalidArtifact) => {
            return conflict(method, path, request_id, "Research checkpoint is malformed");
        }
    };

    let Some(index_timestamp) = record["created_at"]
        .as_u64()
        .and_then(|time| 9_999_999_999_999u64.checked_sub(time))
    else {
        return conflict(
            method,
            path,
            request_id,
            "Research record timestamp is invalid",
        );
    };
    let index_key = format!("{owner}:{index_timestamp:013}:{task}");
    let index_version = match routes
        .query("record.get", lookup(INDEX_NAMESPACE, &index_key))
        .await
    {
        Ok(row) if row.is_null() => 0,
        Ok(row) if row["value"]["task_id"] == task => {
            let Some(version) = row["version"].as_u64().filter(|version| *version > 0) else {
                return conflict(
                    method,
                    path,
                    request_id,
                    "Research index has no version receipt",
                );
            };
            version
        }
        Ok(_) => return conflict(method, path, request_id, "Research index identity changed"),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let command_id = match random_hex(16) {
        Ok(nonce) => format!("research-published-resume:{nonce}"),
        Err(_) => {
            return v4_internal_error(
                method,
                "Cannot assign Research recovery request",
                path,
                request_id,
            )
        }
    };
    let publishes_artifacts = publication.is_some();
    let protocol = if budgeted {
        tofu_contracts::research_discovery::publication_protocol()
    } else if publishes_artifacts {
        tofu_contracts::research_discovery::legacy_publication_protocol()
    } else {
        tofu_contracts::research_discovery::acknowledged_publication_protocol()
    };
    let payload = publication_write(
        record,
        result,
        publication,
        &key,
        owner as u64,
        version,
        index_version,
        protocol,
        mutation_time,
    );
    match routes
        .command("record.put", payload, Some(command_id))
        .await
    {
        Ok(receipt)
            if receipt[0]["key"] == key
                && receipt[0]["version"].as_u64() == version.checked_add(1)
                && receipt[1]["key"] == index_key
                && receipt[1]["version"].as_u64() == index_version.checked_add(1)
                && (!publishes_artifacts
                    || (receipt[2]["saved"] == true && receipt[3]["saved"] == true)) =>
        {
            success(false)
        }
        response => {
            if routes
                .query("record.get", record_lookup())
                .await
                .is_ok_and(|row| acknowledged(&row, task))
            {
                return success(true);
            }
            match response {
                Err(error) if error.code == "database_conflict" => conflict(
                    method,
                    path,
                    request_id,
                    "Research record changed during recovery",
                ),
                Err(error) => v4_storage_problem(method, &error, path, request_id, false),
                Ok(_) => v4_internal_error(
                    method,
                    "Storage did not confirm Research recovery",
                    path,
                    request_id,
                ),
            }
        }
    }
}

/// Survey is complete (retained synthesis exists) but the ideate stage has
/// no artifact yet: dispatch the resident ideation job. Returns `None` when
/// ideation does not apply (no budget binding, already finalized, or the
/// survey has not synthesized yet) so the caller falls through to review /
/// publication recovery.
#[allow(clippy::too_many_arguments)]
async fn maybe_enqueue_ideate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    task: &str,
    record: &Value,
    budgeted: bool,
) -> Option<Response<BoxBody>> {
    if !budgeted
        || !record["checkpoint"]["stages"]["ideate"].is_null()
        || !record["checkpoint"]["stages"]["evaluate"].is_null()
        || survey_map::retained_synthesis_candidate(task, record).is_none()
    {
        return None;
    }
    let snap = ideate_snapshot(record);
    if snap.finalized {
        return None;
    }
    if snap.generation_pending || snap.pending_judge.is_some() {
        return Some(conflict(
            method,
            path,
            request_id,
            "The Research ideate has an intent with unconfirmed usage",
        ));
    }
    let queued = |deduped: bool| {
        v4_json_response(
            method,
            StatusCode::ACCEPTED,
            &json!({"task_id":task,"stage":"ideate","queued":true,"deduped":deduped}),
            request_id,
        )
    };
    let job_id = ideate_job_id(owner as u64, task);
    let list_payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("task_kinds".into(), json!([IDEATE_JOB_KIND])),
    ]);
    match routes.query("worker_job.active.list", list_payload).await {
        Ok(active) => {
            if active.as_array().is_some_and(|jobs| {
                jobs.iter().any(|job| {
                    job["userId"] == owner
                        && job["taskKind"] == IDEATE_JOB_KIND
                        && job["taskId"] == job_id
                })
            }) {
                return Some(queued(true));
            }
        }
        Err(error) => {
            return Some(v4_storage_problem(method, &error, path, request_id, false));
        }
    }
    let availability = match routes.task_execution().cloned() {
        Some(port) => {
            tokio::task::spawn_blocking(move || port.research_ideate_worker_availability(owner))
                .await
                .unwrap_or(DurableJobAvailability::ProbeUnavailable)
        }
        None => DurableJobAvailability::Unsupported,
    };
    match availability {
        DurableJobAvailability::Available => {}
        DurableJobAvailability::Unsupported => return Some(unsupported(method, path, request_id)),
        DurableJobAvailability::ProbeUnavailable => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "research_ideate_runtime_unavailable",
                "Cannot confirm the live Research ideate execution owner. Resume can be retried.",
                path,
                request_id,
            ));
        }
    }
    let payload = json!({
        "task_id":job_id,"user_id":owner,"task_kind":IDEATE_JOB_KIND,"idempotency_key":job_id,
        "now_ms":now_millis(),"payload":{"researchTaskId":task}
    });
    let command = match random_hex(16) {
        Ok(nonce) => format!("research-ideate-enqueue:{nonce}"),
        Err(_) => {
            return Some(v4_internal_error(
                method,
                "Cannot identify Research ideate dispatch",
                path,
                request_id,
            ));
        }
    };
    match routes
        .command(
            "worker_job.enqueue",
            payload.as_object().cloned().expect("job payload"),
            Some(command),
        )
        .await
    {
        Ok(receipt)
            if receipt["job"]["taskId"] == job_id
                && matches!(
                    receipt["job"]["status"].as_str(),
                    Some("queued" | "running")
                ) =>
        {
            Some(queued(receipt["created"] == false))
        }
        Ok(_) => Some(conflict(
            method,
            path,
            request_id,
            "The resident Research ideate has no active job",
        )),
        Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
}

pub(in crate::routes) fn ideate_resume_ready(task: &str, record: &Value) -> bool {
    record["schema_version"] == 1
        && record["checkpoint"]["stages"]["ideate"].is_null()
        && record["checkpoint"]["stages"]["evaluate"].is_null()
        && survey_map::retained_synthesis_candidate(task, record).is_some()
        && {
            let snap = ideate_snapshot(record);
            !snap.finalized && !snap.generation_pending && snap.pending_judge.is_none()
        }
}

async fn resume_survey(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    task: &str,
    record: &Value,
) -> Response<BoxBody> {
    let (phase, job_state) = match select_survey_phase(routes, owner, task, record).await {
        Ok(Some(selection)) => selection,
        Ok(None) => return unsupported(method, path, request_id),
        Err(error) => return survey_selection_problem(method, path, request_id, error),
    };
    let field = match phase {
        SurveyPhase::Map | SurveyPhase::MapBatch(_) => "survey_map",
        SurveyPhase::Reduce(_) | SurveyPhase::ReduceGroup { .. } => "survey_reduce",
        SurveyPhase::Synthesis | SurveyPhase::MultiSynthesis(_) => "survey_synthesis",
    };
    let state = phase.retained(record);
    let is_recorded =
        |state: &Value| state["settlement"]["response"][phase.response_key()].is_object();
    let recorded = || {
        v4_json_response(
            method,
            StatusCode::OK,
            &json!({"task_id":task,"stage":"survey",(field):"recorded","deduped":true}),
            request_id,
        )
    };
    if is_recorded(state) {
        return recorded();
    }
    let record_key = format!("{owner}:{task}");
    let reread_recorded = || async {
        routes
            .query("record.get", lookup(RUNS_NAMESPACE, &record_key))
            .await
            .is_ok_and(|row| is_recorded(phase.retained(&row["value"])))
    };
    let job_id = phase.job_id(owner as u64, task);
    let queued = |deduped| {
        v4_json_response(
            method,
            StatusCode::ACCEPTED,
            &json!({"task_id":task,"stage":"survey",(field):"queued","queued":true,"deduped":deduped}),
            request_id,
        )
    };
    if job_state == Some(SurveyJobState::Active) {
        return queued(true);
    }
    if !state.is_null() {
        return match survey_job_state(routes, owner, task, phase).await {
            Ok(SurveyJobState::Active) => queued(true),
            Err(error) => survey_selection_problem(method, path, request_id, error),
            Ok(_) if reread_recorded().await => recorded(),
            _ => conflict(
                method,
                path,
                request_id,
                "The Survey phase cannot be retried from its retained model evidence",
            ),
        };
    }
    let payload = json!({"task_id":job_id,"user_id":owner,"task_kind":phase.kind(),
        "idempotency_key":job_id,"now_ms":now_millis(),"payload":survey_worker_payload(phase, task)});
    let command = match random_hex(16) {
        Ok(nonce) => format!("{}-enqueue:{nonce}", phase.kind()),
        Err(_) => {
            return v4_internal_error(
                method,
                "Cannot identify Research Survey dispatch",
                path,
                request_id,
            )
        }
    };
    match routes
        .command(
            "worker_job.enqueue",
            payload.as_object().cloned().expect("job payload"),
            Some(command),
        )
        .await
    {
        Ok(receipt)
            if receipt["job"]["taskId"] == job_id
                && matches!(
                    receipt["job"]["status"].as_str(),
                    Some("queued" | "running")
                ) =>
        {
            queued(receipt["created"] == false)
        }
        Ok(_) if reread_recorded().await => recorded(),
        Ok(_) => conflict(
            method,
            path,
            request_id,
            "The resident Survey phase has no active job",
        ),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

fn survey_worker_payload(phase: SurveyPhase, task: &str) -> Value {
    let mut worker_payload = json!({"researchTaskId":task});
    if let SurveyPhase::MapBatch(ordinal) = phase {
        worker_payload["surveyBatchOrdinal"] = json!(ordinal);
    }
    if let SurveyPhase::Reduce(ordinal) = phase {
        worker_payload["surveyReduceOrdinal"] = json!(ordinal);
    }
    if let SurveyPhase::ReduceGroup { ordinal, group } = phase {
        worker_payload["surveyReduceOrdinal"] = json!(ordinal);
        worker_payload["surveyReduceGroup"] = json!(group);
    }
    if let SurveyPhase::MultiSynthesis(ordinal) = phase {
        worker_payload["surveySynthesisOrdinal"] = json!(ordinal);
    }
    worker_payload
}

enum SurveySelectionError {
    GroupChanged,
    JobChanged,
    ProbeUnavailable,
    Storage(RouteStorageError),
}

fn survey_selection_problem(
    method: &Method,
    path: &str,
    request_id: &str,
    error: SurveySelectionError,
) -> Response<BoxBody> {
    match error {
        SurveySelectionError::GroupChanged => conflict(
            method,
            path,
            request_id,
            "The retained Survey reduction group changed",
        ),
        SurveySelectionError::JobChanged => conflict(
            method,
            path,
            request_id,
            "The retained Survey job identity changed",
        ),
        SurveySelectionError::ProbeUnavailable => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "research_survey_runtime_unavailable",
            "Cannot confirm the live Research Survey execution owner. Resume can be retried.",
            path,
            request_id,
        ),
        SurveySelectionError::Storage(error) => {
            v4_storage_problem(method, &error, path, request_id, false)
        }
    }
}

#[derive(PartialEq, Eq)]
enum SurveyJobState {
    Missing,
    Active,
    Inactive,
}

async fn survey_job_state(
    routes: &NativeRoutes,
    owner: i64,
    task: &str,
    phase: SurveyPhase,
) -> Result<SurveyJobState, SurveySelectionError> {
    let job_id = phase.job_id(owner as u64, task);
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("task_id".into(), json!(job_id)),
    ]);
    let job = routes
        .query("worker_job.get", payload)
        .await
        .map_err(SurveySelectionError::Storage)?;
    if job.is_null() {
        return Ok(SurveyJobState::Missing);
    }
    if job["taskId"] != job_id
        || job["userId"] != owner
        || job["taskKind"] != phase.kind()
        || job["idempotencyKey"] != job_id
        || job["payload"] != survey_worker_payload(phase, task)
    {
        return Err(SurveySelectionError::JobChanged);
    }
    if matches!(job["status"].as_str(), Some("queued" | "running")) {
        Ok(SurveyJobState::Active)
    } else {
        Ok(SurveyJobState::Inactive)
    }
}

async fn select_survey_phase(
    routes: &NativeRoutes,
    owner: i64,
    task: &str,
    record: &Value,
) -> Result<Option<(SurveyPhase, Option<SurveyJobState>)>, SurveySelectionError> {
    let valid_synthesis_input = survey_map::synthesis_input(task, record).is_some_and(|input| {
        let summaries = [input["summary"].clone()];
        tofu_research::research::survey::reduce_groups(&summaries)["needed"] == false
    });
    let multi_synthesis = survey_map::multi_synthesis_input(task, record, |bytes| {
        format!("{:x}", Sha256::digest(bytes))
    })
    .filter(|input| {
        tofu_research::research::survey::synthesis_fits(
            &input.summaries,
            input.reduced_from.as_deref(),
        )
    })
    .map(|input| SurveyPhase::MultiSynthesis(input.ordinal));
    let [next_reduce, recorded_reduce] =
        survey_reduction_frontier(task, record).map_err(|_| SurveySelectionError::GroupChanged)?;
    let candidates = [
        valid_synthesis_input.then_some(SurveyPhase::Synthesis),
        multi_synthesis,
        next_reduce,
        recorded_reduce,
        survey_map::map_frontier(task, record),
        Some(SurveyPhase::Map),
    ];
    for phase in candidates.into_iter().flatten() {
        if !phase.retained(record).is_null() {
            return Ok(Some((phase, None)));
        }
        let job = survey_job_state(routes, owner, task, phase).await?;
        if job == SurveyJobState::Active {
            return Ok(Some((phase, Some(job))));
        }
        let availability = if let Some(port) = routes.task_execution().cloned() {
            tokio::task::spawn_blocking(move || {
                port.survey_worker_availability(owner, phase.kind())
            })
            .await
            .map_err(|_| SurveySelectionError::ProbeUnavailable)?
        } else {
            DurableJobAvailability::Unsupported
        };
        match availability {
            DurableJobAvailability::Available => {
                return Ok(Some((phase, Some(job))));
            }
            DurableJobAvailability::Unsupported => {}
            DurableJobAvailability::ProbeUnavailable => {
                return Err(SurveySelectionError::ProbeUnavailable)
            }
        }
    }
    Ok(None)
}

pub(in crate::routes) async fn survey_resume_ready(
    routes: &NativeRoutes,
    owner: i64,
    task: &str,
    record: &Value,
) -> bool {
    if record["schema_version"] != 1 || survey_map::admission(task, record).is_none() {
        return false;
    }
    matches!(
        select_survey_phase(routes, owner, task, record).await,
        Ok(Some((_, Some(SurveyJobState::Missing))))
    )
}

/// Select the next group and its previous ready receipt without probing any
/// runtime. An unresolved group blocks the rest of the level.
fn survey_reduction_frontier(task: &str, record: &Value) -> Result<[Option<SurveyPhase>; 2], ()> {
    let Some(summaries) = survey_map::reduction_summaries(task, record) else {
        return Ok([None, None]);
    };
    let reduction = tofu_research::research::survey::reduce_groups(&summaries);
    let Some(groups) = reduction["groups"].as_array() else {
        return Ok([None, None]);
    };
    let mut last = None;
    for (index, group) in groups.iter().enumerate() {
        let phase = survey_map::reduction_phase(summaries.len() as u64, index as u64 + 1);
        let state = phase.retained(record);
        if state.is_null() {
            return Ok([Some(phase), last]);
        }
        let expected_ids = group
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|summary| summary["paper_ids"].as_array().into_iter().flatten())
            .collect::<Vec<_>>();
        let result = &state["settlement"]["response"]["reduce_summary"];
        if result.is_null() {
            return Ok([Some(phase), last]);
        }
        if result["paper_ids"] != json!(expected_ids) {
            return Err(());
        }
        last = Some(phase);
    }
    Ok([None, last])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http::HeaderMap;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};

    struct Store {
        row: Mutex<Value>,
        budget_bound: bool,
    }

    impl ApiStoragePort for Store {
        fn query(
            &self,
            name: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(name, "record.get");
            match (payload["namespace"].as_str(), payload["key"].as_str()) {
                (Some(RUNS_NAMESPACE), Some("11:research_task")) => {
                    Ok(self.row.lock().unwrap().clone())
                }
                (Some(BUDGET_NAMESPACE), _) if self.budget_bound => {
                    Ok(json!({"version":1,"value":{}}))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(operation, "record.put");
            assert!(command_id
                .unwrap_or("")
                .starts_with("research-published-resume:"));
            assert_eq!(payload["user_id"], 11);
            assert_eq!(payload["key"], "11:research_task");
            let path = payload["expected_version"].as_str().unwrap();
            let is_first_publication = match path {
                "research-published-resume/v1" => false,
                "research-published-resume/v2" => true,
                _ => panic!("unexpected Research storage protocol"),
            };
            if is_first_publication {
                assert_eq!(payload["publication_pair"][0]["report"], "Recovered survey");
                assert_eq!(
                    payload["publication_pair"][1]["meta"]["rejected"][0]["idea"],
                    "Reconstructed"
                );
                assert_eq!(
                    payload["value"]["checkpoint"]["stages"]["publish"]["artifact"]["confirmed"],
                    true
                );
            }
            let mut row = self.row.lock().unwrap();
            assert_eq!(row["version"], payload["research_resume_record_version"]);
            assert_eq!(payload["research_resume_index_version"], 0);
            *row = json!({"value":payload["value"],"version":2});
            let mut receipt = vec![
                json!({"version":2,"key":"11:research_task"}),
                json!({"version":1,"key":"11:9999999999989:research_task"}),
            ];
            if is_first_publication {
                receipt.extend([json!({"saved":true}), json!({"saved":true})]);
            }
            Ok(json!(receipt))
        }
    }

    fn checkpoint_row(published: bool) -> Value {
        let rows = [
            (
                "harvest",
                "",
                "4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
                json!({"arxiv_ids":["2210.00001"]}),
            ),
            (
                "survey",
                "comparison-matrix-v2",
                "cfde6c54c3300102fad97c6692451b755abae01fa83d711d8ee8055507bde293",
                json!({"open_gaps":{},"survey_md":"Recovered survey"}),
            ),
            (
                "ideate",
                "causal-mechanism-v2",
                "dda6f4b361ec5555fca218fd0444b7e1a55d12aae2748ea337006b8464543437",
                json!({"accepted":[],"rejected":[{"idea":"Reconstructed"}]}),
            ),
            (
                "evaluate",
                "cross-stage-revision-v2",
                "dcdfc185aab4c12d927901d819fc264dc0ed4a4a36afb68f46f5e007c507d363",
                json!({}),
            ),
            (
                "publish",
                "research-artifacts-v1",
                "bf71544bbf13379ef2353dee5538d0c35198921682a62bf71f551b422c1f4147",
                json!({"confirmed":published,"rows":2}),
            ),
        ];
        let stages: Map<String, Value> = rows
            .into_iter()
            .map(|(name, version, contract, artifact)| {
                (
                    name.to_owned(),
                    json!({"ok":true,"artifact":artifact,
                "checkpoint_version":version,"checkpoint_contract":contract}),
                )
            })
            .collect();
        json!({"key":"11:research_task","version":1,"value":{
            "schema_version":1,"task_id":"research_task","direction":"Test","lang":"en",
            "status":"aborted","created_at":10,"updated_at":11,"request":{"model":"private"},
            "checkpoint":{"version":1,"stages":stages},
        }})
    }

    async fn send(
        routes: &NativeRoutes,
        method: Method,
        owner: i64,
        path: &str,
    ) -> (StatusCode, Value) {
        let principal = AuthContext {
            key_id: "token".to_owned(),
            name: "owner".to_owned(),
            scopes: Default::default(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap();
        let response = routes
            .handle(
                &method,
                path,
                None,
                &HeaderMap::new(),
                Default::default(),
                Some(&principal),
                "research-test",
            )
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn resumes_acknowledged_publication_once_and_exposes_the_recovered_result() {
        let store = Arc::new(Store {
            row: Mutex::new(checkpoint_row(true)),
            budget_bound: false,
        });
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
        let path = "/api/v4/research/records/research_task/resume";
        assert_eq!(
            send(&routes, Method::POST, 12, path).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(store.row.lock().unwrap()["version"], 1);
        for deduped in [false, true] {
            let (status, body) = send(&routes, Method::POST, 11, path).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body["data"],
                json!({"task_id":"research_task","deduped":deduped})
            );
        }
        let (status, body) = send(
            &routes,
            Method::GET,
            11,
            "/api/v4/research/records/research_task",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let record = &body["data"]["record"];
        assert_eq!(record["result"]["survey_md"], "Recovered survey");
        assert_eq!(record["resumable"], false);
        for field in ["request", "checkpoint", "published_resume_v1"] {
            assert!(record.get(field).is_none());
        }
    }

    #[tokio::test]
    async fn resume_runs_the_atomic_publication_stage_after_evaluation() {
        let mut source = checkpoint_row(true);
        source["value"]["checkpoint"]["stages"]
            .as_object_mut()
            .unwrap()
            .remove("publish");
        let store = Arc::new(Store {
            row: Mutex::new(source),
            budget_bound: false,
        });
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
        let path = "/api/v4/research/records/research_task/resume";
        let (status, body) = send(&routes, Method::POST, 11, path).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["deduped"], false);
        assert_eq!(store.row.lock().unwrap()["value"]["status"], "done");
        assert_eq!(
            send(&routes, Method::POST, 11, path).await.1["data"]["deduped"],
            true
        );
    }

    #[tokio::test]
    async fn unfinished_and_budgeted_runs_do_not_change_durable_state() {
        for (published, budget_bound) in [(false, false), (true, true)] {
            let store = Arc::new(Store {
                row: Mutex::new(checkpoint_row(published)),
                budget_bound,
            });
            let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
            let (status, _) = send(
                &routes,
                Method::POST,
                11,
                "/api/v4/research/records/research_task/resume",
            )
            .await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
            assert_eq!(store.row.lock().unwrap()["version"], 1);
        }
    }
}
