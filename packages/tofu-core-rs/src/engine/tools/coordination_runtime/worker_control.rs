//! Project worker inspection, dispatch, cancellation, review, and completion tools.

use super::*;

pub(in crate::engine::tools) fn list_owned_assignments(
    client: &StorageV2Client,
    owner: u64,
) -> Result<Vec<(String, Value, Option<u64>)>, String> {
    let prefix = format!("{owner}:");
    let prefixed = record_list_all(client, owner, WORKER_ASSIGNMENT_NAMESPACE, Some(&prefix))?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for row in prefixed {
        let key = row["key"].as_str().unwrap_or("").to_owned();
        let val = row["value"].clone();
        if !val.is_object() {
            continue;
        }
        let aid = val["assignment_id"].as_str().unwrap_or(&key).to_owned();
        if seen.insert(aid) {
            out.push((key, val, row.get("version").and_then(Value::as_u64)));
        }
    }
    // Read fallback for legacy unprefixed `asgn-*` records.
    if let Ok(legacy) = record_list_all(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        Some(tofu_contracts::worker_assignment::LEGACY_KEY_PREFIX),
    ) {
        for row in legacy {
            let key = row["key"].as_str().unwrap_or("").to_owned();
            let val = row["value"].clone();
            if !val.is_object() {
                continue;
            }
            if let Some(rec_owner) = val.get("owner").and_then(Value::as_u64) {
                if rec_owner != owner {
                    continue;
                }
            }
            let aid = val["assignment_id"].as_str().unwrap_or(&key).to_owned();
            if seen.insert(aid) {
                out.push((key, val, row.get("version").and_then(Value::as_u64)));
            }
        }
    }
    Ok(out)
}

pub(in crate::engine::tools) fn tool_get_project_workers(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let scope = args
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("project");
    let include_completed = args
        .get("include_completed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 100) as usize;
    let target_project = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(str::trim);
    let filter_project = match target_project {
        Some("all") => None,
        Some(p) if !p.is_empty() => Some(normalize_project_path(p)),
        _ if scope == "all"
            || cc.role == SessionRole::GlobalRouterL0 && target_project.is_none() =>
        {
            None
        }
        _ => Some(effective_project_path(cc, args)),
    };

    let rows = match list_owned_assignments(cc.storage.client, cc.storage.owner_user_id) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error listing project workers: {err}"),
                is_error: true,
            };
        }
    };

    let mut workers: Vec<Value> = rows
        .into_iter()
        .map(|(_, doc, _)| doc)
        .filter(|doc| {
            if let Some(ref proj) = filter_project {
                let p = doc["project_path"].as_str().unwrap_or("");
                if normalize_project_path(p) != *proj
                    && doc["parent_conversation_id"].as_str() != Some(cc.storage.conversation_id)
                {
                    return false;
                }
            }
            let st = doc["status"].as_str().unwrap_or("");
            if scope == "active" || !include_completed {
                matches!(
                    st,
                    "running" | "pending" | "queued" | "waiting_dependencies"
                )
            } else {
                true
            }
        })
        .collect();
    workers.sort_by(|a, b| {
        let ta = a["created_at_ms"].as_u64().unwrap_or(0);
        let tb = b["created_at_ms"].as_u64().unwrap_or(0);
        tb.cmp(&ta)
    });
    workers.truncate(limit);

    ToolRun::Finished {
        output: json!({
            "count": workers.len(),
            "project_filter": filter_project,
            "workers": workers,
        })
        .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn find_assignment(
    client: &StorageV2Client,
    owner: u64,
    id_or_conv: &str,
) -> Result<Option<(String, Value, Option<u64>)>, String> {
    let prefixed_key = if id_or_conv.starts_with(&format!("{owner}:")) {
        id_or_conv.to_owned()
    } else {
        worker_assignment_key(owner, id_or_conv)
    };
    let direct_prefixed = record_get(client, owner, WORKER_ASSIGNMENT_NAMESPACE, &prefixed_key)?;
    if direct_prefixed.get("value").is_some_and(Value::is_object) {
        return Ok(Some((
            prefixed_key,
            direct_prefixed["value"].clone(),
            direct_prefixed.get("version").and_then(Value::as_u64),
        )));
    }
    // Legacy unprefixed fallback (`asgn-*`).
    if prefixed_key != id_or_conv {
        let direct_legacy = record_get(client, owner, WORKER_ASSIGNMENT_NAMESPACE, id_or_conv)?;
        if direct_legacy.get("value").is_some_and(Value::is_object) {
            return Ok(Some((
                id_or_conv.to_owned(),
                direct_legacy["value"].clone(),
                direct_legacy.get("version").and_then(Value::as_u64),
            )));
        }
    }
    for (key, val, ver) in list_owned_assignments(client, owner)? {
        if val["worker_conversation_id"].as_str() == Some(id_or_conv)
            || val["assignment_id"].as_str() == Some(id_or_conv)
            || key == id_or_conv
        {
            return Ok(Some((key, val, ver)));
        }
    }
    Ok(None)
}

pub(in crate::engine::tools) fn tool_get_project_assignment(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output:
                "Error: get_project_assignment requires `assignment_id` or `worker_conversation_id`"
                    .into(),
            is_error: true,
        };
    };
    let include_diff = args
        .get("include_diff")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let found = match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
        Ok(Some((_, doc, _))) => doc,
        Ok(None) => {
            return ToolRun::Finished {
                output: json!({"error": "assignment_not_found", "id": lookup}).to_string(),
                is_error: true,
            };
        }
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading assignment: {err}"),
                is_error: true,
            };
        }
    };

    let mut result = found.clone();
    if include_diff {
        if let Some(ws) = found["workspace"]
            .as_str()
            .filter(|s| Path::new(s).is_dir())
        {
            let ws_path = Path::new(ws);
            if is_git_repo(ws_path) {
                let status = git_output(ws_path, &["status", "--short"]).ok();
                let log = match found["base_commit"].as_str() {
                    Some(base) => {
                        git_output(ws_path, &["log", "--oneline", &format!("{base}..HEAD")]).ok()
                    }
                    None => git_output(ws_path, &["log", "--oneline", "-n", "10"]).ok(),
                };
                let diff_stat = match found["base_commit"].as_str() {
                    Some(base) => git_output(ws_path, &["diff", "--stat", base, "HEAD"]).ok(),
                    None => git_output(ws_path, &["diff", "--stat"]).ok(),
                };
                result["git"] = json!({
                    "status": status,
                    "commits": log,
                    "diff_stat": diff_stat,
                });
            }
        }
    }
    ToolRun::Finished {
        output: result.to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_dispatch_project_assignment(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: dispatch_project_assignment requires `assignment_id`".into(),
            is_error: true,
        };
    };
    let Some(instruction) = args
        .get("instruction")
        .or_else(|| args.get("brief"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: dispatch_project_assignment requires `instruction`".into(),
            is_error: true,
        };
    };
    let (key, mut doc, version) =
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({"error": "assignment_not_found", "id": lookup}).to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading assignment: {err}"),
                    is_error: true,
                };
            }
        };
    let worker_conv = doc["worker_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let workspace = doc["workspace"].as_str().unwrap_or("").to_owned();
    let project_path = doc["project_path"].as_str().unwrap_or("").to_owned();
    let assignment_id = doc["assignment_id"].as_str().unwrap_or(&key).to_owned();
    let read_only = doc["read_only"].as_bool().unwrap_or(false);
    let native_hint = doc
        .get("native_fallback_model")
        .and_then(Value::as_str)
        .or_else(|| {
            doc.pointer("/pending_launch/native_fallback_model")
                .and_then(Value::as_str)
        });
    let stored_external_runtime = doc
        .get("external_runtime")
        .filter(|v| v.is_object())
        .cloned();
    let explicit_native_override =
        explicit_native_model_overriding_auto_cli(doc.get("route_decision"), native_hint);
    let model = explicit_native_override
        .clone()
        .or_else(|| args.get("model").and_then(Value::as_str).map(str::to_owned))
        .or_else(|| doc["model"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "default".to_owned());

    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    cfg.insert("projectPath".into(), json!(workspace));
    cfg.insert("workspace".into(), json!(workspace));
    cfg.insert("canonicalProjectPath".into(), json!(project_path));
    cfg.insert("codeExecEnabled".into(), json!(!read_only));
    cfg.insert("workerReadOnly".into(), json!(read_only));
    if explicit_native_override.is_none() {
        if let Some(ext) = stored_external_runtime.as_ref() {
            cfg.insert("externalRuntime".into(), ext.clone());
        }
    }
    cfg.insert(
        DELEGATED_WORKER_SCOPE_KEY.into(),
        json!({
            "owner": cc.storage.owner_user_id,
            "assignmentId": assignment_id,
            "parentConversationId": doc["parent_conversation_id"],
            "projectPath": project_path,
            "workspace": workspace,
            "branch": doc["branch"],
            "baseCommit": doc["base_commit"],
            "title": doc["title"],
            "readOnly": read_only,
        }),
    );
    let parent_conversation_id = doc["parent_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let role_label = doc["role"].as_str().unwrap_or("implementer");
    let tier = doc["tier"].as_str().unwrap_or("standard");
    let route_admission = if let Some(ref native_model) = explicit_native_override {
        let admission =
            explicit_native_route_admission(stored_external_runtime.as_ref(), native_model);
        doc["model"] = json!(native_model);
        doc["external_runtime"] = Value::Null;
        doc["runtime"] = json!("tofu");
        Some(admission)
    } else {
        match apply_worker_external_runtime_admission(
            &mut cfg,
            native_hint,
            cc.storage.client,
            cc.storage.owner_user_id,
            &[parent_conversation_id.as_str(), worker_conv.as_str()],
            role_label,
            tier,
            cc.data_root,
        ) {
            Ok(skipped) => skipped,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error dispatching follow-up to worker {worker_conv}: {err}"),
                    is_error: true,
                };
            }
        }
    };

    let dispatch_token = dispatch_attempt_token(&doc, instruction);
    let cmd_id = cc
        .storage
        .cmd_id(&format!("dispatch-asgn:{assignment_id}:{dispatch_token}"));
    match enqueue_or_steer_live_turn(
        cc.storage.client,
        cc.storage.owner_user_id,
        &worker_conv,
        instruction,
        "virtual_user",
        cfg,
        None,
        None,
        false,
        true,
        "peer_msg",
        &cmd_id,
    ) {
        Ok(res) => {
            doc["status"] = json!("running");
            doc["updated_at"] = json!(now_iso());
            doc["updated_at_ms"] = json!(now_unix_ms());
            if let Some(new_att) = res["attempt"]["attemptId"]
                .as_str()
                .or_else(|| res["attempt_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                doc["attempt_id"] = json!(new_att);
                doc["task_id"] = json!(format!("conversation-attempt:{new_att}"));
            }
            if let Some(new_turn) = res["turn"]["turnId"]
                .as_str()
                .or_else(|| res["turn_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                doc["turn_id"] = json!(new_turn);
            }
            if let Some(ref skipped) = route_admission {
                doc["dispatch_route_admission"] = skipped.clone();
            }
            if let Some(obj) = doc.as_object_mut() {
                obj.remove("settled_attempt_id");
                obj.remove("settled_empty");
                obj.remove("parent_notified_status");
                obj.remove("parent_notified_attempt_id");
            }
            if let Err(err) = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &key,
                doc,
                version,
                &cc.storage.cmd_id(&format!(
                    "dispatch-asgn-rec:{assignment_id}:{dispatch_token}"
                )),
            ) {
                return ToolRun::Finished {
                    output: format!(
                        "Follow-up dispatched to worker {worker_conv} but assignment record update failed: {err}"
                    ),
                    is_error: true,
                };
            }
            ToolRun::Finished {
                output: {
                    let mut out = json!({
                    "ok": true,
                    "assignment_id": assignment_id,
                    "worker_conversation_id": worker_conv,
                    "status": "running",
                    "delivery": res["delivery"],
                    "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                    "queue_id": res["queue_id"],
                    });
                    if let Some(ref skipped) = route_admission {
                        out["route_admission"] = skipped.clone();
                    }
                    out.to_string()
                },
                is_error: false,
            }
        }
        Err(err) => ToolRun::Finished {
            output: format!("Error dispatching follow-up to worker {worker_conv}: {err}"),
            is_error: true,
        },
    }
}

pub(in crate::engine::tools) fn cancel_conversation_execution(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    registry: Option<&ActiveTurnRegistry>,
    reason: &str,
    cmd_tag: &str,
) -> Result<Value, String> {
    let mut cancelled_local = 0usize;
    let mut cancelled_jobs = Vec::new();
    let mut cancel_errors = Vec::new();
    let jobs = list_active_conversation_jobs(client, owner, Some(conv_id))?;
    let now_ms = now_unix_ms();
    for job in jobs {
        if let Some(task_id) = job_task_id(&job) {
            if let Some(reg) = registry {
                if reg.abort_owned(owner, task_id, reason).is_some() {
                    cancelled_local += 1;
                }
            }
            let cancel_p = json!({
                "user_id": owner,
                "task_id": task_id,
                "now_ms": now_ms,
                "reason": reason,
            });
            match client.command(
                "worker_job.request_cancel",
                cancel_p.as_object(),
                Some(&format!("{cmd_tag}:{task_id}")),
                None,
            ) {
                Ok(_) => cancelled_jobs.push(task_id.to_owned()),
                Err(err) => cancel_errors.push(json!({
                    "task_id": task_id,
                    "error": err.diagnostic(),
                })),
            }
        }
    }
    Ok(json!({
        "conversation_id": conv_id,
        "cancelled_local": cancelled_local,
        "cancelled_jobs": cancelled_jobs,
        "errors": cancel_errors,
    }))
}

pub(in crate::engine::tools) fn tool_cancel_project_work(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output:
                "Error: cancel_project_work requires `assignment_id` or `worker_conversation_id`"
                    .into(),
            is_error: true,
        };
    };
    // A cancellation is machine-readable: a closed cause set, the actor the
    // runtime already knows, and the caller's prose kept as a separate note.
    // `reason` stays optional and a bare prose call records `unspecified`
    // rather than an absent cause.
    let cause = match cancel_cause::normalize_cause(args.get("cause").and_then(Value::as_str)) {
        Ok(cause) => cause,
        Err(refused) => {
            return ToolRun::Finished {
                output: format!("Error: cancel_project_work {refused}"),
                is_error: true,
            };
        }
    };
    let note = args
        .get("reason")
        .or_else(|| args.get("note"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let record = CancelRecord::new(cause, cc.actor(cancel_cause::CANCEL_TOOL), note);
    // The abort reason the attempt and every reader resolve: cause plus actor,
    // never the caller's sentence.
    let reason = record.encode();
    let (key, mut doc, version) =
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return match cancel_conversation_execution(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    lookup.trim(),
                    cc.registry,
                    &reason,
                    &cc.storage.cmd_id("cancel-work"),
                ) {
                    Ok(res) => ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "status": "cancelled",
                            "cancel_cause": record.cause,
                            "cancel_actor": record.actor.to_json(),
                            "cancel_note": record.note,
                            "cancel": res,
                        })
                        .to_string(),
                        is_error: false,
                    },
                    Err(err) => ToolRun::Finished {
                        output: format!("Error cancelling conversation {}: {err}", lookup.trim()),
                        is_error: true,
                    },
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading assignment: {err}"),
                    is_error: true,
                };
            }
        };
    let assignment_id = doc["assignment_id"].as_str().unwrap_or(&key).to_owned();
    let worker_conv = doc["worker_conversation_id"]
        .as_str()
        .unwrap_or(lookup.trim())
        .to_owned();
    let parent_conv = doc["parent_conversation_id"]
        .as_str()
        .unwrap_or(cc.storage.conversation_id)
        .to_owned();
    let was_parked = doc["status"].as_str() == Some("waiting_dependencies");
    let cancel_res = if was_parked {
        json!({
            "conversation_id": worker_conv,
            "cancelled_local": 0,
            "cancelled_jobs": [],
            "parked_before_launch": true,
        })
    } else {
        match cancel_conversation_execution(
            cc.storage.client,
            cc.storage.owner_user_id,
            &worker_conv,
            cc.registry,
            &reason,
            &cc.storage.cmd_id(&format!("cancel-work:{assignment_id}")),
        ) {
            Ok(res) => res,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error cancelling worker {worker_conv}: {err}"),
                    is_error: true,
                };
            }
        }
    };
    let no_live_turn = was_parked
        || (cancel_res["cancelled_local"].as_u64() == Some(0)
            && cancel_res["cancelled_jobs"]
                .as_array()
                .is_none_or(Vec::is_empty));
    doc["status"] = json!("cancelled");
    if let Some(obj) = doc.as_object_mut() {
        obj.remove("pending_launch");
        obj.remove("waiting_on");
        obj.remove("settled_empty");
        if no_live_turn {
            if let Some(active_attempt) = obj
                .get("attempt_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            {
                obj.insert("settled_attempt_id".into(), json!(active_attempt));
                obj.insert("parent_notified_status".into(), json!("cancelled"));
                obj.insert("parent_notified_attempt_id".into(), json!(active_attempt));
                obj.insert("parent_notified".into(), json!(true));
            } else {
                obj.remove("settled_attempt_id");
            }
        } else {
            obj.remove("settled_attempt_id");
        }
    }
    // Additive: the rendered structured reason keeps the existing `cancel_reason`
    // key readable, while `cancel_cause`/`cancel_actor`/`cancel_note` make the
    // who and the why machine-readable. Rows written before this contract keep
    // their prose in `cancel_reason` and read back as legacy.
    doc["cancel_reason"] = json!(reason);
    doc["cancel_cause"] = json!(record.cause);
    doc["cancel_actor"] = record.actor.to_json();
    doc["cancel_note"] = json!(record.note);
    doc["updated_at"] = json!(now_iso());
    let proj_for_cleanup = doc["project_path"].as_str().unwrap_or("").to_owned();
    let ws_for_cleanup = doc["workspace"].as_str().unwrap_or("").to_owned();
    let branch_for_cleanup = doc["branch"].as_str().map(str::to_owned);
    let cancel_board_keys = extract_board_task_keys(&doc);
    let cancel_persist = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        WORKER_ASSIGNMENT_NAMESPACE,
        &key,
        doc,
        version,
        &cc.storage
            .cmd_id(&format!("cancel-work-rec:{assignment_id}")),
    );
    if cancel_persist.is_ok() && !proj_for_cleanup.is_empty() {
        sync_board_for_assignment_lifecycle(
            cc.storage.client,
            cc.storage.owner_user_id,
            &proj_for_cleanup,
            &parent_conv,
            &assignment_id,
            &cancel_board_keys,
            BoardLifecycleSync::Cancelled { reason: &reason },
        );
    }
    let worktree_cleanup = if !was_parked
        && no_live_turn
        && !proj_for_cleanup.is_empty()
        && !ws_for_cleanup.is_empty()
    {
        cleanup_settled_worker_worktree_if_merged(
            Path::new(&proj_for_cleanup),
            Path::new(&ws_for_cleanup),
            branch_for_cleanup.as_deref(),
            true,
        )
    } else {
        Value::Null
    };
    let (_, blocked_deps) = if let Some(root) = cc.data_root {
        release_dependent_assignments(
            cc.storage.client,
            cc.storage.owner_user_id,
            &parent_conv,
            &assignment_id,
            "cancelled",
            root,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    if let Err(err) = cancel_persist {
        eprintln!(
            "tool_cancel_project_work: assignment cancellation persistence failed assignment={assignment_id} worker={worker_conv}: {err}"
        );
        return ToolRun::Finished {
            output: format!(
                "Worker {worker_conv} cancellation was issued but assignment {assignment_id} record update failed: {err}"
            ),
            is_error: true,
        };
    }
    ToolRun::Finished {
        output: json!({
            "ok": true,
            "assignment_id": assignment_id,
            "worker_conversation_id": worker_conv,
            "status": "cancelled",
            "cancel_cause": record.cause,
            "cancel_actor": record.actor.to_json(),
            "cancel_note": record.note,
            "blocked_dependents": blocked_deps,
            "cancel": cancel_res,
            "worktree_cleanup": worktree_cleanup,
        })
        .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn review_refusal(
    error: tofu_project::error::ProjectError,
) -> ToolRun {
    ToolRun::Finished {
        output: error.to_json_string(),
        is_error: true,
    }
}

pub(in crate::engine::tools) fn review_input_error(
    code: &str,
    message: impl Into<String>,
) -> ToolRun {
    ToolRun::Finished {
        output: json!({
            "ok": false,
            "error": code,
            "detail": message.into(),
        })
        .to_string(),
        is_error: true,
    }
}

/// Acceptance checks declared on a delegated assignment. Newer dispatch
/// records carry `request.acceptance` (numbered checks); legacy flat records
/// carry `acceptance_criteria` (one concrete requirement string).
pub(in crate::engine::tools) fn assignment_acceptance_checks(doc: &Value) -> Vec<String> {
    let mut checks: Vec<String> = Vec::new();
    for pointer in ["/request/acceptance", "/acceptance"] {
        if let Some(items) = doc.pointer(pointer).and_then(Value::as_array) {
            for item in items {
                if let Some(text) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    checks.push(text.to_owned());
                }
            }
            if !checks.is_empty() {
                return checks;
            }
        }
    }
    for key in ["acceptance_criteria", "acceptance"] {
        if let Some(text) = doc
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            checks.push(text.to_owned());
            break;
        }
    }
    checks
}

pub(in crate::engine::tools) fn parse_acceptance_results(
    args: &Value,
) -> Result<Vec<Value>, String> {
    let Some(raw) = args.get("acceptance_results") else {
        return Ok(Vec::new());
    };
    let items = raw
        .as_array()
        .ok_or_else(|| "acceptance_results must be an array".to_owned())?;
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("acceptance_results[{idx}] must be an object"))?;
        if let Some(extra) = obj
            .keys()
            .find(|key| !matches!(key.as_str(), "check" | "verdict" | "evidence"))
        {
            return Err(format!(
                "acceptance_results[{idx}] has unknown field {extra:?}"
            ));
        }
        let check = obj
            .get("check")
            .and_then(Value::as_i64)
            .filter(|n| *n >= 1)
            .ok_or_else(|| format!("acceptance_results[{idx}].check must be an integer >= 1"))?;
        let verdict = obj
            .get("verdict")
            .and_then(Value::as_str)
            .filter(|v| matches!(*v, "met" | "unmet" | "unknown"))
            .ok_or_else(|| {
                format!("acceptance_results[{idx}].verdict must be one of met, unmet, unknown")
            })?;
        let evidence = obj
            .get("evidence")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!("acceptance_results[{idx}].evidence must be a nonblank string")
            })?;
        if evidence.chars().count() > 2048 {
            return Err(format!(
                "acceptance_results[{idx}].evidence exceeds 2048 characters"
            ));
        }
        out.push(json!({
            "check": check,
            "verdict": verdict,
            "evidence": evidence,
        }));
    }
    Ok(out)
}

pub(in crate::engine::tools) fn finish_board_gaps(tasks: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let mut missing_evidence = Vec::new();
    let mut incomplete_tasks = Vec::new();
    for task in tasks {
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        if status != "completed" {
            incomplete_tasks.push(json!({"title": title, "status": status}));
            continue;
        }
        if !tofu_turn_lifecycle::progress::task_completion_evidence_valid(task) {
            missing_evidence.push(json!({
                "title": title,
                "detail": "completed row has no evidence (changed files, commit SHA, verification/test result, or `verified-free: <reason>`)",
            }));
        }
    }
    (missing_evidence, incomplete_tasks)
}

pub(in crate::engine::tools) fn assignment_timestamp_ms(doc: &Value) -> u64 {
    for field in ["completed_at_ms", "updated_at_ms", "created_at_ms"] {
        if let Some(n) = doc.get(field).and_then(Value::as_u64).filter(|&n| n > 0) {
            return n;
        }
    }
    for field in ["completed_at", "updated_at", "created_at"] {
        if let Some(raw) = doc.get(field).and_then(Value::as_str) {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw.trim()) {
                if let Ok(ms) = u64::try_from(dt.timestamp_millis()) {
                    return ms;
                }
            }
        }
    }
    0
}

pub(in crate::engine::tools) fn latest_finished_request_ms(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
) -> u64 {
    let prefix = format!("req:{coordinator_id}:");
    let Ok(rows) = record_list_all(client, owner, "project.request.outcomes.v1", Some(&prefix))
    else {
        return 0;
    };
    let mut latest = 0u64;
    for row in rows {
        if let Some(key) = row.get("key").and_then(Value::as_str) {
            if let Some(raw_ms) = key.strip_prefix(&prefix) {
                if let Ok(ms) = raw_ms.trim().parse::<u64>() {
                    latest = latest.max(ms);
                }
            }
        }
        if let Some(raw) = row.pointer("/value/finished_at").and_then(Value::as_str) {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw.trim()) {
                if let Ok(ms) = u64::try_from(dt.timestamp_millis()) {
                    latest = latest.max(ms);
                }
            }
        }
    }
    latest
}

/// Completed assignments belonging to the **current request / active board**
/// carrying acceptance checks need recorded verdicts with non-empty evidence
/// for every check before the request can finish complete. Historical closed
/// assignments from prior requests (or legacy pre-`acceptance_results` accepted
/// assignments not linked to the active board) never brick completion.
pub(in crate::engine::tools) fn acceptance_evidence_gaps(
    assignments: &[(String, Value, Option<u64>)],
    coordinator_id: &str,
    project_path: &str,
    active_board_tasks: &[Value],
    active_board_task_keys: &[String],
    explicit_assignment_ids: &HashSet<String>,
    last_finished_ms: u64,
) -> Vec<Value> {
    let norm_proj = normalize_project_path(project_path);
    let mut board_linked_aids: HashSet<String> = HashSet::new();
    let mut board_key_or_title: HashSet<String> = active_board_task_keys.iter().cloned().collect();
    for task in active_board_tasks {
        if let Some(title) = task
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            board_key_or_title.insert(title.to_owned());
        }
        if let Some(aid) = task
            .pointer("/blocker/assignmentId")
            .or_else(|| task.get("assignmentId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            board_linked_aids.insert(aid.to_owned());
        }
    }

    let mut gaps = Vec::new();
    for (_, doc, _) in assignments {
        if doc.get("parent_conversation_id").and_then(Value::as_str) != Some(coordinator_id)
            || doc.get("status").and_then(Value::as_str) != Some("completed")
        {
            continue;
        }
        let doc_proj = doc
            .get("project_path")
            .or_else(|| doc.get("projectPath"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .unwrap_or_default();
        if !norm_proj.is_empty() && !doc_proj.is_empty() && doc_proj != norm_proj {
            continue;
        }
        let aid = doc
            .get("assignment_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let is_explicit =
            !explicit_assignment_ids.is_empty() && explicit_assignment_ids.contains(aid);
        let is_board_linked = board_linked_aids.contains(aid)
            || extract_board_task_keys(doc)
                .iter()
                .any(|k| board_key_or_title.contains(k));
        if !explicit_assignment_ids.is_empty() && !is_explicit && !is_board_linked {
            continue;
        }
        if !is_explicit && !is_board_linked {
            // Historical assignment from a previous completed request.
            let ts = assignment_timestamp_ms(doc);
            if last_finished_ms > 0 && ts > 0 && ts <= last_finished_ms {
                continue;
            }
            // Legacy closed/reviewed assignment predating the `acceptance_results` contract.
            let already_reviewed_closed = matches!(
                doc.get("review_status").and_then(Value::as_str),
                Some("accepted" | "rejected" | "landed")
            );
            let missing_acceptance_results_field = doc.get("acceptance_results").is_none();
            if already_reviewed_closed && missing_acceptance_results_field {
                continue;
            }
        }
        let checks = assignment_acceptance_checks(doc);
        if checks.is_empty() {
            continue;
        }
        let results = doc
            .get("acceptance_results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let missing: Vec<i64> = (1..=checks.len())
            .filter(|idx| {
                !results.iter().any(|item| {
                    item.get("check").and_then(Value::as_i64) == Some(*idx as i64)
                        && item
                            .get("verdict")
                            .and_then(Value::as_str)
                            .is_some_and(|v| matches!(v, "met" | "unknown"))
                        && item
                            .get("evidence")
                            .and_then(Value::as_str)
                            .is_some_and(|e| !e.trim().is_empty())
                })
            })
            .map(|idx| idx as i64)
            .collect();
        if !missing.is_empty() {
            gaps.push(json!({
                "assignment_id": aid,
                "title": doc.get("title").and_then(Value::as_str).unwrap_or(""),
                "missing_checks": missing,
            }));
        }
    }
    gaps
}

pub(in crate::engine::tools) fn joined_row_names(items: &[Value], key: &str) -> String {
    items
        .iter()
        .filter_map(|item| item.get(key).and_then(Value::as_str))
        .filter(|name| !name.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Gate for `finish_project_request(outcome="complete")`: every owned board row
/// must be completed with evidence, and completed assignments with acceptance
/// checks must have verdict evidence. A non-blank `override_reason` records an
/// explicit, reviewable owner override instead of bypassing silently.
pub(in crate::engine::tools) fn finish_board_gate(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> Result<Option<Value>, ToolRun> {
    let outcome = args
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("complete");
    if outcome != "complete" {
        return Ok(None);
    }
    let project_path = effective_project_path(cc, args);
    if project_path.is_empty() {
        return Ok(None);
    }
    let quoted = serde_json::to_string(&project_path).unwrap_or_else(|_| project_path.clone());
    let head_key = format!(
        "{}:{}",
        cc.storage.owner_user_id,
        sha256_hex(quoted.as_bytes())
    );
    let row = match record_get(
        cc.storage.client,
        cc.storage.owner_user_id,
        tofu_contracts::coordinator_board::namespace(),
        &head_key,
    ) {
        Ok(row) => row,
        Err(err) => {
            return Err(ToolRun::Finished {
                output: json!({
                    "ok": false,
                    "error": "completion_evidence_unverifiable",
                    "detail": format!("Could not read the Coordinator task board before completing: {err}"),
                })
                .to_string(),
                is_error: true,
            });
        }
    };
    let head = &row["value"];
    let scope = &head["scope"];
    let owns_board = scope["owner"] == json!(cc.storage.owner_user_id)
        && scope["projectPath"] == json!(project_path)
        && scope["coordinatorId"] == json!(cc.storage.conversation_id);
    let (tasks, active_task_keys) = if owns_board {
        let tasks = head["board"]["tasks"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let keys = head["taskKeys"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        (tasks, keys)
    } else {
        (Vec::new(), Vec::new())
    };
    let explicit_assignment_ids: HashSet<String> = args
        .get("assignment_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let last_finished_ms = latest_finished_request_ms(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
    );
    let (missing_evidence, incomplete_tasks) = finish_board_gaps(&tasks);
    let assignments = match list_owned_assignments(cc.storage.client, cc.storage.owner_user_id) {
        Ok(rows) => rows,
        Err(err) => {
            return Err(ToolRun::Finished {
                output: json!({
                    "ok": false,
                    "error": "completion_evidence_unverifiable",
                    "detail": format!("Could not read worker assignments before completing: {err}"),
                })
                .to_string(),
                is_error: true,
            });
        }
    };
    let missing_acceptance = acceptance_evidence_gaps(
        &assignments,
        cc.storage.conversation_id,
        &project_path,
        &tasks,
        &active_task_keys,
        &explicit_assignment_ids,
        last_finished_ms,
    );
    if missing_evidence.is_empty() && incomplete_tasks.is_empty() && missing_acceptance.is_empty() {
        return Ok(None);
    }
    let override_reason = args
        .get("override_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty());
    let gaps = json!({
        "reason": override_reason,
        "missing_evidence": missing_evidence,
        "incomplete_tasks": incomplete_tasks,
        "missing_acceptance": missing_acceptance,
    });
    if override_reason.is_some() {
        return Ok(Some(gaps));
    }
    let mut details = Vec::new();
    if !missing_evidence.is_empty() {
        details.push(format!(
            "{} completed task(s) carry no verification evidence: {}",
            missing_evidence.len(),
            joined_row_names(&missing_evidence, "title")
        ));
    }
    if !incomplete_tasks.is_empty() {
        details.push(format!(
            "{} task(s) are not completed: {}",
            incomplete_tasks.len(),
            joined_row_names(&incomplete_tasks, "title")
        ));
    }
    if !missing_acceptance.is_empty() {
        details.push(format!(
            "{} completed assignment(s) have missing acceptance evidence: {} ({})",
            missing_acceptance.len(),
            joined_row_names(&missing_acceptance, "title"),
            joined_row_names(&missing_acceptance, "assignment_id")
        ));
    }
    let error_code = if !missing_evidence.is_empty() {
        "completion_evidence_missing"
    } else if !missing_acceptance.is_empty() {
        "acceptance_evidence_missing"
    } else {
        "tasks_not_completed"
    };
    Err(ToolRun::Finished {
        output: json!({
            "ok": false,
            "error": error_code,
            "detail": format!(
                "Cannot finish the project request as complete: {}. Add evidence/acceptance results or record an explicit `override_reason`.",
                details.join("; ")
            ),
            "missing_evidence": missing_evidence,
            "incomplete_tasks": incomplete_tasks,
            "missing_acceptance": missing_acceptance,
        })
        .to_string(),
        is_error: true,
    })
}

pub(in crate::engine::tools) fn accept_diff_evidence(
    doc: &Value,
    workspace_str: &str,
    dirty_files: &[String],
) -> Option<Value> {
    if !dirty_files.is_empty() {
        return Some(json!({
            "kind": "worktree_diff",
            "dirty_file_count": dirty_files.len(),
            "detail": format!("{} uncommitted changed file(s): {}", dirty_files.len(), dirty_files.join(", ")),
        }));
    }
    if let Some(stat) = doc
        .get("diff_stat")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|stat| !stat.is_empty())
    {
        return Some(json!({"kind": "settled_diff_stat", "detail": stat}));
    }
    let project_path = doc
        .get("project_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let base = doc
        .get("base_commit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|sha| !sha.is_empty());
    let branch = doc
        .get("branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|branch| !branch.is_empty());
    if let (Some(project_path), Some(base)) = (project_path, base) {
        let target = branch.unwrap_or("HEAD");
        if let Ok(stat) = git_output(
            Path::new(project_path),
            &["diff", "--stat", &format!("{base}..{target}")],
        ) {
            let stat = stat.trim();
            if !stat.is_empty() {
                return Some(json!({
                    "kind": "commit_diff",
                    "base": base,
                    "target": target,
                    "detail": stat,
                }));
            }
        }
    }
    if let (true, Some(base)) = (!workspace_str.trim().is_empty(), base) {
        if let Ok(stat) = git_output(
            Path::new(workspace_str),
            &["diff", "--stat", &format!("{base}..HEAD")],
        ) {
            let stat = stat.trim();
            if !stat.is_empty() {
                return Some(json!({
                    "kind": "workspace_commit_diff",
                    "base": base,
                    "detail": stat,
                }));
            }
        }
    }
    let head_commit = doc
        .get("head_commit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|sha| !sha.is_empty());
    if let (Some(head), Some(base)) = (head_commit, base) {
        if head != base {
            return Some(json!({
                "kind": "head_commit",
                "head_commit": head,
                "base": base,
                "detail": format!("worker commit {head} differs from base {base}"),
            }));
        }
    }
    None
}

pub(in crate::engine::tools) fn review_accept_evidence(
    doc: &Value,
    workspace_str: &str,
    dirty_files: &[String],
    landed_sha: Option<&str>,
    reviewer_evidence: Option<&str>,
    no_change_reason: Option<&str>,
) -> Option<Value> {
    if let Some(evidence) = accept_diff_evidence(doc, workspace_str, dirty_files) {
        return Some(evidence);
    }
    if let Some(sha) = landed_sha.filter(|sha| !sha.trim().is_empty()) {
        return Some(json!({
            "kind": "landed_commit",
            "detail": format!("landed commit {sha}"),
        }));
    }
    if let Some(evidence) = reviewer_evidence {
        return Some(json!({"kind": "reviewer_evidence", "detail": evidence}));
    }
    if let Some(reason) = no_change_reason {
        return Some(json!({"kind": "no_change", "detail": reason}));
    }
    None
}

pub(in crate::engine::tools) fn review_accept_evidence_missing(
    assignment_id: &str,
    doc: &Value,
    dirty: &[String],
) -> ToolRun {
    ToolRun::Finished {
        output: json!({
            "ok": false,
            "error": "accept_evidence_missing",
            "detail": format!(
                "Refusing to accept {assignment_id}: no worktree diff/commit evidence was found. Supply non-empty `evidence` (verification/test result) or record `no_change_reason` for an intentional no-change assignment."
            ),
            "assignment_id": assignment_id,
            "dirty_files": dirty,
            "branch": doc.get("branch").cloned().unwrap_or(Value::Null),
            "base": doc.get("base_commit").cloned().unwrap_or(Value::Null),
        })
        .to_string(),
        is_error: true,
    }
}

pub(in crate::engine::tools) fn tool_review_project_work(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: review_project_work requires `assignment_id`".into(),
            is_error: true,
        };
    };
    let action = args
        .get("action")
        .or_else(|| args.get("decision"))
        .and_then(Value::as_str)
        .unwrap_or("inspect");
    let feedback = args
        .get("feedback")
        .or_else(|| args.get("note"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let reviewer_evidence = args
        .get("evidence")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let no_change_reason = args
        .get("no_change_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let land = args.get("land").and_then(Value::as_bool).unwrap_or(false);

    let (key, mut doc, version) =
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({"error": "assignment_not_found", "id": lookup}).to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading assignment: {err}"),
                    is_error: true,
                };
            }
        };
    let assignment_id = doc["assignment_id"].as_str().unwrap_or(&key).to_owned();
    let acceptance_checks = assignment_acceptance_checks(&doc);
    let has_raw_acceptance_results = args.get("acceptance_results").is_some();
    let acceptance_results = match parse_acceptance_results(args) {
        Ok(results) => results,
        Err(message) => return review_input_error("acceptance_results_invalid", message),
    };
    let judged_acceptance = if action == "accept" || has_raw_acceptance_results {
        match tofu_project::dispatch_core::acc_judged(
            &acceptance_checks,
            action,
            &acceptance_results,
        ) {
            Ok(items) => items,
            Err(error) => return review_refusal(error),
        }
    } else {
        Vec::new()
    };

    match action {
        "inspect" => tool_get_project_assignment(
            cc,
            &json!({"assignment_id": assignment_id, "include_diff": true}),
        ),
        "rework" => {
            if feedback.trim().is_empty() {
                return ToolRun::Finished {
                    output: "Error: review_project_work(action=\"rework\") requires `feedback`"
                        .into(),
                    is_error: true,
                };
            }
            tool_dispatch_project_assignment(
                cc,
                &json!({
                    "assignment_id": assignment_id,
                    "instruction": format!("[Coordinator Review — Rework Requested]\n{feedback}"),
                }),
            )
        }
        "reject" => {
            doc["review_status"] = json!("rejected");
            doc["review_feedback"] = json!(feedback);
            if !judged_acceptance.is_empty() {
                doc["acceptance_results"] = json!(judged_acceptance);
            }
            doc["updated_at"] = json!(now_iso());
            let proj_for_cleanup = doc["project_path"].as_str().unwrap_or("").to_owned();
            let ws_for_cleanup = doc["workspace"].as_str().unwrap_or("").to_owned();
            let branch_for_cleanup = doc["branch"].as_str().map(str::to_owned);
            let reject_parent_conv = doc["parent_conversation_id"]
                .as_str()
                .unwrap_or(cc.storage.conversation_id)
                .to_owned();
            let reject_worker_conv = doc["worker_conversation_id"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let reject_board_keys = extract_board_task_keys(&doc);
            if let Err(err) = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &key,
                doc,
                version,
                &cc.storage.cmd_id(&format!("review-reject:{assignment_id}")),
            ) {
                return ToolRun::Finished {
                    output: format!("Error persisting rejection for {assignment_id}: {err}"),
                    is_error: true,
                };
            }
            if !reject_worker_conv.is_empty() {
                crate::engine::tools::router_channel_watchdog::auto_resolve_conversation_fault_signals(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &reject_worker_conv,
                    "auto_resolved_on_assignment_rejected",
                );
            }
            if !proj_for_cleanup.is_empty() {
                sync_board_for_assignment_lifecycle(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &proj_for_cleanup,
                    &reject_parent_conv,
                    &assignment_id,
                    &reject_board_keys,
                    BoardLifecycleSync::Reviewed {
                        action: "reject",
                        landed: false,
                        landed_sha: None,
                        landed_tier: None,
                        evidence: None,
                        read_only: false,
                        no_change_reason: None,
                    },
                );
            }
            let worktree_cleanup = if !proj_for_cleanup.is_empty() && !ws_for_cleanup.is_empty() {
                cleanup_managed_worker_worktree(
                    Path::new(&proj_for_cleanup),
                    Path::new(&ws_for_cleanup),
                    branch_for_cleanup.as_deref(),
                    false,
                    false,
                )
            } else {
                Value::Null
            };
            ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "assignment_id": assignment_id,
                    "review_status": "rejected",
                    "worktree_cleanup": worktree_cleanup,
                })
                .to_string(),
                is_error: false,
            }
        }
        "accept" => {
            let mut landed = false;
            let mut already_merged = false;
            let mut landed_sha = None;
            let mut branch_tip = None;
            let mut land_base = None;
            let mut land_reason = None;
            let mut land_note = None;
            let mut landed_tier: Option<&'static str> = None;
            let mut integration_ref: Option<String> = None;
            let mut canonical_synced = false;
            let mut canonical_overlap_paths: Vec<String> = Vec::new();
            let workspace_str = doc["workspace"].as_str().unwrap_or("").to_owned();
            let dirty_in_worktree = if !workspace_str.is_empty() {
                worktree_dirty_paths(Path::new(&workspace_str))
            } else {
                Vec::new()
            };
            let pre_land_evidence = accept_diff_evidence(&doc, &workspace_str, &dirty_in_worktree);
            if land {
                let targets = match land_targets(&doc) {
                    Ok(targets) => targets,
                    Err(detail) => {
                        return ToolRun::Finished {
                            output: json!({
                                "ok": false,
                                "error": "land_target_missing",
                                "detail": detail,
                                "assignment_id": assignment_id,
                            })
                            .to_string(),
                            is_error: true,
                        };
                    }
                };
                let proj_path = Path::new(&targets.project_path);
                if !is_git_repo(proj_path) {
                    return ToolRun::Finished {
                        output: json!({
                            "ok": false,
                            "error": "not_a_git_repo",
                            "detail": format!(
                                "{} is not a git work tree; nothing can be landed from `{}`",
                                targets.project_path, targets.branch
                            ),
                            "assignment_id": assignment_id,
                            "branch": targets.branch,
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
                let owner = worker_landing_owner(&doc, &assignment_id);
                let user_id = match i64::try_from(cc.storage.owner_user_id) {
                    Ok(id) if id > 0 => id,
                    _ => {
                        return ToolRun::Finished {
                            output: json!({
                                "ok": false,
                                "error": "owner_user_out_of_range",
                                "detail": format!(
                                    "owner user id {} cannot own a landing queue record",
                                    cc.storage.owner_user_id
                                ),
                                "assignment_id": assignment_id,
                            })
                            .to_string(),
                            is_error: true,
                        };
                    }
                };
                match land_worker_branch(
                    proj_path,
                    &targets.branch,
                    &assignment_id,
                    &owner,
                    user_id,
                ) {
                    Ok(outcome) => {
                        if !outcome.landed && !dirty_in_worktree.is_empty() {
                            return ToolRun::Finished {
                                output: json!({
                                    "ok": false,
                                    "error": "uncommitted_worktree_changes",
                                    "detail": format!(
                                        "Refusing to accept+land {assignment_id}: branch `{}` has no commits beyond base ({}), while the worker worktree still has {} uncommitted file(s). Request rework so the Worker commits its changes before landing.",
                                        targets.branch,
                                        outcome.base,
                                        dirty_in_worktree.len(),
                                    ),
                                    "assignment_id": assignment_id,
                                    "branch": targets.branch,
                                    "branch_tip": outcome.branch_tip,
                                    "base": outcome.base,
                                    "dirty_files": dirty_in_worktree,
                                })
                                .to_string(),
                                is_error: true,
                            };
                        }
                        landed = outcome.landed;
                        already_merged = outcome.already_merged;
                        landed_sha = outcome.landed_sha;
                        branch_tip = Some(outcome.branch_tip);
                        land_base = Some(outcome.base);
                        land_reason = outcome.reason;
                        land_note = Some(outcome.note);
                        landed_tier = Some(outcome.landed_tier);
                        integration_ref = outcome.integration_ref;
                        canonical_synced = outcome.canonical_synced;
                        canonical_overlap_paths = outcome.canonical_overlap_paths;
                    }
                    Err(fail) => {
                        return ToolRun::Finished {
                            output: json!({
                                "ok": false,
                                "error": fail.error,
                                "detail": fail.detail,
                                "assignment_id": assignment_id,
                                "branch": targets.branch,
                                "branch_tip": fail.branch_tip,
                                "base": fail.base,
                            })
                            .to_string(),
                            is_error: true,
                        };
                    }
                }
            }
            let review_evidence = pre_land_evidence.or_else(|| {
                review_accept_evidence(
                    &doc,
                    &workspace_str,
                    &dirty_in_worktree,
                    landed_sha.as_deref(),
                    reviewer_evidence,
                    no_change_reason,
                )
            });
            let Some(review_evidence) = review_evidence else {
                return review_accept_evidence_missing(&assignment_id, &doc, &dirty_in_worktree);
            };
            let proj_for_cleanup = doc["project_path"].as_str().unwrap_or("").to_owned();
            let branch_for_cleanup = doc["branch"].as_str().map(str::to_owned);
            let accept_parent_conv = doc["parent_conversation_id"]
                .as_str()
                .unwrap_or(cc.storage.conversation_id)
                .to_owned();
            let accept_worker_conv = doc["worker_conversation_id"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let accept_board_keys = extract_board_task_keys(&doc);
            let accept_read_only = doc["read_only"].as_bool().unwrap_or(false);
            let doc_acceptance_results = judged_acceptance.clone();
            doc["review_status"] = json!("accepted");
            doc["review_feedback"] = json!(feedback);
            doc["landed"] = json!(landed);
            doc["landed_sha"] = json!(landed_sha);
            if let Some(tier) = landed_tier {
                doc["landed_tier"] = json!(tier);
            }
            if let Some(ref int_ref) = integration_ref {
                doc["integration_ref"] = json!(int_ref);
            }
            if land {
                doc["canonical_synced"] = json!(canonical_synced);
                if !canonical_overlap_paths.is_empty() {
                    doc["canonical_overlap_paths"] = json!(canonical_overlap_paths);
                }
            }
            doc["review_evidence"] = review_evidence.clone();
            if let Some(evidence) = reviewer_evidence {
                doc["review_verification"] = json!(evidence);
            }
            if let Some(reason) = no_change_reason {
                doc["review_no_change_reason"] = json!(reason);
            }
            doc["acceptance_results"] = json!(judged_acceptance);
            doc["acceptance_counts"] = tofu_project::dispatch_core::acc_counts(
                acceptance_checks.len(),
                &judged_acceptance,
            );
            doc["updated_at"] = json!(now_iso());
            if let Err(err) = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &key,
                doc,
                version,
                &cc.storage.cmd_id(&format!("review-accept:{assignment_id}")),
            ) {
                return ToolRun::Finished {
                    output: format!(
                        "Error persisting acceptance for {assignment_id} (landed={landed}): {err}"
                    ),
                    is_error: true,
                };
            }
            if !accept_worker_conv.is_empty() {
                crate::engine::tools::router_channel_watchdog::auto_resolve_conversation_fault_signals(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &accept_worker_conv,
                    "auto_resolved_on_assignment_accepted",
                );
            }
            if !proj_for_cleanup.is_empty() {
                let ev_detail = reviewer_evidence
                    .or_else(|| review_evidence.get("detail").and_then(Value::as_str));
                sync_board_for_assignment_lifecycle(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &proj_for_cleanup,
                    &accept_parent_conv,
                    &assignment_id,
                    &accept_board_keys,
                    BoardLifecycleSync::Reviewed {
                        action: "accept",
                        landed: landed || already_merged,
                        landed_sha: landed_sha.as_deref(),
                        landed_tier,
                        evidence: ev_detail,
                        read_only: accept_read_only,
                        no_change_reason,
                    },
                );
            }
            let worktree_cleanup = if !proj_for_cleanup.is_empty() && !workspace_str.is_empty() {
                if landed && landed_tier == Some("integration_ref") {
                    // Safely reclaim clean worktree once commit is verified on the integration ref;
                    // keep branch until canonical HEAD catches up.
                    let merged_into_int = integration_ref.as_deref().is_some_and(|int_ref| {
                        git_output(
                            Path::new(&workspace_str),
                            &["rev-parse", "--verify", "HEAD^{commit}"],
                        )
                        .ok()
                        .is_some_and(|wt_head| {
                            git_is_ancestor(Path::new(&proj_for_cleanup), &wt_head, int_ref)
                                .unwrap_or(false)
                        })
                    });
                    if merged_into_int {
                        cleanup_managed_worker_worktree(
                            Path::new(&proj_for_cleanup),
                            Path::new(&workspace_str),
                            branch_for_cleanup.as_deref(),
                            false,
                            false,
                        )
                    } else {
                        Value::Null
                    }
                } else {
                    let is_already_merged = already_merged
                        || (!land
                            && dirty_in_worktree.is_empty()
                            && matches!(
                                worker_worktree_is_merged_into_head(
                                    Path::new(&proj_for_cleanup),
                                    Path::new(&workspace_str),
                                    branch_for_cleanup.as_deref(),
                                ),
                                Ok(true)
                            ));
                    if landed || is_already_merged {
                        cleanup_settled_worker_worktree_if_merged(
                            Path::new(&proj_for_cleanup),
                            Path::new(&workspace_str),
                            branch_for_cleanup.as_deref(),
                            true,
                        )
                    } else {
                        Value::Null
                    }
                }
            } else {
                Value::Null
            };
            ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "assignment_id": assignment_id,
                    "review_status": "accepted",
                    // `ok` means "the review operation was carried out"; `landed`
                    // is the only claim that the work reached the project branch or integration ref.
                    "landed": landed,
                    "landed_sha": landed_sha,
                    "landed_tier": landed_tier,
                    "integration_ref": integration_ref,
                    "canonical_synced": canonical_synced,
                    "canonical_overlap_paths": canonical_overlap_paths,
                    "branch_tip": branch_tip,
                    "base": land_base,
                    "reason": land_reason,
                    "land_note": land_note,
                    "dirty_worktree_files": dirty_in_worktree.len(),
                    "worktree_cleanup": worktree_cleanup,
                    "review_evidence": review_evidence,
                    "review_verification": reviewer_evidence,
                    "review_no_change_reason": no_change_reason,
                    "acceptance_results": judged_acceptance,
                    "acceptance_counts": tofu_project::dispatch_core::acc_counts(
                        acceptance_checks.len(),
                        &doc_acceptance_results,
                    ),
                })
                .to_string(),
                is_error: false,
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: unsupported review action {other:?}"),
            is_error: true,
        },
    }
}

pub(in crate::engine::tools) fn tool_finish_project_request(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let board_override = match finish_board_gate(cc, args) {
        Ok(override_record) => override_record,
        Err(refusal) => return refusal,
    };
    let outcome = args
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("complete");
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let project_path = effective_project_path(cc, args);
    let key = format!("req:{}:{}", cc.storage.conversation_id, now_unix_ms());
    let rec = json!({
        "conversation_id": cc.storage.conversation_id,
        "project_path": project_path,
        "outcome": outcome,
        "summary": summary,
        "assignment_ids": args.get("assignment_ids").cloned().unwrap_or_else(|| json!([])),
        "override": board_override,
        "finished_at": now_iso(),
    });
    match record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        "project.request.outcomes.v1",
        &key,
        rec.clone(),
        None,
        &cc.storage.cmd_id("finish-req"),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "record": rec}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error recording finished project request: {err}"),
            is_error: true,
        },
    }
}

pub(in crate::engine::tools) fn subscriber_watches_waiting_for_user(
    client: &StorageV2Client,
    owner: u64,
    subscriber_conv_id: &str,
    target_conv_id: &str,
) -> bool {
    let prefix = format!("{owner}:");
    let Ok(rows) = record_list_all(
        client,
        owner,
        tofu_contracts::conversation_supervision::WATCH_NAMESPACE,
        Some(&prefix),
    ) else {
        return false;
    };
    rows.iter().any(|row| {
        let watch = &row["value"];
        if watch.get("active").and_then(Value::as_bool) != Some(true) {
            return false;
        }
        if watch.get("subscriberConvId").and_then(Value::as_str) != Some(subscriber_conv_id) {
            return false;
        }
        let target_match = watch
            .get("targets")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.is_empty()
                    || arr
                        .iter()
                        .any(|t| t.as_str() == Some("*") || t.as_str() == Some(target_conv_id))
            });
        let event_match = watch
            .get("events")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|e| {
                    e.as_str()
                        .and_then(tofu_contracts::conversation_supervision::WatchEvent::parse)
                        == Some(
                            tofu_contracts::conversation_supervision::WatchEvent::WaitingForUser,
                        )
                })
            });
        target_match && event_match
    })
}
