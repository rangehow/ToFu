//! Responsibility control and coordination shared-files read, refresh, and registration handlers.

use super::*;

pub(super) const SHARED_FILES_MAX_CONTENT_BYTES: usize = 262_144;

pub(super) const SHARED_FILES_MAX_ENTRIES: usize = 128;

pub(super) const SHARED_FILES_MAX_RECORD_BYTES: usize = 524_288;

pub(super) const SHARED_FILES_MAX_PATH_BYTES: usize = 1024;

pub(super) const SHARED_FILES_MAX_PURPOSE_BYTES: usize = 512;

pub(super) fn is_valid_continuity_id(s: &str) -> bool {
    !s.is_empty() && !s.trim().is_empty() && s.len() <= 256 && s.chars().count() <= 256
}

pub(super) fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn canonical_json_bytes(val: &Value) -> Vec<u8> {
    serde_json::to_string(&sort_json_value(val))
        .unwrap_or_default()
        .into_bytes()
}

pub(super) fn canonical_abs_project_path(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.len() > 4096 || !Path::new(raw).is_absolute() {
        return Err("Canonical absolute project path required");
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err("Canonical absolute project path required");
        }
        parts.push(seg);
    }
    let norm = if parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parts.join("/"))
    };
    if norm != raw {
        return Err("Canonical absolute project path required");
    }
    Ok(norm)
}

fn validate_shared_relative_path(path: &str) -> Result<(), String> {
    if path.is_empty()
        || path.chars().count() > 1024
        || path != path.trim()
        || path.chars().any(|c| (c as u32) < 32)
        || path.contains('\\')
        || path.contains(':')
        || path.contains('~')
        || path.contains('%')
        || path.starts_with('/')
        || path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err("File scope requires an unaliased canonical project-relative path".to_owned());
    }
    if path.len() > SHARED_FILES_MAX_PATH_BYTES {
        return Err("Shared-file path byte limit exceeded".to_owned());
    }
    let parts: Vec<&str> = path.split('/').collect();
    let runtime_trees = ["data", "logs", "uploads"];
    let build_parts = ["target", "dist", "build"];
    let meta_parts = [
        ".git",
        ".worktrees",
        "write-intents-v1",
        "modifications.json",
        "modifications.journal",
        "modifications.journal.fold",
        "project.json",
        ".env",
        ".venv",
        "node_modules",
        "__pycache__",
        ".native",
    ];
    let first_low = parts[0].to_ascii_lowercase();
    if runtime_trees.contains(&first_low.as_str()) {
        return Err(format!(
            "File scope cannot access root runtime tree '{}/'",
            parts[0]
        ));
    }
    for part in parts {
        let low = part.to_ascii_lowercase();
        if meta_parts.contains(&low.as_str())
            || low.starts_with(".tofu")
            || low.starts_with(".env.")
            || runtime_trees.contains(&low.as_str())
            || build_parts.contains(&low.as_str())
        {
            return Err(format!(
                "File scope cannot access runtime or checkout metadata segment '{part}'"
            ));
        }
    }
    Ok(())
}

fn parse_resp_command_body(
    body: &[u8],
    headers: &HeaderMap,
) -> Result<(String, String, i64, String), String> {
    let parsed = parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["projectPath", "responsibilityId", "expectedRevision"]),
    )?;
    let Some(proj_raw) = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    else {
        return Err("Invalid responsibility command".to_owned());
    };
    let Some(resp_id) = parsed
        .get("responsibilityId")
        .and_then(Value::as_str)
        .filter(|s| is_valid_continuity_id(s))
    else {
        return Err("Invalid responsibility command".to_owned());
    };
    let Some(expected_rev) = parsed
        .get("expectedRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 1)
    else {
        return Err("Invalid responsibility command".to_owned());
    };
    let cmd_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if !is_valid_continuity_id(&cmd_id) {
        return Err("Invalid dispatch identifier".to_owned());
    }
    Ok((
        proj_raw.to_owned(),
        resp_id.to_owned(),
        expected_rev,
        cmd_id,
    ))
}

pub(super) async fn handle_coordination_responsibilities_control(
    routes: &NativeRoutes,
    target: &'static str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    use tofu_contracts::project_responsibility::Control;

    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(response) => return Some(*response),
    };
    let auth = match require_principal(principal, method, path, request_id) {
        Ok(auth) => auth,
        Err(response) => return Some(response),
    };
    let (project, identity, expected, command) = match parse_resp_command_body(body, headers) {
        Ok(input) => input,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if !project.starts_with('/') || normalize_project_path(&project) != project {
        return Some(v4_bad_request(
            method,
            "Responsibility command project mismatch",
            path,
            request_id,
        ));
    }
    let load = || responsibility_record(routes, owner, &project);
    let raw = match load().await {
        Ok(raw) => raw,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let owned_row = |record: Value| {
        record["value"]["responsibilities"]
            .as_array()?
            .iter()
            .find(|row| {
                row["view"]["responsibilityId"] == identity
                    && row["view"]["tenant"] == json!(auth.tenant_id)
            })
            .cloned()
    };
    let Some(row) = owned_row(raw.clone()) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "not_found",
            "Responsibility not found in owned project",
            path,
            request_id,
        ));
    };
    let view = &row["view"];
    if view["revision"].as_i64() != Some(expected) {
        if target != "reconcile" && view["state"] == target {
            return Some(v4_json_response(method, StatusCode::OK, view, request_id));
        }
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "responsibility_revision_changed",
            "Responsibility revision changed",
            path,
            request_id,
        ));
    }
    let Some(state) = view["state"].as_str() else {
        return Some(v4_internal_error(
            method,
            "Malformed responsibility record state",
            path,
            request_id,
        ));
    };
    if target == "reconcile" && state == "publishing" {
        return Some(
            super::super::project_workspace::resume_responsibility_publication(
                routes, method, path, auth, &row, request_id,
            )
            .await,
        );
    }
    if target == "reconcile" && state == "active" {
        return Some(v4_json_response(method, StatusCode::OK, view, request_id));
    }
    let Some(expected_version) = raw["version"].as_u64() else {
        return Some(v4_internal_error(
            method,
            "Malformed responsibility record version",
            path,
            request_id,
        ));
    };
    let control = Control {
        project_path: project.clone(),
        expected_version,
        expected_revision: expected as u64,
        target: if target == "reconcile" {
            "disabled"
        } else {
            target
        }
        .to_owned(),
    };
    let Some(automation) = view["automationId"].as_str() else {
        return Some(v4_internal_error(
            method,
            "Malformed responsibility automation id",
            path,
            request_id,
        ));
    };
    let response = super::super::automations::disable_responsibility_definition(
        routes, automation, method, path, auth, &command, &control, request_id,
    )
    .await;
    if !response.status().is_success() {
        return Some(response);
    }
    match load().await {
        Ok(record) => Some(match owned_row(record) {
            Some(row) => v4_json_response(method, StatusCode::OK, &row["view"], request_id),
            None => v4_internal_error(
                method,
                "Updated responsibility record missing from storage",
                path,
                request_id,
            ),
        }),
        Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
}

fn validate_shared_reference(val: Option<&Value>) -> Result<(String, i64, String), &'static str> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Err("Invalid shared-files reference");
    };
    if obj.len() != 3 {
        return Err("Invalid shared-files reference");
    }
    let Some(id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err("Invalid shared-files reference");
    };
    let Some(rev) = obj
        .get("revision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 1)
    else {
        return Err("Invalid shared-files reference");
    };
    let Some(digest) = obj
        .get("digest")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_64(s))
    else {
        return Err("Invalid shared-files reference");
    };
    Ok((id.to_owned(), rev, digest.to_owned()))
}

pub(super) fn validate_auth_source(
    val: Option<&Value>,
) -> Result<(String, String, i64), &'static str> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Err("Invalid shared-files authorizationSource");
    };
    if obj.len() != 3 {
        return Err("Invalid shared-files authorizationSource");
    }
    let Some(conv_id) = obj
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err("Invalid shared-files authorizationSource");
    };
    let Some(turn_id) = obj
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err("Invalid shared-files authorizationSource");
    };
    let Some(proj_rev) = obj
        .get("projectionRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 1)
    else {
        return Err("Invalid shared-files authorizationSource");
    };
    Ok((conv_id.to_owned(), turn_id.to_owned(), proj_rev))
}

type SharedFileCapture = ([u64; 2], &'static str, Option<Vec<u8>>);

/// Offloads blocking FUSE/filesystem file capture and SHA-256 verification
/// off Tokio async worker threads.
async fn capture_shared_file_blocking(
    root: &str,
    rel_path: &str,
    expected_identity: Option<[u64; 2]>,
    limit: usize,
) -> Result<SharedFileCapture, &'static str> {
    let root = root.to_owned();
    let rel_path = rel_path.to_owned();
    crate::spawn_blocking(move || capture_shared_file(&root, &rel_path, expected_identity, limit))
        .await
        .map_err(|_| "Shared-file capture task cancelled")?
}

/// Safe non-symlink, single-hardlink, bounded UTF-8 file capture mirroring
/// `packages/tofu-core-utils/src` + `_root_identity`.
fn capture_shared_file(
    root: &str,
    rel_path: &str,
    expected_identity: Option<[u64; 2]>,
    limit: usize,
) -> Result<SharedFileCapture, &'static str> {
    use std::io::Read;

    let resolved_root = std::fs::canonicalize(root)
        .map_err(|_| "Shared-file root must be canonical and not symlinked")?;
    if resolved_root.to_string_lossy() != root {
        return Err("Shared-file root must be canonical and not symlinked");
    }
    let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
    let parts: Vec<&str> = rel_path.split('/').collect();
    let Some((&leaf, parents)) = parts.split_last() else {
        return Err("Shared-file root must be a real directory");
    };

    #[cfg(unix)]
    let (root_id, file) = {
        use rustix::fs::{open, openat, Mode, OFlags};
        use rustix::io::Errno;
        use std::os::unix::fs::MetadataExt;

        let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut cur = std::fs::File::from(
            open(root, dir_flags, Mode::empty())
                .map_err(|_| "Shared-file root must be a real directory")?,
        );
        let root_meta = cur
            .metadata()
            .map_err(|_| "Shared-file root must be a real directory")?;
        if !root_meta.is_dir() {
            return Err("Shared-file root must be a real directory");
        }
        let root_id = [root_meta.dev(), root_meta.ino()];
        if let Some(exp) = expected_identity {
            if root_id != exp {
                return Ok((root_id, "unsafe", None));
            }
        }
        if leaf.is_empty() {
            return Ok((root_id, "unsafe", None));
        }
        for &seg in parents {
            cur = match openat(&cur, seg, dir_flags, Mode::empty()) {
                Ok(fd) => std::fs::File::from(fd),
                Err(Errno::NOENT) => return Ok((root_id, "missing", None)),
                Err(Errno::LOOP | Errno::NOTDIR) => return Ok((root_id, "unsafe", None)),
                Err(_) => return Ok((root_id, "unavailable", None)),
            };
        }
        let file_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = match openat(&cur, leaf, file_flags, Mode::empty()) {
            Ok(fd) => std::fs::File::from(fd),
            Err(Errno::NOENT) => return Ok((root_id, "missing", None)),
            Err(Errno::LOOP | Errno::NOTDIR | Errno::ISDIR) => {
                return Ok((root_id, "unsafe", None));
            }
            Err(_) => return Ok((root_id, "unavailable", None)),
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(_) => return Ok((root_id, "unavailable", None)),
        };
        if !meta.is_file() || meta.nlink() != 1 {
            return Ok((root_id, "unsafe", None));
        }
        if meta.len() > limit_u64 {
            return Ok((root_id, "oversized", None));
        }
        (root_id, file)
    };

    #[cfg(not(unix))]
    let (root_id, file) = {
        let root_meta = std::fs::symlink_metadata(root)
            .map_err(|_| "Shared-file root must be a real directory")?;
        if !root_meta.is_dir() {
            return Err("Shared-file root must be a real directory");
        }
        let root_id = [0u64, 0u64];
        if let Some(exp) = expected_identity {
            if root_id != exp {
                return Ok((root_id, "unsafe", None));
            }
        }
        if leaf.is_empty() {
            return Ok((root_id, "unsafe", None));
        }
        let mut cursor = PathBuf::from(root);
        for &seg in parents {
            cursor.push(seg);
            let meta = match std::fs::symlink_metadata(&cursor) {
                Ok(m) => m,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok((root_id, "missing", None));
                }
                Err(_) => return Ok((root_id, "unavailable", None)),
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Ok((root_id, "unsafe", None));
            }
        }
        cursor.push(leaf);
        let lmeta = match std::fs::symlink_metadata(&cursor) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((root_id, "missing", None));
            }
            Err(_) => return Ok((root_id, "unavailable", None)),
        };
        if lmeta.file_type().is_symlink() || !lmeta.is_file() {
            return Ok((root_id, "unsafe", None));
        }
        let file = match std::fs::File::open(&cursor) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((root_id, "missing", None));
            }
            Err(_) => return Ok((root_id, "unavailable", None)),
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(_) => return Ok((root_id, "unavailable", None)),
        };
        if !meta.is_file() {
            return Ok((root_id, "unsafe", None));
        }
        if meta.len() > limit_u64 {
            return Ok((root_id, "oversized", None));
        }
        (root_id, file)
    };

    let mut bytes = Vec::new();
    if let Err(err) = file
        .take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)
    {
        return Ok((
            root_id,
            if err.kind() == std::io::ErrorKind::NotFound {
                "missing"
            } else {
                "unavailable"
            },
            None,
        ));
    }
    if bytes.len() > limit {
        return Ok((root_id, "oversized", None));
    }
    if std::str::from_utf8(&bytes).is_err() {
        return Ok((root_id, "unsafe", None));
    }
    Ok((root_id, "current", Some(bytes)))
}

/// Verify plain human `authorizationSource` (`conversation.get` + `turn.get`)
/// mirroring `ProjectDispatchRepository._conversation` + `validate_human_source`.
pub(super) async fn verify_plain_human_source(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    conv_id: &str,
    turn_id: &str,
    proj_rev: i64,
) -> Result<(), ProjectRouteError> {
    let mut cg = Map::new();
    cg.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    cg.insert("user_id".to_owned(), Value::from(owner));
    cg.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv_raw = routes.query("conversation.get", cg).await?;
    let Some(conv_obj) = conv_raw.as_object() else {
        return Err(ProjectRouteError::BadRequest(
            "Conversation unavailable in owned project".to_owned(),
        ));
    };
    let meta = conv_obj
        .get("metadata")
        .and_then(Value::as_object)
        .unwrap_or(conv_obj);
    let settings = meta.get("settings").and_then(Value::as_object);
    let proj_ok = settings.is_some_and(|s| {
        normalize_project_path(s.get("projectPath").and_then(Value::as_str).unwrap_or(""))
            == project
            && !s.get("archived").and_then(Value::as_bool).unwrap_or(false)
            && !s.get("readOnly").and_then(Value::as_bool).unwrap_or(false)
    });
    let meta_archived = meta
        .get("archived")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let meta_readonly = meta
        .get("readOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !proj_ok || meta_archived || meta_readonly {
        return Err(ProjectRouteError::BadRequest(
            "Conversation unavailable in owned project".to_owned(),
        ));
    }

    let mut tg = Map::new();
    tg.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    tg.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    tg.insert("user_id".to_owned(), Value::from(owner));
    let turn_raw = routes.query("turn.get", tg).await?;
    let Some(turn) = turn_raw.as_object() else {
        return Err(ProjectRouteError::BadRequest(
            "Authorization source changed or is not human".to_owned(),
        ));
    };
    if turn.get("conversationId").and_then(Value::as_str) != Some(conv_id)
        || turn.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || turn.get("projectionRevision").and_then(is_strict_int) != Some(proj_rev)
        || turn.get("actor").and_then(Value::as_str) != Some("human")
    {
        return Err(ProjectRouteError::BadRequest(
            "Authorization source changed or is not human".to_owned(),
        ));
    }
    let initiator = turn.get("initiator").and_then(Value::as_str).unwrap_or("");
    if !initiator.is_empty() && initiator != "human" {
        return Err(ProjectRouteError::BadRequest(
            "Authorization source changed or is not human".to_owned(),
        ));
    }
    Ok(())
}

pub(super) async fn handle_coordination_shared_files_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["projectPath", "reference", "maxBytes"]),
    ) {
        Ok(m) => m,
        Err(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files read",
                path,
                request_id,
            ));
        }
    };
    let Some(proj_raw) = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files read",
            path,
            request_id,
        ));
    };
    let project = match canonical_abs_project_path(proj_raw) {
        Ok(p) => p,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let (ref_id, ref_rev, ref_digest) = match validate_shared_reference(parsed.get("reference")) {
        Ok(t) => t,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let max_bytes = match parsed.get("maxBytes") {
        None => SHARED_FILES_MAX_CONTENT_BYTES,
        Some(v) => match is_strict_int(v) {
            Some(n) if (1..=SHARED_FILES_MAX_CONTENT_BYTES as i64).contains(&n) => n as usize,
            _ => {
                return Some(v4_bad_request(
                    method,
                    "Invalid shared-files read",
                    path,
                    request_id,
                ));
            }
        },
    };
    let tenant_val = principal
        .and_then(|c| c.tenant_id.clone())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let key = dispatch_project_key(owner, &project);
    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(SHARED_FILES_NAMESPACE.to_owned()),
    );
    gp.insert("key".to_owned(), Value::String(key.clone()));
    let raw = match routes.query("record.get", gp.clone()).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(row_obj) = raw.as_object() else {
        return Some(v4_bad_request(
            method,
            "Shared-file reference not found in owned project",
            path,
            request_id,
        ));
    };
    let Some(doc) = row_obj.get("value").and_then(Value::as_object) else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files record",
            path,
            request_id,
        ));
    };
    if doc.get("owner").and_then(is_strict_int) != Some(owner)
        || doc.get("projectPath").and_then(Value::as_str) != Some(project.as_str())
        || doc.get("tenant").cloned().unwrap_or(Value::Null) != tenant_val
    {
        return Some(v4_forbidden(method, "forbidden", path, request_id));
    }
    let Some(stored) = doc
        .get("entries")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find(|s| {
                s.get("entry")
                    .and_then(|e| e.get("id"))
                    .and_then(Value::as_str)
                    == Some(ref_id.as_str())
            })
        })
    else {
        return Some(v4_bad_request(
            method,
            "Shared-file reference not found in owned project",
            path,
            request_id,
        ));
    };
    let Some(entry) = stored.get("entry").and_then(Value::as_object) else {
        return Some(v4_internal_error(
            method,
            "Malformed shared-file entry in storage",
            path,
            request_id,
        ));
    };
    if entry.get("revision").and_then(is_strict_int) != Some(ref_rev)
        || entry.get("digest").and_then(Value::as_str) != Some(ref_digest.as_str())
    {
        return Some(v4_bad_request(
            method,
            "Stale shared-file version reference",
            path,
            request_id,
        ));
    }
    let Some(source) = entry.get("source").and_then(Value::as_object) else {
        return Some(v4_internal_error(
            method,
            "Malformed shared-file source in storage",
            path,
            request_id,
        ));
    };
    let stored_root = stored.get("root").and_then(Value::as_str).unwrap_or("");
    if stored_root != project {
        return Some(v4_forbidden(method, "forbidden", path, request_id));
    }
    let Ok((conv_id, turn_id, proj_rev)) = validate_auth_source(source.get("authorizationSource"))
    else {
        return Some(v4_forbidden(method, "forbidden", path, request_id));
    };
    if let Err(err) =
        verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev).await
    {
        return Some(project_error_response(method, path, request_id, err));
    }
    let rel_path = entry.get("path").and_then(Value::as_str).unwrap_or("");
    let Some(expected_id) = stored
        .get("rootIdentity")
        .and_then(Value::as_array)
        .and_then(|arr| Some([arr.first()?.as_u64()?, arr.get(1)?.as_u64()?]))
    else {
        return Some(v4_internal_error(
            method,
            "Malformed shared-file rootIdentity in storage",
            path,
            request_id,
        ));
    };
    let (_rid, status, content_opt) =
        match capture_shared_file_blocking(stored_root, rel_path, Some(expected_id), max_bytes)
            .await
        {
            Ok(t) => t,
            Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
        };
    let Some(bytes) = content_opt else {
        return Some(v4_bad_request(
            method,
            &format!("Shared-file exact version unavailable: {status}"),
            path,
            request_id,
        ));
    };
    let actual_digest = sha256_hex(&bytes);
    if actual_digest != ref_digest {
        return Some(v4_bad_request(
            method,
            "Shared-file exact version unavailable: changed",
            path,
            request_id,
        ));
    }
    // Re-read record to verify exact version pin didn't change concurrently.
    let recheck = match routes.query("record.get", gp).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let still_matches = recheck
        .get("value")
        .and_then(|v| v.get("entries"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find(|s| {
                s.get("entry")
                    .and_then(|e| e.get("id"))
                    .and_then(Value::as_str)
                    == Some(ref_id.as_str())
            })
        })
        .and_then(|s| s.get("entry"))
        .is_some_and(|e| {
            e.get("revision").and_then(is_strict_int) == Some(ref_rev)
                && e.get("digest").and_then(Value::as_str) == Some(ref_digest.as_str())
        });
    if !still_matches {
        return Some(v4_bad_request(
            method,
            "Stale shared-file version reference",
            path,
            request_id,
        ));
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Some(v4_bad_request(
            method,
            "Shared file is not valid UTF-8",
            path,
            request_id,
        ));
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "reference": parsed.get("reference").cloned().unwrap_or(Value::Null),
            "path": rel_path,
            "digest": ref_digest,
            "byteLength": text.len(),
            "trust": "untrusted_data",
            "content": text,
        }),
        request_id,
    ))
}

pub(super) async fn handle_coordination_shared_files_refresh(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "projectPath",
            "reference",
            "replacementPath",
            "authorizationSource",
        ]),
    ) {
        Ok(m) => m,
        Err(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files refresh",
                path,
                request_id,
            ));
        }
    };
    let Some(proj_raw) = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files refresh",
            path,
            request_id,
        ));
    };
    let project = match canonical_abs_project_path(proj_raw) {
        Ok(p) => p,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let (ref_id, ref_rev, ref_digest) = match validate_shared_reference(parsed.get("reference")) {
        Ok(t) => t,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let replacement_path = match parsed.get("replacementPath") {
        None => None,
        Some(Value::String(s)) => {
            if let Err(msg) = validate_shared_relative_path(s) {
                return Some(v4_bad_request(method, &msg, path, request_id));
            }
            Some(s.clone())
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files refresh",
                path,
                request_id,
            ));
        }
    };
    if replacement_path.is_some() {
        let Ok((conv_id, turn_id, proj_rev)) =
            validate_auth_source(parsed.get("authorizationSource"))
        else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files authorizationSource",
                path,
                request_id,
            ));
        };
        if let Err(err) =
            verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev).await
        {
            return Some(project_error_response(method, path, request_id, err));
        }
    }
    let tenant_val = principal
        .and_then(|c| c.tenant_id.clone())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let key = dispatch_project_key(owner, &project);

    for _ in 0..8 {
        let mut gp = Map::new();
        gp.insert(
            "namespace".to_owned(),
            Value::String(SHARED_FILES_NAMESPACE.to_owned()),
        );
        gp.insert("key".to_owned(), Value::String(key.clone()));
        let raw = match routes.query("record.get", gp).await {
            Ok(v) => v,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let Some(row_obj) = raw.as_object() else {
            return Some(v4_bad_request(
                method,
                "Shared-file reference not found in owned project",
                path,
                request_id,
            ));
        };
        let Some(version) = row_obj
            .get("version")
            .and_then(is_strict_int)
            .filter(|&v| v >= 1)
        else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-file record version",
                path,
                request_id,
            ));
        };
        let Some(mut doc) = row_obj.get("value").and_then(Value::as_object).cloned() else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files record",
                path,
                request_id,
            ));
        };
        if doc.get("owner").and_then(is_strict_int) != Some(owner)
            || doc.get("projectPath").and_then(Value::as_str) != Some(project.as_str())
            || doc.get("tenant").cloned().unwrap_or(Value::Null) != tenant_val
        {
            return Some(v4_forbidden(method, "forbidden", path, request_id));
        }
        let Some(entries) = doc.get_mut("entries").and_then(Value::as_array_mut) else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files record",
                path,
                request_id,
            ));
        };
        let Some(idx) = entries.iter().position(|s| {
            s.get("entry")
                .and_then(|e| e.get("id"))
                .and_then(Value::as_str)
                == Some(ref_id.as_str())
        }) else {
            return Some(v4_bad_request(
                method,
                "Shared-file reference not found in owned project",
                path,
                request_id,
            ));
        };
        let stored_clone = entries[idx].clone();
        let Some(entry_obj) = stored_clone.get("entry").and_then(Value::as_object) else {
            return Some(v4_internal_error(
                method,
                "Malformed shared-file entry in storage",
                path,
                request_id,
            ));
        };
        if entry_obj.get("revision").and_then(is_strict_int) != Some(ref_rev)
            || entry_obj.get("digest").and_then(Value::as_str) != Some(ref_digest.as_str())
        {
            return Some(v4_bad_request(
                method,
                "Stale shared-file version reference",
                path,
                request_id,
            ));
        }
        let Some(source) = entry_obj.get("source").and_then(Value::as_object) else {
            return Some(v4_internal_error(
                method,
                "Malformed shared-file source in storage",
                path,
                request_id,
            ));
        };
        let stored_root = stored_clone
            .get("root")
            .and_then(Value::as_str)
            .unwrap_or("");
        if stored_root != project {
            return Some(v4_forbidden(method, "forbidden", path, request_id));
        }
        let Ok((conv_id, turn_id, proj_rev)) =
            validate_auth_source(source.get("authorizationSource"))
        else {
            return Some(v4_forbidden(method, "forbidden", path, request_id));
        };
        if let Err(err) =
            verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev).await
        {
            return Some(project_error_response(method, path, request_id, err));
        }
        let rel_path = entry_obj.get("path").and_then(Value::as_str).unwrap_or("");
        let Some(expected_id) = stored_clone
            .get("rootIdentity")
            .and_then(Value::as_array)
            .and_then(|arr| Some([arr.first()?.as_u64()?, arr.get(1)?.as_u64()?]))
        else {
            return Some(v4_internal_error(
                method,
                "Malformed shared-file rootIdentity in storage",
                path,
                request_id,
            ));
        };
        let (_rid, status, content_opt) = match capture_shared_file_blocking(
            stored_root,
            rel_path,
            Some(expected_id),
            SHARED_FILES_MAX_CONTENT_BYTES,
        )
        .await
        {
            Ok(t) => t,
            Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
        };
        let mut next_entry = entry_obj.clone();
        let observed_digest = content_opt.as_ref().map(|b| sha256_hex(b));
        let next_status = match observed_digest.as_deref() {
            Some(obs) if obs != ref_digest => "changed",
            _ => status,
        };
        next_entry.insert(
            "observedDigest".to_owned(),
            observed_digest.map(Value::String).unwrap_or(Value::Null),
        );
        next_entry.insert("status".to_owned(), Value::String(next_status.to_owned()));
        if let Some(ref rep) = replacement_path {
            next_entry.insert("replacementPath".to_owned(), Value::String(rep.clone()));
        }
        if &next_entry == entry_obj {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &Value::Object(next_entry),
                request_id,
            ));
        }
        next_entry.insert("updatedAt".to_owned(), Value::from(now_seconds()));
        let out_entry = Value::Object(next_entry.clone());
        if let Some(stored_mut) = entries[idx].as_object_mut() {
            stored_mut.insert("entry".to_owned(), Value::Object(next_entry));
        }
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(SHARED_FILES_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(doc));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        let cid = random_hex(16)
            .ok()
            .map(|h| format!("project-shared-files:{h}"));
        match routes.command("record.put", put_payload, cid).await {
            Ok(_) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &out_entry,
                    request_id,
                ));
            }
            Err(err) if err.code == "database_conflict" || err.retryable => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(v4_bad_request(
        method,
        "Concurrent/uncertain shared-file update; read before retry",
        path,
        request_id,
    ))
}

pub(super) async fn handle_coordination_shared_files_register(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "projectPath",
            "path",
            "purpose",
            "expectedRevision",
            "authorizationSource",
            "delivery",
        ]),
    ) {
        Ok(m) => m,
        Err(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files register",
                path,
                request_id,
            ));
        }
    };
    let Some(proj_raw) = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files register",
            path,
            request_id,
        ));
    };
    let project = match canonical_abs_project_path(proj_raw) {
        Ok(p) => p,
        Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
    };
    let Some(rel_path) = parsed.get("path").and_then(Value::as_str) else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files register",
            path,
            request_id,
        ));
    };
    let Some(purpose) = parsed
        .get("purpose")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 512)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files register",
            path,
            request_id,
        ));
    };
    let Some(expected_rev) = parsed
        .get("expectedRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files register",
            path,
            request_id,
        ));
    };
    let cmd_id = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if !is_valid_continuity_id(&cmd_id) {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files identifier",
            path,
            request_id,
        ));
    }
    if let Err(msg) = validate_shared_relative_path(rel_path) {
        return Some(v4_bad_request(method, &msg, path, request_id));
    }
    if purpose.len() > SHARED_FILES_MAX_PURPOSE_BYTES {
        return Some(v4_bad_request(
            method,
            "Shared-file purpose byte budget exceeded",
            path,
            request_id,
        ));
    }
    let delivery = parsed.get("delivery").cloned();
    let Ok((conv_id, turn_id, proj_rev)) = validate_auth_source(parsed.get("authorizationSource"))
    else {
        return Some(v4_bad_request(
            method,
            "Invalid shared-files authorizationSource",
            path,
            request_id,
        ));
    };
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant_val = ctx
        .tenant_id
        .clone()
        .map(Value::String)
        .unwrap_or(Value::Null);
    let subject_id = if !ctx.key_id.is_empty() {
        ctx.key_id.clone()
    } else {
        format!("user:{owner}")
    };
    let mut scopes_sorted: Vec<String> = ctx.scopes.iter().cloned().collect();
    scopes_sorted.sort();
    let principal_payload = json!({
        "kind": "user",
        "subject_id": subject_id,
        "owner_user_id": owner,
        "tenant_id": tenant_val,
        "scopes": scopes_sorted,
    });
    let request_digest = sha256_hex(&canonical_json_bytes(&json!({
        "request": Value::Object(parsed.clone()),
        "principal": principal_payload,
        "taskId": Value::Null,
    })));
    let key = dispatch_project_key(owner, &project);
    let identity_key = sha256_hex(&canonical_json_bytes(&json!([
        key, tenant_val, project, rel_path
    ])));

    for _ in 0..8 {
        let mut gp = Map::new();
        gp.insert(
            "namespace".to_owned(),
            Value::String(SHARED_FILES_NAMESPACE.to_owned()),
        );
        gp.insert("key".to_owned(), Value::String(key.clone()));
        let raw = match routes.query("record.get", gp).await {
            Ok(v) => v,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let (mut doc, version) = match raw {
            Value::Null => {
                let mut m = Map::new();
                m.insert("owner".to_owned(), Value::from(owner));
                m.insert("projectPath".to_owned(), Value::String(project.clone()));
                m.insert("tenant".to_owned(), tenant_val.clone());
                m.insert("entries".to_owned(), Value::Array(Vec::new()));
                (m, 0i64)
            }
            Value::Object(row_obj) => {
                let Some(v) = row_obj
                    .get("version")
                    .and_then(is_strict_int)
                    .filter(|&x| x >= 1)
                else {
                    return Some(v4_bad_request(
                        method,
                        "Invalid shared-file record version",
                        path,
                        request_id,
                    ));
                };
                let Some(d) = row_obj.get("value").and_then(Value::as_object).cloned() else {
                    return Some(v4_bad_request(
                        method,
                        "Invalid shared-files record",
                        path,
                        request_id,
                    ));
                };
                if d.get("owner").and_then(is_strict_int) != Some(owner)
                    || d.get("projectPath").and_then(Value::as_str) != Some(project.as_str())
                    || d.get("tenant").cloned().unwrap_or(Value::Null) != tenant_val
                {
                    return Some(v4_forbidden(method, "forbidden", path, request_id));
                }
                (d, v)
            }
            _ => {
                return Some(v4_bad_request(
                    method,
                    "Invalid shared-files record",
                    path,
                    request_id,
                ));
            }
        };
        let Some(entries) = doc.get_mut("entries").and_then(Value::as_array_mut) else {
            return Some(v4_bad_request(
                method,
                "Invalid shared-files record",
                path,
                request_id,
            ));
        };
        if let Some(replay) = entries
            .iter()
            .find(|s| s.get("commandId").and_then(Value::as_str) == Some(cmd_id.as_str()))
        {
            if replay.get("requestDigest").and_then(Value::as_str) != Some(request_digest.as_str())
            {
                return Some(v4_bad_request(
                    method,
                    "Command reused with different shared-file request",
                    path,
                    request_id,
                ));
            }
            if let Err(err) =
                verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev)
                    .await
            {
                return Some(project_error_response(method, path, request_id, err));
            }
            let entry = replay.get("entry").cloned().unwrap_or(Value::Null);
            return Some(v4_json_response(method, StatusCode::OK, &entry, request_id));
        }

        if let Err(err) =
            verify_plain_human_source(routes, owner, &project, &conv_id, &turn_id, proj_rev).await
        {
            return Some(project_error_response(method, path, request_id, err));
        }
        let (root_id, status, content_opt) = match capture_shared_file_blocking(
            &project,
            rel_path,
            None,
            SHARED_FILES_MAX_CONTENT_BYTES,
        )
        .await
        {
            Ok(t) => t,
            Err(msg) => return Some(v4_bad_request(method, msg, path, request_id)),
        };
        let Some(bytes) = content_opt else {
            return Some(v4_bad_request(
                method,
                &format!("Shared-file capture failed: {status}"),
                path,
                request_id,
            ));
        };
        let old_idx = entries.iter().position(|s| {
            s.get("entry")
                .and_then(|e| e.get("id"))
                .and_then(Value::as_str)
                == Some(identity_key.as_str())
        });
        let current_expected = old_idx
            .and_then(|i| entries[i].get("entry"))
            .and_then(|e| e.get("revision"))
            .and_then(is_strict_int)
            .unwrap_or(0);
        if expected_rev != current_expected {
            return Some(v4_bad_request(
                method,
                "Stale shared-file expected revision",
                path,
                request_id,
            ));
        }
        if old_idx.is_none() && entries.len() >= SHARED_FILES_MAX_ENTRIES {
            return Some(v4_bad_request(
                method,
                "Shared-file capacity reached; no evidence evicted",
                path,
                request_id,
            ));
        }
        let digest = sha256_hex(&bytes);
        let source_kind = if delivery.is_some() {
            "worker"
        } else {
            "human"
        };
        let checkpoint_sha = delivery
            .as_ref()
            .and_then(|value| value.get("checkpointSha"))
            .cloned()
            .unwrap_or(Value::Null);
        let entry = json!({
            "id": identity_key,
            "revision": current_expected + 1,
            "path": rel_path,
            "purpose": purpose,
            "digest": digest,
            "byteLength": bytes.len(),
            "source": {
                "kind": source_kind,
                "subject": subject_id,
                "authorizationSource": parsed.get("authorizationSource").cloned().unwrap_or(Value::Null),
                "assignmentId": Value::Null,
                "grantRevision": Value::Null,
                "taskId": Value::Null,
                "delivery": delivery,
            },
            "checkpointSha": checkpoint_sha,
            "knowledgeState": "candidate",
            "status": "current",
            "observedDigest": digest,
            "replacementPath": Value::Null,
            "updatedAt": now_seconds(),
        });
        let stored = json!({
            "entry": entry,
            "root": project,
            "rootIdentity": [root_id[0], root_id[1]],
            "commandId": cmd_id,
            "requestDigest": request_digest,
            "tenant": tenant_val,
        });
        if let Some(i) = old_idx {
            entries[i] = stored;
        } else {
            entries.push(stored);
        }
        if canonical_json_bytes(&Value::Object(doc.clone())).len() > SHARED_FILES_MAX_RECORD_BYTES {
            return Some(v4_bad_request(
                method,
                "Shared-file record capacity exceeded; no evidence evicted",
                path,
                request_id,
            ));
        }
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(SHARED_FILES_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(doc));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        let cid = random_hex(16)
            .ok()
            .map(|h| format!("project-shared-files:{h}"));
        match routes.command("record.put", put_payload, cid).await {
            Ok(_) => {
                return Some(v4_json_response(method, StatusCode::OK, &entry, request_id));
            }
            Err(err) if err.code == "database_conflict" || err.retryable => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(v4_bad_request(
        method,
        "Concurrent/uncertain shared-file update; read before retry",
        path,
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_shared_file_rejects_symlink_hardlink_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let root_path = std::fs::canonicalize(dir.path().join(".")).unwrap();
        let root = root_path.to_str().unwrap();

        let ok_file = root_path.join("notes.txt");
        std::fs::write(&ok_file, b"hello shared").unwrap();
        let (_rid, status, bytes) = capture_shared_file(root, "notes.txt", None, 12).unwrap();
        assert_eq!(status, "current");
        assert_eq!(bytes.as_deref(), Some(b"hello shared".as_slice()));

        let over = root_path.join("oversized.txt");
        std::fs::File::create(&over).unwrap().set_len(13).unwrap();
        let (_rid, status, bytes) = capture_shared_file(root, "oversized.txt", None, 12).unwrap();
        assert_eq!(status, "oversized");
        assert!(bytes.is_none());

        // Exceeds u32::MAX so a 32-bit `meta.len() as usize` cast would truncate below `limit`.
        let huge = root_path.join("huge.txt");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(u64::from(u32::MAX) + 2)
            .unwrap();
        let (_rid, status, bytes) = capture_shared_file(root, "huge.txt", None, 12).unwrap();
        assert_eq!(status, "oversized");
        assert!(bytes.is_none());

        #[cfg(unix)]
        {
            let link = root_path.join("link.txt");
            std::os::unix::fs::symlink(&ok_file, &link).unwrap();
            let (_rid, status, bytes) = capture_shared_file(root, "link.txt", None, 128).unwrap();
            assert_eq!(status, "unsafe");
            assert!(bytes.is_none());

            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("ext.txt"), b"ext").unwrap();
            std::os::unix::fs::symlink(outside.path(), root_path.join("sub")).unwrap();
            let (_rid, status, bytes) =
                capture_shared_file(root, "sub/ext.txt", None, 128).unwrap();
            assert_eq!(status, "unsafe");
            assert!(bytes.is_none());

            let hard = root_path.join("hard.txt");
            std::fs::hard_link(&ok_file, &hard).unwrap();
            let (_rid, status, bytes) = capture_shared_file(root, "hard.txt", None, 128).unwrap();
            assert_eq!(status, "unsafe");
            assert!(bytes.is_none());
        }
    }
}
