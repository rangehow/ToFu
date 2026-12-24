//! Native Rust handlers for sidebar folder preset reads and CRUD mutations
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-front-rs/host/src/routes/conversations.rs`):
//! - `GET` / `HEAD` `/api/v4/folders`
//! - `POST` `/api/v4/folders`
//! - `PUT` `/api/v4/folders/{folder_id}`
//! - `DELETE` `/api/v4/folders/{folder_id}`
//! - `POST` `/api/v4/folders/reorder`
//!
//! Folder metadata updates run under the existing atomic owner and revision
//! guard, including when the browser echoes the retained project links.
//! A new preset may reference any owner project root; the Router provisions
//! that root separately, so folder creation never waits for a coordination
//! binding and stores the path natively.

use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};
use crate::routes::{
    is_strict_int, now_millis, optional_list_str, parse_json_body, percent_decode_segment,
    random_hex, require_owner_id, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_conflict, v4_internal_error, v4_json_response,
    v4_native_runtime_unavailable, v4_not_found, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};

const MAX_ROOTS: usize = 32;
const MAX_PATH_LENGTH: usize = 512;

const CREATE_FIELDS: [&str; 5] = [
    "name",
    "color",
    "projectPath",
    "projectPaths",
    "readOnlyPaths",
];

const UPDATE_FIELDS: [&str; 8] = [
    "name",
    "color",
    "projectPath",
    "projectPaths",
    "readOnlyPaths",
    "collapsed",
    "order",
    "expectedRevision",
];

enum FolderRoute {
    List,
    Create,
    Reorder,
    Update(String),
    Delete(String),
}

fn match_route(method: &Method, path: &str) -> Option<FolderRoute> {
    if path == "/api/v4/folders" {
        return match *method {
            Method::GET | Method::HEAD => Some(FolderRoute::List),
            Method::POST => Some(FolderRoute::Create),
            _ => None,
        };
    }
    if path == "/api/v4/folders/reorder" && method == Method::POST {
        return Some(FolderRoute::Reorder);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/folders/") {
        if !rest.is_empty() && !rest.contains('/') {
            let folder_id = percent_decode_segment(rest)?;
            if folder_id == "reorder" {
                return None;
            }
            return match *method {
                Method::PUT => Some(FolderRoute::Update(folder_id)),
                Method::DELETE => Some(FolderRoute::Delete(folder_id)),
                _ => None,
            };
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        match_route(method, path),
        Some(
            FolderRoute::Create
                | FolderRoute::Reorder
                | FolderRoute::Update(_)
                | FolderRoute::Delete(_)
        )
    )
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(method, path)? {
        FolderRoute::List => {
            Some(handle_list_folders(routes, method, headers, principal, request_id).await)
        }
        FolderRoute::Create => {
            handle_create_folder(routes, method, path, headers, body, principal, request_id).await
        }
        FolderRoute::Update(folder_id) => {
            handle_update_folder(
                routes, method, path, &folder_id, headers, body, principal, request_id,
            )
            .await
        }
        FolderRoute::Delete(folder_id) => Some(
            handle_delete_folder(routes, method, path, &folder_id, principal, request_id).await,
        ),
        FolderRoute::Reorder => Some(
            handle_reorder_folders(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
    }
}

fn is_valid_folder_color(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let Some(hex) = value.strip_prefix('#') else {
        return false;
    };
    (hex.len() == 3 || hex.len() == 6) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn row_owner(row: &Map<String, Value>) -> Option<i64> {
    match row.get("ownerUserId") {
        None => Some(PERSONAL_USER_ID),
        Some(Value::Number(num)) => num.as_i64(),
        _ => None,
    }
}

/// Mirror `packages/tofu-front-rs/host/src/routes/conversations.rs._view`.
fn project_folder_view(row: &Map<String, Value>) -> Value {
    let mut result = row.clone();
    let color = result
        .get("color")
        .and_then(Value::as_str)
        .filter(|value| is_valid_folder_color(value))
        .unwrap_or("")
        .to_owned();
    result.insert("color".to_owned(), Value::String(color));

    let raw_paths: Vec<Value> = match result.get("projectPaths") {
        Some(Value::Array(items)) => items.clone(),
        _ => match result.get("projectPath") {
            Some(Value::String(s)) if !s.is_empty() => vec![Value::String(s.clone())],
            _ => Vec::new(),
        },
    };
    let mut deduped: Vec<Value> = Vec::with_capacity(raw_paths.len());
    let mut seen_strings: BTreeSet<String> = BTreeSet::new();
    for item in raw_paths {
        if let Value::String(s) = &item {
            if seen_strings.insert(s.clone()) {
                deduped.push(item);
            }
        } else if !deduped.contains(&item) {
            deduped.push(item);
        }
    }
    let primary_path = deduped
        .first()
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let readonly: Vec<Value> = result
        .get("readOnlyPaths")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| deduped.contains(*item))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    result.insert("projectPaths".to_owned(), Value::Array(deduped));
    result.insert("projectPath".to_owned(), primary_path);
    result.insert("readOnlyPaths".to_owned(), Value::Array(readonly));
    if !result.contains_key("revision") {
        result.insert("revision".to_owned(), Value::from(0));
    }
    result.remove("ownerUserId");
    Value::Object(result)
}

fn clean_project_paths(raw: &Value, field: &str) -> Result<Vec<String>, String> {
    let Some(arr) = raw.as_array() else {
        return Err(format!("{field} must be an array"));
    };
    if arr.len() > MAX_ROOTS {
        return Err(format!("{field} supports at most {MAX_ROOTS} directories"));
    }
    let mut result = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(text) = item.as_str() else {
            return Err(format!("{field} entries must be strings"));
        };
        let value = text.trim();
        if value.is_empty() || value.chars().count() > MAX_PATH_LENGTH || value.contains('\0') {
            return Err(format!(
                "{field} entries must be nonempty paths of at most {MAX_PATH_LENGTH} characters"
            ));
        }
        if !result.iter().any(|existing| existing == value) {
            result.push(value.to_owned());
        }
    }
    Ok(result)
}

struct ValidatedFolderFields {
    name: Option<String>,
    color: Option<String>,
    collapsed: Option<bool>,
    order: Option<i64>,
    expected_revision: Option<i64>,
    project_paths: Option<Vec<String>>,
    read_only_paths: Option<Vec<String>>,
}

fn validate_folder_updates(
    body: &Map<String, Value>,
    creating: bool,
) -> Result<ValidatedFolderFields, String> {
    let mut name = None;
    if creating || body.contains_key("name") {
        let Some(raw) = body.get("name").and_then(Value::as_str) else {
            return Err("Folder name must contain 1–80 characters".to_owned());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 80 {
            return Err("Folder name must contain 1–80 characters".to_owned());
        }
        name = Some(trimmed.to_owned());
    }

    let mut color = None;
    if let Some(raw_color) = body.get("color") {
        let Some(text) = raw_color.as_str() else {
            return Err("Folder color must be empty or a #RGB or #RRGGBB hex color".to_owned());
        };
        if !is_valid_folder_color(text) {
            return Err("Folder color must be empty or a #RGB or #RRGGBB hex color".to_owned());
        }
        color = Some(text.to_owned());
    }

    let mut order = None;
    if let Some(raw_order) = body.get("order") {
        let Some(val) = is_strict_int(raw_order).filter(|v| *v >= 0) else {
            return Err("order must be a nonnegative integer".to_owned());
        };
        order = Some(val);
    }

    let mut expected_revision = None;
    if let Some(raw_rev) = body.get("expectedRevision") {
        let Some(val) = is_strict_int(raw_rev).filter(|v| *v >= 0) else {
            return Err("expectedRevision must be a nonnegative integer".to_owned());
        };
        expected_revision = Some(val);
    }

    let mut collapsed = None;
    if let Some(raw_collapsed) = body.get("collapsed") {
        let Some(val) = raw_collapsed.as_bool() else {
            return Err("collapsed must be a boolean".to_owned());
        };
        collapsed = Some(val);
    }

    let project_paths = if let Some(raw_paths) = body.get("projectPaths") {
        let cleaned = clean_project_paths(raw_paths, "projectPaths")?;
        if let Some(raw_single) = body.get("projectPath") {
            let expected_primary = cleaned.first().map(String::as_str).unwrap_or("");
            if raw_single.as_str() != Some(expected_primary) {
                return Err("projectPath must match the primary projectPaths entry".to_owned());
            }
        }
        Some(cleaned)
    } else if let Some(raw_single) = body.get("projectPath") {
        let Some(text) = raw_single.as_str() else {
            return Err("projectPath must be a bounded string".to_owned());
        };
        let trimmed = text.trim();
        if trimmed.chars().count() > MAX_PATH_LENGTH || text.contains('\0') {
            return Err("projectPath must be a bounded string".to_owned());
        }
        Some(if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.to_owned()]
        })
    } else if creating {
        Some(Vec::new())
    } else {
        None
    };

    let read_only_paths = if let Some(raw_ro) = body.get("readOnlyPaths") {
        Some(clean_project_paths(raw_ro, "readOnlyPaths")?)
    } else if creating {
        Some(Vec::new())
    } else {
        None
    };

    Ok(ValidatedFolderFields {
        name,
        color,
        collapsed,
        order,
        expected_revision,
        project_paths,
        read_only_paths,
    })
}

fn ensure_rows_array(value: Value) -> Result<Vec<Map<String, Value>>, ()> {
    let Value::Array(items) = value else {
        return Err(());
    };
    let mut rows = Vec::with_capacity(items.len());
    for entry in items {
        match entry {
            Value::Object(map) => rows.push(map),
            _ => return Err(()),
        }
    }
    Ok(rows)
}

pub(crate) async fn list_owned_folders(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<Vec<Value>, ()> {
    let folders_path = routes.config_dir().join("folders.json");
    let raw_text = match crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&folders_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(BoundedReadError::NotFound)) => return Ok(Vec::new()),
        Ok(Err(_)) | Err(_) => return Err(()),
    };
    let parsed: Value = serde_json::from_str(&raw_text).map_err(|_| ())?;
    let rows = ensure_rows_array(parsed).map_err(|_| ())?;
    let mut items = Vec::new();
    for row in &rows {
        if row_owner(row) == Some(owner_id) {
            items.push(project_folder_view(row));
        }
    }
    Ok(items)
}

async fn handle_list_folders(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/folders";
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, instance, request_id);
    };

    let Ok(items) = list_owned_folders(routes, owner_id).await else {
        return v4_internal_error(method, "Internal server error", instance, request_id);
    };

    v4_conditional_read_response(method, headers, &json!({"items": items}), request_id)
}

async fn handle_create_folder(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&CREATE_FIELDS)) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let fields = match validate_folder_updates(&parsed, true) {
        Ok(fields) => fields,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let project_paths = fields.project_paths.unwrap_or_default();
    let read_only_paths = fields.read_only_paths.unwrap_or_default();
    if read_only_paths.iter().any(|p| !project_paths.contains(p)) {
        return Some(v4_bad_request(
            method,
            "readOnlyPaths must be a subset of projectPaths",
            path,
            request_id,
        ));
    }
    // A folder preset may name any owner project root. A tenant outside the
    // bound storage tenant cannot be served by this single-tenant host.
    if project_paths.len() == 1
        && principal
            .and_then(|auth| auth.tenant_id.as_deref())
            .is_some_and(|tenant| {
                routes
                    .store
                    .bound_tofudb_tenant()
                    .is_none_or(|bound| tenant != bound.to_string())
            })
    {
        return Some(v4_native_runtime_unavailable(
            method,
            "Folder creation for an unbound tenant requires a matching tenant-bound storage authority.",
            path,
            request_id,
        ));
    }
    let primary_project = project_paths.first().cloned().unwrap_or_default();

    let id_hex = match random_hex(12) {
        Ok(hex) => hex,
        Err(_) => {
            return Some(v4_internal_error(
                method,
                "Internal server error",
                path,
                request_id,
            ));
        }
    };
    let folder_id = format!("f_{id_hex}");
    let name = fields.name.unwrap_or_default();
    let color = fields.color.unwrap_or_default();
    let created_at = now_millis();
    let folders_path = routes.config_dir().join("folders.json");

    let outcome = crate::spawn_blocking(move || {
        update_json_file_atomic::<_, Value, &'static str>(
            &folders_path,
            Value::Array(Vec::new()),
            true,
            |current| {
                let mut rows = ensure_rows_array(current).map_err(|()| "corrupt")?;
                let order = rows
                    .iter()
                    .filter(|row| row_owner(row) == Some(owner_id))
                    .count() as i64;
                let mut created = Map::new();
                created.insert("id".to_owned(), Value::String(folder_id));
                created.insert("name".to_owned(), Value::String(name));
                created.insert("color".to_owned(), Value::String(color));
                created.insert("collapsed".to_owned(), Value::Bool(false));
                created.insert("order".to_owned(), Value::from(order));
                created.insert(
                    "projectPaths".to_owned(),
                    Value::Array(project_paths.into_iter().map(Value::String).collect()),
                );
                created.insert("projectPath".to_owned(), Value::String(primary_project));
                created.insert(
                    "readOnlyPaths".to_owned(),
                    Value::Array(read_only_paths.into_iter().map(Value::String).collect()),
                );
                created.insert("revision".to_owned(), Value::from(1));
                created.insert("ownerUserId".to_owned(), Value::from(owner_id));
                created.insert("createdAt".to_owned(), Value::from(created_at));
                let view = project_folder_view(&created);
                rows.push(created);
                let encoded = Value::Array(rows.into_iter().map(Value::Object).collect());
                Ok((Some(encoded), view))
            },
        )
    })
    .await;

    match outcome {
        Ok(Ok(view)) => {
            routes.notify_folders_changed(owner_id, None);
            Some(v4_json_response(
                method,
                StatusCode::CREATED,
                &view,
                request_id,
            ))
        }
        _ => Some(v4_internal_error(
            method,
            "Internal server error",
            path,
            request_id,
        )),
    }
}

async fn handle_update_folder(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    folder_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&UPDATE_FIELDS)) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let fields = match validate_folder_updates(&parsed, false) {
        Ok(fields) => fields,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let includes_project_links = fields
        .project_paths
        .as_ref()
        .is_some_and(|paths| !paths.is_empty());

    enum UpdateErr {
        Corrupt,
        Conflict,
        BadRequest(String),
    }

    let folders_path = routes.config_dir().join("folders.json");
    let target_id = folder_id.to_owned();

    let outcome = crate::spawn_blocking(move || {
        update_json_file_atomic::<_, Option<Value>, UpdateErr>(
            &folders_path,
            Value::Array(Vec::new()),
            true,
            |current| {
                let mut rows = ensure_rows_array(current).map_err(|()| UpdateErr::Corrupt)?;
                let mut found_view = None;
                for row in &mut rows {
                    if row.get("id").and_then(Value::as_str) != Some(target_id.as_str())
                        || row_owner(row) != Some(owner_id)
                    {
                        continue;
                    }
                    let revision = row.get("revision").and_then(Value::as_i64).unwrap_or(0);
                    if let Some(expected) = fields.expected_revision {
                        if expected != revision {
                            return Err(UpdateErr::Conflict);
                        }
                    }
                    let view = project_folder_view(row);
                    let retains_project_links = includes_project_links && {
                        let same_paths = view["projectPaths"] == json!(fields.project_paths);
                        let same_read_only = fields.read_only_paths.as_ref().is_none_or(|paths| {
                            let saved = view["readOnlyPaths"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(Value::as_str)
                                .collect::<BTreeSet<_>>();
                            let submitted =
                                paths.iter().map(String::as_str).collect::<BTreeSet<_>>();
                            saved == submitted
                        });
                        same_paths && same_read_only
                    };
                    let existing_paths: Vec<String> = view
                        .get("projectPaths")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let paths = fields.project_paths.clone().unwrap_or(existing_paths);
                    let readonly = match &fields.read_only_paths {
                        Some(explicit) => explicit.clone(),
                        None => view
                            .get("readOnlyPaths")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .filter(|p| paths.iter().any(|existing| existing == p))
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default(),
                    };
                    if readonly.iter().any(|p| !paths.contains(p)) {
                        return Err(UpdateErr::BadRequest(
                            "readOnlyPaths must be a subset of projectPaths".to_owned(),
                        ));
                    }
                    if let Some(ref name) = fields.name {
                        row.insert("name".to_owned(), Value::String(name.clone()));
                    }
                    if let Some(ref color) = fields.color {
                        row.insert("color".to_owned(), Value::String(color.clone()));
                    }
                    if let Some(collapsed) = fields.collapsed {
                        row.insert("collapsed".to_owned(), Value::Bool(collapsed));
                    }
                    if let Some(order) = fields.order {
                        row.insert("order".to_owned(), Value::from(order));
                    }
                    row.insert("ownerUserId".to_owned(), Value::from(owner_id));
                    row.insert("revision".to_owned(), Value::from(revision + 1));
                    if !retains_project_links {
                        let primary = paths.first().cloned().unwrap_or_default();
                        row.insert(
                            "projectPaths".to_owned(),
                            Value::Array(paths.into_iter().map(Value::String).collect()),
                        );
                        row.insert("projectPath".to_owned(), Value::String(primary));
                        row.insert(
                            "readOnlyPaths".to_owned(),
                            Value::Array(readonly.into_iter().map(Value::String).collect()),
                        );
                    }
                    found_view = Some(project_folder_view(row));
                    break;
                }
                if found_view.is_some() {
                    let encoded = Value::Array(rows.into_iter().map(Value::Object).collect());
                    Ok((Some(encoded), found_view))
                } else {
                    Ok((None, None))
                }
            },
        )
    })
    .await;

    match outcome {
        Ok(Ok(Some(view))) => {
            routes.notify_folders_changed(owner_id, None);
            Some(v4_json_response(method, StatusCode::OK, &view, request_id))
        }
        Ok(Ok(None)) => Some(v4_not_found(method, "Folder not found", path, request_id)),
        Ok(Err(JsonFileError::Mutator(UpdateErr::Conflict))) => Some(v4_conflict(
            method,
            "Project settings changed elsewhere. Reload before saving again.",
            path,
            request_id,
        )),
        Ok(Err(JsonFileError::Mutator(UpdateErr::BadRequest(detail)))) => {
            Some(v4_bad_request(method, &detail, path, request_id))
        }
        _ => Some(v4_internal_error(
            method,
            "Internal server error",
            path,
            request_id,
        )),
    }
}

async fn handle_delete_folder(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    folder_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let folders_path = routes.config_dir().join("folders.json");
    let target_id = folder_id.to_owned();

    let outcome = crate::spawn_blocking(move || {
        update_json_file_atomic::<_, bool, &'static str>(
            &folders_path,
            Value::Array(Vec::new()),
            true,
            |current| {
                let rows = ensure_rows_array(current).map_err(|()| "corrupt")?;
                let mut kept = Vec::with_capacity(rows.len());
                let mut deleted = false;
                for row in rows {
                    if row.get("id").and_then(Value::as_str) == Some(target_id.as_str())
                        && row_owner(&row) == Some(owner_id)
                    {
                        deleted = true;
                    } else {
                        kept.push(row);
                    }
                }
                if deleted {
                    let encoded = Value::Array(kept.into_iter().map(Value::Object).collect());
                    Ok((Some(encoded), true))
                } else {
                    Ok((None, false))
                }
            },
        )
    })
    .await;

    match outcome {
        Ok(Ok(true)) => {
            routes.notify_folders_changed(owner_id, Some(folder_id));
            v4_json_response(method, StatusCode::OK, &json!({}), request_id)
        }
        Ok(Ok(false)) => v4_not_found(method, "Folder not found", path, request_id),
        _ => v4_internal_error(method, "Internal server error", path, request_id),
    }
}

async fn handle_reorder_folders(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["order"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let folder_ids = match optional_list_str(&parsed, "order") {
        Ok(ids) => ids,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };

    let folders_path = routes.config_dir().join("folders.json");
    let outcome = crate::spawn_blocking(move || {
        update_json_file_atomic::<_, (), &'static str>(
            &folders_path,
            Value::Array(Vec::new()),
            true,
            |current| {
                let mut rows = ensure_rows_array(current).map_err(|()| "corrupt")?;
                let mut ranks: HashMap<String, usize> = HashMap::new();
                for id in folder_ids {
                    let next_rank = ranks.len();
                    ranks.entry(id).or_insert(next_rank);
                }
                let fallback_rank = ranks.len();
                let mut owned_indices: Vec<usize> = rows
                    .iter()
                    .enumerate()
                    .filter(|(_, row)| row_owner(row) == Some(owner_id))
                    .map(|(idx, _)| idx)
                    .collect();
                owned_indices.sort_by_key(|&idx| {
                    let row = &rows[idx];
                    let id = row.get("id").and_then(Value::as_str).unwrap_or("");
                    let rank = ranks.get(id).copied().unwrap_or(fallback_rank);
                    let order = row.get("order").and_then(Value::as_i64).unwrap_or(0);
                    (rank, order)
                });
                for (new_order, idx) in owned_indices.into_iter().enumerate() {
                    rows[idx].insert("order".to_owned(), Value::from(new_order as i64));
                    rows[idx].insert("ownerUserId".to_owned(), Value::from(owner_id));
                }
                let encoded = Value::Array(rows.into_iter().map(Value::Object).collect());
                Ok((Some(encoded), ()))
            },
        )
    })
    .await;

    match outcome {
        Ok(Ok(())) => {
            routes.notify_folders_changed(owner_id, None);
            v4_json_response(method, StatusCode::OK, &json!({}), request_id)
        }
        _ => v4_internal_error(method, "Internal server error", path, request_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_color_validation_matches_python() {
        assert!(is_valid_folder_color(""));
        assert!(is_valid_folder_color("#abc"));
        assert!(is_valid_folder_color("#A1b2C3"));
        assert!(!is_valid_folder_color("red"));
        assert!(!is_valid_folder_color("#abcd"));
        assert!(!is_valid_folder_color("#12345g"));
    }

    #[test]
    fn folder_view_normalizes_paths_color_and_strips_owner() {
        let raw = json!({
            "id": "f_1",
            "name": "Demo",
            "color": "expression(alert(1))",
            "projectPath": "/a",
            "projectPaths": ["/a", "/b", "/a"],
            "readOnlyPaths": ["/b", "/not-in-paths"],
            "ownerUserId": 7
        });
        let view = project_folder_view(raw.as_object().unwrap());
        assert_eq!(view["color"], "");
        assert_eq!(view["projectPath"], "/a");
        assert_eq!(view["projectPaths"], json!(["/a", "/b"]));
        assert_eq!(view["readOnlyPaths"], json!(["/b"]));
        assert_eq!(view["revision"], 0);
        assert!(view.get("ownerUserId").is_none());
    }

    struct StubStore;
    impl crate::routes::ApiStoragePort for StubStore {
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
            _cid: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn routes_for(data_dir: &std::path::Path) -> std::sync::Arc<NativeRoutes> {
        NativeRoutes::with_store(std::sync::Arc::new(StubStore))
            .with_data_dir(data_dir.to_path_buf())
    }

    #[tokio::test]
    async fn bounded_nofollow_list_owned_folders_rejects_oversize_symlink_fifo_and_scopes_owner() {
        let tmp = tempfile::tempdir().unwrap();

        // Missing file preserves NotFound -> Ok(vec![]).
        let empty = tmp.path().join("empty");
        assert_eq!(list_owned_folders(&routes_for(&empty), 7).await, Ok(vec![]));

        // Normal file filters strictly by owner_id.
        let ok_data = tmp.path().join("ok");
        let ok_cfg = ok_data.join("config");
        std::fs::create_dir_all(&ok_cfg).unwrap();
        let ok_file = ok_cfg.join("folders.json");
        std::fs::write(
            &ok_file,
            r#"[{"id":"f7","name":"Seven","ownerUserId":7},{"id":"f8","name":"Eight","ownerUserId":8}]"#,
        )
        .unwrap();
        let ok_routes = routes_for(&ok_data);
        let owner7 = list_owned_folders(&ok_routes, 7).await.unwrap();
        assert_eq!(owner7.len(), 1);
        assert_eq!(owner7[0]["id"], json!("f7"));
        let owner8 = list_owned_folders(&ok_routes, 8).await.unwrap();
        assert_eq!(owner8.len(), 1);
        assert_eq!(owner8[0]["id"], json!("f8"));

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) returns Err(()).
        let big_data = tmp.path().join("big");
        let big_cfg = big_data.join("config");
        std::fs::create_dir_all(&big_cfg).unwrap();
        let prefix = r#"[{"id":"f7","name":"Seven","ownerUserId":7,"pad":""#;
        let suffix = r#""}]"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(
            big_cfg.join("folders.json"),
            format!("{prefix}{pad}{suffix}"),
        )
        .unwrap();
        assert!(list_owned_folders(&routes_for(&big_data), 7).await.is_err());

        #[cfg(unix)]
        {
            let link_data = tmp.path().join("link");
            let link_cfg = link_data.join("config");
            std::fs::create_dir_all(&link_cfg).unwrap();
            std::os::unix::fs::symlink(&ok_file, link_cfg.join("folders.json")).unwrap();
            assert!(list_owned_folders(&routes_for(&link_data), 7)
                .await
                .is_err());

            let fifo_data = tmp.path().join("fifo");
            let fifo_cfg = fifo_data.join("config");
            std::fs::create_dir_all(&fifo_cfg).unwrap();
            let fifo_file = fifo_cfg.join("folders.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_file)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed");
            let fifo_routes = routes_for(&fifo_data);
            match tokio::time::timeout(
                std::time::Duration::from_secs(2),
                list_owned_folders(&fifo_routes, 7),
            )
            .await
            {
                Ok(res) => assert!(res.is_err(), "FIFO folders.json must be rejected"),
                Err(_) => {
                    let _ = rustix::fs::open(
                        &fifo_file,
                        rustix::fs::OFlags::WRONLY
                            | rustix::fs::OFlags::NONBLOCK
                            | rustix::fs::OFlags::CLOEXEC,
                        rustix::fs::Mode::empty(),
                    );
                    panic!("list_owned_folders blocked on FIFO");
                }
            }
        }
    }
}
