//! Due router/scheduler task claiming, execution, and outcome recording.

use super::*;

/// Emit one `scheduler.task` durable lead-audit record for a due task.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_scheduler_task_record(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    task_type: &str,
    occurrence: &str,
    outcome: &str,
    reason_code: &str,
    success: bool,
    reason: &str,
    target_conv: Option<&str>,
    wake_key: Option<&str>,
    record_error: Option<&str>,
    state_digest: Option<&str>,
) {
    let mut fields = Map::new();
    fields.insert("owner".into(), json!(owner));
    fields.insert("task_id".into(), json!(task_id));
    fields.insert("taskType".into(), json!(task_type));
    fields.insert("occurrence".into(), json!(occurrence));
    fields.insert("outcome".into(), json!(outcome));
    fields.insert("reasonCode".into(), json!(reason_code));
    fields.insert("success".into(), json!(success));
    fields.insert("reason".into(), json!(reason));
    fields.insert(
        "targetConv".into(),
        target_conv.map_or(Value::Null, |v| Value::String(v.to_owned())),
    );
    fields.insert(
        "wakeKey".into(),
        wake_key.map_or(Value::Null, |v| Value::String(v.to_owned())),
    );
    if let Some(error) = record_error {
        fields.insert("recordError".into(), json!(error));
    }
    if let Some(digest) = state_digest {
        fields.insert("stateDigest".into(), json!(digest));
    }
    dispatch_events::record(
        &routes.logs_dir(),
        dispatch_events::SCHEDULER_TASK_KIND,
        &fields,
    );
}

/// Sweep due `scheduler.task.*` entries (Router Watchdog, Portfolio Review,
/// built-in maintenance tasks, AND general user-scheduled
/// `command`/`shell`/`agent`/`prompt`/`project_wake` cron and `once:` jobs)
/// via the native storage scheduler (`scheduler.task.claim_due`), recording each
/// execution via `scheduler.task.record_result` and `scheduler.task.update`.
pub async fn sweep_due_router_scheduler_tasks(
    routes: &Arc<NativeRoutes>,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
) -> Result<usize, DispatchError> {
    sweep_due_router_scheduler_tasks_at(
        routes,
        user_id,
        port,
        &local_now().format_iso_no_micros(),
        now_millis(),
    )
    .await
}

pub(crate) async fn sweep_due_router_scheduler_tasks_at(
    routes: &Arc<NativeRoutes>,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
    now_iso: &str,
    now_unix_ms: i64,
) -> Result<usize, DispatchError> {
    sweep_due_router_scheduler_tasks_inner(routes, user_id, port, now_iso, now_unix_ms, None).await
}

pub(super) fn cron_occurrence_already_claimed(
    task: &Value,
    task_type: &str,
    schedule: &str,
    occurrence: &str,
    now_iso: &str,
) -> bool {
    use chrono::{Datelike, Timelike};

    let schedule = schedule.trim();
    if schedule.is_empty()
        || schedule.starts_with("once:")
        || schedule.starts_with("@once:")
        || tofu_scheduler::cron::validate_cron_expression(schedule).is_err()
    {
        return false;
    }
    // Cron occurrences are canonical minute keys ("YYYY-MM-DDTHH:MM").
    if occurrence.len() != 16 {
        return false;
    }
    let Ok(occ_at) = chrono::NaiveDateTime::parse_from_str(occurrence, "%Y-%m-%dT%H:%M") else {
        return false;
    };
    // The occurrence must be the schedule's slot at that minute, not an
    // arbitrary string that merely looks like a minute key.
    if tofu_scheduler::cron::scheduled_occurrence_parts(
        schedule,
        occ_at.year(),
        occ_at.month(),
        occ_at.day(),
        occ_at.hour(),
        occ_at.minute(),
    )
    .ok()
    .as_deref()
        != Some(occurrence)
    {
        return false;
    }
    let Some(now) = tofu_scheduler::proactive::parse_naive_iso(now_iso) else {
        return false;
    };
    let last_claim_field = if task_type == "agent" {
        "last_poll_at"
    } else {
        "last_run"
    };
    let Some(last_claim) = task
        .get(last_claim_field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return false;
    };
    let Some(last_claim_at) = tofu_scheduler::proactive::parse_naive_iso(last_claim) else {
        return false;
    };
    // A manual trigger (`/trigger` on command/shell tasks) records its result
    // through `scheduler.task.record_result`, which also writes `last_run`.
    // That run is not a cron claim; it must not hide a real cron occurrence.
    let manual_run = last_claim_field == "last_run"
        && task
            .get("last_execution_task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|id| {
                id.starts_with("sched-cmd-manual:") || id.starts_with("proactive:manual:")
            })
        && task
            .get("last_execution_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(|at| at.is_empty() || at == last_claim);
    if !manual_run
        && tofu_scheduler::cron::scheduled_occurrence_parts(
            schedule,
            last_claim_at.year(),
            last_claim_at.month(),
            last_claim_at.day(),
            last_claim_at.hour(),
            last_claim_at.minute(),
        )
        .ok()
        .as_deref()
            == Some(occurrence)
    {
        // The stored claim timestamp belongs to this same cron occurrence:
        // it was already claimed/executed/attempted.
        return true;
    }
    // The claim layer refuses any claim within `DUE_CLAIM_INTERVAL_SECONDS`
    // of the stored claim timestamp, even when the minute (occurrence)
    // changed. Mirror that existing contract so a cross-minute tick does not
    // issue an RPC that is guaranteed to be refused.
    now.signed_duration_since(last_claim_at)
        < chrono::Duration::seconds(tofu_scheduler::contract::DUE_CLAIM_INTERVAL_SECONDS)
}

/// Claim due tasks synchronously in this tick, then hand each claimed
/// occurrence to its own task so one slow shell command (up to 300 s), condition
/// probe, or maintenance runner never delays the next owner's DAG sweep or
/// stall reaper. The returned count is the number of occurrences claimed and
/// dispatched in this tick.
pub(super) async fn sweep_due_router_scheduler_tasks_inner(
    routes: &Arc<NativeRoutes>,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
    now_iso: &str,
    now_unix_ms: i64,
    mut spawned: Option<&mut Vec<tokio::task::JoinHandle<bool>>>,
) -> Result<usize, DispatchError> {
    let mut list_payload = Map::new();
    list_payload.insert("user_id".to_owned(), Value::from(user_id));
    let raw = routes.query("scheduler.task.list", list_payload).await?;
    let Some(tasks) = raw.as_array() else {
        return Ok(0);
    };
    let router_home_path = crate::routes::resolve_realpath_lexical(
        &routes.data_dir().join("router").join(user_id.to_string()),
    );
    let _ = tokio::fs::create_dir_all(&router_home_path).await;
    let router_home = router_home_path.to_string_lossy().into_owned();
    let watchdog_home = crate::routes::resolve_realpath_lexical(
        &routes
            .data_dir()
            .join("router")
            .join(user_id.to_string())
            .join(".tofu-watchdog"),
    )
    .to_string_lossy()
    .into_owned();

    let mut eligible: Vec<&Value> = Vec::new();
    let mut due_items: Vec<(&Value, bool, Option<String>)> = Vec::new();
    for task in tasks {
        let enabled = task.get("enabled") == Some(&Value::Bool(true))
            || task.get("enabled").and_then(Value::as_i64) == Some(1);
        if !enabled {
            continue;
        }
        if let Some(expires_at) = task
            .get("expires_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if expires_at <= now_iso {
                continue;
            }
        }
        let max_exec = task
            .get("max_executions")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let exec_count = task
            .get("execution_count")
            .or_else(|| task.get("run_count"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if max_exec > 0 && exec_count >= max_exec {
            continue;
        }
        let system_key = task.get("system_key").and_then(Value::as_str).unwrap_or("");
        let task_type = task
            .get("task_type")
            .and_then(Value::as_str)
            .unwrap_or("agent");
        // Tasks with dedicated native host schedules in `tofu-server` are skipped here
        // so they never double-execute.
        if system_key == "billing-reserve-reclaim" || task_type == "reserve_reclaim" {
            continue;
        }
        // Support `@once:<unix_ms>` used by watchdog rechecks alongside canonical
        // `once:YYYY-MM-DD HH:MM` and 5-field cron evaluated via `tofu-scheduler`.
        // Skip already-claimed or executed `@once:` rows (non-empty `last_run`,
        // `run_count > 0`, or `execution_count > 0`) so they never re-enter
        // `due_items` on subsequent 15s ticks and spam `claim_not_granted`.
        if let Some(schedule) = task.get("schedule").and_then(Value::as_str) {
            if let Some(raw_ms) = schedule.strip_prefix("@once:") {
                if let Ok(due_ms) = raw_ms.trim().parse::<i64>() {
                    let run_count = task.get("run_count").and_then(Value::as_i64).unwrap_or(0);
                    let has_last_run = task
                        .get("last_run")
                        .or_else(|| task.get("last_run_at"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                    if now_unix_ms >= due_ms && run_count == 0 && exec_count == 0 && !has_last_run {
                        due_items.push((task, true, Some(schedule.to_owned())));
                    }
                    continue;
                }
            }
        }
        eligible.push(task);
    }

    let eligible_owned: Vec<Value> = eligible.iter().map(|t| (*t).clone()).collect();
    if let Ok(actions) = tofu_scheduler::manager::evaluate_due_tasks(&eligible_owned, &[], now_iso)
    {
        for action in actions {
            let Some(index) = action
                .get("index")
                .and_then(Value::as_u64)
                .map(|i| i as usize)
            else {
                continue;
            };
            let Some(&task) = eligible.get(index) else {
                continue;
            };
            let occurrence = action
                .get("occurrence")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match action.get("kind").and_then(Value::as_str) {
                Some("once_due") => due_items.push((task, true, occurrence)),
                Some("cron_due") => due_items.push((task, false, occurrence)),
                Some("once_invalid") => {
                    if let Some(task_id) = task
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let task_type = task
                            .get("task_type")
                            .and_then(Value::as_str)
                            .unwrap_or("agent");
                        let mut fields = Map::new();
                        fields.insert("owner".into(), json!(user_id));
                        fields.insert("task_id".into(), json!(task_id));
                        fields.insert("taskType".into(), json!(task_type));
                        fields.insert(
                            "occurrence".into(),
                            json!(task.get("schedule").and_then(Value::as_str).unwrap_or("")),
                        );
                        fields.insert("outcome".into(), json!("skipped"));
                        fields.insert("reasonCode".into(), json!("invalid_once_schedule"));
                        fields.insert("success".into(), json!(false));
                        fields.insert(
                            "reason".into(),
                            json!("Invalid one-time schedule; task disabled"),
                        );
                        fields.insert("targetConv".into(), Value::Null);
                        fields.insert("wakeKey".into(), Value::Null);
                        dispatch_events::record(
                            &routes.logs_dir(),
                            dispatch_events::SCHEDULER_TASK_KIND,
                            &fields,
                        );
                        let mut disable = Map::new();
                        disable.insert("task_id".into(), json!(task_id));
                        disable.insert("user_id".into(), json!(user_id));
                        disable.insert("enabled".into(), json!(false));
                        disable.insert("updated_at".into(), json!(now_iso));
                        disable.insert("last_execution_status".into(), json!("error"));
                        let (disable, disable_cmd_id) = scheduled_task_command_id(
                            "scheduler.task.update",
                            user_id,
                            "scheduler.disable-invalid-once",
                            task_id,
                            now_iso,
                            disable,
                        );
                        if let Err(err) = routes
                            .command("scheduler.task.update", disable, Some(disable_cmd_id))
                            .await
                        {
                            eprintln!(
                                "[project_dispatch] failed disabling invalid one-time task={task_id} user={user_id}: {err}"
                            );
                        }
                        let mut rec = Map::new();
                        rec.insert("task_id".into(), json!(task_id));
                        rec.insert("user_id".into(), json!(user_id));
                        rec.insert("now".into(), json!(now_iso));
                        rec.insert("success".into(), json!(false));
                        rec.insert(
                            "result".into(),
                            json!(format!(
                                "Invalid one-time schedule '{}'; task disabled",
                                action.get("schedule").and_then(Value::as_str).unwrap_or("")
                            )),
                        );
                        let (rec, rec_cmd_id) = scheduled_task_command_id(
                            "scheduler.task.record_result",
                            user_id,
                            "scheduler.result",
                            task_id,
                            now_iso,
                            rec,
                        );
                        if let Err(err) = routes
                            .command("scheduler.task.record_result", rec, Some(rec_cmd_id))
                            .await
                        {
                            eprintln!(
                                "[project_dispatch] failed recording invalid one-time schedule result task={task_id} user={user_id}: {err}"
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut executed = 0usize;
    for (task, is_once, occurrence) in due_items {
        let Some(task_id) = task
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let system_key = task.get("system_key").and_then(Value::as_str).unwrap_or("");
        let task_type = task
            .get("task_type")
            .and_then(Value::as_str)
            .unwrap_or("agent");
        let is_commitment_due = task_type == tofu_contracts::coordinator_deadline::TASK_TYPE;
        if is_commitment_due {
            // Native coordinator deadline tasks are owned by the resident
            // storage-fenced `coordinator_deadline` recovery/delivery protocol
            // whenever a project has a live coordination binding whose revision
            // disagrees (stale task) or a native `project.coordinator.progress.v1`
            // board record. Never steal or fire those from the generic sweeper.
            let raw_cmd = task
                .get("command")
                .or_else(|| task.get("prompt"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if let Ok(parsed_cmd) = serde_json::from_str::<Value>(raw_cmd) {
                let project_path = parsed_cmd
                    .get("projectPath")
                    .or_else(|| parsed_cmd.get("project_path"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(raw_project) = project_path {
                    let normalized = crate::routes::normalize_project_path(raw_project);
                    let binding_key = format!(
                        "{user_id}:{}",
                        crate::routes::sha256_hex(normalized.as_bytes())
                    );
                    let mut bp = Map::new();
                    bp.insert(
                        "namespace".to_owned(),
                        Value::String("project.coordination.binding.v1".to_owned()),
                    );
                    bp.insert("key".to_owned(), Value::String(binding_key));
                    bp.insert("user_id".to_owned(), Value::from(user_id));
                    if let Ok(binding_row) = routes.query("record.get", bp).await {
                        if !binding_row.is_null() {
                            let binding_ver = binding_row
                                .get("version")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let cmd_rev = parsed_cmd
                                .get("bindingRevision")
                                .or_else(|| parsed_cmd.get("binding_revision"))
                                .and_then(Value::as_u64);
                            if binding_ver > 0 && cmd_rev.is_some_and(|r| r != binding_ver) {
                                continue;
                            }
                            let board_scope = tofu_contracts::coordinator_report::ReportScope {
                                owner: u64::try_from(user_id).unwrap_or(0),
                                project_path: normalized,
                                coordinator_id: binding_row
                                    .pointer("/value/conversationId")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                binding_revision: binding_ver,
                            };
                            let board_key =
                                tofu_contracts::coordinator_board::head_key(&board_scope, |text| {
                                    crate::routes::sha256_hex(text.as_bytes())
                                });
                            let mut head_p = Map::new();
                            head_p.insert(
                                "namespace".to_owned(),
                                Value::String("project.coordinator.progress.v1".to_owned()),
                            );
                            head_p.insert("key".to_owned(), Value::String(board_key));
                            head_p.insert("user_id".to_owned(), Value::from(user_id));
                            if routes
                                .query("record.get", head_p)
                                .await
                                .is_ok_and(|row| !row.is_null())
                            {
                                continue;
                            }
                        }
                    }
                }
            }
        }
        let max_exec = task
            .get("max_executions")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let exec_count = task
            .get("execution_count")
            .or_else(|| task.get("run_count"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let occurrence_text = occurrence.clone().unwrap_or_else(|| {
            task.get("schedule")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        });
        // Occurrence already claimed/executed (or still inside the claim
        // interval): short-circuit before the claim RPC to avoid claim-refused
        // audit spam (P1 #6, router_watchdog_review).
        let schedule_text = task.get("schedule").and_then(Value::as_str).unwrap_or("");
        if cron_occurrence_already_claimed(
            task,
            task_type,
            schedule_text,
            &occurrence_text,
            now_iso,
        ) {
            continue;
        }
        let mut claim_task = task.clone();
        if let Some(obj) = claim_task.as_object_mut() {
            obj.entry("user_id".to_owned())
                .or_insert_with(|| Value::from(user_id));
        }
        let Ok((_claim_op, claim_val, claim_cmd)) = tofu_scheduler::manager::claim_request(
            &claim_task,
            now_iso,
            "native-front-host",
            &json!(tofu_scheduler::contract::DUE_CLAIM_INTERVAL_SECONDS),
        ) else {
            emit_scheduler_task_record(
                routes,
                user_id,
                task_id,
                task_type,
                &occurrence_text,
                "claim-refused",
                "claim_request_invalid",
                false,
                "Scheduler claim request could not be built",
                None,
                None,
                None,
                None,
            );
            continue;
        };
        let Some(claim_payload) = claim_val.as_object().cloned() else {
            emit_scheduler_task_record(
                routes,
                user_id,
                task_id,
                task_type,
                &occurrence_text,
                "claim-refused",
                "claim_payload_invalid",
                false,
                "Scheduler claim payload was not an object",
                None,
                None,
                None,
                None,
            );
            continue;
        };
        let claimed = match routes
            .command("scheduler.task.claim_due", claim_payload, Some(claim_cmd))
            .await
        {
            Ok(res) => tofu_scheduler::manager::claim_outcome(&res),
            Err(error) => {
                eprintln!(
                    "tofu-front-host: scheduler.task.claim_due failed for {task_id}: {}",
                    error.message
                );
                emit_scheduler_task_record(
                    routes,
                    user_id,
                    task_id,
                    task_type,
                    &occurrence_text,
                    "claim-refused",
                    "claim_command_failed",
                    false,
                    &error.message,
                    None,
                    None,
                    None,
                    None,
                );
                continue;
            }
        };
        if !claimed {
            emit_scheduler_task_record(
                routes,
                user_id,
                task_id,
                task_type,
                &occurrence_text,
                "claim-refused",
                "claim_not_granted",
                false,
                "",
                None,
                None,
                None,
                None,
            );
            continue;
        }

        let exec_routes = Arc::clone(routes);
        let exec_port = Arc::clone(&port);
        let exec_task = task.clone();
        let exec_task_id = task_id.to_owned();
        let exec_task_type = task_type.to_owned();
        let exec_system_key = system_key.to_owned();
        let exec_occurrence = occurrence_text.clone();
        let exec_now_iso = now_iso.to_owned();
        let exec_router_home_path = router_home_path.clone();
        let exec_router_home = router_home.clone();
        let exec_watchdog_home = watchdog_home.clone();
        let handle = crate::spawn_task(async move {
            execute_claimed_router_scheduler_task(
                &exec_routes,
                user_id,
                exec_port,
                exec_task,
                exec_task_id,
                exec_task_type,
                exec_system_key,
                exec_occurrence,
                is_once,
                exec_count,
                max_exec,
                exec_now_iso,
                now_unix_ms,
                exec_router_home_path,
                exec_router_home,
                exec_watchdog_home,
            )
            .await
        });
        executed += 1;
        if let Some(handles) = spawned.as_deref_mut() {
            handles.push(handle);
        }
    }
    Ok(executed)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_claimed_router_scheduler_task(
    routes: &Arc<NativeRoutes>,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
    task: Value,
    task_id: String,
    task_type: String,
    system_key: String,
    occurrence_text: String,
    is_once: bool,
    exec_count: i64,
    max_exec: i64,
    now_iso: String,
    now_unix_ms: i64,
    router_home_path: std::path::PathBuf,
    router_home: String,
    watchdog_home: String,
) -> bool {
    let task = &task;
    let task_id = task_id.as_str();
    let task_type = task_type.as_str();
    let system_key = system_key.as_str();
    let now_iso = now_iso.as_str();
    let is_watchdog = matches!(
        system_key,
        "router-watchdog-review" | "router_watchdog_review"
    ) || task_type == "router_watchdog_review";
    let is_portfolio = matches!(
        system_key,
        "router-portfolio-review" | "router_portfolio_review"
    ) || task_type == "router_portfolio_review";
    let is_storage_backup =
        task_type == "storage_backup" || matches!(system_key, "storage-backup" | "storage_backup");
    let is_storage_reclaim = task_type == "storage_reclaim"
        || matches!(system_key, "storage-reclaim" | "storage_reclaim");
    let is_daily_report_backfill = task_type == "daily_report_backfill"
        || matches!(
            system_key,
            "daily-report-backfill" | "daily_report_backfill"
        );
    let is_proactive_digest = task_type == "proactive_digest"
        || matches!(system_key, "proactive-digest" | "proactive_digest");
    let is_proactive_quiet_release = task_type == "proactive_quiet_release"
        || matches!(
            system_key,
            "proactive-quiet-release" | "proactive_quiet_release"
        );
    let is_provider_probe_daily = task_type == "provider_probe_daily"
        || matches!(system_key, "daily-provider-probe" | "provider_probe_daily");
    let is_model_intelligence_daily = task_type == "model_intelligence_daily"
        || matches!(
            system_key,
            "model-intelligence-update" | "model_intelligence_daily"
        );
    let is_daily_optimizer = task_type == "daily_optimizer"
        || matches!(system_key, "daily-optimizer" | "daily_optimizer");
    let is_commitment_due = task_type == tofu_contracts::coordinator_deadline::TASK_TYPE;
    let is_conversational = matches!(task_type, "agent" | "prompt" | "project_wake");
    let mut reason_code = "ok";
    let mut outcome = "executed";
    let mut skip_code = "skipped";
    let mut wake_reason = "scheduled_wake";
    let mut logged_target_conv: Option<String> = None;
    let mut logged_wake_key: Option<String> = None;
    let mut watchdog_state_digest: Option<String> = None;
    let mut persist_watchdog_state: Option<(String, usize, usize)> = None;
    let mut counted_executed = false;
    let max_runtime = task
        .get("max_runtime")
        .and_then(Value::as_u64)
        .unwrap_or(60)
        .clamp(5, 300);
    let command_text = task
        .get("command")
        .or_else(|| task.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    let mut exec_task_id = String::new();
    let mut exec_status = "ok";
    let mut did_execute = false;
    let mut goal_gap_extra_wakes: Vec<ScheduledGoalGapWake> = Vec::new();
    let (success, result_msg) = if task_type == "python" {
        exec_status = "skipped";
        outcome = "skipped";
        skip_code = "python_retired";
        (
            false,
            "Scheduled python tasks are retired; migrate to command, prompt, or agent".to_owned(),
        )
    } else if is_storage_backup {
        // Built-in storage backup runs deterministically against storage
        // authority, never through conversation/router chat dispatch.
        // `system.backup` waits for one online-backup epoch's outcome, which
        // the native contract bounds by the recovery point
        // (`nativeOnlineBackup.scheduledWait: epoch-outcome-within-recovery-point`):
        // hours, not one sweep tick. The claimed occurrence runs on its own
        // task and records its own result, so the epoch's wait never holds
        // this sweep or the other due tasks behind it.
        let backups_dir =
            crate::routes::resolve_realpath_lexical(&routes.data_dir().join("backups"));
        let _ = tokio::fs::create_dir_all(&backups_dir).await;
        let mut rpc_payload = Map::new();
        rpc_payload.insert(
            "destination_dir".to_owned(),
            Value::String(backups_dir.to_string_lossy().into_owned()),
        );
        let backup_routes = Arc::clone(routes);
        let backup_task_id = task_id.to_owned();
        let backup_now_iso = now_iso.to_owned();
        let backup_task_type = task_type.to_owned();
        let backup_occurrence = occurrence_text.clone();
        let backup_exec_task_id = format!("sched-backup:{task_id}:{now_iso}");
        crate::spawn_task(async move {
            let (success, result, exec_status, did_execute, reason_code) = match backup_routes
                .command("system.backup", rpc_payload, None)
                .await
            {
                Ok(val) => {
                    let summary = tofu_scheduler::manager::format_storage_backup(&val)
                        .unwrap_or_else(|_| "Storage backup completed".to_owned());
                    (true, summary, "ok", true, "storage_backup_completed")
                }
                Err(error) => (
                    false,
                    format!("storage backup failed: {}", error.message),
                    "error",
                    false,
                    "storage_backup_failed",
                ),
            };
            record_scheduled_task_outcome(
                &backup_routes,
                user_id,
                &backup_task_id,
                &backup_now_iso,
                ScheduledTaskOutcome {
                    success,
                    result,
                    exec_status,
                    outcome: "executed",
                    reason_code,
                    task_type: backup_task_type,
                    occurrence: backup_occurrence,
                    target_conv: None,
                    wake_key: None,
                    exec_task_id: backup_exec_task_id,
                    did_execute,
                    exec_count,
                    max_exec,
                    is_once,
                    state_digest: None,
                },
            )
            .await;
        });
        return true;
    } else if is_storage_reclaim {
        // Built-in storage reclaim rings the storage authority doorbell directly.
        exec_task_id = format!("sched-reclaim:{task_id}:{now_iso}");
        match routes.command("system.reclaim", Map::new(), None).await {
            Ok(val) => {
                did_execute = true;
                counted_executed = true;
                let summary = tofu_scheduler::manager::format_storage_reclaim(&val)
                    .unwrap_or_else(|_| "Storage reclaim requested".to_owned());
                (true, summary)
            }
            Err(error) => {
                exec_status = "error";
                reason_code = "storage_reclaim_failed";
                (false, format!("storage reclaim failed: {}", error.message))
            }
        }
    } else if is_daily_report_backfill {
        // Deterministic native Rust backfill; never send legacy Python names to chat.
        exec_task_id = format!("sched-daily-report:{task_id}:{now_iso}");
        let summary =
            crate::routes::daily_report::backfill_yesterday_if_missing(routes, user_id).await;
        did_execute = true;
        counted_executed = true;
        (true, summary)
    } else if is_proactive_digest {
        exec_task_id = format!("sched-proactive-digest:{task_id}:{now_iso}");
        let (ok, summary) = run_proactive_digest_task(routes, user_id, now_iso, now_unix_ms).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "proactive_digest_failed";
        }
        (ok, summary)
    } else if is_proactive_quiet_release {
        exec_task_id = format!("sched-quiet-release:{task_id}:{now_iso}");
        let (ok, summary) =
            run_proactive_quiet_release_task(routes, user_id, now_iso, now_unix_ms).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "proactive_quiet_release_failed";
        }
        (ok, summary)
    } else if is_provider_probe_daily {
        exec_task_id = format!("sched-provider-probe:{task_id}:{now_iso}");
        let (ok, summary) = run_provider_probe_daily_task(routes, user_id, now_iso).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "provider_probe_failed";
        }
        (ok, summary)
    } else if is_model_intelligence_daily {
        exec_task_id = format!("sched-model-intelligence:{task_id}:{now_iso}");
        let (ok, summary) = run_model_intelligence_daily_task(routes, user_id).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "model_intelligence_failed";
        }
        (ok, summary)
    } else if is_daily_optimizer {
        exec_task_id = format!("sched-daily-optimizer:{task_id}:{now_iso}");
        let (ok, summary) = run_daily_optimizer_task(routes, user_id, now_iso).await;
        did_execute = true;
        if ok {
            counted_executed = true;
        } else {
            exec_status = "error";
            reason_code = "daily_optimizer_failed";
        }
        (ok, summary)
    } else if matches!(task_type, "command" | "shell") && !is_watchdog && !is_portfolio {
        if command_text.is_empty() {
            exec_status = "skipped";
            outcome = "skipped";
            skip_code = "empty_command";
            (false, "Scheduled command task has empty command".to_owned())
        } else {
            exec_task_id = format!("sched-cmd:{task_id}:{now_iso}");
            let (ok, out) =
                run_bounded_scheduler_shell(command_text, &router_home_path, max_runtime).await;
            did_execute = true;
            if ok {
                counted_executed = true;
            } else {
                exec_status = "error";
                reason_code = "command_failed";
            }
            (ok, out)
        }
    } else if !is_watchdog && !is_portfolio && !is_commitment_due && !is_conversational {
        // Fail closed on unknown non-conversational task types instead of leaking
        // raw internal payloads into the Global Router chat.
        exec_status = "skipped";
        outcome = "skipped";
        skip_code = "unsupported_task_type";
        (
            true,
            format!(
                "Unsupported non-conversational scheduled task_type '{task_type}'; skipped chat wake"
            ),
        )
    } else {
        // Optional pre-flight shell condition gate for agent/prompt tasks so
        // unmet conditions skip LLM spend cleanly.
        let condition_cmd = task
            .get("condition_command")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let mut condition_met = true;
        let mut condition_note = String::new();
        if !condition_cmd.is_empty() {
            let (ok, out) = run_bounded_scheduler_shell(condition_cmd, &router_home_path, 30).await;
            let cond_regex = task
                .get("condition_regex")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !cond_regex.is_empty() {
                match regex::Regex::new(cond_regex) {
                    Ok(re) => {
                        condition_met = ok && re.is_match(&out);
                    }
                    Err(err) => {
                        condition_met = false;
                        condition_note = format!("invalid condition_regex: {err}");
                    }
                }
            } else {
                condition_met = ok;
            }
            if !condition_met && condition_note.is_empty() {
                condition_note = "condition_command did not match; skipped agent wake".into();
            }
        }

        if !condition_met {
            exec_status = "skipped";
            outcome = "skipped";
            skip_code = if condition_note.starts_with("invalid condition_regex") {
                "condition_regex_invalid"
            } else {
                "condition_not_met"
            };
            (true, condition_note)
        } else {
            let explicit_target = task
                .get("target_conv_id")
                .or_else(|| task.get("conversation_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let mut skip_reason: Option<String> = None;
            let mut skip_reason_code: Option<&'static str> = None;
            let mut structured_brief: Option<String> = None;
            let (target_conv, wake_project) = if is_watchdog {
                wake_reason = "watchdog_review";
                let norm = crate::routes::normalize_project_path(&watchdog_home);
                let digest = crate::routes::sha256_hex(norm.as_bytes());
                let mut q = Map::new();
                q.insert(
                    "namespace".to_owned(),
                    Value::String("project.coordination.binding.v1".to_owned()),
                );
                q.insert("user_id".to_owned(), Value::from(user_id));
                q.insert(
                    "key".to_owned(),
                    Value::String(format!("{user_id}:{digest}")),
                );
                let wd_conv = routes.query("record.get", q).await.ok().and_then(|rec| {
                    rec.get("value")
                        .and_then(|v| v.get("conversationId").or_else(|| v.get("conversation_id")))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
                // Never fall back to Global Router for Watchdog periodic reviews:
                // if Watchdog is not provisioned, skip cleanly.
                match wd_conv {
                    Some(id) => {
                        let (open_signals, last_reviewed_ms, active_convs, stored_review_digest) = tokio::join!(
                            inspect_open_watchdog_signals(routes, user_id),
                            read_watchdog_last_review_ms(routes, user_id),
                            list_active_conversation_ids(routes, user_id),
                            read_watchdog_review_state_digest(routes, user_id),
                        );
                        let already_queued = has_pending_queued_source_prefix(
                            routes,
                            user_id,
                            &id,
                            &format!("sched-wake:{task_id}:"),
                        )
                        .await;
                        let already_running = active_convs.contains(&id);
                        if already_queued || already_running {
                            skip_reason_code = Some(if already_running {
                                "watchdog_review_running"
                            } else {
                                "watchdog_review_queued"
                            });
                            skip_reason = Some(if already_running {
                                "Watchdog review already running; skipped duplicate wake".to_owned()
                            } else {
                                "Watchdog review already queued; skipped duplicate wake".to_owned()
                            });
                            (None, watchdog_home.clone())
                        } else {
                            let board_attention = inspect_board_revival_attention(
                                routes,
                                user_id,
                                &router_home,
                                &watchdog_home,
                                &active_convs,
                            )
                            .await;
                            let actionable_total = board_attention.actionable_count();
                            let recheckable_total = board_attention.recheckable_count();
                            let review_digest =
                                watchdog_review_state_digest(&board_attention, &open_signals);
                            watchdog_state_digest = Some(review_digest.clone());
                            let state_changed =
                                stored_review_digest.as_deref() != Some(review_digest.as_str());
                            let has_new_signals = open_signals.total > 0
                                && !(last_reviewed_ms > 0
                                    && open_signals.newest_seen_ms > 0
                                    && open_signals.newest_seen_ms <= last_reviewed_ms);
                            if stored_review_digest.is_some() && !state_changed {
                                // Same review-state fingerprint as the last stored
                                // observation: never wake Watchdog or duplicate
                                // `watchdog.notices.v1`, but if actionable board
                                // stalls persist unchanged, guarantee a durable
                                // `router.owner.attention.v1` record exists so
                                // the Owner Attention Center surfaces the stall.
                                if actionable_total > 0 {
                                    ensure_stalled_board_owner_attention(
                                        routes,
                                        user_id,
                                        &review_digest,
                                        &board_attention.projects,
                                        now_iso,
                                        now_unix_ms,
                                    )
                                    .await;
                                }
                                skip_reason_code = Some("watchdog_state_unchanged");
                                skip_reason = Some(
                                    "Watchdog review state fingerprint unchanged since last observation; skipped redundant LLM review wake and owner notification"
                                        .to_owned(),
                                );
                                (None, watchdog_home.clone())
                            } else if !has_new_signals && !board_attention.has_attention() {
                                if state_changed {
                                    record_watchdog_review_state(
                                        routes,
                                        user_id,
                                        &review_digest,
                                        actionable_total,
                                        recheckable_total,
                                        now_iso,
                                        now_unix_ms,
                                    )
                                    .await;
                                }
                                skip_reason_code = Some(if open_signals.total == 0 {
                                    "watchdog_no_attention"
                                } else {
                                    "watchdog_signals_already_reviewed"
                                });
                                skip_reason = Some(if open_signals.total == 0 {
                                    "No open watchdog fault signals or actionable pending project boards; skipped LLM review wake"
                                        .to_owned()
                                } else {
                                    "All open watchdog fault signals were already reviewed at or after their latest occurrence and no project boards need revival; skipped redundant LLM review wake"
                                        .to_owned()
                                });
                                (None, watchdog_home.clone())
                            } else {
                                let goal_gap_projects: Vec<&ProjectBoardAttentionItem> =
                                    board_attention
                                        .projects
                                        .iter()
                                        .filter(|p| p.has_goal_gap())
                                        .collect();
                                let board_projects: Vec<&ProjectBoardAttentionItem> =
                                    board_attention
                                        .projects
                                        .iter()
                                        .filter(|p| p.has_board_attention())
                                        .collect();
                                let needs_watchdog_wake =
                                    has_new_signals || !board_projects.is_empty();
                                if needs_watchdog_wake {
                                    if board_attention.has_attention() {
                                        for project in &board_attention.projects {
                                            let mut fields = watchdog_action_fields(
                                                project,
                                                &review_digest,
                                                user_id,
                                            );
                                            fields.insert(
                                                "openSignals".into(),
                                                json!(open_signals.total),
                                            );
                                            fields
                                                .insert("stateDigest".into(), json!(review_digest));
                                            dispatch_events::record(
                                                &routes.logs_dir(),
                                                dispatch_events::WATCHDOG_REVIEW_KIND,
                                                &fields,
                                            );
                                        }
                                        if actionable_total > 0 {
                                            record_watchdog_owner_notice(
                                                routes,
                                                user_id,
                                                &review_digest,
                                                &board_attention.projects,
                                                open_signals.total,
                                                now_iso,
                                                now_unix_ms,
                                            )
                                            .await;
                                        }
                                        let signal_clause = if open_signals.total > 0 {
                                            format!(
                                                "{} open fault signal(s) and ",
                                                open_signals.total
                                            )
                                        } else {
                                            String::new()
                                        };
                                        structured_brief = Some(format!(
                                            "Scheduled Watchdog review: {signal_clause}{} idle project(s) need autonomous revival, goal-gap work or external-condition recheck:\n{}\nCall watchdog_snapshot and conversations_snapshot(active_only=true). For dangling_decision rows (questionId absent from live openQuestions), wake the lead to open a real ask_human card or unblock immediately. For orphaned_dispatch and ready_to_dispatch rows, resume stalled continuation. For recheckable_external_wait rows, wake the lead with a read-only readiness probe so work resumes automatically as soon as the external condition clears. For goal_gap rows (empty/completed board while paper submission readiness is red/amber/unknown or has blocking gaps), wake the project Coordinator with the measured blocking gaps and next actions so it can derive and dispatch the next gap tasks; clearing the task board is not goal completion. Do NOT wake leads solely for terminal_limit (unavailable: true) rows.",
                                            board_attention.projects.len(),
                                            board_attention.summary_lines(),
                                        ));
                                    } else {
                                        structured_brief = Some(format!(
                                            "Scheduled Watchdog review: {} open fault signal(s) detected. Call watchdog_snapshot and conversations_snapshot(active_only=true), drill into stalled/failed threads with conversation_tail, resolve stale/recovered signals, register conversation_watch subscriptions for ongoing recovery, and take or schedule recovery.",
                                            open_signals.total
                                        ));
                                    }
                                    persist_watchdog_state =
                                        Some((review_digest, actionable_total, recheckable_total));
                                    (Some(id), watchdog_home.clone())
                                } else {
                                    // Only paper goal gaps remain: wake each idle project
                                    // Coordinator directly with the measured gaps/next
                                    // actions so it can derive and dispatch the next gap
                                    // tasks without a Watchdog LLM round-trip.
                                    let mut planned: Vec<ScheduledGoalGapWake> = Vec::new();
                                    for project in &goal_gap_projects {
                                        let queued = has_pending_queued_source_prefix(
                                            routes,
                                            user_id,
                                            &project.conversation_id,
                                            &format!("sched-wake:{task_id}:"),
                                        )
                                        .await;
                                        if queued {
                                            continue;
                                        }
                                        let path_digest = crate::routes::sha256_hex(
                                            project.project_path.as_bytes(),
                                        );
                                        planned.push(ScheduledGoalGapWake {
                                            project_path: project.project_path.clone(),
                                            conversation_id: project.conversation_id.clone(),
                                            wake_key: format!(
                                                "sched-wake:{task_id}:{now_iso}:goal-gap:{}",
                                                &path_digest[..12.min(path_digest.len())]
                                            ),
                                            brief: goal_gap_wake_brief(project),
                                        });
                                    }
                                    if planned.is_empty() {
                                        skip_reason_code = Some("goal_gap_wake_queued");
                                        skip_reason = Some(
                                            "Paper goal-gap wake already queued for every unmet bound project; skipped duplicate wake"
                                                .to_owned(),
                                        );
                                        (None, watchdog_home.clone())
                                    } else {
                                        for project in &board_attention.projects {
                                            let mut fields = watchdog_action_fields(
                                                project,
                                                &review_digest,
                                                user_id,
                                            );
                                            fields.insert(
                                                "openSignals".into(),
                                                json!(open_signals.total),
                                            );
                                            fields
                                                .insert("stateDigest".into(), json!(review_digest));
                                            dispatch_events::record(
                                                &routes.logs_dir(),
                                                dispatch_events::WATCHDOG_REVIEW_KIND,
                                                &fields,
                                            );
                                        }
                                        if actionable_total > 0 {
                                            record_watchdog_owner_notice(
                                                routes,
                                                user_id,
                                                &review_digest,
                                                &board_attention.projects,
                                                open_signals.total,
                                                now_iso,
                                                now_unix_ms,
                                            )
                                            .await;
                                        }
                                        let first = planned.remove(0);
                                        wake_reason = "goal_gap";
                                        structured_brief = Some(first.brief.clone());
                                        goal_gap_extra_wakes = planned;
                                        persist_watchdog_state = Some((
                                            review_digest,
                                            actionable_total,
                                            recheckable_total,
                                        ));
                                        (Some(first.conversation_id), first.project_path)
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        skip_reason_code = Some("watchdog_not_provisioned");
                        skip_reason = Some(
                            "Watchdog conversation not provisioned; skipped review wake".to_owned(),
                        );
                        (None, watchdog_home.clone())
                    }
                }
            } else if is_portfolio {
                wake_reason = "portfolio_review";
                let gr_conv =
                    crate::routes::router::global_router_conversation_id(routes, user_id).await;
                match gr_conv {
                    Some(id) => {
                        let active_opps =
                            count_active_portfolio_opportunities(routes, user_id).await;
                        let already_queued = has_pending_queued_source_prefix(
                            routes,
                            user_id,
                            &id,
                            &format!("sched-wake:{task_id}:"),
                        )
                        .await;
                        if already_queued {
                            skip_reason_code = Some("portfolio_review_queued");
                            skip_reason = Some(
                                "Portfolio review already queued; skipped duplicate wake"
                                    .to_owned(),
                            );
                            (None, router_home.clone())
                        } else if active_opps == 0 {
                            skip_reason_code = Some("portfolio_no_opportunities");
                            skip_reason = Some(
                                "No active portfolio opportunities; skipped LLM review wake"
                                    .to_owned(),
                            );
                            (None, router_home.clone())
                        } else {
                            structured_brief = Some(format!(
                                "Scheduled Router portfolio review: {active_opps} active opportunity record(s). Inspect bound projects, open boards, and pending opportunities."
                            ));
                            (Some(id), router_home.clone())
                        }
                    }
                    None => (None, router_home.clone()),
                }
            } else if is_commitment_due {
                wake_reason = "commitment_due";
                let parsed_cmd = serde_json::from_str::<Value>(command_text).ok();
                let conv_from_cmd = parsed_cmd
                    .as_ref()
                    .and_then(|v| {
                        v.get("coordinatorId")
                            .or_else(|| v.get("coordinator_id"))
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or(explicit_target);
                let project_from_cmd = parsed_cmd
                    .as_ref()
                    .and_then(|v| {
                        v.get("projectPath")
                            .or_else(|| v.get("project_path"))
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let resolved_project = match (project_from_cmd, &conv_from_cmd) {
                    (Some(p), _) => p,
                    (None, Some(cid)) => resolve_conversation_project_path(routes, user_id, cid)
                        .await
                        .unwrap_or_else(|| router_home.clone()),
                    (None, None) => router_home.clone(),
                };
                structured_brief = Some(format!(
                    "[Coordinator commitment due] A scheduled board commitment is now due for project '{resolved_project}'. Inspect open commitments on your board and take or report the next action."
                ));
                (conv_from_cmd, resolved_project)
            } else if let Some(target_id) = explicit_target {
                wake_reason = "scheduled_target";
                // Preserve the target conversation's own workspace/projectPath so
                // ordinary chats are never hijacked into `global_router_l0`.
                let target_project = resolve_conversation_project_path(routes, user_id, &target_id)
                    .await
                    .or_else(|| task_creator_grant_project_path(task))
                    .unwrap_or_default();
                (Some(target_id), target_project)
            } else {
                (
                    crate::routes::router::global_router_conversation_id(routes, user_id).await,
                    router_home.clone(),
                )
            };

            let is_bound_project = !wake_project.is_empty()
                && wake_project != router_home
                && wake_project != watchdog_home;
            let project_admits = if is_bound_project {
                admits_new_project_work(routes, user_id, &wake_project)
                    .await
                    .unwrap_or(true)
            } else {
                true
            };

            if let Some(reason) = skip_reason {
                exec_status = "skipped";
                outcome = "skipped";
                reason_code = skip_reason_code.unwrap_or(skip_code);
                (true, reason)
            } else if !project_admits {
                exec_status = "skipped";
                outcome = "skipped";
                reason_code = "project_paused_or_archived";
                (
                    true,
                    format!(
                        "Skipped scheduled wake: project '{wake_project}' is paused or archived"
                    ),
                )
            } else if let Some(router_conv) = target_conv {
                let wake_key = format!("sched-wake:{task_id}:{now_iso}");
                logged_target_conv = Some(router_conv.clone());
                logged_wake_key = Some(wake_key.clone());
                exec_task_id = wake_key.clone();
                let brief = if let Some(structured) = structured_brief {
                    structured
                } else if !command_text.is_empty() {
                    command_text.to_owned()
                } else {
                    format!(
                        "Scheduled task '{}' is due.",
                        task.get("name").and_then(Value::as_str).unwrap_or(task_id)
                    )
                };
                let wake_port = Arc::clone(&port);
                let wake_conv = router_conv.clone();
                let wake_project_owned = wake_project.clone();
                let wake_key_owned = wake_key.clone();
                let wake_res = crate::spawn_blocking(move || {
                    wake_port.wake_coordinator(
                        user_id,
                        &wake_project_owned,
                        &wake_conv,
                        &wake_key_owned,
                        &brief,
                    )
                })
                .await;
                match wake_res {
                    Ok(Ok(wake_outcome)) => {
                        reason_code = match wake_outcome {
                            CoordinatorWakeOutcome::Dispatched => "wake_dispatched",
                            CoordinatorWakeOutcome::Steered => "wake_steered",
                            CoordinatorWakeOutcome::Queued => "wake_queued",
                            CoordinatorWakeOutcome::Noop => "wake_noop",
                        };
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            &wake_project,
                            &router_conv,
                            &wake_key,
                            wake_outcome.as_str(),
                            wake_reason,
                            None,
                        );
                        routes.notify_conv_changed(user_id, &router_conv, None, false);
                        let mut extra_failure: Option<String> = None;
                        for extra in goal_gap_extra_wakes.drain(..) {
                            let ScheduledGoalGapWake {
                                project_path,
                                conversation_id,
                                wake_key,
                                brief,
                            } = extra;
                            let wake_port = Arc::clone(&port);
                            let (p, c, k, b) = (
                                project_path.clone(),
                                conversation_id.clone(),
                                wake_key.clone(),
                                brief,
                            );
                            let extra_res = crate::spawn_blocking(move || {
                                wake_port.wake_coordinator(user_id, &p, &c, &k, &b)
                            })
                            .await;
                            match extra_res {
                                Ok(Ok(outcome)) => {
                                    record_coordinator_wake_attempt(
                                        routes,
                                        user_id,
                                        &project_path,
                                        &conversation_id,
                                        &wake_key,
                                        outcome.as_str(),
                                        "goal_gap",
                                        None,
                                    );
                                    routes.notify_conv_changed(
                                        user_id,
                                        &conversation_id,
                                        None,
                                        false,
                                    );
                                }
                                Ok(Err(error)) => {
                                    record_coordinator_wake_attempt(
                                        routes,
                                        user_id,
                                        &project_path,
                                        &conversation_id,
                                        &wake_key,
                                        "error",
                                        "goal_gap",
                                        Some(&error),
                                    );
                                    extra_failure = Some(error);
                                    break;
                                }
                                Err(error) => {
                                    let message = format!("wake task panicked: {error}");
                                    record_coordinator_wake_attempt(
                                        routes,
                                        user_id,
                                        &project_path,
                                        &conversation_id,
                                        &wake_key,
                                        "error",
                                        "goal_gap",
                                        Some(&message),
                                    );
                                    extra_failure = Some(message);
                                    break;
                                }
                            }
                        }
                        if let Some(error) = extra_failure {
                            exec_status = "error";
                            reason_code = "wake_failed";
                            (false, format!("goal-gap wake failed: {error}"))
                        } else {
                            if let Some((digest, actionable, recheckable)) =
                                persist_watchdog_state.take()
                            {
                                record_watchdog_review_state(
                                    routes,
                                    user_id,
                                    &digest,
                                    actionable,
                                    recheckable,
                                    now_iso,
                                    now_unix_ms,
                                )
                                .await;
                            }
                            did_execute = true;
                            counted_executed = true;
                            let label = if !system_key.is_empty() {
                                system_key
                            } else {
                                task_id
                            };
                            (true, format!("Woke {label} on {router_conv}"))
                        }
                    }
                    Ok(Err(error)) => {
                        exec_status = "error";
                        reason_code = "wake_failed";
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            &wake_project,
                            &router_conv,
                            &wake_key,
                            "error",
                            wake_reason,
                            Some(&error),
                        );
                        (false, format!("wake failed: {error}"))
                    }
                    Err(error) => {
                        exec_status = "error";
                        reason_code = "wake_panicked";
                        let message = format!("wake task panicked: {error}");
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            &wake_project,
                            &router_conv,
                            &wake_key,
                            "error",
                            wake_reason,
                            Some(&message),
                        );
                        (false, message)
                    }
                }
            } else {
                exec_status = "error";
                outcome = "skipped";
                reason_code = "no_target_conversation";
                (
                    false,
                    "No target or global router conversation available".to_owned(),
                )
            }
        }
    };
    if exec_status == "skipped" {
        outcome = "skipped";
        if reason_code == "ok" {
            reason_code = skip_code;
        }
    } else if did_execute {
        outcome = "executed";
    } else if exec_status == "error" && reason_code == "ok" {
        reason_code = "failed";
    }
    record_scheduled_task_outcome(
        routes,
        user_id,
        task_id,
        now_iso,
        ScheduledTaskOutcome {
            success,
            result: result_msg,
            exec_status,
            outcome,
            reason_code,
            task_type: task_type.to_owned(),
            occurrence: occurrence_text.clone(),
            target_conv: logged_target_conv,
            wake_key: logged_wake_key,
            exec_task_id,
            did_execute,
            exec_count,
            max_exec,
            is_once,
            state_digest: watchdog_state_digest,
        },
    )
    .await;

    counted_executed
}

/// One claimed scheduled occurrence's outcome, recorded exactly as the sweep
/// records an inline execution: `scheduler.task.record_result` with the run
/// result, then `scheduler.task.update` with the execution metadata.
pub(super) struct ScheduledTaskOutcome {
    success: bool,
    result: String,
    exec_status: &'static str,
    outcome: &'static str,
    reason_code: &'static str,
    task_type: String,
    occurrence: String,
    target_conv: Option<String>,
    wake_key: Option<String>,
    exec_task_id: String,
    did_execute: bool,
    exec_count: i64,
    max_exec: i64,
    is_once: bool,
    state_digest: Option<String>,
}

pub(super) async fn record_scheduled_task_outcome(
    routes: &NativeRoutes,
    user_id: i64,
    task_id: &str,
    now_iso: &str,
    outcome: ScheduledTaskOutcome,
) {
    let ScheduledTaskOutcome {
        success,
        result,
        exec_status,
        outcome: base_outcome,
        reason_code,
        task_type,
        occurrence,
        target_conv,
        wake_key,
        exec_task_id,
        did_execute,
        exec_count,
        max_exec,
        is_once,
        state_digest,
    } = outcome;
    let mut record_payload = Map::new();
    record_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    record_payload.insert("user_id".to_owned(), Value::from(user_id));
    record_payload.insert("now".to_owned(), Value::String(now_iso.to_owned()));
    record_payload.insert("success".to_owned(), Value::Bool(success));
    record_payload.insert("result".to_owned(), Value::String(result.clone()));
    let (record_payload, record_cmd_id) = scheduled_task_command_id(
        "scheduler.task.record_result",
        user_id,
        "scheduler.result",
        task_id,
        now_iso,
        record_payload,
    );
    let mut record_error: Option<String> = None;
    if let Err(error) = routes
        .command(
            "scheduler.task.record_result",
            record_payload,
            Some(record_cmd_id),
        )
        .await
    {
        let message = format!("scheduler.task.record_result: {}", error.message);
        eprintln!("tofu-front-host: {message} (task {task_id})");
        record_error = Some(message);
    }

    let next_exec_count = exec_count + i64::from(did_execute);
    let should_retire = is_once || (max_exec > 0 && next_exec_count >= max_exec);
    let mut update_payload = Map::new();
    update_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    update_payload.insert("user_id".to_owned(), Value::from(user_id));
    update_payload.insert("updated_at".to_owned(), Value::String(now_iso.to_owned()));
    update_payload.insert(
        "last_execution_status".to_owned(),
        Value::String(exec_status.to_owned()),
    );
    if !exec_task_id.is_empty() {
        update_payload.insert(
            "last_execution_task_id".to_owned(),
            Value::String(exec_task_id),
        );
    }
    if did_execute {
        update_payload.insert(
            "last_execution_at".to_owned(),
            Value::String(now_iso.to_owned()),
        );
        update_payload.insert("execution_count".to_owned(), Value::from(next_exec_count));
    }
    if should_retire {
        update_payload.insert("enabled".to_owned(), Value::Bool(false));
    }
    let (update_payload, update_cmd_id) = scheduled_task_command_id(
        "scheduler.task.update",
        user_id,
        "scheduler.exec-meta",
        task_id,
        now_iso,
        update_payload,
    );
    if let Err(error) = routes
        .command("scheduler.task.update", update_payload, Some(update_cmd_id))
        .await
    {
        let message = format!("scheduler.task.update: {}", error.message);
        eprintln!("tofu-front-host: {message} (task {task_id})");
        if record_error.is_none() {
            record_error = Some(message);
        }
    }
    let (outcome, reason_code) = if record_error.is_some() {
        ("record-write-failed", "record_write_failed")
    } else {
        (base_outcome, reason_code)
    };
    emit_scheduler_task_record(
        routes,
        user_id,
        task_id,
        &task_type,
        &occurrence,
        outcome,
        reason_code,
        success,
        &result,
        target_conv.as_deref(),
        wake_key.as_deref(),
        record_error.as_deref(),
        state_digest.as_deref(),
    );
}
