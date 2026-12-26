//! Coordination conversation pagination handler and cursor helpers.

use super::*;

pub(in crate::routes::projects) fn project_conv_scope_key(owner: i64, project: &str) -> String {
    let raw = py_json_dumps_str(&json!([owner, project]), true, true);
    sha256_hex(raw.as_bytes())
}

pub(in crate::routes::projects) fn project_conv_encode_cursor(
    scope: &str,
    updated_at: i64,
    id: &str,
) -> String {
    let raw = py_json_dumps_str(&json!([scope, 1, updated_at, id]), true, true);
    b64url_encode_no_pad(raw.as_bytes())
}

pub(in crate::routes::projects) fn project_conv_decode_cursor(
    cursor: Option<&str>,
    scope: &str,
) -> Result<(Option<i64>, String), String> {
    let Some(c) = cursor.filter(|s| !s.is_empty()) else {
        return Ok((None, String::new()));
    };
    if c.chars().count() > 1024 {
        return Err("Invalid project conversation cursor".to_owned());
    }
    let raw =
        b64url_decode_no_pad(c).ok_or_else(|| "Invalid project conversation cursor".to_owned())?;
    let val: Value = serde_json::from_slice(&raw)
        .map_err(|_| "Invalid project conversation cursor".to_owned())?;
    let arr = val
        .as_array()
        .ok_or_else(|| "Invalid project conversation cursor".to_owned())?;
    if arr.len() != 4 || arr[0].as_str() != Some(scope) || is_strict_int(&arr[1]) != Some(1) {
        return Err("Invalid project conversation cursor".to_owned());
    }
    let Some(ts) = is_strict_int(&arr[2]).filter(|&n| n >= 0) else {
        return Err("Invalid project conversation cursor".to_owned());
    };
    let Some(id) = arr[3].as_str().filter(|s| {
        let n = s.chars().count();
        (1..=256).contains(&n)
    }) else {
        return Err("Invalid project conversation cursor".to_owned());
    };
    Ok((Some(ts), id.to_owned()))
}

fn conversation_row_meta(row: &Value) -> Option<&Map<String, Value>> {
    row.get("metadata")
        .and_then(Value::as_object)
        .or_else(|| row.as_object())
}

pub(in crate::routes::projects) async fn handle_coordination_conversations(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return Some(*resp),
    };
    let project = normalize_project_path(&raw_path);
    if project.is_empty() {
        return Some(v4_bad_request(
            method,
            "A project path is required",
            path,
            request_id,
        ));
    }
    let cursor = query_param(query, "cursor");
    let scope = project_conv_scope_key(owner, &project);
    let (timestamp, identity) = match project_conv_decode_cursor(cursor.as_deref(), &scope) {
        Ok(pair) => pair,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };

    let mut list_p = Map::new();
    list_p.insert("user_id".to_owned(), Value::from(owner));
    list_p.insert("catalog_page".to_owned(), Value::Bool(true));
    list_p.insert("include_messages".to_owned(), Value::Bool(false));
    list_p.insert(
        "order_by".to_owned(),
        Value::String("updated_at_desc".to_owned()),
    );
    list_p.insert("limit".to_owned(), Value::from(COORD_CONVS_PAGE_SIZE));
    list_p.insert("before_id".to_owned(), Value::String(identity.clone()));
    if let Some(ts) = timestamp {
        list_p.insert("before_updated_at".to_owned(), Value::from(ts));
    }
    list_p.insert(
        "settings_keys".to_owned(),
        json!([
            "canonicalProjectPath",
            "projectPath",
            "_coordinatorSource",
            "parentConversationId",
            "archived",
            "readOnly",
            "folderId"
        ]),
    );

    let mut binding_p = Map::new();
    binding_p.insert("user_id".to_owned(), Value::from(owner));
    binding_p.insert(
        "namespace".to_owned(),
        Value::String(tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE.to_owned()),
    );
    binding_p.insert(
        "key".to_owned(),
        Value::String(format!("{owner}:{}", sha256_hex(project.as_bytes()))),
    );
    let (page_res, binding_res) = tokio::join!(
        routes.query("conversation.list", list_p),
        routes.query("record.get", binding_p),
    );
    let page_raw = match page_res {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let bound_coordinator_id = binding_res
        .ok()
        .and_then(|v| {
            v.pointer("/value/conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let (items, has_more) = match page_raw {
        Value::Object(page_obj) => {
            let items = page_obj
                .get("items")
                .or_else(|| page_obj.get("conversations"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let has_more = page_obj
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (items, has_more)
        }
        Value::Array(items) => (items, false),
        _ => {
            return Some(v4_internal_error(
                method,
                "Malformed conversation list response",
                path,
                request_id,
            ));
        }
    };

    let mut rows = Vec::new();
    for row in &items {
        let Some(meta) = conversation_row_meta(row) else {
            continue;
        };
        let settings = meta.get("settings").and_then(Value::as_object);
        let archived = py_val_truthy(settings.and_then(|s| s.get("archived")));
        let read_only = py_val_truthy(settings.and_then(|s| s.get("readOnly")));
        let row_proj = settings
            .and_then(|s| {
                s.get("canonicalProjectPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .or_else(|| s.get("projectPath").and_then(Value::as_str))
            })
            .unwrap_or("");
        let source = settings
            .and_then(|s| {
                s.get("_coordinatorSource")
                    .or_else(|| s.get("parentConversationId"))
            })
            .filter(|v| py_val_truthy(Some(v)));
        let source_matches_binding = source
            .and_then(Value::as_str)
            .is_some_and(|cid| !bound_coordinator_id.is_empty() && cid == bound_coordinator_id);
        if archived
            || read_only
            || (normalize_project_path(row_proj) != project && !source_matches_binding)
        {
            continue;
        }
        let id = meta.get("id").and_then(Value::as_str).unwrap_or("");
        // A matching project row without a recorded coordinator is not a
        // member of any coordinator group. Never fall through to a missing
        // proxy for it: the Rust-only server answered the router/watchdog
        // paths HTTP 404 and the office retried the stream forever
        // (2026-12-04). The lead's own pinned entry is not in this page.
        let Some(source) = source else {
            continue;
        };
        let coord_id = source
            .as_str()
            .filter(|s| {
                let n = s.chars().count();
                n > 0 && n <= 256
            })
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null);
        let folder_id = settings
            .and_then(|s| s.get("folderId"))
            .and_then(Value::as_str)
            .filter(|s| {
                let n = s.chars().count();
                n > 0 && n <= 512
            })
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null);
        let title_raw = meta
            .get("title")
            .filter(|v| py_val_truthy(Some(v)))
            .and_then(Value::as_str)
            .unwrap_or(id);
        let title: String = title_raw.chars().take(200).collect();
        let turn_count = meta
            .get("msg_count")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let created_at = meta
            .get("created_at")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let updated_at = meta
            .get("updated_at")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let mut entry = Map::new();
        entry.insert("conversationId".to_owned(), Value::String(id.to_owned()));
        entry.insert("title".to_owned(), Value::String(title));
        entry.insert("turnCount".to_owned(), Value::from(turn_count));
        entry.insert("createdAt".to_owned(), Value::from(created_at));
        entry.insert("updatedAt".to_owned(), Value::from(updated_at));
        entry.insert("coordinatorId".to_owned(), coord_id);
        entry.insert("folderId".to_owned(), folder_id);
        rows.push(Value::Object(entry));
    }

    // Only query active worker jobs when this page actually matched project
    // conversations; avoids wasted RPCs across empty or non-matching pages.
    if !rows.is_empty() {
        let mut wq = Map::new();
        wq.insert("user_id".to_owned(), Value::from(owner));
        wq.insert(
            "task_kinds".to_owned(),
            json!(tofu_contracts::worker_job::ALL_CONVERSATION_TASK_KINDS),
        );
        match routes.query("worker_job.active.list", wq).await {
            Ok(Value::Array(jobs)) => {
                let busy_ids: HashSet<String> = jobs
                    .into_iter()
                    .filter_map(|job| {
                        job.get("conversation_id")
                            .or_else(|| job.get("conversationId"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect();
                if !busy_ids.is_empty() {
                    for row in &mut rows {
                        if let Some(obj) = row.as_object_mut() {
                            if obj
                                .get("conversationId")
                                .and_then(Value::as_str)
                                .is_some_and(|cid| busy_ids.contains(cid))
                            {
                                obj.insert("busy".to_owned(), Value::Bool(true));
                            }
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!(
                    "[projects/history_and_continuity] worker_job.active.list failed for owner={owner}: {} ({})",
                    err.code, err.message
                );
            }
        }
    }

    let next_cursor = if has_more {
        let Some(last) = items.last().and_then(conversation_row_meta) else {
            return Some(v4_internal_error(
                method,
                "Malformed conversation list pagination boundary",
                path,
                request_id,
            ));
        };
        let Some(last_ts) = last.get("updated_at").and_then(is_strict_int) else {
            return Some(v4_internal_error(
                method,
                "Malformed conversation list pagination timestamp",
                path,
                request_id,
            ));
        };
        let Some(last_id) = last
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Some(v4_internal_error(
                method,
                "Malformed conversation list pagination id",
                path,
                request_id,
            ));
        };
        if let Some(prev_ts) = timestamp {
            if (last_ts, last_id) >= (prev_ts, identity.as_str()) {
                return Some(v4_native_runtime_unavailable(
                    method,
                    "Project coordination conversation cursor did not advance.",
                    path,
                    request_id,
                ));
            }
        }
        Value::String(project_conv_encode_cursor(&scope, last_ts, last_id))
    } else {
        Value::Null
    };
    let coverage = if next_cursor.is_null() {
        "complete"
    } else {
        "page"
    };
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "conversations": rows,
            "nextCursor": next_cursor,
            "coverage": coverage,
        }),
        request_id,
    ))
}
