//! Coordinator board hygiene, revival checks, and stalled-board attention emission.

use super::*;

/// Inspect the bound Coordinator's current `project.coordinator.progress.v1`
/// board and live Worker jobs, returning a concise proactive board-hygiene
/// wake notice whenever orphaned `active_dispatch` rows or any finished
/// (`completed`/`cancelled`) rows exist on the active board.
pub(crate) fn board_hygiene_wake_notice(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    coordinator_id: &str,
) -> Option<String> {
    let norm = normalize_project_path(project_path);
    if norm.is_empty() {
        return None;
    }
    let head_key = tofu_turn_lifecycle::progress::head_key(owner as i64, &norm);
    let row = record_get(
        client,
        owner,
        tofu_contracts::coordinator_board::namespace(),
        &head_key,
    )
    .ok()?;
    let head = row.get("value").filter(|v| v.is_object())?;
    if head.pointer("/scope/coordinatorId").and_then(Value::as_str) != Some(coordinator_id) {
        return None;
    }
    let board = head.get("board").filter(|v| v.is_object())?;
    let tasks = board.get("tasks").and_then(Value::as_array)?;

    // Identify candidate open `active_dispatch` rows and cross-check liveness
    // against authoritative `worker_job.active.list` and assignment records.
    let mut dispatch_ids: Vec<&str> = Vec::new();
    for task in tasks {
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "pending" | "in_progress") {
            continue;
        }
        if task.pointer("/blocker/kind").and_then(Value::as_str) == Some("active_dispatch") {
            if let Some(aid) = task
                .pointer("/blocker/assignmentId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                dispatch_ids.push(aid);
            }
        }
    }

    let orphaned_count = if dispatch_ids.is_empty() {
        0
    } else {
        let (jobs_ok, live_tasks, live_convs) =
            match list_active_conversation_jobs(client, owner, None) {
                Ok(jobs) => {
                    let mut lt = HashSet::new();
                    let mut lc = HashSet::new();
                    for job in &jobs {
                        if let Some(tid) = job_task_id(job) {
                            lt.insert(tid.to_owned());
                        }
                        if let Some(cid) = job_conversation_id(job) {
                            lc.insert(cid.to_owned());
                        }
                    }
                    (true, lt, lc)
                }
                Err(_) => (false, HashSet::new(), HashSet::new()),
            };
        let mut count = 0usize;
        for aid in dispatch_ids {
            let is_orphan = match find_assignment(client, owner, aid) {
                Ok(Some((_, doc, _))) => {
                    let st = doc["status"].as_str().unwrap_or("");
                    if matches!(
                        st,
                        "completed"
                            | "done"
                            | "failed"
                            | "cancelled"
                            | "aborted"
                            | "revoked"
                            | "rejected"
                    ) {
                        true
                    } else if jobs_ok {
                        let wconv = doc["worker_conversation_id"].as_str().unwrap_or("");
                        let tid = doc["task_id"].as_str().unwrap_or("");
                        let is_live = (!tid.is_empty() && live_tasks.contains(tid))
                            || (!wconv.is_empty() && live_convs.contains(wconv));
                        !is_live
                    } else {
                        false
                    }
                }
                Ok(None) => {
                    let in_dispatch =
                        project_dispatch_get(client, owner, &norm, "assignments", aid)
                            .ok()
                            .and_then(|r| r.get("value").cloned())
                            .is_some_and(|v| v.is_object());
                    !in_dispatch
                }
                Err(_) => false,
            };
            if is_orphan {
                count += 1;
            }
        }
        count
    };

    tofu_turn_lifecycle::continuation::board_hygiene_notice(board, orphaned_count)
}

/// Durable per-`(conversation_id, board_revision)` record for Coordinator
/// settlement revival: proves one typed continuation was enqueued and, when the
/// same revision settles again unchanged, carries the typed stalled-board signal.
pub const BOARD_REVIVAL_NAMESPACE: &str = "project.coordinator.board_revival.v1";
pub const BOARD_REVIVAL_KIND: &str = "coordinator_board_revival";
pub const BOARD_STALLED_SIGNAL_KIND: &str = "coordinator_board_stalled";

/// Outcome of the settlement board-revival pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorBoardRevivalOutcome {
    NoAction,
    Enqueued {
        board_revision: u64,
        actionable: usize,
        command_id: String,
    },
    StalledSignal {
        board_revision: u64,
        actionable: usize,
        signal_key: String,
    },
}

impl CoordinatorBoardRevivalOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NoAction => "no_action",
            Self::Enqueued { .. } => "revival_enqueued",
            Self::StalledSignal { .. } => "stalled_board_signal",
        }
    }
}

pub(in crate::engine::tools) fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub(in crate::engine::tools) fn active_question_ids_for_coordinator(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
) -> HashSet<String> {
    let mut ids = HashSet::new();
    if owner == 0 || coordinator_id.is_empty() {
        return ids;
    }
    let prefix = format!("{owner}:");
    let Ok(rows) = record_list_all(client, owner, QUESTIONS_NAMESPACE, Some(&prefix)) else {
        return ids;
    };
    for row in rows {
        let val = &row["value"];
        if val
            .get("owner")
            .and_then(Value::as_i64)
            .is_some_and(|row_owner| row_owner != owner as i64)
        {
            continue;
        }
        let cid = val
            .get("coordinatorId")
            .or_else(|| val.get("conversationId"))
            .or_else(|| val.get("conv_id"))
            .and_then(Value::as_str);
        if cid != Some(coordinator_id) {
            continue;
        }
        if json_truthy(val.get("answeredAt"))
            || json_truthy(val.get("withdrawnAt"))
            || json_truthy(val.get("defaultAcceptedAt"))
            || val
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| !matches!(s, "open" | "pending"))
        {
            continue;
        }
        if let Some(qid) = val
            .get("guidanceId")
            .or_else(|| val.get("questionId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ids.insert(qid.to_owned());
        }
    }
    ids
}

pub(in crate::engine::tools) fn live_assignment_ids_for_project(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    coordinator_id: &str,
    live_tasks: &HashSet<String>,
    live_convs: &HashSet<String>,
) -> HashSet<String> {
    let mut live = HashSet::new();
    let norm = normalize_project_path(project_path);
    let Ok(rows) = list_owned_assignments(client, owner) else {
        return live;
    };
    for (_, doc, _) in rows {
        let row_proj = doc
            .get("project_path")
            .or_else(|| doc.get("projectPath"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .unwrap_or_default();
        let parent = doc
            .get("parent_conversation_id")
            .or_else(|| doc.get("parentConversationId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if row_proj != norm && parent != coordinator_id {
            continue;
        }
        let Some(aid) = doc
            .get("assignment_id")
            .or_else(|| doc.get("assignmentId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let task_id = doc
            .get("task_id")
            .or_else(|| doc.get("taskId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let attempt_id = doc
            .get("attempt_id")
            .or_else(|| doc.get("attemptId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let worker_conv = doc
            .get("worker_conversation_id")
            .or_else(|| doc.get("workerConversationId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let attempt_task = format!("conversation-attempt:{attempt_id}");
        let has_live_job = (!task_id.is_empty() && live_tasks.contains(task_id))
            || (!attempt_id.is_empty() && live_tasks.contains(&attempt_task))
            || (!worker_conv.is_empty() && live_convs.contains(worker_conv));
        if has_live_job {
            live.insert(aid.to_owned());
        }
    }
    live
}

pub(in crate::engine::tools) fn render_board_revival_prompt(
    project_path: &str,
    board_revision: u64,
    board_updated_at: u64,
    assessment: &tofu_turn_lifecycle::progress::BoardRevivalAssessment,
    task_keys: &[String],
    board: &Value,
) -> String {
    let title_for = |key: &str| -> String {
        task_keys
            .iter()
            .position(|k| k == key)
            .and_then(|idx| {
                board
                    .get("tasks")
                    .and_then(Value::as_array)
                    .and_then(|t| t.get(idx))
            })
            .and_then(|task| task.get("title").and_then(Value::as_str))
            .map(|title| title.chars().take(160).collect())
            .unwrap_or_else(|| key.to_owned())
    };
    let mut lines = vec![
        "[Coordinator board revival]".to_owned(),
        format!("Project: {project_path}"),
        format!(
            "Board revision: {board_revision} (updatedAt {board_updated_at}); no live Worker or Turn is running.",
        ),
        format!(
            "The board still has {} actionable row(s) that need Coordinator action:",
            assessment.actionable_count()
        ),
    ];
    let mut add = |heading: &str, keys: &[String]| {
        if keys.is_empty() {
            return;
        }
        lines.push(format!("{heading}:"));
        for key in keys {
            lines.push(format!("- {} ({})", title_for(key), key));
        }
    };
    add("Ready to dispatch", &assessment.ready_task_keys);
    add("Orphaned dispatch", &assessment.orphaned_task_keys);
    add("Dangling decision", &assessment.dangling_decision_task_keys);
    add(
        "Actionable external wait (recheck)",
        &assessment.recheckable_external_wait_task_keys,
    );
    add(
        "Unverified in_progress (no linked live Worker)",
        &assessment.unverified_in_progress_task_keys,
    );
    lines.push(String::new());
    lines.push(
        "Take concrete action now and update the task board (`update_task_progress`): dispatch independent ready work in parallel with `delegate_project_work` passing `board_task_keys`, resume or replace orphaned dispatches, link a live Worker or close/cancel unverified in_progress rows, run read-only readiness probes for external waits, and open a real ask_human card or unblock dangling decisions. If nothing can proceed, record a verified blocker. Leaving the board unchanged will emit a stalled-board signal instead of re-waking this conversation.".to_owned(),
    );
    lines.join("\n")
}

/// Settlement-time Coordinator board revival shared by `tofu-engine serve` and
/// embedded `tofu-server` settlement observers.
///
/// Evaluates the bound Coordinator's board only when no live Worker, active
/// Coordinator Turn, or queued Turn exists. When actionable rows remain, it
/// enqueues exactly one typed continuation keyed by `(conversation_id,
/// board_revision)`; settling again with the same unchanged revision never
/// re-wakes and instead records a typed stalled-board signal.
pub fn maybe_revive_coordinator_board(
    client: &StorageV2Client,
    owner: u64,
    conversation_id: &str,
    project_path_hint: Option<&str>,
    data_root: Option<&Path>,
) -> CoordinatorBoardRevivalOutcome {
    if owner == 0 || conversation_id.trim().is_empty() {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let conv_id = conversation_id.trim();
    let mut project_path = project_path_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if project_path.is_none() {
        if let Ok(doc) = read_conversation_doc(client, owner, conv_id, false) {
            project_path = doc
                .get("settings")
                .or_else(|| doc.pointer("/metadata/settings"))
                .and_then(|s| s.get("projectPath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    let Some(raw_project) = project_path else {
        return CoordinatorBoardRevivalOutcome::NoAction;
    };
    let mut project_path = normalize_project_path(&raw_project);
    if project_path.is_empty() {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    if let Some(root) = data_root {
        let norm = normalize_project_path(&project_path);
        if norm == router_home_path(root, owner) || norm == watchdog_home_path(root, owner) {
            return CoordinatorBoardRevivalOutcome::NoAction;
        }
    }
    let binding_row = match record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &project_path),
    ) {
        Ok(row) => row,
        Err(_) => return CoordinatorBoardRevivalOutcome::NoAction,
    };
    let binding = &binding_row["value"];
    if binding
        .get("availability")
        .and_then(Value::as_str)
        .unwrap_or("available")
        != "available"
    {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    if binding.get("conversationId").and_then(Value::as_str) != Some(conv_id) {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let binding_revision = binding_row
        .get("version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if binding_revision == 0 {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    if let Some(declared) = binding
        .get("projectPath")
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|p| !p.is_empty())
    {
        project_path = declared;
    }
    let active_jobs = match list_active_conversation_jobs(client, owner, None) {
        Ok(jobs) => jobs,
        Err(_) => return CoordinatorBoardRevivalOutcome::NoAction,
    };
    let mut live_tasks: HashSet<String> = HashSet::new();
    let mut live_convs: HashSet<String> = HashSet::new();
    for job in &active_jobs {
        if let Some(tid) = job_task_id(job) {
            live_tasks.insert(tid.to_owned());
        }
        if let Some(cid) = job_conversation_id(job) {
            live_convs.insert(cid.to_owned());
        }
    }
    if live_convs.contains(conv_id) {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    match has_queued_turn_or_skip(client, owner, conv_id) {
        Ok(false) => {}
        _ => return CoordinatorBoardRevivalOutcome::NoAction,
    }

    let head_key = tofu_turn_lifecycle::progress::head_key(owner as i64, &project_path);
    let head_row = match record_get(
        client,
        owner,
        tofu_contracts::coordinator_board::namespace(),
        &head_key,
    ) {
        Ok(row) => row,
        Err(_) => return CoordinatorBoardRevivalOutcome::NoAction,
    };
    let head = &head_row["value"];
    if !head.is_object() {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let Some(scope) = head.get("scope").filter(|v| v.is_object()) else {
        return CoordinatorBoardRevivalOutcome::NoAction;
    };
    let scope_ok = scope.get("owner").and_then(Value::as_i64) == Some(owner as i64)
        && scope
            .get("projectPath")
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .as_deref()
            == Some(project_path.as_str())
        && scope.get("coordinatorId").and_then(Value::as_str) == Some(conv_id)
        && scope.get("bindingRevision").and_then(Value::as_u64) == Some(binding_revision);
    if !scope_ok {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let Some(board) = head.get("board").filter(|v| v.is_object()) else {
        return CoordinatorBoardRevivalOutcome::NoAction;
    };
    let Some(tasks) = board.get("tasks").and_then(Value::as_array) else {
        return CoordinatorBoardRevivalOutcome::NoAction;
    };
    let board_revision = board.get("revision").and_then(Value::as_u64).unwrap_or(0);
    if board_revision == 0 {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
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
    if task_keys.len() != tasks.len() {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }

    let live_ids = live_assignment_ids_for_project(
        client,
        owner,
        &project_path,
        conv_id,
        &live_tasks,
        &live_convs,
    );
    let active_question_ids = active_question_ids_for_coordinator(client, owner, conv_id);
    let evidence_rows = tofu_turn_lifecycle::progress::build_board_evidence_rows(
        board,
        &task_keys,
        &live_ids,
        &active_question_ids,
    );
    let now_ms = now_unix_ms() as i64;
    if !tofu_turn_lifecycle::progress::board_needs_revival(board, &live_ids, &evidence_rows, now_ms)
    {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let assessment = tofu_turn_lifecycle::progress::board_revival_assessment(
        board,
        &live_ids,
        &evidence_rows,
        now_ms,
    );
    let board_updated_at = board.get("updatedAt").and_then(Value::as_u64).unwrap_or(0);
    let record_key = format!("{owner}:{conv_id}:{board_revision}");
    let facts_key = format!("{owner}:{conv_id}:revival_facts");
    let existing = record_get(client, owner, BOARD_REVIVAL_NAMESPACE, &record_key)
        .ok()
        .filter(|row| row["value"].is_object());
    // Fact-level idempotency across board revisions: a read-only probe loop
    // that rewrites summary/progress prose (bumping `board_revision`) but
    // leaves the actionable row facts unchanged never receives a second wake.
    // Only a changed fact signature (new/changed actionable row, or an arrived
    // time point) or a new `(conversation_id, board_revision)` may enqueue.
    let facts_unchanged = record_get(client, owner, BOARD_REVIVAL_NAMESPACE, &facts_key)
        .ok()
        .filter(|row| row["value"].is_object())
        .is_some_and(|row| {
            row["value"]["outcome"].as_str() == Some("revival_enqueued")
                && row["value"]["factSignature"].as_str()
                    == Some(assessment.fact_signature.as_str())
        });
    let mut base_record = json!({
        "kind": BOARD_REVIVAL_KIND,
        "owner": owner,
        "projectPath": project_path,
        "coordinatorId": conv_id,
        "bindingRevision": binding_revision,
        "boardRevision": board_revision,
        "boardUpdatedAt": board_updated_at,
        "actionable": assessment.actionable_count(),
        "factSignature": assessment.fact_signature.clone(),
        "assessment": assessment.to_json(),
    });
    if existing.is_some() || facts_unchanged {
        // Same `(conversation_id, board_revision)` (or a new revision with
        // identical actionable facts) already received its one typed
        // continuation. Emit a typed stalled-board signal AND a durable
        // `router.owner.attention.v1` record so the Owner Attention Center &
        // Global Router surface the stall immediately instead of silent
        // dead-lettering; never re-wake the stalled Coordinator itself.
        base_record["outcome"] = json!("stalled_board");
        base_record["signalKind"] = json!(BOARD_STALLED_SIGNAL_KIND);
        base_record["status"] = json!("stalled");
        let _ = record_put(
            client,
            owner,
            BOARD_REVIVAL_NAMESPACE,
            &record_key,
            base_record,
            None,
            &format!("board-revival-stalled:{conv_id}:{board_revision}"),
        );
        emit_board_stalled_owner_attention(
            client,
            owner,
            &project_path,
            conv_id,
            binding_revision,
            board_revision,
            board_updated_at,
            &assessment,
            &task_keys,
            board,
            data_root,
        );
        return CoordinatorBoardRevivalOutcome::StalledSignal {
            board_revision,
            actionable: assessment.actionable_count(),
            signal_key: record_key,
        };
    }

    let prompt = render_board_revival_prompt(
        &project_path,
        board_revision,
        board_updated_at,
        &assessment,
        &task_keys,
        board,
    );
    let model = resolve_conversation_model(client, owner, conv_id, None, data_root)
        .unwrap_or_else(|| "default".to_owned());
    let conv_doc = read_conversation_doc(client, owner, conv_id, false).ok();
    let mut config = build_wake_execution_config(
        client,
        owner,
        &model,
        "project_coordinator_l1",
        &project_path,
        conv_doc.as_ref(),
        data_root,
    );
    config.insert("dagCoordinatorWake".into(), json!(true));
    let rev_text = board_revision.to_string();
    let command_id = bounded_receipt_command_id(
        "board-revival",
        owner,
        format!("board-revival:{conv_id}:{board_revision}"),
        &[conv_id, rev_text.as_str()],
    );
    let mut projection = Map::new();
    projection.insert("role".into(), json!("user"));
    projection.insert("content".into(), json!(prompt));
    // Deterministic timestamp keeps the storage command id replay-identical.
    projection.insert("timestamp".into(), Value::from(board_updated_at));
    projection.insert("_msgId".into(), json!(command_id));
    projection.insert("origin".into(), canonical_nonhuman_origin(&prompt, ""));
    match enqueue_live_turn(
        client,
        owner,
        conv_id,
        &prompt,
        "virtual_user",
        config,
        None,
        Some(Value::Object(projection)),
        false,
        true,
        &command_id,
    ) {
        Ok(_) => {}
        Err(err) if is_command_id_reused_error(&err) => {}
        Err(err) => {
            if !is_turn_in_progress_error(&err) {
                eprintln!(
                    "maybe_revive_coordinator_board: enqueue failed conv={conv_id} rev={board_revision}: {err}"
                );
            }
            return CoordinatorBoardRevivalOutcome::NoAction;
        }
    }
    base_record["outcome"] = json!("revival_enqueued");
    base_record["commandId"] = json!(command_id);
    base_record["status"] = json!("enqueued");
    let facts_record = json!({
        "kind": BOARD_REVIVAL_KIND,
        "owner": owner,
        "coordinatorId": conv_id,
        "boardRevision": board_revision,
        "boardUpdatedAt": board_updated_at,
        "factSignature": assessment.fact_signature.clone(),
        "actionable": assessment.actionable_count(),
        "assessment": assessment.to_json(),
        "outcome": "revival_enqueued",
        "commandId": command_id,
        "status": "enqueued",
    });
    let _ = record_put(
        client,
        owner,
        BOARD_REVIVAL_NAMESPACE,
        &record_key,
        base_record.clone(),
        None,
        &format!("board-revival-enqueued:{conv_id}:{board_revision}"),
    );
    let _ = record_put(
        client,
        owner,
        BOARD_REVIVAL_NAMESPACE,
        &facts_key,
        facts_record,
        None,
        &format!("board-revival-facts:{conv_id}:{board_revision}"),
    );
    CoordinatorBoardRevivalOutcome::Enqueued {
        board_revision,
        actionable: assessment.actionable_count(),
        command_id,
    }
}

/// Emit one deterministic durable `router.owner.attention.v1` record keyed by
/// `(owner, coordinator_id, fact_signature)` whenever a Coordinator board stalls
/// across revival attempts so the Owner Attention Center & L0 always see the
/// exact actionable diagnosis instead of silently dead-lettering.
#[allow(clippy::too_many_arguments)]
pub(in crate::engine::tools) fn emit_board_stalled_owner_attention(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    coordinator_id: &str,
    binding_revision: u64,
    board_revision: u64,
    board_updated_at: u64,
    assessment: &tofu_turn_lifecycle::progress::BoardRevivalAssessment,
    task_keys: &[String],
    board: &Value,
    data_root: Option<&Path>,
) {
    let attn_hash =
        sha256_hex(format!("{owner}:{coordinator_id}:{}", assessment.fact_signature).as_bytes());
    let attn_id = format!("board-stalled-{}", &attn_hash[..20]);
    let attn_key = format!("{owner}:{attn_id}");
    let ns = tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
    if record_get(client, owner, ns, &attn_key)
        .ok()
        .is_some_and(|row| row["value"].is_object())
    {
        return;
    }

    let title_for = |key: &str| -> String {
        task_keys
            .iter()
            .position(|k| k == key)
            .and_then(|idx| {
                board
                    .get("tasks")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.get(idx))
            })
            .and_then(|task| task.get("title").and_then(Value::as_str))
            .map(|t| t.chars().take(160).collect())
            .unwrap_or_else(|| key.to_owned())
    };
    let mut stalled_tasks: Vec<Value> = Vec::new();
    let mut push_tasks = |category: &str, keys: &[String]| {
        for k in keys {
            stalled_tasks.push(json!({
                "taskKey": k,
                "title": title_for(k),
                "category": category,
            }));
        }
    };
    push_tasks("ready_to_dispatch", &assessment.ready_task_keys);
    push_tasks("orphaned_dispatch", &assessment.orphaned_task_keys);
    push_tasks("dangling_decision", &assessment.dangling_decision_task_keys);
    push_tasks(
        "recheckable_external_wait",
        &assessment.recheckable_external_wait_task_keys,
    );
    push_tasks(
        "unverified_in_progress",
        &assessment.unverified_in_progress_task_keys,
    );

    let diagnosis = format!(
        "Coordinator {coordinator_id} ({project_path}) stalled at board revision {board_revision} with unchanged actionable facts: ready={}, orphaned={}, dangling_decision={}, external_wait={}, unverified_in_progress={}",
        assessment.ready_to_dispatch,
        assessment.orphaned_dispatch,
        assessment.dangling_decision,
        assessment.recheckable_external_wait,
        assessment.unverified_in_progress,
    );
    let now_ms = now_unix_ms();
    let record = json!({
        "id": attn_id,
        "owner": owner,
        "kind": BOARD_STALLED_SIGNAL_KIND,
        "namespace": ns,
        "projectPath": project_path,
        "coordinatorId": coordinator_id,
        "bindingRevision": binding_revision,
        "boardRevision": board_revision,
        "boardUpdatedAt": board_updated_at,
        "factSignature": assessment.fact_signature,
        "actionable": assessment.actionable_count(),
        "terminalTaskCount": assessment.actionable_count(),
        "assessment": assessment.to_json(),
        "tasks": stalled_tasks,
        "diagnosis": diagnosis,
        "createdAt": now_iso(),
        "createdAtMs": now_ms,
        "status": "open",
    });
    if record_put(
        client,
        owner,
        ns,
        &attn_key,
        record,
        None,
        &format!("owner-attention:{attn_id}"),
    )
    .is_err()
    {
        return;
    }

    // Wake Global Router once (never the stalled Coordinator) if bound.
    let Some(root) = data_root else {
        return;
    };
    let home = router_home_path(root, owner);
    let Ok(router_binding) = record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &home),
    ) else {
        return;
    };
    let Some(router_conv_id) = router_binding["value"]["conversationId"]
        .as_str()
        .filter(|id| !id.is_empty() && *id != coordinator_id)
    else {
        return;
    };
    let router_model = resolve_conversation_model(client, owner, router_conv_id, None, Some(root))
        .unwrap_or_else(|| "default".to_owned());
    let router_doc = read_conversation_doc(client, owner, router_conv_id, false).ok();
    let cfg = build_wake_execution_config(
        client,
        owner,
        &router_model,
        "global_router_l0",
        &home,
        router_doc.as_ref(),
        Some(root),
    );
    let notice = format!(
        "[Coordinator Board Stalled · attention_id={attn_id}]\n{diagnosis}\nInspect the stalled Coordinator board and unblock or escalate to the owner."
    );
    let now_ms = now_unix_ms() as i64;
    let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
        owner_user_id: owner as i64,
        target_conv_id: router_conv_id.to_owned(),
        semantic_key: format!(
            "board_stalled:{coordinator_id}:{}",
            assessment.fact_signature
        ),
        kind: tofu_contracts::lead_inbox::LeadInboxKind::LeadBlocked,
        priority: tofu_contracts::lead_inbox::LeadInboxKind::LeadBlocked.default_priority(),
        source_conv_id: Some(coordinator_id.to_owned()),
        subject_id: attn_id.clone(),
        title: format!("Coordinator board stalled ({project_path})"),
        summary: notice.clone(),
        payload: json!({
            "attentionId": attn_id,
            "projectPath": project_path,
            "coordinatorId": coordinator_id,
            "boardRevision": board_revision,
            "factSignature": assessment.fact_signature,
        }),
        coalesced_count: 1,
        first_seen_ms: now_ms,
        last_seen_ms: now_ms,
        state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
        consumed_by_turn_id: None,
        consumed_at_ms: None,
    };
    if crate::engine::tools::lead_inbox::upsert_lead_inbox_item(client, inbox_item).is_ok() {
        let _ = crate::engine::tools::lead_inbox::ensure_coalesced_inbox_wake(
            client,
            owner as i64,
            router_conv_id,
            &format!("Coordinator board stalled ({project_path})"),
        );
    } else {
        let _ = enqueue_or_steer_live_turn(
            client,
            owner,
            router_conv_id,
            &notice,
            "virtual_user",
            cfg,
            None,
            None,
            false,
            true,
            "peer_msg",
            &format!("board-stalled-attention:{attn_id}"),
        );
    }
}

pub(in crate::engine::tools) fn infer_model_family(model_id: &str) -> Option<String> {
    let lower = model_id.to_ascii_lowercase();
    if lower.contains("claude") {
        Some("anthropic".to_owned())
    } else if lower.contains("gpt")
        || lower.contains("o1")
        || lower.contains("o3")
        || lower.contains("o4")
    {
        Some("openai".to_owned())
    } else if lower.contains("gemini") {
        Some("google".to_owned())
    } else if lower.contains("deepseek") {
        Some("deepseek".to_owned())
    } else if lower.contains("qwen") {
        Some("alibaba".to_owned())
    } else if lower.contains("glm") {
        Some("zhipu".to_owned())
    } else if lower.contains("kimi") || lower.contains("moonshot") {
        Some("moonshot".to_owned())
    } else {
        None
    }
}

pub(in crate::engine::tools) fn native_supply_model_id(
    unit: &tofu_resource_fabric::supply::SupplyUnit,
) -> Option<String> {
    if unit.runtime.as_deref() != Some("tofu_native") {
        return None;
    }
    if unit.id.starts_with("opencode:") {
        return None;
    }
    unit.model_id
        .as_deref()
        .map(str::trim)
        .filter(|m| {
            !m.is_empty()
                && (*m != "auto"
                    || unit.tier == tofu_resource_fabric::supply::SupplyTier::LocalHosted)
        })
        .map(str::to_owned)
}

/// Static delegation-time mirror of `serve::antigravity::admitted`: external CLI
/// runtimes (OpenCode ACP) only admit on a unix personal host owned by owner 1.
pub(in crate::engine::tools) fn delegate_external_runtime_admitted(
    data_root: Option<&std::path::Path>,
    owner_user_id: u64,
) -> bool {
    cfg!(unix)
        && owner_user_id == 1
        && data_root.is_some_and(tofu_oauth::antigravity::personal_host_enabled)
}

pub(in crate::engine::tools) fn worker_config_selects_external_runtime(
    config: &Map<String, Value>,
) -> bool {
    config.get("externalRuntime").is_some_and(Value::is_object)
        || config
            .get(tofu_oauth::antigravity::ATTEMPT_ACCOUNT)
            .is_some_and(|value| !value.is_null())
}

pub(in crate::engine::tools) fn worker_config_external_runtime_known(
    config: &Map<String, Value>,
) -> bool {
    let Some(raw) = config.get("externalRuntime").and_then(Value::as_object) else {
        return false;
    };
    let Some(driver) = raw.get("runtime").and_then(Value::as_str) else {
        return false;
    };
    let subscription = raw.get("subscription").and_then(Value::as_str);
    tofu_agent_runtime::registry::resolve_pair(driver, subscription).is_some()
}

/// Predicate used at worker turn construction time, before any durable Attempt
/// exists. Mirrors `serve::antigravity::admitted` for the static worker-scope
/// gates (host mode, interactive-only, worker scope) so an unadmitted external
/// runtime never becomes a claimed/running Attempt that only fails at
/// settlement time.
pub(in crate::engine::tools) fn worker_external_runtime_admitted(
    config: &Map<String, Value>,
    data_root: Option<&Path>,
    owner: u64,
) -> bool {
    if !worker_config_selects_external_runtime(config) {
        return true;
    }
    if !delegate_external_runtime_admitted(data_root, owner)
        || !worker_config_external_runtime_known(config)
        || config
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(|model| model.trim().is_empty())
        || config.get("sessionRole").and_then(Value::as_str) != Some("task_worker_l2")
        || tofu_tasks::external_runtime::check_external_runtime_interactive_only(
            config, false, false,
        )
    {
        return false;
    }
    let Some(scope) = config
        .get(DELEGATED_WORKER_SCOPE_KEY)
        .and_then(Value::as_object)
    else {
        return false;
    };
    let read_only = scope
        .get("readOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || config
            .get("workerReadOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let ext = config.get("externalRuntime").and_then(Value::as_object);
    let spec = ext.and_then(|obj| {
        tofu_agent_runtime::registry::resolve_pair(
            obj.get("runtime").and_then(Value::as_str)?,
            obj.get("subscription").and_then(Value::as_str),
        )
    });
    let read_only_ok = !read_only || spec.is_some_and(|s| s.supports_read_only_worker);
    let account_ok = !spec.is_some_and(|s| s.requires_verified_account)
        || config
            .get(tofu_oauth::antigravity::ATTEMPT_ACCOUNT)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    read_only_ok
        && account_ok
        && scope.get("owner").and_then(Value::as_u64) == Some(1)
        && scope
            .get("assignmentId")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        && scope
            .get("parentConversationId")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
}

pub(in crate::engine::tools) fn is_native_worker_model_candidate(model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed == "default" {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !(lower.starts_with("opencode/")
        || lower.starts_with("opencode:")
        || lower.starts_with("local_cli:"))
}

/// Supply resolutions that mean the Resource Charter automatically picked an
/// external CLI runtime for the Worker (never an explicit `runtime` argument
/// or conversation `workerRuntime` pin).
pub(in crate::engine::tools) fn is_charter_auto_external_cli_resolution(
    supply_resolution: &str,
) -> bool {
    matches!(
        supply_resolution,
        "opencode_free_charter_auto" | "antigravity_cli_charter_auto"
    )
}

/// Return the concrete R5-resolved native worker model when a persisted route
/// was chosen automatically by the Resource Charter free-CLI pool.
///
/// An explicit owner/lead worker model is the Worker's primary route; the
/// automatic CLI pool must not keep demoting it to `nativeFallbackModel` on
/// continuation, review rework, or dependent launch. Explicit runtime choices
/// (`opencode_free_pool`, `antigravity_cli_pool`, explicit CLI drivers) are
/// preserved untouched.
pub(in crate::engine::tools) fn explicit_native_model_overriding_auto_cli(
    route_decision: Option<&Value>,
    native_hint: Option<&str>,
) -> Option<String> {
    let resolution = route_decision?
        .pointer("/chosen/supply_resolution")?
        .as_str()?;
    if !is_charter_auto_external_cli_resolution(resolution) {
        return None;
    }
    let native = native_hint?.trim();
    is_native_worker_model_candidate(native).then(|| native.to_owned())
}

/// Typed admission record emitted when continuation keeps the explicit native
/// worker model instead of a charter-auto external CLI route.
pub(in crate::engine::tools) fn explicit_native_route_admission(
    external_runtime: Option<&Value>,
    native_model: &str,
) -> Value {
    let runtime = external_runtime
        .and_then(|value| value.get("runtime"))
        .and_then(Value::as_str)
        .unwrap_or("external_runtime");
    let subscription = external_runtime
        .and_then(|value| value.get("subscription"))
        .and_then(Value::as_str)
        .unwrap_or("");
    json!({
        "runtime": runtime,
        "subscription": subscription,
        "kind": "external_runtime",
        "reason": "explicit_native_model_overrides_auto_cli",
        "continued_model": native_model,
    })
}

pub(in crate::engine::tools) fn select_worker_native_fallback_model(
    config: &Map<String, Value>,
    doc_hint: Option<&str>,
    client: &StorageV2Client,
    owner: u64,
    conversation_ids: &[&str],
    role_label: &str,
    tier: &str,
    data_root: Option<&Path>,
) -> Option<String> {
    let mut candidates: Vec<&str> = Vec::new();
    if let Some(hint) = doc_hint {
        candidates.push(hint);
    }
    for key in [
        "nativeFallbackModel",
        "native_fallback_model",
        "fallbackModel",
        "fallback_model",
    ] {
        if let Some(model) = config.get(key).and_then(Value::as_str) {
            candidates.push(model);
        }
    }
    if let Some(model) = config.get("model").and_then(Value::as_str) {
        candidates.push(model);
    }
    for candidate in candidates {
        if is_native_worker_model_candidate(candidate) {
            return Some(candidate.trim().to_owned());
        }
    }
    for conversation_id in conversation_ids {
        if conversation_id.trim().is_empty() {
            continue;
        }
        if let Some(model) =
            resolve_worker_model(client, owner, conversation_id, role_label, tier, data_root)
        {
            if is_native_worker_model_candidate(&model) {
                return Some(model.trim().to_owned());
            }
        }
    }
    let root = data_root?;
    let cfg_dir = if root.join("config").is_dir() {
        root.join("config")
    } else {
        root.to_path_buf()
    };
    let saved = tofu_core_utils::server_config::read_saved(&cfg_dir);
    let fallback = tofu_core_utils::server_config::default_fallback_model(&saved);
    is_native_worker_model_candidate(&fallback).then(|| fallback.trim().to_owned())
}

pub(in crate::engine::tools) fn rewrite_worker_config_to_native(
    config: &mut Map<String, Value>,
    native_model: &str,
) {
    config.remove("externalRuntime");
    config.remove(tofu_oauth::antigravity::ATTEMPT_ACCOUNT);
    for stale_pin in ["offeringId", "offering_id", "deploymentId", "deployment_id"] {
        config.remove(stale_pin);
    }
    for provider_key in ["preferredProviderId", "providerId", "provider_id"] {
        if config
            .get(provider_key)
            .and_then(Value::as_str)
            .is_some_and(tofu_model_routing::subscriptions::is_local_cli_provider)
        {
            config.remove(provider_key);
        }
    }
    let stale_model_ref = config
        .get("modelRef")
        .and_then(Value::as_object)
        .is_some_and(|model_ref| {
            model_ref
                .get("provider_id")
                .or_else(|| model_ref.get("providerId"))
                .and_then(Value::as_str)
                .is_some_and(tofu_model_routing::subscriptions::is_local_cli_provider)
                || model_ref
                    .get("model_id")
                    .or_else(|| model_ref.get("modelId"))
                    .and_then(Value::as_str)
                    .is_some_and(|model_id| !model_id.is_empty() && model_id != native_model)
        });
    if stale_model_ref {
        config.remove("modelRef");
    }
    config.insert("model".into(), json!(native_model));
}

/// Admit or convert one worker turn config BEFORE any Attempt is enqueued.
///
/// - Admitted external runtime: keep it, and ensure a native fallback model is
///   present so execution-time admission failure still continues natively.
/// - Unadmitted external runtime with an available native candidate: rewrite the
///   config to the admitted native route and return the skip record.
/// - Unadmitted external runtime without any native candidate: return a typed
///   refusal so callers fail before creating an Attempt.
#[allow(clippy::too_many_arguments)]
pub(in crate::engine::tools) fn apply_worker_external_runtime_admission(
    config: &mut Map<String, Value>,
    doc_hint: Option<&str>,
    client: &StorageV2Client,
    owner: u64,
    conversation_ids: &[&str],
    role_label: &str,
    tier: &str,
    data_root: Option<&Path>,
) -> Result<Option<Value>, String> {
    if !worker_config_selects_external_runtime(config) {
        return Ok(None);
    }
    let runtime = config
        .get("externalRuntime")
        .and_then(Value::as_object)
        .and_then(|ext| ext.get("runtime"))
        .and_then(Value::as_str)
        .unwrap_or("external_runtime")
        .to_owned();
    let subscription = config
        .get("externalRuntime")
        .and_then(Value::as_object)
        .and_then(|ext| ext.get("subscription"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let native_fallback = select_worker_native_fallback_model(
        config,
        doc_hint,
        client,
        owner,
        conversation_ids,
        role_label,
        tier,
        data_root,
    );
    if worker_external_runtime_admitted(config, data_root, owner) {
        if let Some(native_model) = native_fallback {
            let existing_valid = config
                .get("nativeFallbackModel")
                .and_then(Value::as_str)
                .is_some_and(is_native_worker_model_candidate);
            if !existing_valid {
                config.insert("nativeFallbackModel".into(), json!(native_model));
            }
        }
        return Ok(None);
    }
    let Some(native_model) = native_fallback else {
        return Err(format!(
            "external_runtime_admission_required: external runtime `{runtime}:{subscription}` is not admitted on this host and no admitted native worker model is available"
        ));
    };
    rewrite_worker_config_to_native(config, &native_model);
    Ok(Some(json!({
        "runtime": runtime,
        "subscription": subscription,
        "kind": "external_runtime",
        "reason": "external_runtime_admission_required",
        "continued_model": native_model,
    })))
}

pub(in crate::engine::tools) fn opencode_admission_skipped_entry(
    source: &str,
    work_class: Option<tofu_resource_fabric::supply::WorkClass>,
) -> Value {
    json!({
        "runtime": "opencode_acp",
        "subscription": "opencode",
        "kind": "external_runtime",
        "reason": "external_runtime_admission_required",
        "source": source,
        "work_class": work_class.map(|w| w.as_str()),
    })
}

pub(in crate::engine::tools) fn infer_worker_work_class(
    work_class: Option<tofu_resource_fabric::supply::WorkClass>,
    effective_role_label: &str,
    effective_tier: &str,
) -> tofu_resource_fabric::supply::WorkClass {
    use tofu_resource_fabric::supply::WorkClass;
    if let Some(explicit) = work_class {
        return explicit;
    }
    if effective_role_label.eq_ignore_ascii_case("reviewer") {
        return WorkClass::IndependentReview;
    }
    let trimmed_tier = effective_tier.trim();
    if trimmed_tier.eq_ignore_ascii_case("fast") {
        return WorkClass::BulkFree;
    }
    if trimmed_tier.eq_ignore_ascii_case("strong")
        || WorkClass::parse(trimmed_tier) == Some(WorkClass::DeepReasoning)
    {
        return WorkClass::DeepReasoning;
    }
    WorkClass::StandardCoding
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::engine::tools) struct NativeSupplyChoice {
    pub(in crate::engine::tools) model: String,
    pub(in crate::engine::tools) unit_id: String,
    pub(in crate::engine::tools) provider: String,
    pub(in crate::engine::tools) tier: &'static str,
    pub(in crate::engine::tools) runtime: Option<String>,
    pub(in crate::engine::tools) fallbacks: Vec<String>,
}

pub(in crate::engine::tools) fn select_native_supply_choice(
    units: &[tofu_resource_fabric::supply::SupplyUnit],
    work_class: tofu_resource_fabric::supply::WorkClass,
    strategy: tofu_resource_fabric::supply::ResourceStrategy,
    exclude_family: Option<&str>,
    ledger: &tofu_resource_fabric::supply::SupplyHealthLedger,
    known_credentials: Option<&std::collections::BTreeMap<String, Vec<String>>>,
    now_ms: i64,
) -> Option<NativeSupplyChoice> {
    let native_units: Vec<_> = units
        .iter()
        .filter(|u| native_supply_model_id(u).is_some())
        .cloned()
        .collect();
    if native_units.is_empty() {
        return None;
    }
    let plan = tofu_resource_fabric::supply::plan_supply_with_credentials(
        &native_units,
        work_class,
        strategy,
        exclude_family,
        ledger,
        known_credentials,
        now_ms,
    );
    let primary = plan.primary.as_ref()?;
    let model = native_supply_model_id(primary)?;
    let fallbacks = plan
        .fallbacks
        .iter()
        .filter_map(native_supply_model_id)
        .filter(|m| m != &model)
        .collect();
    Some(NativeSupplyChoice {
        model,
        unit_id: primary.id.clone(),
        provider: primary.provider.clone(),
        tier: primary.tier.as_str(),
        runtime: primary.runtime.clone(),
        fallbacks,
    })
}

#[cfg(test)]
pub(in crate::engine::tools) fn select_native_supply_models(
    units: &[tofu_resource_fabric::supply::SupplyUnit],
    work_class: tofu_resource_fabric::supply::WorkClass,
    strategy: tofu_resource_fabric::supply::ResourceStrategy,
    exclude_family: Option<&str>,
    ledger: &tofu_resource_fabric::supply::SupplyHealthLedger,
    known_credentials: Option<&std::collections::BTreeMap<String, Vec<String>>>,
    now_ms: i64,
) -> (Option<String>, Vec<String>) {
    match select_native_supply_choice(
        units,
        work_class,
        strategy,
        exclude_family,
        ledger,
        known_credentials,
        now_ms,
    ) {
        Some(choice) => (Some(choice.model), choice.fallbacks),
        None => (None, Vec::new()),
    }
}

pub(in crate::engine::tools) fn merge_enqueued_assignment_doc(
    live_doc: &mut Value,
    turn_id: &str,
    attempt_id: &str,
    task_id: &str,
    updated_at: &str,
    updated_at_ms: u64,
) {
    let live_status = live_doc["status"].as_str();
    let premature_orphan_kill = live_status == Some("failed")
        && live_doc["error_detail"].as_str() == Some("orphaned_no_live_worker")
        && live_doc["attempt_id"].as_str().is_none_or(str::is_empty)
        && live_doc["settled_attempt_id"]
            .as_str()
            .is_none_or(|s| s.is_empty() || s == "initial");
    if premature_orphan_kill || !matches!(live_status, Some("completed" | "failed" | "cancelled")) {
        live_doc["status"] = json!("running");
        if premature_orphan_kill {
            if let Some(obj) = live_doc.as_object_mut() {
                obj.remove("error_detail");
                obj.remove("completed_at");
                obj.remove("settled_attempt_id");
                obj.remove("settled_empty");
                obj.remove("parent_notified_status");
                obj.remove("parent_notified_attempt_id");
            }
        }
    }
    if live_doc["turn_id"].as_str().is_none_or(str::is_empty) {
        live_doc["turn_id"] = json!(turn_id);
    }
    if live_doc["attempt_id"].as_str().is_none_or(str::is_empty) {
        live_doc["attempt_id"] = json!(attempt_id);
    }
    if live_doc["task_id"].as_str().is_none_or(str::is_empty) {
        live_doc["task_id"] = json!(task_id);
    }
    live_doc["updated_at"] = json!(updated_at);
    live_doc["updated_at_ms"] = json!(updated_at_ms);
}

/// Returns `true` when an assignment in `"pending"` with an empty `attempt_id`
/// may still be inside its parent's `delegate_project_work` launch window
/// (parent task/conversation still live, or within `WORKER_LEASE_MS` from
/// `contracts/durable_worker_runtime_v1.json`, or lacking a timestamp to prove
/// lease expiry).
pub(in crate::engine::tools) fn is_pending_mid_launch(
    doc: &Value,
    parent_conv_id: &str,
    now_ms: u64,
    live_tasks: &HashSet<String>,
    live_convs: &HashSet<String>,
) -> bool {
    let parent_task_id = doc["parent_task_id"].as_str().unwrap_or("");
    let parent_live = if !parent_task_id.is_empty() {
        live_tasks.contains(parent_task_id)
    } else {
        !parent_conv_id.is_empty() && live_convs.contains(parent_conv_id)
    };
    if parent_live {
        return true;
    }
    let stamp_ms = doc["updated_at_ms"]
        .as_u64()
        .or_else(|| doc["created_at_ms"].as_u64());
    stamp_ms.is_none_or(|ts| now_ms.saturating_sub(ts) < crate::engine::serve::WORKER_LEASE_MS)
}
