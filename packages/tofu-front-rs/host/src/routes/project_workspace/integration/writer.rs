//! Browser registration and retirement of owner-scoped integration writers.

use super::*;
use std::path::Path;
use tofu_project::git_lanes_engine::{integration_project_root, integration_writer};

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
    let fields: &[&str] = if register {
        &["path", "title", "workId", "workspacePath"]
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
    let Some(project) = active_project_path_opt(explicit) else {
        return v4_bad_request(method, "No project path is active", path, request_id);
    };
    let context =
        match tokio::task::spawn_blocking(move || integration_project_root(&project)).await {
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
    if !register {
        if existing.is_null() {
            return v4_not_found(
                method,
                "Integration workspace does not exist",
                path,
                request_id,
            );
        }
        if existing["state"] != "discarded" {
            let mut payload = identity();
            payload.insert("now".into(), json!(now_seconds()));
            if let Err(error) = routes
                .command("integration.workspace.discard", payload, command)
                .await
            {
                return v4_storage_problem(method, &error, path, request_id, false);
            }
        }
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({"ok":true,"workId":work,"state":"discarded"}),
            request_id,
        );
    }
    let Some(workspace) = parsed
        .get("workspacePath")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty() && !path.contains('\0'))
    else {
        return v4_bad_request(method, "workspacePath is required", path, request_id);
    };
    let title = parsed
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if title.chars().count() > 1000 {
        return v4_bad_request(method, "Workspace title is too long", path, request_id);
    }
    let root = context.clone();
    let checkout = expand_user_abs(workspace);
    let writer =
        match tokio::task::spawn_blocking(move || integration_writer(&root, Path::new(&checkout)))
            .await
        {
            Ok(Ok(writer)) => writer,
            Ok(Err(error)) => return v4_bad_request(method, &error.to_string(), path, request_id),
            Err(_) => return v4_internal_error(method, "internal_error", path, request_id),
        };
    let same = |row: &Value| {
        row["user_id"] == owner
            && row["project_root"] == json!(writer.project)
            && row["task_id"] == work
            && row["workspace_path"] == json!(writer.checkout)
            && row["title"] == title
            && !matches!(row["state"].as_str(), Some("discarded" | "merged") | None)
    };
    if same(&existing) {
        return v4_json_response(method, StatusCode::OK, &registration(&existing), request_id);
    }
    if !existing.is_null() {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "integration_workspace_conflict",
            "The work ID already has a different or retired registration",
            path,
            request_id,
        );
    }
    let mut payload = identity();
    payload.extend(json!({
        "title":title,"workspace_path":writer.checkout,"base_sha":writer.head,"origin_json":"{}",
        "managed":false,"require_absent":true,"now":now_seconds(),
    }).as_object().expect("registration fields").clone());
    let result = routes
        .command("integration.workspace.register", payload, command)
        .await;
    if let Err(error) = result {
        if error.code != "database_conflict" && !error.retryable {
            return v4_storage_problem(method, &error, path, request_id, false);
        }
        match routes.query("integration.workspace.get", identity()).await {
            Ok(row) if same(&row) => {
                return v4_json_response(method, StatusCode::OK, &registration(&row), request_id)
            }
            _ => return v4_storage_problem(method, &error, path, request_id, false),
        }
    }
    let row = json!({"task_id":work,"workspace_path":writer.checkout,"base_sha":writer.head,
        "state":"running","managed":false,"origin":{}});
    v4_json_response(method, StatusCode::OK, &registration(&row), request_id)
}

fn registration(row: &Value) -> Value {
    json!({"ok":true,"workId":row["task_id"],"workspacePath":row["workspace_path"],"baseSha":row["base_sha"],
        "state":row["state"],"managed":row["managed"] == true || row["managed"] == 1,"origin":row["origin"]})
}
