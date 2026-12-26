//! Browser registration and retirement of owner-scoped integration writers.

use super::*;
use sha2::{Digest, Sha256};
use std::path::Path;
use tofu_contracts::integration_execution::{IntegrationExecution, SubmissionCheckpoint};
use tofu_project::git_lanes_engine::{
    create_integration_writer, integration_project_root, integration_writer,
    prepare_integration_checkpoint, CheckpointPin,
};

pub(in crate::routes::project_workspace) async fn mutate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match integration_owner(principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    let register = path == "/api/v4/project/integration/register";
    let create = path == "/api/v4/project/integration/create";
    let checkpoint = path == "/api/v4/project/integration/checkpoint";
    let queue = match path {
        "/api/v4/project/integration/submit" => Some("integration.workspace.submit"),
        "/api/v4/project/integration/retry" => Some("integration.workspace.retry"),
        _ => None,
    };
    let fields: &[&str] = if register {
        &["path", "title", "workId", "workspacePath"]
    } else if create {
        &["path", "title", "workId"]
    } else {
        &["path", "workId"]
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(fields)) {
        Ok(parsed) => parsed,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(work) = parsed
        .get("workId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.chars().count() <= 512 && !id.contains('\0'))
    else {
        return v4_bad_request(method, "A valid workId is required", path, request_id);
    };
    let explicit = parsed
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(project) = active_project_path_opt(routes, principal, explicit) else {
        return v4_bad_request(method, "No project path is active", path, request_id);
    };
    let context = match crate::spawn_blocking(move || integration_project_root(&project)).await {
        Ok(Ok(project)) => project,
        Ok(Err(error)) => return v4_bad_request(method, &error.to_string(), path, request_id),
        Err(_) => return v4_internal_error(method, "internal_error", path, request_id),
    };
    let identity = || {
        Map::from_iter([
            ("user_id".to_owned(), json!(owner)),
            ("project_root".to_owned(), json!(context)),
            ("task_id".to_owned(), json!(work)),
        ])
    };
    let existing = routes.query("integration.workspace.get", identity()).await;
    let existing = match existing {
        Ok(existing)
            if existing.is_null()
                || (existing["user_id"] == owner
                    && existing["project_root"] == json!(context)
                    && existing["task_id"] == work) =>
        {
            existing
        }
        Ok(_) => return v4_internal_error(method, "integration_state_invalid", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Ok(receipt) = random_hex(16) else {
        return v4_internal_error(method, "internal_error", path, request_id);
    };
    let command = Some(format!("integration-writer:{receipt}"));
    if !register && !create {
        if existing.is_null() {
            return v4_not_found(
                method,
                "Integration workspace does not exist",
                path,
                request_id,
            );
        }
        if let Some(operation) = queue {
            let key = match headers.get("idempotency-key") {
                None => receipt.as_str(),
                Some(value) => match value
                    .to_str()
                    .ok()
                    .filter(|key| !key.trim().is_empty() && key.len() <= 128)
                {
                    Some(key) => key,
                    None => {
                        return v4_bad_request(method, "Invalid Idempotency-Key", path, request_id)
                    }
                },
            };
            let scope = json!([owner, operation, context, work, key]);
            let command = format!("integration-writer:{:x}", Sha256::digest(scope.to_string()));
            let digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
            if let Some(replay) = IntegrationExecution::from_workspace(&existing, &command, digest)
            {
                if replay.matches_workspace(&existing, owner as u64) {
                    return queued_reply(method, &existing, &replay, request_id);
                }
            }
            let mut proposed = existing.clone();
            let mut payload = identity();
            let pin = if operation == "integration.workspace.submit" {
                match capture_checkpoint(context.clone(), &existing, method, path, request_id).await
                {
                    Ok(pin) => {
                        let checkpoint = SubmissionCheckpoint {
                            base_sha: pin.base.clone(),
                            checkpoint_sha: pin.checkpoint.clone(),
                        };
                        if checkpoint.apply(&mut proposed).is_err() {
                            return v4_internal_error(
                                method,
                                "integration_state_invalid",
                                path,
                                request_id,
                            );
                        }
                        payload.insert("submission_checkpoint".into(), json!(checkpoint));
                        Some(pin)
                    }
                    Err(response) => return *response,
                }
            } else {
                None
            };
            let Some(execution) = IntegrationExecution::from_workspace(&proposed, &command, digest)
            else {
                return v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "integration_checkpoint_required",
                    "Capture a checkpoint before retrying it",
                    path,
                    request_id,
                );
            };
            payload.insert("now".into(), json!(now_seconds()));
            payload.insert("queue_request_id".into(), json!(command));
            payload.insert("workspace_witness".into(), existing);
            match routes.command(operation, payload, Some(command)).await {
                Ok(value) if value["ok"] == true && value["jobId"] == execution.job_id => {
                    routes.notify_project_integration(owner, &context.to_string_lossy());
                    return queued_reply(method, &json!({"state":"ready"}), &execution, request_id);
                }
                Ok(_) => {
                    return v4_internal_error(method, "integration_state_invalid", path, request_id)
                }
                Err(error) => {
                    // Concurrent identical submissions or a lost command ACK
                    // are acknowledged by the exact durable generation.
                    if let Ok(row) = routes.query("integration.workspace.get", identity()).await {
                        if execution.matches_workspace(&row, owner as u64) {
                            return queued_reply(method, &row, &execution, request_id);
                        }
                        if let Some(pin) = pin.filter(|_| {
                            error.code == "database_conflict"
                                && !error.retryable
                                && row["user_id"] == owner
                                && row["project_root"] == json!(context)
                                && row["task_id"] == work
                                && row["workspace_path"] == proposed["workspace_path"]
                        }) {
                            let accepted = row["checkpoint_sha"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            if !crate::spawn_blocking(move || pin.reconcile(&accepted))
                                .await
                                .is_ok_and(|result| result.is_ok())
                            {
                                return v4_internal_error(
                                    method,
                                    "integration_checkpoint_reconcile_failed",
                                    path,
                                    request_id,
                                );
                            }
                        }
                    }
                    return v4_storage_problem(method, &error, path, request_id, false);
                }
            }
        }
        if checkpoint {
            return save_checkpoint(routes, context, existing, method, path, command, request_id)
                .await;
        }
        if existing["state"] != "discarded" {
            let managed = existing["managed"] == true || existing["managed"] == 1;
            let workspace_path = existing["workspace_path"].as_str().map(PathBuf::from);
            let mut payload = identity();
            payload.insert("now".into(), json!(now_seconds()));
            payload.insert("workspace_witness".into(), existing);
            if let Err(error) = routes
                .command("integration.workspace.discard", payload, command)
                .await
            {
                return v4_storage_problem(method, &error, path, request_id, false);
            }
            if managed {
                if let Some(workspace_path) = workspace_path {
                    let reclaim_project = context.clone();
                    let managed_root = routes.data_dir().join("integration/worktrees");
                    let _ = crate::spawn_blocking(move || {
                        tofu_project::worktree_prune::reclaim_managed_integration_worktree(
                            &reclaim_project,
                            &managed_root,
                            &workspace_path,
                        )
                    })
                    .await;
                }
            }
            routes.notify_project_integration(owner, &context.to_string_lossy());
        }
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({"ok":true,"workId":work,"state":"discarded"}),
            request_id,
        );
    }
    let title = parsed
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if title.chars().count() > 1000 {
        return v4_bad_request(method, "Workspace title is too long", path, request_id);
    }
    let root = context.clone();
    let (workspace, head, pending) = if create {
        if !existing.is_null() {
            let same = (existing["managed"] == true || existing["managed"] == 1)
                && existing["title"] == title
                && !matches!(
                    existing["state"].as_str(),
                    Some("discarded" | "merged") | None
                );
            return if same {
                v4_json_response(method, StatusCode::OK, &registration(&existing), request_id)
            } else {
                existing_workspace_conflict(method, path, request_id)
            };
        }
        let managed_root = routes.data_dir().join("integration/worktrees");
        let safe_work = tofu_core_utils::git_checkpoint::ic_safe_task(work);
        let made = crate::spawn_blocking(move || {
            create_integration_writer(&root, &managed_root, owner, &safe_work)
        })
        .await;
        match made {
            Ok(Ok(writer)) => (writer.checkout.clone(), writer.base.clone(), Some(writer)),
            Ok(Err(tofu_project::error::ProjectError::WorkspaceBusy(detail))) => {
                return crate::routes::v4_conflict(method, &detail, path, request_id);
            }
            Ok(Err(error)) => return v4_bad_request(method, &error.to_string(), path, request_id),
            Err(_) => return v4_internal_error(method, "internal_error", path, request_id),
        }
    } else {
        let Some(workspace) = parsed
            .get("workspacePath")
            .and_then(Value::as_str)
            .filter(|path| !path.trim().is_empty() && !path.contains('\0'))
        else {
            return v4_bad_request(method, "workspacePath is required", path, request_id);
        };
        let checkout = expand_user_abs(workspace);
        match crate::spawn_blocking(move || integration_writer(&root, Path::new(&checkout))).await {
            Ok(Ok(writer)) => (writer.checkout, writer.head, None),
            Ok(Err(error)) => return v4_bad_request(method, &error.to_string(), path, request_id),
            Err(_) => return v4_internal_error(method, "internal_error", path, request_id),
        }
    };
    let same = |row: &Value| {
        row["user_id"] == owner
            && row["project_root"] == json!(context)
            && row["task_id"] == work
            && row["workspace_path"] == json!(workspace)
            && (row["managed"] == true || row["managed"] == 1) == create
            && row["title"] == title
            && !matches!(row["state"].as_str(), Some("discarded" | "merged") | None)
    };
    if same(&existing) {
        return v4_json_response(method, StatusCode::OK, &registration(&existing), request_id);
    }
    if !existing.is_null() {
        return existing_workspace_conflict(method, path, request_id);
    }
    let mut payload = identity();
    payload.extend(
        json!({
            "title":title,"workspace_path":workspace,"base_sha":head,"origin_json":"{}",
            "managed":create,"require_absent":true,"now":now_seconds(),
        })
        .as_object()
        .expect("registration fields")
        .clone(),
    );
    let result = routes
        .command("integration.workspace.register", payload, command)
        .await;
    let row = match result {
        Ok(receipt) if receipt["ok"] == true => {
            json!({"task_id":work,"workspace_path":workspace,"base_sha":head,
                "state":"running","managed":create,"origin":{}})
        }
        Ok(_) => {
            return v4_internal_error(
                method,
                "integration_registration_receipt_invalid",
                path,
                request_id,
            )
        }
        Err(error) if error.code == "database_conflict" || error.retryable => {
            match routes.query("integration.workspace.get", identity()).await {
                Ok(row) if same(&row) => row,
                _ => return v4_storage_problem(method, &error, path, request_id, false),
            }
        }
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    if let Some(pending) = pending {
        let result = crate::spawn_blocking(move || pending.confirm()).await;
        if !result.is_ok_and(|result| result.is_ok()) {
            return v4_internal_error(
                method,
                "integration_creation_intent_retained",
                path,
                request_id,
            );
        }
    }
    routes.notify_project_integration(owner, &context.to_string_lossy());
    v4_json_response(method, StatusCode::OK, &registration(&row), request_id)
}

fn queued_reply(
    method: &Method,
    row: &Value,
    execution: &IntegrationExecution,
    request_id: &str,
) -> Response<BoxBody> {
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"ok":true,"workId":execution.work_id,"state":row["state"],"jobId":execution.job_id,
            "baseSha":execution.base_sha,"checkpointSha":execution.checkpoint_sha}),
        request_id,
    )
}

fn existing_workspace_conflict(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "integration_workspace_conflict",
        "The work ID already has a different or retired registration",
        path,
        request_id,
    )
}

fn registration(row: &Value) -> Value {
    json!({"ok":true,"workId":row["task_id"],"workspacePath":row["workspace_path"],"baseSha":row["base_sha"],
        "state":row["state"],"managed":row["managed"] == true || row["managed"] == 1,"origin":row["origin"]})
}

async fn save_checkpoint(
    routes: &NativeRoutes,
    project: PathBuf,
    row: Value,
    method: &Method,
    path: &str,
    command: Option<String>,
    request_id: &str,
) -> Response<BoxBody> {
    let work = row["task_id"].as_str().expect("owned work identity");
    let pin = match capture_checkpoint(project, &row, method, path, request_id).await {
        Ok(pin) => pin,
        Err(response) => return *response,
    };
    let checkpoint = pin.checkpoint.clone();
    let base = pin.base.clone();
    let view = || {
        v4_json_response(
            method,
            StatusCode::OK,
            &json!({"ok":true,"workId":work,"checkpointSha":checkpoint,"baseSha":base,"state":"checkpointed"}),
            request_id,
        )
    };
    if row["checkpoint_sha"] == checkpoint
        && row["base_sha"] == base
        && row["state"] == "checkpointed"
    {
        return view();
    }
    let key = Map::from_iter([
        ("user_id".into(), row["user_id"].clone()),
        ("project_root".into(), row["project_root"].clone()),
        ("task_id".into(), row["task_id"].clone()),
    ]);
    let mut payload = key.clone();
    payload.extend(Map::from_iter([
        ("checkpoint_sha".into(), json!(checkpoint)),
        ("base_sha".into(), json!(base)),
        ("now".into(), json!(now_seconds())),
        ("workspace_witness".into(), row.clone()),
    ]));
    let saved = routes
        .command("integration.workspace.save_checkpoint", payload, command)
        .await;
    if saved.as_ref().is_ok_and(|receipt| receipt["ok"] == true) {
        if let Some(owner) = row["user_id"].as_i64() {
            if let Some(project_root) = row["project_root"].as_str() {
                routes.notify_project_integration(owner, project_root);
            }
        }
        return view();
    }
    let reread = routes.query("integration.workspace.get", key).await;
    if let Ok(observed) = reread {
        if observed["user_id"] == row["user_id"]
            && observed["project_root"] == row["project_root"]
            && observed["task_id"] == work
            && observed["workspace_path"] == row["workspace_path"]
        {
            if observed["checkpoint_sha"] == checkpoint && observed["base_sha"] == base {
                return view();
            }
            if saved
                .as_ref()
                .err()
                .is_some_and(|error| error.code == "database_conflict" && !error.retryable)
            {
                let confirmed = observed["checkpoint_sha"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                if !crate::spawn_blocking(move || pin.reconcile(&confirmed))
                    .await
                    .is_ok_and(|result| result.is_ok())
                {
                    return v4_internal_error(
                        method,
                        "integration_checkpoint_reconcile_failed",
                        path,
                        request_id,
                    );
                }
            }
        }
    }
    match saved {
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
        Ok(_) => v4_internal_error(
            method,
            "integration_checkpoint_receipt_invalid",
            path,
            request_id,
        ),
    }
}

async fn capture_checkpoint(
    project: PathBuf,
    row: &Value,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<CheckpointPin, Box<Response<BoxBody>>> {
    use tofu_core_utils::git_checkpoint::{gcp_forbidden_checkpoint_paths, ic_safe_task};
    use tofu_project::error::ProjectError;

    let safe_work = ic_safe_task(row["task_id"].as_str().expect("owned work identity"));
    let evidence = row.clone();
    let capture = crate::spawn_blocking(move || {
        let scoped = evidence["origin"]
            .get("_projectDispatchAdmission")
            .is_some();
        prepare_integration_checkpoint(&project, &evidence, &safe_work, |paths| {
            if gcp_forbidden_checkpoint_paths(paths, scoped).is_empty() {
                Ok(())
            } else {
                Err(ProjectError::value(
                    "Checkpoint contains paths excluded by the integration policy",
                ))
            }
        })
    })
    .await;
    match capture {
        Ok(Ok(pin)) => Ok(pin),
        Ok(Err(ProjectError::WorkspaceBusy(detail))) => Err(Box::new(crate::routes::v4_conflict(
            method, &detail, path, request_id,
        ))),
        Ok(Err(error)) => Err(Box::new(v4_bad_request(
            method,
            &error.to_string(),
            path,
            request_id,
        ))),
        Err(_) => Err(Box::new(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        ))),
    }
}
