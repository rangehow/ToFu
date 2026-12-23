//! Batched owner-scoped multi-project coordination summary endpoint
//! (`GET` / `HEAD /api/v4/project/coordination/summary`).
//!
//! Eliminates `#/world` cold-boot N+1 fan-out (`/conversations`, `/reports`,
//! `/progress`, `/assignments`, `/router`, `/router/watchdog`) by returning the
//! lightweight per-team overview needed for initial floor paint in one
//! conditional-GET round-trip. Full per-project details remain lazily loaded on
//! demand when a desk/brief/drawer is opened or targeted push invalidation fires.

use super::*;
use crate::routes::router;
use std::collections::{BTreeSet, HashMap, HashSet};

fn is_running_job_status(job: &Value) -> bool {
    let Some(status) = job
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    matches!(
        status.to_ascii_lowercase().as_str(),
        "running" | "in_progress" | "active" | "claimed"
    )
}

fn first_non_empty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn assignment_is_archived_or_reviewed(obj: &Map<String, Value>) -> bool {
    if obj
        .get("archivedByOwnerAt")
        .and_then(is_strict_int)
        .is_some_and(|v| v > 0)
        || obj.get("archivedByOwnerAt").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    let review_status = obj
        .get("review_status")
        .or_else(|| obj.get("reviewStatus"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        review_status.as_str(),
        "accepted" | "landed" | "dismissed" | "archived" | "superseded"
    )
}

fn assignment_desk_status(asgn: &Value, is_busy: bool) -> Option<&'static str> {
    if asgn.pointer("/grant/revoked").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if is_busy {
        return Some("running");
    }
    if asgn
        .get("review")
        .and_then(Value::as_object)
        .and_then(|r| r.get("decision"))
        .and_then(Value::as_str)
        .is_some()
    {
        return None;
    }
    if asgn
        .as_object()
        .is_some_and(assignment_is_archived_or_reviewed)
    {
        return None;
    }
    let exec = asgn.get("execution").and_then(Value::as_object);
    let Some(exec_obj) = exec else {
        return Some("queued");
    };
    match exec_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "running" | "in_progress" | "active" => Some("running"),
        "queued" | "pending" | "starting" => Some("queued"),
        "waiting" | "deferred" | "held" => Some("waiting"),
        "blocked" => Some("blocked"),
        "failed" | "error" | "orphaned" | "stalled" => Some("failed"),
        _ => None,
    }
}

fn worker_record_desk_status(val: &Map<String, Value>, is_busy: bool) -> Option<&'static str> {
    if is_busy {
        return Some("running");
    }
    if assignment_is_archived_or_reviewed(val) {
        return None;
    }
    match val
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "running" | "active" | "in_progress" => Some("running"),
        "queued" | "pending" | "starting" => Some("queued"),
        "waiting" | "waiting_dependencies" | "held" | "paused" => Some("waiting"),
        "blocked" => Some("blocked"),
        "failed" | "error" | "orphaned" | "stalled" => Some("failed"),
        _ => None,
    }
}

fn conversation_title_from_doc(doc: &Value) -> Option<String> {
    let obj = doc.as_object()?;
    let title = obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("title"))
        .or_else(|| obj.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(title.to_owned())
}

struct PendingDesk {
    conversation_id: String,
    assignment_id: Option<String>,
    status: &'static str,
    busy: bool,
    grant_revision: i64,
    result_revision: Option<i64>,
    turn_id: Option<String>,
    brief_preview: String,
}

struct PendingTrophy {
    assignment_id: String,
    recipient_id: String,
    result_revision: i64,
    turn_id: String,
    brief_preview: String,
}

fn build_unavailable_summary(
    kind: &'static str,
    binding: &router::CoordinationBinding,
    coordinator_title: Option<String>,
) -> Value {
    json!({
        "kind": kind,
        "coordinatorTitle": coordinator_title,
        "projectPath": binding.project_path,
        "conversationId": binding.conversation_id,
        "bindingRevision": binding.revision,
        "availability": binding.availability,
        "busy": false,
        "activeWorkers": 0,
        "failedWorkers": 0,
        "queueDepth": 0,
        "deskStatuses": [],
        "trophies": [],
        "latestReport": Value::Null,
        "progress": Value::Null,
        "waitDiagnostics": Value::Null,
        "openQuestionsCount": 0,
        "openQuestions": [],
    })
}

pub(super) async fn handle_coordination_summary(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_owner(method, path, principal, "conversations", request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };

    // 1. Enumerate every owned coordination binding (Router, Watchdog, and all projects).
    let mut all_rows: Vec<Value> = Vec::new();
    let mut after_key = String::new();
    loop {
        let rows = match router::coordination_binding_page_with_limit(
            routes,
            owner,
            &after_key,
            router::RECORD_LIST_PROTOCOL_MAX_PAGE,
        )
        .await
        {
            Ok(rows) => rows,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let count = rows.len();
        let last_key = rows
            .last()
            .and_then(|row| row.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        all_rows.extend(rows);
        if count < router::RECORD_LIST_PROTOCOL_MAX_PAGE
            || last_key.is_empty()
            || last_key == after_key
        {
            break;
        }
        after_key = last_key;
    }

    let home = router::router_home_location(routes, owner);
    let watchdog = router::watchdog_location(routes, owner);

    let mut row_items: Vec<(String, &Value)> = Vec::with_capacity(all_rows.len());
    for row in &all_rows {
        let Some(raw_proj) = row
            .get("value")
            .and_then(|v| v.get("projectPath"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let norm = normalize_project_path(raw_proj);
        if !norm.is_empty() {
            row_items.push((norm, row));
        }
    }

    let resolved_results =
        router::resolve_coordination_binding_rows_batch(routes, owner, row_items).await;
    let mut available_bindings: Vec<router::CoordinationBinding> = Vec::new();
    let mut unavailable_bindings: Vec<router::CoordinationBinding> = Vec::new();
    for res in resolved_results {
        match res {
            Ok(binding) => {
                if binding.availability == "available" && !binding.conversation_id.is_empty() {
                    available_bindings.push(binding);
                } else {
                    unavailable_bindings.push(binding);
                }
            }
            Err(_) => {
                // Skip corrupted/malformed single binding row without failing the whole overview.
            }
        }
    }

    let available_paths: Vec<String> = available_bindings
        .iter()
        .map(|b| b.project_path.clone())
        .collect();
    let q_prefix = format!("{owner}:");
    let mut busy_q = Map::new();
    busy_q.insert("user_id".to_owned(), Value::from(owner));
    busy_q.insert(
        "task_kinds".to_owned(),
        json!([
            "conversation-attempt",
            tofu_contracts::conversation_dispatch::PLANNER_JOB_KIND
        ]),
    );

    // 2. Fetch progress heads, report metadata, dispatch assignments, open questions,
    //    active worker jobs, worker assignment records, and queue depths concurrently in pipelined batches.
    let queue_depth_payloads: Vec<Map<String, Value>> = available_bindings
        .iter()
        .map(|b| {
            let mut p = Map::new();
            p.insert(
                "conv_id".to_owned(),
                Value::String(b.conversation_id.clone()),
            );
            p.insert("user_id".to_owned(), Value::from(owner));
            p
        })
        .collect();
    let queue_depths_fut = async {
        if queue_depth_payloads.is_empty() {
            return Vec::new();
        }
        match routes.query_many("queue.depth", queue_depth_payloads).await {
            Ok(rows) => rows
                .into_iter()
                .map(|v| v.get("depth").and_then(is_strict_int).unwrap_or(0).max(0) as usize)
                .collect(),
            Err(_) => vec![0usize; available_bindings.len()],
        }
    };
    let (
        progress_heads,
        report_views,
        dispatch_batches,
        questions_res,
        busy_jobs_res,
        worker_rows_res,
        queue_depths,
    ) = tokio::join!(
        read_progress_heads_batch(routes, owner, &available_bindings),
        coordinator_report_metadata_batch(routes, owner, &available_bindings),
        router::read_project_dispatch_assignments_for_office_batch(routes, owner, &available_paths),
        router::list_namespace_records(routes, owner, router::QUESTIONS_NAMESPACE, &q_prefix),
        routes.query("worker_job.active.list", busy_q),
        router::list_namespace_records(routes, owner, router::WORKER_ASSIGNMENT_NAMESPACE, ""),
        queue_depths_fut,
    );

    // 3. Build owner-scoped running conversation set.
    let mut busy_convs: HashSet<String> = HashSet::new();
    if let Ok(Value::Array(jobs)) = busy_jobs_res {
        for job in jobs {
            let job_owner = job
                .get("userId")
                .or_else(|| job.get("user_id"))
                .and_then(is_strict_int);
            if job_owner.is_some_and(|u| u != owner) {
                continue;
            }
            if !is_running_job_status(&job) {
                continue;
            }
            if let Some(cid) = job
                .get("conversationId")
                .or_else(|| job.get("conversation_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                busy_convs.insert(cid.to_owned());
            }
        }
    }

    // 4. Group owner-scoped open questions by coordinator conversationId.
    let mut questions_by_coord: HashMap<String, Vec<Value>> = HashMap::new();
    if let Ok(rows) = questions_res {
        for row in &rows {
            if let Some((cid, _gid, entry)) = parse_open_question_record(owner, row) {
                questions_by_coord.entry(cid).or_default().push(entry);
            }
        }
    }

    // 5. Index owner-scoped worker assignment rows (`project.worker.assignment.v1`).
    let mut worker_rows_by_proj: HashMap<String, Vec<Map<String, Value>>> = HashMap::new();
    let mut worker_rows_by_coord: HashMap<String, Vec<Map<String, Value>>> = HashMap::new();
    let mut archived_assignment_ids: HashSet<String> = HashSet::new();
    if let Ok(rows) = worker_rows_res {
        for row in rows {
            let Some(val) = row.get("value").and_then(Value::as_object) else {
                continue;
            };
            let row_owner = val
                .get("owner")
                .or_else(|| val.get("user_id"))
                .or_else(|| val.get("userId"))
                .and_then(is_strict_int);
            if row_owner.is_some_and(|u| u != owner) {
                continue;
            }
            if assignment_is_archived_or_reviewed(val) {
                if let Some(aid) = val
                    .get("assignment_id")
                    .or_else(|| val.get("assignmentId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    archived_assignment_ids.insert(aid.to_owned());
                }
            }
            if let Some(proj) = val
                .get("project_path")
                .or_else(|| val.get("projectPath"))
                .and_then(Value::as_str)
                .map(normalize_project_path)
                .filter(|s| !s.is_empty())
            {
                worker_rows_by_proj
                    .entry(proj)
                    .or_default()
                    .push(val.clone());
            }
            if let Some(parent) = val
                .get("parent_conversation_id")
                .or_else(|| val.get("parentConversationId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                worker_rows_by_coord
                    .entry(parent.to_owned())
                    .or_default()
                    .push(val.clone());
            }
        }
    }

    // 6. Compute seated desks + accepted trophies per available binding, and collect unique
    //    worker conversation IDs whose titles need one pipelined `conversation.get` batch.
    let mut per_binding_desks: Vec<Vec<PendingDesk>> = Vec::with_capacity(available_bindings.len());
    let mut per_binding_trophies: Vec<Vec<PendingTrophy>> =
        Vec::with_capacity(available_bindings.len());
    let mut per_binding_failed_counts: Vec<usize> = Vec::with_capacity(available_bindings.len());
    let mut title_conv_ids: BTreeSet<String> = BTreeSet::new();

    for (binding, dispatch_res) in available_bindings.iter().zip(dispatch_batches) {
        let mut desks: Vec<PendingDesk> = Vec::new();
        let mut trophies: Vec<PendingTrophy> = Vec::new();
        let mut seen_recipients: HashSet<String> = HashSet::new();
        let mut seated_convs: HashSet<String> = HashSet::new();
        let mut failed_assignment_keys: HashSet<String> = HashSet::new();
        seated_convs.insert(binding.conversation_id.clone());

        if let Ok(assignments) = dispatch_res {
            for asgn in assignments {
                let Some(aid) = asgn
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if asgn.pointer("/grant/owner").and_then(is_strict_int) != Some(owner) {
                    continue;
                }
                let req = &asgn["request"];
                if req.get("coordinatorId").and_then(Value::as_str)
                    != Some(binding.conversation_id.as_str())
                {
                    continue;
                }
                if req.pointer("/profile/mode").and_then(Value::as_str) == Some("coordinator") {
                    continue;
                }
                let recipient = req.get("recipientId").and_then(Value::as_str).unwrap_or("");
                if recipient.is_empty() {
                    continue;
                }
                let brief_preview = req
                    .get("brief")
                    .and_then(Value::as_str)
                    .map(first_non_empty_line)
                    .unwrap_or_default();

                // Accepted canonical deliveries populate the trophy shelf.
                let canonical = asgn
                    .get("canonicalDelivery")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let review_accept =
                    asgn.pointer("/review/decision").and_then(Value::as_str) == Some("accept");
                let delivered =
                    asgn.pointer("/delivery/status").and_then(Value::as_str) == Some("delivered");
                if canonical && review_accept && delivered {
                    if let (Some(turn_id), Some(result_rev)) = (
                        asgn.pointer("/execution/turnId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty()),
                        asgn.pointer("/execution/resultRevision")
                            .and_then(is_strict_int),
                    ) {
                        title_conv_ids.insert(recipient.to_owned());
                        trophies.push(PendingTrophy {
                            assignment_id: aid.to_owned(),
                            recipient_id: recipient.to_owned(),
                            result_revision: result_rev,
                            turn_id: turn_id.to_owned(),
                            brief_preview: brief_preview.clone(),
                        });
                    }
                }

                let is_busy = busy_convs.contains(recipient);
                let computed_status = if !is_busy && archived_assignment_ids.contains(aid) {
                    None
                } else {
                    assignment_desk_status(&asgn, is_busy)
                };
                if computed_status == Some("failed") {
                    failed_assignment_keys.insert(aid.to_owned());
                }

                // Newest assignment per recipient decides desk seating (rows arrive newest first).
                if !seen_recipients.insert(recipient.to_owned()) {
                    continue;
                }
                let Some(desk_status) = computed_status else {
                    continue;
                };
                if seated_convs.insert(recipient.to_owned()) {
                    title_conv_ids.insert(recipient.to_owned());
                    desks.push(PendingDesk {
                        conversation_id: recipient.to_owned(),
                        assignment_id: Some(aid.to_owned()),
                        status: desk_status,
                        busy: is_busy,
                        grant_revision: asgn
                            .pointer("/grant/revision")
                            .and_then(is_strict_int)
                            .unwrap_or(1),
                        result_revision: asgn
                            .pointer("/execution/resultRevision")
                            .and_then(is_strict_int),
                        turn_id: asgn
                            .pointer("/execution/turnId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                        brief_preview,
                    });
                }
            }
        }

        // Oldest seated assignment first (matches `model.ts` `projectTeam` seat order).
        desks.reverse();

        // Supplement with active & unreviewed-failed workers from `project.worker.assignment.v1`.
        let extra_rows = worker_rows_by_proj
            .get(&binding.project_path)
            .into_iter()
            .flatten()
            .chain(
                worker_rows_by_coord
                    .get(&binding.conversation_id)
                    .into_iter()
                    .flatten(),
            );
        for val in extra_rows {
            let worker_conv = val
                .get("worker_conversation_id")
                .or_else(|| val.get("workerConversationId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if worker_conv.is_empty() {
                continue;
            }
            let is_busy = busy_convs.contains(worker_conv);
            let Some(desk_status) = worker_record_desk_status(val, is_busy) else {
                continue;
            };
            let aid = val
                .get("assignment_id")
                .or_else(|| val.get("assignmentId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if desk_status == "failed" {
                failed_assignment_keys
                    .insert(aid.clone().unwrap_or_else(|| worker_conv.to_owned()));
            }
            if seated_convs.contains(worker_conv) {
                continue;
            }
            let brief_preview = val
                .get("title")
                .or_else(|| val.get("brief"))
                .and_then(Value::as_str)
                .map(first_non_empty_line)
                .unwrap_or_default();
            if seated_convs.insert(worker_conv.to_owned()) {
                title_conv_ids.insert(worker_conv.to_owned());
                desks.push(PendingDesk {
                    conversation_id: worker_conv.to_owned(),
                    assignment_id: aid,
                    status: desk_status,
                    busy: is_busy,
                    grant_revision: 1,
                    result_revision: None,
                    turn_id: val
                        .get("turn_id")
                        .or_else(|| val.get("turnId"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    brief_preview,
                });
            }
        }

        per_binding_desks.push(desks);
        per_binding_trophies.push(trophies);
        per_binding_failed_counts.push(failed_assignment_keys.len());
    }

    // 7. Single pipelined `conversation.get` batch for coordinator, seated
    //    worker and trophy conversation titles.
    for binding in available_bindings.iter().chain(unavailable_bindings.iter()) {
        if !binding.conversation_id.is_empty() {
            title_conv_ids.insert(binding.conversation_id.clone());
        }
    }
    let mut conv_titles: HashMap<String, String> = HashMap::new();
    if !title_conv_ids.is_empty() {
        let ids: Vec<String> = title_conv_ids.into_iter().collect();
        let payloads: Vec<Map<String, Value>> = ids
            .iter()
            .map(|cid| {
                let mut p = Map::new();
                p.insert("conv_id".to_owned(), Value::String(cid.clone()));
                p.insert("user_id".to_owned(), Value::from(owner));
                p.insert("derive_messages".to_owned(), Value::Bool(false));
                p
            })
            .collect();
        if let Ok(docs) = routes.query_many("conversation.get", payloads).await {
            for (cid, doc) in ids.into_iter().zip(docs) {
                if let Some(title) = conversation_title_from_doc(&doc) {
                    conv_titles.insert(cid, title);
                }
            }
        }
    }

    // 8. Assemble per-team summaries into `{ router, watchdog, projects }`.
    let mut router_summary: Value = Value::Null;
    let mut watchdog_summary: Value = Value::Null;
    let mut project_summaries: Vec<Value> = Vec::new();

    for ((((((binding, head_res), report_res), desks), trophies), failed_workers), queue_depth) in
        available_bindings
            .into_iter()
            .zip(progress_heads)
            .zip(report_views)
            .zip(per_binding_desks)
            .zip(per_binding_trophies)
            .zip(per_binding_failed_counts)
            .zip(queue_depths.into_iter().chain(std::iter::repeat(0)))
    {
        let kind = if binding.project_path == home {
            "router"
        } else if binding.project_path == watchdog {
            "watchdog"
        } else {
            "project"
        };
        let coordinator_title = conv_titles
            .get(&binding.conversation_id)
            .cloned()
            .filter(|s| !s.is_empty());

        let desk_json: Vec<Value> = desks
            .into_iter()
            .map(|desk| {
                let title = conv_titles
                    .get(&desk.conversation_id)
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| desk.brief_preview.clone());
                let mut row = Map::new();
                row.insert(
                    "conversationId".to_owned(),
                    Value::String(desk.conversation_id),
                );
                row.insert("title".to_owned(), Value::String(title));
                row.insert("status".to_owned(), Value::String(desk.status.to_owned()));
                row.insert("busy".to_owned(), Value::Bool(desk.busy));
                row.insert("grantRevision".to_owned(), Value::from(desk.grant_revision));
                if let Some(aid) = desk.assignment_id {
                    row.insert("assignmentId".to_owned(), Value::String(aid));
                }
                if let Some(rev) = desk.result_revision {
                    row.insert("resultRevision".to_owned(), Value::from(rev));
                }
                if let Some(tid) = desk.turn_id {
                    row.insert("turnId".to_owned(), Value::String(tid));
                }
                if !desk.brief_preview.is_empty() {
                    row.insert("briefPreview".to_owned(), Value::String(desk.brief_preview));
                }
                Value::Object(row)
            })
            .collect();

        let trophy_json: Vec<Value> = trophies
            .into_iter()
            .map(|trophy| {
                let title = conv_titles
                    .get(&trophy.recipient_id)
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| trophy.brief_preview.clone());
                json!({
                    "assignmentId": trophy.assignment_id,
                    "recipientId": trophy.recipient_id,
                    "title": title,
                    "resultRevision": trophy.result_revision,
                    "turnId": trophy.turn_id,
                })
            })
            .collect();

        let latest_report = match report_res {
            Ok(report) => {
                if let Some(latest) = report.get("latest").and_then(Value::as_object) {
                    let mut out = latest.clone();
                    out.insert(
                        "unread".to_owned(),
                        Value::Bool(
                            report
                                .get("unread")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        ),
                    );
                    Value::Object(out)
                } else {
                    Value::Null
                }
            }
            Err(_) => Value::Null,
        };

        let open_questions = questions_by_coord
            .remove(&binding.conversation_id)
            .unwrap_or_default();
        let active_question_ids: HashSet<String> = open_questions
            .iter()
            .filter_map(|q| {
                q.get("guidanceId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .collect();
        let live_assignment_ids: HashSet<String> = desk_json
            .iter()
            .filter(|d| d.get("busy").and_then(Value::as_bool).unwrap_or(false))
            .filter_map(|d| {
                d.get("assignmentId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();

        let (progress_val, wait_diagnostics_val) = match head_res {
            Ok(Some(head)) => {
                if let Some(board) = head.get("board").filter(|v| v.is_object()) {
                    let tasks = board
                        .get("tasks")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let task_keys: Vec<String> = match head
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
                            board,
                            &Map::new(),
                            false,
                        ),
                    };
                    let mut ev_rows = Vec::with_capacity(tasks.len());
                    for (task, tkey) in tasks.iter().zip(task_keys.iter()) {
                        let status = task
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("pending");
                        let blocker = task.get("blocker").and_then(Value::as_object);
                        let bkind = blocker
                            .and_then(|b| b.get("kind"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let mut ev = Map::new();
                        ev.insert("taskKey".to_owned(), Value::String(tkey.clone()));
                        ev.insert("status".to_owned(), Value::String(status.to_owned()));
                        if status == "pending" {
                            let wk = tofu_turn_lifecycle::progress::classify_pending_wait_kind(
                                task,
                                Some(&active_question_ids),
                                Some(&live_assignment_ids),
                                None,
                                None,
                            );
                            let (phase, live, failure_reason) = match wk {
                                tofu_turn_lifecycle::progress::PendingWaitKind::ReadyToDispatch => {
                                    ("ready_to_dispatch", false, None)
                                }
                                tofu_turn_lifecycle::progress::PendingWaitKind::ActiveDispatch => {
                                    ("active", true, None)
                                }
                                tofu_turn_lifecycle::progress::PendingWaitKind::OrphanedDispatch => {
                                    ("orphaned", false, Some("no_live_worker"))
                                }
                                tofu_turn_lifecycle::progress::PendingWaitKind::DanglingDecision => {
                                    ("dangling_decision", false, Some("question_not_found_or_resolved"))
                                }
                                tofu_turn_lifecycle::progress::PendingWaitKind::TerminalLimit => {
                                    ("limit", false, None)
                                }
                                tofu_turn_lifecycle::progress::PendingWaitKind::OwnerDecision
                                | tofu_turn_lifecycle::progress::PendingWaitKind::OwnerAction
                                | tofu_turn_lifecycle::progress::PendingWaitKind::ExternalResource
                                | tofu_turn_lifecycle::progress::PendingWaitKind::Dependency => {
                                    ("waiting", false, None)
                                }
                                tofu_turn_lifecycle::progress::PendingWaitKind::Unclassified => {
                                    ("idle", false, None)
                                }
                            };
                            ev.insert("phase".to_owned(), Value::String(phase.to_owned()));
                            ev.insert("waitKind".to_owned(), Value::String(wk.as_str().to_owned()));
                            ev.insert("live".to_owned(), Value::Bool(live));
                            if let Some(reason) = failure_reason {
                                ev.insert(
                                    "failureReason".to_owned(),
                                    Value::String(reason.to_owned()),
                                );
                            }
                            if bkind == "needs_owner_decision" {
                                if let Some(qid) = blocker
                                    .and_then(|b| b.get("questionId"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    ev.insert(
                                        "questionId".to_owned(),
                                        Value::String(qid.to_owned()),
                                    );
                                }
                            } else if bkind == "active_dispatch" {
                                if let Some(aid) = blocker
                                    .and_then(|b| b.get("assignmentId"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    ev.insert(
                                        "assignmentId".to_owned(),
                                        Value::String(aid.to_owned()),
                                    );
                                }
                            }
                        } else if status == "in_progress" {
                            let aid = blocker
                                .filter(|b| {
                                    b.get("kind").and_then(Value::as_str) == Some("active_dispatch")
                                })
                                .and_then(|b| b.get("assignmentId"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            if let Some(aid) = aid {
                                ev.insert("assignmentId".to_owned(), Value::String(aid.to_owned()));
                                if live_assignment_ids.contains(aid) {
                                    ev.insert(
                                        "phase".to_owned(),
                                        Value::String("active".to_owned()),
                                    );
                                    ev.insert("live".to_owned(), Value::Bool(true));
                                } else {
                                    ev.insert(
                                        "phase".to_owned(),
                                        Value::String("orphaned".to_owned()),
                                    );
                                    ev.insert(
                                        "waitKind".to_owned(),
                                        Value::String("orphaned_dispatch".to_owned()),
                                    );
                                    ev.insert("live".to_owned(), Value::Bool(false));
                                    ev.insert(
                                        "failureReason".to_owned(),
                                        Value::String("no_live_worker".to_owned()),
                                    );
                                }
                            } else {
                                let phase =
                                    tofu_turn_lifecycle::continuation::phase_for_unlinked(task);
                                ev.insert("phase".to_owned(), Value::String(phase.to_owned()));
                                ev.insert("live".to_owned(), Value::Bool(false));
                            }
                        } else {
                            ev.insert("phase".to_owned(), Value::String(status.to_owned()));
                            ev.insert("live".to_owned(), Value::Bool(false));
                        }
                        ev_rows.push(Value::Object(ev));
                    }
                    let diag = tofu_turn_lifecycle::progress::summarize_wait_diagnostics(
                        tasks,
                        Some(&ev_rows),
                        Some(&active_question_ids),
                        Some(&live_assignment_ids),
                        None,
                    )
                    .to_json();
                    let mut p = Map::new();
                    p.insert("board".to_owned(), board.clone());
                    if let Some(commitments) = head.get("commitments").filter(|v| v.is_array()) {
                        p.insert("commitments".to_owned(), commitments.clone());
                    }
                    if let Some(translation) = head.get("translation").filter(|v| v.is_object()) {
                        p.insert("translation".to_owned(), translation.clone());
                    }
                    p.insert(
                        "taskKeys".to_owned(),
                        Value::Array(task_keys.into_iter().map(Value::String).collect()),
                    );
                    p.insert("progressEvidence".to_owned(), Value::Array(ev_rows));
                    p.insert("waitDiagnostics".to_owned(), diag.clone());
                    (Value::Object(p), diag)
                } else {
                    (Value::Null, Value::Null)
                }
            }
            _ => (Value::Null, Value::Null),
        };
        let lead_busy = busy_convs.contains(&binding.conversation_id);
        let active_workers = desk_json
            .iter()
            .filter(|d| d.get("status").and_then(Value::as_str) != Some("failed"))
            .count();
        let open_questions_count = open_questions.len();

        let summary = json!({
            "kind": kind,
            "coordinatorTitle": coordinator_title,
            "projectPath": binding.project_path,
            "conversationId": binding.conversation_id,
            "bindingRevision": binding.revision,
            "availability": binding.availability,
            "busy": lead_busy,
            "activeWorkers": active_workers,
            "failedWorkers": failed_workers,
            "queueDepth": queue_depth,
            "deskStatuses": desk_json,
            "trophies": trophy_json,
            "latestReport": latest_report,
            "progress": progress_val,
            "waitDiagnostics": wait_diagnostics_val,
            "openQuestionsCount": open_questions_count,
            "openQuestions": open_questions,
        });

        match kind {
            "router" => router_summary = summary,
            "watchdog" => watchdog_summary = summary,
            _ => project_summaries.push(summary),
        }
    }

    for binding in unavailable_bindings {
        let kind = if binding.project_path == home {
            "router"
        } else if binding.project_path == watchdog {
            "watchdog"
        } else {
            "project"
        };
        let coordinator_title = conv_titles
            .get(&binding.conversation_id)
            .cloned()
            .filter(|s| !s.is_empty());
        let summary = build_unavailable_summary(kind, &binding, coordinator_title);
        match kind {
            "router" => {
                if router_summary.is_null() {
                    router_summary = summary;
                }
            }
            "watchdog" => {
                if watchdog_summary.is_null() {
                    watchdog_summary = summary;
                }
            }
            _ => project_summaries.push(summary),
        }
    }

    project_summaries.sort_by(|a, b| {
        let pa = a.get("projectPath").and_then(Value::as_str).unwrap_or("");
        let pb = b.get("projectPath").and_then(Value::as_str).unwrap_or("");
        pa.cmp(pb)
    });

    let payload = json!({
        "router": router_summary,
        "watchdog": watchdog_summary,
        "projects": project_summaries,
    });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    struct SummaryTestStore {
        bindings: Vec<Value>,
        convs: HashMap<String, Value>,
        reports: HashMap<String, Value>,
        turns: HashMap<(String, String), Value>,
        progress: HashMap<String, Value>,
        dispatch_assignments: HashMap<String, Vec<Value>>,
        questions: Vec<Value>,
        active_jobs: Vec<Value>,
        worker_assignments: Vec<Value>,
        queue_depths: HashMap<String, i64>,
    }

    impl SummaryTestStore {
        fn empty() -> Self {
            Self {
                bindings: Vec::new(),
                convs: HashMap::new(),
                reports: HashMap::new(),
                turns: HashMap::new(),
                progress: HashMap::new(),
                dispatch_assignments: HashMap::new(),
                questions: Vec::new(),
                active_jobs: Vec::new(),
                worker_assignments: Vec::new(),
                queue_depths: HashMap::new(),
            }
        }
    }

    impl ApiStoragePort for SummaryTestStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let after = payload
                        .get("after_key")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let source = if ns == COORDINATION_NAMESPACE {
                        &self.bindings
                    } else if ns == router::QUESTIONS_NAMESPACE {
                        &self.questions
                    } else if ns == router::WORKER_ASSIGNMENT_NAMESPACE {
                        &self.worker_assignments
                    } else {
                        return Ok(Value::Array(Vec::new()));
                    };
                    let mut matched: Vec<Value> = source
                        .iter()
                        .filter(|row| {
                            let k = row.get("key").and_then(Value::as_str).unwrap_or("");
                            k.starts_with(prefix) && k > after
                        })
                        .cloned()
                        .collect();
                    matched.sort_by(|a, b| {
                        a["key"]
                            .as_str()
                            .unwrap_or("")
                            .cmp(b["key"].as_str().unwrap_or(""))
                    });
                    Ok(Value::Array(matched))
                }
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    if ns == REPORT_HEAD_NAMESPACE {
                        return Ok(self.reports.get(key).cloned().unwrap_or(Value::Null));
                    }
                    if ns == PROGRESS_HEAD_NAMESPACE {
                        return Ok(self.progress.get(key).cloned().unwrap_or(Value::Null));
                    }
                    if ns == DISPATCH_LEGACY_NAMESPACE {
                        // Decode by matching owner+project hash key.
                        for (proj, rows) in &self.dispatch_assignments {
                            let uid = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                            let expected = format!("{uid}:{}", sha256_hex(proj.as_bytes()));
                            if expected == key {
                                return Ok(json!({
                                    "version": 1,
                                    "value": { "assignments": rows }
                                }));
                            }
                        }
                    }
                    Ok(Value::Null)
                }
                "conversation.get" => {
                    let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    Ok(self.convs.get(cid).cloned().unwrap_or(Value::Null))
                }
                "turn.get" => {
                    let cid = payload
                        .get("conversation_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let tid = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .turns
                        .get(&(cid.to_owned(), tid.to_owned()))
                        .cloned()
                        .unwrap_or(Value::Null))
                }
                "project.dispatch.get" => Ok(Value::Null),
                "worker_job.active.list" => Ok(Value::Array(self.active_jobs.clone())),
                "queue.depth" => {
                    let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    let depth = self.queue_depths.get(cid).copied().unwrap_or(0);
                    Ok(json!({ "depth": depth }))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn auth_for(owner_id: i64, scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: format!("sess-{owner_id}"),
            name: format!("owner-{owner_id}"),
            scopes: scopes
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    async fn read_body_json(resp: Response<BoxBody>) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn summary_enforces_auth_and_conversations_scope() {
        let routes = NativeRoutes::with_store(Arc::new(SummaryTestStore::empty()));
        let headers = HeaderMap::new();

        let unauth = handle_coordination_summary(
            &routes,
            &Method::GET,
            "/api/v4/project/coordination/summary",
            &headers,
            None,
            "req-1",
        )
        .await;
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let no_scope = auth_for(1, &["chat"]);
        let forbidden = handle_coordination_summary(
            &routes,
            &Method::GET,
            "/api/v4/project/coordination/summary",
            &headers,
            Some(&no_scope),
            "req-2",
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn summary_handles_empty_owner_cleanly() {
        let routes = NativeRoutes::with_store(Arc::new(SummaryTestStore::empty()));
        let headers = HeaderMap::new();
        let owner = auth_for(1, &["conversations"]);

        let resp = handle_coordination_summary(
            &routes,
            &Method::GET,
            "/api/v4/project/coordination/summary",
            &headers,
            Some(&owner),
            "req-empty",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_body_json(resp).await;
        assert!(body["data"]["router"].is_null());
        assert!(body["data"]["watchdog"].is_null());
        assert_eq!(body["data"]["projects"], json!([]));
    }

    #[tokio::test]
    async fn summary_batches_multi_project_state_and_isolates_owners() {
        let mut store = SummaryTestStore::empty();
        let routes_probe = NativeRoutes::with_store(Arc::new(SummaryTestStore::empty()));
        let owner1_router = router::router_home_location(&routes_probe, 1);
        let owner1_watchdog = router::watchdog_location(&routes_probe, 1);

        let add_binding = |store: &mut SummaryTestStore, owner: i64, proj: &str, conv: &str| {
            let key = format!("{owner}:{}", sha256_hex(proj.as_bytes()));
            store.bindings.push(json!({
                "key": key,
                "version": 2,
                "value": {
                    "user_id": owner,
                    "projectPath": proj,
                    "conversationId": conv,
                }
            }));
            store.convs.insert(
                conv.to_owned(),
                json!({
                    "metadata": {
                        "id": conv,
                        "title": format!("Lead {conv}"),
                        "settings": { "projectPath": proj }
                    }
                }),
            );
        };

        // Seed owner 1: router + watchdog + 9 projects.
        add_binding(&mut store, 1, &owner1_router, "coord-router-1");
        add_binding(&mut store, 1, &owner1_watchdog, "coord-watchdog-1");
        for i in 1..=9 {
            let proj = format!("/workspace/proj-{i:02}");
            let conv = format!("coord-proj-{i:02}");
            add_binding(&mut store, 1, &proj, &conv);

            // Seed progress board for each project.
            let pkey = progress_head_key(1, &proj);
            store.progress.insert(
                pkey,
                json!({
                    "version": 1,
                    "value": {
                        "scope": {
                            "owner": 1,
                            "projectPath": proj,
                            "coordinatorId": conv,
                            "bindingRevision": 2,
                        },
                        "board": {
                            "revision": i,
                            "updatedAt": 1_700_000_000_000i64 + i as i64,
                            "summary": format!("Summary {i}"),
                            "tasks": [
                                { "title": format!("Task {i}"), "status": "in_progress" }
                            ]
                        },
                        "commitments": []
                    }
                }),
            );

            // Seed unread report for odd projects.
            if i % 2 == 1 {
                let rkey = report_head_key(1, &proj);
                let tid = format!("turn-report-{i}");
                store.reports.insert(
                    rkey,
                    json!({
                        "version": 1,
                        "value": {
                            "scope": {
                                "owner": 1,
                                "projectPath": proj,
                                "coordinatorId": conv,
                                "bindingRevision": 2,
                            },
                            "latest": {
                                "turnId": tid,
                                "ordinal": 5,
                                "title": format!("Report {i}"),
                                "kind": "delivery",
                                "createdAt": 1_700_000_010_000i64 + i as i64,
                            },
                            "readOrdinal": 4
                        }
                    }),
                );
                store.turns.insert(
                    (conv.clone(), tid.clone()),
                    json!({
                        "conversationId": conv,
                        "turnId": tid,
                        "actor": "assistant",
                        "ordinal": 5,
                        "kind": "coordinator_report.delivery"
                    }),
                );
            }
        }

        // Seed 1 busy worker desk + 1 accepted trophy on proj-01.
        store.convs.insert(
            "worker-alpha".to_owned(),
            json!({
                "metadata": { "id": "worker-alpha", "title": "[ENG] Build batch endpoint" }
            }),
        );
        store.convs.insert(
            "worker-trophy".to_owned(),
            json!({
                "metadata": { "id": "worker-trophy", "title": "[QA] Shipped check" }
            }),
        );
        store.active_jobs.push(json!({
            "user_id": 1,
            "conversation_id": "worker-alpha",
            "task_id": "conversation-attempt:att-1",
            "status": "running"
        }));
        // Another owner's running job must be ignored.
        store.active_jobs.push(json!({
            "user_id": 2,
            "conversation_id": "coord-proj-02",
            "task_id": "conversation-attempt:att-other",
            "status": "running"
        }));
        store.dispatch_assignments.insert(
            "/workspace/proj-01".to_owned(),
            vec![
                json!({
                    "id": "asgn-live-1",
                    "grant": { "owner": 1, "revision": 3, "revoked": false },
                    "request": {
                        "coordinatorId": "coord-proj-01",
                        "recipientId": "worker-alpha",
                        "brief": "Build batch endpoint",
                        "profile": { "mode": "project" }
                    },
                    "execution": { "status": "running", "turnId": "t-live", "resultRevision": 1 }
                }),
                json!({
                    "id": "asgn-done-1",
                    "canonicalDelivery": true,
                    "grant": { "owner": 1, "revision": 1, "revoked": false },
                    "request": {
                        "coordinatorId": "coord-proj-01",
                        "recipientId": "worker-trophy",
                        "brief": "Shipped check",
                        "profile": { "mode": "project" }
                    },
                    "execution": { "status": "completed", "turnId": "t-win", "resultRevision": 4 },
                    "review": { "decision": "accept" },
                    "delivery": { "status": "delivered" }
                }),
            ],
        );

        // Seed 1 open question for owner 1 and 1 for owner 2 (must never leak to owner 1).
        store.questions.push(json!({
            "key": "1:q-1",
            "value": {
                "owner": 1,
                "coordinatorId": "coord-proj-01",
                "guidanceId": "g-1",
                "turnId": "t-q1",
                "ordinal": 3,
                "blocking": true,
                "question": "Approve rollout?",
                "status": "open",
                "createdAt": 1_700_000_020_000i64
            }
        }));
        store.questions.push(json!({
            "key": "2:q-secret",
            "value": {
                "owner": 2,
                "coordinatorId": "coord-secret",
                "guidanceId": "g-secret",
                "turnId": "t-qs",
                "blocking": true,
                "question": "Secret owner 2 question",
                "status": "open"
            }
        }));

        // Seed owner 2 project (must never leak to owner 1).
        add_binding(&mut store, 2, "/workspace/owner2-secret", "coord-secret");

        let routes = NativeRoutes::with_store(Arc::new(store));
        let headers = HeaderMap::new();
        let owner1 = auth_for(1, &["conversations"]);

        let resp = handle_coordination_summary(
            &routes,
            &Method::GET,
            "/api/v4/project/coordination/summary",
            &headers,
            Some(&owner1),
            "req-multi",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_body_json(resp).await;
        let data = &body["data"];

        assert_eq!(data["router"]["conversationId"], "coord-router-1");
        assert_eq!(data["router"]["coordinatorTitle"], "Lead coord-router-1");
        assert_eq!(data["watchdog"]["conversationId"], "coord-watchdog-1");
        assert_eq!(
            data["watchdog"]["coordinatorTitle"],
            "Lead coord-watchdog-1"
        );
        let projects = data["projects"].as_array().expect("projects array");
        assert_eq!(projects.len(), 9);
        assert!(
            projects
                .iter()
                .all(|p| p["projectPath"] != "/workspace/owner2-secret"),
            "owner 2 project leaked into owner 1 summary"
        );

        let p1 = &projects[0];
        assert_eq!(p1["projectPath"], "/workspace/proj-01");
        assert_eq!(p1["coordinatorTitle"], "Lead coord-proj-01");
        assert_eq!(p1["activeWorkers"], 1);
        assert_eq!(p1["deskStatuses"][0]["conversationId"], "worker-alpha");
        assert_eq!(p1["deskStatuses"][0]["title"], "[ENG] Build batch endpoint");
        assert_eq!(p1["deskStatuses"][0]["status"], "running");
        assert_eq!(p1["deskStatuses"][0]["busy"], true);
        assert_eq!(p1["trophies"][0]["assignmentId"], "asgn-done-1");
        assert_eq!(p1["trophies"][0]["title"], "[QA] Shipped check");
        assert_eq!(p1["latestReport"]["title"], "Report 1");
        assert_eq!(p1["latestReport"]["unread"], true);
        assert_eq!(p1["progress"]["board"]["revision"], 1);
        assert_eq!(p1["openQuestionsCount"], 1);
        assert_eq!(p1["openQuestions"][0]["guidanceId"], "g-1");

        // Owner 2's job for coord-proj-02 must NOT mark owner 1's proj-02 busy.
        let p2 = &projects[1];
        assert_eq!(p2["projectPath"], "/workspace/proj-02");
        assert_eq!(p2["busy"], false);
        assert!(p2["latestReport"].is_null());

        // Owner 2 sees only its own project and zero owner 1 projects.
        let owner2 = auth_for(2, &["conversations"]);
        let resp2 = handle_coordination_summary(
            &routes,
            &Method::GET,
            "/api/v4/project/coordination/summary",
            &headers,
            Some(&owner2),
            "req-owner2",
        )
        .await;
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2 = read_body_json(resp2).await;
        assert!(body2["data"]["router"].is_null());
        let projects2 = body2["data"]["projects"]
            .as_array()
            .expect("owner2 projects");
        assert_eq!(projects2.len(), 1);
        assert_eq!(projects2[0]["projectPath"], "/workspace/owner2-secret");
        assert_eq!(projects2[0]["openQuestionsCount"], 1);
        assert_eq!(projects2[0]["openQuestions"][0]["guidanceId"], "g-secret");
    }

    #[tokio::test]
    async fn summary_reports_coordinator_title_and_null_when_unavailable_or_unbound() {
        let mut store = SummaryTestStore::empty();
        let routes_probe = NativeRoutes::with_store(Arc::new(SummaryTestStore::empty()));
        let owner1_router = router::router_home_location(&routes_probe, 1);
        let titled_proj = "/workspace/titled-proj";
        let missing_proj = "/workspace/missing-proj";
        let unbound_proj = "/workspace/unbound-proj";

        // Router home with a readable conversation title.
        store.bindings.push(json!({
            "key": format!("1:{}", sha256_hex(owner1_router.as_bytes())),
            "version": 1,
            "value": { "user_id": 1, "projectPath": owner1_router, "conversationId": "coord-router" }
        }));
        store.convs.insert(
            "coord-router".to_owned(),
            json!({ "metadata": { "id": "coord-router", "title": "Global Router Home", "settings": { "projectPath": owner1_router } } }),
        );
        // A project with a title.
        store.bindings.push(json!({
            "key": format!("1:{}", sha256_hex(titled_proj.as_bytes())),
            "version": 2,
            "value": { "user_id": 1, "projectPath": titled_proj, "conversationId": "coord-titled" }
        }));
        store.convs.insert(
            "coord-titled".to_owned(),
            json!({ "metadata": { "id": "coord-titled", "title": "Feishu Tasks Lead", "settings": { "projectPath": titled_proj } } }),
        );
        // A project whose conversation document is missing (unavailable, title null).
        store.bindings.push(json!({
            "key": format!("1:{}", sha256_hex(missing_proj.as_bytes())),
            "version": 3,
            "value": { "user_id": 1, "projectPath": missing_proj, "conversationId": "coord-missing" }
        }));
        // A project with an empty conversation id (unbound, title null).
        store.bindings.push(json!({
            "key": format!("1:{}", sha256_hex(unbound_proj.as_bytes())),
            "version": 1,
            "value": { "user_id": 1, "projectPath": unbound_proj, "conversationId": "" }
        }));

        let routes = NativeRoutes::with_store(Arc::new(store));
        let headers = HeaderMap::new();
        let owner1 = auth_for(1, &["conversations"]);
        let resp = handle_coordination_summary(
            &routes,
            &Method::GET,
            "/api/v4/project/coordination/summary",
            &headers,
            Some(&owner1),
            "req-titles",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_body_json(resp).await;
        let data = &body["data"];
        assert_eq!(data["router"]["coordinatorTitle"], "Global Router Home");
        let projects = data["projects"].as_array().expect("projects");
        let by_path = |p: &str| {
            projects
                .iter()
                .find(|row| row["projectPath"] == p)
                .unwrap_or_else(|| panic!("missing project {p}"))
        };
        assert_eq!(
            by_path(titled_proj)["coordinatorTitle"],
            "Feishu Tasks Lead"
        );
        assert!(by_path(missing_proj)["coordinatorTitle"].is_null());
        assert_eq!(by_path(missing_proj)["availability"], "unavailable");
        assert!(by_path(unbound_proj)["coordinatorTitle"].is_null());
        assert_eq!(by_path(unbound_proj)["availability"], "unbound");
    }

    #[tokio::test]
    async fn coordination_summary_projects_wait_diagnostics_and_pending_evidence() {
        let mut store = SummaryTestStore::empty();
        let proj = "/workspace/proj-waits";
        let conv = "coord-waits";
        let bkey = format!("1:{}", sha256_hex(proj.as_bytes()));
        store.bindings.push(json!({
            "key": bkey,
            "version": 1,
            "value": { "user_id": 1, "projectPath": proj, "conversationId": conv }
        }));
        store.convs.insert(
            conv.to_owned(),
            json!({ "metadata": { "id": conv, "title": "Waits Lead", "settings": { "projectPath": proj } } }),
        );
        store.questions.push(json!({
            "key": "1:q-real",
            "value": {
                "owner": 1,
                "coordinatorId": conv,
                "guidanceId": "g-real-1",
                "turnId": "t-q1",
                "ordinal": 2,
                "blocking": true,
                "question": "Keep 4 GPUs?",
                "status": "open",
                "createdAt": 1_700_000_000_000i64
            }
        }));
        let pkey = progress_head_key(1, proj);
        store.progress.insert(
            pkey,
            json!({
                "version": 1,
                "value": {
                    "scope": { "owner": 1, "projectPath": proj, "coordinatorId": conv, "bindingRevision": 1 },
                    "taskKeys": ["k1", "k2", "k3", "k4", "k5", "k6"],
                    "board": {
                        "revision": 4,
                        "updatedAt": 1_700_000_010_000i64,
                        "summary": "Mixed pending states",
                        "tasks": [
                            { "title": "Ready step", "status": "pending", "blocker": { "kind": "next_action", "action": "Run bench" } },
                            { "title": "Real decision", "status": "pending", "blocker": { "kind": "needs_owner_decision", "questionId": "g-real-1", "question": "Keep 4 GPUs?" } },
                            { "title": "Dangling decision", "status": "pending", "blocker": { "kind": "needs_owner_decision", "questionId": "missing-qid", "question": "Ghost question" } },
                            { "title": "GPU wait", "status": "pending", "blocker": { "kind": "needs_external_resource", "resource": "GPU 0", "check": "nvidia-smi" } },
                            { "title": "Hard limit", "status": "pending", "blocker": { "kind": "needs_external_resource", "resource": "Archived DB", "check": "access", "unavailable": true, "limit": "Deleted upstream" } },
                            { "title": "Zombie dispatch", "status": "pending", "blocker": { "kind": "active_dispatch", "assignmentId": "asgn-dead" } }
                        ]
                    }
                }
            }),
        );

        let routes = NativeRoutes::with_store(Arc::new(store));
        let headers = HeaderMap::new();
        let owner1 = auth_for(1, &["conversations"]);
        let resp = handle_coordination_summary(
            &routes,
            &Method::GET,
            "/api/v4/project/coordination/summary",
            &headers,
            Some(&owner1),
            "req-waits",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_body_json(resp).await;
        let p = &body["data"]["projects"][0];
        let diag = &p["waitDiagnostics"];
        assert_eq!(diag["readyToDispatch"], 1);
        assert_eq!(diag["ownerDecision"], 1);
        assert_eq!(diag["danglingDecision"], 1);
        assert_eq!(diag["externalResource"], 1);
        assert_eq!(diag["terminalLimit"], 1);
        assert_eq!(diag["orphanedDispatch"], 1);
        assert_eq!(diag["actionableReviveCount"], 4);

        let pe = p["progress"]["progressEvidence"]
            .as_array()
            .expect("evidence array");
        assert_eq!(pe.len(), 6);
        assert_eq!(pe[0]["waitKind"], "ready_to_dispatch");
        assert_eq!(pe[1]["waitKind"], "owner_decision");
        assert_eq!(pe[1]["phase"], "waiting");
        assert_eq!(pe[2]["waitKind"], "dangling_decision");
        assert_eq!(pe[2]["phase"], "dangling_decision");
        assert_eq!(pe[3]["waitKind"], "external_resource");
        assert_eq!(pe[4]["waitKind"], "terminal_limit");
        assert_eq!(pe[4]["phase"], "limit");
        assert_eq!(pe[5]["waitKind"], "orphaned_dispatch");
        assert_eq!(pe[5]["phase"], "orphaned");
    }

    #[tokio::test]
    async fn summary_surfaces_unreviewed_failed_workers_and_queue_depth() {
        let mut store = SummaryTestStore::empty();
        let proj = "/workspace/proj-failures";
        let conv = "coord-failures";
        let bkey = format!("1:{}", sha256_hex(proj.as_bytes()));
        store.bindings.push(json!({
            "key": bkey,
            "version": 1,
            "value": { "user_id": 1, "projectPath": proj, "conversationId": conv }
        }));
        store.convs.insert(
            conv.to_owned(),
            json!({ "metadata": { "id": conv, "title": "Failures Lead", "settings": { "projectPath": proj } } }),
        );
        store.queue_depths.insert(conv.to_owned(), 17);
        store.active_jobs.push(json!({
            "user_id": 1,
            "conversation_id": "worker-live",
            "task_id": "conversation-attempt:att-live",
            "status": "running"
        }));
        store.dispatch_assignments.insert(
            proj.to_owned(),
            vec![
                json!({
                    "id": "asgn-live",
                    "grant": { "owner": 1, "revision": 1, "revoked": false },
                    "request": {
                        "coordinatorId": conv,
                        "recipientId": "worker-live",
                        "brief": "Live work",
                        "profile": { "mode": "project" }
                    },
                    "execution": { "status": "running" }
                }),
                json!({
                    "id": "asgn-failed-dispatch",
                    "grant": { "owner": 1, "revision": 1, "revoked": false },
                    "request": {
                        "coordinatorId": conv,
                        "recipientId": "worker-fail-1",
                        "brief": "Failed dispatch worker",
                        "profile": { "mode": "project" }
                    },
                    "execution": { "status": "failed" }
                }),
                json!({
                    "id": "asgn-dismissed",
                    "grant": { "owner": 1, "revision": 1, "revoked": false },
                    "request": {
                        "coordinatorId": conv,
                        "recipientId": "worker-dismissed",
                        "brief": "Dismissed failure also in dispatch",
                        "profile": { "mode": "project" }
                    },
                    "execution": { "status": "failed" }
                }),
            ],
        );
        store.worker_assignments.push(json!({
            "key": "1:asgn-failed-rec",
            "version": 1,
            "value": {
                "owner": 1,
                "assignment_id": "asgn-failed-rec",
                "worker_conversation_id": "worker-fail-2",
                "parent_conversation_id": conv,
                "project_path": proj,
                "title": "Failed worker assignment",
                "status": "failed"
            }
        }));
        store.worker_assignments.push(json!({
            "key": "1:asgn-dismissed",
            "version": 2,
            "value": {
                "owner": 1,
                "assignment_id": "asgn-dismissed",
                "worker_conversation_id": "worker-dismissed",
                "parent_conversation_id": conv,
                "project_path": proj,
                "title": "Dismissed failure",
                "status": "failed",
                "review_status": "dismissed"
            }
        }));

        let routes = NativeRoutes::with_store(Arc::new(store));
        let owner1 = auth_for(1, &["conversations"]);
        let resp = handle_coordination_summary(
            &routes,
            &Method::GET,
            "/api/v4/project/coordination/summary",
            &HeaderMap::new(),
            Some(&owner1),
            "req-fail",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_body_json(resp).await;
        let p = &body["data"]["projects"][0];
        assert_eq!(p["queueDepth"], json!(17));
        assert_eq!(p["activeWorkers"], json!(1));
        assert_eq!(p["failedWorkers"], json!(2));
        let desks = p["deskStatuses"].as_array().unwrap();
        assert_eq!(desks.len(), 3);
        let failed_ids: Vec<&str> = desks
            .iter()
            .filter(|d| d["status"] == "failed")
            .filter_map(|d| d["conversationId"].as_str())
            .collect();
        assert_eq!(failed_ids, vec!["worker-fail-1", "worker-fail-2"]);
    }
}
