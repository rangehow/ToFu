//! Owner decisions, lead listing, project repair, standing delegation, and server restart.

use super::*;

pub(in crate::engine::tools) fn tool_request_user_decision(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let blocking = args
        .get("blocking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // ProjectCoordinatorL1 may open non-blocking owner decisions (`blocking: false`)
    // that relay once to Global Router and dedup via `topicKey`; blocking gates
    // remain refused on L1 (and all human gates remain refused on L2 / Watchdog).
    if let Some(reason) = human_gate_refusal(cc.role) {
        if !(cc.role == SessionRole::ProjectCoordinatorL1 && !blocking) {
            return ToolRun::RefusedBeforeEntry {
                reason: reason.to_owned(),
            };
        }
    }
    let Some(question) = args
        .get("question")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: request_user_decision requires `question`".into(),
            is_error: true,
        };
    };
    let now_ms = now_unix_ms();
    let project_path = effective_project_path(cc, args);
    let normalized_q: String = question
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let topic_key = args
        .get("topic_key")
        .or_else(|| args.get("topicKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "topic:{}",
                &sha256_hex(format!("{project_path}:{normalized_q}").as_bytes())[..16]
            )
        });

    // Dedup against an already-open proactive question for this Coordinator with
    // the same `topicKey` so retries or repeated probes never leak open questions
    // or double-wake Global Router.
    let coord_prefix = format!(
        "{}:{}:",
        cc.storage.owner_user_id, cc.storage.conversation_id
    );
    if let Ok(existing_rows) = record_list_all(
        cc.storage.client,
        cc.storage.owner_user_id,
        QUESTIONS_NAMESPACE,
        Some(&coord_prefix),
    ) {
        for row in existing_rows {
            let val = &row["value"];
            if !val.is_object() {
                continue;
            }
            let is_open = val.get("status").and_then(Value::as_str) == Some("open")
                && !json_truthy(val.get("answeredAt"))
                && !json_truthy(val.get("withdrawnAt"));
            if is_open && val.get("topicKey").and_then(Value::as_str) == Some(topic_key.as_str()) {
                let existing_id = val["guidanceId"].as_str().unwrap_or("");
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "deduped": true,
                        "topic_key": topic_key,
                        "question_id": existing_id,
                        "guidance_id": existing_id,
                        "relayed_to_router": false,
                        "decision": val,
                    })
                    .to_string(),
                    is_error: false,
                };
            }
        }
    }

    let seed = format!(
        "{}:{}:{}:{}",
        cc.storage.owner_user_id, cc.storage.conversation_id, cc.storage.call_id, now_ms
    );
    let guidance_id = format!("hg_{}", &sha256_hex(seed.as_bytes())[..12]);
    let options = args.get("options").cloned().unwrap_or_else(|| json!([]));
    let recommendation = args.get("recommendation").cloned().unwrap_or(Value::Null);
    let default_text = args
        .get("default")
        .or_else(|| args.get("defaultText"))
        .or_else(|| args.get("recommendation"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let turn_id = args
        .get("turn_id")
        .or_else(|| args.get("turnId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(cc.storage.turn_id);
    let storage_key = format!(
        "{}:{}:{}",
        cc.storage.owner_user_id, cc.storage.conversation_id, guidance_id
    );
    let rec = json!({
        "owner": cc.storage.owner_user_id,
        "guidanceId": guidance_id,
        "topicKey": topic_key,
        "coordinatorId": cc.storage.conversation_id,
        "projectPath": project_path,
        "turnId": turn_id,
        "question": question,
        "defaultText": default_text,
        "recommendation": recommendation,
        "options": options,
        "blocking": blocking,
        "status": "open",
        "createdAt": now_iso(),
        "createdAtMs": now_ms,
    });
    if let Err(err) = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        QUESTIONS_NAMESPACE,
        &storage_key,
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("user-decision:{guidance_id}")),
    ) {
        return ToolRun::Finished {
            output: format!("Error storing user decision request: {err}"),
            is_error: true,
        };
    }

    // Resolve Global Router first so we can unify watch + relay delivery and
    // NEVER double-wake the Global Router when it already watches this Coordinator
    // for `WaitingForUser`.
    let router_target: Option<(String, String)> = if cc.role != SessionRole::GlobalRouterL0 {
        cc.data_root.and_then(|root| {
            let home = router_home_path(root, cc.storage.owner_user_id);
            let binding = record_get(
                cc.storage.client,
                cc.storage.owner_user_id,
                COORDINATION_BINDING_NAMESPACE,
                &binding_key(cc.storage.owner_user_id, &home),
            )
            .ok()?;
            let rcid = binding["value"]["conversationId"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != cc.storage.conversation_id)?;
            Some((home, rcid.to_owned()))
        })
    } else {
        None
    };
    let router_already_watched = router_target.as_ref().is_some_and(|(_, rcid)| {
        subscriber_watches_waiting_for_user(
            cc.storage.client,
            cc.storage.owner_user_id,
            rcid,
            cc.storage.conversation_id,
        )
    });

    // Wake any event-driven conversation_watch subscribers immediately.
    let watch_woken =
        crate::engine::tools::conversation_supervision::dispatch_conversation_watch_transition(
            cc.storage.client,
            cc.storage.owner_user_id,
            cc.storage.conversation_id,
            tofu_contracts::conversation_supervision::WatchEvent::WaitingForUser,
            (!turn_id.is_empty()).then_some(turn_id),
            Some(&guidance_id),
            json!({
                "guidance_id": guidance_id,
                "topic_key": topic_key,
                "source": "decision_question",
                "tool_name": "request_user_decision",
                "question": question,
                "options": options,
                "recommendation": recommendation,
                "blocking": blocking,
            }),
            cc.data_root,
        );

    // Relay notice to Global Router ONLY when it did not already receive the
    // unified `WaitingForUser` watch notification (eliminating double-wake).
    let mut relayed = router_already_watched && watch_woken > 0;
    let mut relay_channel = if relayed {
        "conversation_watch"
    } else {
        "none"
    };
    if !relayed {
        if let Some((home, router_conv_id)) = router_target {
            let active_accounts: Vec<(String, Value)> =
                tofu_channels_router::channels::registry::active_channels()
                    .into_iter()
                    .filter(|spec| spec.command_chat)
                    .filter_map(|spec| {
                        let row = record_get(
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            "channels.v1",
                            &format!("u{}/account/{}", cc.storage.owner_user_id, spec.channel),
                        )
                        .ok()?;
                        let acc = row.get("value").filter(|v| v.is_object())?.clone();
                        Some((spec.channel.to_owned(), acc))
                    })
                    .collect();
            let command_chats =
                tofu_channels_router::channels::policy::select_healthy_command_chats(
                    &active_accounts,
                );
            let command_chat = command_chats.first().map(|target| target.thread.clone());
            let notice = tofu_channels_router::router::relay_forwarding::render_question_notice(
                &rec,
                command_chat.as_deref(),
                false,
            );
            let router_model = resolve_conversation_model(
                cc.storage.client,
                cc.storage.owner_user_id,
                &router_conv_id,
                None,
                cc.data_root,
            )
            .unwrap_or_else(|| "default".to_owned());
            let router_doc = read_conversation_doc(
                cc.storage.client,
                cc.storage.owner_user_id,
                &router_conv_id,
                false,
            )
            .ok();
            let cfg = build_wake_execution_config(
                cc.storage.client,
                cc.storage.owner_user_id,
                &router_model,
                "global_router_l0",
                &home,
                router_doc.as_ref(),
                cc.data_root,
            );
            let cmd = cc.storage.cmd_id(&format!("relay-question:{guidance_id}"));
            let now_ms = now_unix_ms() as i64;
            let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
                owner_user_id: cc.storage.owner_user_id as i64,
                target_conv_id: router_conv_id.clone(),
                semantic_key: format!("question_relay:{guidance_id}"),
                kind: tofu_contracts::lead_inbox::LeadInboxKind::QuestionRelay,
                priority: tofu_contracts::lead_inbox::LeadInboxKind::QuestionRelay
                    .default_priority(),
                source_conv_id: Some(cc.storage.conversation_id.to_owned()),
                subject_id: guidance_id.clone(),
                title: format!("Decision needed ({guidance_id})"),
                summary: notice.clone(),
                payload: json!({
                    "guidanceId": guidance_id,
                    "topicKey": topic_key,
                    "coordinatorId": cc.storage.conversation_id,
                    "projectPath": project_path,
                    "question": question,
                    "blocking": blocking,
                }),
                coalesced_count: 1,
                first_seen_ms: now_ms,
                last_seen_ms: now_ms,
                state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
                consumed_by_turn_id: None,
                consumed_at_ms: None,
            };
            if let Ok(res) = crate::engine::tools::lead_inbox::deliver_or_coalesce_lead_wake(
                cc.storage.client,
                cc.storage.owner_user_id,
                &router_conv_id,
                inbox_item,
                &format!(
                    "Decision needed from {}: {question}",
                    cc.storage.conversation_id
                ),
                &notice,
                cfg,
                &cmd,
            ) {
                relayed = true;
                relay_channel = if res.get("coalesced").and_then(Value::as_bool) == Some(true) {
                    "lead_inbox"
                } else {
                    "direct_relay"
                };
            }
        }
    }

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "deduped": false,
            "topic_key": topic_key,
            "question_id": guidance_id,
            "guidance_id": guidance_id,
            "relayed_to_router": relayed,
            "relay_channel": relay_channel,
            "decision": rec,
        })
        .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_list_project_leads(cc: &CoordinationContext<'_>) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let rows = match record_list_all(
        cc.storage.client,
        cc.storage.owner_user_id,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{}:", cc.storage.owner_user_id)),
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error listing project leads: {err}"),
                is_error: true,
            };
        }
    };
    let router_home = cc
        .data_root
        .map(|r| router_home_path(r, cc.storage.owner_user_id));
    let watchdog_home = cc
        .data_root
        .map(|r| watchdog_home_path(r, cc.storage.owner_user_id));
    let mut leads = Vec::new();
    for row in rows {
        let val = &row["value"];
        let proj = val["projectPath"].as_str().unwrap_or("");
        let conv_id = val["conversationId"].as_str().unwrap_or("");
        if proj.is_empty() || conv_id.is_empty() {
            continue;
        }
        let kind = if router_home.as_deref() == Some(proj) {
            "global_router"
        } else if watchdog_home.as_deref() == Some(proj) {
            "watchdog"
        } else {
            "project_coordinator"
        };
        let mut entry = json!({
            "project_path": proj,
            "conversation_id": conv_id,
            "kind": kind,
            "status": val.get("lifecycleState").and_then(Value::as_str).unwrap_or("active"),
            "version": row.get("version"),
        });
        if kind == "project_coordinator" {
            if let Some(summary_text) = summarize_project_directory(Path::new(proj)) {
                entry["summary"] = json!(summary_text);
            }
        }
        leads.push(entry);
    }
    ToolRun::Finished {
        output: json!({"count": leads.len(), "leads": leads}).to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_repair_project(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let project_path = effective_project_path(cc, args);
    let prune = args
        .get("prune_worktrees")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut actions = Vec::new();
    let dir = Path::new(&project_path);
    if prune && dir.is_dir() && is_git_repo(dir) {
        match git_output(dir, &["worktree", "prune"]) {
            Ok(_) => actions.push("git worktree prune: ok".to_owned()),
            Err(err) => actions.push(format!("git worktree prune failed: {err}")),
        }
    }

    // Validate and repair `project.coordination.binding.v1` entry.
    let key = binding_key(cc.storage.owner_user_id, &project_path);
    let binding_row = record_get(
        cc.storage.client,
        cc.storage.owner_user_id,
        COORDINATION_BINDING_NAMESPACE,
        &key,
    )
    .ok();
    let existing_val = binding_row
        .as_ref()
        .and_then(|r| r.get("value"))
        .filter(|v| v.is_object())
        .cloned();
    let existing_ver = binding_row
        .as_ref()
        .and_then(|r| r.get("version"))
        .and_then(Value::as_u64);
    let existing_conv_id = existing_val
        .as_ref()
        .and_then(|v| v.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let conv_exists = !existing_conv_id.is_empty()
        && read_conversation_doc(
            cc.storage.client,
            cc.storage.owner_user_id,
            existing_conv_id,
            false,
        )
        .is_ok_and(|d| !d.is_null());

    let mut binding_repaired = false;
    let mut repaired_conv_id = existing_conv_id.to_owned();
    if dir.is_dir() && (existing_val.is_none() || !conv_exists) {
        let now_ms = now_unix_ms();
        let new_conv_id = if !existing_conv_id.is_empty() {
            existing_conv_id.to_owned()
        } else {
            short_id(
                "proj",
                &format!(
                    "repair:{}:{}:{now_ms}",
                    cc.storage.owner_user_id, project_path
                ),
            )
        };
        let title = dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| format!("Project: {n}"))
            .unwrap_or_else(|| "Project Coordinator".to_owned());
        let create_p = json!({
            "conv_id": new_conv_id,
            "user_id": cc.storage.owner_user_id,
            "title": title,
            "created_at": now_ms,
            "updated_at": now_ms,
            "settings": {
                "projectPath": project_path,
                "sessionRole": "project_coordinator_l1",
            },
        });
        let create_ok = conv_exists
            || cc
                .storage
                .client
                .command(
                    "conversation.create",
                    create_p.as_object(),
                    Some(&cc.storage.cmd_id(&format!("repair-conv:{new_conv_id}"))),
                    None,
                )
                .is_ok();
        if create_ok {
            let mut next_binding = existing_val.unwrap_or_else(|| json!({}));
            next_binding["owner"] = json!(cc.storage.owner_user_id);
            next_binding["projectPath"] = json!(project_path);
            next_binding["conversationId"] = json!(new_conv_id);
            if next_binding
                .get("lifecycleState")
                .and_then(Value::as_str)
                .is_none()
            {
                next_binding["lifecycleState"] = json!("active");
            }
            next_binding["updatedAt"] = json!(now_iso());
            match record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                COORDINATION_BINDING_NAMESPACE,
                &key,
                next_binding,
                existing_ver,
                &cc.storage.cmd_id(&format!("repair-binding:{new_conv_id}")),
            ) {
                Ok(_) => {
                    binding_repaired = true;
                    repaired_conv_id = new_conv_id.clone();
                    actions.push(format!(
                        "repaired project.coordination.binding.v1 -> conversationId={new_conv_id}"
                    ));
                }
                Err(err) => {
                    actions.push(format!("failed to repair coordination binding: {err}"));
                }
            }
        } else {
            actions.push(format!(
                "failed to provision missing coordinator conversation {new_conv_id}"
            ));
        }
    }

    // Detect and repair orphaned/stale running worker assignments for this project.
    let mut repaired_assignments = Vec::new();
    if let (Ok(assignments), Ok(active_jobs)) = (
        list_owned_assignments(cc.storage.client, cc.storage.owner_user_id),
        list_active_conversation_jobs(cc.storage.client, cc.storage.owner_user_id, None),
    ) {
        let active_convs: std::collections::HashSet<&str> =
            active_jobs.iter().filter_map(job_conversation_id).collect();
        for (asgn_key, mut doc, ver) in assignments {
            let p = normalize_project_path(doc["project_path"].as_str().unwrap_or(""));
            if p != project_path {
                continue;
            }
            let status = doc["status"].as_str().unwrap_or("");
            if !matches!(status, "running" | "pending" | "queued") {
                continue;
            }
            let worker_conv = doc["worker_conversation_id"].as_str().unwrap_or("");
            if !worker_conv.is_empty() && active_convs.contains(worker_conv) {
                continue;
            }
            let aid = doc["assignment_id"]
                .as_str()
                .unwrap_or(&asgn_key)
                .to_owned();
            doc["status"] = json!("interrupted");
            doc["interrupted_reason"] = json!("orphaned_assignment_repaired");
            doc["updated_at"] = json!(now_iso());
            if record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &asgn_key,
                doc,
                ver,
                &cc.storage.cmd_id(&format!("repair-asgn:{aid}")),
            )
            .is_ok()
            {
                repaired_assignments.push(aid.clone());
                actions.push(format!(
                    "marked orphaned running assignment {aid} interrupted"
                ));
            }
        }
    }

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "project_path": project_path,
            "directory_exists": dir.is_dir(),
            "is_git_repo": dir.is_dir() && is_git_repo(dir),
            "binding_present": binding_repaired || (!repaired_conv_id.is_empty() && conv_exists),
            "binding_repaired": binding_repaired,
            "coordinator_conversation_id": repaired_conv_id,
            "repaired_assignments": repaired_assignments,
            "actions": actions,
        })
        .to_string(),
        is_error: false,
    }
}

/// Verify that the owner's standing delegation to leads (`docs/ROUTER.md` R9,
/// R11, R12) authorizes `required_scope` for the current caller in
/// `lifecycle_approvals.json`. Fails closed when `data_root` is missing, when
/// `lifecycle_approvals.json` is absent or malformed, when `delegations`, the
/// owner's entry, or `scopes` is missing, when `state != "granted"`, when
/// `required_scope` is absent from `scopes`, or when a bound Global Router
/// `grantee` mismatches.
pub(in crate::engine::tools) fn check_owner_standing_delegation(
    cc: &CoordinationContext<'_>,
    required_scope: &str,
) -> Result<(), String> {
    let Some(root) = cc.data_root else {
        return Err(
            "Owner delegation store (data_root) is unavailable; refusing delegated action"
                .to_owned(),
        );
    };
    let owner = cc.storage.owner_user_id;
    let path = root.join("lifecycle_approvals.json");
    let text = std::fs::read_to_string(&path).map_err(|err| {
        format!(
            "Owner standing delegation store {} is missing or unreadable: {err}",
            path.display()
        )
    })?;
    let doc: Value = serde_json::from_str(&text)
        .map_err(|err| format!("Malformed lifecycle_approvals.json: {err}"))?;
    let owner_key = owner.to_string();
    let Some(delegations_obj) = doc.get("delegations").and_then(Value::as_object) else {
        return Err(
            "Owner standing delegation is missing a `delegations` object in lifecycle_approvals.json"
                .to_owned(),
        );
    };
    let Some(raw_rec) = delegations_obj.get(&owner_key) else {
        return Err(format!(
            "Owner standing lead delegation is not granted for owner {owner} in lifecycle_approvals.json"
        ));
    };
    let Some(rec) = raw_rec.as_object() else {
        return Err(format!(
            "Malformed lifecycle_approvals.json: delegation for owner {owner} must be an object"
        ));
    };
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if state != "granted" {
        return Err(format!(
            "Owner standing lead delegation is not active (state={state:?}) in lifecycle_approvals.json"
        ));
    }
    let Some(scopes) = rec.get("scopes").and_then(Value::as_array) else {
        return Err(format!(
            "Owner standing delegation for owner {owner} is missing required `scopes` array in lifecycle_approvals.json"
        ));
    };
    if !scopes.iter().any(|s| s.as_str() == Some(required_scope)) {
        return Err(format!(
            "Owner standing delegation does not grant required scope `{required_scope}`"
        ));
    }
    if cc.role == SessionRole::GlobalRouterL0 {
        if let Some(grantee) = rec.get("grantee").and_then(Value::as_object) {
            if let Some(grantee_conv) = grantee
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if grantee_conv != cc.storage.conversation_id {
                    return Err(format!(
                        "Owner standing delegation grantee `{grantee_conv}` does not match caller conversation `{}`",
                        cc.storage.conversation_id
                    ));
                }
            }
            if let Some(expected_rev) = grantee.get("bindingRevision").and_then(Value::as_u64) {
                let home = router_home_path(root, owner);
                let live_rev = record_get(
                    cc.storage.client,
                    owner,
                    COORDINATION_BINDING_NAMESPACE,
                    &binding_key(owner, &home),
                )
                .ok()
                .and_then(|row| row.get("version").and_then(Value::as_u64));
                if live_rev != Some(expected_rev) {
                    return Err(format!(
                        "Owner standing delegation bindingRevision {expected_rev} does not match current router binding revision {live_rev:?}"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn approval_record_owner_user_id(obj: &Map<String, Value>) -> Option<u64> {
    let parse_uid = |v: &Value| -> Option<u64> {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
    };
    for key in ["owner_user_id", "ownerUserId", "owner", "user_id"] {
        if let Some(uid) = obj.get(key).and_then(parse_uid) {
            return Some(uid);
        }
    }
    if let Some(via) = obj.get("decided_via").and_then(Value::as_object) {
        for key in ["owner_user_id", "ownerUserId", "owner", "user_id"] {
            if let Some(uid) = via.get(key).and_then(parse_uid) {
                return Some(uid);
            }
        }
        if let Some(subj) = via.get("subject").and_then(Value::as_str) {
            if let Some(raw) = subj.trim().strip_prefix("user:") {
                if let Ok(uid) = raw.parse::<u64>() {
                    return Some(uid);
                }
            }
        }
    }
    None
}

/// Verify that an explicit, unexpired, owner-matched lifecycle approval record
/// exists in `lifecycle_approvals.json` before a live server restart
/// (`docs/ROUTER.md` R9).
pub(in crate::engine::tools) fn verify_restart_lifecycle_approval(
    data_root: &Path,
    owner_user_id: u64,
    approval_id: Option<&str>,
) -> Result<String, String> {
    if owner_user_id == 0 {
        return Err("Live server restart requires a valid owner_user_id".to_owned());
    }
    let path = data_root.join("lifecycle_approvals.json");
    let text = std::fs::read_to_string(&path).map_err(|err| {
        format!(
            "Live server restart requires an owner lifecycle approval in {}: {err}",
            path.display()
        )
    })?;
    let doc: Value = serde_json::from_str(&text)
        .map_err(|err| format!("Malformed lifecycle_approvals.json: {err}"))?;
    let records = doc
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            "Live server restart requires an owner lifecycle approval record".to_owned()
        })?;
    let now_sec = (now_unix_ms() as f64) / 1000.0;
    for rec in records {
        let Some(obj) = rec.as_object() else {
            continue;
        };
        if obj.get("status").and_then(Value::as_str) != Some("approved") {
            continue;
        }
        let action = obj.get("action").and_then(Value::as_str).unwrap_or("");
        if !matches!(action, "restart" | "server_restart" | "reload") {
            continue;
        }
        if approval_record_owner_user_id(obj) != Some(owner_user_id) {
            continue;
        }
        let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
        if let Some(wanted) = approval_id.filter(|s| !s.trim().is_empty()) {
            if id != wanted.trim() {
                continue;
            }
        }
        if let Some(expires_at) = obj.get("expires_at").and_then(Value::as_f64) {
            if expires_at.is_finite() && expires_at <= now_sec {
                continue;
            }
        }
        return Ok(id.to_owned());
    }
    Err(format!(
        "Live server restart requires an unexpired owner-approved lifecycle approval record for owner {owner_user_id} (docs/ROUTER.md R9)"
    ))
}

pub(in crate::engine::tools) fn resolve_restart_project_path(
    cc: &CoordinationContext<'_>,
) -> String {
    let sep = if cfg!(windows) { ';' } else { ':' };
    if let Ok(raw) = std::env::var("TOFU_SUPERVISOR_PROJECTS") {
        if let Some(first) = raw.split(sep).map(str::trim).find(|part| !part.is_empty()) {
            return std::fs::canonicalize(first)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| first.to_owned());
        }
    }
    if let Some(parent) = cc
        .data_root
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return std::fs::canonicalize(parent)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| parent.to_string_lossy().into_owned());
    }
    std::fs::canonicalize(cc.workspace)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| cc.workspace.to_string_lossy().into_owned())
}

/// Record an audited owner-delegated lead action in `router.audit.v1` and
/// append to `lifecycle_approvals.delegated-history.jsonl`.
pub(in crate::engine::tools) fn append_owner_delegation_audit(
    cc: &CoordinationContext<'_>,
    action: &str,
    target: &str,
    reason: &str,
    outcome: &str,
    details: Value,
) {
    let now_ms = now_unix_ms();
    let audit_id = format!("{action}-{now_ms}");
    let record = json!({
        "id": audit_id,
        "owner": cc.storage.owner_user_id,
        "action": action,
        "target": target,
        "conversationId": cc.storage.conversation_id,
        "role": cc.role.as_str(),
        "reason": reason,
        "outcome": outcome,
        "details": details,
        "at": now_iso(),
        "atMs": now_ms,
    });
    let key = format!(
        "{}:{action}:{now_ms}:{}",
        cc.storage.owner_user_id, cc.storage.call_id
    );
    if let Err(err) = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        ROUTER_AUDIT_NAMESPACE,
        &key,
        record.clone(),
        None,
        &cc.storage.cmd_id(&format!("audit-{action}:{now_ms}")),
    ) {
        eprintln!(
            "tofu-engine serve: delegated action audit persistence failed action={action} target={target} outcome={outcome}: {err}"
        );
    }
    if let Some(root) = cc.data_root {
        let history_path = root.join("lifecycle_approvals.delegated-history.jsonl");
        let written = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&history_path)?;
            writeln!(file, "{record}")?;
            file.flush()
        })();
        if let Err(error) = written {
            eprintln!(
                "tofu-engine serve: delegated history append failed path={} action={action}: {error}",
                history_path.display()
            );
        }
    }
}

pub(in crate::engine::tools) fn append_restart_audit_record(
    cc: &CoordinationContext<'_>,
    reason: &str,
    interrupt: bool,
    active_others: &[String],
    outcome: &str,
) {
    append_owner_delegation_audit(
        cc,
        "restart",
        "server",
        reason,
        outcome,
        json!({
            "interrupt": interrupt,
            "activeOtherConversations": active_others,
        }),
    );
}

pub(in crate::engine::tools) fn tool_restart_server(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role != SessionRole::GlobalRouterL0 {
        return ToolRun::RefusedBeforeEntry {
            reason: "restart_server requires GlobalRouterL0".into(),
        };
    }
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("global_router_restart");
    let interrupt = args
        .get("interrupt")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Enforce owner delegation grant (revoked/missing-scope/mismatched delegation refuses restart).
    if let Err(detail) = check_owner_standing_delegation(cc, "restart") {
        append_restart_audit_record(cc, reason, interrupt, &[], "refused_delegation_revoked");
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "restart_delegation_revoked",
                "detail": detail,
            })
            .to_string(),
            is_error: true,
        };
    }

    // Enforce R9 lifecycle approval gate: a live server restart still requires
    // an explicit, unexpired owner lifecycle approval record.
    let approval_id = args
        .get("approval_id")
        .or_else(|| args.get("approvalId"))
        .and_then(Value::as_str);
    let Some(data_root) = cc.data_root else {
        append_restart_audit_record(cc, reason, interrupt, &[], "refused_approval_required");
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "restart_approval_required",
                "detail": "Owner delegation store (data_root) is unavailable for restart approval check.",
            })
            .to_string(),
            is_error: true,
        };
    };
    let verified_approval_id =
        match verify_restart_lifecycle_approval(data_root, cc.storage.owner_user_id, approval_id) {
            Ok(id) => id,
            Err(detail) => {
                append_restart_audit_record(
                    cc,
                    reason,
                    interrupt,
                    &[],
                    "refused_approval_required",
                );
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "restart_approval_required",
                        "detail": detail,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
        };

    // Enforce active-other-conversations check unless `interrupt: true`.
    let active_jobs =
        match list_active_conversation_jobs(cc.storage.client, cc.storage.owner_user_id, None) {
            Ok(jobs) => jobs,
            Err(err) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "active_jobs_check_failed",
                        "detail": err,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
        };
    let mut active_others: Vec<String> = active_jobs
        .iter()
        .filter_map(job_conversation_id)
        .filter(|cid| *cid != cc.storage.conversation_id)
        .map(str::to_owned)
        .collect();
    active_others.sort();
    active_others.dedup();
    if !active_others.is_empty() && !interrupt {
        append_restart_audit_record(
            cc,
            reason,
            interrupt,
            &active_others,
            "refused_active_conversations",
        );
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "active_conversations_running",
                "active_conversations": active_others,
                "detail": "Other conversations are currently running; wait for them to finish or pass interrupt=true if the owner explicitly asked to interrupt active work.",
            })
            .to_string(),
            is_error: true,
        };
    }

    let port = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok());
    let Some(port) = port else {
        append_restart_audit_record(
            cc,
            reason,
            interrupt,
            &active_others,
            "supervisor_unavailable",
        );
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "supervisor_unavailable",
                "detail": "TOFU_SUPERVISOR_PORT is not configured in this process.",
            })
            .to_string(),
            is_error: true,
        };
    };
    use std::io::Write;
    use std::net::{SocketAddr, TcpStream};
    let project_path = resolve_restart_project_path(cc);
    let body = json!({
        "projectPath": project_path,
        "source": "global_router_tool",
        "reason": reason,
        "interrupt": interrupt,
        "conversationId": cc.storage.conversation_id,
        "approvalId": verified_approval_id,
    })
    .to_string();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = std::time::Duration::from_secs(10);
    let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(s) => s,
        Err(err) => {
            append_restart_audit_record(cc, reason, interrupt, &active_others, "connect_error");
            return ToolRun::Finished {
                output: format!("Error contacting supervisor at 127.0.0.1:{port}: {err}"),
                is_error: true,
            };
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "POST /restart HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    if let Err(err) = stream.write_all(req.as_bytes()) {
        append_restart_audit_record(cc, reason, interrupt, &active_others, "write_error");
        return ToolRun::Finished {
            output: format!("Error writing supervisor restart request: {err}"),
            is_error: true,
        };
    }
    let status_line = read_supervisor_restart_status_line(&mut stream);
    let ok = status_line.contains(" 200 ") || status_line.contains(" 202 ");
    append_restart_audit_record(
        cc,
        reason,
        interrupt,
        &active_others,
        if ok {
            "requested"
        } else {
            "supervisor_rejected"
        },
    );
    ToolRun::Finished {
        output: json!({
            "ok": ok,
            "status_line": status_line,
            "reason": reason,
            "interrupt": interrupt,
            "audited": true,
        })
        .to_string(),
        is_error: !ok,
    }
}

pub(in crate::engine::tools) fn read_supervisor_restart_status_line(
    reader: &mut impl std::io::Read,
) -> String {
    use std::io::Read as _;
    let mut buf = Vec::new();
    let _ = reader
        .take(tofu_core_utils::network_auth::sync_http::MAX_HEADER_BYTES as u64)
        .read_to_end(&mut buf);
    String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .unwrap_or("")
        .to_owned()
}

#[cfg(test)]
#[path = "w3a_tests.rs"]
mod w3a_tests;
