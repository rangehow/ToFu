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

#[allow(clippy::too_many_arguments)]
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
            "projectPath",
            "_coordinatorSource",
            "archived",
            "readOnly",
            "folderId"
        ]),
    );

    let page_raw = match routes.query("conversation.list", list_p).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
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
    let mut wq = Map::new();
    wq.insert("user_id".to_owned(), Value::from(owner));
    wq.insert("task_kinds".to_owned(), json!(["conversation-attempt"]));
    if let Ok(Value::Array(jobs)) = routes.query("worker_job.active.list", wq).await {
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
            .and_then(|s| s.get("projectPath"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if archived || read_only || normalize_project_path(row_proj) != project {
            continue;
        }
        let id = meta.get("id").and_then(Value::as_str).unwrap_or("");
        // A matching project row without a recorded coordinator is not a
        // member of any coordinator group. Never fall through to a missing
        // proxy for it: the Rust-only server answered the router/watchdog
        // paths HTTP 404 and the office retried the stream forever
        // (2026-12-04). The lead's own pinned entry is not in this page.
        let Some(source) = settings
            .and_then(|s| s.get("_coordinatorSource"))
            .filter(|v| py_val_truthy(Some(v)))
        else {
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
    let head = read_progress_head(
        routes,
        owner,
        project,
        &binding.conversation_id,
        binding.revision,
    )
    .await?;
    Ok(ProgressCurrentState { binding, head })
}

pub(in crate::routes) async fn coordinator_progress_summary(
    routes: &NativeRoutes,
    owner: i64,
    binding: &super::super::router::CoordinationBinding,
) -> Result<Option<Map<String, Value>>, ProjectRouteError> {
    use tofu_channels_router::router::owner_ops::dispatch_projects_misc;

    let Some(head) = read_progress_head(
        routes,
        owner,
        &binding.project_path,
        &binding.conversation_id,
        binding.revision,
    )
    .await?
    else {
        return Ok(None);
    };
    let progress = dispatch_projects_misc(
        "projects.proactive_view",
        &json!({
            "head":head,"now_ms":now_millis(),
        }),
    )
    .map_err(|_| integrity_err("Invalid Coordinator progress summary"))?;
    let mut wire = dispatch_projects_misc(
        "projects.wire",
        &json!({
            "page":{"projects":[progress["view"]]},
        }),
    )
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

pub(in crate::routes) async fn read_progress_head(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    conversation: &str,
    revision: i64,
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
    let head = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(Value::as_object)
        .filter(|val| {
            val.get("scope")
                .and_then(Value::as_object)
                .is_some_and(|s| {
                    s.get("owner").and_then(is_strict_int) == Some(owner)
                        && s.get("projectPath").and_then(Value::as_str) == Some(project)
                        && s.get("coordinatorId").and_then(Value::as_str) == Some(conversation)
                        && s.get("bindingRevision").and_then(is_strict_int) == Some(revision)
                })
        })
        .cloned();
    Ok(head)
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

#[allow(clippy::too_many_arguments)]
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

    for entry in links {
        let turn_id = entry
            .as_object()
            .and_then(|o| o.get("turnId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(turn_id) = turn_id else {
            return v4_bad_request(method, "each link needs a turnId", path, request_id);
        };
        let mut tq = Map::new();
        tq.insert(
            "conversation_id".to_owned(),
            Value::String(coord_id.clone()),
        );
        tq.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
        tq.insert("user_id".to_owned(), Value::from(owner));
        tq.insert("include_projection".to_owned(), Value::Bool(false));
        let is_report = match routes.query("turn.get", tq).await {
            Ok(turn) => coordinator_report::is_report_turn(&turn),
            Err(err) if err.code == "database_not_found" => false,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if !is_report {
            unlinked.push(json!({"turnId": turn_id, "reason": "not a report of this lead"}));
            continue;
        }
        let titles: Vec<String> = match entry.as_object().and_then(|o| o.get("tasks")) {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        let (tasks, missing) = resolve_report_tasks_pure(&known_tasks, &titles);
        for task in &tasks {
            let tkey = task.get("key").and_then(Value::as_str).unwrap_or("");
            let ttitle = task.get("title").and_then(Value::as_str).unwrap_or("");
            let full_key = format!("{prefix}{turn_id}:{tkey}");
            let mut get_p = Map::new();
            get_p.insert(
                "namespace".to_owned(),
                Value::String(coordinator_report::link_namespace().to_owned()),
            );
            get_p.insert("key".to_owned(), Value::String(full_key.clone()));
            get_p.insert("user_id".to_owned(), Value::from(owner));
            let exists = match routes.query("record.get", get_p).await {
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
                put_p.insert("key".to_owned(), Value::String(full_key));
                put_p.insert("user_id".to_owned(), Value::from(owner));
                put_p.insert(
                    "value".to_owned(),
                    json!({
                        "owner": owner,
                        "projectPath": project,
                        "coordinatorId": coord_id,
                        "reportTurnId": turn_id,
                        "task": {"key": tkey, "title": ttitle},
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_coordination_progress(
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
    let state = match read_progress_current(routes, owner, &project).await {
        Ok(s) => s,
        Err(err) => return Some(project_error_response(method, path, request_id, err)),
    };
    let mut data = Map::new();
    data.insert("projectPath".to_owned(), Value::String(project));
    data.insert(
        "conversationId".to_owned(),
        Value::String(state.binding.conversation_id.clone()),
    );
    data.insert(
        "bindingRevision".to_owned(),
        Value::from(state.binding.revision),
    );
    // The head already carries the validated board and its display metadata;
    // `data.board` is the board itself, with commitments/taskKeys/translation
    // beside it, matching the Python route. `workEvidence` stays explicit so
    // the office can distinguish unknown evidence from an absent field.
    let head = state.head.as_ref();
    data.insert(
        "board".to_owned(),
        head.and_then(|h| h.get("board"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    for key in ["commitments", "taskKeys", "translation"] {
        if let Some(value) = head.and_then(|h| h.get(key)) {
            data.insert(key.to_owned(), value.clone());
        }
    }
    data.insert(
        "workEvidence".to_owned(),
        json!({
            "scope": "latest_request",
            "coverage": "unknown",
            "requestId": Value::Null,
            "sourceTurnId": Value::Null,
            "rows": [],
        }),
    );
    let data = Value::Object(data);
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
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

#[allow(clippy::too_many_arguments)]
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

#[allow(clippy::too_many_arguments)]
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
    let project = normalize_project_path(&q["path"]);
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
    let project = normalize_project_path(&q["path"]);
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
    let project = normalize_project_path(&q["path"]);
    if project.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
    }
    let resp_id = &q["responsibilityId"];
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
                .find(|view| {
                    view.get("responsibilityId").and_then(Value::as_str) == Some(resp_id.as_str())
                })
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

#[allow(clippy::too_many_arguments)]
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
