//! Coordinator progress-board sync and dependent assignment auto-dispatch.

use super::*;

/// Automatically keep linked rows on `project.coordinator.progress.v1` in sync
/// with live worker dispatch, settlement, review, and cancellation so the board
/// never drifts behind live workers or leaves dead `active_dispatch` blockers.
pub(in crate::engine::tools) fn sync_board_for_assignment_lifecycle(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    coordinator_id: &str,
    assignment_id: &str,
    board_task_keys: &[String],
    event: BoardLifecycleSync<'_>,
) {
    let norm = normalize_project_path(project_path);
    if owner == 0 || norm.is_empty() || coordinator_id.is_empty() || assignment_id.is_empty() {
        return;
    }
    let board_ns = tofu_contracts::coordinator_board::namespace();
    let head_key = tofu_turn_lifecycle::progress::head_key(owner as i64, &norm);
    for attempt in 0..2u32 {
        let Ok(row) = record_get(client, owner, board_ns, &head_key) else {
            return;
        };
        let Some(mut head) = row.get("value").filter(|v| v.is_object()).cloned() else {
            return;
        };
        let version = row.get("version").and_then(Value::as_u64);
        let scope_ok = head.pointer("/scope/owner").and_then(Value::as_u64) == Some(owner)
            && head
                .pointer("/scope/projectPath")
                .and_then(Value::as_str)
                .map(normalize_project_path)
                .as_deref()
                == Some(norm.as_str())
            && head.pointer("/scope/coordinatorId").and_then(Value::as_str) == Some(coordinator_id);
        if !scope_ok {
            return;
        }
        let task_keys: Vec<String> = head
            .get("taskKeys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let Some(tasks) = head
            .pointer_mut("/board/tasks")
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        let mut changed = false;
        for (idx, task) in tasks.iter_mut().enumerate() {
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "pending" | "in_progress") {
                continue;
            }
            let row_key = task_keys.get(idx).map(String::as_str).unwrap_or("");
            let row_title = task.get("title").and_then(Value::as_str).unwrap_or("");
            let linked_by_blocker = task
                .pointer("/blocker/assignmentId")
                .and_then(Value::as_str)
                == Some(assignment_id);
            let linked_by_key = !board_task_keys.is_empty()
                && board_task_keys.iter().any(|k| {
                    (!row_key.is_empty() && k == row_key)
                        || (!row_title.is_empty() && k == row_title)
                });
            if !linked_by_blocker && !linked_by_key {
                continue;
            }
            let Some(obj) = task.as_object_mut() else {
                continue;
            };
            match &event {
                BoardLifecycleSync::Dispatched => {
                    obj.insert("status".into(), json!("in_progress"));
                    obj.insert(
                        "blocker".into(),
                        json!({"kind": "active_dispatch", "assignmentId": assignment_id}),
                    );
                    changed = true;
                }
                BoardLifecycleSync::Settled {
                    status: settled_status,
                    head_commit,
                    error_detail,
                } => {
                    if *settled_status == "completed" {
                        obj.insert("status".into(), json!("pending"));
                        obj.insert(
                            "blocker".into(),
                            json!({
                                "kind": "next_action",
                                "action": format!("Review and accept/land completed worker {assignment_id}")
                            }),
                        );
                        let progress_note = match head_commit.filter(|s| !s.is_empty()) {
                            Some(sha) => format!(
                                "Worker {assignment_id} settled completed at commit {} (awaiting review)",
                                &sha[..sha.len().min(12)]
                            ),
                            None => format!(
                                "Worker {assignment_id} settled completed (awaiting review)"
                            ),
                        };
                        obj.insert("progress".into(), json!(progress_note));
                    } else {
                        obj.insert("status".into(), json!("pending"));
                        obj.insert(
                            "blocker".into(),
                            json!({
                                "kind": "next_action",
                                "action": format!("Inspect {settled_status} worker {assignment_id} and re-dispatch or resolve")
                            }),
                        );
                        let err_suffix = error_detail
                            .filter(|s| !s.trim().is_empty())
                            .map(|e| format!(": {e}"))
                            .unwrap_or_default();
                        obj.insert(
                            "progress".into(),
                            json!(format!(
                                "Worker {assignment_id} ended {settled_status}{err_suffix}"
                            )),
                        );
                    }
                    changed = true;
                }
                BoardLifecycleSync::Reviewed {
                    action,
                    landed,
                    landed_sha,
                    landed_tier,
                    evidence,
                    read_only,
                    no_change_reason,
                } => {
                    if *action == "accept" {
                        let single_line_evidence = evidence
                            .map(|s| s.replace(['\r', '\n'], " "))
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                landed_sha.map(|sha| {
                                    let tier = landed_tier.unwrap_or("canonical");
                                    format!(
                                        "assignment {assignment_id} accepted and landed ({tier} {sha})"
                                    )
                                })
                            })
                            .or_else(|| {
                                no_change_reason.map(|r| {
                                    format!(
                                        "assignment {assignment_id} accepted (no-change: {})",
                                        r.replace(['\r', '\n'], " ").trim()
                                    )
                                })
                            });
                        if *landed || *read_only || no_change_reason.is_some() {
                            if let Some(ev) = single_line_evidence {
                                obj.insert("status".into(), json!("completed"));
                                obj.insert("evidence".into(), json!(ev));
                                obj.remove("blocker");
                                changed = true;
                            }
                        } else {
                            obj.insert("status".into(), json!("pending"));
                            obj.insert(
                                "blocker".into(),
                                json!({
                                    "kind": "next_action",
                                    "action": format!("Land accepted worker {assignment_id} changes")
                                }),
                            );
                            if let Some(ev) = single_line_evidence {
                                obj.insert("progress".into(), json!(ev));
                            }
                            changed = true;
                        }
                    } else if *action == "reject" {
                        obj.insert("status".into(), json!("pending"));
                        obj.insert(
                            "blocker".into(),
                            json!({
                                "kind": "next_action",
                                "action": format!("Re-dispatch or update plan after rejecting worker {assignment_id}")
                            }),
                        );
                        obj.insert(
                            "progress".into(),
                            json!(format!("Worker {assignment_id} was rejected in review")),
                        );
                        changed = true;
                    }
                }
                BoardLifecycleSync::Cancelled { reason } => {
                    obj.insert("status".into(), json!("pending"));
                    obj.insert(
                        "blocker".into(),
                        json!({
                            "kind": "next_action",
                            "action": format!("Re-dispatch or cancel task after worker {assignment_id} was cancelled")
                        }),
                    );
                    let suffix = if reason.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", reason.trim())
                    };
                    obj.insert(
                        "progress".into(),
                        json!(format!("Worker {assignment_id} cancelled{suffix}")),
                    );
                    changed = true;
                }
            }
        }
        if !changed {
            return;
        }
        if let Some(board_obj) = head.get_mut("board").and_then(Value::as_object_mut) {
            let next_rev = board_obj
                .get("revision")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            board_obj.insert("revision".into(), json!(next_rev));
            board_obj.insert("updatedAt".into(), json!(now_unix_ms()));
        }
        let cmd = format!(
            "board-sync:{assignment_id}:v{}:{attempt}",
            version.unwrap_or(0)
        );
        match record_put(client, owner, board_ns, &head_key, head, version, &cmd) {
            Ok(_) => return,
            Err(err) if err.contains("database_conflict") && attempt == 0 => continue,
            Err(_) => return,
        }
    }
}

pub(in crate::engine::tools) fn append_completed_prereqs_to_prompt(
    prompt: &mut String,
    completed_prereqs: &[Value],
) {
    if completed_prereqs.is_empty() {
        return;
    }
    prompt.push_str("\n\n## Completed Prerequisite Assignments");
    for up in completed_prereqs {
        let aid = up["assignment_id"].as_str().unwrap_or("");
        let title = up["title"].as_str().unwrap_or("");
        let branch = up["branch"].as_str().unwrap_or("none");
        let head = up["head_commit"].as_str().unwrap_or("");
        let answer: String = up["final_answer"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(1_500)
            .collect();
        prompt.push_str(&format!(
            "\n\n### {aid}: {title}\n- Branch: `{branch}`\n- Commit: `{head}`"
        ));
        if !answer.is_empty() {
            prompt.push_str(&format!("\n- Summary:\n{answer}"));
        }
    }
}

pub(in crate::engine::tools) struct AssignmentRow {
    pub(in crate::engine::tools) key: String,
    pub(in crate::engine::tools) doc: Value,
    pub(in crate::engine::tools) version: Option<u64>,
}

pub(in crate::engine::tools) struct AssignmentSnapshot {
    pub(in crate::engine::tools) rows: Vec<AssignmentRow>,
    pub(in crate::engine::tools) index_by_id: HashMap<String, usize>,
}

impl AssignmentSnapshot {
    pub(in crate::engine::tools) fn from_rows(raw_rows: Vec<(String, Value, Option<u64>)>) -> Self {
        let mut rows = Vec::with_capacity(raw_rows.len());
        let mut index_by_id = HashMap::with_capacity(raw_rows.len());
        for (key, doc, version) in raw_rows {
            if let Some(id) = doc["assignment_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            {
                index_by_id.insert(id, rows.len());
            }
            rows.push(AssignmentRow { key, doc, version });
        }
        Self { rows, index_by_id }
    }

    pub(in crate::engine::tools) fn get_by_id(&self, id: &str) -> Option<&AssignmentRow> {
        self.index_by_id.get(id).and_then(|&i| self.rows.get(i))
    }

    pub(in crate::engine::tools) fn upsert(
        &mut self,
        key: String,
        doc: Value,
        version: Option<u64>,
    ) {
        let aid = doc["assignment_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref id) = aid {
            if let Some(&idx) = self.index_by_id.get(id) {
                if let Some(slot) = self.rows.get_mut(idx) {
                    slot.key = key;
                    slot.doc = doc;
                    slot.version = version;
                }
                return;
            }
            self.index_by_id.insert(id.clone(), self.rows.len());
        }
        self.rows.push(AssignmentRow { key, doc, version });
    }
}

pub(in crate::engine::tools) fn assignment_dependencies(doc: &Value) -> Vec<String> {
    doc.get("dependencies")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(in crate::engine::tools) enum DepEval {
    Ready(Vec<Value>),
    StillWaiting(Vec<String>),
    Blocked { dep_id: String, reason: String },
}

pub(in crate::engine::tools) enum LaunchClaimOutcome {
    Launched(Value),
    Failed,
    AlreadySubmitted,
}

pub(in crate::engine::tools) fn evaluate_assignment_dependencies(
    client: &StorageV2Client,
    owner: u64,
    snapshot: &mut AssignmentSnapshot,
    deps: &[String],
) -> DepEval {
    let mut prereq_docs = Vec::with_capacity(deps.len());
    let mut still_waiting = Vec::new();
    for d in deps {
        let doc_opt = if let Some(row) = snapshot.get_by_id(d) {
            Some(row.doc.clone())
        } else {
            // Confirm genuine absence via direct lookup (in case a legacy
            // scan failed or a prerequisite was written after the snapshot).
            // Fail closed on transient storage errors.
            match find_assignment(client, owner, d) {
                Ok(Some((key, found_doc, ver))) => {
                    snapshot.upsert(key, found_doc.clone(), ver);
                    Some(found_doc)
                }
                Ok(None) => None,
                Err(err) => {
                    eprintln!(
                        "evaluate_assignment_dependencies: lookup failed for prereq={d}, keeping waiting: {err}"
                    );
                    still_waiting.push(d.clone());
                    continue;
                }
            }
        };
        match doc_opt {
            Some(doc) => match doc["status"].as_str().unwrap_or("") {
                "completed" => prereq_docs.push(doc),
                st @ ("failed" | "cancelled" | "blocked") => {
                    return DepEval::Blocked {
                        dep_id: d.clone(),
                        reason: st.to_owned(),
                    };
                }
                _ => still_waiting.push(d.clone()),
            },
            None => {
                return DepEval::Blocked {
                    dep_id: d.clone(),
                    reason: "missing".to_owned(),
                };
            }
        }
    }
    if still_waiting.is_empty() {
        DepEval::Ready(prereq_docs)
    } else {
        DepEval::StillWaiting(still_waiting)
    }
}

pub(in crate::engine::tools) fn block_dependent_assignment(
    client: &StorageV2Client,
    owner: u64,
    row: &mut AssignmentRow,
    blocked_by: &str,
    reason_status: &str,
) -> bool {
    let dep_asgn_id = row.doc["assignment_id"]
        .as_str()
        .unwrap_or(&row.key)
        .to_owned();
    let mut next_doc = row.doc.clone();
    next_doc["status"] = json!("blocked");
    next_doc["blocked_by"] = json!(blocked_by);
    next_doc["error_detail"] = if reason_status == "missing" {
        json!(format!("Prerequisite assignment `{blocked_by}` is missing"))
    } else {
        json!(format!(
            "Prerequisite assignment `{blocked_by}` ended with status `{reason_status}`"
        ))
    };
    next_doc["updated_at"] = json!(now_iso());
    next_doc["updated_at_ms"] = json!(now_unix_ms());
    if let Some(obj) = next_doc.as_object_mut() {
        obj.remove("pending_launch");
        obj.remove("waiting_on");
    }
    let cmd = format!(
        "delegate-dep-block:{dep_asgn_id}:{blocked_by}:v{}",
        row.version.unwrap_or(0)
    );
    match record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &row.key,
        next_doc.clone(),
        row.version,
        &cmd,
    ) {
        Ok(rec) => {
            row.doc = next_doc;
            row.version = rec.get("version").and_then(Value::as_u64);
            true
        }
        Err(_) => false,
    }
}

pub(in crate::engine::tools) fn persist_dependent_launch_failure(
    client: &StorageV2Client,
    owner: u64,
    row: &mut AssignmentRow,
    dep_asgn_id: &str,
    tag: &str,
    detail: String,
) {
    let mut next_doc = row.doc.clone();
    next_doc["status"] = json!("failed");
    next_doc["error_detail"] = json!(detail);
    next_doc["updated_at"] = json!(now_iso());
    next_doc["updated_at_ms"] = json!(now_unix_ms());
    if let Some(obj) = next_doc.as_object_mut() {
        obj.remove("pending_launch");
        obj.remove("waiting_on");
    }
    let cmd = format!(
        "delegate-dep-{tag}:{dep_asgn_id}:v{}",
        row.version.unwrap_or(0)
    );
    match record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &row.key,
        next_doc.clone(),
        row.version,
        &cmd,
    ) {
        Ok(rec) => {
            row.doc = next_doc;
            row.version = rec.get("version").and_then(Value::as_u64);
        }
        Err(err) => {
            eprintln!(
                "persist_dependent_launch_failure: failed updating assignment={dep_asgn_id}: {err}"
            );
            row.doc = next_doc;
        }
    }
}

pub(in crate::engine::tools) fn launch_claimed_dependent_assignment(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    row: &mut AssignmentRow,
    prereq_docs: &[Value],
    data_root: &Path,
) -> LaunchClaimOutcome {
    let dep_doc = row.doc.clone();
    let dep_asgn_id = dep_doc["assignment_id"]
        .as_str()
        .unwrap_or(&row.key)
        .to_owned();
    let pending = &dep_doc["pending_launch"];
    let project_path = dep_doc["project_path"].as_str().unwrap_or("").to_owned();
    let worker_conv_id = dep_doc["worker_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    if worker_conv_id.is_empty() {
        persist_dependent_launch_failure(
            client,
            owner,
            row,
            &dep_asgn_id,
            "launchfail",
            "Missing worker_conversation_id on dependent assignment".to_owned(),
        );
        return LaunchClaimOutcome::Failed;
    }
    let objective = pending["objective"]
        .as_str()
        .or_else(|| dep_doc["objective"].as_str())
        .unwrap_or("")
        .to_owned();
    let context_note = pending["context"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let acceptance = pending["acceptance_criteria"]
        .as_str()
        .or_else(|| dep_doc["acceptance_criteria"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let title = pending["title"]
        .as_str()
        .or_else(|| dep_doc["title"].as_str())
        .unwrap_or(&dep_asgn_id)
        .to_owned();
    let role_label = pending["role"]
        .as_str()
        .or_else(|| dep_doc["role"].as_str())
        .unwrap_or("implementer")
        .to_owned();
    let tier = pending["tier"]
        .as_str()
        .or_else(|| dep_doc["tier"].as_str())
        .unwrap_or("standard")
        .to_owned();
    let read_only = pending["read_only"]
        .as_bool()
        .or_else(|| dep_doc["read_only"].as_bool())
        .unwrap_or(false);
    let use_worktree = pending["use_worktree"].as_bool().unwrap_or(!read_only);
    let native_hint = pending
        .get("native_fallback_model")
        .and_then(Value::as_str)
        .or_else(|| dep_doc.get("native_fallback_model").and_then(Value::as_str));
    let explicit_native_override = explicit_native_model_overriding_auto_cli(
        pending
            .get("route_decision")
            .or_else(|| dep_doc.get("route_decision")),
        native_hint,
    );
    let worker_model = explicit_native_override.clone().unwrap_or_else(|| {
        pending["worker_model"]
            .as_str()
            .or_else(|| dep_doc["model"].as_str())
            .unwrap_or("default")
            .to_owned()
    });
    let parent_task_id = pending["parent_task_id"].as_str().unwrap_or("");
    let resource_hints: Vec<String> = pending
        .get("resource_hints")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let project_dir = PathBuf::from(&project_path);
    let chained_base_ref = match resolve_prereq_base_ref(&project_dir, &project_path, prereq_docs) {
        Ok(base_ref) => base_ref,
        Err(conflict_detail) => {
            let mut next_doc = row.doc.clone();
            next_doc["status"] = json!("blocked");
            next_doc["error_code"] = json!("dependency_merge_conflict");
            next_doc["error_detail"] = json!(conflict_detail);
            next_doc["updated_at"] = json!(now_iso());
            next_doc["updated_at_ms"] = json!(now_unix_ms());
            if let Some(obj) = next_doc.as_object_mut() {
                obj.remove("pending_launch");
                obj.remove("waiting_on");
            }
            let cmd = format!(
                "delegate-dep-merge-conflict:{dep_asgn_id}:v{}",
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
            } else {
                row.doc = next_doc;
            }
            return LaunchClaimOutcome::Failed;
        }
    };
    let (worker_workspace, branch, base_sha) = match prepare_worker_workspace_from_ref(
        &project_dir,
        Some(data_root),
        &dep_asgn_id,
        use_worktree,
        read_only,
        chained_base_ref.as_deref(),
    ) {
        Ok(ws) => ws,
        Err(err) => {
            persist_dependent_launch_failure(client, owner, row, &dep_asgn_id, "wsfail", err);
            return LaunchClaimOutcome::Failed;
        }
    };
    let worker_workspace_str = normalize_project_path(&worker_workspace.to_string_lossy());

    let mut prompt = format!("# Delegated Assignment ({dep_asgn_id})\n\n## Objective\n{objective}");
    if let Some(ctx_text) = context_note {
        prompt.push_str(&format!("\n\n## Context\n{ctx_text}"));
    }
    if let Some(acc) = acceptance {
        prompt.push_str(&format!("\n\n## Acceptance & Verification\n{acc}"));
    }
    append_completed_prereqs_to_prompt(&mut prompt, prereq_docs);
    prompt.push_str(&format!(
        "\n\n## Workspace\n- Working directory: `{worker_workspace_str}`\n- Canonical project: `{project_path}`"
    ));
    if let Some(ref b) = branch {
        prompt.push_str(&format!("\n- Isolated git branch: `{b}`"));
    }
    if !resource_hints.is_empty() {
        prompt.push_str(&format!(
            "\n\n## Resource Hints from Coordinator\nProactively leverage these attached resources (inspect live details via `resource_brief`): {}",
            resource_hints.join(", ")
        ));
    }

    let launch_now_ms = now_unix_ms();
    let scope = json!({
        "owner": owner,
        "assignmentId": dep_asgn_id,
        "parentConversationId": parent_conv_id,
        "parentTaskId": parent_task_id,
        "projectPath": project_path,
        "workspace": worker_workspace_str,
        "branch": branch,
        "baseCommit": base_sha,
        "title": title,
        "role": role_label,
        "readOnly": read_only,
        "createdAtMs": launch_now_ms,
    });
    let mut worker_cfg = Map::new();
    worker_cfg.insert("model".into(), json!(worker_model));
    if let Some(wc) = pending.get("work_class").and_then(Value::as_str) {
        worker_cfg.insert("workClass".into(), json!(wc));
    }
    if !resource_hints.is_empty() {
        worker_cfg.insert("resourceHints".into(), json!(resource_hints));
    }
    let ext_sel = if explicit_native_override.is_some() {
        None
    } else {
        pending
            .get("external_runtime_selection")
            .filter(|v| v.is_object())
            .cloned()
    };
    if explicit_native_override.is_none()
        && (pending["use_opencode"].as_bool() == Some(true) || ext_sel.is_some())
    {
        if let Some(ref sel) = ext_sel {
            worker_cfg.insert("externalRuntime".into(), sel.clone());
        }
        if let Some(acct) = pending
            .get("external_antigravity_account")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            worker_cfg.insert(tofu_oauth::antigravity::ATTEMPT_ACCOUNT.into(), json!(acct));
        }
        if let Some(nf) = pending.get("native_fallback_model").and_then(Value::as_str) {
            worker_cfg.insert("nativeFallbackModel".into(), json!(nf));
        }
        worker_cfg.insert(
            "autoFallbackOnFreeFailure".into(),
            json!(pending["auto_fallback_on_free_failure"]
                .as_bool()
                .unwrap_or(true)),
        );
        if let Some(fb) = pending
            .get("external_fallback_models")
            .or_else(|| pending.get("opencode_fallback_models"))
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            worker_cfg.insert("externalFallbackModels".into(), Value::Array(fb.clone()));
            if pending["use_opencode"].as_bool() == Some(true) {
                worker_cfg.insert("opencodeFallbackModels".into(), Value::Array(fb.clone()));
            }
        }
    }
    worker_cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    worker_cfg.insert("projectPath".into(), json!(worker_workspace_str));
    worker_cfg.insert("workspace".into(), json!(worker_workspace_str));
    worker_cfg.insert("canonicalProjectPath".into(), json!(project_path));
    worker_cfg.insert("codeExecEnabled".into(), json!(!read_only));
    worker_cfg.insert("workerReadOnly".into(), json!(read_only));
    worker_cfg.insert(DELEGATED_WORKER_SCOPE_KEY.into(), scope.clone());

    if let Err(err) = apply_worker_external_runtime_admission(
        &mut worker_cfg,
        native_hint,
        client,
        owner,
        &[parent_conv_id, worker_conv_id.as_str()],
        &role_label,
        &tier,
        Some(data_root),
    ) {
        let cleanup = cleanup_managed_worker_worktree(
            &project_dir,
            &worker_workspace,
            branch.as_deref(),
            false,
            true,
        );
        if cleanup.get("ok").and_then(Value::as_bool) == Some(false) {
            eprintln!(
                "[coordination] failed cleaning up dependent worktree assignment={dep_asgn_id}: {cleanup}"
            );
        }
        persist_dependent_launch_failure(client, owner, row, &dep_asgn_id, "routefail", err);
        return LaunchClaimOutcome::Failed;
    }
    let effective_model = worker_cfg
        .get("model")
        .cloned()
        .unwrap_or_else(|| json!(worker_model));
    let effective_external_runtime = worker_cfg.get("externalRuntime").cloned();
    let mut defaults_settings = json!({
        "model": effective_model,
        "projectPath": worker_workspace_str,
        "canonicalProjectPath": project_path,
        "sessionRole": "task_worker_l2",
        "workerAssignmentId": dep_asgn_id,
        "parentConversationId": parent_conv_id,
        "_coordinatorSource": parent_conv_id,
        "codeExecEnabled": !read_only,
        "workerReadOnly": read_only,
        DELEGATED_WORKER_SCOPE_KEY: scope,
    });
    if let Some(ref sel) = effective_external_runtime {
        defaults_settings["externalRuntime"] = sel.clone();
    }
    if let Some(nf) = worker_cfg
        .get("nativeFallbackModel")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or(native_hint.filter(|s| !s.trim().is_empty()))
    {
        defaults_settings["nativeFallbackModel"] = json!(nf);
    }
    if let Some(auto_fb) = worker_cfg.get("autoFallbackOnFreeFailure") {
        defaults_settings["autoFallbackOnFreeFailure"] = auto_fb.clone();
    }
    if let Some(oc_fbs) = worker_cfg.get("opencodeFallbackModels") {
        defaults_settings["opencodeFallbackModels"] = oc_fbs.clone();
    }
    let defaults = json!({
        "allowCreate": true,
        "title": title,
        "createdAt": launch_now_ms,
        "settings": defaults_settings,
    });

    let turn_cmd = format!("delegate-dep-turn:{dep_asgn_id}");
    match enqueue_live_turn(
        client,
        owner,
        &worker_conv_id,
        &prompt,
        "virtual_user",
        worker_cfg,
        Some(defaults),
        None,
        true,
        false,
        &turn_cmd,
    ) {
        Ok(created) => {
            let attempt_id = created["attempt"]["attemptId"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let turn_id = created["turn"]["turnId"]
                .as_str()
                .or_else(|| created["outputTurn"]["turnId"].as_str())
                .unwrap_or("")
                .to_owned();
            let task_id = created["attempt"]["taskId"]
                .as_str()
                .unwrap_or("")
                .to_owned();

            let running_now_ms = now_unix_ms();
            let running_iso = now_iso();
            let mut next_doc = row.doc.clone();
            next_doc["status"] = json!("running");
            next_doc["workspace"] = json!(worker_workspace_str);
            next_doc["branch"] = json!(branch);
            next_doc["base_commit"] = json!(base_sha);
            next_doc["turn_id"] = json!(turn_id);
            next_doc["attempt_id"] = json!(attempt_id);
            next_doc["task_id"] = json!(task_id);
            if let Some(ref native_model) = explicit_native_override {
                next_doc["model"] = json!(native_model);
                next_doc["external_runtime"] = Value::Null;
                next_doc["runtime"] = json!("tofu");
            }
            next_doc["updated_at"] = json!(running_iso);
            next_doc["updated_at_ms"] = json!(running_now_ms);
            if let Some(obj) = next_doc.as_object_mut() {
                obj.remove("pending_launch");
                obj.remove("waiting_on");
            }
            let running_cmd = format!(
                "delegate-dep-running:{dep_asgn_id}:v{}",
                row.version.unwrap_or(0)
            );
            match record_put(
                client,
                owner,
                WORKER_ASSIGNMENT_NAMESPACE,
                &row.key,
                next_doc.clone(),
                row.version,
                &running_cmd,
            ) {
                Ok(rec) => {
                    row.doc = next_doc;
                    row.version = rec.get("version").and_then(Value::as_u64);
                }
                Err(_) => {
                    if let Ok(Some((_, mut live_doc, live_ver))) =
                        find_assignment(client, owner, &dep_asgn_id)
                    {
                        merge_enqueued_assignment_doc(
                            &mut live_doc,
                            &turn_id,
                            &attempt_id,
                            &task_id,
                            &running_iso,
                            running_now_ms,
                        );
                        if live_doc["workspace"].as_str().is_none_or(str::is_empty) {
                            live_doc["workspace"] = json!(worker_workspace_str);
                            live_doc["branch"] = json!(branch);
                            live_doc["base_commit"] = json!(base_sha);
                        }
                        if let Some(obj) = live_doc.as_object_mut() {
                            obj.remove("pending_launch");
                            obj.remove("waiting_on");
                        }
                        let merge_cmd = format!(
                            "delegate-dep-merge:{dep_asgn_id}:v{}",
                            live_ver.unwrap_or(0)
                        );
                        if let Ok(rec) = record_put(
                            client,
                            owner,
                            WORKER_ASSIGNMENT_NAMESPACE,
                            &row.key,
                            live_doc.clone(),
                            live_ver,
                            &merge_cmd,
                        ) {
                            row.doc = live_doc;
                            row.version = rec.get("version").and_then(Value::as_u64);
                        }
                    }
                }
            }

            let dep_board_keys = extract_board_task_keys(&row.doc);
            if !dep_board_keys.is_empty() {
                sync_board_for_assignment_lifecycle(
                    client,
                    owner,
                    &project_path,
                    parent_conv_id,
                    &dep_asgn_id,
                    &dep_board_keys,
                    BoardLifecycleSync::Dispatched,
                );
            }

            // Initialize optional independent review loop if configured.
            let mut review_loop_init_error: Option<String> = None;
            if let (Some(spec), Some(loop_id)) = (
                pending.get("review_spec").filter(|v| v.is_object()),
                pending
                    .get("review_loop_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
            ) {
                let subject = spec["subject"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&objective);
                let binding_rev = record_get(
                    client,
                    owner,
                    COORDINATION_BINDING_NAMESPACE,
                    &binding_key(owner, &project_path),
                )
                .ok()
                .and_then(|r| r.get("version").and_then(Value::as_u64));
                let loop_record = json!({
                    "loopId": loop_id,
                    "owner": owner,
                    "projectPath": project_path,
                    "coordinatorId": parent_conv_id,
                    "tenantId": client.tenant_id(),
                    "bindingRevision": binding_rev,
                    "title": title,
                    "subject": subject,
                    "reviewers": spec["reviewers"],
                    "authorAssignmentId": dep_asgn_id,
                    "rounds": [],
                    "outcome": Value::Null,
                    "createdAt": launch_now_ms,
                    "updatedAt": launch_now_ms,
                });
                let loop_key = review_loop_key(owner, &project_path, loop_id);
                if let Err(err) = record_put(
                    client,
                    owner,
                    REVIEW_LOOP_NAMESPACE,
                    &loop_key,
                    loop_record,
                    None,
                    &format!("review-loop-dep-init:{loop_id}"),
                ) {
                    eprintln!(
                        "launch_claimed_dependent_assignment: review loop init persistence failed assignment={dep_asgn_id} loop={loop_id}: {err}"
                    );
                    review_loop_init_error = Some(err);
                }
            }

            let mut launched = json!({
                "assignment_id": dep_asgn_id,
                "worker_conversation_id": worker_conv_id,
                "title": title,
                "branch": branch,
                "workspace": worker_workspace_str,
                "turn_id": turn_id,
            });
            if let Some(err) = review_loop_init_error {
                launched["review_loop_init_error"] = json!(err);
            }
            LaunchClaimOutcome::Launched(launched)
        }
        Err(err) if is_command_id_reused_error(&err) => {
            // A prior process already committed `delegate-dep-turn:{dep_asgn_id}`;
            // never delete its worktree or falsely mark it failed.
            eprintln!(
                "launch_claimed_dependent_assignment: assignment={dep_asgn_id} turn already committed ({turn_cmd}): {err}"
            );
            LaunchClaimOutcome::AlreadySubmitted
        }
        Err(err) => {
            let cleanup = cleanup_managed_worker_worktree(
                &project_dir,
                &worker_workspace,
                branch.as_deref(),
                false,
                true,
            );
            if cleanup.get("ok").and_then(Value::as_bool) == Some(false) {
                eprintln!(
                    "[coordination] failed cleaning up dependent worktree on launch error assignment={dep_asgn_id}: {cleanup}"
                );
            }
            persist_dependent_launch_failure(
                client,
                owner,
                row,
                &dep_asgn_id,
                "launchfail",
                format!(
                    "Failed auto-launching dependent worker after prerequisites completed: {err}"
                ),
            );
            LaunchClaimOutcome::Failed
        }
    }
}

pub(in crate::engine::tools) fn claim_and_launch_waiting_assignment(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    row: &mut AssignmentRow,
    prereq_docs: &[Value],
    data_root: &Path,
) -> Option<LaunchClaimOutcome> {
    let dep_asgn_id = row.doc["assignment_id"]
        .as_str()
        .unwrap_or(&row.key)
        .to_owned();
    // Atomically claim the launch with expected_version CAS so concurrent
    // settlements or sweeps never double-launch the same dependent assignment.
    let mut claiming_doc = row.doc.clone();
    claiming_doc["status"] = json!("launching");
    claiming_doc["updated_at"] = json!(now_iso());
    claiming_doc["updated_at_ms"] = json!(now_unix_ms());
    let claim_cmd = format!(
        "delegate-dep-claim:{dep_asgn_id}:v{}",
        row.version.unwrap_or(0)
    );
    match record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &row.key,
        claiming_doc.clone(),
        row.version,
        &claim_cmd,
    ) {
        Ok(rec) => {
            row.doc = claiming_doc;
            row.version = rec.get("version").and_then(Value::as_u64);
        }
        Err(_) => return None,
    }
    Some(launch_claimed_dependent_assignment(
        client,
        owner,
        parent_conv_id,
        row,
        prereq_docs,
        data_root,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(in crate::engine::tools) fn advance_waiting_assignment(
    client: &StorageV2Client,
    owner: u64,
    snapshot: &mut AssignmentSnapshot,
    idx: usize,
    data_root: &Path,
    queue: &mut std::collections::VecDeque<(String, String)>,
    launched: &mut Vec<Value>,
    blocked: &mut Vec<Value>,
) -> bool {
    let Some((dep_asgn_id, parent_conv_id, deps, existing_waiting_on)) =
        snapshot.rows.get(idx).and_then(|row| {
            if row.doc["status"].as_str() != Some("waiting_dependencies") {
                return None;
            }
            let aid = row.doc["assignment_id"]
                .as_str()
                .unwrap_or(&row.key)
                .to_owned();
            let parent = row.doc["parent_conversation_id"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let deps = assignment_dependencies(&row.doc);
            let waiting_on: Vec<String> = row
                .doc
                .get("waiting_on")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Some((aid, parent, deps, waiting_on))
        })
    else {
        return false;
    };

    match evaluate_assignment_dependencies(client, owner, snapshot, &deps) {
        DepEval::Blocked { dep_id, reason } => {
            if let Some(row) = snapshot.rows.get_mut(idx) {
                if block_dependent_assignment(client, owner, row, &dep_id, &reason) {
                    blocked.push(json!({
                        "assignment_id": dep_asgn_id,
                        "blocked_by": dep_id,
                        "status": "blocked",
                    }));
                    queue.push_back((dep_asgn_id, "blocked".to_owned()));
                    return true;
                }
            }
            false
        }
        DepEval::StillWaiting(still_waiting) => {
            if still_waiting != existing_waiting_on {
                if let Some(row) = snapshot.rows.get_mut(idx) {
                    let mut next_doc = row.doc.clone();
                    next_doc["waiting_on"] = json!(still_waiting);
                    next_doc["updated_at"] = json!(now_iso());
                    next_doc["updated_at_ms"] = json!(now_unix_ms());
                    let cmd = format!(
                        "delegate-dep-progress:{dep_asgn_id}:v{}",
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
                    }
                }
            }
            false
        }
        DepEval::Ready(prereq_docs) => {
            let Some(row) = snapshot.rows.get_mut(idx) else {
                return false;
            };
            match claim_and_launch_waiting_assignment(
                client,
                owner,
                &parent_conv_id,
                row,
                &prereq_docs,
                data_root,
            ) {
                Some(LaunchClaimOutcome::Launched(entry)) => {
                    launched.push(entry);
                    true
                }
                Some(LaunchClaimOutcome::Failed) => {
                    queue.push_back((dep_asgn_id, "failed".to_owned()));
                    true
                }
                Some(LaunchClaimOutcome::AlreadySubmitted) | None => false,
            }
        }
    }
}

pub(in crate::engine::tools) fn propagate_dependent_assignments(
    client: &StorageV2Client,
    owner: u64,
    parent_filter: Option<&str>,
    snapshot: &mut AssignmentSnapshot,
    mut queue: std::collections::VecDeque<(String, String)>,
    data_root: &Path,
) -> (Vec<Value>, Vec<Value>, usize) {
    let mut launched = Vec::new();
    let mut blocked = Vec::new();
    let mut transitioned = 0usize;

    while let Some((cur_id, cur_status)) = queue.pop_front() {
        let candidate_indices: Vec<usize> = snapshot
            .rows
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                if let Some(want_parent) = parent_filter {
                    if row.doc["parent_conversation_id"].as_str() != Some(want_parent) {
                        return None;
                    }
                }
                if row.doc["status"].as_str() != Some("waiting_dependencies") {
                    return None;
                }
                let depends_on_cur = row
                    .doc
                    .get("dependencies")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().filter_map(Value::as_str).any(|d| d == cur_id));
                depends_on_cur.then_some(idx)
            })
            .collect();

        for idx in candidate_indices {
            if cur_status != "completed" {
                let Some(row) = snapshot.rows.get_mut(idx) else {
                    continue;
                };
                if row.doc["status"].as_str() != Some("waiting_dependencies") {
                    continue;
                }
                let dep_asgn_id = row.doc["assignment_id"]
                    .as_str()
                    .unwrap_or(&row.key)
                    .to_owned();
                if block_dependent_assignment(client, owner, row, &cur_id, &cur_status) {
                    blocked.push(json!({
                        "assignment_id": dep_asgn_id,
                        "blocked_by": cur_id,
                        "status": "blocked",
                    }));
                    queue.push_back((dep_asgn_id, "blocked".to_owned()));
                    transitioned += 1;
                }
                continue;
            }
            if advance_waiting_assignment(
                client,
                owner,
                snapshot,
                idx,
                data_root,
                &mut queue,
                &mut launched,
                &mut blocked,
            ) {
                transitioned += 1;
            }
        }
    }
    (launched, blocked, transitioned)
}

/// Inspect parked `waiting_dependencies` assignments owned by `parent_conv_id`
/// whenever a prerequisite `settled_assignment_id` reaches a terminal status.
/// - Reuses a single `list_owned_assignments` snapshot across the entire BFS
///   cascade and updates rows in memory as they transition.
/// - On `"completed"`: atomically CAS-claims ready dependents whose prerequisites
///   are all `"completed"`, prepares a fresh worktree (chaining off a single
///   unlanded same-repo prerequisite commit when applicable), injects upstream
///   evidence, and launches their live Worker Turn automatically.
/// - On non-`"completed"` (`"failed"` / `"cancelled"` / `"blocked"` / missing):
///   marks dependents `"blocked"` and cascades through any transitive dependents.
pub(in crate::engine::tools) fn release_dependent_assignments(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    settled_assignment_id: &str,
    settled_status: &str,
    data_root: &Path,
) -> (Vec<Value>, Vec<Value>) {
    let rows = match list_owned_assignments(client, owner) {
        Ok(rows) => rows,
        Err(err) => {
            eprintln!(
                "release_dependent_assignments: failed listing owned assignments for owner={owner} settled={settled_assignment_id}: {err}"
            );
            return (Vec::new(), Vec::new());
        }
    };
    let mut snapshot = AssignmentSnapshot::from_rows(rows);
    let queue = std::collections::VecDeque::from([(
        settled_assignment_id.to_owned(),
        settled_status.to_owned(),
    )]);
    let (launched, blocked, _) = propagate_dependent_assignments(
        client,
        owner,
        Some(parent_conv_id),
        &mut snapshot,
        queue,
        data_root,
    );
    (launched, blocked)
}
