//! Bounded scheduler shell and native builtin maintenance task runners.

use super::*;

/// Claim and wake due built-in Router watchdog / portfolio cron tasks via the
/// native storage scheduler (`scheduler.task.claim_due`), closing the post-Python
/// scheduler execution gap.
pub(crate) async fn run_bounded_scheduler_shell(
    command: &str,
    cwd: &std::path::Path,
    timeout_secs: u64,
) -> (bool, String) {
    if let Some(rule) = tofu_project::dangerous_cmd::dangerous_command_rule(command) {
        return (
            false,
            format!("Refused dangerous scheduled command ({rule})"),
        );
    }
    let command = command.to_owned();
    let cwd = cwd.to_path_buf();
    let timeout = Duration::from_secs(timeout_secs.clamp(5, 300));
    let output = match crate::spawn_blocking(move || {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(std::process::Stdio::null());
        // Scrub sensitive server/credential environment variables before spawning.
        cmd.env_clear();
        for (k, v) in std::env::vars() {
            let upper = k.to_ascii_uppercase();
            let sensitive = upper.contains("SECRET")
                || upper.contains("TOKEN")
                || upper.contains("PASSWORD")
                || upper.contains("API_KEY")
                || upper.contains("PRIVATE_KEY")
                || upper.starts_with("TOFU_STORAGE_");
            if !sensitive {
                cmd.env(k, v);
            }
        }
        tofu_paper::build_runner::toolchain::run_command_bounded(
            &mut cmd,
            timeout,
            crate::MAX_NATIVE_JSON_BODY_BYTES,
            "project_dispatch_service::scheduler_shell",
        )
    })
    .await
    {
        Ok(res) => res,
        Err(error) => Err(std::io::Error::other(error)),
    };
    match output {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined = if stderr.trim().is_empty() {
                stdout.trim().to_owned()
            } else if stdout.trim().is_empty() {
                stderr.trim().to_owned()
            } else {
                format!("{}\n{}", stdout.trim(), stderr.trim())
            };
            let truncated: String = combined.chars().take(4000).collect();
            let code = output.status.code().unwrap_or(-1);
            if output.status.success() {
                (
                    true,
                    if truncated.is_empty() {
                        "exit 0".to_owned()
                    } else {
                        truncated
                    },
                )
            } else {
                (
                    false,
                    if truncated.is_empty() {
                        format!("exit {code}")
                    } else {
                        format!("exit {code}: {truncated}")
                    },
                )
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            (false, format!("timed out after {timeout_secs}s"))
        }
        Err(error) => (false, format!("spawn failed: {error}")),
    }
}

pub(super) async fn resolve_conversation_project_path(
    routes: &NativeRoutes,
    user_id: i64,
    conv_id: &str,
) -> Option<String> {
    let payload = Map::from_iter([
        ("user_id".to_owned(), Value::from(user_id)),
        ("conv_id".to_owned(), Value::String(conv_id.to_owned())),
        ("derive_messages".to_owned(), Value::Bool(false)),
    ]);
    let conv = routes.query("conversation.get", payload).await.ok()?;
    conv.pointer("/metadata/settings/projectPath")
        .or_else(|| conv.pointer("/settings/projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn task_command_cwd(routes: &NativeRoutes, task: &Value) -> std::path::PathBuf {
    let explicit = task
        .get("project_path")
        .or_else(|| task.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| task_creator_grant_project_path(task));
    if let Some(raw) = explicit {
        let candidate = std::path::PathBuf::from(raw);
        if candidate.is_dir() {
            return candidate;
        }
    }
    let root = routes.project_root();
    if root.is_dir() {
        return root;
    }
    let data = routes.data_dir();
    let _ = std::fs::create_dir_all(&data);
    data
}

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
pub(super) const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

pub(super) fn scheduled_task_command_id(
    operation: &str,
    owner_user_id: i64,
    kind: &str,
    scope: &str,
    now_iso: &str,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert("operation".to_owned(), Value::String(operation.to_owned()));
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = format!("{kind}:{scope}:{now_iso}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("{kind}:{owner_user_id}:{digest}")
    };
    (payload_out, cmd_id)
}

pub(super) async fn run_proactive_digest_task(
    routes: &NativeRoutes,
    user_id: i64,
    now_iso: &str,
    now_unix_ms: i64,
) -> (bool, String) {
    let owner_prefix = format!("{user_id}:");
    let raw_questions = record_list_all(
        routes,
        user_id,
        "router.proactive.questions.v1",
        &owner_prefix,
    )
    .await;
    let questions: Vec<Value> = raw_questions
        .into_iter()
        .filter_map(|row| row.get("value").cloned())
        .filter(|val| {
            let Some(obj) = val.as_object() else {
                return false;
            };
            let owner_ok = obj
                .get("owner")
                .or_else(|| obj.get("user_id"))
                .and_then(Value::as_i64)
                .is_none_or(|o| o == user_id);
            owner_ok && crate::routes::router::is_proactive_question_open(obj)
        })
        .collect();

    let raw_signals = record_list_all(routes, user_id, "watchdog.signals.v1", "sig:").await;
    let faults: Vec<Value> = raw_signals
        .into_iter()
        .filter_map(|row| row.get("value").cloned())
        .filter(|val| tofu_channels_router::router::watchdog::parse_fault_signal(val).is_some())
        .collect();

    let raw_opps = record_list_all(routes, user_id, "router.portfolio.opportunity.v1", "").await;
    let active_opps = raw_opps
        .iter()
        .filter_map(|row| row.get("value"))
        .filter(|val| {
            matches!(
                val.get("status").and_then(Value::as_str).unwrap_or("open"),
                "open" | "active" | "pending"
            )
        })
        .count();

    let raw_memories = record_list_all(routes, user_id, "owner_memory_v1", "").await;
    let memory_graduations: Vec<Value> = raw_memories
        .into_iter()
        .filter_map(|row| row.get("value").cloned())
        .filter(|val| {
            let enabled = val.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let active = val
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("active")
                .eq_ignore_ascii_case("active");
            let not_promoted = val
                .get("promoted_to")
                .map(Value::is_null)
                .unwrap_or(true);
            let rec = val
                .get("recurrence_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let has_proposal = val
                .get("graduation_proposal")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            enabled && active && not_promoted && (rec >= 3 || has_proposal)
        })
        .map(|val| {
            json!({
                "id": val.get("id").cloned().unwrap_or(Value::Null),
                "name": val.get("name").or_else(|| val.get("id")).cloned().unwrap_or(Value::Null),
                "recurrence_count": val.get("recurrence_count").and_then(Value::as_u64).unwrap_or(3),
            })
        })
        .collect();

    let fleet_snapshot =
        crate::routes::channels::owner_progress::collect_owner_fleet_snapshot(routes, user_id)
            .await;
    let date = now_iso.split('T').next().unwrap_or(now_iso);
    let digest_input = json!({
        "language": fleet_snapshot.lang,
        "now_ms": now_unix_ms,
        "stamp": now_iso,
        "date": date,
        "questions": questions,
        "overdue": [],
        "faults": faults,
        "deliveries": fleet_snapshot.deliveries,
        "silent": fleet_snapshot.silent_projects,
        "memory_graduations": memory_graduations,
        "error_titles": {},
    });
    let rendered = tofu_channels_router::router::digest::render_digest(&digest_input);
    let empty = rendered.get("empty").and_then(Value::as_bool).unwrap_or(
        questions.is_empty()
            && faults.is_empty()
            && fleet_snapshot.deliveries.is_empty()
            && fleet_snapshot.silent_projects.is_empty()
            && memory_graduations.is_empty(),
    );
    let body = rendered
        .get("body")
        .or_else(|| rendered.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String("router.proactive.digest.v1".to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(format!("{user_id}:{date}")));
    put_payload.insert("user_id".to_owned(), Value::from(user_id));
    put_payload.insert(
        "value".to_owned(),
        json!({
            "date": date,
            "generatedAt": now_iso,
            "generatedAtMs": now_unix_ms,
            "empty": empty,
            "questionCount": questions.len(),
            "faultCount": faults.len(),
            "deliveryCount": fleet_snapshot.deliveries.len(),
            "opportunityCount": active_opps,
            "memoryGraduationCount": memory_graduations.len(),
            "language": fleet_snapshot.lang,
            "body": body,
        }),
    );
    let user_scope = user_id.to_string();
    let (put_payload, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "proactive.digest",
        &user_scope,
        now_iso,
        put_payload,
    );
    if let Err(err) = routes
        .command("record.put", put_payload, Some(cmd_id))
        .await
    {
        return (
            false,
            format!(
                "Proactive digest persistence failed ({date}): {}",
                err.message
            ),
        );
    }
    let delivered_channels = if empty {
        0
    } else {
        let blocking_only: Vec<Value> = questions
            .iter()
            .filter(|q| q.get("blocking").and_then(Value::as_bool).unwrap_or(false))
            .cloned()
            .collect();
        crate::routes::channels::owner_progress::deliver_proactive_digest_to_command_chats(
            routes,
            user_id,
            date,
            now_unix_ms,
            &fleet_snapshot.lang,
            &blocking_only,
            &fleet_snapshot.owner_actionable_faults,
            &fleet_snapshot.deliveries,
            &fleet_snapshot.silent_projects,
            &memory_graduations,
        )
        .await
    };
    let summary = if empty {
        format!(
            "Proactive digest checked ({date}): 0 open questions, 0 open faults, {active_opps} opportunities, 0 memory graduations"
        )
    } else {
        format!(
            "Proactive digest assembled ({date}): {} question(s), {} fault(s), {} delivery(ies), {active_opps} opportunity(s), {} memory graduation(s), delivered_channels={delivered_channels}",
            questions.len(),
            faults.len(),
            fleet_snapshot.deliveries.len(),
            memory_graduations.len()
        )
    };
    (true, summary)
}

pub(super) async fn run_proactive_quiet_release_task(
    routes: &NativeRoutes,
    user_id: i64,
    now_iso: &str,
    now_unix_ms: i64,
) -> (bool, String) {
    let held_prefix = format!("{user_id}:");
    let raw_held = record_list_all(routes, user_id, "router.proactive.held.v1", &held_prefix).await;
    let mut unreleased_entries: Vec<(String, i64, Value)> = Vec::new();
    let mut render_rows: Vec<Value> = Vec::new();
    for row in raw_held {
        let Some(key) = row.get("key").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let version = row.get("version").and_then(Value::as_i64).unwrap_or(0);
        let Some(val) = row.get("value").cloned() else {
            continue;
        };
        if val.get("released").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        render_rows.push(val.clone());
        unreleased_entries.push((key, version, val));
    }

    let released =
        tofu_channels_router::router::owner_ops::render_held_release(user_id, &render_rows);
    let count = released.get("count").and_then(Value::as_u64).unwrap_or(0);
    let summary = released
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("Nothing held.")
        .to_owned();
    if count > 0 {
        for (key, version, mut val) in unreleased_entries {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("released".to_owned(), Value::Bool(true));
                obj.insert("releasedAt".to_owned(), Value::String(now_iso.to_owned()));
                obj.insert("releasedAtMs".to_owned(), Value::from(now_unix_ms));
            }
            let mut put = Map::new();
            put.insert(
                "namespace".to_owned(),
                Value::String("router.proactive.held.v1".to_owned()),
            );
            put.insert("key".to_owned(), Value::String(key.clone()));
            put.insert("user_id".to_owned(), Value::from(user_id));
            if version > 0 {
                put.insert("expected_version".to_owned(), Value::from(version));
            }
            put.insert("value".to_owned(), val);
            let (put, cmd_id) = scheduled_task_command_id(
                "record.put",
                user_id,
                "proactive.quiet-release.mark",
                &key,
                now_iso,
                put,
            );
            if let Err(err) = routes.command("record.put", put, Some(cmd_id)).await {
                return (
                    false,
                    format!(
                        "Quiet-hours release failed to mark held entry {key} released: {}",
                        err.message
                    ),
                );
            }
        }
        let mut receipt = Map::new();
        receipt.insert(
            "namespace".to_owned(),
            Value::String("router.proactive.quiet_release.v1".to_owned()),
        );
        receipt.insert(
            "key".to_owned(),
            Value::String(format!("{user_id}:{now_iso}")),
        );
        receipt.insert("user_id".to_owned(), Value::from(user_id));
        receipt.insert(
            "value".to_owned(),
            json!({
                "releasedAt": now_iso,
                "count": count,
                "summary": summary,
                "ownerMessage": released.get("owner_message").cloned().unwrap_or(Value::Null),
                "routerNotice": released.get("router_notice").cloned().unwrap_or(Value::Null),
                "outboxKey": released.get("outbox_key").cloned().unwrap_or(Value::Null),
            }),
        );
        let user_scope = user_id.to_string();
        let (receipt, cmd_id) = scheduled_task_command_id(
            "record.put",
            user_id,
            "proactive.quiet-release",
            &user_scope,
            now_iso,
            receipt,
        );
        if let Err(err) = routes.command("record.put", receipt, Some(cmd_id)).await {
            return (
                false,
                format!(
                    "Quiet-hours release failed to persist receipt: {}",
                    err.message
                ),
            );
        }
        if let Some(owner_msg) = released
            .get("owner_message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _delivered =
                crate::routes::channels::owner_progress::deliver_quiet_release_to_command_chats(
                    routes,
                    user_id,
                    now_iso,
                    now_unix_ms,
                    owner_msg,
                    released.get("outbox_key").and_then(Value::as_str),
                )
                .await;
        }
    }
    (true, format!("Quiet-hours release: {summary}"))
}

pub(super) async fn run_provider_probe_daily_task(
    routes: &NativeRoutes,
    user_id: i64,
    now_iso: &str,
) -> (bool, String) {
    let boundary = crate::routes::model_routing::model_routing_boundary(user_id, "");
    let routing_val = match routes.query("model_routing.get", boundary.clone()).await {
        Ok(val) => val,
        Err(err) => {
            return (
                false,
                format!(
                    "Provider probe failed to read model routing: {}",
                    err.message
                ),
            );
        }
    };
    let secrets_count = match routes.query("model_routing.secret.list", boundary).await {
        Ok(Value::Array(arr)) => arr.len(),
        Ok(Value::Object(obj)) => obj
            .get("items")
            .or_else(|| obj.get("secrets"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        _ => 0,
    };
    let doc = routing_val
        .get("document")
        .and_then(Value::as_object)
        .or_else(|| routing_val.as_object());
    let providers = doc
        .and_then(|d| d.get("providers"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let deployments = doc
        .and_then(|d| d.get("deployments"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let enabled_providers = providers
        .iter()
        .filter(|p| p.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .count();
    let enabled_deployments = deployments
        .iter()
        .filter(|d| d.get("enabled").and_then(Value::as_bool).unwrap_or(true))
        .count();
    let probe_receipt = json!({
        "probedAt": now_iso,
        "providersTotal": providers.len(),
        "providersEnabled": enabled_providers,
        "deploymentsTotal": deployments.len(),
        "deploymentsEnabled": enabled_deployments,
        "storedSecrets": secrets_count,
        "healthScopeSample": tofu_model_routing::health::classify_failure(None, "connection_error"),
    });
    let mut put = Map::new();
    put.insert(
        "namespace".to_owned(),
        Value::String("model_routing.probe_audit.v1".to_owned()),
    );
    put.insert("key".to_owned(), Value::String(format!("{user_id}:latest")));
    put.insert("user_id".to_owned(), Value::from(user_id));
    put.insert("value".to_owned(), probe_receipt);
    let user_scope = user_id.to_string();
    let (put, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "provider.probe.daily",
        &user_scope,
        now_iso,
        put,
    );
    if let Err(err) = routes.command("record.put", put, Some(cmd_id)).await {
        return (
            false,
            format!(
                "Provider health audit failed to persist receipt: {}",
                err.message
            ),
        );
    }
    (
        true,
        format!(
            "Provider health audit completed: {enabled_providers}/{} provider(s), {enabled_deployments}/{} deployment(s), {secrets_count} stored secret(s)",
            providers.len(),
            deployments.len()
        ),
    )
}

pub(super) async fn run_model_intelligence_daily_task(
    routes: &NativeRoutes,
    user_id: i64,
) -> (bool, String) {
    let receipt = crate::routes::model_intelligence::run_scheduled_model_intelligence_refresh(
        routes, user_id,
    )
    .await;
    let models_checked = receipt
        .get("models_checked")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let applied_count = receipt
        .get("pricing_applied")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let openrouter_status = receipt
        .get("openrouter_status")
        .and_then(Value::as_str)
        .unwrap_or("unavailable");
    let aa_status = receipt
        .get("aa_status")
        .and_then(Value::as_str)
        .unwrap_or("no_key");
    (
        true,
        format!(
            "Model intelligence refresh completed: {models_checked} model(s), {applied_count} pricing update(s) applied, openrouter={openrouter_status}, aa={aa_status}"
        ),
    )
}

pub(super) async fn run_daily_optimizer_task(
    routes: &NativeRoutes,
    user_id: i64,
    now_iso: &str,
) -> (bool, String) {
    let metrics_observed = routes.query("system.metrics", Map::new()).await.is_ok();
    let bindings = record_list_all(
        routes,
        user_id,
        "project.coordination.binding.v1",
        &format!("{user_id}:"),
    )
    .await;
    let project_paths: Vec<std::path::PathBuf> = bindings
        .into_iter()
        .filter_map(|row| {
            row.get("value")
                .and_then(|v| v.get("projectPath").or_else(|| v.get("project_path")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(std::path::PathBuf::from)
        })
        .filter(|p| p.is_dir())
        .collect();
    let (projects_checked, memory_items_total, adopted_legacy) = crate::spawn_blocking(move || {
        let mut checked = 0usize;
        let mut total_items = 0usize;
        let mut adopted = 0usize;
        for dir in project_paths {
            let store = tofu_memory::project_memory::ProjectMemoryStore::new(&dir);
            if let Ok(report) = store.adopt_legacy_flat_memories() {
                adopted += report.adopted_ids.len();
            }
            if let Ok(snap) = store.snapshot(false) {
                checked += 1;
                total_items += snap.items.len();
            }
        }
        (checked, total_items, adopted)
    })
    .await
    .unwrap_or((0, 0, 0));

    let mut put = Map::new();
    put.insert(
        "namespace".to_owned(),
        Value::String("system.daily_optimizer.v1".to_owned()),
    );
    put.insert("key".to_owned(), Value::String(format!("{user_id}:latest")));
    put.insert("user_id".to_owned(), Value::from(user_id));
    put.insert(
        "value".to_owned(),
        json!({
            "ranAt": now_iso,
            "metricsObserved": metrics_observed,
            "projectsChecked": projects_checked,
            "memoryItemsTotal": memory_items_total,
            "legacyAdopted": adopted_legacy,
        }),
    );
    let user_scope = user_id.to_string();
    let (put, cmd_id) = scheduled_task_command_id(
        "record.put",
        user_id,
        "daily.optimizer",
        &user_scope,
        now_iso,
        put,
    );
    if let Err(err) = routes.command("record.put", put, Some(cmd_id)).await {
        return (
            false,
            format!("Daily optimizer failed to persist receipt: {}", err.message),
        );
    }
    (
        true,
        format!(
            "Daily optimizer hygiene completed: {projects_checked} project(s) audited, {memory_items_total} memory item(s), {adopted_legacy} legacy adopted, storage_metrics={metrics_observed}"
        ),
    )
}
