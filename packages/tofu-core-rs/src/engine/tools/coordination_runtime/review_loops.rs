//! Automated review-loop spawning, rework dispatch, polling, and terminal board notices.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(in crate::engine::tools) fn spawn_review_loop_reviewer(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    project_path: &str,
    data_root: Option<&Path>,
    loop_id: &str,
    round_number: i64,
    label: &str,
    role: &str,
    brief: &str,
) -> Result<(String, String), String> {
    let seed = format!("review-worker:{owner}:{coordinator_id}:{loop_id}:r{round_number}:{label}");
    let assignment_id = short_id("asgn", &seed);
    let assignment_key = worker_assignment_key(owner, &assignment_id);
    let worker_conv_id = tofu_contracts::worker_assignment::worker_conversation_id(&assignment_id);

    if let Ok(Some((_, existing, _))) = find_assignment(client, owner, &assignment_id) {
        let existing_conv = existing["worker_conversation_id"]
            .as_str()
            .unwrap_or(&worker_conv_id)
            .to_owned();
        return Ok((assignment_id, existing_conv));
    }

    let worker_model = resolve_worker_model(
        client,
        owner,
        coordinator_id,
        "reviewer",
        "standard",
        data_root,
    )
    .unwrap_or_else(|| "default".to_owned());
    let title = format!("Review ({label}) · round {round_number}");
    let now_ms = now_unix_ms();
    let scope = json!({
        "owner": owner,
        "assignmentId": assignment_id,
        "parentConversationId": coordinator_id,
        "projectPath": project_path,
        "workspace": project_path,
        "branch": Value::Null,
        "baseCommit": Value::Null,
        "title": title,
        "role": "reviewer",
        "readOnly": true,
        "reviewLoopId": loop_id,
        "reviewRound": round_number,
        "reviewerLabel": label,
        "createdAtMs": now_ms,
    });

    let worker_fallback_model = data_root.and_then(|root| {
        let cfg_dir = if root.join("config").is_dir() {
            root.join("config")
        } else {
            root.to_path_buf()
        };
        let saved = tofu_core_utils::server_config::read_saved(&cfg_dir);
        let fb = tofu_core_utils::server_config::default_fallback_model(&saved);
        (!fb.is_empty() && fb != worker_model).then_some(fb)
    });
    let mut worker_cfg = Map::new();
    worker_cfg.insert("model".into(), json!(worker_model));
    if let Some(ref fb) = worker_fallback_model {
        worker_cfg.insert("fallbackModel".into(), json!(fb));
    }
    worker_cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    worker_cfg.insert("projectPath".into(), json!(project_path));
    worker_cfg.insert("workspace".into(), json!(project_path));
    worker_cfg.insert("canonicalProjectPath".into(), json!(project_path));
    worker_cfg.insert("codeExecEnabled".into(), json!(false));
    worker_cfg.insert("workerReadOnly".into(), json!(true));
    worker_cfg.insert(DELEGATED_WORKER_SCOPE_KEY.into(), scope.clone());

    let defaults = json!({
        "allowCreate": true,
        "title": title,
        "createdAt": now_ms,
        "settings": {
            "model": worker_model,
            "projectPath": project_path,
            "canonicalProjectPath": project_path,
            "sessionRole": "task_worker_l2",
            "workerAssignmentId": assignment_id,
            "parentConversationId": coordinator_id,
            "_coordinatorSource": coordinator_id,
            "codeExecEnabled": false,
            "workerReadOnly": true,
            DELEGATED_WORKER_SCOPE_KEY: scope,
        }
    });

    let mut assignment_doc = json!({
        "owner": owner,
        "assignment_id": assignment_id,
        "worker_conversation_id": worker_conv_id,
        "parent_conversation_id": coordinator_id,
        "project_path": project_path,
        "workspace": project_path,
        "branch": Value::Null,
        "base_commit": Value::Null,
        "title": title,
        "objective": brief,
        "role": role,
        "reviewer_label": label,
        "review_loop_id": loop_id,
        "review_round": round_number,
        "tier": "standard",
        "model": worker_model,
        "runtime": "tofu",
        "external_runtime": Value::Null,
        "read_only": true,
        "status": "pending",
        "turn_id": "",
        "attempt_id": "",
        "task_id": "",
        "created_at": now_iso(),
        "updated_at": now_iso(),
        "created_at_ms": now_ms,
        "updated_at_ms": now_ms,
    });
    let init_rec = record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &assignment_key,
        assignment_doc.clone(),
        None,
        &format!("review-rev-init:{loop_id}:r{round_number}:{label}"),
    )?;
    let init_ver = init_rec.get("version").and_then(Value::as_u64);

    let created = match enqueue_live_turn(
        client,
        owner,
        &worker_conv_id,
        brief,
        "virtual_user",
        worker_cfg,
        Some(defaults),
        None,
        true,
        false,
        &format!("review-rev-turn:{loop_id}:r{round_number}:{label}"),
    ) {
        Ok(res) => res,
        Err(err) => {
            let _ = record_delete(
                client,
                owner,
                WORKER_ASSIGNMENT_NAMESPACE,
                &assignment_key,
                None,
                &format!("review-rev-rollback:{loop_id}:r{round_number}:{label}"),
            );
            return Err(format!(
                "failed to enqueue reviewer {label} for {loop_id} round {round_number}: {err}"
            ));
        }
    };

    let rev_turn_id = created["turn"]["turnId"]
        .as_str()
        .or_else(|| created["outputTurn"]["turnId"].as_str())
        .unwrap_or("")
        .to_owned();
    let rev_attempt_id = created["attempt"]["attemptId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let rev_task_id = created["attempt"]["taskId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let rev_now_iso = now_iso();
    let rev_now_ms = now_unix_ms();
    assignment_doc["status"] = json!("running");
    assignment_doc["turn_id"] = json!(rev_turn_id);
    assignment_doc["attempt_id"] = json!(rev_attempt_id);
    assignment_doc["task_id"] = json!(rev_task_id);
    assignment_doc["updated_at"] = json!(rev_now_iso);
    assignment_doc["updated_at_ms"] = json!(rev_now_ms);
    if let Err(initial_err) = record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &assignment_key,
        assignment_doc,
        init_ver,
        &format!("review-rev-run:{loop_id}:r{round_number}:{label}"),
    ) {
        let Some((_, mut live_doc, live_ver)) =
            find_assignment(client, owner, &assignment_id).map_err(|find_err| {
                format!(
                    "reviewer {label} assignment {assignment_id} update failed for {loop_id} round {round_number}: initial={initial_err}; reload={find_err}"
                )
            })?
        else {
            return Err(format!(
                "reviewer {label} assignment {assignment_id} update failed for {loop_id} round {round_number}: {initial_err}"
            ));
        };
        merge_enqueued_assignment_doc(
            &mut live_doc,
            &rev_turn_id,
            &rev_attempt_id,
            &rev_task_id,
            &rev_now_iso,
            rev_now_ms,
        );
        record_put(
            client,
            owner,
            WORKER_ASSIGNMENT_NAMESPACE,
            &assignment_key,
            live_doc,
            live_ver,
            &format!("review-rev-merge:{loop_id}:r{round_number}:{label}"),
        )
        .map_err(|merge_err| {
            format!(
                "reviewer {label} assignment {assignment_id} update failed for {loop_id} round {round_number}: initial={initial_err}; merge={merge_err}"
            )
        })?;
    }
    Ok((assignment_id, worker_conv_id))
}

pub(in crate::engine::tools) fn dispatch_review_loop_rework(
    client: &StorageV2Client,
    owner: u64,
    author_aid: &str,
    loop_id: &str,
    round_number: i64,
    instruction: &str,
    data_root: Option<&Path>,
) -> Result<Option<String>, String> {
    let Some((key, mut doc, version)) = find_assignment(client, owner, author_aid)? else {
        return Err(format!("author assignment {author_aid} not found"));
    };
    let worker_conv = doc["worker_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let workspace = doc["workspace"].as_str().unwrap_or("").to_owned();
    let project_path = doc["project_path"].as_str().unwrap_or("").to_owned();
    let read_only = doc["read_only"].as_bool().unwrap_or(false);
    let parent_conversation_id = doc["parent_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let role_label = doc["role"].as_str().unwrap_or("implementer");
    let tier = doc["tier"].as_str().unwrap_or("standard");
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
        .unwrap_or_else(|| doc["model"].as_str().unwrap_or("default").to_owned());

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
            "owner": owner,
            "assignmentId": author_aid,
            "parentConversationId": doc["parent_conversation_id"],
            "projectPath": project_path,
            "workspace": workspace,
            "branch": doc["branch"],
            "baseCommit": doc["base_commit"],
            "title": doc["title"],
            "readOnly": read_only,
            "reviewLoopId": loop_id,
            "reviewRound": round_number,
        }),
    );
    if let Some(ref native_model) = explicit_native_override {
        doc["model"] = json!(native_model);
        doc["external_runtime"] = Value::Null;
        doc["runtime"] = json!("tofu");
    } else {
        let _ = apply_worker_external_runtime_admission(
            &mut cfg,
            native_hint,
            client,
            owner,
            &[parent_conversation_id.as_str(), worker_conv.as_str()],
            role_label,
            tier,
            data_root,
        )?;
    }

    let cmd_id = format!("review-rework:{loop_id}:r{round_number}:{author_aid}");
    let res = enqueue_or_steer_live_turn(
        client,
        owner,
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
    )?;

    let new_attempt_id = res["attempt"]["attemptId"]
        .as_str()
        .or_else(|| res["attempt_id"].as_str())
        .map(str::to_owned);
    doc["status"] = json!("running");
    if let Some(ref att) = new_attempt_id {
        doc["attempt_id"] = json!(att);
    }
    if let Some(obj) = doc.as_object_mut() {
        obj.remove("settled_attempt_id");
        obj.remove("settled_empty");
        obj.remove("parent_notified_status");
        obj.remove("parent_notified_attempt_id");
    }
    doc["updated_at"] = json!(now_iso());
    doc["updated_at_ms"] = json!(now_unix_ms());
    record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &key,
        doc,
        version,
        &format!("review-rework-rec:{loop_id}:r{round_number}:{author_aid}"),
    )
    .map_err(|err| {
        format!(
            "review rework assignment {author_aid} update failed for {loop_id} round {round_number}: {err}"
        )
    })?;
    Ok(new_attempt_id)
}

pub(in crate::engine::tools) fn find_validated_review_loop(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    loop_id: &str,
) -> Result<(String, Value, Option<u64>), String> {
    let prefix = format!("{owner}:");
    let rows = record_list_all(client, owner, REVIEW_LOOP_NAMESPACE, Some(&prefix))?;
    let suffix = format!(":{loop_id}");
    let matched = rows.into_iter().find(|row| {
        row.get("key")
            .and_then(Value::as_str)
            .is_some_and(|k| k.ends_with(&suffix))
    });
    let Some(row) = matched else {
        return Err(format!(
            "{loop_id} is not a review loop of this lead; delegate_project_work with review returns review_loop_id"
        ));
    };
    let key = row["key"].as_str().unwrap_or("").to_owned();
    let project_path = row["value"]["projectPath"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let scope = build_review_loop_scope(client, owner, coordinator_id, &project_path);
    let validated = tofu_turn_lifecycle::domain_batch2_ops::validate_review_loop_record(&json!({
        "row": row,
        "scope": scope,
        "loop_id": loop_id,
    }))
    .map_err(|e| e.message)?;
    let version = validated.get("version").and_then(Value::as_u64);
    Ok((key, validated["value"].clone(), version))
}

pub(in crate::engine::tools) fn changed_paths_between_checkpoints(
    project_path: &str,
    prev_cp: Option<&str>,
    curr_cp: Option<&str>,
) -> Option<Vec<String>> {
    let (Some(prev), Some(curr)) = (prev_cp, curr_cp) else {
        return None;
    };
    let dir = Path::new(project_path);
    if !dir.is_dir() || !is_git_repo(dir) {
        return None;
    }
    let out = git_output(dir, &["diff", "--name-only", prev, curr]).ok()?;
    Some(
        out.lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Evaluate and advance one durable review loop (`review-loop-*`) via
/// `tofu_turn_lifecycle::review_loops` and return its updated summary.
pub(in crate::engine::tools) fn advance_and_summarize_review_loop(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    data_root: Option<&Path>,
    loop_id: &str,
) -> Result<Value, String> {
    use tofu_turn_lifecycle::review_loops;

    let (key, mut loop_obj, mut version) =
        find_validated_review_loop(client, owner, coordinator_id, loop_id)?;

    if loop_obj.get("outcome").is_some_and(|v| !v.is_null()) {
        return Ok(review_loops::loop_summary(&loop_obj, &[], &[]));
    }

    let load_views = |obj: &Value| -> (Map<String, Value>, Map<String, Value>, Vec<Value>) {
        let active = review_loops::active_workers(obj);
        let mut views = Map::new();
        let mut missing = Vec::new();
        for aid in active.keys() {
            match find_assignment(client, owner, aid) {
                Ok(Some((_, doc, _))) => {
                    views.insert(aid.clone(), assignment_to_review_worker_view(&doc));
                }
                _ => {
                    missing.push(json!(aid));
                }
            }
        }
        (active, views, missing)
    };

    let (active, views, missing) = load_views(&loop_obj);
    let pending = review_loops::pending_workers(&active, &views);
    if !pending.is_empty() {
        let pending_vals: Vec<Value> = pending.into_iter().map(Value::String).collect();
        return Ok(review_loops::loop_summary(
            &loop_obj,
            &pending_vals,
            &missing,
        ));
    }

    let project_path = loop_obj["projectPath"].as_str().unwrap_or("").to_owned();
    let rounds_len = loop_obj["rounds"].as_array().map_or(0, Vec::len);
    let in_author_phase = rounds_len == 0
        || loop_obj["rounds"][rounds_len - 1]
            .get("rework")
            .is_some_and(|v| v.is_object());

    if in_author_phase {
        let author_aid = if rounds_len == 0 {
            loop_obj["authorAssignmentId"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        } else {
            loop_obj["rounds"][rounds_len - 1]["rework"]["assignmentId"]
                .as_str()
                .or_else(|| loop_obj["authorAssignmentId"].as_str())
                .unwrap_or("")
                .to_owned()
        };
        let author_doc = find_assignment(client, owner, &author_aid)?
            .map(|(_, d, _)| d)
            .ok_or_else(|| format!("author assignment {author_aid} is missing"))?;
        let author_status = author_doc["status"].as_str().unwrap_or("unknown");
        let author_content = author_doc["final_answer"].as_str().unwrap_or("");
        let author_attempt_id = author_doc
            .get("settled_attempt_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| author_doc.get("attempt_id").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        let checkpoint_sha = author_doc
            .get("head_commit")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        if author_status != "completed" {
            loop_obj["outcome"] = json!({
                "status": "impasse",
                "reason": format!("author assignment {author_aid} ended {author_status}"),
            });
            loop_obj["updatedAt"] = json!(now_unix_ms());
            record_put(
                client,
                owner,
                REVIEW_LOOP_NAMESPACE,
                &key,
                loop_obj.clone(),
                version,
                &format!("review-loop-author-end:{loop_id}:r{rounds_len}"),
            )?;
            return Ok(review_loops::loop_summary(&loop_obj, &[], &[]));
        }

        if review_loops::has_author_impasse(author_content) {
            loop_obj["outcome"] = json!({
                "status": "impasse",
                "reason": format!("author assignment {author_aid} reported AUTHOR_VERDICT: impasse"),
            });
            loop_obj["updatedAt"] = json!(now_unix_ms());
            record_put(
                client,
                owner,
                REVIEW_LOOP_NAMESPACE,
                &key,
                loop_obj.clone(),
                version,
                &format!("review-loop-author-impasse:{loop_id}:r{rounds_len}"),
            )?;
            return Ok(review_loops::loop_summary(&loop_obj, &[], &[]));
        }

        // Start a new independent review round.
        let round_number = rounds_len as i64 + 1;
        let author_info = json!({
            "assignmentId": author_aid,
            "attemptId": author_attempt_id,
            "checkpointSha": checkpoint_sha,
            "resultRevision": round_number,
        });
        let configured_reviewers = loop_obj["reviewers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let prior_round = (rounds_len > 0).then(|| &loop_obj["rounds"][rounds_len - 1]);
        let prev_cp = prior_round
            .and_then(|r| r.get("author"))
            .and_then(|a| a.get("checkpointSha"))
            .and_then(Value::as_str);
        let changed =
            changed_paths_between_checkpoints(&project_path, prev_cp, checkpoint_sha.as_deref());
        let selected_reviewers = review_loops::select_reviewers_for_rework_round(
            &configured_reviewers,
            prior_round,
            changed.as_deref(),
        );

        let mut spawned_reviewers = Vec::with_capacity(selected_reviewers.len());
        for (idx, reviewer) in selected_reviewers.iter().enumerate() {
            let label = review_loops::reviewer_label(reviewer, idx);
            let role = reviewer["role"].as_str().unwrap_or("custom");
            let focus = reviewer["focus"].as_str().unwrap_or("");
            let brief =
                review_loops::reviewer_brief(&loop_obj, round_number, reviewer, &author_info);
            let (rev_aid, rev_conv_id) = spawn_review_loop_reviewer(
                client,
                owner,
                coordinator_id,
                &project_path,
                data_root,
                loop_id,
                round_number,
                &label,
                role,
                &brief,
            )?;
            spawned_reviewers.push(json!({
                "label": label,
                "role": role,
                "focus": focus,
                "assignmentId": rev_aid,
                "workerConversationId": rev_conv_id,
                "verdict": Value::Null,
                "findings": Value::Null,
            }));
        }

        let mut round_entry = json!({
            "round": round_number,
            "author": author_info,
            "reviewers": spawned_reviewers,
            "findings": Value::Null,
            "rework": Value::Null,
        });
        if checkpoint_sha.is_none() {
            round_entry["subjectDiagnostic"] = json!("exact_author_result_lookup_unsupported");
        }
        if let Some(arr) = loop_obj["rounds"].as_array_mut() {
            arr.push(round_entry);
        }
        loop_obj["updatedAt"] = json!(now_unix_ms());
        let saved = record_put(
            client,
            owner,
            REVIEW_LOOP_NAMESPACE,
            &key,
            loop_obj.clone(),
            version,
            &format!("review-loop-start-round:{loop_id}:r{round_number}"),
        )?;
        version = saved.get("version").and_then(Value::as_u64);
        let _ = version;
        let (next_active, next_views, next_missing) = load_views(&loop_obj);
        let next_pending: Vec<Value> = review_loops::pending_workers(&next_active, &next_views)
            .into_iter()
            .map(Value::String)
            .collect();
        return Ok(review_loops::loop_summary(
            &loop_obj,
            &next_pending,
            &next_missing,
        ));
    }

    // Reviewing phase settled: evaluate all reviewer verdicts.
    let last_idx = rounds_len - 1;
    let round_number = loop_obj["rounds"][last_idx]["round"]
        .as_i64()
        .unwrap_or(rounds_len as i64);
    let mut statuses: HashMap<String, String> = HashMap::new();
    let mut uncertified: HashMap<String, String> = HashMap::new();
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut evaluated_reviewers = loop_obj["rounds"][last_idx]["reviewers"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    for rev in &mut evaluated_reviewers {
        let label = rev["label"].as_str().unwrap_or("").to_owned();
        let rev_aid = rev["assignmentId"].as_str().unwrap_or("").to_owned();
        let rev_doc = find_assignment(client, owner, &rev_aid)?.map(|(_, d, _)| d);
        let status = rev_doc
            .as_ref()
            .and_then(|d| d["status"].as_str())
            .unwrap_or("unknown")
            .to_owned();
        let content = rev_doc
            .as_ref()
            .and_then(|d| d["final_answer"].as_str())
            .unwrap_or("")
            .to_owned();
        let rev_conv_id = rev_doc
            .as_ref()
            .and_then(|d| d["worker_conversation_id"].as_str())
            .or_else(|| rev["workerConversationId"].as_str())
            .unwrap_or("")
            .to_owned();
        statuses.insert(label.clone(), status.clone());

        let parsed_verdict = if status == "completed" {
            review_loops::reviewer_verdict(&content)
        } else {
            None
        };
        let facts = review_loops::extract_review_facts(&content);
        let final_verdict = match parsed_verdict.as_deref() {
            Some("pass") => {
                if let Err(reason) =
                    verify_reviewer_facts_in_storage(client, owner, &rev_conv_id, &facts)
                {
                    uncertified.insert(label.clone(), reason);
                    "missing".to_owned()
                } else {
                    "pass".to_owned()
                }
            }
            Some("fail") => {
                failures.push((label.clone(), content.clone()));
                "fail".to_owned()
            }
            Some("impasse") => "impasse".to_owned(),
            _ => "missing".to_owned(),
        };
        rev["verdict"] = json!(final_verdict);
        rev["findings"] = json!(content);
        if !facts.is_empty() {
            let fact_rows: Vec<Value> = facts
                .into_iter()
                .map(|(id, revision)| json!({"id": id, "revision": revision}))
                .collect();
            rev["reviewFacts"] = Value::Array(fact_rows);
        }
    }

    let prior_round = last_idx
        .checked_sub(1)
        .and_then(|idx| loop_obj["rounds"].get(idx))
        .cloned();
    let evaluation = review_loops::evaluate_review_round_verdicts_with_history(
        &evaluated_reviewers,
        &statuses,
        &uncertified,
        round_number,
        prior_round.as_ref(),
    );

    loop_obj["rounds"][last_idx]["reviewers"] = Value::Array(evaluated_reviewers);
    let decision = evaluation["decision"].as_str().unwrap_or("impasse");
    match decision {
        "passed" | "impasse" => {
            let reason = evaluation["reason"].as_str().unwrap_or(decision).to_owned();
            loop_obj["outcome"] = json!({
                "status": decision,
                "reason": reason,
            });
            loop_obj["updatedAt"] = json!(now_unix_ms());
            record_put(
                client,
                owner,
                REVIEW_LOOP_NAMESPACE,
                &key,
                loop_obj.clone(),
                version,
                &format!("review-loop-settle:{loop_id}:r{round_number}:{decision}"),
            )?;
            Ok(review_loops::loop_summary(&loop_obj, &[], &[]))
        }
        _ => {
            let instruction = review_loops::rework_instruction(round_number, &failures);
            let combined_findings = failures
                .iter()
                .map(|(lbl, body)| format!("### {lbl} reviewer\n{}", body.trim()))
                .collect::<Vec<_>>()
                .join("\n\n");
            let author_aid = loop_obj["rounds"][last_idx]["author"]["assignmentId"]
                .as_str()
                .or_else(|| loop_obj["authorAssignmentId"].as_str())
                .unwrap_or("")
                .to_owned();
            let prev_attempt = loop_obj["rounds"][last_idx]["author"]["attemptId"].clone();
            let new_attempt = dispatch_review_loop_rework(
                client,
                owner,
                &author_aid,
                loop_id,
                round_number,
                &instruction,
                data_root,
            )?;
            loop_obj["rounds"][last_idx]["findings"] = json!(combined_findings);
            loop_obj["rounds"][last_idx]["rework"] = json!({
                "assignmentId": author_aid,
                "fromAttemptId": prev_attempt,
                "attemptId": new_attempt,
                "dispatchedAt": now_unix_ms(),
            });
            loop_obj["updatedAt"] = json!(now_unix_ms());
            record_put(
                client,
                owner,
                REVIEW_LOOP_NAMESPACE,
                &key,
                loop_obj.clone(),
                version,
                &format!("review-loop-rework:{loop_id}:r{round_number}"),
            )?;
            let (next_active, next_views, next_missing) = load_views(&loop_obj);
            let next_pending: Vec<Value> = review_loops::pending_workers(&next_active, &next_views)
                .into_iter()
                .map(Value::String)
                .collect();
            Ok(review_loops::loop_summary(
                &loop_obj,
                &next_pending,
                &next_missing,
            ))
        }
    }
}

/// Poll one or more `review-loop-*` handles, advancing each loop when its
/// active phase has settled.
pub(in crate::engine::tools) fn poll_review_loops(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    data_root: Option<&Path>,
    loop_ids: &[String],
) -> Value {
    let mut loops = Vec::new();
    let mut errors = Vec::new();
    for loop_id in loop_ids {
        match advance_and_summarize_review_loop(client, owner, coordinator_id, data_root, loop_id) {
            Ok(summary) => loops.push(summary),
            Err(err) => errors.push(json!({"loop_id": loop_id, "error": err})),
        }
    }
    let mut out = json!({
        "count": loops.len(),
        "review_loops": loops,
    });
    if !errors.is_empty() {
        out["errors"] = Value::Array(errors);
    }
    if loop_ids.len() == 1 {
        if let Some(single) = out["review_loops"].get(0).cloned() {
            out["review_loop"] = single;
        }
    }
    out
}

/// List all non-terminal independent review loops belonging to `(owner, coordinator_id)`
/// using `tofu_turn_lifecycle::domain_batch2_ops::filter_pending_review_loops`.
pub(in crate::engine::tools) fn list_pending_review_loops(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    known_projects: &std::collections::BTreeSet<String>,
) -> Vec<Value> {
    let prefix = format!("{owner}:");
    let Ok(rows) = record_list_all(client, owner, REVIEW_LOOP_NAMESPACE, Some(&prefix)) else {
        return Vec::new();
    };
    if rows.is_empty() {
        return Vec::new();
    }
    let mut projects = known_projects.clone();
    for row in &rows {
        if row["value"]["coordinatorId"].as_str() == Some(coordinator_id) {
            if let Some(p) = row["value"]["projectPath"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                projects.insert(normalize_project_path(p));
            }
        }
    }
    let mut summaries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for proj in projects {
        let scope = build_review_loop_scope(client, owner, coordinator_id, &proj);
        let filtered =
            tofu_turn_lifecycle::domain_batch2_ops::filter_pending_review_loops(&json!({
                "rows": rows,
                "scope": scope,
            }));
        for item in filtered {
            if let Some(lid) = item["loop_id"].as_str() {
                if seen.insert(lid.to_owned()) {
                    summaries.push(item);
                }
            }
        }
    }
    summaries.sort_by(|a, b| {
        let ca = a.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let cb = b.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let la = a.get("loop_id").and_then(Value::as_str).unwrap_or("");
        let lb = b.get("loop_id").and_then(Value::as_str).unwrap_or("");
        (ca, la).cmp(&(cb, lb))
    });
    summaries
}

/// Inspect delegated Worker assignment status, `project.dispatch` DAG task
/// nodes, AND pending independent review loops for Coordinator `poll` calls.
pub(in crate::engine::tools) fn poll_delegated_workers(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    ids: &[String],
) -> Value {
    let mut items = Vec::new();
    let mut project_paths: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if let Some((proj, _)) = resolve_lead_binding_for_conversation(client, owner, parent_conv_id) {
        project_paths.insert(proj);
    }
    if ids.is_empty() {
        if let Ok(rows) = list_owned_assignments(client, owner) {
            for (_, v, _) in rows {
                if v["parent_conversation_id"].as_str() == Some(parent_conv_id) {
                    if let Some(p) = v["project_path"].as_str().filter(|s| !s.is_empty()) {
                        project_paths.insert(normalize_project_path(p));
                    }
                    items.push(v);
                }
            }
        }
    } else {
        for id in ids {
            if let Ok(Some((_, doc, _))) = find_assignment(client, owner, id) {
                if let Some(p) = doc["project_path"].as_str().filter(|s| !s.is_empty()) {
                    project_paths.insert(normalize_project_path(p));
                }
                items.push(doc);
            }
        }
    }

    // Only scan `project.dispatch` DAG `task_nodes` when the caller asked for
    // unfiltered state (`ids.is_empty()`) or named an ID that is not a direct
    // delegated Worker (`asgn-*` / `worker-*`). This avoids up to 64 redundant
    // storage RPCs on every `poll` iteration for direct assignments.
    let need_dag_scan = ids.is_empty()
        || ids
            .iter()
            .any(|id| !id.starts_with("asgn-") && !id.starts_with("worker-"));
    let mut dag_nodes = Vec::new();
    if need_dag_scan {
        if project_paths.is_empty() {
            if let Ok(heads) = project_dispatch_projects(client, owner, 32) {
                for h in heads {
                    if let Some(p) = h["value"]["projectPath"].as_str().filter(|s| !s.is_empty()) {
                        project_paths.insert(normalize_project_path(p));
                    }
                }
            }
        }
        for proj in &project_paths {
            if let Ok(rows) = project_dispatch_list(client, owner, proj, "task_nodes", None, 64) {
                for row in rows {
                    let raw_key = row["key"].as_str().unwrap_or("");
                    let Some(node_id) = raw_key.rsplit(':').next().filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    if !ids.is_empty() && !ids.iter().any(|wanted| wanted == node_id) {
                        continue;
                    }
                    if let Ok(doc) =
                        project_dispatch_get(client, owner, proj, "task_nodes", node_id)
                    {
                        if let Some(val) = doc.get("value").filter(|v| v.is_object()) {
                            dag_nodes.push(json!({
                                "project_path": proj,
                                "node_id": node_id,
                                "node": val,
                            }));
                        }
                    }
                }
            }
        }
    }

    let review_loops = if ids.is_empty() {
        list_pending_review_loops(client, owner, parent_conv_id, &project_paths)
    } else {
        Vec::new()
    };

    json!({
        "count": items.len(),
        "workers": items,
        "dag_node_count": dag_nodes.len(),
        "dag_nodes": dag_nodes,
        "review_loop_count": review_loops.len(),
        "review_loops": review_loops,
    })
}

/// Emit one durable owner-attention record and wake the Global Router home when a
/// Coordinator board transitions to all-terminal with no live Workers and no delivery
/// report covers that terminal transition. Idempotent per terminal transition: a repeated
/// settlement returns the stored attention receipt without writing again, counting twice
/// or re-enqueueing the wake. Never for empty boards, unbound Router homes, or the
/// Router/Watchdog home boards.
pub(in crate::engine::tools) fn emit_board_terminal_owner_attention(
    client: &StorageV2Client,
    scope: &tofu_contracts::coordinator_report::ReportScope,
    board: &Value,
    previous_board_updated_at: u64,
    data_root: Option<&Path>,
) -> Option<Value> {
    let root = data_root?;
    let owner = scope.owner;
    let norm_proj = normalize_project_path(&scope.project_path);
    if owner == 0 || norm_proj.is_empty() {
        return None;
    }
    let home = router_home_path(root, owner);
    if norm_proj == home || norm_proj == watchdog_home_path(root, owner) {
        return None;
    }
    let router_binding = record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &home),
    )
    .ok()?;
    let router_conv_id = router_binding["value"]["conversationId"]
        .as_str()
        .filter(|id| !id.is_empty() && *id != scope.coordinator_id)?
        .to_owned();
    let report_head = record_get(
        client,
        owner,
        tofu_contracts::coordinator_report::head_namespace(),
        &tofu_contracts::coordinator_report::head_key(owner, &scope.project_path, |input| {
            sha256_hex(input.as_bytes())
        }),
    )
    .ok()?;
    let head = &report_head["value"];
    if head["scope"] == json!(scope)
        && head["latest"]["kind"] == json!("delivery")
        && head["latest"]["createdAt"]
            .as_u64()
            .is_some_and(|at| at >= previous_board_updated_at)
    {
        return None;
    }
    let assignments = list_owned_assignments(client, owner).ok()?;
    let live_worker = assignments.iter().any(|(_, doc, _)| {
        let status = doc["status"].as_str().unwrap_or("");
        if !matches!(
            status,
            "running"
                | "pending"
                | "starting"
                | "queued"
                | "active"
                | "waiting"
                | "waiting_dependencies"
        ) {
            return false;
        }
        let parent = doc
            .get("parent_conversation_id")
            .or_else(|| doc.get("parentConversationId"))
            .and_then(Value::as_str);
        let project = doc
            .get("project_path")
            .or_else(|| doc.get("projectPath"))
            .and_then(Value::as_str)
            .map(normalize_project_path);
        parent == Some(scope.coordinator_id.as_str())
            || project.as_deref() == Some(norm_proj.as_str())
    });
    if live_worker {
        return None;
    }
    let tasks: Vec<Value> = board["tasks"].as_array().into_iter().flatten()
        .map(|t| json!({"title": t.get("title").cloned().unwrap_or(Value::Null), "status": t.get("status").cloned().unwrap_or(Value::Null)})).collect();
    if tasks.is_empty() {
        return None;
    }
    let revision = board["revision"].as_u64().unwrap_or(0);
    let updated_at = board["updatedAt"].as_u64().unwrap_or(0);
    let id = tofu_contracts::router_report_notice::board_terminal_attention_id(
        owner,
        &scope.project_path,
        &scope.coordinator_id,
        scope.binding_revision,
        revision,
        updated_at,
        |input| sha256_hex(input.as_bytes()),
    );
    let key = format!("{owner}:{id}");
    let ns = tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
    if let Ok(existing) = record_get(client, owner, ns, &key) {
        if existing["value"].is_object() {
            return Some(existing["value"].clone());
        }
    }
    let record = json!({
        "id": id, "owner": owner,
        "kind": tofu_contracts::router_report_notice::BOARD_TERMINAL_ATTENTION_KIND,
        "namespace": ns, "projectPath": scope.project_path, "coordinatorId": scope.coordinator_id,
        "bindingRevision": scope.binding_revision, "boardRevision": revision, "boardUpdatedAt": updated_at,
        "terminalTaskCount": tasks.len(), "tasks": tasks, "routerConversationId": router_conv_id,
        "createdAt": now_iso(), "createdAtMs": now_unix_ms(), "status": "open",
    });
    record_put(
        client,
        owner,
        ns,
        &key,
        record.clone(),
        None,
        &format!("owner-attention:{id}"),
    )
    .ok()?;
    let router_model = resolve_conversation_model(client, owner, &router_conv_id, None, Some(root))
        .unwrap_or_else(|| "default".to_owned());
    let router_doc = read_conversation_doc(client, owner, &router_conv_id, false).ok();
    let cfg = build_wake_execution_config(
        client,
        owner,
        &router_model,
        "global_router_l0",
        &home,
        router_doc.as_ref(),
        Some(root),
    );
    let notice = tofu_contracts::router_report_notice::render_board_terminal_notice(&record);
    let now_ms = now_unix_ms() as i64;
    let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
        owner_user_id: owner as i64,
        target_conv_id: router_conv_id.clone(),
        semantic_key: format!("board_terminal:{}:{revision}", scope.coordinator_id),
        kind: tofu_contracts::lead_inbox::LeadInboxKind::BoardAttention,
        priority: tofu_contracts::lead_inbox::LeadInboxKind::BoardAttention.default_priority(),
        source_conv_id: Some(scope.coordinator_id.clone()),
        subject_id: id.clone(),
        title: format!("Board terminal without delivery ({})", scope.project_path),
        summary: notice.clone(),
        payload: record.clone(),
        coalesced_count: 1,
        first_seen_ms: now_ms,
        last_seen_ms: now_ms,
        state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
        consumed_by_turn_id: None,
        consumed_at_ms: None,
    };
    let _ = crate::engine::tools::lead_inbox::deliver_or_coalesce_lead_wake(
        client,
        owner,
        &router_conv_id,
        inbox_item,
        &format!("Board terminal without delivery ({})", scope.project_path),
        &notice,
        cfg,
        &format!("board-terminal-attention:{id}"),
    );
    Some(record)
}
