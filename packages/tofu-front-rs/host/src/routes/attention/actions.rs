//! Action handlers for `POST /api/v4/attention/act`.

use super::*;

fn headers_with_idempotency(headers: &HeaderMap, fallback_key: &str) -> HeaderMap {
    let mut out = headers.clone();
    if !out.contains_key("idempotency-key") {
        if let Ok(val) = HeaderValue::from_str(fallback_key) {
            out.insert(HeaderName::from_static("idempotency-key"), val);
        }
    }
    if !out.contains_key("content-type") {
        out.insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        );
    }
    out
}

fn require_non_empty<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{key} is required"))
}

async fn acknowledge_owner_attention_record(
    routes: &NativeRoutes,
    owner: i64,
    record_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let key = format!("{owner}:{record_id}");
    for _ in 0..8 {
        let mut get_p = Map::new();
        get_p.insert(
            "namespace".to_owned(),
            Value::String(OWNER_ATTENTION_NAMESPACE.to_owned()),
        );
        get_p.insert("key".to_owned(), Value::String(key.clone()));
        get_p.insert("user_id".to_owned(), Value::from(owner));
        let current = match routes.query("record.get", get_p).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let Some(row_obj) = current.as_object() else {
            return v4_not_found(method, "Owner attention record not found", path, request_id);
        };
        let (Some(mut val), Some(ver)) = (
            row_obj.get("value").and_then(Value::as_object).cloned(),
            row_obj.get("version").and_then(is_strict_int),
        ) else {
            return v4_not_found(method, "Owner attention record not found", path, request_id);
        };
        if val.get("owner").and_then(is_strict_int) != Some(owner) {
            return v4_not_found(method, "Owner attention record not found", path, request_id);
        }
        if val.get("status").and_then(Value::as_str) == Some("resolved") {
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "recordId": record_id, "status": "resolved", "alreadyResolved": true }),
                request_id,
            );
        }
        let now_ms = now_millis();
        val.insert("status".to_owned(), Value::String("resolved".to_owned()));
        val.insert("resolvedAtMs".to_owned(), Value::from(now_ms));
        val.insert("resolvedBy".to_owned(), Value::from(owner));
        let mut put_p = Map::new();
        put_p.insert(
            "namespace".to_owned(),
            Value::String(OWNER_ATTENTION_NAMESPACE.to_owned()),
        );
        put_p.insert("key".to_owned(), Value::String(key.clone()));
        put_p.insert("user_id".to_owned(), Value::from(owner));
        put_p.insert("value".to_owned(), Value::Object(val));
        put_p.insert("expected_version".to_owned(), Value::from(ver));
        let cmd_id = format!(
            "owner-attn-ack:{owner}:{}:{ver}",
            &sha256_hex(record_id.as_bytes())[..16]
        );
        match routes.command("record.put", put_p, Some(cmd_id)).await {
            Ok(_) => {
                routes.notify_attention_changed(owner, "owner_attention_record");
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "recordId": record_id, "status": "resolved", "resolvedAtMs": now_ms }),
                    request_id,
                );
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
    v4_conflict(
        method,
        "Concurrent update while acknowledging owner attention record",
        path,
        request_id,
    )
}

fn optional_string_list(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, String> {
    let Some(raw) = obj.get(key) else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(arr) = raw.as_array() else {
        return Err(format!("{key} must be an array of strings"));
    };
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(format!("{key} entries must be non-empty strings"));
        };
        out.push(s.to_owned());
    }
    Ok(Some(out))
}

async fn find_owned_worker_assignment(
    routes: &NativeRoutes,
    owner: i64,
    assignment_id: &str,
) -> Result<Option<(String, Map<String, Value>, i64)>, RouteStorageError> {
    for key in [format!("{owner}:{assignment_id}"), assignment_id.to_owned()] {
        let mut get_p = Map::new();
        get_p.insert(
            "namespace".to_owned(),
            Value::String(router::WORKER_ASSIGNMENT_NAMESPACE.to_owned()),
        );
        get_p.insert("key".to_owned(), Value::String(key.clone()));
        get_p.insert("user_id".to_owned(), Value::from(owner));
        if let Value::Object(row) = routes.query("record.get", get_p).await? {
            if let (Some(val), Some(ver)) = (
                row.get("value").and_then(Value::as_object).cloned(),
                row.get("version").and_then(is_strict_int),
            ) {
                let row_owner = val
                    .get("owner")
                    .or_else(|| val.get("user_id"))
                    .or_else(|| val.get("userId"))
                    .and_then(is_strict_int);
                let owner_ok = match row_owner {
                    Some(u) => u == owner,
                    None => key.starts_with(&format!("{owner}:")),
                };
                if owner_ok {
                    return Ok(Some((key, val, ver)));
                }
            }
        }
    }
    Ok(None)
}

async fn handle_archive_failed_worker(
    routes: &NativeRoutes,
    owner: i64,
    assignment_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    for _ in 0..8 {
        let found = match find_owned_worker_assignment(routes, owner, assignment_id).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let Some((key, mut val, ver)) = found else {
            return v4_not_found(method, "Worker assignment not found", path, request_id);
        };
        let now_ms = now_millis();
        if worker_assignment_is_archived_or_reviewed(&val) {
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "assignmentId": assignment_id,
                    "reviewStatus": val.get("review_status").cloned().unwrap_or_else(|| json!("dismissed")),
                    "archivedByOwnerAt": val.get("archivedByOwnerAt").cloned().unwrap_or_else(|| json!(now_ms)),
                    "alreadyArchived": true,
                }),
                request_id,
            );
        }
        val.insert(
            "review_status".to_owned(),
            Value::String("dismissed".to_owned()),
        );
        val.insert("archivedByOwnerAt".to_owned(), Value::from(now_ms));
        val.insert("archivedByOwner".to_owned(), Value::from(owner));
        val.insert("updated_at_ms".to_owned(), Value::from(now_ms));

        let mut put_p = Map::new();
        put_p.insert(
            "namespace".to_owned(),
            Value::String(router::WORKER_ASSIGNMENT_NAMESPACE.to_owned()),
        );
        put_p.insert("key".to_owned(), Value::String(key.clone()));
        put_p.insert("user_id".to_owned(), Value::from(owner));
        put_p.insert("value".to_owned(), Value::Object(val));
        put_p.insert("expected_version".to_owned(), Value::from(ver));
        let ver_str = ver.to_string();
        let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
            "worker-archive",
            owner,
            format!("worker-archive:{assignment_id}:{ver}"),
            &[assignment_id, ver_str.as_str()],
        );
        match routes.command("record.put", put_p, Some(cmd_id)).await {
            Ok(_) => {
                routes.office_reports.invalidate(Some(owner));
                routes.notify_attention_changed(owner, "archive_failed_worker");
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "assignmentId": assignment_id,
                        "reviewStatus": "dismissed",
                        "archivedByOwnerAt": now_ms,
                    }),
                    request_id,
                );
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
    v4_conflict(
        method,
        "Concurrent update while archiving failed worker assignment",
        path,
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_bulk_archive_failed_workers(
    routes: &NativeRoutes,
    owner: i64,
    project_path_opt: Option<&str>,
    assignment_ids_opt: Option<&[String]>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let norm_project = project_path_opt
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let id_filter: Option<HashSet<String>> = assignment_ids_opt
        .filter(|list| !list.is_empty())
        .map(|list| list.iter().cloned().collect());
    if norm_project.is_none() && id_filter.is_none() {
        return v4_bad_request(
            method,
            "projectPath or non-empty assignmentIds is required",
            path,
            request_id,
        );
    }

    let mut busy_q = Map::new();
    busy_q.insert("user_id".to_owned(), Value::from(owner));
    busy_q.insert(
        "task_kinds".to_owned(),
        json!([
            "conversation-attempt",
            tofu_contracts::conversation_dispatch::PLANNER_JOB_KIND
        ]),
    );

    let (rows_res, busy_jobs_res) = tokio::join!(
        router::list_namespace_records(routes, owner, router::WORKER_ASSIGNMENT_NAMESPACE, ""),
        routes.query("worker_job.active.list", busy_q),
    );
    let rows = match rows_res {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let mut active_conv_ids: HashSet<String> = HashSet::new();
    let mut live_assignment_ids: HashSet<String> = HashSet::new();
    let busy_jobs_available = busy_jobs_res.is_ok();
    if let Ok(Value::Array(jobs)) = busy_jobs_res {
        for job in &jobs {
            if let Some(cid) = is_active_job_for_owner(job, owner) {
                active_conv_ids.insert(cid);
            }
            if let Some(aid) = job
                .get("assignmentId")
                .or_else(|| job.get("assignment_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                live_assignment_ids.insert(aid.to_owned());
            }
        }
    }

    let owner_prefix = format!("{owner}:");
    let mut archived_ids: Vec<String> = Vec::new();
    let mut already_archived_count: usize = 0;
    let mut skipped_live_count: usize = 0;
    let mut seen_aids: HashSet<String> = HashSet::new();

    for row in rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        let key_str = row.get("key").and_then(Value::as_str).unwrap_or("");
        let row_owner = val
            .get("owner")
            .or_else(|| val.get("user_id"))
            .or_else(|| val.get("userId"))
            .and_then(is_strict_int);
        let owned = match row_owner {
            Some(u) => u == owner,
            None => key_str.starts_with(&owner_prefix),
        };
        if !owned {
            continue;
        }
        let aid = val
            .get("assignment_id")
            .or_else(|| val.get("assignmentId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_owned();
        if aid.is_empty() || !seen_aids.insert(aid.clone()) {
            continue;
        }
        if let Some(ref wanted_ids) = id_filter {
            if !wanted_ids.contains(&aid) {
                continue;
            }
        }
        if let Some(ref wanted_proj) = norm_project {
            let proj_path = val
                .get("project_path")
                .or_else(|| val.get("projectPath"))
                .and_then(Value::as_str)
                .map(normalize_project_path)
                .unwrap_or_default();
            if proj_path != *wanted_proj {
                continue;
            }
        }
        let worker_conv = val
            .get("worker_conversation_id")
            .or_else(|| val.get("workerConversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let is_live = (!worker_conv.is_empty() && active_conv_ids.contains(worker_conv))
            || live_assignment_ids.contains(&aid);
        if is_live {
            skipped_live_count += 1;
            continue;
        }
        let status_raw = val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_failure = matches!(
            status_raw.as_str(),
            "failed" | "error" | "stalled" | "orphaned"
        ) || (busy_jobs_available
            && matches!(
                status_raw.as_str(),
                "running" | "in_progress" | "active" | "claimed"
            ));
        if !is_failure {
            continue;
        }
        if worker_assignment_is_archived_or_reviewed(val) {
            already_archived_count += 1;
            continue;
        }

        // Apply CAS dismissal using the current record version (re-reading on conflict).
        let mut cur_key = key_str.to_owned();
        let mut cur_val = val.clone();
        let mut cur_ver = row.get("version").and_then(is_strict_int).unwrap_or(0);
        for attempt in 0..8 {
            if attempt > 0 || cur_ver <= 0 || cur_key.is_empty() {
                match find_owned_worker_assignment(routes, owner, &aid).await {
                    Ok(Some((k, v, ver))) => {
                        cur_key = k;
                        cur_val = v;
                        cur_ver = ver;
                    }
                    Ok(None) => break,
                    Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
                }
            }
            if worker_assignment_is_archived_or_reviewed(&cur_val) {
                already_archived_count += 1;
                break;
            }
            let now_ms = now_millis();
            cur_val.insert(
                "review_status".to_owned(),
                Value::String("dismissed".to_owned()),
            );
            cur_val.insert("archivedByOwnerAt".to_owned(), Value::from(now_ms));
            cur_val.insert("archivedByOwner".to_owned(), Value::from(owner));
            cur_val.insert("updated_at_ms".to_owned(), Value::from(now_ms));

            let mut put_p = Map::new();
            put_p.insert(
                "namespace".to_owned(),
                Value::String(router::WORKER_ASSIGNMENT_NAMESPACE.to_owned()),
            );
            put_p.insert("key".to_owned(), Value::String(cur_key.clone()));
            put_p.insert("user_id".to_owned(), Value::from(owner));
            put_p.insert("value".to_owned(), Value::Object(cur_val.clone()));
            put_p.insert("expected_version".to_owned(), Value::from(cur_ver));
            let ver_str = cur_ver.to_string();
            let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
                "worker-bulk-archive",
                owner,
                format!("worker-bulk-archive:{aid}:{cur_ver}"),
                &[aid.as_str(), ver_str.as_str()],
            );
            match routes.command("record.put", put_p, Some(cmd_id)).await {
                Ok(_) => {
                    archived_ids.push(aid.clone());
                    break;
                }
                Err(err) if err.code == "database_conflict" => continue,
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            }
        }
    }

    if !archived_ids.is_empty() {
        routes.office_reports.invalidate(Some(owner));
        routes.notify_attention_changed(owner, "bulk_archive_failed_workers");
    }

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "ok": true,
            "archivedCount": archived_ids.len(),
            "alreadyArchivedCount": already_archived_count,
            "skippedLiveCount": skipped_live_count,
            "assignmentIds": archived_ids,
        }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_retry_failed_worker(
    routes: &NativeRoutes,
    owner: i64,
    assignment_id: &str,
    project_path_raw: &str,
    coord_conv_opt: Option<&str>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let norm_project = normalize_project_path(project_path_raw);
    if norm_project.is_empty() {
        return v4_bad_request(method, "projectPath is required", path, request_id);
    }
    let record_opt = match find_owned_worker_assignment(routes, owner, assignment_id).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let bound_coord = projects::coordinator_conversation_id(routes, owner, &norm_project).await;
    let coord_id = coord_conv_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            record_opt.as_ref().and_then(|(_, val, _)| {
                val.get("parent_conversation_id")
                    .or_else(|| val.get("parentConversationId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        })
        .or(bound_coord.clone());
    let Some(coord_id) = coord_id else {
        return v4_not_found(
            method,
            "Bound coordinator for project not found",
            path,
            request_id,
        );
    };
    if let Some(ref expected_coord) = bound_coord {
        if *expected_coord != coord_id {
            return v4_forbidden(
                method,
                "Coordinator conversation does not match the bound project",
                path,
                request_id,
            );
        }
    } else if record_opt.is_none() {
        return v4_not_found(
            method,
            "Project coordinator binding not found for owner",
            path,
            request_id,
        );
    }

    let Some(port) = routes.dispatch_effects() else {
        return v4_service_unavailable(
            method,
            "Coordinator wake port is unavailable in this host process",
            path,
            request_id,
        );
    };
    let title = record_opt
        .as_ref()
        .and_then(|(_, val, _)| val.get("title").and_then(Value::as_str))
        .unwrap_or("");
    let err_summary = record_opt
        .as_ref()
        .map(|(_, val, _)| extract_worker_error_summary(val))
        .unwrap_or_default();
    let directive = format!(
        "[Owner Retry Request · assignment_id={assignment_id}]\nProject: {norm_project}\nTitle: {}\nLast error: {}\nAction required: Inspect failed assignment `{assignment_id}` and retry/rework it (or resolve the blocking precondition before re-dispatching).",
        if title.is_empty() { "(untitled)" } else { title },
        if err_summary.is_empty() { "(none recorded)" } else { err_summary.as_str() },
    );
    let now_ms = now_millis();
    let wake_key = format!(
        "owner-retry-worker:{}:{now_ms}",
        &sha256_hex(format!("{assignment_id}:{request_id}").as_bytes())[..12]
    );
    let wake_project = norm_project.clone();
    let wake_conv = coord_id.clone();
    let wake_key_owned = wake_key.clone();
    let directive_owned = directive;
    match crate::spawn_blocking(move || {
        port.wake_coordinator(
            owner,
            &wake_project,
            &wake_conv,
            &wake_key_owned,
            &directive_owned,
        )
    })
    .await
    {
        Ok(Ok(outcome)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &norm_project,
                &coord_id,
                &wake_key,
                outcome.as_str(),
                "owner_retry_failed_worker",
                None,
            );
            routes.notify_attention_changed(owner, "retry_failed_worker");
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "woke": true,
                    "outcome": outcome.as_str(),
                    "assignmentId": assignment_id,
                    "projectPath": norm_project,
                    "coordinatorConversationId": coord_id,
                    "wakeKey": wake_key,
                }),
                request_id,
            )
        }
        Ok(Err(err)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &norm_project,
                &coord_id,
                &wake_key,
                "error",
                "owner_retry_failed_worker",
                Some(&err),
            );
            v4_internal_error(
                method,
                &format!("Failed to wake Coordinator: {err}"),
                path,
                request_id,
            )
        }
        Err(err) => v4_internal_error(
            method,
            &format!("Coordinator wake task failed: {err}"),
            path,
            request_id,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_revive_lead(
    routes: &NativeRoutes,
    owner: i64,
    project_path_opt: Option<&str>,
    conv_id_opt: Option<&str>,
    reason_opt: Option<&str>,
    method: &Method,
    path: &str,
    fwd_headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let norm_project = project_path_opt
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let reason = reason_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Owner triggered revive_lead from Operations Center");

    if let Some(ref proj) = norm_project {
        let fwd_body = serde_json::to_vec(&json!({
            "path": proj,
            "mode": "all",
            "reason": reason,
        }))
        .unwrap_or_default();
        if let Some(resp) = projects::handle(
            routes,
            method,
            "/api/v4/project/coordination/progress/revive",
            None,
            fwd_headers,
            &fwd_body,
            principal,
            request_id,
        )
        .await
        {
            if resp.status().is_success() {
                let (parts, body) = resp.into_parts();
                if let Ok(collected) = http_body_util::BodyExt::collect(body).await {
                    let bytes = collected.to_bytes();
                    let woke = serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .and_then(|v| v.pointer("/data/woke").and_then(Value::as_bool))
                        .unwrap_or(false);
                    if woke {
                        routes.notify_attention_changed(owner, "revive_lead");
                        return Response::from_parts(parts, crate::full_body(bytes));
                    }
                }
            }
        }
    }

    // Fallback when board-only progress revive found no pending board task (e.g. Global Router,
    // Watchdog, unread inbox, or queued work): wake the verified owned lead directly.
    let target_project = if let Some(proj) = norm_project {
        proj
    } else if let Some(cid) = conv_id_opt.map(str::trim).filter(|s| !s.is_empty()) {
        let mut q = Map::new();
        q.insert("conv_id".to_owned(), Value::String(cid.to_owned()));
        q.insert("user_id".to_owned(), Value::from(owner));
        q.insert("derive_messages".to_owned(), Value::Bool(false));
        match routes.query("conversation.get", q).await {
            Ok(doc) => doc
                .pointer("/metadata/settings/projectPath")
                .or_else(|| doc.pointer("/settings/projectPath"))
                .and_then(Value::as_str)
                .map(normalize_project_path)
                .unwrap_or_default(),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    } else {
        return v4_bad_request(
            method,
            "projectPath or conversationId is required",
            path,
            request_id,
        );
    };
    if target_project.is_empty() {
        return v4_not_found(method, "Lead project binding not found", path, request_id);
    }
    let bound_conv = projects::coordinator_conversation_id(routes, owner, &target_project).await;
    let Some(target_conv) = bound_conv else {
        return v4_not_found(method, "Bound coordinator not found", path, request_id);
    };
    if let Some(requested_conv) = conv_id_opt.map(str::trim).filter(|s| !s.is_empty()) {
        if requested_conv != target_conv {
            return v4_forbidden(
                method,
                "conversationId does not match the bound lead for projectPath",
                path,
                request_id,
            );
        }
    }
    let Some(port) = routes.dispatch_effects() else {
        return v4_service_unavailable(
            method,
            "Coordinator wake port is unavailable in this host process",
            path,
            request_id,
        );
    };
    let now_ms = now_millis();
    let wake_key = format!(
        "owner-revive-lead:{}:{now_ms}",
        &sha256_hex(format!("{target_conv}:{request_id}").as_bytes())[..12]
    );
    let directive = format!(
        "[Owner Revive Lead]\nProject: {target_project}\nConversation: {target_conv}\nReason: {reason}\nAction required: Inspect your task board, inbox, failed workers, and queued work, then proceed."
    );
    let wake_project = target_project.clone();
    let wake_conv = target_conv.clone();
    let wake_key_owned = wake_key.clone();
    match crate::spawn_blocking(move || {
        port.wake_coordinator(
            owner,
            &wake_project,
            &wake_conv,
            &wake_key_owned,
            &directive,
        )
    })
    .await
    {
        Ok(Ok(outcome)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &target_project,
                &target_conv,
                &wake_key,
                outcome.as_str(),
                "owner_revive_lead",
                None,
            );
            routes.notify_attention_changed(owner, "revive_lead");
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "woke": true,
                    "disposition": "woken",
                    "outcome": outcome.as_str(),
                    "conversationId": target_conv,
                    "projectPath": target_project,
                    "wakeKey": wake_key,
                }),
                request_id,
            )
        }
        Ok(Err(err)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &target_project,
                &target_conv,
                &wake_key,
                "error",
                "owner_revive_lead",
                Some(&err),
            );
            v4_internal_error(
                method,
                &format!("Failed to wake Lead: {err}"),
                path,
                request_id,
            )
        }
        Err(err) => v4_internal_error(
            method,
            &format!("Lead wake task failed: {err}"),
            path,
            request_id,
        ),
    }
}

fn extract_overlapping_paths(details: &[Value]) -> Vec<String> {
    let mut paths = Vec::new();
    for entry in details {
        if let Some(s) = entry.as_str() {
            let p = s.split(':').next().unwrap_or(s).trim();
            if !p.is_empty() {
                paths.push(p.to_owned());
            }
        }
    }
    paths
}

async fn handle_sync_integration_branch(
    routes: &NativeRoutes,
    owner: i64,
    project_path_raw: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let norm_project = normalize_project_path(project_path_raw);
    if norm_project.is_empty() {
        return v4_bad_request(method, "projectPath is required", path, request_id);
    }
    if projects::coordinator_conversation_id(routes, owner, &norm_project)
        .await
        .is_none()
    {
        return v4_forbidden(
            method,
            "Project path is not bound to this owner",
            path,
            request_id,
        );
    }
    let proj_clone = norm_project.clone();
    let sync_result = crate::spawn_blocking(move || {
        let root = Path::new(&proj_clone);
        if !root.is_dir() || !root.join(".git").exists() {
            return Err((
                "not_git_repo",
                "Project path is not a Git repository".to_owned(),
            ));
        }
        let ahead_refs = tofu_project::git_landing_engine::list_ahead_integration_refs(root)
            .map_err(|e| ("git_failed", format!("Failed to inspect integration refs: {e}")))?;
        let ahead_branches: Vec<String> = ahead_refs
            .iter()
            .filter_map(|row| row.get("integrationRef").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        if ahead_branches.is_empty() {
            return Ok(json!({
                "ok": true,
                "synced": false,
                "status": "up_to_date",
                "projectPath": proj_clone,
                "landed": [],
                "remainingAhead": 0,
            }));
        }
        let env: HashMap<String, String> = std::env::vars().collect();
        let mut landed: Vec<Value> = Vec::new();
        for branch in &ahead_branches {
            match tofu_project::git_landing_engine::sync_integration_ref_to_checkout_with_env(
                root, branch, &env,
            ) {
                Ok(val) => {
                    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
                    if status == "checkout_conflict" || status == "refused" {
                        let reason = val
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("local edits overlap the landing")
                            .to_owned();
                        let overlapping_paths: Vec<String> = val
                            .get("overlappingPaths")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let details = val
                            .get("paths")
                            .or_else(|| val.get("details"))
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let overlapping_paths = if overlapping_paths.is_empty() {
                            extract_overlapping_paths(&details)
                        } else {
                            overlapping_paths
                        };
                        let recovery = val
                            .get("advice")
                            .or_else(|| val.get("recovery"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        return Ok(json!({
                            "ok": false,
                            "synced": false,
                            "status": "CheckoutConflict",
                            "code": "CheckoutConflict",
                            "error": "CheckoutConflict",
                            "projectPath": proj_clone,
                            "branch": branch,
                            "integrationRef": branch,
                            "aheadCount": val.get("aheadCount").and_then(Value::as_u64).unwrap_or(0),
                            "reason": reason,
                            "overlappingPaths": overlapping_paths,
                            "details": details,
                            "recovery": recovery,
                            "landed": landed,
                        }));
                    }
                    landed.push(json!({
                        "branch": branch,
                        "result": val,
                    }));
                }
                Err(tofu_project::ProjectError::PublicationRefused { reason, recovery }) => {
                    return Ok(json!({
                        "ok": false,
                        "synced": false,
                        "status": "CheckoutConflict",
                        "code": "CheckoutConflict",
                        "error": "CheckoutConflict",
                        "projectPath": proj_clone,
                        "branch": branch,
                        "reason": reason,
                        "overlappingPaths": [],
                        "recovery": recovery,
                        "landed": landed,
                    }));
                }
                Err(tofu_project::ProjectError::WorkspaceBusy(reason)) => {
                    return Ok(json!({
                        "ok": false,
                        "synced": false,
                        "status": "CheckoutConflict",
                        "code": "CheckoutConflict",
                        "error": "CheckoutConflict",
                        "projectPath": proj_clone,
                        "branch": branch,
                        "reason": reason,
                        "overlappingPaths": [],
                        "landed": landed,
                    }));
                }
                Err(err) => {
                    return Err(("landing_failed", err.to_string()));
                }
            }
        }
        let (remaining_ahead, _) = inspect_git_integration_status_sync(&proj_clone);
        Ok(json!({
            "ok": true,
            "synced": true,
            "status": "synced",
            "projectPath": proj_clone,
            "landed": landed,
            "remainingAhead": remaining_ahead,
        }))
    })
    .await;

    match sync_result {
        Ok(Ok(payload)) => {
            if payload.get("synced").and_then(Value::as_bool) == Some(true) {
                routes.notify_attention_changed(owner, "sync_integration_branch");
            }
            v4_json_response(method, StatusCode::OK, &payload, request_id)
        }
        Ok(Err((code, msg))) => {
            v4_problem_with_code(method, StatusCode::CONFLICT, code, &msg, path, request_id)
        }
        Err(err) => v4_internal_error(
            method,
            &format!("Integration sync task failed: {err}"),
            path,
            request_id,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_attention_act(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_conversations_owner(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let action = match require_non_empty(&parsed, "action") {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let fallback_idem = format!("attention-act:{request_id}");
    let fwd_headers = headers_with_idempotency(headers, &fallback_idem);

    // Owner-scoped operations & bulk question triage actions (accepting optional `kind`).
    match action {
        "clear_pending_queue" => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return match conversations::clear_pending_queue_items(routes, owner, conv_id).await {
                Ok((removed_count, remaining_active_count)) => v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "scope": "pending",
                        "conversationId": conv_id,
                        "removedCount": removed_count,
                        "remainingActiveCount": remaining_active_count,
                    }),
                    request_id,
                ),
                Err(err) => v4_storage_problem(method, &err, path, request_id, false),
            };
        }
        "dismiss_question" => {
            let qid = match parsed
                .get("questionId")
                .or_else(|| parsed.get("guidanceId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(v) => v,
                None => return v4_bad_request(method, "questionId is required", path, request_id),
            };
            let conv_id_opt = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let reason_opt = parsed.get("reason").and_then(Value::as_str);
            return match router::proactive_questions::dismiss_proactive_question_in_conv(
                routes,
                owner,
                qid,
                conv_id_opt,
                reason_opt,
            )
            .await
            {
                Ok(payload) => v4_json_response(method, StatusCode::OK, &payload, request_id),
                Err(router::proactive_questions::QuestionTriageError::NotFound(msg)) => {
                    v4_not_found(method, &msg, path, request_id)
                }
                Err(router::proactive_questions::QuestionTriageError::Conflict(msg)) => {
                    v4_conflict(method, &msg, path, request_id)
                }
                Err(router::proactive_questions::QuestionTriageError::Storage(err)) => {
                    v4_storage_problem(method, &err, path, request_id, false)
                }
            };
        }
        "bulk_confirm_default" => {
            let qids = match optional_string_list(&parsed, "questionIds") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id_opt = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return match router::proactive_questions::bulk_confirm_default_questions(
                routes,
                owner,
                qids.as_deref(),
                conv_id_opt,
            )
            .await
            {
                Ok(payload) => v4_json_response(method, StatusCode::OK, &payload, request_id),
                Err(err) => v4_storage_problem(method, &err, path, request_id, false),
            };
        }
        "bulk_dismiss_questions" => {
            let qids = match optional_string_list(&parsed, "questionIds") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id_opt = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let reason_opt = parsed.get("reason").and_then(Value::as_str);
            return match router::proactive_questions::bulk_dismiss_questions(
                routes,
                owner,
                qids.as_deref(),
                conv_id_opt,
                reason_opt,
            )
            .await
            {
                Ok(payload) => v4_json_response(method, StatusCode::OK, &payload, request_id),
                Err(err) => v4_storage_problem(method, &err, path, request_id, false),
            };
        }
        "retry_failed_worker" => {
            let assignment_id = match require_non_empty(&parsed, "assignmentId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let coord_opt = parsed
                .get("coordinatorConversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return handle_retry_failed_worker(
                routes,
                owner,
                assignment_id,
                project_path,
                coord_opt,
                method,
                path,
                request_id,
            )
            .await;
        }
        "archive_failed_worker" => {
            let assignment_id = match require_non_empty(&parsed, "assignmentId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return handle_archive_failed_worker(
                routes,
                owner,
                assignment_id,
                method,
                path,
                request_id,
            )
            .await;
        }
        "bulk_archive_failed_workers" => {
            let project_opt = parsed
                .get("projectPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let ids_opt = match optional_string_list(&parsed, "assignmentIds") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return handle_bulk_archive_failed_workers(
                routes,
                owner,
                project_opt,
                ids_opt.as_deref(),
                method,
                path,
                request_id,
            )
            .await;
        }
        "revive_lead" => {
            let project_opt = parsed
                .get("projectPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let conv_opt = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let reason_opt = parsed.get("reason").and_then(Value::as_str);
            return handle_revive_lead(
                routes,
                owner,
                project_opt,
                conv_opt,
                reason_opt,
                method,
                path,
                &fwd_headers,
                principal,
                request_id,
            )
            .await;
        }
        "sync_integration_branch" => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return handle_sync_integration_branch(
                routes,
                owner,
                project_path,
                method,
                path,
                request_id,
            )
            .await;
        }
        _ => {}
    }

    let kind = match require_non_empty(&parsed, "kind") {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let resp = match (kind, action) {
        // 1. Answer ask_human / request_user_decision via canonical supervision intervene(answer).
        ("ask_human" | "request_user_decision", "answer") => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let guidance_id = match require_non_empty(&parsed, "guidanceId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let response_text = match require_non_empty(&parsed, "response") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = format!("/api/v4/conversations/{conv_id}/intervene");
            let fwd_body = serde_json::to_vec(&json!({
                "action": "answer",
                "guidance_id": guidance_id,
                "response": response_text,
                "reason": "attention_center_answer",
            }))
            .unwrap_or_default();
            conversations::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Conversation intervene unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 2. Confirm default on non-blocking owner question.
        ("ask_human" | "request_user_decision", "confirm_default") => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let guidance_id = match require_non_empty(&parsed, "guidanceId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_body = serde_json::to_vec(&json!({
                "coordinatorId": conv_id,
                "guidanceId": guidance_id,
            }))
            .unwrap_or_default();
            router::handle(
                routes,
                method,
                "/api/v4/router/questions/confirm-default",
                None,
                &fwd_headers,
                &fwd_body,
                peer_ip,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "Confirm default unavailable", path, request_id)
            })
        }
        // 3. Approve / deny live write-approval gate.
        ("write_approval", "approve" | "deny") => {
            let approval_id = match require_non_empty(&parsed, "approvalId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_body = serde_json::to_vec(&json!({
                "approvalId": approval_id,
                "approved": action == "approve",
            }))
            .unwrap_or_default();
            project_workspace::handle(
                routes,
                method,
                "/api/v4/project/write-approval",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| v4_not_found(method, "Write approval unavailable", path, request_id))
        }
        // 4. Send stdin text or EOF to a waiting subprocess.
        ("stdin_request", "send_stdin" | "send_eof") => {
            let stdin_id = match require_non_empty(&parsed, "stdinId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let input_text = parsed.get("input").and_then(Value::as_str).unwrap_or("");
            let fwd_body = serde_json::to_vec(&json!({
                "stdinId": stdin_id,
                "input": input_text,
                "eof": action == "send_eof",
                "convId": conv_id,
            }))
            .unwrap_or_default();
            conversations::handle(
                routes,
                method,
                "/api/v4/chat/stdin-response",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| v4_not_found(method, "Stdin response unavailable", path, request_id))
        }
        // 5. Explicitly recheck & wake Coordinator for an owner_action or dangling_decision task.
        ("board_owner_action" | "dangling_decision", "recheck") => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let task_key = parsed
                .get("taskKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mode = if kind == "dangling_decision" {
                "dangling_decision"
            } else {
                "owner_action"
            };
            let reason = parsed
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if kind == "dangling_decision" {
                    "Owner requested Coordinator to review or unblock dangling decision"
                } else {
                    "Owner confirmed external prerequisite handled; re-check and proceed"
                });
            let mut body_obj = Map::new();
            body_obj.insert("path".to_owned(), json!(project_path));
            body_obj.insert("mode".to_owned(), json!(mode));
            body_obj.insert("reason".to_owned(), json!(reason));
            if let Some(tk) = task_key {
                body_obj.insert("task_keys".to_owned(), json!([tk]));
            }
            let fwd_body = serde_json::to_vec(&Value::Object(body_obj)).unwrap_or_default();
            projects::handle(
                routes,
                method,
                "/api/v4/project/coordination/progress/revive",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "Progress revive unavailable", path, request_id)
            })
        }
        // 6. Send direct owner instruction to the owning Coordinator / conversation (bound to task context).
        (
            "board_owner_action" | "dangling_decision" | "overdue_commitment" | "blocked_report"
            | "decision_report",
            "reply",
        ) => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let message = match require_non_empty(&parsed, "message") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let task_title = parsed
                .get("taskTitle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let task_key = parsed
                .get("taskKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let formatted = match (task_title, task_key) {
                (Some(title), Some(key)) => {
                    format!("关于看板任务「{title}」（taskKey: {key}）：\n{message}")
                }
                (Some(title), None) => format!("关于看板任务「{title}」：\n{message}"),
                _ => message.to_owned(),
            };
            let fwd_path = format!("/api/v4/conversations/{conv_id}/intervene");
            let fwd_body = serde_json::to_vec(&json!({
                "action": "steer",
                "message": formatted,
                "reason": "attention_center_owner_reply",
            }))
            .unwrap_or_default();
            conversations::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Conversation intervene unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 7. Resolve a live DAG redline decision.
        ("dag_redline", "resolve") => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let decision_id = match require_non_empty(&parsed, "decisionId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let chosen_option_id = match require_non_empty(&parsed, "chosenOptionId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = format!("/api/v4/projects/decisions/{decision_id}/resolve");
            let query = format!(
                "path={}",
                crate::routes::percent_encode_component(project_path)
            );
            let fwd_body = serde_json::to_vec(&json!({
                "chosenOptionId": chosen_option_id,
            }))
            .unwrap_or_default();
            projects::handle(
                routes,
                method,
                &fwd_path,
                Some(&query),
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "DAG decision resolve unavailable", path, request_id)
            })
        }
        // 8. Approve / deny server lifecycle approval (admin scope enforced by config_surface).
        ("lifecycle_approval", "approve" | "deny") => {
            let approval_id = match require_non_empty(&parsed, "approvalId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = format!("/api/v4/update/lifecycle-approvals/{approval_id}/decide");
            let fwd_body = serde_json::to_vec(&json!({
                "decision": if action == "approve" { "approve" } else { "deny" },
            }))
            .unwrap_or_default();
            config_surface::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                &fwd_body,
                peer_ip,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Lifecycle approval decide unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 9. Approve / discard channel outbox draft.
        ("outbox_draft", "approve" | "discard") => {
            let item_id = match require_non_empty(&parsed, "itemId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = if action == "approve" {
                format!("/api/v4/channels/outbox/{item_id}/approve")
            } else {
                format!("/api/v4/channels/outbox/{item_id}/discard")
            };
            channels::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                b"{}",
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Channel outbox action unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 10. Mark unread coordinator report as read.
        ("blocked_report" | "decision_report" | "delivery_report", "mark_read") => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let turn_id = match require_non_empty(&parsed, "turnId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let binding_rev = parsed
                .get("bindingRevision")
                .and_then(is_strict_int)
                .unwrap_or(0);
            let fwd_body = serde_json::to_vec(&json!({
                "path": project_path,
                "conversationId": conv_id,
                "bindingRevision": binding_rev,
                "turnId": turn_id,
            }))
            .unwrap_or_default();
            projects::handle(
                routes,
                method,
                "/api/v4/project/coordination/reports/read",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "Report mark-read unavailable", path, request_id)
            })
        }
        // 11. Acknowledge durable owner-attention record (`router.owner.attention.v1`).
        ("owner_attention_record", "acknowledge") => {
            let record_id = match require_non_empty(&parsed, "recordId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return acknowledge_owner_attention_record(
                routes, owner, record_id, method, path, request_id,
            )
            .await;
        }
        _ => {
            return v4_bad_request(
                method,
                &format!("Unsupported attention action ({kind}, {action})"),
                path,
                request_id,
            );
        }
    };

    if resp.status().is_success() {
        routes.notify_attention_changed(owner, kind);
    }
    resp
}
