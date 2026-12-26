//! Read-side owner Attention Center aggregator (`GET /api/v4/attention`).

use super::*;

struct AttentionStorageExtra {
    outbox_rows: Vec<Value>,
    owner_attn_rows: Vec<Value>,
    lead_inbox_rows: Vec<Value>,
    redline_snapshots: Vec<(String, project_dispatch_service::DispatchSnapshot)>,
    live_gates_questions: Vec<(String, String, i64, PendingQuestion)>,
    live_gates_write_approvals: Vec<Value>,
    live_gates_stdin_requests: Vec<Value>,
    queues_by_conv: HashMap<String, Vec<Value>>,
    conv_titles: HashMap<String, String>,
}

pub(super) async fn handle_attention_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_conversations_owner(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let is_admin = principal.is_some_and(|ctx| ctx.has_scope("admin"));
    let now_ms = now_millis();

    let home = router::router_home_location(routes, owner);
    let watchdog = router::watchdog_location(routes, owner);

    // 1. Reuse the shared owner-scoped coordination snapshot (single-flight
    //    across `/attention`, `/router/office`, and `/project/coordination/summary`)
    //    concurrently with the admin lifecycle file check.
    let lifecycle_fut = async {
        if !is_admin {
            return Vec::new();
        }
        let data_dir = routes.data_dir();
        let now_sec = now_seconds();
        crate::spawn_blocking(move || {
            config_surface::list_pending_lifecycle_approvals(&data_dir, now_sec)
        })
        .await
        .unwrap_or_default()
    };

    let (shared_res, lifecycle_records) = tokio::join!(
        routes
            .owner_coordination_cache
            .shared_snapshot(routes, owner),
        lifecycle_fut,
    );
    let shared = match shared_res {
        Ok(s) => s,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let available_bindings = &shared.available_bindings;
    let progress_heads = &shared.progress_heads;
    let report_views = &shared.report_views;

    // Scan live running/queued conversations for active ask_human / write_approval / stdin gates.
    let mut active_conv_ids: BTreeSet<String> = BTreeSet::new();
    let mut live_assignment_ids: HashSet<String> = HashSet::new();
    let busy_jobs_available = shared.busy_jobs.is_ok();
    if let Ok(Value::Array(jobs)) = &shared.busy_jobs {
        for job in jobs {
            if let Some(cid) = is_active_job_for_owner(job, owner) {
                active_conv_ids.insert(cid);
            }
            if let Some(aid) = job
                .get("assignmentId")
                .or_else(|| job.get("assignment_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                live_assignment_ids.insert(aid.to_owned());
            }
        }
    }

    let watchdog_faults = collect_open_watchdog_faults(
        shared.watchdog_live_sigs.as_deref().unwrap_or(&[]),
        shared.watchdog_open_sigs.as_deref().unwrap_or(&[]),
        owner,
    );
    let parsed_questions: Vec<(String, String, Value)> = shared
        .questions
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter_map(|row| projects::parse_open_question_record(owner, row))
        .collect();

    let project_paths: Vec<String> = available_bindings
        .iter()
        .filter(|b| b.project_path != home && b.project_path != watchdog)
        .map(|b| b.project_path.clone())
        .collect();

    // 2. Run Attention-specific storage reads (exact-epoch cached + single-flight)
    //    concurrently with the fused single-pass git integration & dirty check.
    let extra_fut =
        routes
            .owner_coordination_cache
            .get_or_compute_attention_extra(owner, || {
                let project_paths = &project_paths;
                let active_conv_ids = &active_conv_ids;
                let parsed_questions = &parsed_questions;
                async move {
                    let outbox_prefix = format!("u{owner}/outbox/");
                    let owner_attn_prefix = format!("{owner}:");
                    let inbox_prefix = format!("{owner}:");
                    let mut queued_convs_q = Map::new();
                    queued_convs_q.insert("user_id".to_owned(), Value::from(owner));
                    queued_convs_q.insert(
                        "reap_probe_contract".to_owned(),
                        Value::String("tofu.queue.reap-probe/v1".to_owned()),
                    );
                    queued_convs_q.insert("now_ms".to_owned(), Value::from(now_ms));

                    let (
                        outbox_res,
                        owner_attn_res,
                        lead_inbox_res,
                        queued_convs_all_res,
                        redline_res,
                    ) = tokio::join!(
                        router::list_namespace_records(
                            routes,
                            owner,
                            CHANNELS_NAMESPACE,
                            &outbox_prefix
                        ),
                        router::list_namespace_records(
                            routes,
                            owner,
                            OWNER_ATTENTION_NAMESPACE,
                            &owner_attn_prefix
                        ),
                        router::list_namespace_records(
                            routes,
                            owner,
                            LEAD_INBOX_NAMESPACE,
                            &inbox_prefix
                        ),
                        routes.query("queue.conversations.list_all", queued_convs_q),
                        project_dispatch_service::load_live_redline_snapshots_batch(
                            routes,
                            owner,
                            project_paths,
                            now_ms,
                        ),
                    );

                    let outbox_rows = outbox_res.unwrap_or_default();
                    let owner_attn_rows = owner_attn_res.unwrap_or_default();
                    let lead_inbox_rows = lead_inbox_res.unwrap_or_default();
                    let redline_snapshots: Vec<(
                        String,
                        project_dispatch_service::DispatchSnapshot,
                    )> = redline_res
                        .into_iter()
                        .filter_map(|(pp, res)| res.ok().flatten().map(|snap| (pp, snap)))
                        .collect();

                    let inbox_unread = count_lead_inbox_unread(&lead_inbox_rows, owner);
                    let mut queue_inspect_convs: BTreeSet<String> = BTreeSet::new();
                    for binding in available_bindings {
                        queue_inspect_convs.insert(binding.conversation_id.clone());
                    }
                    if let Ok(ref raw_queued) = queued_convs_all_res {
                        for cid in parse_queued_conv_ids_for_owner(raw_queued, owner) {
                            queue_inspect_convs.insert(cid);
                        }
                    }
                    for cid in inbox_unread.keys() {
                        queue_inspect_convs.insert(cid.clone());
                    }

                    let snap_ids: Vec<String> = active_conv_ids.iter().cloned().collect();
                    let snap_payloads: Vec<Map<String, Value>> = snap_ids
                        .iter()
                        .map(|cid| {
                            Map::from_iter([
                                ("conversation_id".to_owned(), Value::String(cid.clone())),
                                ("user_id".to_owned(), Value::from(owner)),
                                ("window_limit".to_owned(), Value::from(2i64)),
                            ])
                        })
                        .collect();
                    let queue_ids: Vec<String> = queue_inspect_convs.iter().cloned().collect();
                    let queue_payloads: Vec<Map<String, Value>> = queue_ids
                        .iter()
                        .map(|cid| {
                            Map::from_iter([
                                ("conv_id".to_owned(), Value::String(cid.clone())),
                                ("user_id".to_owned(), Value::from(owner)),
                                ("mode".to_owned(), Value::String("preview".to_owned())),
                            ])
                        })
                        .collect();

                    let (snapshots_res, queues_res) = tokio::join!(
                        async {
                            if snap_payloads.is_empty() {
                                Ok(Vec::new())
                            } else {
                                routes.query_many("turn.sync.snapshot", snap_payloads).await
                            }
                        },
                        async {
                            if queue_payloads.is_empty() {
                                Ok(Vec::new())
                            } else {
                                routes.query_many("queue.list", queue_payloads).await
                            }
                        },
                    );

                    let mut live_gates = LiveTurnGates {
                        questions: Vec::new(),
                        write_approvals: Vec::new(),
                        stdin_requests: Vec::new(),
                    };
                    if let Ok(snapshots) = snapshots_res {
                        for (cid, snap) in snap_ids.iter().zip(snapshots.iter()) {
                            extract_live_gates_from_snapshot(cid, snap, &mut live_gates);
                        }
                    }

                    let mut queues_by_conv: HashMap<String, Vec<Value>> = HashMap::new();
                    if let Ok(queue_lists) = queues_res {
                        for (cid, raw_list) in queue_ids.into_iter().zip(queue_lists) {
                            if let Value::Array(rows) = raw_list {
                                queues_by_conv.insert(cid, rows);
                            }
                        }
                    }

                    let mut title_conv_ids: BTreeSet<String> = BTreeSet::new();
                    for binding in available_bindings {
                        title_conv_ids.insert(binding.conversation_id.clone());
                    }
                    for (cid, _, _, _) in &live_gates.questions {
                        title_conv_ids.insert(cid.clone());
                    }
                    for row in &live_gates.write_approvals {
                        if let Some(cid) = row.get("conversationId").and_then(Value::as_str) {
                            title_conv_ids.insert(cid.to_owned());
                        }
                    }
                    for row in &live_gates.stdin_requests {
                        if let Some(cid) = row.get("conversationId").and_then(Value::as_str) {
                            title_conv_ids.insert(cid.to_owned());
                        }
                    }
                    for (cid, _, _) in parsed_questions {
                        title_conv_ids.insert(cid.clone());
                    }
                    for row in &owner_attn_rows {
                        if let Some(cid) = row
                            .pointer("/value/coordinatorId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            title_conv_ids.insert(cid.to_owned());
                        }
                    }
                    for cid in queues_by_conv.keys() {
                        title_conv_ids.insert(cid.clone());
                    }
                    for cid in inbox_unread.keys() {
                        title_conv_ids.insert(cid.clone());
                    }

                    let mut conv_titles: HashMap<String, String> = HashMap::new();
                    if !title_conv_ids.is_empty() {
                        let ids: Vec<String> = title_conv_ids.into_iter().collect();
                        let payloads: Vec<Map<String, Value>> = ids
                            .iter()
                            .map(|cid| {
                                Map::from_iter([
                                    ("conv_id".to_owned(), Value::String(cid.clone())),
                                    ("user_id".to_owned(), Value::from(owner)),
                                    ("derive_messages".to_owned(), Value::Bool(false)),
                                ])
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

                    Ok(AttentionStorageExtra {
                        outbox_rows,
                        owner_attn_rows,
                        lead_inbox_rows,
                        redline_snapshots,
                        live_gates_questions: live_gates.questions,
                        live_gates_write_approvals: live_gates.write_approvals,
                        live_gates_stdin_requests: live_gates.stdin_requests,
                        queues_by_conv,
                        conv_titles,
                    })
                }
            });

    let git_fut = join_all(project_paths.iter().map(|pp| {
        let pp_owned = pp.clone();
        async move {
            let pp_check = pp_owned.clone();
            let res = crate::spawn_blocking(move || inspect_git_integration_status_sync(&pp_check))
                .await
                .unwrap_or((0, false));
            (pp_owned, res)
        }
    }));

    let (extra_res, git_statuses) = tokio::join!(extra_fut, git_fut);
    let extra = match extra_res {
        Ok(e) => e,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let inbox_unread_by_conv = count_lead_inbox_unread(&extra.lead_inbox_rows, owner);
    let queues_by_conv = &extra.queues_by_conv;
    let conv_titles = &extra.conv_titles;
    let owner_attn_rows = &extra.owner_attn_rows;
    let outbox_rows = &extra.outbox_rows;
    let git_status_by_project: HashMap<String, (usize, bool)> = git_statuses.into_iter().collect();

    let mut binding_by_conv: HashMap<String, (&'static str, String, i64)> = HashMap::new();
    let mut conv_by_project: HashMap<String, String> = HashMap::new();
    for binding in available_bindings {
        let kind = if binding.project_path == home {
            "router"
        } else if binding.project_path == watchdog {
            "watchdog"
        } else {
            "project"
        };
        binding_by_conv.insert(
            binding.conversation_id.clone(),
            (kind, binding.project_path.clone(), binding.revision),
        );
        conv_by_project.insert(
            binding.project_path.clone(),
            binding.conversation_id.clone(),
        );
    }

    let resolve_scope = |conv_id: &str, project_path_override: Option<&str>| -> Value {
        if let Some((bkind, bpath, _)) = binding_by_conv.get(conv_id) {
            let scope = match *bkind {
                "router" => "global_router",
                "watchdog" => "watchdog",
                _ => "project",
            };
            let label =
                scope_label_for_binding(bkind, bpath, conv_titles.get(conv_id).map(String::as_str));
            json!({
                "scope": scope,
                "scopeLabel": label,
                "conversationId": conv_id,
                "projectPath": bpath,
            })
        } else {
            let label = conv_titles
                .get(conv_id)
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| conv_id.to_owned());
            let mut src = Map::new();
            src.insert("scope".to_owned(), Value::String("conversation".to_owned()));
            src.insert("scopeLabel".to_owned(), Value::String(label));
            src.insert(
                "conversationId".to_owned(),
                Value::String(conv_id.to_owned()),
            );
            if let Some(pp) = project_path_override.filter(|s| !s.is_empty()) {
                src.insert("projectPath".to_owned(), Value::String(pp.to_owned()));
            }
            Value::Object(src)
        }
    };

    let mut items: Vec<Value> = Vec::new();
    let mut question_item_idx: HashMap<(String, String), usize> = HashMap::new();
    let mut open_question_ids_by_conv: HashMap<String, HashSet<String>> = HashMap::new();
    let mut open_question_turns_by_conv: HashMap<String, HashSet<String>> = HashMap::new();
    let mut blocking_gate_convs: HashSet<String> = HashSet::new();
    let mut board_metrics_by_conv: HashMap<String, LeadBoardMetrics> = HashMap::new();

    // 1. Live `ask_human` / `request_approval` gates from running Turns across ALL conversations.
    for (cid, turn_id, ordinal, pq) in &extra.live_gates_questions {
        let ordinal = *ordinal;
        let gid = pq.guidance_id.trim().to_owned();
        if gid.is_empty() {
            continue;
        }
        let key = (cid.clone(), gid.clone());
        if question_item_idx.contains_key(&key) {
            continue;
        }
        open_question_ids_by_conv
            .entry(cid.clone())
            .or_default()
            .insert(gid.clone());
        if !turn_id.is_empty() {
            open_question_turns_by_conv
                .entry(cid.clone())
                .or_default()
                .insert(turn_id.clone());
        }
        if pq.blocking {
            blocking_gate_convs.insert(cid.clone());
        }
        let tier = if pq.blocking {
            "blocking_gate"
        } else {
            "decision"
        };
        let mut src = resolve_scope(cid, None);
        if let Some(obj) = src.as_object_mut() {
            obj.insert("turnId".to_owned(), Value::String(turn_id.clone()));
            obj.insert("ordinal".to_owned(), Value::from(ordinal));
            obj.insert("guidanceId".to_owned(), Value::String(gid.clone()));
            obj.insert("hasLiveGate".to_owned(), Value::Bool(true));
        }
        let mut actions = vec![json!("answer")];
        if !pq.blocking {
            actions.push(json!("confirm_default"));
        }
        actions.push(json!("open_conversation"));
        let idx = items.len();
        items.push(json!({
            "id": format!("att:question:{cid}:{gid}"),
            "tier": tier,
            "kind": "ask_human",
            "blocking": pq.blocking,
            "headline": first_non_empty_line(&pq.question),
            "question": pq.question,
            "responseType": pq.response_type,
            "options": pq.options,
            "defaultText": "",
            "recommendation": pq.recommendation.clone().unwrap_or_default(),
            "createdAt": 0,
            "source": src,
            "actions": actions,
        }));
        question_item_idx.insert(key, idx);
    }

    // 2. Live `write_approval` gates from running Turns.
    for row in &extra.live_gates_write_approvals {
        let cid = row["conversationId"].as_str().unwrap_or("");
        let approval_id = row["approvalId"].as_str().unwrap_or("");
        if cid.is_empty() || approval_id.is_empty() {
            continue;
        }
        blocking_gate_convs.insert(cid.to_owned());
        let mut src = resolve_scope(cid, None);
        if let Some(obj) = src.as_object_mut() {
            obj.insert("turnId".to_owned(), row["turnId"].clone());
            obj.insert("ordinal".to_owned(), row["ordinal"].clone());
            obj.insert("approvalId".to_owned(), json!(approval_id));
            if let Some(tn) = row
                .get("toolName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                obj.insert("toolName".to_owned(), json!(tn));
            }
        }
        let detail = row["detail"].as_str().unwrap_or("");
        items.push(json!({
            "id": format!("att:write_approval:{approval_id}"),
            "tier": "blocking_gate",
            "kind": "write_approval",
            "blocking": true,
            "headline": first_non_empty_line(detail),
            "context": detail,
            "createdAt": row["createdAt"].clone(),
            "source": src,
            "actions": ["approve", "deny", "open_conversation"],
        }));
    }

    // 3. Live `stdin_request` gates from running Turns.
    for row in &extra.live_gates_stdin_requests {
        let cid = row["conversationId"].as_str().unwrap_or("");
        let stdin_id = row["stdinId"].as_str().unwrap_or("");
        if cid.is_empty() || stdin_id.is_empty() {
            continue;
        }
        blocking_gate_convs.insert(cid.to_owned());
        let mut src = resolve_scope(cid, None);
        if let Some(obj) = src.as_object_mut() {
            obj.insert("turnId".to_owned(), row["turnId"].clone());
            obj.insert("ordinal".to_owned(), row["ordinal"].clone());
            obj.insert("stdinId".to_owned(), json!(stdin_id));
            if let Some(tn) = row
                .get("toolName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                obj.insert("toolName".to_owned(), json!(tn));
            }
        }
        let prompt = row["prompt"].as_str().unwrap_or("");
        items.push(json!({
            "id": format!("att:stdin:{stdin_id}"),
            "tier": "blocking_gate",
            "kind": "stdin_request",
            "blocking": true,
            "headline": first_non_empty_line(prompt),
            "context": prompt,
            "createdAt": row["createdAt"].clone(),
            "source": src,
            "actions": ["send_stdin", "send_eof", "open_conversation"],
        }));
    }

    // 4. Persisted open `request_user_decision` records (`router.proactive.questions.v1`).
    for (cid, gid, entry) in parsed_questions {
        open_question_ids_by_conv
            .entry(cid.clone())
            .or_default()
            .insert(gid.clone());
        let turn_id = entry
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !turn_id.is_empty() {
            open_question_turns_by_conv
                .entry(cid.clone())
                .or_default()
                .insert(turn_id.clone());
        }
        let key = (cid.clone(), gid.clone());
        if let Some(&existing_idx) = question_item_idx.get(&key) {
            if let Some(existing) = items.get_mut(existing_idx).and_then(Value::as_object_mut) {
                if existing
                    .get("createdAt")
                    .and_then(is_strict_int)
                    .unwrap_or(0)
                    == 0
                {
                    existing.insert("createdAt".to_owned(), entry["createdAt"].clone());
                }
                if existing
                    .get("recommendation")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
                {
                    if let Some(rec) = entry.get("recommendation").cloned() {
                        existing.insert("recommendation".to_owned(), rec);
                    }
                }
                if existing
                    .get("defaultText")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
                {
                    if let Some(def) = entry.get("defaultText").cloned() {
                        existing.insert("defaultText".to_owned(), def);
                    }
                }
            }
            continue;
        }
        let blocking = entry
            .get("blocking")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let question = entry
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let default_text = entry
            .get("defaultText")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let recommendation = entry
            .get("recommendation")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let options: Vec<Value> = entry
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .filter_map(|(i, v)| {
                        let label = v
                            .as_str()
                            .or_else(|| v.get("label").and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?;
                        let id = v
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| (i + 1).to_string());
                        Some(json!({ "id": id, "label": label }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let response_type = if options.is_empty() {
            "free_text"
        } else {
            "choice"
        };
        let mut src = resolve_scope(&cid, None);
        if let Some(obj) = src.as_object_mut() {
            if !turn_id.is_empty() {
                obj.insert("turnId".to_owned(), Value::String(turn_id));
            }
            obj.insert("ordinal".to_owned(), entry["ordinal"].clone());
            obj.insert("guidanceId".to_owned(), Value::String(gid.clone()));
            obj.insert("hasLiveGate".to_owned(), Value::Bool(false));
        }
        let mut actions = vec![json!("answer")];
        if !blocking && (!default_text.is_empty() || !recommendation.is_empty()) {
            actions.push(json!("confirm_default"));
        }
        actions.push(json!("open_conversation"));
        let idx = items.len();
        items.push(json!({
            "id": format!("att:question:{cid}:{gid}"),
            "tier": if blocking { "blocking_gate" } else { "decision" },
            "kind": "request_user_decision",
            "blocking": blocking,
            "headline": first_non_empty_line(&question),
            "question": question,
            "responseType": response_type,
            "options": options,
            "defaultText": default_text,
            "recommendation": recommendation,
            "createdAt": entry["createdAt"].clone(),
            "source": src,
            "actions": actions,
        }));
        question_item_idx.insert(key, idx);
    }

    // 5. Coordinator task boards (`owner_decision` merge, `owner_action`, `dangling_decision`),
    //    overdue commitments, and unread reports (`blocked`, `decision`, `delivery`).
    for ((binding, head_res), report_res) in available_bindings
        .iter()
        .zip(progress_heads)
        .zip(report_views)
    {
        let cid = &binding.conversation_id;
        let project_path = &binding.project_path;
        let active_qids = open_question_ids_by_conv
            .get(cid)
            .cloned()
            .unwrap_or_default();
        let base_src = resolve_scope(cid, Some(project_path));

        if let Ok(Some(head)) = head_res {
            let metrics = board_metrics_by_conv.entry(cid.clone()).or_default();
            let translation = head.get("translation").filter(|v| v.is_object());
            if let Some(board) = head.get("board").filter(|v| v.is_object()) {
                let board_updated_at = board
                    .get("updatedAt")
                    .and_then(is_strict_int)
                    .unwrap_or(0)
                    .max(0);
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
                    None => plan_transition_in_memory(&Value::Null, &[], board, &Map::new(), false),
                };
                for (task, tkey) in tasks.iter().zip(task_keys.iter()) {
                    if task.get("status").and_then(Value::as_str) != Some("pending") {
                        continue;
                    }
                    let wk = classify_pending_wait_kind(
                        task,
                        Some(&active_qids),
                        Some(&live_assignment_ids),
                        None,
                        None,
                    );
                    let raw_title = task.get("title").and_then(Value::as_str).unwrap_or("");
                    let title = translated_text(translation, raw_title);
                    let blocker = task.get("blocker").and_then(Value::as_object);

                    match wk {
                        PendingWaitKind::OwnerDecision => {
                            metrics.owner_decision += 1;
                            let qid = blocker
                                .and_then(|b| b.get("questionId"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .unwrap_or("");
                            if let Some(&idx) =
                                question_item_idx.get(&(cid.clone(), qid.to_owned()))
                            {
                                if let Some(src_obj) = items
                                    .get_mut(idx)
                                    .and_then(|it| it.get_mut("source"))
                                    .and_then(Value::as_object_mut)
                                {
                                    src_obj.insert("taskKey".to_owned(), json!(tkey));
                                    src_obj.insert("taskTitle".to_owned(), json!(title));
                                }
                            } else {
                                // Fallback: never drop an owner_decision row silently.
                                let q_text = blocker
                                    .and_then(|b| b.get("question"))
                                    .and_then(Value::as_str)
                                    .map(|s| translated_text(translation, s))
                                    .unwrap_or_default();
                                let mut src = base_src.clone();
                                if let Some(obj) = src.as_object_mut() {
                                    obj.insert("taskKey".to_owned(), json!(tkey));
                                    obj.insert("taskTitle".to_owned(), json!(title));
                                    if !qid.is_empty() {
                                        obj.insert("guidanceId".to_owned(), json!(qid));
                                    }
                                }
                                items.push(json!({
                                    "id": format!("att:board_decision:{cid}:{tkey}"),
                                    "tier": "decision",
                                    "kind": "board_owner_action",
                                    "blocking": false,
                                    "headline": title,
                                    "whatToDo": q_text,
                                    "context": task.get("reason").and_then(Value::as_str).map(|s| translated_text(translation, s)).unwrap_or_default(),
                                    "checkCondition": "",
                                    "createdAt": board_updated_at,
                                    "source": src,
                                    "actions": ["reply", "recheck", "open_conversation"],
                                }));
                            }
                        }
                        PendingWaitKind::OwnerAction => {
                            metrics.owner_action += 1;
                            let resource = blocker
                                .and_then(|b| b.get("resource"))
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let owner_action = blocker
                                .and_then(|b| b.get("ownerAction"))
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let lower_blob = format!(
                                "{} {} {}",
                                resource.to_ascii_lowercase(),
                                owner_action.to_ascii_lowercase(),
                                title.to_ascii_lowercase()
                            );
                            if lower_blob.contains("overlap")
                                || lower_blob.contains("dirty")
                                || lower_blob.contains("uncommitted")
                                || lower_blob.contains("landing")
                            {
                                metrics.dirty_checkout_blocker = true;
                            }
                            let check = blocker
                                .and_then(|b| b.get("check"))
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let reason = task
                                .get("reason")
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let context = if !resource.is_empty() && !reason.is_empty() {
                                format!("{resource} — {reason}")
                            } else if !resource.is_empty() {
                                resource
                            } else {
                                reason
                            };
                            let mut src = base_src.clone();
                            if let Some(obj) = src.as_object_mut() {
                                obj.insert("taskKey".to_owned(), json!(tkey));
                                obj.insert("taskTitle".to_owned(), json!(title));
                            }
                            items.push(json!({
                                "id": format!("att:board_action:{cid}:{tkey}"),
                                "tier": "owner_action",
                                "kind": "board_owner_action",
                                "blocking": false,
                                "headline": title,
                                "whatToDo": owner_action,
                                "context": context,
                                "checkCondition": check,
                                "createdAt": board_updated_at,
                                "source": src,
                                "actions": ["recheck", "reply", "open_conversation"],
                            }));
                        }
                        PendingWaitKind::DanglingDecision => {
                            metrics.dangling_decision += 1;
                            let q_text = blocker
                                .and_then(|b| b.get("question"))
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let qid = blocker
                                .and_then(|b| b.get("questionId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let mut src = base_src.clone();
                            if let Some(obj) = src.as_object_mut() {
                                obj.insert("taskKey".to_owned(), json!(tkey));
                                obj.insert("taskTitle".to_owned(), json!(title));
                                if !qid.is_empty() {
                                    obj.insert("guidanceId".to_owned(), json!(qid));
                                }
                            }
                            items.push(json!({
                                "id": format!("att:dangling:{cid}:{tkey}"),
                                "tier": "exception",
                                "kind": "dangling_decision",
                                "blocking": false,
                                "headline": title,
                                "whatToDo": q_text,
                                "context": format!("questionId={qid}"),
                                "createdAt": board_updated_at,
                                "source": src,
                                "actions": ["recheck", "reply", "open_conversation"],
                            }));
                        }
                        PendingWaitKind::ReadyToDispatch => {
                            metrics.ready_to_dispatch += 1;
                        }
                        PendingWaitKind::OrphanedDispatch => {
                            metrics.orphaned_dispatch += 1;
                        }
                        PendingWaitKind::ExternalResource => {
                            metrics.external_resource += 1;
                        }
                        _ => {}
                    }
                }
            }

            // Overdue commitments on this Coordinator board.
            if let Some(commitments) = head.get("commitments").and_then(Value::as_array) {
                for commitment in commitments {
                    if commitment.get("state").and_then(Value::as_str) != Some("open") {
                        continue;
                    }
                    let due_at = commitment
                        .get("dueAt")
                        .and_then(is_strict_int)
                        .unwrap_or(i64::MAX);
                    if due_at >= now_ms {
                        continue;
                    }
                    let title = commitment
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let slips = commitment.get("slips").and_then(is_strict_int).unwrap_or(0);
                    let mut src = base_src.clone();
                    if let Some(obj) = src.as_object_mut() {
                        obj.insert("dueAt".to_owned(), json!(due_at));
                        obj.insert("slips".to_owned(), json!(slips));
                    }
                    items.push(json!({
                        "id": format!("att:commitment:{cid}:{due_at}:{}", &sha256_hex(title.as_bytes())[..12]),
                        "tier": "exception",
                        "kind": "overdue_commitment",
                        "blocking": false,
                        "headline": title,
                        "context": "",
                        "createdAt": due_at,
                        "source": src,
                        "actions": ["reply", "open_conversation"],
                    }));
                }
            }
        }

        // Unread coordinator reports (`blocked`, `decision`, `delivery`).
        if let Ok(report) = report_res {
            let unread = report
                .get("unread")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if unread {
                if let Some(latest) = report.get("latest").and_then(Value::as_object) {
                    let rkind = latest.get("kind").and_then(Value::as_str).unwrap_or("");
                    let turn_id = latest
                        .get("turnId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let skip_decision_dup = rkind == "decision"
                        && open_question_turns_by_conv
                            .get(cid)
                            .is_some_and(|turns| turns.contains(&turn_id));
                    if !skip_decision_dup && matches!(rkind, "blocked" | "decision" | "delivery") {
                        let (tier, item_kind, actions) = match rkind {
                            "blocked" => (
                                "exception",
                                "blocked_report",
                                json!(["mark_read", "reply", "open_conversation"]),
                            ),
                            "decision" => (
                                "decision",
                                "decision_report",
                                json!(["reply", "mark_read", "open_conversation"]),
                            ),
                            _ => (
                                "deliverable",
                                "delivery_report",
                                json!(["mark_read", "open_conversation"]),
                            ),
                        };
                        let title = latest
                            .get("translatedTitle")
                            .or_else(|| latest.get("title"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let created_at = latest
                            .get("createdAt")
                            .and_then(is_strict_int)
                            .unwrap_or(0)
                            .max(0);
                        let ordinal = latest.get("ordinal").and_then(is_strict_int).unwrap_or(0);
                        let mut src = base_src.clone();
                        if let Some(obj) = src.as_object_mut() {
                            obj.insert("turnId".to_owned(), json!(turn_id));
                            obj.insert("ordinal".to_owned(), json!(ordinal));
                            obj.insert("bindingRevision".to_owned(), json!(binding.revision));
                            obj.insert("reportKind".to_owned(), json!(rkind));
                        }
                        items.push(json!({
                            "id": format!("att:report:{cid}:{turn_id}"),
                            "tier": tier,
                            "kind": item_kind,
                            "blocking": false,
                            "headline": title,
                            "context": "",
                            "createdAt": created_at,
                            "source": src,
                            "actions": actions,
                        }));
                    }
                }
            }
        }
    }

    // 6. Live DAG redline decisions across bound projects.
    for (project_path, snapshot) in &extra.redline_snapshots {
        let coord_id = conv_by_project
            .get(project_path)
            .cloned()
            .unwrap_or_default();
        let base_src = if !coord_id.is_empty() {
            resolve_scope(&coord_id, Some(project_path))
        } else {
            json!({
                "scope": "project",
                "scopeLabel": path_basename(project_path),
                "projectPath": project_path,
            })
        };
        for card in live_redline_decisions(snapshot, now_ms) {
            if !coord_id.is_empty() {
                blocking_gate_convs.insert(coord_id.clone());
            }
            let options: Vec<Value> = card
                .options
                .iter()
                .map(|opt| {
                    json!({
                        "id": opt.option_id,
                        "label": opt.label,
                        "description": opt.impact_summary,
                    })
                })
                .collect();
            let mut src = base_src.clone();
            if let Some(obj) = src.as_object_mut() {
                obj.insert("decisionId".to_owned(), json!(card.decision_id));
                obj.insert("taskNodeId".to_owned(), json!(card.task_node_id));
            }
            items.push(json!({
                "id": format!("att:redline:{}", card.decision_id),
                "tier": "blocking_gate",
                "kind": "dag_redline",
                "blocking": true,
                "headline": first_non_empty_line(&card.question_title),
                "question": card.question_title,
                "context": if card.redline_evidence.is_empty() {
                    format!("{:?}", card.category)
                } else {
                    card.redline_evidence.clone()
                },
                "responseType": "choice",
                "options": options,
                "createdAt": card.created_at_ms,
                "source": src,
                "actions": ["resolve", "open_conversation"],
            }));
        }
    }

    // 7. Pending server lifecycle approvals (admin scope only).
    for rec in lifecycle_records {
        let approval_id = rec
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if approval_id.is_empty() {
            continue;
        }
        let action_name = rec
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("restart");
        let reason = rec.get("reason").and_then(Value::as_str).unwrap_or("");
        let requested_at_ms = rec
            .get("requested_at")
            .and_then(Value::as_f64)
            .map(|sec| (sec * 1000.0) as i64)
            .unwrap_or(0)
            .max(0);
        items.push(json!({
            "id": format!("att:lifecycle:{approval_id}"),
            "tier": "blocking_gate",
            "kind": "lifecycle_approval",
            "blocking": true,
            "headline": if reason.is_empty() { format!("Server {action_name} approval") } else { first_non_empty_line(reason) },
            "context": reason,
            "createdAt": requested_at_ms,
            "source": {
                "scope": "system",
                "scopeLabel": "System Lifecycle",
                "approvalId": approval_id,
                "lifecycleAction": action_name,
            },
            "actions": ["approve", "deny"],
        }));
    }

    // 8. Pending channel outbox drafts (`channels.v1`, `state == "draft"`).
    for row in outbox_rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        if val.get("state").and_then(Value::as_str) != Some("draft") {
            continue;
        }
        let item_id = val
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if item_id.is_empty() {
            continue;
        }
        let thread = val.get("thread").and_then(Value::as_str).unwrap_or("");
        let text = val
            .get("text")
            .or_else(|| val.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let created_at = val
            .get("createdAtMs")
            .or_else(|| val.get("updatedAtMs"))
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let headline = {
            let line = first_non_empty_line(text);
            if line.is_empty() {
                format!("Outbox draft · {thread}")
            } else {
                line
            }
        };
        items.push(json!({
            "id": format!("att:outbox:{item_id}"),
            "tier": "decision",
            "kind": "outbox_draft",
            "blocking": false,
            "headline": headline,
            "context": text,
            "createdAt": created_at,
            "source": {
                "scope": "channel",
                "scopeLabel": thread,
                "itemId": item_id,
                "thread": thread,
            },
            "actions": ["approve", "discard"],
        }));
    }

    // 9. Open durable owner-attention records (`router.owner.attention.v1`).
    for row in owner_attn_rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        if val.get("status").and_then(Value::as_str) != Some("open") {
            continue;
        }
        let rec_id = val.get("id").and_then(Value::as_str).unwrap_or("");
        if rec_id.is_empty() {
            continue;
        }
        let cid = val
            .get("coordinatorId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let project_path = val.get("projectPath").and_then(Value::as_str).unwrap_or("");
        let kind = val.get("kind").and_then(Value::as_str).unwrap_or("notice");
        let task_count = val
            .get("terminalTaskCount")
            .and_then(is_strict_int)
            .unwrap_or(0);
        let created_at = val
            .get("createdAtMs")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let mut src = if !cid.is_empty() {
            resolve_scope(cid, Some(project_path))
        } else {
            json!({
                "scope": "project",
                "scopeLabel": path_basename(project_path),
                "projectPath": project_path,
            })
        };
        if let Some(obj) = src.as_object_mut() {
            obj.insert("recordId".to_owned(), json!(rec_id));
            obj.insert("attentionKind".to_owned(), json!(kind));
            obj.insert("terminalTaskCount".to_owned(), json!(task_count));
        }
        let tasks_summary = val
            .get("tasks")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("title").and_then(Value::as_str))
                    .take(4)
                    .collect::<Vec<_>>()
                    .join(" · ")
            })
            .unwrap_or_default();
        items.push(json!({
            "id": format!("att:owner_record:{rec_id}"),
            "tier": "deliverable",
            "kind": "owner_attention_record",
            "blocking": false,
            "headline": if tasks_summary.is_empty() {
                format!("{} ({task_count})", path_basename(project_path))
            } else {
                tasks_summary
            },
            "context": kind,
            "createdAt": created_at,
            "source": src,
            "actions": ["acknowledge", "open_conversation"],
        }));
    }

    // Deterministic order: blocking_gate > decision > owner_action > exception > deliverable.
    // Within actionable tiers: oldest first (FIFO so nothing starves); deliverables newest first.
    items.sort_by(|a, b| {
        let ta = a.get("tier").and_then(Value::as_str).unwrap_or("");
        let tb = b.get("tier").and_then(Value::as_str).unwrap_or("");
        let ra = tier_rank(ta);
        let rb = tier_rank(tb);
        if ra != rb {
            return ra.cmp(&rb);
        }
        let ca = a.get("createdAt").and_then(is_strict_int).unwrap_or(0);
        let cb = b.get("createdAt").and_then(is_strict_int).unwrap_or(0);
        let ord = if ta == "deliverable" {
            cb.cmp(&ca)
        } else {
            ca.cmp(&cb)
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
        let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
        let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
        ia.cmp(ib)
    });

    let mut blocking_gate = 0usize;
    let mut decision = 0usize;
    let mut owner_action = 0usize;
    let mut exception = 0usize;
    let mut deliverable = 0usize;
    for item in &items {
        match item.get("tier").and_then(Value::as_str).unwrap_or("") {
            "blocking_gate" => blocking_gate += 1,
            "decision" => decision += 1,
            "owner_action" => owner_action += 1,
            "exception" => exception += 1,
            "deliverable" => deliverable += 1,
            _ => {}
        }
    }
    let action_required = blocking_gate + decision + owner_action;
    let updates = exception + deliverable;
    let total = items.len();

    // Build unified `operations` telemetry (`leads`, `workerFailures`, `queueBacklogs`).
    let mut worker_failures: Vec<Value> = Vec::new();
    let mut active_workers_by_coord: HashMap<String, usize> = HashMap::new();
    let mut failed_workers_by_coord: HashMap<String, usize> = HashMap::new();
    let mut merge_failed_by_coord: HashSet<String> = HashSet::new();
    let mut seen_assignment_ids: HashSet<String> = HashSet::new();

    for row in shared.worker_rows.as_deref().unwrap_or(&[]) {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        let key_str = row.get("key").and_then(Value::as_str).unwrap_or("");
        let row_owner = val
            .get("owner")
            .or_else(|| val.get("user_id"))
            .or_else(|| val.get("userId"))
            .and_then(is_strict_int);
        let owner_prefix = format!("{owner}:");
        let owned = match row_owner {
            Some(u) => u == owner,
            None => key_str.starts_with(&owner_prefix),
        };
        if !owned {
            continue;
        }
        let aid = val
            .get("assignment_id")
            .or_else(|| val.get("assignmentId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_owned();
        if aid.is_empty() || !seen_assignment_ids.insert(aid.clone()) {
            continue;
        }
        let worker_conv = val
            .get("worker_conversation_id")
            .or_else(|| val.get("workerConversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let proj_path = val
            .get("project_path")
            .or_else(|| val.get("projectPath"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .unwrap_or_default();
        let coord_conv = val
            .get("parent_conversation_id")
            .or_else(|| val.get("parentConversationId"))
            .or_else(|| val.get("coordinatorId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| conv_by_project.get(&proj_path).cloned())
            .unwrap_or_default();
        let status_raw = val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_live = (!worker_conv.is_empty() && active_conv_ids.contains(&worker_conv))
            || live_assignment_ids.contains(&aid);
        if is_live || matches!(status_raw.as_str(), "pending" | "queued" | "starting") {
            if !coord_conv.is_empty() {
                *active_workers_by_coord.entry(coord_conv).or_insert(0) += 1;
            }
            continue;
        }
        if worker_assignment_is_archived_or_reviewed(val) {
            continue;
        }
        let failure_status = match status_raw.as_str() {
            "failed" | "error" => Some("failed"),
            "stalled" => Some("stalled"),
            "orphaned" => Some("orphaned"),
            "running" | "in_progress" | "active" | "claimed" if busy_jobs_available => {
                Some("orphaned")
            }
            _ => None,
        };
        let Some(failure_status) = failure_status else {
            continue;
        };
        let error_summary = extract_worker_error_summary(val);
        let error_class = classify_worker_error_class(val, &error_summary);
        if !coord_conv.is_empty() {
            *failed_workers_by_coord
                .entry(coord_conv.clone())
                .or_insert(0) += 1;
            if error_class == "merge_failed" {
                merge_failed_by_coord.insert(coord_conv.clone());
            }
        }
        let title = val
            .get("title")
            .or_else(|| val.get("objective"))
            .or_else(|| val.get("brief"))
            .and_then(Value::as_str)
            .map(first_non_empty_line)
            .unwrap_or_default();
        let updated_at_ms = extract_worker_updated_at_ms(val);
        worker_failures.push(json!({
            "assignmentId": aid,
            "workerConversationId": worker_conv,
            "coordinatorConversationId": coord_conv,
            "projectPath": proj_path,
            "title": title,
            "status": failure_status,
            "errorClass": error_class,
            "errorSummary": error_summary,
            "updatedAtMs": updated_at_ms,
        }));
    }
    worker_failures.sort_by(|a, b| {
        let ua = a.get("updatedAtMs").and_then(is_strict_int).unwrap_or(0);
        let ub = b.get("updatedAtMs").and_then(is_strict_int).unwrap_or(0);
        ub.cmp(&ua).then_with(|| {
            let ia = a.get("assignmentId").and_then(Value::as_str).unwrap_or("");
            let ib = b.get("assignmentId").and_then(Value::as_str).unwrap_or("");
            ia.cmp(ib)
        })
    });

    let mut ops_leads: Vec<Value> = Vec::with_capacity(available_bindings.len());
    for binding in available_bindings {
        let cid = &binding.conversation_id;
        let project_path = &binding.project_path;
        let (bkind, role) = if *project_path == home {
            ("router", "global_router")
        } else if *project_path == watchdog {
            ("watchdog", "watchdog")
        } else {
            ("project", "project_coordinator")
        };
        let title = conv_titles
            .get(cid)
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| scope_label_for_binding(bkind, project_path, None));
        let queue_rows = queues_by_conv.get(cid).map(Vec::as_slice).unwrap_or(&[]);
        let (queue_depth, pending_queue_count, nonhuman_queue_count, queue_breakdown) =
            compute_queue_breakdown(queue_rows);
        let inbox_unread = inbox_unread_by_conv.get(cid).copied().unwrap_or(0);
        let active_workers = active_workers_by_coord.get(cid).copied().unwrap_or(0);
        let failed_workers = failed_workers_by_coord.get(cid).copied().unwrap_or(0);
        let open_questions = open_question_ids_by_conv
            .get(cid)
            .map(HashSet::len)
            .unwrap_or(0);
        let (integration_ahead, checkout_has_local_edits) = git_status_by_project
            .get(project_path)
            .copied()
            .unwrap_or((0, false));
        let has_merge_failed = merge_failed_by_coord.contains(cid);
        let metrics = board_metrics_by_conv.get(cid);
        let dirty_checkout = checkout_has_local_edits
            || has_merge_failed
            || metrics.is_some_and(|m| m.dirty_checkout_blocker);
        let is_running = active_conv_ids.contains(cid);
        let has_blocking_gate = blocking_gate_convs.contains(cid);
        let has_stalled_fault = watchdog_faults.stalled_convs.contains(cid)
            || watchdog_faults.stalled_projects.contains(project_path);
        let has_goal_gap_signal = watchdog_faults.goal_gap_convs.contains(cid)
            || watchdog_faults.goal_gap_projects.contains(project_path);
        let board_owner_decision = metrics.map_or(0, |m| m.owner_decision);
        let board_owner_action = metrics.map_or(0, |m| m.owner_action);
        let board_external_resource = metrics.map_or(0, |m| m.external_resource);
        let board_ready = metrics.map_or(0, |m| m.ready_to_dispatch);
        let board_orphaned = metrics.map_or(0, |m| m.orphaned_dispatch);
        let board_dangling = metrics.map_or(0, |m| m.dangling_decision);
        let board_dirty_blocker = metrics.is_some_and(|m| m.dirty_checkout_blocker);

        let (phase, phase_reason) = if has_blocking_gate {
            (
                "waiting_human_gate",
                "Waiting for explicit owner approval or blocking human input".to_owned(),
            )
        } else if queue_depth > 0 && (is_running || nonhuman_queue_count > 0) {
            (
                "queue_jammed",
                format!("{queue_depth} queued item(s) stacked behind active or pending work"),
            )
        } else if is_running {
            ("running", "Active lead turn executing".to_owned())
        } else if has_merge_failed
            || (integration_ahead > 0 && checkout_has_local_edits)
            || board_dirty_blocker
        {
            (
                "blocked_dirty_checkout",
                "Integration landing blocked by overlapping local checkout edits".to_owned(),
            )
        } else if open_questions > 0 || board_owner_decision > 0 {
            let count = open_questions.max(board_owner_decision);
            (
                "blocked_owner_decision",
                format!("Waiting on {count} open owner decision(s)"),
            )
        } else if board_owner_action > 0 || board_external_resource > 0 {
            let count = board_owner_action + board_external_resource;
            (
                "blocked_external",
                format!("Blocked on {count} external resource or owner action item(s)"),
            )
        } else if has_stalled_fault {
            (
                "stalled_fault",
                "Open watchdog stall or fault signal requires intervention".to_owned(),
            )
        } else if board_ready > 0 || board_orphaned > 0 || board_dangling > 0 || has_goal_gap_signal
        {
            let count = board_ready + board_orphaned + board_dangling;
            (
                "goal_gap_ready",
                if count > 0 {
                    format!("{count} revivable or ready board task(s) waiting to dispatch")
                } else {
                    "Goal gap ready for coordinator dispatch".to_owned()
                },
            )
        } else {
            ("idle_clean", "No pending blockers or backlog".to_owned())
        };

        let mut available_actions: Vec<&'static str> = Vec::new();
        if pending_queue_count > 0 {
            available_actions.push("clear_pending_queue");
        }
        if matches!(
            phase,
            "goal_gap_ready" | "stalled_fault" | "blocked_external" | "blocked_dirty_checkout"
        ) || (!is_running && (queue_depth > 0 || inbox_unread > 0 || failed_workers > 0))
        {
            available_actions.push("revive_lead");
        }
        if role == "project_coordinator" && integration_ahead > 0 {
            available_actions.push("sync_integration_branch");
        }

        ops_leads.push(json!({
            "conversationId": cid,
            "role": role,
            "title": title,
            "projectPath": project_path,
            "phase": phase,
            "phaseReason": phase_reason,
            "queueDepth": queue_depth,
            "inboxUnreadCount": inbox_unread,
            "queueBreakdown": queue_breakdown,
            "activeWorkers": active_workers,
            "failedWorkers": failed_workers,
            "openQuestions": open_questions,
            "dirtyCheckout": dirty_checkout,
            "integrationAhead": integration_ahead,
            "availableActions": available_actions,
        }));
    }
    ops_leads.sort_by(|a, b| {
        let rank = |v: &Value| match v.get("role").and_then(Value::as_str).unwrap_or("") {
            "global_router" => 0u8,
            "watchdog" => 1,
            _ => 2,
        };
        rank(a).cmp(&rank(b)).then_with(|| {
            let pa = a.get("projectPath").and_then(Value::as_str).unwrap_or("");
            let pb = b.get("projectPath").and_then(Value::as_str).unwrap_or("");
            pa.cmp(pb)
        })
    });

    let mut backlog_conv_ids: BTreeSet<String> = BTreeSet::new();
    for (cid, rows) in queues_by_conv {
        if rows
            .iter()
            .any(|r| r.get("kind").and_then(Value::as_str) != Some("autopilot"))
        {
            backlog_conv_ids.insert(cid.clone());
        }
    }
    for (cid, &unread) in &inbox_unread_by_conv {
        if unread > 0 {
            backlog_conv_ids.insert(cid.clone());
        }
    }
    let mut queue_backlogs: Vec<Value> = Vec::new();
    for cid in backlog_conv_ids {
        let rows = queues_by_conv.get(&cid).map(Vec::as_slice).unwrap_or(&[]);
        let (queue_depth, _, _, breakdown) = compute_queue_breakdown(rows);
        let inbox_unread = inbox_unread_by_conv.get(&cid).copied().unwrap_or(0);
        if queue_depth == 0 && inbox_unread == 0 {
            continue;
        }
        let role = match binding_by_conv.get(&cid).map(|(k, _, _)| *k) {
            Some("router") => "global_router",
            Some("watchdog") => "watchdog",
            Some(_) => "project_coordinator",
            None => "chat",
        };
        let title = conv_titles
            .get(&cid)
            .cloned()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                binding_by_conv
                    .get(&cid)
                    .map(|(k, p, _)| scope_label_for_binding(k, p, None))
            })
            .unwrap_or_else(|| cid.clone());
        let head_status =
            compute_queue_head_status(&cid, rows, &active_conv_ids, &blocking_gate_convs, now_ms);
        queue_backlogs.push(json!({
            "conversationId": cid,
            "title": title,
            "role": role,
            "queueDepth": queue_depth,
            "inboxUnreadCount": inbox_unread,
            "headStatus": head_status,
            "breakdown": breakdown,
        }));
    }
    queue_backlogs.sort_by(|a, b| {
        let ta = a.get("queueDepth").and_then(is_strict_int).unwrap_or(0)
            + a.get("inboxUnreadCount")
                .and_then(is_strict_int)
                .unwrap_or(0);
        let tb = b.get("queueDepth").and_then(is_strict_int).unwrap_or(0)
            + b.get("inboxUnreadCount")
                .and_then(is_strict_int)
                .unwrap_or(0);
        tb.cmp(&ta).then_with(|| {
            let ca = a
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cb = b
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("");
            ca.cmp(cb)
        })
    });

    let payload = json!({
        "generatedAt": now_ms,
        "items": items,
        "counts": {
            "blockingGate": blocking_gate,
            "decision": decision,
            "ownerAction": owner_action,
            "exception": exception,
            "deliverable": deliverable,
            "actionRequired": action_required,
            "updates": updates,
            "total": total,
        },
        "operations": {
            "leads": ops_leads,
            "workerFailures": worker_failures,
            "queueBacklogs": queue_backlogs,
        },
    });
    v4_conditional_read_response(method, headers, &payload, request_id)
}
