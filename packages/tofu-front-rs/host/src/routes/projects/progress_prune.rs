//! Owner-facing 1-click Coordinator task-board hygiene & prune route:
//! `POST /api/v4/project/coordination/progress/prune`.
//!
//! Enforces explicit `owner_id` + default-deny scope authz (`conversations`),
//! verifies Worker liveness against canonical `worker_job.active.list`,
//! `project.worker.assignment.v1`, and `project.dispatch` (never dropping or
//! cancelling genuinely live running workers), writes durable task history into
//! `PROGRESS_HISTORY_NAMESPACE`, commits the pruned head atomically via CAS
//! `record.put`, and notifies `PushHub` (`coordinator_progress`).

use super::*;
use crate::routes::sorted_json_sha256_hex;
use tofu_contracts::project_dispatch::{DispatchDocument, CUTOVER_FORMAT, LEGACY_NAMESPACE};
use tofu_project::dispatch_repo_ext::seg_key;
use tofu_turn_lifecycle::commitments::merge_commitments;
use tofu_turn_lifecycle::progress::{
    build_translation, stored_translations, task_completion_evidence_valid, task_is_limit,
};
use tofu_turn_lifecycle::task_history::{
    apply_board, is_indexed, plan_transition_in_memory, progress_head_key as canonical_head_key,
    scope_prefix,
};

use tofu_contracts::worker_assignment::NAMESPACE as WORKER_ASSIGNMENT_NAMESPACE;
/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn progress_prune_put_command_id(
    owner: i64,
    kind: &str,
    request_id: &str,
    attempt: usize,
    short_key: Option<&str>,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = match short_key {
        Some(key) => format!("{kind}:{request_id}:{attempt}:{key}:{}", &digest[..16]),
        None => format!("{kind}:{request_id}:{attempt}:{}", &digest[..16]),
    };
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        let req_digest = sha256_hex(request_id.as_bytes());
        format!("{kind}:{owner}:{attempt}:{req_digest}:{digest}")
    };
    (payload_out, cmd_id)
}

#[derive(Debug)]
struct PruneRequest {
    project: String,
    prune_completed: bool,
    prune_cancelled: bool,
    prune_limits: bool,
    prune_orphaned_dispatches: bool,
    cancel_stale_in_progress: bool,
    remove_titles: Vec<String>,
    summary: Option<String>,
}

fn parse_optional_bool(obj: &Map<String, Value>, field: &str) -> Result<bool, String> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{field} must be a boolean")),
    }
}

fn parse_prune_request(obj: &Map<String, Value>) -> Result<PruneRequest, String> {
    const ALLOWED: [&str; 8] = [
        "path",
        "prune_completed",
        "prune_cancelled",
        "prune_limits",
        "prune_orphaned_dispatches",
        "cancel_stale_in_progress",
        "remove_titles",
        "summary",
    ];
    for key in obj.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(format!("Unexpected field: {key}"));
        }
    }
    let raw_path = obj
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "path is required".to_owned())?;
    if raw_path.chars().count() > 4096 {
        return Err("path must contain 1–4096 characters".to_owned());
    }
    let project = normalize_project_path(raw_path);
    if project.is_empty() {
        return Err("path is required".to_owned());
    }
    let prune_completed = parse_optional_bool(obj, "prune_completed")?;
    let prune_cancelled = parse_optional_bool(obj, "prune_cancelled")?;
    let prune_limits = parse_optional_bool(obj, "prune_limits")?;
    let prune_orphaned_dispatches = parse_optional_bool(obj, "prune_orphaned_dispatches")?;
    let cancel_stale_in_progress = parse_optional_bool(obj, "cancel_stale_in_progress")?;

    let mut remove_titles = Vec::new();
    if let Some(raw_titles) = obj.get("remove_titles") {
        let Some(arr) = raw_titles.as_array() else {
            return Err("remove_titles must be an array of strings".to_owned());
        };
        for item in arr {
            let Some(title) = item.as_str() else {
                return Err("remove_titles entries must be strings".to_owned());
            };
            let trimmed = title.trim();
            if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
                return Err(
                    "remove_titles entries must be non-empty single-line strings".to_owned(),
                );
            }
            remove_titles.push(trimmed.to_owned());
        }
    }

    let summary = match obj.get("summary") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.contains(['\r', '\n']) || trimmed.chars().count() > 240
            {
                return Err(
                    "summary must be a non-empty single-line string (<=240 chars)".to_owned(),
                );
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err("summary must be a string".to_owned()),
    };

    if !prune_completed
        && !prune_cancelled
        && !prune_limits
        && !prune_orphaned_dispatches
        && !cancel_stale_in_progress
        && remove_titles.is_empty()
    {
        return Err(
            "Specify at least one prune option (prune_completed, prune_cancelled, prune_limits, prune_orphaned_dispatches, cancel_stale_in_progress) or non-empty remove_titles"
                .to_owned(),
        );
    }

    Ok(PruneRequest {
        project,
        prune_completed,
        prune_cancelled,
        prune_limits,
        prune_orphaned_dispatches,
        cancel_stale_in_progress,
        remove_titles,
        summary,
    })
}

pub(super) struct LiveAssignmentSnapshot {
    /// Assignment IDs backed by a genuinely live Worker job right now.
    pub(super) live_assignment_ids: HashSet<String>,
    /// Assignment IDs verified as non-live (terminal or missing live Worker job).
    pub(super) orphaned_or_terminal_ids: HashSet<String>,
    /// Task keys explicitly linked via `boardTaskKeys` to a live assignment.
    pub(super) live_task_keys: HashSet<String>,
    /// Task keys explicitly linked via `boardTaskKeys` to an orphaned assignment.
    pub(super) orphaned_task_keys: HashSet<String>,
    /// Active conversation IDs currently executing a live job (including coordinators).
    pub(super) active_conversation_ids: HashSet<String>,
}

pub(crate) async fn load_live_assignment_ids_for_project(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    coordinator_id: &str,
) -> Result<HashSet<String>, RouteStorageError> {
    let binding = CoordinationBinding {
        project_path: project.to_owned(),
        conversation_id: coordinator_id.to_owned(),
        revision: 0,
        availability: "available",
    };
    let snap = load_live_assignment_snapshot(routes, owner, project, &binding).await?;
    Ok(snap.live_assignment_ids)
}

pub(super) async fn load_live_assignment_snapshot(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    binding: &CoordinationBinding,
) -> Result<LiveAssignmentSnapshot, RouteStorageError> {
    // Fail closed if live worker jobs cannot be queried: never falsely classify a
    // genuinely live Worker as orphaned on a transient storage failure.
    let active_jobs_val = routes
        .query(
            "worker_job.active.list",
            Map::from_iter([
                ("user_id".to_owned(), Value::from(owner)),
                (
                    "task_kinds".to_owned(),
                    json!(["conversation-attempt", "conversation-plan"]),
                ),
            ]),
        )
        .await?;
    let mut active_by_task = HashSet::new();
    let mut active_by_conv = HashSet::new();
    let jobs: &[Value] = match &active_jobs_val {
        Value::Array(items) => items.as_slice(),
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("jobs"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        _ => &[],
    };
    for job in jobs {
        if let Some(uid) = job.get("user_id").and_then(Value::as_i64) {
            if uid != owner {
                continue;
            }
        }
        if let Some(tid) = job
            .get("task_id")
            .or_else(|| job.get("taskId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            active_by_task.insert(tid.to_owned());
        }
        if let Some(cid) = job
            .get("conversation_id")
            .or_else(|| job.get("conversationId"))
            .or_else(|| job.get("convId"))
            .or_else(|| job.pointer("/payload/conversationId"))
            .or_else(|| job.pointer("/payload/conversation_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            active_by_conv.insert(cid.to_owned());
        }
    }

    let mut live_assignment_ids = HashSet::new();
    let mut orphaned_or_terminal_ids = HashSet::new();
    let mut live_task_keys = HashSet::new();
    let mut orphaned_task_keys = HashSet::new();
    let mut waiting_deps_rows: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();

    // 1. Paginated scan of canonical `project.worker.assignment.v1`.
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
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default();
        let page_len = page.len();
        let last_key = page
            .last()
            .and_then(|e| e.get("key").and_then(Value::as_str))
            .map(str::to_owned);
        for entry in page {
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
            let conv_id = val
                .get("worker_conversation_id")
                .or_else(|| val.get("workerConversationId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let task_id = val
                .get("task_id")
                .or_else(|| val.get("taskId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let status = val.get("status").and_then(Value::as_str).unwrap_or("");
            let board_keys: Vec<String> = val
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

            let has_live_job = (!task_id.is_empty() && active_by_task.contains(task_id))
                || (!conv_id.is_empty() && active_by_conv.contains(conv_id));
            if has_live_job {
                live_assignment_ids.insert(aid);
                for key in board_keys {
                    live_task_keys.insert(key);
                }
            } else if status == "waiting_dependencies" {
                let deps: Vec<String> = val
                    .get("depends_on")
                    .or_else(|| val.get("dependsOn"))
                    .or_else(|| val.get("dependencies"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                waiting_deps_rows.push((aid, deps, board_keys));
            } else {
                orphaned_or_terminal_ids.insert(aid);
                if matches!(
                    status,
                    "running"
                        | "active"
                        | "queued"
                        | "pending"
                        | "failed"
                        | "cancelled"
                        | "aborted"
                        | "revoked"
                        | "rejected"
                ) {
                    for key in board_keys {
                        orphaned_task_keys.insert(key);
                    }
                }
            }
        }
        if page_len < 200 {
            break;
        }
        match last_key {
            Some(k) if after_key.as_deref() != Some(k.as_str()) => after_key = Some(k),
            _ => break,
        }
    }

    // 2. Canonical `project.dispatch` (`assignments` segmented / direct / legacy).
    let dispatch_records = load_dispatch_records_for_prune(routes, owner, project).await;
    for row in dispatch_records {
        let Some(aid) = row
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let req = &row["request"];
        let recipient_id = req["recipientId"].as_str().unwrap_or("");
        let revoked = row["grant"]["revoked"].as_bool().unwrap_or(false);
        let attempt_task_id = row["execution"]["attemptId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|id| format!("conversation-attempt:{id}"));
        let board_keys: Vec<String> = req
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
        let has_live_job = !revoked
            && (attempt_task_id
                .as_deref()
                .is_some_and(|tid| active_by_task.contains(tid))
                || (!recipient_id.is_empty() && active_by_conv.contains(recipient_id)));
        if has_live_job {
            live_assignment_ids.insert(aid);
            for key in board_keys {
                live_task_keys.insert(key);
            }
        } else {
            orphaned_or_terminal_ids.insert(aid);
            for key in board_keys {
                orphaned_task_keys.insert(key);
            }
        }
    }

    // Resolve `waiting_dependencies`: keep live if ANY upstream dependency is live;
    // otherwise classify as orphaned.
    for (aid, deps, board_keys) in waiting_deps_rows {
        if deps.iter().any(|dep| live_assignment_ids.contains(dep)) {
            live_assignment_ids.insert(aid);
            for key in board_keys {
                live_task_keys.insert(key);
            }
        } else {
            orphaned_or_terminal_ids.insert(aid);
            for key in board_keys {
                orphaned_task_keys.insert(key);
            }
        }
    }

    Ok(LiveAssignmentSnapshot {
        live_assignment_ids,
        orphaned_or_terminal_ids,
        live_task_keys,
        orphaned_task_keys,
        active_conversation_ids: active_by_conv,
    })
}

async fn load_dispatch_records_for_prune(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Vec<Value> {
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
        let mut after_id = String::new();
        loop {
            let q = Map::from_iter([
                ("user_id".to_owned(), json!(owner)),
                ("project_path".to_owned(), json!(project)),
                ("collection".to_owned(), json!("indexes")),
                ("prefix".to_owned(), json!("assignments:order:")),
                ("after_key".to_owned(), json!(after_id)),
                ("limit".to_owned(), Value::from(DISPATCH_PAGE_ROWS)),
            ]);
            let page = routes
                .query("project.dispatch.list", q)
                .await
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let page_len = page.len();
            let last_key = page
                .last()
                .and_then(|e| e.get("key").and_then(Value::as_str))
                .map(str::to_owned);
            let ids: Vec<(String, String)> = page
                .iter()
                .filter_map(|entry| {
                    let id = entry["value"]["id"].as_str().filter(|s| !s.is_empty())?;
                    Some((id.to_owned(), seg_key(id)))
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
                let mut iter = batch_results.into_iter().flatten();
                for (id, hashed) in &ids {
                    let direct = iter.next().unwrap_or(Value::Null);
                    let seg = iter.next().unwrap_or(Value::Null);
                    if let Ok(Some(doc)) =
                        DispatchDocument::resolve_envelopes(id, hashed, direct, seg)
                    {
                        records.push(doc.into_record());
                    }
                }
            }
            if (page_len as i64) < DISPATCH_PAGE_ROWS {
                break;
            }
            match last_key {
                Some(k) if !k.is_empty() && after_id != k => after_id = k,
                _ => break,
            }
        }
    }
    if records.is_empty() {
        let mut after_id = String::new();
        loop {
            let direct_list = routes
                .query(
                    "project.dispatch.list",
                    Map::from_iter([
                        ("user_id".to_owned(), json!(owner)),
                        ("project_path".to_owned(), json!(project)),
                        ("collection".to_owned(), json!("assignments")),
                        ("prefix".to_owned(), json!("")),
                        ("after_key".to_owned(), json!(after_id)),
                        ("limit".to_owned(), Value::from(DISPATCH_PAGE_ROWS)),
                        ("include_value".to_owned(), json!(true)),
                    ]),
                )
                .await
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let page_len = direct_list.len();
            let last_key = direct_list
                .last()
                .and_then(|e| e.get("key").and_then(Value::as_str))
                .map(str::to_owned);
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
            if (page_len as i64) < DISPATCH_PAGE_ROWS {
                break;
            }
            match last_key {
                Some(k) if !k.is_empty() && after_id != k => after_id = k,
                _ => break,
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

async fn load_scope_history_index(
    routes: &NativeRoutes,
    owner: i64,
    prefix: &str,
) -> Result<Map<String, Value>, RouteStorageError> {
    let mut indexed = Map::new();
    let mut after_key: Option<String> = None;
    loop {
        let mut q = Map::from_iter([
            (
                "namespace".to_owned(),
                Value::String(PROGRESS_HISTORY_NAMESPACE.to_owned()),
            ),
            ("prefix".to_owned(), Value::String(prefix.to_owned())),
            ("user_id".to_owned(), Value::from(owner)),
            ("limit".to_owned(), Value::from(200)),
        ]);
        if let Some(ref cursor) = after_key {
            q.insert("after_key".to_owned(), Value::String(cursor.clone()));
        }
        let page = routes
            .query("record.list", q)
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default();
        let page_len = page.len();
        let last_key = page
            .last()
            .and_then(|e| e.get("key").and_then(Value::as_str))
            .map(str::to_owned);
        for row in page {
            let rkey = row.get("key").and_then(Value::as_str).unwrap_or("");
            let short_key = rkey.strip_prefix(prefix).unwrap_or(rkey);
            if !short_key.is_empty() {
                if let Some(val) = row.get("value").filter(|v| v.is_object()) {
                    indexed.insert(short_key.to_owned(), val.clone());
                }
            }
        }
        if page_len < 200 {
            break;
        }
        match last_key {
            Some(k) if after_key.as_deref() != Some(k.as_str()) => after_key = Some(k),
            _ => break,
        }
    }
    Ok(indexed)
}

pub(super) async fn handle_coordination_progress_prune(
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
    let body_obj = match parse_json_body(body, headers, true, true, None) {
        Ok(val) => val,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let req = match parse_prune_request(&body_obj) {
        Ok(r) => r,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let binding = match read_coordination_binding(routes, owner, &req.project).await {
        Ok(b) => b,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    if binding.availability == "unbound" || binding.conversation_id.is_empty() {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "pruned_count": 0,
                "pruned_completed": 0,
                "pruned_cancelled": 0,
                "pruned_limits": 0,
                "pruned_orphans": 0,
                "remaining_count": 0,
                "revision": 0,
                "removed_titles": [],
            }),
            request_id,
        );
    }

    let live_snapshot = if req.prune_orphaned_dispatches || req.cancel_stale_in_progress {
        match load_live_assignment_snapshot(routes, owner, &req.project, &binding).await {
            Ok(snap) => Some(snap),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    } else {
        None
    };

    let scope_json = json!({
        "owner": owner,
        "projectPath": req.project,
        "coordinatorId": binding.conversation_id,
        "bindingRevision": binding.revision,
    });
    let head_key = canonical_head_key(owner as u64, &req.project);
    let history_prefix = scope_prefix(&scope_json);

    let mut cas_error: Option<RouteStorageError> = None;
    for attempt in 0..8usize {
        let raw_head = match routes
            .query(
                "record.get",
                Map::from_iter([
                    (
                        "namespace".to_owned(),
                        Value::String(PROGRESS_HEAD_NAMESPACE.to_owned()),
                    ),
                    ("key".to_owned(), Value::String(head_key.clone())),
                    ("user_id".to_owned(), Value::from(owner)),
                ]),
            )
            .await
        {
            Ok(val) => val,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let expected_version = raw_head.get("version").and_then(Value::as_u64).unwrap_or(0);
        let head_val = raw_head.get("value").cloned().unwrap_or(Value::Null);
        let scope_matches = head_val.get("scope") == Some(&scope_json);
        let old_board = if scope_matches {
            head_val.get("board").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        if !old_board.is_object() {
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "pruned_count": 0,
                    "pruned_completed": 0,
                    "pruned_cancelled": 0,
                    "pruned_limits": 0,
                    "pruned_orphans": 0,
                    "remaining_count": 0,
                    "revision": 0,
                    "removed_titles": [],
                }),
                request_id,
            );
        }

        let old_tasks = old_board
            .get("tasks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let old_revision = old_board
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if old_tasks.is_empty() {
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "pruned_count": 0,
                    "pruned_completed": 0,
                    "pruned_cancelled": 0,
                    "pruned_limits": 0,
                    "pruned_orphans": 0,
                    "remaining_count": 0,
                    "revision": old_revision,
                    "removed_titles": [],
                }),
                request_id,
            );
        }

        let mut indexed = match load_scope_history_index(routes, owner, &history_prefix).await {
            Ok(idx) => idx,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if let Some(delta) = head_val.get("historyDelta").and_then(Value::as_array) {
            for entry in delta {
                if let Some(key) = entry.get("key").and_then(Value::as_str) {
                    if !is_indexed(indexed.get(key), entry) {
                        indexed.insert(key.to_owned(), entry.clone());
                    }
                }
            }
        }
        let previous_keys: Vec<String> = match head_val
            .get("taskKeys")
            .and_then(Value::as_array)
            .filter(|arr| arr.len() == old_tasks.len())
        {
            Some(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            None => plan_transition_in_memory(&Value::Null, &[], &old_board, &indexed, false),
        };
        // Ensure every currently active board task has a history record before pruning
        // so zero historical audit data is ever lost even on legacy heads.
        if !previous_keys.iter().all(|k| indexed.contains_key(k)) {
            let _ = apply_board(
                &mut indexed,
                &scope_json,
                &Value::Null,
                &[],
                &old_board,
                &previous_keys,
                None,
            );
        }

        let mut explicit_remove_counts: HashMap<String, usize> = HashMap::new();
        for title in &req.remove_titles {
            *explicit_remove_counts.entry(title.clone()).or_insert(0) += 1;
        }
        if !req.remove_titles.is_empty() {
            let mut validated = explicit_remove_counts.clone();
            for task in &old_tasks {
                let title = task.get("title").and_then(Value::as_str).unwrap_or("");
                let Some(remaining) = validated.get_mut(title) else {
                    continue;
                };
                if *remaining == 0 {
                    continue;
                }
                let status = task.get("status").and_then(Value::as_str).unwrap_or("");
                let reject = if matches!(status, "pending" | "in_progress") {
                    Some(format!(
                        "remove_titles cannot drop open task {title:?} (status {status}): first record a closed outcome with completed + evidence (or `verified-free: <reason>`) or cancelled + non-empty reason"
                    ))
                } else if status == "completed" && !task_completion_evidence_valid(task) {
                    Some(format!(
                        "remove_titles cannot drop completed task {title:?} without completion evidence: add evidence (changed files, commit SHA, or verification result) or an explicit `verified-free: <reason>` in reason first"
                    ))
                } else if status == "cancelled"
                    && task
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                {
                    Some(format!(
                        "remove_titles cannot drop cancelled task {title:?} without a reason: record a non-empty reason first"
                    ))
                } else if !matches!(status, "completed" | "cancelled") {
                    Some(format!(
                        "remove_titles cannot drop task {title:?} with unaccountable status {status}"
                    ))
                } else {
                    None
                };
                if let Some(detail) = reject {
                    return v4_bad_request(method, &detail, path, request_id);
                }
                *remaining -= 1;
            }
        }

        let mut remaining_tasks: Vec<Value> = Vec::with_capacity(old_tasks.len());
        let mut pruned_completed: usize = 0;
        let mut pruned_cancelled: usize = 0;
        let pruned_limits: usize = 0;
        let pruned_orphans: usize = 0;
        let mut removed_titles: Vec<String> = Vec::new();
        let mut accountable_cancellations: usize = 0;

        for (task, tkey) in old_tasks.iter().zip(previous_keys.iter()) {
            let title = task
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            let is_terminal_limit = task_is_limit(task);
            let blocker_aid = task
                .get("blocker")
                .filter(|b| b.get("kind").and_then(Value::as_str) == Some("active_dispatch"))
                .and_then(|b| b.get("assignmentId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let history_aid = indexed
                .get(tkey)
                .and_then(|h| h.get("lastAssignmentId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());

            let has_live_worker = live_snapshot.as_ref().is_some_and(|snap| {
                blocker_aid.is_some_and(|aid| snap.live_assignment_ids.contains(aid))
                    || history_aid.is_some_and(|aid| snap.live_assignment_ids.contains(aid))
                    || snap.live_task_keys.contains(tkey)
            });

            // Detect orphaned active_dispatch blockers on BOTH `in_progress` AND
            // `pending` rows (never touching genuinely live running workers).
            let is_orphaned_dispatch = !has_live_worker
                && live_snapshot.as_ref().is_some_and(|snap| {
                    if status == "in_progress" {
                        if let Some(aid) = blocker_aid {
                            !snap.live_assignment_ids.contains(aid)
                                || snap.orphaned_or_terminal_ids.contains(aid)
                        } else {
                            snap.orphaned_task_keys.contains(tkey)
                        }
                    } else if status == "pending" {
                        blocker_aid.is_some_and(|aid| {
                            !snap.live_assignment_ids.contains(aid)
                                || snap.orphaned_or_terminal_ids.contains(aid)
                        })
                    } else {
                        false
                    }
                });

            // Explicit `remove_titles` only drops closed, accountable terminal rows
            // (validated above fail-closed for open or unaccountable terminal rows).
            let mut explicit_drop = false;
            if let Some(rem) = explicit_remove_counts.get_mut(&title) {
                if *rem > 0 {
                    *rem -= 1;
                    explicit_drop = true;
                }
            }

            if req.prune_completed && status == "completed" {
                pruned_completed += 1;
                removed_titles.push(title);
                continue;
            }
            if req.prune_cancelled && status == "cancelled" {
                pruned_cancelled += 1;
                removed_titles.push(title);
                continue;
            }
            if explicit_drop {
                if status == "completed" {
                    pruned_completed += 1;
                } else if status == "cancelled" {
                    pruned_cancelled += 1;
                }
                removed_titles.push(title);
                continue;
            }
            // `prune_limits` / `prune_orphaned_dispatches` never drop open rows into
            // `dropped` history: they rewrite the row in place to an accountable
            // `cancelled` + explicit non-empty reason, kept on the board so a later
            // `prune_cancelled` archives it with its recorded outcome.
            if matches!(status, "pending" | "in_progress") {
                let rewrite_reason = if req.prune_orphaned_dispatches && is_orphaned_dispatch {
                    let aid_detail = blocker_aid
                        .map(|aid| format!(" (assignment {aid})"))
                        .unwrap_or_default();
                    Some(format!(
                        "Auto-cancelled orphaned dispatch{aid_detail}: linked Worker assignment is no longer live (missing or terminal)"
                    ))
                } else if req.prune_limits && is_terminal_limit {
                    let limit_detail = task
                        .pointer("/blocker/limit")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|limit| format!(": {limit} remains unverified"))
                        .unwrap_or_else(|| {
                            ": required external resource remains unavailable and unverified"
                                .to_owned()
                        });
                    Some(format!(
                        "Auto-cancelled terminal external limit{limit_detail}"
                    ))
                } else if req.cancel_stale_in_progress
                    && status == "in_progress"
                    && !has_live_worker
                {
                    Some("Cancelled as stale in-progress task without a live Worker".to_owned())
                } else {
                    None
                };
                if let Some(reason) = rewrite_reason {
                    let mut cancelled = task.clone();
                    if let Some(obj) = cancelled.as_object_mut() {
                        obj.insert("status".to_owned(), Value::String("cancelled".to_owned()));
                        obj.insert("reason".to_owned(), Value::String(reason));
                        obj.remove("blocker");
                    }
                    accountable_cancellations += 1;
                    remaining_tasks.push(cancelled);
                    continue;
                }
            }
            remaining_tasks.push(task.clone());
        }

        let summary_changed = req.summary.as_deref().is_some_and(|next_sum| {
            old_board.get("summary").and_then(Value::as_str) != Some(next_sum)
        });
        if removed_titles.is_empty() && accountable_cancellations == 0 && !summary_changed {
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "pruned_count": 0,
                    "pruned_completed": 0,
                    "pruned_cancelled": 0,
                    "pruned_limits": pruned_limits,
                    "pruned_orphans": pruned_orphans,
                    "remaining_count": old_tasks.len(),
                    "revision": old_revision,
                    "removed_titles": [],
                }),
                request_id,
            );
        }

        let next_revision = old_revision.saturating_add(1);
        let old_updated = old_board
            .get("updatedAt")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let next_updated = now_millis().max(old_updated.saturating_add(1));
        let next_summary = req.summary.clone().unwrap_or_else(|| {
            old_board
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        });

        let next_board = json!({
            "summary": next_summary,
            "tasks": remaining_tasks,
            "revision": next_revision,
            "updatedAt": next_updated,
        });
        let next_commitments = match merge_commitments(
            &old_board,
            &next_board,
            head_val.get("commitments").unwrap_or(&Value::Null),
            next_updated,
        ) {
            Ok(c) => c,
            Err(err) => {
                return v4_internal_error(
                    method,
                    &format!("Failed to update board commitments: {}", err.message),
                    path,
                    request_id,
                );
            }
        };
        let next_keys =
            plan_transition_in_memory(&old_board, &previous_keys, &next_board, &indexed, true);
        let changed_history_keys = match apply_board(
            &mut indexed,
            &scope_json,
            &old_board,
            &previous_keys,
            &next_board,
            &next_keys,
            None,
        ) {
            Ok(keys) => keys,
            Err(err) => {
                return v4_internal_error(
                    method,
                    &format!("Failed to update durable task history: {}", err.message),
                    path,
                    request_id,
                );
            }
        };

        let mut history_delta: Vec<Value> = changed_history_keys
            .iter()
            .filter_map(|k| indexed.get(k).cloned())
            .collect();
        history_delta.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));

        // Persist durable history entries first so zero history is ever lost on prune.
        for entry in &history_delta {
            let Some(short_key) = entry.get("key").and_then(Value::as_str) else {
                continue;
            };
            let full_key = format!("{history_prefix}{short_key}");
            let put_hist = Map::from_iter([
                (
                    "namespace".to_owned(),
                    Value::String(PROGRESS_HISTORY_NAMESPACE.to_owned()),
                ),
                ("key".to_owned(), Value::String(full_key)),
                ("user_id".to_owned(), Value::from(owner)),
                ("value".to_owned(), entry.clone()),
            ]);
            let (put_hist, hist_cmd_id) = progress_prune_put_command_id(
                owner,
                "progress-prune-hist",
                request_id,
                attempt,
                Some(short_key),
                put_hist,
            );
            if let Err(err) = routes
                .command("record.put", put_hist, Some(hist_cmd_id))
                .await
            {
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        }

        let mut next_head = Map::from_iter([
            ("scope".to_owned(), scope_json.clone()),
            ("board".to_owned(), next_board),
            (
                "taskKeys".to_owned(),
                Value::Array(next_keys.into_iter().map(Value::String).collect()),
            ),
            ("historyDelta".to_owned(), Value::Array(history_delta)),
            ("commitments".to_owned(), Value::Array(next_commitments)),
        ]);
        if let Some(target) = head_val
            .get("translation")
            .and_then(|tr| tr.get("target"))
            .and_then(Value::as_str)
        {
            let map = stored_translations(&head_val, Some(target));
            if let Some(tr) = build_translation(Some(target), &map, &next_head["board"]) {
                next_head.insert("translation".to_owned(), tr);
            }
        }

        let put_head = Map::from_iter([
            (
                "namespace".to_owned(),
                Value::String(PROGRESS_HEAD_NAMESPACE.to_owned()),
            ),
            ("key".to_owned(), Value::String(head_key.clone())),
            ("user_id".to_owned(), Value::from(owner)),
            ("expected_version".to_owned(), Value::from(expected_version)),
            ("value".to_owned(), Value::Object(next_head)),
        ]);
        let (put_head, head_cmd_id) = progress_prune_put_command_id(
            owner,
            "progress-prune-head",
            request_id,
            attempt,
            None,
            put_head,
        );
        match routes
            .command("record.put", put_head, Some(head_cmd_id))
            .await
        {
            Ok(_) => {
                routes.notify_conv_changed(owner, &binding.conversation_id, None, false);
                routes.notify_project_push(
                    owner,
                    &req.project,
                    &json!({
                        "type": "project_brain_changed",
                        "projectSequence": now_millis(),
                        "projectKey": req.project,
                        "kind": "coordinator_progress",
                        "conversationId": binding.conversation_id,
                        "revision": next_revision,
                    }),
                );
                let remaining_count = remaining_tasks.len();
                let pruned_count = removed_titles.len();
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "pruned_count": pruned_count,
                        "pruned_completed": pruned_completed,
                        "pruned_cancelled": pruned_cancelled,
                        "pruned_limits": pruned_limits,
                        "pruned_orphans": pruned_orphans,
                        "remaining_count": remaining_count,
                        "revision": next_revision,
                        "removed_titles": removed_titles,
                    }),
                    request_id,
                );
            }
            Err(err) if err.code == "database_conflict" || err.retryable => {
                cas_error = Some(err);
                continue;
            }
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }

    let conflict = cas_error.unwrap_or_else(|| {
        RouteStorageError::new(
            "database_conflict",
            "Task progress board changed concurrently; retry prune",
            false,
            None,
            None,
        )
    });
    v4_storage_problem(method, &conflict, path, request_id, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::routes::ApiStoragePort;
    use http_body_util::BodyExt;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    struct MockPruneStore {
        records: Mutex<HashMap<(String, String), (Value, u64)>>,
        conversations: Mutex<HashMap<String, Value>>,
        active_jobs: Mutex<Vec<Value>>,
        fail_active_jobs: Mutex<bool>,
    }

    impl MockPruneStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(HashMap::new()),
                conversations: Mutex::new(HashMap::new()),
                active_jobs: Mutex::new(Vec::new()),
                fail_active_jobs: Mutex::new(false),
            }
        }

        fn insert_record(&self, ns: &str, key: &str, val: Value, version: u64) {
            self.records
                .lock()
                .unwrap()
                .insert((ns.to_owned(), key.to_owned()), (val, version));
        }

        fn insert_conv(&self, conv_id: &str, project_path: &str) {
            self.conversations.lock().unwrap().insert(
                conv_id.to_owned(),
                json!({
                    "id": conv_id,
                    "settings": { "projectPath": project_path },
                }),
            );
        }
    }

    impl ApiStoragePort for MockPruneStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.get" => {
                    let ns = payload["namespace"].as_str().unwrap_or("");
                    let key = payload["key"].as_str().unwrap_or("");
                    let guard = self.records.lock().unwrap();
                    match guard.get(&(ns.to_owned(), key.to_owned())) {
                        Some((val, ver)) => Ok(json!({"key": key, "value": val, "version": ver})),
                        None => Ok(Value::Null),
                    }
                }
                "record.list" => {
                    let ns = payload["namespace"].as_str().unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let guard = self.records.lock().unwrap();
                    let mut rows: Vec<(String, Value, u64)> = guard
                        .iter()
                        .filter(|((rns, rkey), _)| rns == ns && rkey.starts_with(prefix))
                        .map(|((_, rkey), (val, ver))| (rkey.clone(), val.clone(), *ver))
                        .collect();
                    rows.sort_by(|a, b| a.0.cmp(&b.0));
                    Ok(Value::Array(
                        rows.into_iter()
                            .map(|(k, v, ver)| json!({"key": k, "value": v, "version": ver}))
                            .collect(),
                    ))
                }
                "conversation.get" => {
                    let cid = payload["conv_id"].as_str().unwrap_or("");
                    Ok(self
                        .conversations
                        .lock()
                        .unwrap()
                        .get(cid)
                        .cloned()
                        .unwrap_or(Value::Null))
                }
                "worker_job.active.list" => {
                    if *self.fail_active_jobs.lock().unwrap() {
                        return Err(RouteStorageError::new(
                            "storage_unavailable",
                            "worker_job.active.list unavailable",
                            true,
                            None,
                            None,
                        ));
                    }
                    Ok(Value::Array(self.active_jobs.lock().unwrap().clone()))
                }
                "project.dispatch.get" => Ok(Value::Null),
                "project.dispatch.list" => {
                    // Strictly mirror `tofu-db/src/semantic_project_dispatch.rs`:
                    // `limit` must be within `1..=DISPATCH_PAGE_ROWS` (64),
                    // `reverse` is not part of the `project.dispatch.list` contract,
                    // and non-index collections require `include_value: true` to return payloads.
                    let limit = payload
                        .get("limit")
                        .and_then(Value::as_i64)
                        .unwrap_or(DISPATCH_PAGE_ROWS);
                    assert!(
                        (1..=DISPATCH_PAGE_ROWS).contains(&limit),
                        "project.dispatch.list limit {limit} exceeds contract PAGE_ROWS ({DISPATCH_PAGE_ROWS})"
                    );
                    assert!(
                        !payload.contains_key("reverse"),
                        "project.dispatch.list does not accept `reverse`"
                    );
                    if payload.get("collection").and_then(Value::as_str) == Some("assignments") {
                        assert_eq!(
                            payload.get("include_value").and_then(Value::as_bool),
                            Some(true),
                            "project.dispatch.list on assignments must set include_value=true"
                        );
                    }
                    Ok(Value::Array(Vec::new()))
                }
                other => Err(RouteStorageError::new(
                    "unsupported",
                    format!("unexpected query {other}"),
                    false,
                    None,
                    None,
                )),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.put" => {
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    let val = payload["value"].clone();
                    let expected = payload.get("expected_version").and_then(Value::as_u64);
                    let mut guard = self.records.lock().unwrap();
                    let current_ver = guard.get(&(ns.clone(), key.clone())).map_or(0, |(_, v)| *v);
                    if let Some(exp) = expected {
                        if exp != current_ver {
                            return Err(RouteStorageError::new(
                                "database_conflict",
                                "version mismatch",
                                false,
                                None,
                                None,
                            ));
                        }
                    }
                    let next_ver = current_ver + 1;
                    guard.insert((ns, key), (val, next_ver));
                    Ok(json!({"version": next_ver}))
                }
                other => Err(RouteStorageError::new(
                    "unsupported",
                    format!("unexpected command {other}"),
                    false,
                    None,
                    None,
                )),
            }
        }
    }

    fn owner_principal(owner: i64, scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: "test-key".to_owned(),
            name: "owner".to_owned(),
            scopes: scopes
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: "owner-acct".to_owned(),
            tenant_id: Some("tenant-1".to_owned()),
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    fn seed_board(store: &MockPruneStore, owner: i64, project: &str) -> (String, String, Value) {
        let norm = normalize_project_path(project);
        let (_, bkey) = coordination_identity(owner, &norm)
            .ok()
            .expect("valid coordination identity");
        store.insert_conv("coord-1", &norm);
        store.insert_record(
            COORDINATION_NAMESPACE,
            &bkey,
            json!({
                "owner": owner,
                "user_id": owner,
                "projectPath": norm,
                "conversationId": "coord-1",
                "availability": "available",
            }),
            1,
        );
        let scope = json!({
            "owner": owner,
            "projectPath": norm,
            "coordinatorId": "coord-1",
            "bindingRevision": 1,
        });
        let board = json!({
            "summary": "Bloated board",
            "revision": 4,
            "updatedAt": 1_750_000_000_000i64,
            "tasks": [
                {"title": "Done A", "status": "completed"},
                {"title": "Done B", "status": "completed"},
                {"title": "Cancelled C", "status": "cancelled", "reason": "obsolete"},
                {
                    "title": "Live worker D",
                    "status": "in_progress",
                    "blocker": {"kind": "active_dispatch", "assignmentId": "aid-live"},
                },
                {
                    "title": "Orphaned zombie E",
                    "status": "in_progress",
                    "blocker": {"kind": "active_dispatch", "assignmentId": "aid-missing"},
                },
                {
                    "title": "Dead worker F",
                    "status": "in_progress",
                    "blocker": {"kind": "active_dispatch", "assignmentId": "aid-dead"},
                },
                {
                    "title": "Pending G",
                    "status": "pending",
                    "blocker": {"kind": "next_action", "action": "run tests"},
                },
                {
                    "title": "Manual stale H",
                    "status": "in_progress",
                    "progress": "left over",
                },
            ],
        });
        let mut indexed = Map::new();
        let keys = plan_transition_in_memory(&Value::Null, &[], &board, &indexed, true);
        let changed =
            apply_board(&mut indexed, &scope, &Value::Null, &[], &board, &keys, None).unwrap();
        let prefix = scope_prefix(&scope);
        for key in &changed {
            store.insert_record(
                PROGRESS_HISTORY_NAMESPACE,
                &format!("{prefix}{key}"),
                indexed[key].clone(),
                1,
            );
        }
        let head_key = canonical_head_key(owner as u64, &norm);
        store.insert_record(
            PROGRESS_HEAD_NAMESPACE,
            &head_key,
            json!({
                "scope": scope,
                "board": board,
                "taskKeys": keys,
                "historyDelta": changed.iter().map(|k| indexed[k].clone()).collect::<Vec<_>>(),
                "commitments": [],
            }),
            2,
        );
        // Seed live & dead assignments.
        store.insert_record(
            WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:aid-live"),
            json!({
                "assignment_id": "aid-live",
                "project_path": norm,
                "parent_conversation_id": "coord-1",
                "worker_conversation_id": "worker-live",
                "task_id": "conversation-attempt:live-att",
                "status": "running",
            }),
            1,
        );
        store.insert_record(
            WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:aid-dead"),
            json!({
                "assignment_id": "aid-dead",
                "project_path": norm,
                "parent_conversation_id": "coord-1",
                "worker_conversation_id": "worker-dead",
                "task_id": "conversation-attempt:dead-att",
                "status": "running",
            }),
            1,
        );
        store.active_jobs.lock().unwrap().push(json!({
            "task_id": "conversation-attempt:live-att",
            "conversation_id": "worker-live",
            "status": "running",
        }));
        (norm, head_key, scope)
    }

    #[tokio::test]
    async fn progress_prune_enforces_authz_prunes_atomically_keeps_live_workers_and_preserves_history(
    ) {
        let owner = 42i64;
        let store = Arc::new(MockPruneStore::new());
        let (project, head_key, scope) = seed_board(&store, owner, "/repo/hygiene");
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
        let route_path = "/api/v4/project/coordination/progress/prune";
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        // 1. Default-deny authz: unauthenticated -> 401; wrong scope -> 403.
        let body = serde_json::to_vec(&json!({"path": project, "prune_completed": true})).unwrap();
        let (st, _) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &body,
                None,
                "req-unauth",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let wrong_scope = owner_principal(owner, &["read:only"]);
        let (st, _) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &body,
                Some(&wrong_scope),
                "req-forbid",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let auth = owner_principal(owner, &["conversations"]);

        // 2. Empty action payload -> 400.
        let empty_body = serde_json::to_vec(&json!({"path": project})).unwrap();
        let (st, _) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &empty_body,
                Some(&auth),
                "req-empty",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 3. Fail-closed when `worker_job.active.list` fails during orphan pruning.
        *store.fail_active_jobs.lock().unwrap() = true;
        let orphan_body = serde_json::to_vec(&json!({
            "path": project,
            "prune_orphaned_dispatches": true,
        }))
        .unwrap();
        let (st, _) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &orphan_body,
                Some(&auth),
                "req-fail-closed",
            )
            .await,
        )
        .await;
        assert!(
            st.is_server_error(),
            "must fail closed when active worker jobs cannot be queried: {st}"
        );
        *store.fail_active_jobs.lock().unwrap() = false;

        // 4. Explicit `remove_titles` on an open in_progress row fails closed (4xx)
        //    and leaves the board untouched.
        let reject_body = serde_json::to_vec(&json!({
            "path": project,
            "remove_titles": ["Live worker D"],
        }))
        .unwrap();
        let (st, reject) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &reject_body,
                Some(&auth),
                "req-remove-open",
            )
            .await,
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "open remove_titles must be 4xx: {reject}"
        );
        let reject_text = reject.to_string();
        assert!(
            reject_text.contains("remove_titles cannot drop open task"),
            "error must explain why: {reject_text}"
        );
        assert!(
            reject_text.contains("completed + evidence") && reject_text.contains("cancelled"),
            "error must name the required accountable outcome: {reject_text}"
        );
        // Completed rows from the legacy board lack evidence, so remove_titles also
        // refuses them instead of silently deleting unclosed terminal rows.
        let reject_evidence_body = serde_json::to_vec(&json!({
            "path": project,
            "remove_titles": ["Done A"],
        }))
        .unwrap();
        let (st, reject_evidence) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &reject_evidence_body,
                Some(&auth),
                "req-remove-no-evidence",
            )
            .await,
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "completed row without evidence must not be silently removed: {reject_evidence}"
        );
        assert!(reject_evidence
            .to_string()
            .contains("without completion evidence"));
        {
            let recs = store.records.lock().unwrap();
            let (_, ver_after_rejects) = recs
                .get(&(PROGRESS_HEAD_NAMESPACE.to_owned(), head_key.clone()))
                .expect("head persisted");
            assert_eq!(
                *ver_after_rejects, 2,
                "rejected remove_titles must not mutate the board"
            );
        }

        // 5. Full prune: completed + cancelled rows archive; orphaned dispatches and
        //    stale in-progress rows are rewritten in place to cancelled + explicit
        //    reason (never dropped off the board as open rows).
        let prune_body = serde_json::to_vec(&json!({
            "path": project,
            "prune_completed": true,
            "prune_cancelled": true,
            "prune_orphaned_dispatches": true,
            "cancel_stale_in_progress": true,
            "summary": "Owner cleaned board",
        }))
        .unwrap();
        let (st, res) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &prune_body,
                Some(&auth),
                "req-prune-1",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "prune failed: {res}");
        let data = &res["data"];
        assert_eq!(data["pruned_completed"], json!(2));
        assert_eq!(data["pruned_cancelled"], json!(1));
        assert_eq!(data["pruned_orphans"], json!(0)); // converted in place, not dropped
        assert_eq!(data["pruned_limits"], json!(0));
        assert_eq!(data["pruned_count"], json!(3));
        assert_eq!(data["remaining_count"], json!(5));
        assert_eq!(data["revision"], json!(5));
        let removed: Vec<&str> = data["removed_titles"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(removed.len(), 3);
        assert!(removed.contains(&"Done A"));
        assert!(removed.contains(&"Done B"));
        assert!(removed.contains(&"Cancelled C"));
        assert!(!removed.contains(&"Orphaned zombie E"));
        assert!(!removed.contains(&"Dead worker F"));
        assert!(
            !removed.contains(&"Live worker D"),
            "genuinely live worker must NEVER be dropped"
        );

        // 6. Inspect committed board head + durable task history.
        let prefix = scope_prefix(&scope);
        {
            let recs = store.records.lock().unwrap();
            let (head, ver) = recs
                .get(&(PROGRESS_HEAD_NAMESPACE.to_owned(), head_key))
                .expect("head persisted");
            assert_eq!(*ver, 3);
            let tasks = head["board"]["tasks"].as_array().unwrap();
            assert_eq!(tasks.len(), 5);
            assert_eq!(tasks[0]["title"], json!("Live worker D"));
            assert_eq!(tasks[0]["status"], json!("in_progress"));
            assert_eq!(tasks[1]["title"], json!("Orphaned zombie E"));
            assert_eq!(tasks[1]["status"], json!("cancelled"));
            assert!(tasks[1].get("blocker").is_none());
            assert!(tasks[1]["reason"]
                .as_str()
                .is_some_and(|r| !r.trim().is_empty()));
            assert_eq!(tasks[2]["title"], json!("Dead worker F"));
            assert_eq!(tasks[2]["status"], json!("cancelled"));
            assert!(tasks[2].get("blocker").is_none());
            assert!(tasks[2]["reason"]
                .as_str()
                .is_some_and(|r| !r.trim().is_empty()));
            assert_eq!(tasks[3]["title"], json!("Pending G"));
            assert_eq!(tasks[3]["status"], json!("pending"));
            assert_eq!(tasks[4]["title"], json!("Manual stale H"));
            assert_eq!(tasks[4]["status"], json!("cancelled"));
            assert!(tasks[4]["reason"]
                .as_str()
                .is_some_and(|r| !r.trim().is_empty()));

            // Verify ALL 8 original tasks exist in PROGRESS_HISTORY_NAMESPACE (zero history loss!).
            let history_titles: HashSet<String> = recs
                .iter()
                .filter(|((ns, k), _)| ns == PROGRESS_HISTORY_NAMESPACE && k.starts_with(&prefix))
                .filter_map(|(_, (v, _))| v["title"].as_str().map(str::to_owned))
                .collect();
            assert_eq!(history_titles.len(), 8);
            for expected in [
                "Done A",
                "Done B",
                "Cancelled C",
                "Live worker D",
                "Orphaned zombie E",
                "Dead worker F",
                "Pending G",
                "Manual stale H",
            ] {
                assert!(
                    history_titles.contains(expected),
                    "missing durable history for {expected}"
                );
            }
            // Converted rows must be recorded as accountable cancelled entries
            // (never `dropped: true` without a reason).
            for converted in ["Orphaned zombie E", "Dead worker F", "Manual stale H"] {
                let rec = recs
                    .iter()
                    .filter(|((ns, k), _)| {
                        ns == PROGRESS_HISTORY_NAMESPACE && k.starts_with(&prefix)
                    })
                    .map(|(_, (v, _))| v)
                    .find(|v| v["title"] == json!(converted))
                    .unwrap_or_else(|| panic!("missing history record for {converted}"));
                assert_eq!(rec["status"], json!("cancelled"), "{converted}");
                assert_ne!(rec["dropped"], json!(true), "{converted}");
            }
        }

        // 7. A later `prune_cancelled` archives the rewritten accountable rows cleanly.
        let followup_body = serde_json::to_vec(&json!({
            "path": project,
            "prune_cancelled": true,
        }))
        .unwrap();
        let (st, followup) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &followup_body,
                Some(&auth),
                "req-prune-cancelled-followup",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "follow-up prune failed: {followup}");
        let data = &followup["data"];
        assert_eq!(data["pruned_cancelled"], json!(3));
        assert_eq!(data["pruned_count"], json!(3));
        assert_eq!(data["remaining_count"], json!(2));
        let removed: Vec<&str> = data["removed_titles"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(removed.len(), 3);
        assert!(removed.contains(&"Orphaned zombie E"));
        assert!(removed.contains(&"Dead worker F"));
        assert!(removed.contains(&"Manual stale H"));
        let recs = store.records.lock().unwrap();
        for title in ["Orphaned zombie E", "Dead worker F", "Manual stale H"] {
            let rec = recs
                .iter()
                .filter(|((ns, k), _)| ns == PROGRESS_HISTORY_NAMESPACE && k.starts_with(&prefix))
                .map(|(_, (v, _))| v)
                .find(|v| v["title"] == json!(title))
                .unwrap_or_else(|| panic!("missing history record for {title}"));
            assert_eq!(rec["status"], json!("cancelled"), "{title}");
            assert_ne!(rec["dropped"], json!(true), "{title}");
            assert!(
                rec["reason"].as_str().is_some_and(|r| !r.trim().is_empty()),
                "archived history for {title} must keep the recorded reason: {rec}"
            );
        }
    }

    #[tokio::test]
    async fn progress_prune_archives_terminal_limits_and_pending_orphaned_dispatches_preserving_live_and_actionable_waits(
    ) {
        let owner = 77i64;
        let store = Arc::new(MockPruneStore::new());
        let project = normalize_project_path("/repo/limits-and-pending-orphans");
        let (_, bkey) = coordination_identity(owner, &project).ok().expect("id");
        store.insert_conv("coord-lim", &project);
        store.insert_record(
            COORDINATION_NAMESPACE,
            &bkey,
            json!({
                "owner": owner,
                "user_id": owner,
                "projectPath": project,
                "conversationId": "coord-lim",
                "availability": "available",
            }),
            1,
        );
        let scope = json!({
            "owner": owner,
            "projectPath": project,
            "coordinatorId": "coord-lim",
            "bindingRevision": 1,
        });
        let board = json!({
            "summary": "Board with terminal limits and pending zombie dispatch",
            "revision": 2,
            "updatedAt": 1_750_000_000_000i64,
            "tasks": [
                {
                    "title": "Terminal GPU cluster limit",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_external_resource",
                        "resource": "H100 cluster",
                        "check": "sinfo",
                        "unavailable": true,
                        "limit": "unbenchmarked"
                    }
                },
                {
                    "title": "Actionable GPU wait",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_external_resource",
                        "resource": "GPU 0",
                        "check": "nvidia-smi",
                        "ownerAction": "Wait for free GPU"
                    }
                },
                {
                    "title": "Pending zombie dispatch",
                    "status": "pending",
                    "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-pending-dead"}
                },
                {
                    "title": "Pending live dispatch",
                    "status": "pending",
                    "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-pending-live"}
                }
            ]
        });
        let mut indexed = Map::new();
        let keys = plan_transition_in_memory(&Value::Null, &[], &board, &indexed, true);
        let changed =
            apply_board(&mut indexed, &scope, &Value::Null, &[], &board, &keys, None).unwrap();
        let prefix = scope_prefix(&scope);
        for key in &changed {
            store.insert_record(
                PROGRESS_HISTORY_NAMESPACE,
                &format!("{prefix}{key}"),
                indexed[key].clone(),
                1,
            );
        }
        let head_key = canonical_head_key(owner as u64, &project);
        store.insert_record(
            PROGRESS_HEAD_NAMESPACE,
            &head_key,
            json!({
                "scope": scope,
                "board": board,
                "taskKeys": keys,
                "historyDelta": changed.iter().map(|k| indexed[k].clone()).collect::<Vec<_>>(),
                "commitments": [],
            }),
            1,
        );
        store.insert_record(
            WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:asgn-pending-live"),
            json!({
                "assignment_id": "asgn-pending-live",
                "project_path": project,
                "parent_conversation_id": "coord-lim",
                "worker_conversation_id": "worker-live-p",
                "task_id": "conversation-attempt:live-p",
                "status": "running",
            }),
            1,
        );
        store.active_jobs.lock().unwrap().push(json!({
            "task_id": "conversation-attempt:live-p",
            "conversation_id": "worker-live-p",
            "status": "running",
        }));

        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
        let auth = owner_principal(owner, &["conversations"]);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        let body = serde_json::to_vec(&json!({
            "path": project,
            "prune_limits": true,
            "prune_orphaned_dispatches": true,
        }))
        .unwrap();
        let (st, res) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                "/api/v4/project/coordination/progress/prune",
                &headers,
                &body,
                Some(&auth),
                "req-limits-1",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "prune_limits failed: {res}");
        let data = &res["data"];
        assert_eq!(data["pruned_limits"], json!(0)); // rewritten to cancelled+reason, not dropped
        assert_eq!(data["pruned_orphans"], json!(0)); // rewritten to cancelled+reason, not dropped
        assert_eq!(data["pruned_count"], json!(0));
        assert!(data["removed_titles"].as_array().unwrap().is_empty());
        assert_eq!(data["remaining_count"], json!(4));
        assert_eq!(data["revision"], json!(3));

        let prefix = scope_prefix(&scope);
        {
            let recs = store.records.lock().unwrap();
            let (head, _) = recs
                .get(&(PROGRESS_HEAD_NAMESPACE.to_owned(), head_key))
                .expect("head persisted");
            let tasks = head["board"]["tasks"].as_array().unwrap();
            assert_eq!(tasks.len(), 4);
            assert_eq!(tasks[0]["title"], json!("Terminal GPU cluster limit"));
            assert_eq!(tasks[0]["status"], json!("cancelled"));
            assert!(tasks[0].get("blocker").is_none());
            let limit_reason = tasks[0]["reason"].as_str().unwrap_or("");
            assert!(
                !limit_reason.trim().is_empty() && limit_reason.contains("terminal external limit"),
                "limit rewrite must record an explicit reason: {limit_reason:?}"
            );
            assert_eq!(tasks[1]["title"], json!("Actionable GPU wait"));
            assert_eq!(tasks[1]["status"], json!("pending"));
            assert_eq!(tasks[2]["title"], json!("Pending zombie dispatch"));
            assert_eq!(tasks[2]["status"], json!("cancelled"));
            assert!(tasks[2].get("blocker").is_none());
            let orphan_reason = tasks[2]["reason"].as_str().unwrap_or("");
            assert!(
                !orphan_reason.trim().is_empty() && orphan_reason.contains("orphaned dispatch"),
                "orphan rewrite must record an explicit reason: {orphan_reason:?}"
            );
            assert_eq!(tasks[3]["title"], json!("Pending live dispatch"));
            assert_eq!(tasks[3]["status"], json!("pending"));

            // History must not mark any converted open row as `dropped: true`.
            for title in ["Terminal GPU cluster limit", "Pending zombie dispatch"] {
                let rec = recs
                    .iter()
                    .filter(|((ns, k), _)| {
                        ns == PROGRESS_HISTORY_NAMESPACE && k.starts_with(&prefix)
                    })
                    .map(|(_, (v, _))| v)
                    .find(|v| v["title"] == json!(title))
                    .unwrap_or_else(|| panic!("missing history record for {title}"));
                assert_eq!(rec["status"], json!("cancelled"), "{title}");
                assert_ne!(rec["dropped"], json!(true), "{title}");
            }
        }

        // A follow-up prune_cancelled archives those accountable rows with their reasons.
        let followup = serde_json::to_vec(&json!({
            "path": project,
            "prune_cancelled": true,
        }))
        .unwrap();
        let (st, res2) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                "/api/v4/project/coordination/progress/prune",
                &headers,
                &followup,
                Some(&auth),
                "req-limits-2",
            )
            .await,
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "follow-up prune_cancelled failed: {res2}"
        );
        assert_eq!(res2["data"]["pruned_cancelled"], json!(2));
        assert_eq!(res2["data"]["pruned_count"], json!(2));
        assert_eq!(res2["data"]["remaining_count"], json!(2));
        let recs = store.records.lock().unwrap();
        for title in ["Terminal GPU cluster limit", "Pending zombie dispatch"] {
            let rec = recs
                .iter()
                .filter(|((ns, k), _)| ns == PROGRESS_HISTORY_NAMESPACE && k.starts_with(&prefix))
                .map(|(_, (v, _))| v)
                .find(|v| v["title"] == json!(title))
                .unwrap_or_else(|| panic!("missing history record for {title}"));
            assert_eq!(rec["status"], json!("cancelled"), "{title}");
            assert_ne!(rec["dropped"], json!(true), "{title}");
            assert!(
                rec["reason"].as_str().is_some_and(|r| !r.trim().is_empty()),
                "archived history for {title} must keep the recorded reason: {rec}"
            );
        }
    }

    #[tokio::test]
    async fn progress_prune_remove_titles_and_cancel_stale_enforce_accountable_terminal_reasons() {
        let owner = 99i64;
        let store = Arc::new(MockPruneStore::new());
        let project = normalize_project_path("/repo/accountable-exit");
        let (_, bkey) = coordination_identity(owner, &project).ok().expect("id");
        store.insert_conv("coord-acc", &project);
        store.insert_record(
            COORDINATION_NAMESPACE,
            &bkey,
            json!({
                "owner": owner,
                "user_id": owner,
                "projectPath": project,
                "conversationId": "coord-acc",
                "availability": "available",
            }),
            1,
        );
        let scope = json!({
            "owner": owner,
            "projectPath": project,
            "coordinatorId": "coord-acc",
            "bindingRevision": 1,
        });
        let board = json!({
            "summary": "Accountable exit board",
            "revision": 1,
            "updatedAt": 1_750_000_000_000i64,
            "tasks": [
                {"title": "Verified done", "status": "completed", "evidence": "cargo test -p foo passed; commit abc123"},
                {"title": "Unverified done", "status": "completed"},
                {"title": "Explained cancel", "status": "cancelled", "reason": "owner dropped scope"},
                {"title": "Bare cancel", "status": "cancelled"},
                {"title": "Still pending", "status": "pending"},
                {"title": "Stale running", "status": "in_progress", "progress": "left over"}
            ]
        });
        let mut indexed = Map::new();
        let keys = plan_transition_in_memory(&Value::Null, &[], &board, &indexed, true);
        let changed =
            apply_board(&mut indexed, &scope, &Value::Null, &[], &board, &keys, None).unwrap();
        let prefix = scope_prefix(&scope);
        for key in &changed {
            store.insert_record(
                PROGRESS_HISTORY_NAMESPACE,
                &format!("{prefix}{key}"),
                indexed[key].clone(),
                1,
            );
        }
        let head_key = canonical_head_key(owner as u64, &project);
        store.insert_record(
            PROGRESS_HEAD_NAMESPACE,
            &head_key,
            json!({
                "scope": scope,
                "board": board,
                "taskKeys": keys,
                "historyDelta": changed.iter().map(|k| indexed[k].clone()).collect::<Vec<_>>(),
                "commitments": [],
            }),
            1,
        );

        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
        let auth = owner_principal(owner, &["conversations"]);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        let route_path = "/api/v4/project/coordination/progress/prune";

        // 1. remove_titles refuses open, unevidenced completed, and reasonless cancelled rows.
        for (title, needle) in [
            ("Still pending", "remove_titles cannot drop open task"),
            ("Stale running", "remove_titles cannot drop open task"),
            ("Unverified done", "without completion evidence"),
            ("Bare cancel", "without a reason"),
        ] {
            let body =
                serde_json::to_vec(&json!({"path": project, "remove_titles": [title]})).unwrap();
            let (st, res) = read_json(
                handle_coordination_progress_prune(
                    &routes,
                    &Method::POST,
                    route_path,
                    &headers,
                    &body,
                    Some(&auth),
                    &format!("req-acc-{title}"),
                )
                .await,
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{title}: {res}");
            assert!(
                res.to_string().contains(needle),
                "{title}: expected {needle:?} in {res}"
            );
        }

        // 2. remove_titles succeeds for accountable terminal rows only.
        let body = serde_json::to_vec(&json!({
            "path": project,
            "remove_titles": ["Verified done", "Explained cancel"],
        }))
        .unwrap();
        let (st, res) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &body,
                Some(&auth),
                "req-acc-terminal",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "terminal remove failed: {res}");
        assert_eq!(res["data"]["pruned_completed"], json!(1));
        assert_eq!(res["data"]["pruned_cancelled"], json!(1));
        assert_eq!(res["data"]["pruned_count"], json!(2));
        assert_eq!(res["data"]["remaining_count"], json!(4));

        // 3. cancel_stale_in_progress keeps a non-empty explicit reason.
        let body = serde_json::to_vec(&json!({
            "path": project,
            "cancel_stale_in_progress": true,
        }))
        .unwrap();
        let (st, res) = read_json(
            handle_coordination_progress_prune(
                &routes,
                &Method::POST,
                route_path,
                &headers,
                &body,
                Some(&auth),
                "req-acc-stale",
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "cancel_stale failed: {res}");
        assert_eq!(res["data"]["pruned_count"], json!(0));
        assert_eq!(res["data"]["remaining_count"], json!(4));
        let recs = store.records.lock().unwrap();
        let (head, _) = recs
            .get(&(PROGRESS_HEAD_NAMESPACE.to_owned(), head_key))
            .expect("head persisted");
        let tasks = head["board"]["tasks"].as_array().unwrap();
        let stale = tasks
            .iter()
            .find(|t| t["title"] == json!("Stale running"))
            .expect("stale row kept");
        assert_eq!(stale["status"], json!("cancelled"));
        let reason = stale["reason"].as_str().unwrap_or("");
        assert!(
            !reason.trim().is_empty() && reason.contains("stale"),
            "stale cancellation must record explicit reason: {reason:?}"
        );
        // Completed rows are never rewritten or stripped of their evidence requirement.
        let unverified = tasks
            .iter()
            .find(|t| t["title"] == json!("Unverified done"))
            .expect("unverified completed kept");
        assert_eq!(unverified["status"], json!("completed"));
    }

    fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[test]
    fn progress_prune_put_command_id_is_content_addressed_and_bounded() {
        let p1 = Map::from_iter([
            ("namespace".into(), json!(PROGRESS_HEAD_NAMESPACE)),
            ("key".into(), json!("7:proj-hash")),
            ("user_id".into(), json!(7)),
            ("expected_version".into(), json!(5)),
            (
                "value".into(),
                json!({
                    "board": {"revision": 6, "summary": "pruned", "tasks": []},
                    "scope": {"owner": 7, "projectPath": "/workspace/p"},
                }),
            ),
        ]);
        let p2 = Map::from_iter([
            (
                "value".into(),
                json!({
                    "scope": {"projectPath": "/workspace/p", "owner": 7},
                    "board": {"tasks": [], "summary": "pruned", "revision": 6},
                }),
            ),
            ("expected_version".into(), json!(5)),
            ("user_id".into(), json!(7)),
            ("key".into(), json!("7:proj-hash")),
            ("namespace".into(), json!(PROGRESS_HEAD_NAMESPACE)),
        ]);

        for (kind, short_key, expected_prefix) in [
            (
                "progress-prune-hist",
                Some("k1"),
                "progress-prune-hist:req-1:0:k1:",
            ),
            ("progress-prune-head", None, "progress-prune-head:req-1:0:"),
        ] {
            let (ret1, id1) =
                progress_prune_put_command_id(7, kind, "req-1", 0, short_key, p1.clone());
            let (_, id2) =
                progress_prune_put_command_id(7, kind, "req-1", 0, short_key, p2.clone());
            assert_eq!(ret1, p1);
            assert_eq!(id1, id2, "{kind}: key order must not change cmd_id");
            let suffix = id1
                .strip_prefix(expected_prefix)
                .unwrap_or_else(|| panic!("{kind}: expected {expected_prefix}, got {id1}"));
            assert!(is_lower_hex_of_len(suffix, 16));

            let mut p_changed = p1.clone();
            p_changed.insert("expected_version".into(), json!(6));
            let (_, id_changed) =
                progress_prune_put_command_id(7, kind, "req-1", 0, short_key, p_changed);
            assert_ne!(id1, id_changed, "{kind}: distinct payload must differ");

            let (_, id_attempt) =
                progress_prune_put_command_id(7, kind, "req-1", 1, short_key, p1.clone());
            assert_ne!(id1, id_attempt, "{kind}: distinct attempt must differ");

            let (_, id_req) =
                progress_prune_put_command_id(7, kind, "req-2", 0, short_key, p1.clone());
            assert_ne!(id1, id_req, "{kind}: distinct request_id must differ");

            let (_, id_owner) =
                progress_prune_put_command_id(8, kind, "req-1", 0, short_key, p1.clone());
            assert_ne!(id1, id_owner, "{kind}: distinct owner must differ");

            for (bad_req, bad_key) in [
                ("r".repeat(250), short_key.map(str::to_owned)),
                ("请".repeat(100), short_key.map(str::to_owned)),
                ("req\0bad".to_owned(), short_key.map(str::to_owned)),
                ("req\rbad".to_owned(), short_key.map(str::to_owned)),
            ] {
                let (_, fb1) = progress_prune_put_command_id(
                    7,
                    kind,
                    &bad_req,
                    0,
                    bad_key.as_deref(),
                    p1.clone(),
                );
                let (_, fb2) = progress_prune_put_command_id(
                    7,
                    kind,
                    &bad_req,
                    0,
                    bad_key.as_deref(),
                    p1.clone(),
                );
                let other_req = format!("{bad_req}x");
                let (_, fb_other_req) = progress_prune_put_command_id(
                    7,
                    kind,
                    &other_req,
                    0,
                    bad_key.as_deref(),
                    p1.clone(),
                );
                let mut p_diff = p1.clone();
                p_diff.insert("expected_version".into(), json!(9));
                let (_, fb_diff) =
                    progress_prune_put_command_id(7, kind, &bad_req, 0, bad_key.as_deref(), p_diff);
                assert_eq!(fb1, fb2);
                assert_ne!(fb1, fb_other_req);
                assert_ne!(fb1, fb_diff);
                assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
                assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
                assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
                let rest = fb1
                    .strip_prefix(&format!("{kind}:7:0:"))
                    .unwrap_or_else(|| panic!("{kind}: bad fallback {fb1}"));
                let (req_hex, payload_hex) = rest
                    .split_once(':')
                    .unwrap_or_else(|| panic!("{kind}: missing digest separator in {fb1}"));
                assert!(is_lower_hex_of_len(req_hex, 64));
                assert!(is_lower_hex_of_len(payload_hex, 64));
            }

            let (_, fb_extreme) = progress_prune_put_command_id(
                i64::MIN,
                kind,
                &"r".repeat(250),
                usize::MAX,
                short_key,
                p1.clone(),
            );
            assert!(fb_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb_extreme.bytes().any(|b| b.is_ascii_control()));
        }

        let (_, fb_long_key) = progress_prune_put_command_id(
            7,
            "progress-prune-hist",
            "req-1",
            0,
            Some(&"s".repeat(250)),
            p1,
        );
        assert!(fb_long_key.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!fb_long_key.bytes().any(|b| b.is_ascii_control()));
    }
}
