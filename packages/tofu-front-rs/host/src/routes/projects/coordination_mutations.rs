//! Recent projects, git root hints, browse/mkdir, report read receipts, and coordination bind/create handlers.

use super::*;

pub(super) async fn handle_recent(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = match routes.query("project.recent.list", payload).await {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut projects: Vec<Map<String, Value>> = raw
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();

    // Stamp `exists` on each recent project entry via non-blocking stat.
    let paths_to_check: Vec<String> = projects
        .iter()
        .map(|item| {
            item.get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        })
        .collect();
    let exists_flags = crate::spawn_blocking(move || {
        paths_to_check
            .into_iter()
            .map(|p| {
                if p.is_empty() {
                    false
                } else {
                    Path::new(&expand_tilde(&p)).is_dir()
                }
            })
            .collect::<Vec<bool>>()
    })
    .await
    .unwrap_or_else(|_| vec![true; projects.len()]);

    for (item, exists) in projects.iter_mut().zip(exists_flags) {
        item.insert("exists".to_owned(), Value::Bool(exists));
    }

    let data = json!({
        "projects": projects.into_iter().map(Value::Object).collect::<Vec<Value>>(),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

const RECENT_PROJECT_PATH_MAX_CHARS: usize = 4096;

const REPORT_CAS_ATTEMPTS: usize = 6;

fn abs_expanded_path(raw: &str) -> String {
    let expanded = expand_tilde(raw);
    let path = Path::new(&expanded);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized.to_string_lossy().into_owned()
}

pub(super) fn require_body_path(data: &Map<String, Value>) -> Result<String, ProjectRouteError> {
    let raw = data
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw.is_empty() {
        return Err(ProjectRouteError::BadRequest("path is required".to_owned()));
    }
    Ok(raw.to_owned())
}

pub(super) use tofu_bytes_util::truncate_chars;

pub(super) fn value_as_string(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

pub(super) async fn handle_recent_post(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match parsed.get("path") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(_) => return v4_bad_request(method, "path must be a string", path, request_id),
    };
    if !project_path.is_empty() {
        if project_path.chars().count() > RECENT_PROJECT_PATH_MAX_CHARS {
            return v4_bad_request(
                method,
                "project_path is required and bounded",
                path,
                request_id,
            );
        }
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(owner));
        payload.insert("project_path".to_owned(), Value::String(project_path));
        payload.insert("last_used".to_owned(), Value::from(now_millis() / 1000));
        let cmd_id = format!(
            "project.recent.touch:{}",
            random_hex(16).unwrap_or_else(|_| request_id.to_owned())
        );
        if let Err(err) = routes
            .command("project.recent.touch", payload, Some(cmd_id))
            .await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    }
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

pub(super) async fn handle_recent_delete(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    let cmd_id = format!(
        "project.recent.clear:{}",
        random_hex(16).unwrap_or_else(|_| request_id.to_owned())
    );
    if let Err(err) = routes
        .command("project.recent.clear", payload, Some(cmd_id))
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

pub(super) async fn handle_recent_relink(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["newPath", "oldPath"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let old_path = parsed
        .get("oldPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let new_path = parsed
        .get("newPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if old_path.is_empty() {
        return v4_bad_request(method, "No oldPath provided", path, request_id);
    }
    if new_path.is_empty() {
        return v4_bad_request(method, "No newPath provided", path, request_id);
    }
    let abs_new = abs_expanded_path(&new_path);
    let check_path = abs_new.clone();
    let is_dir = crate::spawn_blocking(move || Path::new(&check_path).is_dir())
        .await
        .unwrap_or(false);
    if !is_dir {
        return v4_bad_request(
            method,
            &format!("Directory not found: {abs_new}"),
            path,
            request_id,
        );
    }
    if old_path == abs_new {
        return v4_bad_request(
            method,
            "oldPath and newPath are identical",
            path,
            request_id,
        );
    }
    if old_path.chars().count() > RECENT_PROJECT_PATH_MAX_CHARS
        || abs_new.chars().count() > RECENT_PROJECT_PATH_MAX_CHARS
    {
        return v4_bad_request(
            method,
            "project_path is required and bounded",
            path,
            request_id,
        );
    }
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("old_path".to_owned(), Value::String(old_path));
    payload.insert("new_path".to_owned(), Value::String(abs_new));
    let cmd_id = format!(
        "project.relink:{}",
        random_hex(16).unwrap_or_else(|_| request_id.to_owned())
    );
    match routes
        .command("project.relink", payload, Some(cmd_id))
        .await
    {
        Ok(res) => {
            let out = if res.is_object() { res } else { json!({}) };
            v4_json_response(method, StatusCode::OK, &out, request_id)
        }
        Err(err) if err.code == "database_not_found" => v4_not_found(
            method,
            "Old path is not in recent projects",
            path,
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

pub(super) async fn handle_git_root_hint(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if raw_path.is_empty() {
        return v4_bad_request(method, "No path provided", path, request_id);
    }
    let abs_path = abs_expanded_path(&raw_path);
    let probe = abs_path.clone();
    let result = crate::spawn_blocking(move || {
        let root = Path::new(&probe);
        if !root.is_dir() {
            return None;
        }
        let mut current = root.to_path_buf();
        loop {
            if current.join(".git").exists() {
                return Some(Some(current.to_string_lossy().into_owned()));
            }
            if !current.pop() {
                return Some(None);
            }
        }
    })
    .await
    .ok()
    .flatten();
    let Some(git_root) = result else {
        return v4_bad_request(
            method,
            &format!("Directory not found: {abs_path}"),
            path,
            request_id,
        );
    };
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"path": abs_path, "gitRoot": git_root}),
        request_id,
    )
}

pub(super) async fn handle_coordination_reports_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["path", "conversationId", "bindingRevision", "turnId"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let (Some(raw_path), Some(conv_id), Some(binding_rev), Some(turn_id)) = (
        parsed
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 4096),
        parsed
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 256),
        parsed
            .get("bindingRevision")
            .and_then(is_strict_int)
            .filter(|&v| v >= 1),
        parsed
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 256),
    ) else {
        return v4_bad_request(
            method,
            "Invalid Coordinator report reportReadRequest",
            path,
            request_id,
        );
    };
    let project = normalize_project_path(raw_path.trim());
    if project.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }

    let head_key = report_head_key(owner, &project);
    let mut updated_or_noop = false;
    for _ in 0..REPORT_CAS_ATTEMPTS {
        let binding = match read_coordination_binding(routes, owner, &project).await {
            Ok(b) => b,
            Err(err) => return project_error_response(method, path, request_id, err),
        };
        if binding.availability != "available"
            || binding.conversation_id != conv_id
            || binding.revision != binding_rev
        {
            return v4_forbidden(method, "forbidden", path, request_id);
        }

        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(REPORT_HEAD_NAMESPACE.to_owned()),
        );
        get_payload.insert("key".to_owned(), Value::String(head_key.clone()));
        get_payload.insert("user_id".to_owned(), Value::from(owner));
        let raw = match routes.query("record.get", get_payload).await {
            Ok(val) => val,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if raw.is_null() {
            updated_or_noop = true;
            break;
        }
        let Some(row) = raw.as_object() else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid Coordinator report record"),
                path,
                request_id,
                false,
            );
        };
        let Some(version) = row
            .get("version")
            .and_then(is_strict_int)
            .filter(|&v| v >= 1)
        else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid Coordinator report record"),
                path,
                request_id,
                false,
            );
        };
        let Some(mut head) = row.get("value").and_then(Value::as_object).cloned() else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid Coordinator report record"),
                path,
                request_id,
                false,
            );
        };
        let Some(scope) = head.get("scope").and_then(Value::as_object) else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid Coordinator report record"),
                path,
                request_id,
                false,
            );
        };
        let scope_rev = json_i64(scope.get("bindingRevision"));
        if scope_rev > binding_rev {
            return v4_forbidden(method, "forbidden", path, request_id);
        }
        let scope_matches = scope.get("owner").and_then(Value::as_i64) == Some(owner)
            && scope.get("projectPath").and_then(Value::as_str) == Some(project.as_str())
            && scope.get("coordinatorId").and_then(Value::as_str) == Some(conv_id)
            && scope_rev == binding_rev;
        if !scope_matches {
            updated_or_noop = true;
            break;
        }
        let latest_turn = head
            .get("latest")
            .and_then(Value::as_object)
            .and_then(|l| l.get("turnId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let latest_ord = head
            .get("latest")
            .and_then(Value::as_object)
            .map(|l| json_i64(l.get("ordinal")))
            .unwrap_or(-1);
        let cur_read_ord = json_i64(head.get("readOrdinal"));
        if latest_turn != turn_id || latest_ord <= cur_read_ord {
            updated_or_noop = true;
            break;
        }
        head.insert("readOrdinal".to_owned(), Value::from(latest_ord));
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(REPORT_HEAD_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(head_key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(head));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        let cmd_id = format!(
            "coordinator-report-cas:{}",
            random_hex(16).unwrap_or_else(|_| request_id.to_owned())
        );
        match routes
            .command("record.put", put_payload, Some(cmd_id))
            .await
        {
            Ok(_) => {
                updated_or_noop = true;
                break;
            }
            Err(err) if err.code == "database_conflict" || err.retryable => continue,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
    if !updated_or_noop {
        let conflict = RouteStorageError::new(
            "database_conflict",
            "Report attention changed; refresh before retrying",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &conflict, path, request_id, false);
    }

    routes.notify_conv_changed(owner, conv_id, None, false);
    routes.notify_project_push(
        owner,
        &project,
        &json!({
            "type": "project_brain_changed",
            "projectSequence": now_millis(),
            "projectKey": project,
            "kind": "coordinator_report",
            "conversationId": conv_id,
        }),
    );

    routes.notify_attention_changed(owner, "coordinator_report");
    match read_coordinator_reports(routes, owner, &project).await {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

pub(super) async fn handle_coordination_bind(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["path", "conversationId", "expectedRevision"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_path = parsed.get("path").and_then(Value::as_str).unwrap_or("");
    let (project_path, key) = match coordination_identity(owner, raw_path) {
        Ok(pair) => pair,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let Some(conv_id) = parsed.get("conversationId").and_then(Value::as_str) else {
        return v4_bad_request(method, "Invalid conversationId", path, request_id);
    };
    if conv_id.chars().count() > 256 || conv_id != conv_id.trim() {
        return v4_bad_request(method, "Invalid conversationId", path, request_id);
    }
    let Some(expected_rev) = parsed
        .get("expectedRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return v4_bad_request(
            method,
            "expectedRevision must be a non-negative integer",
            path,
            request_id,
        );
    };
    let cmd_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if cmd_id.is_empty() || cmd_id.chars().count() > 256 {
        return v4_bad_request(method, "Idempotency-Key is required", path, request_id);
    }

    if !conv_id.is_empty() {
        let current = match read_coordination_binding(routes, owner, &project_path).await {
            Ok(b) => b,
            Err(err) => return project_error_response(method, path, request_id, err),
        };
        if current.availability == "available" && current.conversation_id == conv_id {
            return v4_json_response(method, StatusCode::OK, &current.to_json(), request_id);
        }
        return v4_bad_request(
            method,
            "Create a new coordinator; existing conversations cannot be selected",
            path,
            request_id,
        );
    }

    let receipt_key = sha256_hex(format!("{key}\0{cmd_id}").as_bytes());
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String(COORDINATION_NAMESPACE.to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert(
        "value".to_owned(),
        json!({
            "user_id": owner,
            "projectPath": project_path,
            "conversationId": "",
        }),
    );
    put_payload.insert("expected_version".to_owned(), Value::from(expected_rev));
    if let Err(err) = routes
        .command(
            "record.put",
            put_payload,
            Some(format!("project-coordination:{receipt_key}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }

    match read_coordination_binding(routes, owner, &project_path).await {
        Ok(binding) => v4_json_response(method, StatusCode::OK, &binding.to_json(), request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

pub(super) fn require_scope_owner(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    scope: &str,
    request_id: &str,
) -> Result<i64, Box<Response<BoxBody>>> {
    let Some(ctx) = principal else {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    };
    let Some(owner) = require_owner_id(Some(ctx)) else {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    };
    if !ctx.has_scope(scope) {
        return Err(Box::new(v4_forbidden(
            method,
            &format!("Missing required scope: {scope}"),
            path,
            request_id,
        )));
    }
    Ok(owner)
}

fn abs_lexical_path(raw: &str) -> PathBuf {
    let expanded = expand_tilde(raw);
    let candidate = PathBuf::from(expanded);
    let base = if candidate.is_absolute() {
        candidate
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(candidate)
    };
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

pub(super) fn is_forbidden_create_path(abs_path: &str) -> bool {
    if abs_path.is_empty() {
        return true;
    }
    let norm = abs_lexical_path(abs_path);
    let p = norm.to_string_lossy();
    let p_cmp = if p.len() > 1 && !(p.len() == 3 && p.as_bytes()[1] == b':') {
        p.trim_end_matches('/')
    } else {
        p.as_ref()
    };
    for forb in FORBIDDEN_CREATE_ROOTS {
        let forb_cmp = if forb.len() > 1 && !(forb.len() == 3 && forb.as_bytes()[1] == b':') {
            forb.trim_end_matches('/')
        } else {
            forb
        };
        if p_cmp == forb_cmp {
            return true;
        }
        if FORBIDDEN_DESCENDANT_ROOTS.contains(&forb) {
            let prefix = format!("{forb}/");
            if p_cmp.starts_with(&prefix) {
                return true;
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && home != "~" {
            let home_cmp = home.trim_end_matches('/');
            let home_cmp = if home_cmp.is_empty() { "/" } else { home_cmp };
            if p_cmp == home_cmp {
                return true;
            }
        }
    }
    false
}

pub(super) async fn handle_browse(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, true, false, Some(&["path", "showHidden"])) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let (path_arg, show_hidden) = match parse_browse_request(&parsed) {
        Ok(params) => params,
        Err(detail) => return v4_bad_request(method, detail, path, request_id),
    };
    match browse_directory(path_arg, show_hidden).await {
        Ok(value) => v4_json_response(method, StatusCode::OK, &value, request_id),
        Err(detail) => v4_bad_request(method, &detail, path, request_id),
    }
}

pub(crate) fn parse_browse_request(
    params: &Map<String, Value>,
) -> Result<(Option<String>, bool), &'static str> {
    if params
        .keys()
        .any(|key| !matches!(key.as_str(), "path" | "showHidden"))
    {
        return Err("Unknown project browse parameter");
    }
    let path = match params.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(path)) => {
            if path.chars().count() > BROWSE_PATH_MAX_CHARS || path.contains('\0') {
                return Err("path exceeds the project browse limit");
            }
            let path = path.trim();
            (!path.is_empty()).then(|| path.to_owned())
        }
        _ => return Err("path must be a string"),
    };
    let show_hidden = match params.get("showHidden") {
        None => false,
        Some(Value::Bool(show_hidden)) => *show_hidden,
        _ => return Err("showHidden must be a boolean"),
    };
    Ok((path, show_hidden))
}

async fn browse_directory(req_path: Option<String>, show_hidden: bool) -> Result<Value, String> {
    start_browse_directory(req_path, show_hidden)
        .await
        .unwrap_or_else(|_| Err("Unable to browse directory".to_owned()))
}

pub(crate) fn start_browse_directory(
    req_path: Option<String>,
    show_hidden: bool,
) -> crate::BlockingJoinHandle<Result<Value, String>> {
    crate::spawn_blocking(move || -> Result<Value, String> {
        let raw_target = match req_path.as_deref() {
            None | Some("~") => std::env::var("HOME").unwrap_or_else(|_| "/".to_owned()),
            Some(s) => s.to_owned(),
        };
        let abs_path_buf = abs_lexical_path(&raw_target);
        let abs_path = abs_path_buf.to_string_lossy().into_owned();
        if !abs_path_buf.is_dir() {
            return Err(format!("Not a directory: {abs_path}"));
        }
        let parent_str = abs_path_buf
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| abs_path.clone());
        let parent_val = if parent_str != abs_path {
            Value::String(parent_str)
        } else {
            Value::Null
        };

        let entries = std::fs::read_dir(&abs_path_buf)
            .map_err(|_| format!("Unable to browse: {abs_path}"))?;
        let mut dirs: Vec<(String, Map<String, Value>)> = Vec::new();
        let mut files_count: usize = 0;
        let mut truncated = false;
        let mut scanned_entries: usize = 0;
        let mut response_bytes = abs_path.len() + 256;

        for entry_res in entries {
            if scanned_entries >= PROJECT_BROWSE_MAX_ENTRIES {
                truncated = true;
                break;
            }
            scanned_entries += 1;
            let Ok(entry) = entry_res else {
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if ft.is_dir() {
                if !show_hidden && name.starts_with('.') {
                    continue;
                }
                if dirs.len() >= PROJECT_BROWSE_MAX_DIRS {
                    truncated = true;
                    break;
                }
                let entry_path = entry.path().to_string_lossy().into_owned();
                let entry_bytes = name.len() + entry_path.len() + 128;
                if response_bytes + entry_bytes > PROJECT_BROWSE_RESPONSE_BYTES {
                    truncated = true;
                    break;
                }
                let mut item = Map::new();
                let hidden = name.starts_with('.');
                let sort_key = name.to_lowercase();
                item.insert("name".to_owned(), Value::String(name));
                item.insert("path".to_owned(), Value::String(entry_path));
                item.insert("itemCount".to_owned(), Value::from(0));
                item.insert("hasCode".to_owned(), Value::Bool(false));
                item.insert("hidden".to_owned(), Value::Bool(hidden));
                item.insert("detailsDeferred".to_owned(), Value::Bool(true));
                dirs.push((sort_key, item));
                response_bytes += entry_bytes;
            } else if ft.is_file() {
                files_count += 1;
            }
        }
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        let dirs_val: Vec<Value> = dirs.into_iter().map(|(_, m)| Value::Object(m)).collect();
        Ok(json!({
            "path": abs_path,
            "parent": parent_val,
            "dirs": dirs_val,
            "filesCount": files_count,
            "showHidden": show_hidden,
            "truncated": truncated,
            "scannedEntries": scanned_entries,
            "countsExact": !truncated,
        }))
    })
}

pub(super) async fn handle_mkdir(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["name", "parent"])) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let parent = parsed
        .get("parent")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let name = parsed
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if parent.is_empty() {
        return v4_bad_request(method, "parent is required", path, request_id);
    }
    if name.is_empty() {
        return v4_bad_request(method, "name is required", path, request_id);
    }

    let result = crate::spawn_blocking(move || -> Result<Value, String> {
        let abs_parent_buf = abs_lexical_path(&parent);
        let abs_parent = abs_parent_buf.to_string_lossy().into_owned();
        if !abs_parent_buf.is_dir() {
            return Err(format!("Not a directory: {abs_parent}"));
        }
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
        {
            return Err("Invalid folder name — use a single name without slashes".to_owned());
        }
        let abs_path_buf = abs_parent_buf.join(&name);
        if abs_path_buf.parent() != Some(abs_parent_buf.as_path()) {
            return Err("Invalid folder name".to_owned());
        }
        let abs_path = abs_path_buf.to_string_lossy().into_owned();
        if is_forbidden_create_path(&abs_path) {
            return Err(format!(
                "Refusing to create a folder at a system path: {abs_path}"
            ));
        }
        if abs_path_buf.exists() || std::fs::symlink_metadata(&abs_path_buf).is_ok() {
            return Err(format!("Already exists: {name}"));
        }
        match std::fs::create_dir(&abs_path_buf) {
            Ok(()) => Ok(json!({
                "path": abs_path,
                "name": name,
                "parent": abs_parent,
            })),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                Err(format!("Permission denied: {abs_parent}"))
            }
            Err(err) => Err(format!("Cannot create folder: {err}")),
        }
    })
    .await
    .unwrap_or_else(|_| Err("Cannot create folder".to_owned()));

    match result {
        Ok(val) => v4_json_response(method, StatusCode::OK, &val, request_id),
        Err(msg) => v4_bad_request(method, &msg, path, request_id),
    }
}

pub(super) async fn handle_coordination_create(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["expectedRevision", "folderId", "path"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw_path.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }
    let folder_id = parsed
        .get("folderId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    // Verify folder ownership and project membership via `data/config/folders.json`.
    let Ok(folders_list) = crate::routes::folders::list_owned_folders(routes, owner).await else {
        return v4_internal_error(method, "Internal server error", path, request_id);
    };
    let folder = folders_list.into_iter().find(|row| {
        row.get("id").and_then(Value::as_str) == Some(folder_id.as_str()) && !folder_id.is_empty()
    });
    let Some(folder_obj) = folder.as_ref().and_then(Value::as_object) else {
        return v4_forbidden(method, "forbidden", path, request_id);
    };
    let mut folder_paths: Vec<String> = folder_obj
        .get("projectPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(normalize_project_path)
                .collect()
        })
        .unwrap_or_default();
    if folder_paths.is_empty() {
        let single = folder_obj
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or("");
        folder_paths.push(normalize_project_path(single));
    }
    let norm_path = normalize_project_path(raw_path);
    if !folder_paths.iter().any(|p| p == &norm_path) {
        return v4_bad_request(
            method,
            "Project does not belong to the selected folder",
            path,
            request_id,
        );
    }

    let cmd_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if cmd_id.is_empty() || cmd_id.chars().count() > 256 {
        return v4_bad_request(method, "Idempotency-Key is required", path, request_id);
    }

    let (project_path, key) = match coordination_identity(owner, &norm_path) {
        Ok(pair) => pair,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let current = match read_coordination_binding(routes, owner, &project_path).await {
        Ok(b) => b,
        Err(err) => return project_error_response(method, path, request_id, err),
    };

    if current.availability != "available" {
        // Mirror `_ensure_project_router` -> `bindings.provision(..., command_id='route-to-project')`.
        let identity =
            &sha256_hex(format!("{key}\0{}\0route-to-project", current.revision).as_bytes())[..32];
        let conv_id = format!("coordinator-{identity}");
        let mut get_p = Map::new();
        get_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
        get_p.insert("user_id".to_owned(), Value::from(owner));
        get_p.insert("derive_messages".to_owned(), Value::Bool(false));
        let mut existing = match routes.query("conversation.get", get_p.clone()).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if existing.is_null() {
            let mut create_p = Map::new();
            create_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
            create_p.insert("user_id".to_owned(), Value::from(owner));
            create_p.insert(
                "title".to_owned(),
                Value::String(PROJECT_ROUTER_TITLE.to_owned()),
            );
            create_p.insert(
                "settings".to_owned(),
                json!({
                    "folderId": folder_id,
                    "projectPath": project_path,
                    PROVISION_SETTING: identity,
                }),
            );
            if let Err(err) = routes
                .command(
                    "conversation.create",
                    create_p,
                    Some(format!("coordinator-provision:{identity}")),
                )
                .await
            {
                return v4_storage_problem(method, &err, path, request_id, false);
            }
            existing = match routes.query("conversation.get", get_p).await {
                Ok(v) => v,
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            };
        }
        let actual_settings = existing
            .get("settings")
            .and_then(Value::as_object)
            .or_else(|| {
                existing
                    .get("metadata")
                    .and_then(|m| m.get("settings"))
                    .and_then(Value::as_object)
            });
        let marker_ok = actual_settings.is_some_and(|s| {
            s.get("projectPath").and_then(Value::as_str) == Some(project_path.as_str())
                && s.get(PROVISION_SETTING).and_then(Value::as_str) == Some(identity)
        });
        if !marker_ok {
            return v4_conflict(
                method,
                "Coordinator provision identity is not ours",
                path,
                request_id,
            );
        }
        let receipt_key = sha256_hex(format!("{key}\0provision:{identity}").as_bytes());
        let mut put_p = Map::new();
        put_p.insert(
            "namespace".to_owned(),
            Value::String(COORDINATION_NAMESPACE.to_owned()),
        );
        put_p.insert("key".to_owned(), Value::String(key));
        put_p.insert(
            "value".to_owned(),
            json!({
                "user_id": owner,
                "projectPath": project_path,
                "conversationId": conv_id,
            }),
        );
        put_p.insert("expected_version".to_owned(), Value::from(current.revision));
        if let Err(err) = routes
            .command(
                "record.put",
                put_p,
                Some(format!("project-coordination:{receipt_key}")),
            )
            .await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        return match read_coordination_binding(routes, owner, &project_path).await {
            Ok(binding) => v4_json_response(method, StatusCode::OK, &binding.to_json(), request_id),
            Err(err) => project_error_response(method, path, request_id, err),
        };
    }

    // Available Router already exists: replace only at exact current `expectedRevision`.
    let Some(expected_rev) = parsed
        .get("expectedRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return v4_bad_request(
            method,
            "expectedRevision must be a non-negative integer",
            path,
            request_id,
        );
    };
    if folder_id.is_empty() || folder_id.chars().count() > 256 || folder_id != folder_id.trim() {
        return v4_bad_request(method, "Invalid folderId", path, request_id);
    }
    if expected_rev < current.revision {
        return v4_json_response(method, StatusCode::OK, &current.to_json(), request_id);
    }
    if expected_rev != current.revision {
        return v4_conflict(
            method,
            "Project coordinator binding changed",
            path,
            request_id,
        );
    }
    let identity = random_hex(16).unwrap_or_else(|_| format!("{:032x}", now_millis()));
    let conv_id = format!("coordinator-{identity}");
    let mut check_p = Map::new();
    check_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    check_p.insert("user_id".to_owned(), Value::from(owner));
    check_p.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", check_p).await {
        Ok(Value::Null) => {}
        Ok(_) => {
            return v4_conflict(
                method,
                "Coordinator creation identity already exists",
                path,
                request_id,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }
    let now = now_millis();
    let mut create_p = Map::new();
    create_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    create_p.insert("user_id".to_owned(), Value::from(owner));
    create_p.insert(
        "title".to_owned(),
        Value::String(PROJECT_ROUTER_TITLE.to_owned()),
    );
    create_p.insert("created_at".to_owned(), Value::from(now));
    create_p.insert("updated_at".to_owned(), Value::from(now));
    create_p.insert(
        "settings".to_owned(),
        json!({"projectPath": project_path, "folderId": folder_id}),
    );
    if let Err(err) = routes
        .command(
            "conversation.create",
            create_p,
            Some(format!("coordinator-create:{identity}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    let receipt_key = sha256_hex(format!("{key}\0create:{identity}").as_bytes());
    let mut put_p = Map::new();
    put_p.insert(
        "namespace".to_owned(),
        Value::String(COORDINATION_NAMESPACE.to_owned()),
    );
    put_p.insert("key".to_owned(), Value::String(key));
    put_p.insert(
        "value".to_owned(),
        json!({
            "user_id": owner,
            "projectPath": project_path,
            "conversationId": conv_id,
        }),
    );
    put_p.insert("expected_version".to_owned(), Value::from(expected_rev));
    if let Err(err) = routes
        .command(
            "record.put",
            put_p,
            Some(format!("project-coordination:{receipt_key}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    match read_coordination_binding(routes, owner, &project_path).await {
        Ok(binding) => v4_json_response(method, StatusCode::OK, &binding.to_json(), request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}
