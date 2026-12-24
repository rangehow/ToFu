use serde_json::{json, Map, Value};

use crate::engine::tools::coordination_runtime::{
    append_owner_delegation_audit, binding_key, check_owner_standing_delegation, enqueue_live_turn,
    list_active_conversation_jobs, normalize_project_path, read_conversation_doc, record_get,
    resolve_conversation_model, router_home_path, watchdog_home_path, CoordinationContext,
    COORDINATION_BINDING_NAMESPACE,
};
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;

pub(in crate::engine::tools) fn tool_watchdog_notify_router(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(summary) = args
        .get("summary")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: watchdog_notify_router requires `summary`".into(),
            is_error: true,
        };
    };
    let Some(root) = cc.data_root else {
        return ToolRun::Finished {
            output: "Error: data_root unavailable for Global Router lookup".into(),
            is_error: true,
        };
    };
    let home = router_home_path(root, owner);
    let row = match record_get(
        cc.storage.client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &home),
    ) {
        Ok(r) if r["value"]["conversationId"].is_string() => r,
        _ => {
            return ToolRun::Finished {
                output: "Error: Global Router conversation binding not found".into(),
                is_error: true,
            }
        }
    };
    let router_conv = row["value"]["conversationId"].as_str().unwrap_or("");
    let model = resolve_conversation_model(cc.storage.client, owner, router_conv, None, Some(root))
        .unwrap_or_else(|| "default".to_owned());
    let subject = args
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("Watchdog Anomaly Notice");
    let severity = args
        .get("severity")
        .and_then(Value::as_str)
        .unwrap_or("warning");
    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!("global_router_l0"));
    cfg.insert("projectPath".into(), json!(home));
    cfg.insert("workspace".into(), json!(home));
    if let Some(rev) = row.get("version").and_then(Value::as_u64) {
        cfg.insert("coordinatorBindingRevision".into(), json!(rev));
    }
    let text = format!("[Watchdog Notice · severity={severity}]\nSubject: {subject}\n\n{summary}");
    let now_ms = crate::engine::tools::coordination_runtime::now_unix_ms() as i64;
    let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
        owner_user_id: owner as i64,
        target_conv_id: router_conv.to_owned(),
        semantic_key: format!("watchdog_notice:{severity}:{subject}"),
        kind: tofu_contracts::lead_inbox::LeadInboxKind::LeadBlocked,
        priority: tofu_contracts::lead_inbox::LeadInboxKind::LeadBlocked.default_priority(),
        source_conv_id: Some(cc.storage.conversation_id.to_owned()),
        subject_id: subject.to_owned(),
        title: format!("Watchdog ({severity}): {subject}"),
        summary: text.clone(),
        payload: json!({
            "severity": severity,
            "subject": subject,
            "summary": summary,
        }),
        coalesced_count: 1,
        first_seen_ms: now_ms,
        last_seen_ms: now_ms,
        state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
        consumed_by_turn_id: None,
        consumed_at_ms: None,
    };
    match crate::engine::tools::lead_inbox::deliver_or_coalesce_lead_wake(
        cc.storage.client,
        owner,
        router_conv,
        inbox_item,
        &format!("Watchdog ({severity}): {subject}"),
        &text,
        cfg,
        &cc.storage.cmd_id("wd-notify-router"),
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "router_conversation_id": router_conv,
                "delivery": res["delivery"],
                "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                "queue_id": res["queue_id"],
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error notifying Global Router: {err}"),
            is_error: true,
        },
    }
}

pub(in crate::engine::tools) fn tool_watchdog_configure_review(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let tasks = cc
        .storage
        .client
        .query(
            "scheduler.task.list",
            json!({"user_id": owner}).as_object(),
            None,
            None,
        )
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let Some(task) = tasks.into_iter().find(|t| {
        matches!(
            t["system_key"].as_str(),
            Some("router-watchdog-review" | "router_watchdog_review")
        )
    }) else {
        return ToolRun::Finished {
            output: json!({"ok": false, "error": "watchdog_review_task_not_found"}).to_string(),
            is_error: true,
        };
    };
    let Some(task_id) = task["id"].as_str() else {
        return ToolRun::Finished {
            output: "Error: watchdog task missing id".into(),
            is_error: true,
        };
    };
    let mut payload = Map::new();
    payload.insert("task_id".into(), json!(task_id));
    payload.insert("user_id".into(), json!(owner));
    if let Some(s) = args.get("schedule").and_then(Value::as_str) {
        payload.insert("schedule".into(), json!(s));
    }
    if let Some(e) = args.get("enabled").and_then(Value::as_bool) {
        payload.insert("enabled".into(), json!(e));
    }
    match cc.storage.client.command(
        "scheduler.task.update",
        Some(&payload),
        Some(&cc.storage.cmd_id("wd-cfg-review")),
        None,
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({"ok": true, "task_id": task_id, "result": res}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!(
                "Error updating watchdog review schedule: {}",
                err.diagnostic()
            ),
            is_error: true,
        },
    }
}

pub(in crate::engine::tools) fn tool_resume_stalled_continuation(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if !matches!(cc.role, SessionRole::Watchdog | SessionRole::GlobalRouterL0) {
        return ToolRun::RefusedBeforeEntry {
            reason: "resume_stalled_continuation requires Watchdog or GlobalRouterL0".into(),
        };
    }
    let owner = cc.storage.owner_user_id;
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("stalled_lead_resume");
    let conv_id = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let proj = args.get("project_path").and_then(Value::as_str)?;
            record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &binding_key(owner, proj),
            )
            .ok()
            .and_then(|r| r["value"]["conversationId"].as_str().map(str::to_owned))
        });
    let Some(conv_id) = conv_id.filter(|s| !s.is_empty()) else {
        return ToolRun::Finished {
            output: "Error: resume_stalled_continuation requires `conversation_id` or bound `project_path`".into(),
            is_error: true,
        };
    };
    if let Err(detail) = check_owner_standing_delegation(cc, "conversation_control") {
        append_owner_delegation_audit(
            cc,
            "resume_stalled_continuation",
            &conv_id,
            reason,
            "refused_delegation_revoked",
            json!({}),
        );
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "owner_delegation_revoked",
                "conversation_id": conv_id,
                "detail": detail,
            })
            .to_string(),
            is_error: true,
        };
    }
    let active_jobs = match list_active_conversation_jobs(cc.storage.client, owner, Some(&conv_id))
    {
        Ok(jobs) => jobs,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error checking active jobs for conversation {conv_id}: {err}"),
                is_error: true,
            };
        }
    };
    if !active_jobs.is_empty() {
        append_owner_delegation_audit(
            cc,
            "resume_stalled_continuation",
            &conv_id,
            reason,
            "skipped_already_running",
            json!({}),
        );
        return ToolRun::Finished {
            output: json!({"ok": false, "skipped": "already_running", "conversation_id": conv_id})
                .to_string(),
            is_error: false,
        };
    }
    let doc = read_conversation_doc(cc.storage.client, owner, &conv_id, false).ok();
    let stored_proj = doc
        .as_ref()
        .and_then(|d| d.get("settings").or_else(|| d["metadata"].get("settings")))
        .and_then(|s| s.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            args.get("project_path")
                .or_else(|| args.get("projectPath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let proj = if stored_proj.is_empty() {
        String::new()
    } else {
        normalize_project_path(&stored_proj)
    };
    let role = if cc
        .data_root
        .is_some_and(|r| proj == router_home_path(r, owner))
    {
        "global_router_l0"
    } else if cc
        .data_root
        .is_some_and(|r| proj == watchdog_home_path(r, owner))
    {
        "watchdog"
    } else {
        "project_coordinator_l1"
    };
    let model = resolve_conversation_model(cc.storage.client, owner, &conv_id, None, cc.data_root)
        .unwrap_or_else(|| "default".to_owned());
    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!(role));
    let effective_proj = if !stored_proj.is_empty() {
        &stored_proj
    } else {
        &proj
    };
    if !effective_proj.is_empty() {
        cfg.insert("projectPath".into(), json!(effective_proj));
        cfg.insert("workspace".into(), json!(effective_proj));
        if let Ok(row) = record_get(
            cc.storage.client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, effective_proj),
        )
        .or_else(|_| {
            record_get(
                cc.storage.client,
                owner,
                COORDINATION_BINDING_NAMESPACE,
                &binding_key(owner, &proj),
            )
        }) {
            if let Some(rev) = row.get("version").and_then(Value::as_u64) {
                cfg.insert("coordinatorBindingRevision".into(), json!(rev));
            }
        }
    }
    let text = format!(
        "[Watchdog Stalled-Lead Resume]\nReason: {reason}\nInspect active work (`conversations_snapshot(active_only=true)` / `get_project_workers`) and your task board (`update_task_progress`), review any completed Worker results, or fan out all independent ready work in parallel."
    );
    let resume_cmd = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|idem| format!("wd-resume:{conv_id}:{idem}"))
        .unwrap_or_else(|| cc.storage.cmd_id(&format!("wd-resume:{conv_id}")));
    match enqueue_live_turn(
        cc.storage.client,
        owner,
        &conv_id,
        &text,
        "virtual_user",
        cfg,
        None,
        None,
        false,
        true,
        &resume_cmd,
    ) {
        Ok(res) => {
            append_owner_delegation_audit(
                cc,
                "resume_stalled_continuation",
                &conv_id,
                reason,
                "resumed",
                json!({"attemptId": res["attempt"]["attemptId"]}),
            );
            ToolRun::Finished {
                output: json!({"ok": true, "resumed_conversation_id": conv_id, "attempt_id": res["attempt"]["attemptId"]}).to_string(),
                is_error: false,
            }
        }
        Err(err) => {
            append_owner_delegation_audit(
                cc,
                "resume_stalled_continuation",
                &conv_id,
                reason,
                "error",
                json!({"detail": err}),
            );
            ToolRun::Finished {
                output: format!("Error resuming stalled lead {conv_id}: {err}"),
                is_error: true,
            }
        }
    }
}
