//! Coordination conversations, progress history, report links, deliverables, assignments, and responsibilities read handlers.

use super::*;

fn b64url_encode_no_pad(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    match input.len() - i {
        1 => {
            let n = (input[i] as u32) << 16;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
        }
        2 => {
            let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        _ => {}
    }
    out
}

fn b64url_decode_no_pad(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in trimmed.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    if bits > 0 && (buf & ((1 << bits) - 1)) != 0 {
        return None;
    }
    Some(out)
}

fn write_py_json_val(val: &Value, compact: bool, ensure_ascii: bool, out: &mut String) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if ensure_ascii {
                out.push_str(&python_ascii_json_string(s));
            } else {
                out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()));
            }
        }
        Value::Array(items) => {
            out.push('[');
            let sep = if compact { "," } else { ", " };
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(sep);
                }
                write_py_json_val(item, compact, ensure_ascii, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let sep = if compact { "," } else { ", " };
            let kv_sep = if compact { ":" } else { ": " };
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx > 0 {
                    out.push_str(sep);
                }
                write_py_json_val(&Value::String(k.clone()), compact, ensure_ascii, out);
                out.push_str(kv_sep);
                write_py_json_val(v, compact, ensure_ascii, out);
            }
            out.push('}');
        }
    }
}

fn py_json_dumps_str(val: &Value, compact: bool, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_py_json_val(val, compact, ensure_ascii, &mut out);
    out
}

fn py_val_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn collapse_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn progress_head_key(owner: i64, project: &str) -> String {
    tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, project)
}

fn task_history_digest_parts(parts: &[Value]) -> String {
    let raw = py_json_dumps_str(&Value::Array(parts.to_vec()), false, false);
    sha256_hex(raw.as_bytes())
}

fn task_history_scope_prefix(owner: i64, project: &str, coord_id: &str, rev: i64) -> String {
    tofu_turn_lifecycle::task_history::scope_prefix(&json!({
        "owner":owner, "projectPath":project, "coordinatorId":coord_id, "bindingRevision":rev,
    }))
}

pub(super) fn report_links_prefix(owner: i64, project: &str, coordinator: &str) -> String {
    tofu_contracts::coordinator_report::link_prefix(owner as u64, project, coordinator, |scope| {
        sha256_hex(scope.as_bytes())
    })
}

fn history_page_fingerprint(group: Option<&str>, needle: &str) -> String {
    task_history_digest_parts(&[
        Value::String("history-page".to_owned()),
        Value::String(group.unwrap_or("").to_owned()),
        Value::String(needle.to_owned()),
    ])[..16]
        .to_owned()
}

fn is_lower_hex_exact(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn project_conv_scope_key(owner: i64, project: &str) -> String {
    let raw = py_json_dumps_str(&json!([owner, project]), true, true);
    sha256_hex(raw.as_bytes())
}

pub(super) fn project_conv_encode_cursor(scope: &str, updated_at: i64, id: &str) -> String {
    let raw = py_json_dumps_str(&json!([scope, 1, updated_at, id]), true, true);
    b64url_encode_no_pad(raw.as_bytes())
}

pub(super) fn project_conv_decode_cursor(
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

pub(super) async fn handle_coordination_conversations(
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
    let mut wq = Map::new();
    wq.insert("user_id".to_owned(), Value::from(owner));
    wq.insert("task_kinds".to_owned(), json!(["conversation-attempt"]));
    let (page_res, binding_res, jobs_res) = tokio::join!(
        routes.query("conversation.list", list_p),
        routes.query("record.get", binding_p),
        routes.query("worker_job.active.list", wq),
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

    // Fetch live busy conversation IDs from worker_job.active.list.
    let mut busy_ids: HashSet<String> = HashSet::new();
    if let Ok(Value::Array(jobs)) = jobs_res {
        for job in jobs {
            if let Some(cid) = job
                .get("conversation_id")
                .or_else(|| job.get("conversationId"))
                .and_then(Value::as_str)
            {
                busy_ids.insert(cid.to_owned());
            }
        }
    }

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
        if busy_ids.contains(id) {
            entry.insert("busy".to_owned(), Value::Bool(true));
        }
        rows.push(Value::Object(entry));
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

struct ProgressCurrentState {
    binding: CoordinationBinding,
    head: Option<Map<String, Value>>,
}

async fn read_progress_current(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<ProgressCurrentState, ProjectRouteError> {
    let binding = read_coordination_binding(routes, owner, project).await?;
    if binding.availability != "available" || binding.conversation_id.is_empty() {
        return Ok(ProgressCurrentState {
            binding,
            head: None,
        });
    }
    let head = read_progress_head(routes, owner, project, &binding.conversation_id).await?;
    Ok(ProgressCurrentState { binding, head })
}

pub(in crate::routes) async fn coordinator_progress_summary(
    routes: &NativeRoutes,
    owner: i64,
    binding: &super::super::router::CoordinationBinding,
) -> Result<Option<Map<String, Value>>, ProjectRouteError> {
    use tofu_channels_router::router::owner_ops::{projects_proactive_view, projects_wire};

    let Some(head) = read_progress_head(
        routes,
        owner,
        &binding.project_path,
        &binding.conversation_id,
    )
    .await?
    else {
        return Ok(None);
    };
    let view = Value::Object(projects_proactive_view(Some(&head), &[], now_millis()));
    let mut wire = projects_wire(&[view], Value::Null)
        .map_err(|_| integrity_err("Invalid Coordinator progress summary"))?;
    let Some(Value::Object(summary)) = wire
        .get_mut("projects")
        .and_then(Value::as_array_mut)
        .and_then(Vec::pop)
    else {
        return Err(integrity_err("Invalid Coordinator progress summary").into());
    };
    Ok(Some(summary))
}

/// A head belongs to the same owner + project + coordinator conversation across
/// binding revisions. Advance a binding's revision without rebinding (same
/// coordinator conversation) and its stored board stays readable; a head for a
/// different coordinator id is never surfaced, so a rebound project cannot leak
/// the prior coordinator's board.
fn extract_scoped_progress_head(
    raw: &Value,
    owner: i64,
    project: &str,
    conversation: &str,
) -> Option<Map<String, Value>> {
    raw.as_object()
        .and_then(|r| r.get("value"))
        .and_then(Value::as_object)
        .filter(|val| {
            val.get("scope")
                .and_then(Value::as_object)
                .is_some_and(|s| {
                    s.get("owner").and_then(is_strict_int) == Some(owner)
                        && s.get("projectPath").and_then(Value::as_str) == Some(project)
                        && s.get("coordinatorId").and_then(Value::as_str) == Some(conversation)
                })
        })
        .cloned()
}

pub(in crate::routes) async fn read_progress_head(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    conversation: &str,
) -> Result<Option<Map<String, Value>>, ProjectRouteError> {
    let key = progress_head_key(owner, project);
    let mut gp = Map::new();
    gp.insert(
        "namespace".to_owned(),
        Value::String(PROGRESS_HEAD_NAMESPACE.to_owned()),
    );
    gp.insert("key".to_owned(), Value::String(key));
    gp.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", gp).await?;
    Ok(extract_scoped_progress_head(
        &raw,
        owner,
        project,
        conversation,
    ))
}

/// Pipelined batch `record.get` for Coordinator progress heads across all bound projects.
pub(in crate::routes) async fn read_progress_heads_batch(
    routes: &NativeRoutes,
    owner: i64,
    bindings: &[super::super::router::CoordinationBinding],
) -> Vec<Result<Option<Map<String, Value>>, ProjectRouteError>> {
    if bindings.is_empty() {
        return Vec::new();
    }
    let payloads: Vec<Map<String, Value>> = bindings
        .iter()
        .map(|binding| {
            let mut gp = Map::new();
            gp.insert(
                "namespace".to_owned(),
                Value::String(PROGRESS_HEAD_NAMESPACE.to_owned()),
            );
            gp.insert(
                "key".to_owned(),
                Value::String(progress_head_key(owner, &binding.project_path)),
            );
            gp.insert("user_id".to_owned(), Value::from(owner));
            gp
        })
        .collect();
    routes
        .query_many_results("record.get", payloads)
        .await
        .into_iter()
        .zip(bindings.iter())
        .map(|(res, binding)| {
            res.map(|raw| {
                extract_scoped_progress_head(
                    &raw,
                    owner,
                    &binding.project_path,
                    &binding.conversation_id,
                )
            })
            .map_err(ProjectRouteError::from)
        })
        .collect()
}

fn build_task_history_entry(
    record: &Value,
    board: Option<&Value>,
    task: Option<&Value>,
    now_ms: i64,
) -> Result<Value, ProjectRouteError> {
    let mut entry = Map::new();
    for name in [
        "key",
        "title",
        "formerTitles",
        "status",
        "progress",
        "reason",
        "blocker",
        "due",
        "dueAt",
        "firstSeenAt",
        "lastSeenAt",
        "changedAt",
        "departedAt",
        "completedAt",
        "lastAssignmentId",
    ] {
        if let Some(val) = record.get(name) {
            entry.insert(name.to_owned(), val.clone());
        }
    }
    if let Some(t) = task {
        let updated_at = board
            .and_then(|b| b.get("updatedAt"))
            .and_then(is_strict_int)
            .unwrap_or(0);
        if let Some(title) = t.get("title") {
            entry.insert("title".to_owned(), title.clone());
        }
        if let Some(status) = t.get("status") {
            entry.insert("status".to_owned(), status.clone());
        }
        if let Some(progress) = t.get("progress") {
            entry.insert("progress".to_owned(), progress.clone());
        } else {
            entry.remove("progress");
        }
        if let Some(reason) = t.get("reason") {
            entry.insert("reason".to_owned(), reason.clone());
        } else {
            entry.remove("reason");
        }
        if let Some(blocker) = t.get("blocker") {
            entry.insert("blocker".to_owned(), blocker.clone());
        } else {
            entry.remove("blocker");
        }
        if let Some(due) = t.get("due") {
            let due_at = tofu_turn_lifecycle::commitments::due_ms(due)
                .map_err(|error| integrity_err(error.message))?;
            entry.insert("due".to_owned(), due.clone());
            entry.insert("dueAt".to_owned(), json!(due_at));
        } else {
            entry.remove("due");
            entry.remove("dueAt");
        }
        entry.remove("departedAt");
        entry.insert("lastSeenAt".to_owned(), Value::from(updated_at));
    } else if let Some(tr) = record.get("translation") {
        entry.insert("translation".to_owned(), tr.clone());
    }
    entry.insert("onBoard".to_owned(), Value::Bool(task.is_some()));
    let status = entry
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let dropped = task.is_none() && matches!(status.as_str(), "pending" | "in_progress");
    entry.insert("dropped".to_owned(), Value::Bool(dropped));
    if let Some(due_at) = entry.get("dueAt").and_then(is_strict_int) {
        let outcome = if status == "cancelled" {
            "withdrawn"
        } else if status == "completed" {
            let completed_at = entry
                .get("completedAt")
                .or_else(|| entry.get("changedAt"))
                .and_then(is_strict_int)
                .unwrap_or(0);
            if completed_at <= due_at {
                "met"
            } else {
                "missed"
            }
        } else if now_ms > due_at {
            "missed"
        } else {
            "open"
        };
        entry.insert("dueOutcome".to_owned(), Value::String(outcome.to_owned()));
    }
    Ok(Value::Object(entry))
}

pub(super) async fn load_committed_history_entries(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    conversation_filter: Option<&str>,
) -> Result<Option<(CoordinationBinding, Option<Map<String, Value>>, Vec<Value>)>, ProjectRouteError>
{
    let state = read_progress_current(routes, owner, project).await?;
    let Some(ref head) = state.head else {
        return Ok(Some((state.binding, None, Vec::new())));
    };
    if let Some(cid) = conversation_filter {
        if state.binding.conversation_id != cid {
            return Ok(Some((state.binding, None, Vec::new())));
        }
    }
    let Some(board) = head.get("board") else {
        return Ok(Some((state.binding, state.head, Vec::new())));
    };
    let legacy_keys: Vec<Value>;
    let is_legacy = head.get("taskKeys").and_then(Value::as_array).is_none();
    let task_keys = if let Some(keys) = head.get("taskKeys").and_then(Value::as_array) {
        keys
    } else if conversation_filter.is_some() {
        legacy_keys = tofu_turn_lifecycle::task_history::plan_transition_in_memory(
            &Value::Null,
            &[],
            board,
            &Map::new(),
            false,
        )
        .into_iter()
        .map(Value::String)
        .collect();
        &legacy_keys
    } else {
        legacy_keys = board
            .get("tasks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|task| task.get("id").or_else(|| task.get("taskId")).cloned())
            .filter(Value::is_string)
            .collect();
        &legacy_keys
    };

    let prefix = task_history_scope_prefix(
        owner,
        project,
        &state.binding.conversation_id,
        state.binding.revision,
    );
    let mut shown: HashMap<String, Value> = HashMap::new();
    if !is_legacy || conversation_filter.is_none() {
        let mut after = String::new();
        loop {
            let mut lp = Map::new();
            lp.insert(
                "namespace".to_owned(),
                Value::String(PROGRESS_HISTORY_NAMESPACE.to_owned()),
            );
            lp.insert("prefix".to_owned(), Value::String(prefix.clone()));
            lp.insert("user_id".to_owned(), Value::from(owner));
            lp.insert("limit".to_owned(), Value::from(1000));
            if !after.is_empty() {
                lp.insert("after_key".to_owned(), Value::String(after.clone()));
            }
            let rows = routes.query("record.list", lp).await?;
            let arr = rows.as_array().cloned().unwrap_or_default();
            let count = arr.len();
            for row in &arr {
                let rkey = row.get("key").and_then(Value::as_str).unwrap_or("");
                let Some(val) = row.get("value") else {
                    continue;
                };
                let short_key = rkey.strip_prefix(&prefix).unwrap_or(rkey).to_owned();
                shown.insert(short_key, val.clone());
            }
            if count < 1000 {
                break;
            }
            after = arr
                .last()
                .and_then(|r| r.get("key"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if after.is_empty() {
                break;
            }
        }
    }

    let now = now_millis();
    let entries = tofu_turn_lifecycle::task_history::committed_history_records(
        head,
        shown.into_iter().collect(),
        Some(task_keys),
    )
    .into_iter()
    .map(|(record, task)| build_task_history_entry(&record, Some(board), task, now))
    .collect::<Result<Vec<_>, _>>()?;
    Ok(Some((state.binding, state.head, entries)))
}

fn parse_history_cursor(
    cursor: &str,
    group: Option<&str>,
    needle: &str,
) -> Result<(i64, i64, String), String> {
    let parts: Vec<&str> = cursor.split('.').collect();
    if parts.len() != 4 {
        return Err("cursor does not belong to this history query".to_owned());
    }
    if !parts[0].bytes().all(|b| b.is_ascii_digit())
        || parts[0].is_empty()
        || !parts[1].bytes().all(|b| b.is_ascii_digit())
        || parts[1].is_empty()
        || !is_lower_hex_exact(parts[2], 32)
        || !is_lower_hex_exact(parts[3], 16)
    {
        return Err("cursor does not belong to this history query".to_owned());
    }
    if parts[3] != history_page_fingerprint(group, needle) {
        return Err("cursor does not belong to this history query".to_owned());
    }
    let rank: i64 = parts[0]
        .parse()
        .map_err(|_| "cursor does not belong to this history query".to_owned())?;
    let changed: i64 = parts[1]
        .parse()
        .map_err(|_| "cursor does not belong to this history query".to_owned())?;
    Ok((rank, -changed, parts[2].to_owned()))
}

fn history_entry_group(entry: &Value) -> &str {
    if entry.get("dropped") == Some(&Value::Bool(true)) {
        "dropped"
    } else {
        entry.get("status").and_then(Value::as_str).unwrap_or("")
    }
}

pub(super) async fn handle_coordination_progress_history(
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
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    let group_opt = query_param(query, "group").filter(|s| !s.is_empty());
    if let Some(ref g) = group_opt {
        if !PROGRESS_HISTORY_GROUPS.contains(&g.as_str()) {
            return Some(v4_bad_request(
                method,
                &format!(
                    "group must be one of {}",
                    PROGRESS_HISTORY_GROUPS.join(", ")
                ),
                path,
                request_id,
            ));
        }
    }
    let q_raw = query_param(query, "q").unwrap_or_default();
    let needle = collapse_ws(&q_raw).to_lowercase();
    let cursor_opt = query_param(query, "cursor").filter(|s| !s.is_empty());
    let after = match cursor_opt.as_deref() {
        None => None,
        Some(c) => match parse_history_cursor(c, group_opt.as_deref(), &needle) {
            Ok(key) => Some(key),
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        },
    };

    let loaded = match load_committed_history_entries(routes, owner, &project, None).await {
        Ok(Some(tuple)) => tuple,
        Ok(None) => {
            return Some(v4_native_runtime_unavailable(
                method,
                "Project coordination history is unavailable.",
                path,
                request_id,
            ));
        }
        Err(err) => return Some(project_error_response(method, path, request_id, err)),
    };
    let (binding, head_opt, entries) = loaded;
    let translation = head_opt.as_ref().and_then(|h| h.get("translation"));

    let mut shown_as: HashMap<String, String> = HashMap::new();
    if let Some(texts) = translation
        .and_then(|t| t.get("texts"))
        .and_then(Value::as_array)
    {
        for item in texts {
            if let (Some(src), Some(txt)) = (
                item.get("source").and_then(Value::as_str),
                item.get("text").and_then(Value::as_str),
            ) {
                shown_as.insert(src.to_owned(), txt.to_owned());
            }
        }
    }
    let filtered: Vec<Value> = if needle.is_empty() {
        entries
    } else {
        entries
            .into_iter()
            .filter(|entry| {
                let mut written = vec![
                    entry.get("title").and_then(Value::as_str).unwrap_or(""),
                    entry.get("progress").and_then(Value::as_str).unwrap_or(""),
                    entry.get("reason").and_then(Value::as_str).unwrap_or(""),
                ];
                if let Some(former) = entry.get("formerTitles").and_then(Value::as_array) {
                    for f in former {
                        if let Some(s) = f.as_str() {
                            written.push(s);
                        }
                    }
                }
                if written.iter().any(|t| t.to_lowercase().contains(&needle)) {
                    return true;
                }
                if let Some(own) = entry
                    .get("translation")
                    .and_then(|tr| tr.get("texts"))
                    .and_then(Value::as_array)
                {
                    if own.iter().any(|item| {
                        item.get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.to_lowercase().contains(&needle))
                    }) {
                        return true;
                    }
                }
                written.iter().any(|t| {
                    shown_as
                        .get(*t)
                        .is_some_and(|tr| tr.to_lowercase().contains(&needle))
                })
            })
            .collect()
    };

    let mut counts = Map::new();
    for g in PROGRESS_HISTORY_GROUPS {
        counts.insert(g.to_owned(), Value::from(0));
    }
    for entry in &filtered {
        let g = history_entry_group(entry);
        if let Some(c) = counts.get_mut(g) {
            *c = Value::from(c.as_i64().unwrap_or(0) + 1);
        }
    }
    let mut scoped: Vec<Value> = match group_opt.as_deref() {
        Some(g) => filtered
            .into_iter()
            .filter(|e| history_entry_group(e) == g)
            .collect(),
        None => filtered,
    };
    let rank_of = |g: &str| -> i64 {
        PROGRESS_HISTORY_GROUPS
            .iter()
            .position(|&x| x == g)
            .unwrap_or(0) as i64
    };
    let order_key = |entry: &Value| -> (i64, i64, String) {
        let r = rank_of(history_entry_group(entry));
        let ch = entry.get("changedAt").and_then(is_strict_int).unwrap_or(0);
        let k = entry
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        (r, -ch, k)
    };
    scoped.sort_by_key(order_key);
    if let Some(after_key) = after {
        scoped.retain(|e| order_key(e) > after_key);
    }
    let has_more = scoped.len() > PROGRESS_HISTORY_PAGE_SIZE;
    let page_tasks: Vec<Value> = scoped
        .into_iter()
        .take(PROGRESS_HISTORY_PAGE_SIZE)
        .collect();
    let next_cursor = if has_more {
        page_tasks.last().map(|last| {
            let (rank, neg_ch, key) = order_key(last);
            Value::String(format!(
                "{rank}.{}.{key}.{}",
                -neg_ch,
                history_page_fingerprint(group_opt.as_deref(), &needle)
            ))
        })
    } else {
        None
    };

    let mut page = Map::new();
    page.insert("projectPath".to_owned(), Value::String(project));
    page.insert(
        "conversationId".to_owned(),
        Value::String(binding.conversation_id),
    );
    page.insert("bindingRevision".to_owned(), Value::from(binding.revision));
    page.insert("recorded".to_owned(), Value::Bool(true));
    page.insert("counts".to_owned(), Value::Object(counts));
    page.insert("tasks".to_owned(), Value::Array(page_tasks));
    page.insert(
        "nextCursor".to_owned(),
        next_cursor.clone().unwrap_or(Value::Null),
    );
    page.insert(
        "coverage".to_owned(),
        Value::String(
            if next_cursor.is_some() {
                "page"
            } else {
                "complete"
            }
            .to_owned(),
        ),
    );
    if let Some(tr) = translation.filter(|v| py_val_truthy(Some(v))) {
        page.insert("translation".to_owned(), tr.clone());
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(page),
        request_id,
    ))
}

pub(super) async fn handle_coordination_report_links(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    use tofu_contracts::coordinator_report;
    use tofu_turn_lifecycle::task_history::resolve_report_tasks_pure;

    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conversationId", "links", "path"]),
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
    let project = match coordination_identity(owner, raw_path) {
        Ok((project, _)) => project,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let coord_id = parsed
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let Some(links) = parsed
        .get("links")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
    else {
        return v4_bad_request(
            method,
            "links must be a non-empty list of {turnId, tasks}",
            path,
            request_id,
        );
    };

    // Verify `owned_conversation(coordinator_id, owner)`.
    if coord_id.is_empty() {
        return v4_forbidden(method, "forbidden", path, request_id);
    }
    let mut cg = Map::new();
    cg.insert("conv_id".to_owned(), Value::String(coord_id.clone()));
    cg.insert("user_id".to_owned(), Value::from(owner));
    cg.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", cg).await {
        Ok(Value::Object(_)) => {}
        Ok(_) => return v4_forbidden(method, "forbidden", path, request_id),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_forbidden" | "database_not_found"
            ) =>
        {
            return v4_forbidden(method, "forbidden", path, request_id);
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }

    let known_tasks =
        match load_committed_history_entries(routes, owner, &project, Some(&coord_id)).await {
            Ok(Some((_, _, entries))) => entries,
            Ok(None) => Vec::new(),
            Err(err) => return project_error_response(method, path, request_id, err),
        };

    let prefix = report_links_prefix(owner, &project, &coord_id);
    let mut linked = Vec::new();
    let mut unlinked = Vec::new();

    // Validate every link entry upfront and batch `turn.get` reads (no N+1).
    let mut parsed_links: Vec<(&str, Vec<String>)> = Vec::with_capacity(links.len());
    let mut turn_payloads: Vec<Map<String, Value>> = Vec::with_capacity(links.len());
    for entry in links {
        let turn_id = entry
            .as_object()
            .and_then(|o| o.get("turnId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(turn_id) = turn_id else {
            return v4_bad_request(method, "each link needs a turnId", path, request_id);
        };
        let titles: Vec<String> = match entry.as_object().and_then(|o| o.get("tasks")) {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        let mut tq = Map::new();
        tq.insert(
            "conversation_id".to_owned(),
            Value::String(coord_id.clone()),
        );
        tq.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
        tq.insert("user_id".to_owned(), Value::from(owner));
        tq.insert("include_projection".to_owned(), Value::Bool(false));
        turn_payloads.push(tq);
        parsed_links.push((turn_id, titles));
    }

    let turn_results = if turn_payloads.is_empty() {
        Vec::new()
    } else {
        routes.query_many_results("turn.get", turn_payloads).await
    };

    // Resolve tasks for report turns and collect candidate `record.get` probes
    // so existence checks run in one batched `query_many_results` call.
    struct PendingLinkPut<'a> {
        turn_id: &'a str,
        tkey: String,
        ttitle: String,
        full_key: String,
    }
    let mut pending_puts: Vec<PendingLinkPut<'_>> = Vec::new();
    let mut record_payloads: Vec<Map<String, Value>> = Vec::new();
    let mut link_outcomes: Vec<(&str, Vec<Value>, Vec<String>)> = Vec::new();

    for ((turn_id, titles), turn_result) in parsed_links.into_iter().zip(turn_results) {
        let is_report = match turn_result {
            Ok(turn) => coordinator_report::is_report_turn(&turn),
            Err(err) if err.code == "database_not_found" => false,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if !is_report {
            unlinked.push(json!({"turnId": turn_id, "reason": "not a report of this lead"}));
            continue;
        }
        let (tasks, missing) = resolve_report_tasks_pure(&known_tasks, &titles);
        for task in &tasks {
            let tkey = task
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let ttitle = task
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let full_key = format!("{prefix}{turn_id}:{tkey}");
            let mut get_p = Map::new();
            get_p.insert(
                "namespace".to_owned(),
                Value::String(coordinator_report::link_namespace().to_owned()),
            );
            get_p.insert("key".to_owned(), Value::String(full_key.clone()));
            get_p.insert("user_id".to_owned(), Value::from(owner));
            record_payloads.push(get_p);
            pending_puts.push(PendingLinkPut {
                turn_id,
                tkey,
                ttitle,
                full_key,
            });
        }
        link_outcomes.push((turn_id, tasks, missing));
    }

    let record_results = if record_payloads.is_empty() {
        Vec::new()
    } else {
        routes
            .query_many_results("record.get", record_payloads)
            .await
    };

    for (item, existing) in pending_puts.into_iter().zip(record_results) {
        let exists = match existing {
            Ok(Value::Object(_)) => true,
            Ok(Value::Null) => false,
            Ok(_) => {
                return project_error_response(
                    method,
                    path,
                    request_id,
                    integrity_err("Invalid report link record").into(),
                );
            }
            Err(err) if err.code == "database_not_found" => false,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if !exists {
            let mut put_p = Map::new();
            put_p.insert(
                "namespace".to_owned(),
                Value::String(coordinator_report::link_namespace().to_owned()),
            );
            put_p.insert("key".to_owned(), Value::String(item.full_key));
            put_p.insert("user_id".to_owned(), Value::from(owner));
            put_p.insert(
                "value".to_owned(),
                json!({
                    "owner": owner,
                    "projectPath": project,
                    "coordinatorId": coord_id,
                    "reportTurnId": item.turn_id,
                    "task": {"key": item.tkey, "title": item.ttitle},
                    "linkedAt": now_millis(),
                }),
            );
            put_p.insert("expected_version".to_owned(), Value::from(0));
            let cmd_id = format!(
                "coordinator-report-link:{}",
                random_hex(16).unwrap_or_else(|_| now_millis().to_string())
            );
            match routes.command("record.put", put_p, Some(cmd_id)).await {
                Ok(_) => {}
                Err(err) if err.code == "database_conflict" => {}
                Err(err) => {
                    return v4_storage_problem(method, &err, path, request_id, false);
                }
            }
        }
    }

    for (turn_id, tasks, missing) in link_outcomes {
        if !tasks.is_empty() {
            linked.push(json!({"turnId": turn_id, "tasks": tasks}));
        }
        if !missing.is_empty() {
            unlinked.push(json!({"turnId": turn_id, "tasks": missing}));
        }
    }

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"linked": linked, "unlinked": unlinked}),
        request_id,
    )
}

use tofu_contracts::worker_assignment::NAMESPACE as WORKER_ASSIGNMENT_NAMESPACE;
const PROGRESS_EVIDENCE_ASSIGNMENT_LIMIT: usize = 64;

#[derive(Clone)]
struct ProgressAssignmentRow {
    assignment_id: String,
    conversation_id: String,
    request_id: String,
    source_turn_id: String,
    board_task_keys: Vec<String>,
    phase: String,
    live: bool,
    failure_reason: Option<String>,
    last_evidence_at: Option<i64>,
    order_ts: i64,
}

fn epoch_to_ms(value: Option<&Value>) -> Option<i64> {
    let raw = value?;
    let num = if let Some(i) = is_strict_int(raw) {
        if i < 0 {
            return None;
        }
        i
    } else {
        let f = raw.as_f64().filter(|f| f.is_finite() && *f >= 0.0)?;
        f as i64
    };
    if num == 0 {
        return None;
    }
    if num < 10_000_000_000 {
        num.checked_mul(1000)
    } else {
        Some(num)
    }
}

fn newest_evidence_ms(attempt: &Value, turn: &Value) -> Option<i64> {
    let mut best: Option<i64> = None;
    for obj in [attempt, turn] {
        for key in ["completedAt", "updatedAt", "startedAt", "createdAt"] {
            if let Some(ts) = epoch_to_ms(obj.get(key)) {
                best = Some(best.map_or(ts, |prev| prev.max(ts)));
            }
        }
    }
    best
}

fn active_job_phase(status: &str) -> &'static str {
    match status {
        "running" | "in_progress" | "claimed" => "active",
        "pending" | "queued" => "queued",
        _ => "active",
    }
}

async fn load_active_worker_jobs(
    routes: &NativeRoutes,
    owner: i64,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut by_task = HashMap::new();
    let mut by_conv = HashMap::new();
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert(
        "task_kinds".to_owned(),
        json!(["conversation-attempt", "conversation-plan"]),
    );
    let Ok(Value::Array(jobs)) = routes.query("worker_job.active.list", payload).await else {
        return (by_task, by_conv);
    };
    for job in jobs {
        let status = job
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("running")
            .to_owned();
        if let Some(tid) = job
            .get("task_id")
            .or_else(|| job.get("taskId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            by_task.insert(tid.to_owned(), status.clone());
        }
        if let Some(cid) = job
            .get("conversation_id")
            .or_else(|| job.get("conversationId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            by_conv.insert(cid.to_owned(), status);
        }
    }
    (by_task, by_conv)
}

async fn load_dispatch_assignment_records(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Vec<Value> {
    use tofu_contracts::project_dispatch::{DispatchDocument, CUTOVER_FORMAT, LEGACY_NAMESPACE};
    use tofu_project::dispatch_repo_ext::seg_key;

    let head = routes
        .query(
            "project.dispatch.get",
            Map::from_iter([
                ("user_id".to_owned(), json!(owner)),
                ("project_path".to_owned(), json!(project)),
                ("collection".to_owned(), json!("head")),
                ("id".to_owned(), json!("root")),
            ]),
        )
        .await
        .ok()
        .unwrap_or(Value::Null);
    let segmented = matches!(
        head["value"]["state"]["phase"].as_str(),
        Some("copied" | "ready")
    );
    let mut records = Vec::new();
    if segmented {
        let index_list = routes
            .query(
                "project.dispatch.list",
                Map::from_iter([
                    ("user_id".to_owned(), json!(owner)),
                    ("project_path".to_owned(), json!(project)),
                    ("collection".to_owned(), json!("indexes")),
                    ("prefix".to_owned(), json!("assignments:order:")),
                    ("reverse".to_owned(), json!(true)),
                    (
                        "limit".to_owned(),
                        json!(PROGRESS_EVIDENCE_ASSIGNMENT_LIMIT),
                    ),
                ]),
            )
            .await
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let ids: Vec<(&str, String)> = index_list
            .iter()
            .filter_map(|entry| {
                let id = entry["value"]["id"].as_str().filter(|s| !s.is_empty())?;
                Some((id, seg_key(id)))
            })
            .collect();
        if !ids.is_empty() {
            let mut batch_payloads = Vec::with_capacity(ids.len() * 2);
            for (id, hashed) in &ids {
                batch_payloads.push(Map::from_iter([
                    ("user_id".to_owned(), json!(owner)),
                    ("project_path".to_owned(), json!(project)),
                    ("collection".to_owned(), json!("assignments")),
                    ("id".to_owned(), json!(id)),
                ]));
                batch_payloads.push(Map::from_iter([
                    ("user_id".to_owned(), json!(owner)),
                    ("project_path".to_owned(), json!(project)),
                    ("collection".to_owned(), json!("assignments")),
                    ("id".to_owned(), json!(hashed)),
                ]));
            }
            let batch_results = routes
                .query_many("project.dispatch.get", batch_payloads)
                .await
                .ok();
            let mut results_iter = batch_results.into_iter().flatten();
            for (id, hashed) in &ids {
                let direct = results_iter.next().unwrap_or(Value::Null);
                let seg = results_iter.next().unwrap_or(Value::Null);
                if let Ok(Some(doc)) = DispatchDocument::resolve_envelopes(id, hashed, direct, seg)
                {
                    records.push(doc.into_record());
                }
            }
        }
    }
    if records.is_empty() {
        let direct_list = routes
            .query(
                "project.dispatch.list",
                Map::from_iter([
                    ("user_id".to_owned(), json!(owner)),
                    ("project_path".to_owned(), json!(project)),
                    ("collection".to_owned(), json!("assignments")),
                    (
                        "limit".to_owned(),
                        json!(PROGRESS_EVIDENCE_ASSIGNMENT_LIMIT),
                    ),
                    ("include_value".to_owned(), json!(true)),
                ]),
            )
            .await
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        for entry in direct_list {
            let val = entry.get("value").unwrap_or(&Value::Null);
            let row = if val.get("record").is_some_and(Value::is_object) {
                val["record"].clone()
            } else {
                val.clone()
            };
            if row.is_object() && row.get("id").and_then(Value::as_str).is_some() {
                records.push(row);
            }
        }
    }
    if records.is_empty() {
        let legacy = routes
            .query(
                "record.get",
                Map::from_iter([
                    ("namespace".to_owned(), json!(LEGACY_NAMESPACE)),
                    (
                        "key".to_owned(),
                        json!(dispatch_project_key(owner, project)),
                    ),
                    ("user_id".to_owned(), json!(owner)),
                ]),
            )
            .await
            .ok()
            .unwrap_or(Value::Null);
        let value = &legacy["value"];
        let snapshot = if value["format"] == CUTOVER_FORMAT {
            &value["original"]
        } else {
            value
        };
        if let Some(arr) = snapshot.get("assignments").and_then(Value::as_array) {
            records.extend(arr.iter().cloned());
        }
    }
    records
}

async fn load_progress_assignments(
    routes: &NativeRoutes,
    owner: i64,
    tenant_val: &Value,
    project: &str,
    binding: &CoordinationBinding,
    active_by_task: &HashMap<String, String>,
    active_by_conv: &HashMap<String, String>,
) -> Vec<ProgressAssignmentRow> {
    use tofu_contracts::project_dispatch::result_revision;
    use tofu_project::dispatch_continuation_delegation::cont_execution_status;
    use tofu_turn_lifecycle::continuation::{owned_assignment, work_evidence_phase};

    let scope = json!({
        "coordinatorId": binding.conversation_id,
        "bindingRevision": binding.revision,
    });
    let mut rows = Vec::new();
    let mut seen_ids = HashSet::new();

    // 1. Canonical project.dispatch records (segmented or legacy).
    let dispatch_records = load_dispatch_assignment_records(routes, owner, project).await;
    // Filter first and batch-fetch all (turn.attempt.get, turn.get) pairs in two
    // pipelined `query_many` calls instead of 2N sequential storage round-trips.
    struct FilteredDispatch {
        idx: usize,
        row: Value,
        aid: String,
        recipient_id: String,
        revoked: bool,
        exec_pair: Option<(String, String)>,
    }
    let mut filtered: Vec<FilteredDispatch> = Vec::new();
    let mut attempt_payloads: Vec<Map<String, Value>> = Vec::new();
    let mut turn_payloads: Vec<Map<String, Value>> = Vec::new();
    for (idx, row) in dispatch_records.into_iter().enumerate() {
        if !owned_assignment(&row, owner, project, &scope, tenant_val) {
            continue;
        }
        let req = &row["request"];
        if req["profile"]["mode"].as_str() == Some("coordinator") {
            continue;
        }
        let Some(aid) = row["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        if !seen_ids.insert(aid.clone()) {
            continue;
        }
        let recipient_id = req["recipientId"].as_str().unwrap_or_default().to_owned();
        let revoked = row["grant"]["revoked"].as_bool().unwrap_or(false);
        let exec_obj = &row["execution"];
        let exec_pair = match (
            exec_obj["attemptId"].as_str().filter(|s| !s.is_empty()),
            exec_obj["turnId"].as_str().filter(|s| !s.is_empty()),
        ) {
            (Some(attempt_id), Some(turn_id)) => {
                attempt_payloads.push(Map::from_iter([
                    ("user_id".to_owned(), json!(owner)),
                    ("attempt_id".to_owned(), json!(attempt_id)),
                    ("include_execution_config".to_owned(), json!(false)),
                ]));
                turn_payloads.push(Map::from_iter([
                    ("user_id".to_owned(), json!(owner)),
                    ("conversation_id".to_owned(), json!(&recipient_id)),
                    ("turn_id".to_owned(), json!(turn_id)),
                    ("include_projection".to_owned(), json!(false)),
                ]));
                Some((attempt_id.to_owned(), turn_id.to_owned()))
            }
            _ => None,
        };
        filtered.push(FilteredDispatch {
            idx,
            row,
            aid,
            recipient_id,
            revoked,
            exec_pair,
        });
    }
    let (attempt_vec, turn_vec) = tokio::join!(
        async {
            if attempt_payloads.is_empty() {
                Vec::new()
            } else {
                routes
                    .query_many("turn.attempt.get", attempt_payloads)
                    .await
                    .unwrap_or_default()
            }
        },
        async {
            if turn_payloads.is_empty() {
                Vec::new()
            } else {
                routes
                    .query_many("turn.get", turn_payloads)
                    .await
                    .unwrap_or_default()
            }
        },
    );
    let mut attempt_results = attempt_vec.into_iter();
    let mut turn_results = turn_vec.into_iter();

    for item in filtered {
        let FilteredDispatch {
            idx,
            row,
            aid,
            recipient_id,
            revoked,
            exec_pair,
        } = item;
        let req = &row["request"];
        let mut last_evidence_at: Option<i64> = None;

        let (phase, live, failure_reason) = if let Some((attempt_id, _turn_id)) = exec_pair {
            let attempt = attempt_results.next().unwrap_or(Value::Null);
            let turn = turn_results.next().unwrap_or(Value::Null);
            let task_id = format!("conversation-attempt:{attempt_id}");
            let live_job = active_by_task
                .get(&task_id)
                .or_else(|| active_by_conv.get(&recipient_id));
            if attempt.is_object() && turn.is_object() {
                last_evidence_at = newest_evidence_ms(&attempt, &turn);
                let mut status = cont_execution_status(&attempt, &turn, "lead_hold");
                if matches!(status.as_str(), "pending" | "queued") {
                    if let Some(live_st) = live_job {
                        if live_st == "running" {
                            status = "running".to_owned();
                        }
                    }
                }
                let view = json!({
                    "revoked": revoked,
                    "grantRevision": row["grant"]["revision"],
                    "review": row["review"],
                    "publication": row["publication"],
                    "delivery": row["delivery"],
                    "canonicalDelivery": row["canonicalDelivery"],
                    "execution": {
                        "status": status,
                        "resultRevision": result_revision(&turn),
                    },
                });
                let base_phase = work_evidence_phase(&view);
                if matches!(base_phase, "active" | "queued") && live_job.is_none() {
                    let err_reason = attempt
                        .pointer("/error/code")
                        .or_else(|| attempt.pointer("/error/kind"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| "no_live_worker".to_owned());
                    ("orphaned".to_owned(), false, Some(err_reason))
                } else {
                    let is_live = live_job.is_some()
                        && matches!(base_phase, "active" | "queued" | "awaiting_delivery");
                    let reason = if base_phase == "ended" {
                        attempt
                            .pointer("/error/code")
                            .or_else(|| attempt.pointer("/error/kind"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    } else {
                        None
                    };
                    (base_phase.to_owned(), is_live, reason)
                }
            } else if revoked {
                ("ended".to_owned(), false, Some("revoked".to_owned()))
            } else if let Some(live_st) = live_job {
                (active_job_phase(live_st).to_owned(), true, None)
            } else {
                (
                    "orphaned".to_owned(),
                    false,
                    Some("no_live_worker".to_owned()),
                )
            }
        } else if revoked {
            ("ended".to_owned(), false, Some("revoked".to_owned()))
        } else if let Some(live_st) = active_by_conv.get(&recipient_id) {
            (active_job_phase(live_st).to_owned(), true, None)
        } else {
            (
                "orphaned".to_owned(),
                false,
                Some("no_live_worker".to_owned()),
            )
        };

        let source_turn_id = req["authorizationSource"]["turnId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&aid)
            .to_owned();
        let request_id = req["delegation"]["policy"]["requestBudgetId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&source_turn_id)
            .to_owned();
        let board_task_keys: Vec<String> = req
            .get("boardTaskKeys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let order_ts = epoch_to_ms(row["grant"].get("createdAt"))
            .unwrap_or_else(|| (PROGRESS_EVIDENCE_ASSIGNMENT_LIMIT as i64) - (idx as i64));

        rows.push(ProgressAssignmentRow {
            assignment_id: aid,
            conversation_id: recipient_id,
            request_id,
            source_turn_id,
            board_task_keys,
            phase,
            live,
            failure_reason,
            last_evidence_at,
            order_ts,
        });
    }

    // 2. Delegated worker assignments from `project.worker.assignment.v1`
    //    (owner-scoped paginated scan covering both `{owner}:*` and legacy unprefixed keys
    //    so active assignments beyond 200 are never dropped).
    let mut worker_records: Vec<Value> = Vec::new();
    let mut after_key: Option<String> = None;
    loop {
        let mut q = Map::from_iter([
            (
                "namespace".to_owned(),
                Value::String(WORKER_ASSIGNMENT_NAMESPACE.to_owned()),
            ),
            ("user_id".to_owned(), Value::from(owner)),
            ("limit".to_owned(), Value::from(200)),
        ]);
        if let Some(ref cursor) = after_key {
            q.insert("after_key".to_owned(), Value::String(cursor.clone()));
        }
        let page = routes
            .query("record.list", q)
            .await
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let page_len = page.len();
        let last_key = page
            .last()
            .and_then(|e| e.get("key").and_then(Value::as_str))
            .map(str::to_owned);
        worker_records.extend(page);
        if page_len < 200 {
            break;
        }
        match last_key {
            Some(k) if after_key.as_deref() != Some(k.as_str()) => after_key = Some(k),
            _ => break,
        }
    }

    for entry in worker_records {
        let Some(val) = entry.get("value").and_then(Value::as_object) else {
            continue;
        };
        let row_proj = val
            .get("project_path")
            .or_else(|| val.get("projectPath"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .unwrap_or_default();
        let parent_conv = val
            .get("parent_conversation_id")
            .or_else(|| val.get("parentConversationId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if row_proj != project && parent_conv != binding.conversation_id {
            continue;
        }
        let Some(aid) = val
            .get("assignment_id")
            .or_else(|| val.get("assignmentId"))
            .and_then(Value::as_str)
            .or_else(|| entry.get("key").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        if !seen_ids.insert(aid.clone()) {
            continue;
        }
        let conv_id = val
            .get("worker_conversation_id")
            .or_else(|| val.get("workerConversationId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let task_id = val
            .get("task_id")
            .or_else(|| val.get("taskId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let stored_reason = val
            .get("error")
            .or_else(|| val.get("settlement_reason"))
            .or_else(|| val.get("failure_reason"))
            .or_else(|| val.get("cancellation_reason"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(200).collect::<String>());
        let (phase, live, failure_reason) = if let Some(live_st) = active_by_task
            .get(task_id)
            .or_else(|| active_by_conv.get(&conv_id))
        {
            (active_job_phase(live_st).to_owned(), true, None)
        } else {
            match val.get("status").and_then(Value::as_str).unwrap_or("") {
                // Deterministic Board <-> Live Worker liveness invariant:
                // if storage says running/pending/waiting_dependencies yet ZERO
                // live worker job exists in `worker_job.active.list`, NEVER
                // masquerade as live `active`/`queued` — project `orphaned`.
                "running" | "active" | "queued" | "pending" => (
                    "orphaned".to_owned(),
                    false,
                    Some(stored_reason.unwrap_or_else(|| "no_live_worker".to_owned())),
                ),
                "waiting_dependencies" => (
                    "orphaned".to_owned(),
                    false,
                    Some(
                        stored_reason
                            .unwrap_or_else(|| "waiting_dependencies_unscheduled".to_owned()),
                    ),
                ),
                "held" | "paused" => ("held".to_owned(), false, stored_reason),
                "completed" | "done" => {
                    let review_status = val
                        .get("review_status")
                        .or_else(|| val.get("reviewStatus"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let accepted = review_status == "accepted"
                        || val.get("accepted").and_then(Value::as_bool) == Some(true)
                        || val
                            .get("review")
                            .and_then(|r| r.get("decision"))
                            .and_then(Value::as_str)
                            == Some("accept");
                    let rejected = review_status == "rejected"
                        || val
                            .get("review")
                            .and_then(|r| r.get("decision"))
                            .and_then(Value::as_str)
                            == Some("reject");
                    let landed = val.get("landed").and_then(Value::as_bool) == Some(true);
                    if accepted {
                        (
                            if landed { "delivered" } else { "ended" }.to_owned(),
                            false,
                            None,
                        )
                    } else if rejected {
                        (
                            "ended".to_owned(),
                            false,
                            Some("review_rejected".to_owned()),
                        )
                    } else {
                        ("awaiting_review".to_owned(), false, None)
                    }
                }
                "failed" | "cancelled" | "aborted" | "revoked" | "rejected" => {
                    ("ended".to_owned(), false, stored_reason)
                }
                _ => ("unknown".to_owned(), false, stored_reason),
            }
        };
        let last_evidence_at = epoch_to_ms(
            val.get("updated_at_ms")
                .or_else(|| val.get("completed_at_ms"))
                .or_else(|| val.get("created_at_ms")),
        );
        let source_turn_id = val
            .get("source_turn_id")
            .or_else(|| val.get("sourceTurnId"))
            .or_else(|| val.get("turn_id"))
            .or_else(|| val.get("turnId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&aid)
            .to_owned();
        let request_id = val
            .get("request_id")
            .or_else(|| val.get("requestId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&source_turn_id)
            .to_owned();
        let board_task_keys = val
            .get("boardTaskKeys")
            .or_else(|| val.get("board_task_keys"))
            .or_else(|| val.get("taskKeys"))
            .or_else(|| val.get("task_keys"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let order_ts = last_evidence_at.unwrap_or(0);

        rows.push(ProgressAssignmentRow {
            assignment_id: aid,
            conversation_id: conv_id,
            request_id,
            source_turn_id,
            board_task_keys,
            phase,
            live,
            failure_reason,
            last_evidence_at,
            order_ts,
        });
    }

    rows.sort_by(|a, b| {
        b.order_ts
            .cmp(&a.order_ts)
            .then_with(|| a.assignment_id.cmp(&b.assignment_id))
    });
    rows
}

async fn load_history_last_assignments(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    binding: &CoordinationBinding,
) -> HashMap<String, String> {
    let prefix =
        task_history_scope_prefix(owner, project, &binding.conversation_id, binding.revision);
    let mut map = HashMap::new();
    let Ok(Value::Array(rows)) = routes
        .query(
            "record.list",
            Map::from_iter([
                (
                    "namespace".to_owned(),
                    Value::String(PROGRESS_HISTORY_NAMESPACE.to_owned()),
                ),
                ("prefix".to_owned(), Value::String(prefix.clone())),
                ("user_id".to_owned(), Value::from(owner)),
                ("limit".to_owned(), Value::from(1000)),
            ]),
        )
        .await
    else {
        return map;
    };
    for row in rows {
        let rkey = row.get("key").and_then(Value::as_str).unwrap_or("");
        let short_key = rkey.strip_prefix(&prefix).unwrap_or(rkey);
        if let Some(aid) = row
            .get("value")
            .and_then(|v| v.get("lastAssignmentId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            map.insert(short_key.to_owned(), aid.to_owned());
        }
    }
    map
}

pub(super) async fn handle_coordination_progress(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    use tofu_turn_lifecycle::continuation::{
        phase_for_unlinked_with_questions, progress_stalled_and_unverified,
        progress_wait_key_buckets, unknown_work_evidence,
    };
    use tofu_turn_lifecycle::mailbox_progress_ops::finalize_progress_read_state;
    use tofu_turn_lifecycle::progress::{classify_pending_wait_kind, summarize_wait_diagnostics};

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
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    let state = match read_progress_current(routes, owner, &project).await {
        Ok(s) => s,
        Err(err) => return Some(project_error_response(method, path, request_id, err)),
    };
    let mut data = Map::new();
    data.insert("projectPath".to_owned(), Value::String(project.clone()));
    data.insert(
        "conversationId".to_owned(),
        Value::String(state.binding.conversation_id.clone()),
    );
    data.insert(
        "bindingRevision".to_owned(),
        Value::from(state.binding.revision),
    );
    let head = state.head.as_ref();
    let board = head
        .and_then(|h| h.get("board"))
        .cloned()
        .unwrap_or(Value::Null);
    data.insert("board".to_owned(), board.clone());
    for key in ["commitments", "taskKeys", "translation"] {
        if let Some(value) = head.and_then(|h| h.get(key)) {
            data.insert(key.to_owned(), value.clone());
        }
    }

    let Some(head_map) = head.filter(|_| board.is_object()) else {
        data.insert("workEvidence".to_owned(), unknown_work_evidence());
        let data = Value::Object(data);
        return Some(v4_conditional_read_response(
            method, headers, &data, request_id,
        ));
    };

    let tasks = board
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let task_keys: Vec<String> = match head_map
        .get("taskKeys")
        .and_then(Value::as_array)
        .filter(|arr| arr.len() == tasks.len())
    {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        None => tofu_turn_lifecycle::task_history::plan_transition_in_memory(
            &Value::Null,
            &[],
            &board,
            &Map::new(),
            false,
        ),
    };
    if !data.contains_key("taskKeys") && task_keys.len() == tasks.len() {
        data.insert(
            "taskKeys".to_owned(),
            Value::Array(task_keys.iter().cloned().map(Value::String).collect()),
        );
    }

    let evidence_allowed = principal.is_some_and(|p| p.has_scope("chat"));
    let tenant_val = principal
        .and_then(|p| p.tenant_id.as_deref())
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    let ((active_by_task, active_by_conv), (open_questions, active_question_ids), history_links) = tokio::join!(
        async {
            if evidence_allowed {
                load_active_worker_jobs(routes, owner).await
            } else {
                (HashMap::new(), HashMap::new())
            }
        },
        load_coordinator_open_questions(routes, owner, &state.binding.conversation_id),
        load_history_last_assignments(routes, owner, &project, &state.binding),
    );
    let assignments = if evidence_allowed {
        load_progress_assignments(
            routes,
            owner,
            &tenant_val,
            &project,
            &state.binding,
            &active_by_task,
            &active_by_conv,
        )
        .await
    } else {
        Vec::new()
    };

    let board_key_set: HashSet<&str> = task_keys.iter().map(String::as_str).collect();
    let assignment_by_id: HashMap<&str, &ProgressAssignmentRow> = assignments
        .iter()
        .map(|a| (a.assignment_id.as_str(), a))
        .collect();

    // Map each task key -> newest assignment that explicitly listed it in boardTaskKeys.
    let mut board_key_link: HashMap<&str, &ProgressAssignmentRow> = HashMap::new();
    for assignment in &assignments {
        for key in &assignment.board_task_keys {
            if board_key_set.contains(key.as_str()) {
                board_key_link.entry(key.as_str()).or_insert(assignment);
            }
        }
    }

    // Also map assignment_id -> task keys linked via active_dispatch blockers.
    let mut blocker_keys_by_assignment: HashMap<&str, Vec<String>> = HashMap::new();
    for (task, tkey) in tasks.iter().zip(task_keys.iter()) {
        if task["blocker"]["kind"].as_str() == Some("active_dispatch") {
            if let Some(aid) = task["blocker"]["assignmentId"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                blocker_keys_by_assignment
                    .entry(aid)
                    .or_default()
                    .push(tkey.clone());
            }
        }
    }

    // Build workEvidence grouped by (request_id, source_turn_id), newest request first.
    let work_evidence = if evidence_allowed && !assignments.is_empty() {
        let mut group_order: Vec<(String, String)> = Vec::new();
        let mut groups: HashMap<String, Vec<Value>> = HashMap::new();
        for assignment in &assignments {
            let mut matched_keys: Vec<String> = Vec::new();
            let mut seen_k = HashSet::new();
            for k in &assignment.board_task_keys {
                if board_key_set.contains(k.as_str()) && seen_k.insert(k.clone()) {
                    matched_keys.push(k.clone());
                }
            }
            if let Some(bk) = blocker_keys_by_assignment.get(assignment.assignment_id.as_str()) {
                for k in bk {
                    if seen_k.insert(k.clone()) {
                        matched_keys.push(k.clone());
                    }
                }
            }
            if !groups.contains_key(&assignment.request_id) {
                group_order.push((
                    assignment.request_id.clone(),
                    assignment.source_turn_id.clone(),
                ));
            }
            groups
                .entry(assignment.request_id.clone())
                .or_default()
                .push(json!({
                    "assignmentId": assignment.assignment_id,
                    "conversationId": assignment.conversation_id,
                    "taskKeys": matched_keys,
                    "phase": assignment.phase,
                }));
        }
        let (latest_req, latest_turn) = group_order.remove(0);
        let latest_rows = groups.remove(&latest_req).unwrap_or_default();
        let mut work = Map::from_iter([
            ("scope".to_owned(), json!("latest_request")),
            ("coverage".to_owned(), json!("unknown")),
            ("requestId".to_owned(), json!(latest_req)),
            ("sourceTurnId".to_owned(), json!(latest_turn)),
            ("rows".to_owned(), Value::Array(latest_rows)),
        ]);
        if !group_order.is_empty() {
            let additional: Vec<Value> = group_order
                .into_iter()
                .map(|(req_id, src_turn)| {
                    json!({
                        "requestId": req_id,
                        "sourceTurnId": src_turn,
                        "rows": groups.remove(&req_id).unwrap_or_default(),
                    })
                })
                .collect();
            work.insert("additionalRequests".to_owned(), Value::Array(additional));
        }
        Value::Object(work)
    } else {
        unknown_work_evidence()
    };

    let live_assignment_ids: HashSet<String> = assignments
        .iter()
        .filter(|a| a.live)
        .map(|a| a.assignment_id.clone())
        .collect();
    let dependency_phases: HashMap<String, String> = assignments
        .iter()
        .map(|a| (a.assignment_id.clone(), a.phase.clone()))
        .collect();

    // Build progressEvidence rows in board order.
    let mut projected_rows = Vec::with_capacity(tasks.len());
    for (task, tkey) in tasks.iter().zip(task_keys.iter()) {
        let status = task
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending");
        let is_open = matches!(status, "pending" | "in_progress");
        let blocker_kind = task
            .get("blocker")
            .and_then(|b| b.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("");

        let linked: Option<(&str, &'static str)> =
            if let Some(a) = board_key_link.get(tkey.as_str()) {
                Some((a.assignment_id.as_str(), "board_key"))
            } else if blocker_kind == "active_dispatch" {
                task["blocker"]["assignmentId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|aid| (aid, "active_dispatch"))
            } else if let Some(aid) = history_links.get(tkey) {
                Some((aid.as_str(), "history"))
            } else {
                None
            };

        let mut row = Map::new();
        row.insert("taskKey".to_owned(), Value::String(tkey.clone()));
        row.insert("status".to_owned(), Value::String(status.to_owned()));
        let resolved_phase: String;
        if let Some((aid, source)) = linked {
            row.insert("assignmentId".to_owned(), Value::String(aid.to_owned()));
            row.insert("source".to_owned(), Value::String(source.to_owned()));
            let resolved = if evidence_allowed {
                assignment_by_id.get(aid).copied()
            } else {
                None
            };
            let (phase, is_live, failure_reason) = if !is_open {
                let p = match status {
                    "completed" => "completed",
                    "cancelled" => "cancelled",
                    _ => "unknown",
                };
                (p, false, None)
            } else if let Some(a) = resolved {
                (a.phase.as_str(), a.live, a.failure_reason.as_deref())
            } else if evidence_allowed && is_open && source == "active_dispatch" {
                ("orphaned", false, Some("assignment_not_found"))
            } else if status == "pending"
                && source == "history"
                && blocker_kind != "active_dispatch"
            {
                // A pending row whose blocker is a typed wait/decision/action (not
                // active_dispatch) should classify its current wait phase instead of
                // masking it as `unknown` from an older historical assignment.
                let unlinked = phase_for_unlinked_with_questions(task, Some(&active_question_ids));
                let reason =
                    (unlinked == "dangling_decision").then_some("question_not_found_or_resolved");
                (unlinked, false, reason)
            } else {
                ("unknown", false, None)
            };
            resolved_phase = phase.to_owned();
            row.insert("phase".to_owned(), Value::String(resolved_phase.clone()));
            row.insert("live".to_owned(), Value::Bool(is_live));
            if let Some(reason) = failure_reason.filter(|s| !s.is_empty()) {
                row.insert("failureReason".to_owned(), Value::String(reason.to_owned()));
            }
            if let Some(a) = resolved {
                if !a.conversation_id.is_empty() {
                    row.insert(
                        "conversationId".to_owned(),
                        Value::String(a.conversation_id.clone()),
                    );
                }
                if let Some(ts) = a.last_evidence_at.filter(|&v| v >= 0) {
                    row.insert("lastEvidenceAt".to_owned(), Value::from(ts));
                }
            }
        } else {
            let phase = phase_for_unlinked_with_questions(task, Some(&active_question_ids));
            resolved_phase = phase.to_owned();
            row.insert("phase".to_owned(), Value::String(resolved_phase.clone()));
            row.insert("live".to_owned(), Value::Bool(false));
            if phase == "dangling_decision" {
                row.insert(
                    "failureReason".to_owned(),
                    Value::String("question_not_found_or_resolved".to_owned()),
                );
            }
        }

        if status == "pending" {
            let wait_kind = classify_pending_wait_kind(
                task,
                Some(&active_question_ids),
                if evidence_allowed {
                    Some(&live_assignment_ids)
                } else {
                    None
                },
                if evidence_allowed {
                    Some(&dependency_phases)
                } else {
                    None
                },
                Some(resolved_phase.as_str()),
            );
            row.insert(
                "waitKind".to_owned(),
                Value::String(wait_kind.as_str().to_owned()),
            );
            if blocker_kind == "needs_owner_decision" {
                if let Some(qid) = task
                    .get("blocker")
                    .and_then(|b| b.get("questionId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    row.insert("questionId".to_owned(), Value::String(qid.to_owned()));
                }
            }
        } else if status == "in_progress" && resolved_phase == "orphaned" {
            row.insert(
                "waitKind".to_owned(),
                Value::String("orphaned_dispatch".to_owned()),
            );
        }
        projected_rows.push(Value::Object(row));
    }

    let finalized = finalize_progress_read_state(&json!({
        "head": Value::Object(head_map.clone()),
        "task_keys": task_keys,
        "stable": true,
        "evidence_allowed": evidence_allowed,
        "latest_valid": true,
        "older_valid": true,
        "progress_valid": true,
        "has_witness": false,
        "work_evidence": work_evidence,
        "projected_rows": projected_rows,
    }));

    let live_worker_count: usize = assignments
        .iter()
        .filter(|a| a.live)
        .map(|a| {
            if !a.conversation_id.is_empty() {
                a.conversation_id.as_str()
            } else {
                a.assignment_id.as_str()
            }
        })
        .collect::<HashSet<_>>()
        .len();
    data.insert("liveWorkerCount".to_owned(), Value::from(live_worker_count));
    data.insert("workEvidence".to_owned(), finalized["workEvidence"].clone());
    if let Some(rows) = finalized.get("projected_rows").and_then(Value::as_array) {
        data.insert("progressEvidence".to_owned(), Value::Array(rows.clone()));
        let (stalled, unverified) = progress_stalled_and_unverified(rows);
        let orphaned = tofu_turn_lifecycle::continuation::progress_orphaned(rows);
        let (dangling_decisions, recheckable_waits, terminal_limits) =
            progress_wait_key_buckets(rows);
        let wait_diag = summarize_wait_diagnostics(
            &tasks,
            Some(rows),
            Some(&active_question_ids),
            if evidence_allowed {
                Some(&live_assignment_ids)
            } else {
                None
            },
            if evidence_allowed {
                Some(&dependency_phases)
            } else {
                None
            },
        );
        data.insert(
            "stalledTaskKeys".to_owned(),
            Value::Array(stalled.into_iter().map(Value::String).collect()),
        );
        data.insert(
            "orphanedTaskKeys".to_owned(),
            Value::Array(orphaned.into_iter().map(Value::String).collect()),
        );
        data.insert(
            "danglingDecisionTaskKeys".to_owned(),
            Value::Array(dangling_decisions.into_iter().map(Value::String).collect()),
        );
        data.insert(
            "recheckableWaitTaskKeys".to_owned(),
            Value::Array(recheckable_waits.into_iter().map(Value::String).collect()),
        );
        data.insert(
            "terminalLimitTaskKeys".to_owned(),
            Value::Array(terminal_limits.into_iter().map(Value::String).collect()),
        );
        data.insert("waitDiagnostics".to_owned(), wait_diag.to_json());
        data.insert(
            "unverifiedTaskKeys".to_owned(),
            Value::Array(unverified.into_iter().map(Value::String).collect()),
        );
    }
    data.insert("openQuestions".to_owned(), Value::Array(open_questions));
    if let Some(idle) = finalized.get("idleTaskKeys").and_then(Value::as_array) {
        data.insert("idleTaskKeys".to_owned(), Value::Array(idle.clone()));
    }

    let data = Value::Object(data);
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

pub(super) async fn handle_coordination_deliverables(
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
    let conv_id = query_param(query, "conversationId").unwrap_or_default();
    if conv_id.is_empty() || conv_id.chars().count() > 256 {
        return Some(v4_bad_request(
            method,
            "conversationId is required",
            path,
            request_id,
        ));
    }
    let task_opt = query_param(query, "task").filter(|s| !s.is_empty());
    let cursor_opt = query_param(query, "cursor").filter(|s| !s.is_empty());
    let after = match tofu_turn_lifecycle::deliverables::validate_deliverables_query(
        &json!(task_opt),
        &json!(cursor_opt),
    ) {
        Ok(after) => after,
        Err(error) => return Some(v4_bad_request(method, &error.message, path, request_id)),
    };
    let proj_path = decode_proxy_path_arg(query, "path");

    let mut cg = Map::new();
    cg.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    cg.insert("user_id".to_owned(), Value::from(owner));
    cg.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", cg).await {
        Ok(Value::Object(_)) => {}
        Ok(_) => return Some(v4_forbidden(method, "forbidden", path, request_id)),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_forbidden" | "database_not_found"
            ) =>
        {
            return Some(v4_forbidden(method, "forbidden", path, request_id));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let data = match lead_deliverables::read(
        routes,
        owner,
        &conv_id,
        &proj_path,
        task_opt.as_deref(),
        after,
    )
    .await
    {
        Ok(data) => data,
        Err(error) => return Some(project_error_response(method, path, request_id, error)),
    };
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

pub(super) fn parse_continuity_query(
    query: Option<&str>,
    allowed_keys: &[&str],
    required_keys: &[&str],
) -> Result<HashMap<String, String>, String> {
    let pairs = parse_query_pairs(query);
    let mut map: HashMap<String, String> = HashMap::new();
    for (k, v) in pairs {
        if !allowed_keys.contains(&k.as_str()) || map.contains_key(&k) {
            return Err(format!(
                "Unexpected or repeated project continuity query field: {k}"
            ));
        }
        let val = if k == "path" {
            decode_proxy_path_arg(query, "path")
        } else {
            v
        };
        map.insert(k, val);
    }
    for &req in required_keys {
        match map.get(req) {
            Some(v) if !v.is_empty() => {}
            _ => return Err(format!("{req} is required")),
        }
    }
    if let Some(p) = map.get("path") {
        if p.chars().count() > 4096 {
            return Err("path exceeds maximum length".to_owned());
        }
    }
    for (k, v) in &map {
        if k != "path" && (v.is_empty() || v.chars().count() > 256) {
            return Err(format!("Invalid {k}"));
        }
    }
    Ok(map)
}

pub(super) fn dispatch_project_key(owner: i64, project: &str) -> String {
    format!("{owner}:{}", sha256_hex(project.as_bytes()))
}

pub(super) async fn handle_coordination_assignments(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(_) => {}
        Err(resp) => return Some(*resp),
    };
    let query = match parse_continuity_query(
        query,
        &["path", "commandId", "assignmentId", "cursor"],
        &["path"],
    ) {
        Ok(query) => query,
        Err(error) => return Some(v4_bad_request(method, &error, path, request_id)),
    };
    if query.len() > 2 {
        return Some(v4_bad_request(
            method,
            "Invalid project dispatch query parameters",
            path,
            request_id,
        ));
    }
    let auth = match require_principal(principal, method, path, request_id) {
        Ok(auth) => auth,
        Err(resp) => return Some(resp),
    };
    Some(
        super::super::project_workspace::read_assignment_history(
            routes, method, path, headers, auth, &query, request_id,
        )
        .await,
    )
}

pub(super) async fn handle_coordination_scope_changes(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return Some(*resp),
    };
    let q = match parse_continuity_query(query, &["path", "commandId"], &["path"]) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let project = normalize_project_path(q.get("path").map(String::as_str).unwrap_or(""));
    if project.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }

    let tenant = principal.and_then(|auth| auth.tenant_id.as_deref());
    match scope_change_history::read(
        routes,
        owner,
        tenant,
        &project,
        q.get("commandId").map(String::as_str),
    )
    .await
    {
        Ok(data) => Some(v4_conditional_read_response(
            method, headers, &data, request_id,
        )),
        Err(error) => Some(project_error_response(method, path, request_id, error)),
    }
}

pub(super) async fn responsibility_record(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<Value, RouteStorageError> {
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("namespace".into(), json!(RESPONSIBILITIES_NAMESPACE)),
        ("key".into(), json!(dispatch_project_key(owner, project))),
    ]);
    let row = routes.query("record.get", payload).await?;
    if !row.is_null() {
        tofu_project::dispatch_repo_ext::resp_check_project_record(&row["value"], owner, project)
            .map_err(|error| {
            RouteStorageError::new("database_integrity", error.to_string(), false, None, None)
        })?;
    }
    Ok(row)
}

pub(super) async fn handle_coordination_responsibilities(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let q = match parse_continuity_query(query, &["path"], &["path"]) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let project = normalize_project_path(q.get("path").map(String::as_str).unwrap_or(""));
    if project.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }
    let tenant = tenant_id_str(principal);

    let raw = match responsibility_record(routes, owner, &project).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let list: Vec<Value> = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(|v| v.get("responsibilities"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("view"))
                .filter(|view| view.get("tenant").and_then(Value::as_str).unwrap_or("") == tenant)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    v4_conditional_read_response(
        method,
        headers,
        &json!({"responsibilities": list}),
        request_id,
    )
}

pub(super) async fn handle_coordination_responsibilities_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let q = match parse_continuity_query(
        query,
        &["path", "responsibilityId"],
        &["path", "responsibilityId"],
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let project = normalize_project_path(q.get("path").map(String::as_str).unwrap_or(""));
    if project.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }
    let resp_id = q.get("responsibilityId").map(String::as_str).unwrap_or("");
    if resp_id.is_empty() {
        return v4_bad_request(method, "responsibilityId is required", path, request_id);
    }
    let tenant = tenant_id_str(principal);

    let raw = match responsibility_record(routes, owner, &project).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let found = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(|v| v.get("responsibilities"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(|item| item.get("view"))
                .find(|view| view.get("responsibilityId").and_then(Value::as_str) == Some(resp_id))
                .cloned()
        });
    let Some(view) = found else {
        return v4_bad_request(
            method,
            "Responsibility not found in owned project",
            path,
            request_id,
        );
    };
    if view.get("tenant").and_then(Value::as_str).unwrap_or("") != tenant {
        return v4_forbidden(method, "forbidden", path, request_id);
    }
    v4_conditional_read_response(method, headers, &view, request_id)
}

pub(super) async fn handle_coordination_batches(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match require_scope_owner(method, path, principal, "chat", request_id) {
        Ok(_) => {}
        Err(resp) => return Some(*resp),
    }
    let fields = ["path", "commandId"];
    let query = match parse_continuity_query(query, &fields, &fields) {
        Ok(query) => query,
        Err(error) => return Some(v4_bad_request(method, &error, path, request_id)),
    };
    let auth = match require_principal(principal, method, path, request_id) {
        Ok(auth) => auth,
        Err(resp) => return Some(resp),
    };
    Some(
        super::super::project_workspace::read_batch_receipt(
            routes, method, path, headers, auth, &query, request_id,
        )
        .await,
    )
}
