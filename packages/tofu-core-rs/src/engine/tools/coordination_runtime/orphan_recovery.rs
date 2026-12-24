//! Orphaned delegated worker reconciliation and queued-turn checks.

use super::*;

/// Fail-closed check for queued turns on `conv_id`: returns `Err` on any
/// storage failure or unexpected response shape so callers never mistake an
/// unavailable queue for an empty one.
pub(in crate::engine::tools) fn has_queued_turn_or_skip(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
) -> Result<bool, String> {
    if conv_id.is_empty() {
        return Ok(false);
    }
    let raw = client
        .query(
            "queue.list",
            json!({"user_id": owner, "conv_id": conv_id}).as_object(),
            None,
            None,
        )
        .map_err(|e| e.diagnostic())?;
    match raw {
        Value::Array(items) => Ok(!items.is_empty()),
        Value::Object(obj) => obj
            .get("items")
            .and_then(Value::as_array)
            .map(|items| !items.is_empty())
            .ok_or_else(|| "unexpected queue.list object shape".to_owned()),
        other => Err(format!("unexpected queue.list response shape: {other}")),
    }
}

pub(in crate::engine::tools) fn load_dispatchable_conversation_ids(
    client: &StorageV2Client,
    owner: u64,
    now_ms: u64,
) -> Result<HashSet<String>, String> {
    // Protocol cap from `contracts/tofudb_ir_v1.json` (`MAX_DISPATCHABLE_ATTEMPTS_PER_QUERY`).
    const DISPATCHABLE_PAGE_LIMIT: usize = 32;
    let raw = client
        .query(
            "turn.attempt.dispatchable.list",
            json!({
                "created_before_ms": now_ms.saturating_add(1),
                "limit": DISPATCHABLE_PAGE_LIMIT,
            })
            .as_object(),
            None,
            None,
        )
        .map_err(|e| e.diagnostic())?;
    let rows = raw
        .as_array()
        .ok_or_else(|| "unexpected turn.attempt.dispatchable.list response shape".to_owned())?;
    if rows.len() >= DISPATCHABLE_PAGE_LIMIT {
        return Err("turn.attempt.dispatchable.list reached protocol page cap".to_owned());
    }
    let mut convs = HashSet::new();
    for row in rows {
        let row_owner = row
            .get("ownerUserId")
            .or_else(|| row.get("userId"))
            .and_then(Value::as_u64);
        if row_owner != Some(owner) {
            continue;
        }
        if let Some(cid) = row
            .pointer("/attempt/conversationId")
            .or_else(|| row.get("conversationId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            convs.insert(cid.to_owned());
        }
    }
    Ok(convs)
}

pub(in crate::engine::tools) fn assignment_scope_from_doc(
    doc: &Value,
    assignment_id: &str,
    parent_conv_id: &str,
) -> Value {
    json!({
        "assignmentId": assignment_id,
        "parentConversationId": parent_conv_id,
        "projectPath": doc["project_path"].as_str().unwrap_or(""),
        "workspace": doc["workspace"].as_str().unwrap_or(""),
        "branch": doc["branch"],
        "baseCommit": doc["base_commit"],
        "title": doc["title"].as_str().unwrap_or(assignment_id),
    })
}

/// Deterministic Board <-> Live Worker liveness reconciliation.
///
/// Scans all owned `project.worker.assignment.v1` records (including legacy
/// unprefixed `asgn-*` keys via `list_owned_assignments`) in a single snapshot:
/// 1. Cross-checks `"running"` and `"pending"` records against authoritative
///    live execution (`worker_job.active.list`, `ActiveTurnRegistry`,
///    fail-closed `queue.list`, and `turn.attempt.get`). Skips mid-launch
///    `"pending"` rows with empty `attempt_id` and unbound `"pending"` attempts
///    awaiting the dispatchable backstop; settles truly orphaned rows.
/// 2. Re-drives deterministic idempotent parent wakes (`worker-wake:...`) for
///    terminal assignments whose `parent_notified_status` was not yet stamped.
/// 3. Advances stranded `"waiting_dependencies"` rows (including blocking on
///    verified missing prerequisites) and recovers stale `"launching"` rows
///    past `WORKER_LEASE_MS` whose worker conversation was never created.
pub fn reconcile_orphaned_delegated_workers(
    client: &StorageV2Client,
    owner: u64,
    data_root: &Path,
    active_registry: Option<&ActiveTurnRegistry>,
) -> usize {
    if owner == 0 {
        return 0;
    }
    let active_jobs = match list_active_conversation_jobs(client, owner, None) {
        Ok(jobs) => jobs,
        Err(_) => return 0,
    };
    let mut live_tasks: HashSet<String> = HashSet::new();
    let mut live_convs: HashSet<String> = HashSet::new();
    for job in &active_jobs {
        // Every row in `worker_job.active.list` is non-terminal: `queued` (fresh
        // dispatch awaiting its first claim), `running` (claimed executor), or
        // `suspended` (parked by `worker_job.defer` after its execution returned
        // without committing a terminal state, e.g. `terminal_committed=false`
        // in `execute_job`, while the bound Turn/attempt stays `running` by
        // design). A suspended job is waiting, queue-owned execution — it will
        // be reclaimed and resumed — so it names live work for its task and
        // conversation; only when no queued, running, or suspended job remains
        // may reconciliation settle the assignment.
        if let Some(tid) = job["taskId"]
            .as_str()
            .or_else(|| job["task_id"].as_str())
            .filter(|s| !s.is_empty())
        {
            live_tasks.insert(tid.to_owned());
        }
        if let Some(cid) = job["conversationId"]
            .as_str()
            .or_else(|| job["conversation_id"].as_str())
            .or_else(|| job["payload"]["conversationId"].as_str())
            .filter(|s| !s.is_empty())
        {
            live_convs.insert(cid.to_owned());
        }
    }

    if let Some(reg) = active_registry {
        for active in reg.list_owned(owner) {
            if let Some(tid) = active["taskId"]
                .as_str()
                .or_else(|| active["task_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                live_tasks.insert(tid.to_owned());
            }
            if let Some(cid) = active["conversationId"]
                .as_str()
                .or_else(|| active["conversation_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                live_convs.insert(cid.to_owned());
            }
        }
    }

    let rows = match list_owned_assignments(client, owner) {
        Ok(rows) => rows,
        Err(err) => {
            eprintln!(
                "reconcile_orphaned_delegated_workers: list_owned_assignments failed for owner={owner}: {err}"
            );
            return 0;
        }
    };
    let mut snapshot = AssignmentSnapshot::from_rows(rows);
    let now_ms = now_unix_ms();
    let mut dispatchable_cache: Option<Result<HashSet<String>, String>> = None;
    let mut reconciled = 0usize;
    let mut phase1_settled: HashSet<String> = HashSet::new();
    let row_count = snapshot.rows.len();

    // Phase 1: reconcile `running` and `pending` assignments against live execution.
    for idx in 0..row_count {
        let Some(doc) = snapshot.rows.get(idx).map(|r| r.doc.clone()) else {
            continue;
        };
        let status = doc["status"].as_str().unwrap_or("");
        if !matches!(status, "running" | "pending") {
            continue;
        }
        let Some(assignment_id) = doc["assignment_id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(parent_conv_id) = doc["parent_conversation_id"]
            .as_str()
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let worker_conv_id = doc["worker_conversation_id"].as_str().unwrap_or("");
        let attempt_id = doc["attempt_id"].as_str().unwrap_or("");
        let task_id = doc["task_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if attempt_id.is_empty() {
                    String::new()
                } else {
                    format!("conversation-attempt:{attempt_id}")
                }
            });

        // Authoritative live check: active worker job OR active in-process turn.
        let job_live = (!task_id.is_empty() && live_tasks.contains(&task_id))
            || (!worker_conv_id.is_empty() && live_convs.contains(worker_conv_id));
        if job_live {
            continue;
        }

        if attempt_id.is_empty() {
            if worker_conv_id.is_empty() {
                continue;
            }
            if status == "pending"
                && is_pending_mid_launch(&doc, parent_conv_id, now_ms, &live_tasks, &live_convs)
            {
                continue;
            }
            let dispatchable = dispatchable_cache
                .get_or_insert_with(|| load_dispatchable_conversation_ids(client, owner, now_ms));
            match dispatchable {
                Ok(convs) if convs.contains(worker_conv_id) => continue,
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping assignment={assignment_id}; dispatchable check failed: {err}"
                    );
                    continue;
                }
                Ok(_) => {}
            }
        }

        // Fail-closed check for a queued turn waiting to drain on `worker_conv_id`.
        if !worker_conv_id.is_empty() {
            match has_queued_turn_or_skip(client, owner, worker_conv_id) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping assignment={assignment_id} conv={worker_conv_id}; queue.list failed: {err}"
                    );
                    continue;
                }
            }
        }

        // Inspect actual attempt terminal status/error when available.
        let (terminal_status, reason, final_content) = if !attempt_id.is_empty() {
            match client.query(
                "turn.attempt.get",
                json!({
                    "user_id": owner,
                    "attempt_id": attempt_id,
                    "include_execution_config": false,
                })
                .as_object(),
                None,
                None,
            ) {
                Ok(att) if att.is_object() => {
                    let att_st = att["status"].as_str().unwrap_or("");
                    let att_task_id = att["taskId"]
                        .as_str()
                        .or_else(|| att["task_id"].as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if !att_task_id.is_empty() && live_tasks.contains(att_task_id) {
                        continue;
                    }
                    // An accepted, unbound `pending` attempt awaits the
                    // `turn.attempt.dispatchable.list` backstop; do not kill it.
                    if att_st == "pending" && att_task_id.is_empty() {
                        continue;
                    }
                    let err_detail = att
                        .pointer("/error/detail")
                        .or_else(|| att.pointer("/error/message"))
                        .or_else(|| att.pointer("/error/code"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let err_code = att
                        .pointer("/error/code")
                        .or_else(|| att.pointer("/error/kind"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let lower_err = format!(
                        "{} {}",
                        err_code.to_ascii_lowercase(),
                        err_detail.to_ascii_lowercase()
                    );
                    let classified_reason = if lower_err.contains("insufficient_quota")
                        || lower_err.contains("quota")
                    {
                        "quota_exhausted".to_owned()
                    } else if lower_err.contains("server_restart")
                        || lower_err.contains("planned_restart")
                    {
                        "restarted".to_owned()
                    } else if !err_code.is_empty() {
                        err_code.to_owned()
                    } else {
                        "orphaned_no_live_worker".to_owned()
                    };
                    match att_st {
                        "completed" => {
                            let turn_id = att
                                .get("turnId")
                                .or_else(|| att.get("turn_id"))
                                .or_else(|| doc.get("turn_id"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            let conv_id = if !worker_conv_id.is_empty() {
                                worker_conv_id
                            } else {
                                att.get("conversationId")
                                    .or_else(|| att.get("conversation_id"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or("")
                            };
                            let content = read_completed_attempt_final_content(
                                client,
                                owner,
                                assignment_id,
                                conv_id,
                                turn_id,
                                attempt_id,
                            );
                            ("completed", None, content)
                        }
                        "interrupted" | "cancelled" => {
                            ("cancelled", Some(classified_reason), String::new())
                        }
                        "failed" | "truncated" => {
                            ("failed", Some(classified_reason), String::new())
                        }
                        // Stored attempt still says bound-pending/running yet 0 live worker jobs exist:
                        _ => (
                            "failed",
                            Some("orphaned_no_live_worker".to_owned()),
                            String::new(),
                        ),
                    }
                }
                Ok(_) => (
                    "failed",
                    Some("orphaned_no_live_worker".to_owned()),
                    String::new(),
                ),
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping assignment={assignment_id} attempt={attempt_id}; turn.attempt.get failed: {}",
                        err.diagnostic()
                    );
                    continue;
                }
            }
        } else {
            (
                "failed",
                Some("orphaned_no_live_worker".to_owned()),
                String::new(),
            )
        };

        let scope = assignment_scope_from_doc(&doc, assignment_id, parent_conv_id);
        settle_delegated_worker_attempt(
            client,
            owner,
            worker_conv_id,
            (!attempt_id.is_empty()).then_some(attempt_id),
            &scope,
            terminal_status,
            &final_content,
            reason.as_deref(),
            data_root,
            None,
        );
        phase1_settled.insert(assignment_id.to_owned());
        if let Ok(Some((k, refreshed_doc, v))) = find_assignment(client, owner, assignment_id) {
            snapshot.upsert(k, refreshed_doc, v);
        }
        reconciled += 1;
    }

    // Phase 2: retry pending idempotent parent wakes for terminal assignments.
    for idx in 0..snapshot.rows.len() {
        let Some((key, doc, version)) = snapshot
            .rows
            .get(idx)
            .map(|r| (r.key.clone(), r.doc.clone(), r.version))
        else {
            continue;
        };
        if !needs_parent_wake(&doc) {
            continue;
        }
        let Some(assignment_id) = doc["assignment_id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if phase1_settled.contains(assignment_id) {
            continue;
        }
        let Some(parent_conv_id) = doc["parent_conversation_id"]
            .as_str()
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(mapped_status) = doc["status"].as_str() else {
            continue;
        };
        let Some(attempt_token) = doc["settled_attempt_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let cancellation = cancellation_attribution(&doc);
        let wake_ctx = ParentWakeContext {
            assignment_id,
            worker_conv_id: doc["worker_conversation_id"].as_str().unwrap_or(""),
            parent_conv_id,
            scope_project_path: doc["project_path"].as_str().unwrap_or(""),
            workspace: doc["workspace"].as_str().unwrap_or(""),
            branch: doc["branch"].as_str(),
            title: doc["title"].as_str().unwrap_or(assignment_id),
            mapped_status,
            attempt_token,
            head_sha: doc["head_commit"].as_str().filter(|s| !s.is_empty()),
            diff_stat: doc["diff_stat"].as_str().filter(|s| !s.is_empty()),
            final_content: doc["final_answer"].as_str().unwrap_or(""),
            error_detail: doc["error_detail"].as_str().filter(|s| !s.is_empty()),
            cancellation: cancellation.as_deref(),
            auto_launched_deps: &[],
            blocked_deps: &[],
            advanced_review_loops: &[],
            settled_empty: doc
                .get("settled_empty")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        if let Some((updated_key, updated_doc, updated_ver)) = send_and_record_parent_wake(
            client,
            owner,
            data_root,
            &wake_ctx,
            Some((key, doc.clone(), version)),
        ) {
            snapshot.upsert(updated_key, updated_doc, updated_ver);
            reconciled += 1;
        }
    }

    // Phase 3: advance stranded `waiting_dependencies` and recover stale `launching` rows.
    let mut cascade_queue: std::collections::VecDeque<(String, String)> =
        std::collections::VecDeque::new();
    let mut sweep_launched = Vec::new();
    let mut sweep_blocked = Vec::new();
    let phase3_count = snapshot.rows.len();
    for idx in 0..phase3_count {
        let Some(status) = snapshot
            .rows
            .get(idx)
            .and_then(|r| r.doc["status"].as_str())
            .map(str::to_owned)
        else {
            continue;
        };
        if status == "waiting_dependencies" {
            if advance_waiting_assignment(
                client,
                owner,
                &mut snapshot,
                idx,
                data_root,
                &mut cascade_queue,
                &mut sweep_launched,
                &mut sweep_blocked,
            ) {
                reconciled += 1;
            }
            continue;
        }
        if status != "launching" {
            continue;
        }
        let Some(doc) = snapshot.rows.get(idx).map(|r| r.doc.clone()) else {
            continue;
        };
        let Some(assignment_id) = doc["assignment_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let parent_conv_id = doc["parent_conversation_id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let worker_conv_id = doc["worker_conversation_id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let attempt_id = doc["attempt_id"].as_str().unwrap_or("");
        let task_id = doc["task_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if attempt_id.is_empty() {
                    String::new()
                } else {
                    format!("conversation-attempt:{attempt_id}")
                }
            });
        let job_live = (!task_id.is_empty() && live_tasks.contains(&task_id))
            || (!worker_conv_id.is_empty() && live_convs.contains(&worker_conv_id));
        if job_live {
            continue;
        }
        let stamp_ms = doc["updated_at_ms"]
            .as_u64()
            .or_else(|| doc["created_at_ms"].as_u64());
        if stamp_ms
            .is_some_and(|ts| now_ms.saturating_sub(ts) < crate::engine::serve::WORKER_LEASE_MS)
        {
            continue;
        }
        if !worker_conv_id.is_empty() {
            match has_queued_turn_or_skip(client, owner, &worker_conv_id) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping launching assignment={assignment_id}; queue.list failed: {err}"
                    );
                    continue;
                }
            }
            let dispatchable = dispatchable_cache
                .get_or_insert_with(|| load_dispatchable_conversation_ids(client, owner, now_ms));
            match dispatchable {
                Ok(convs) if convs.contains(&worker_conv_id) => continue,
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping launching assignment={assignment_id}; dispatchable check failed: {err}"
                    );
                    continue;
                }
                Ok(_) => {}
            }
            match read_conversation_doc(client, owner, &worker_conv_id, false) {
                Ok(conv_doc) if conv_doc.is_object() => {
                    // The prior launcher already created `worker_conv_id`, yet 0 live
                    // jobs/queued turns/dispatchable attempts exist; settle cleanly
                    // without force-deleting any unmerged worktree.
                    let scope = assignment_scope_from_doc(&doc, &assignment_id, &parent_conv_id);
                    settle_delegated_worker_attempt(
                        client,
                        owner,
                        &worker_conv_id,
                        (!attempt_id.is_empty()).then_some(attempt_id),
                        &scope,
                        "failed",
                        "",
                        Some("orphaned_no_live_worker"),
                        data_root,
                        None,
                    );
                    if let Ok(Some((k, refreshed, v))) =
                        find_assignment(client, owner, &assignment_id)
                    {
                        snapshot.upsert(k, refreshed, v);
                    }
                    reconciled += 1;
                    continue;
                }
                Ok(_) => {}
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping launching assignment={assignment_id}; conversation.get failed: {err}"
                    );
                    continue;
                }
            }
        }
        if worker_conv_id.is_empty() || !doc["pending_launch"].is_object() {
            let scope = assignment_scope_from_doc(&doc, &assignment_id, &parent_conv_id);
            settle_delegated_worker_attempt(
                client,
                owner,
                &worker_conv_id,
                (!attempt_id.is_empty()).then_some(attempt_id),
                &scope,
                "failed",
                "",
                Some("orphaned_launching_no_payload"),
                data_root,
                None,
            );
            if let Ok(Some((k, refreshed, v))) = find_assignment(client, owner, &assignment_id) {
                snapshot.upsert(k, refreshed, v);
            }
            reconciled += 1;
            continue;
        }
        let deps = assignment_dependencies(&doc);
        match evaluate_assignment_dependencies(client, owner, &mut snapshot, &deps) {
            DepEval::Blocked { dep_id, reason } => {
                if let Some(row) = snapshot.rows.get_mut(idx) {
                    if block_dependent_assignment(client, owner, row, &dep_id, &reason) {
                        cascade_queue.push_back((assignment_id, "blocked".to_owned()));
                        reconciled += 1;
                    }
                }
            }
            DepEval::StillWaiting(still_waiting) => {
                if let Some(row) = snapshot.rows.get_mut(idx) {
                    let mut next_doc = row.doc.clone();
                    next_doc["status"] = json!("waiting_dependencies");
                    next_doc["waiting_on"] = json!(still_waiting);
                    next_doc["updated_at"] = json!(now_iso());
                    next_doc["updated_at_ms"] = json!(now_unix_ms());
                    let cmd = format!(
                        "delegate-dep-revert:{assignment_id}:v{}",
                        row.version.unwrap_or(0)
                    );
                    if let Ok(rec) = record_put(
                        client,
                        owner,
                        WORKER_ASSIGNMENT_NAMESPACE,
                        &row.key,
                        next_doc.clone(),
                        row.version,
                        &cmd,
                    ) {
                        row.doc = next_doc;
                        row.version = rec.get("version").and_then(Value::as_u64);
                        reconciled += 1;
                    }
                }
            }
            DepEval::Ready(prereq_docs) => {
                let Some(row) = snapshot.rows.get_mut(idx) else {
                    continue;
                };
                // CAS-bump the `launching` claim version so concurrent sweeps
                // never double-launch the same recovered assignment.
                let mut reclaim_doc = row.doc.clone();
                reclaim_doc["updated_at"] = json!(now_iso());
                reclaim_doc["updated_at_ms"] = json!(now_unix_ms());
                let reclaim_cmd = format!(
                    "delegate-dep-reclaim:{assignment_id}:v{}",
                    row.version.unwrap_or(0)
                );
                let Ok(rec) = record_put(
                    client,
                    owner,
                    WORKER_ASSIGNMENT_NAMESPACE,
                    &row.key,
                    reclaim_doc.clone(),
                    row.version,
                    &reclaim_cmd,
                ) else {
                    continue;
                };
                row.doc = reclaim_doc;
                row.version = rec.get("version").and_then(Value::as_u64);
                match launch_claimed_dependent_assignment(
                    client,
                    owner,
                    &parent_conv_id,
                    row,
                    &prereq_docs,
                    data_root,
                ) {
                    LaunchClaimOutcome::Launched(_) => reconciled += 1,
                    LaunchClaimOutcome::Failed => {
                        cascade_queue.push_back((assignment_id, "failed".to_owned()));
                        reconciled += 1;
                    }
                    LaunchClaimOutcome::AlreadySubmitted => {}
                }
            }
        }
    }
    if !cascade_queue.is_empty() {
        let (_, _, cascaded) = propagate_dependent_assignments(
            client,
            owner,
            None,
            &mut snapshot,
            cascade_queue,
            data_root,
        );
        reconciled += cascaded;
    }
    reconciled
}

/// The cancellation a Coordinator settlement reads: the stop that ended the
/// attempt (its closed-set cause, the restart that asked for it and whether it
/// was force-settled), the structured cause and actor recorded by
/// `cancel_project_work`, the persisted prose for a record written before that
/// contract, and nothing when the attempt was stopped by something other than a
/// cancellation.
pub(in crate::engine::tools) fn cancellation_attribution(doc: &Value) -> Option<String> {
    if let Some(stop) = doc
        .get("cancel_stop")
        .and_then(crate::engine::stop_attribution::StopAttribution::from_json)
    {
        return Some(stop.render());
    }
    if let Some(cause) = doc.get("cancel_cause").and_then(Value::as_str) {
        let actor = doc
            .get("cancel_actor")
            .and_then(CancelActor::from_json)
            .unwrap_or_else(|| CancelActor::new("", "", cancel_cause::CANCEL_TOOL));
        let note = doc.get("cancel_note").and_then(Value::as_str).unwrap_or("");
        return Some(CancelRecord::new(cause, actor, note).render());
    }
    let raw = doc
        .get("cancel_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if let Some(record) = cancel_cause::parse(raw) {
        return Some(record.render());
    }
    // A legacy row carries prose where this contract carries a cause; label it
    // so a reader can never mistake a caller's sentence for a code-defined stop.
    (!raw.is_empty()).then(|| format!("legacy caller note: {raw}"))
}
