use serde_json::{json, Value};

use crate::engine::tools::coordination_runtime::{
    now_iso, now_unix_ms, record_get, record_list_all, record_put, sha256_hex, short_id,
    CoordinationContext,
};
use crate::engine::types::ToolRun;

use super::watchdog_snapshot::*;
use super::*;

pub(in crate::engine::tools) fn tool_watchdog_resolve_signals(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let ids: Vec<String> = args
        .get("signal_ids")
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
    let filter_conv = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_code = args
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_kind = args
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_before_ms = args
        .get("before_iso")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            parse_iso_utc_to_ms(raw).ok_or_else(|| format!("Invalid before_iso timestamp: {raw}"))
        })
        .transpose();
    let filter_before_ms = match filter_before_ms {
        Ok(v) => v,
        Err(msg) => {
            return ToolRun::Finished {
                output: json!({"ok": false, "error": "invalid_before_iso", "detail": msg})
                    .to_string(),
                is_error: true,
            };
        }
    };
    let has_filter = filter_conv.is_some()
        || filter_code.is_some()
        || filter_kind.is_some()
        || filter_before_ms.is_some();
    if ids.is_empty() && !has_filter {
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "missing_signal_selector",
                "detail": "Provide non-empty signal_ids or at least one filter (conversation_id, code, kind, before_iso).",
            })
            .to_string(),
            is_error: true,
        };
    }
    let resolution = args
        .get("resolution")
        .and_then(Value::as_str)
        .unwrap_or("resolved");
    let mut resolved = Vec::new();
    let mut resolved_set = std::collections::HashSet::new();
    for id in ids {
        let mut closed_any = false;
        // 1. Resolve in `watchdog.signals.v1` (accept both bare `sig:...` key and raw id).
        let live_candidates: Vec<String> = if id.starts_with("sig:") {
            vec![id.clone()]
        } else {
            vec![id.clone(), format!("sig:{id}")]
        };
        for key in live_candidates {
            if let Ok(row) = record_get(cc.storage.client, owner, WATCHDOG_SIGNALS_NAMESPACE, &key)
            {
                if row.get("value").is_some_and(Value::is_object) {
                    let mut doc = row["value"].clone();
                    doc["status"] = json!("resolved");
                    doc["resolution"] = json!(resolution);
                    doc["resolved_at"] = json!(now_iso());
                    if record_put(
                        cc.storage.client,
                        owner,
                        WATCHDOG_SIGNALS_NAMESPACE,
                        &key,
                        doc,
                        row.get("version").and_then(Value::as_u64),
                        &cc.storage.cmd_id(&format!("wd-resolve:{key}")),
                    )
                    .is_ok()
                    {
                        closed_any = true;
                    }
                }
            }
        }
        // 2. Also resolve in `router.watchdog.open.v1` so every signal counted
        // by `count_open_watchdog_signals` can be closed cleanly.
        let open_candidates: Vec<String> = {
            let mut v = vec![owner_prefixed_key(owner, &id)];
            if v[0] != id {
                v.push(id.clone());
            }
            v
        };
        for key in open_candidates {
            if let Ok(row) = record_get(
                cc.storage.client,
                owner,
                WATCHDOG_OPEN_SIGNALS_NAMESPACE,
                &key,
            ) {
                if row.get("value").is_some_and(Value::is_object) {
                    let mut doc = row["value"].clone();
                    doc["status"] = json!("resolved");
                    doc["resolution"] = json!(resolution);
                    doc["resolved_at"] = json!(now_iso());
                    if record_put(
                        cc.storage.client,
                        owner,
                        WATCHDOG_OPEN_SIGNALS_NAMESPACE,
                        &key,
                        doc,
                        row.get("version").and_then(Value::as_u64),
                        &cc.storage.cmd_id(&format!("wd-resolve-open:{key}")),
                    )
                    .is_ok()
                    {
                        closed_any = true;
                    }
                }
            }
        }
        if closed_any && resolved_set.insert(id.clone()) {
            resolved.push(id);
        }
    }

    if has_filter {
        let matches_filter = |val: &Value| -> bool {
            if val["status"].as_str() == Some("resolved") {
                return false;
            }
            if let Some(conv) = filter_conv {
                if signal_conversation_id(val) != Some(conv) {
                    return false;
                }
            }
            if let Some(code) = filter_code {
                if val.get("code").and_then(Value::as_str) != Some(code) {
                    return false;
                }
            }
            if let Some(kind) = filter_kind {
                if val.get("kind").and_then(Value::as_str) != Some(kind) {
                    return false;
                }
            }
            if let Some(before_ms) = filter_before_ms {
                let seen_ms = signal_last_seen_ms(val);
                if seen_ms == 0 || seen_ms > before_ms {
                    return false;
                }
            }
            true
        };
        let namespaces = [
            (
                WATCHDOG_SIGNALS_NAMESPACE,
                "sig:".to_owned(),
                "wd-resolve-batch",
            ),
            (
                WATCHDOG_OPEN_SIGNALS_NAMESPACE,
                format!("{owner}:"),
                "wd-resolve-open-batch",
            ),
        ];
        for (ns, prefix, cmd_prefix) in namespaces {
            if let Ok(rows) = record_list_all(cc.storage.client, owner, ns, Some(&prefix)) {
                for row in rows {
                    let Some(val) = row.get("value").filter(|v| v.is_object()) else {
                        continue;
                    };
                    if ns == WATCHDOG_OPEN_SIGNALS_NAMESPACE
                        && val
                            .get("owner")
                            .and_then(Value::as_u64)
                            .is_some_and(|o| o != owner)
                    {
                        continue;
                    }
                    if !matches_filter(val) {
                        continue;
                    }
                    let Some(key) = row
                        .get("key")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let sig_id = val
                        .get("id")
                        .or_else(|| val.get("signalId"))
                        .and_then(Value::as_str)
                        .unwrap_or(key)
                        .to_owned();
                    let mut doc = val.clone();
                    doc["status"] = json!("resolved");
                    doc["resolution"] = json!(resolution);
                    doc["resolved_at"] = json!(now_iso());
                    if record_put(
                        cc.storage.client,
                        owner,
                        ns,
                        key,
                        doc,
                        row.get("version").and_then(Value::as_u64),
                        &cc.storage.cmd_id(&format!("{cmd_prefix}:{key}")),
                    )
                    .is_ok()
                        && resolved_set.insert(sig_id.clone())
                    {
                        resolved.push(sig_id);
                    }
                }
            }
        }
    }

    ToolRun::Finished {
        output: json!({"ok": true, "resolved_count": resolved.len(), "resolved": resolved})
            .to_string(),
        is_error: false,
    }
}

pub(in crate::engine::tools) fn tool_watchdog_schedule_recheck(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let delay_min = args
        .get("delay_minutes")
        .or_else(|| args.get("after_minutes"))
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 1440);
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("watchdog recheck");
    let idempotency_key = args
        .get("idempotency_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let now_ms = now_unix_ms();
    // Round up onto a clean future UTC minute so `once:YYYY-MM-DD HH:MM` is strictly > now.
    let due_at_ms = ((now_ms / 60_000) + delay_min.max(1) + 1) * 60_000;

    // Deduplicate against already-armed rechecks for this Watchdog conversation:
    // 1. Exact `idempotency_key` replay returns the prior recheck without re-arming.
    // 2. An already-pending future recheck (`due_at_ms > now_ms`) that fires at or
    //    before the requested `due_at_ms` (or carries the same reason) already wakes
    //    this exact Watchdog conversation, preventing stacked wake storms.
    if let Ok(existing_rows) = record_list_all(
        cc.storage.client,
        owner,
        WATCHDOG_RECHECKS_NAMESPACE,
        Some(&format!("{owner}:")),
    ) {
        let mut covering: Option<(u64, Value)> = None;
        for row in existing_rows {
            let Some(rec) = row.get("value").filter(|v| v.is_object()) else {
                continue;
            };
            if rec.get("target_conv_id").and_then(Value::as_str) != Some(cc.storage.conversation_id)
            {
                continue;
            }
            if let Some(key) = idempotency_key {
                if rec.get("idempotency_key").and_then(Value::as_str) == Some(key) {
                    return ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "scheduler_armed": true,
                            "deduplicated": true,
                            "namespace": WATCHDOG_RECHECKS_NAMESPACE,
                            "recheck": rec.clone()
                        })
                        .to_string(),
                        is_error: false,
                    };
                }
            }
            if rec.get("status").and_then(Value::as_str) != Some("scheduled") {
                continue;
            }
            let existing_due = rec.get("due_at_ms").and_then(Value::as_u64).unwrap_or(0);
            if existing_due <= now_ms {
                continue;
            }
            let same_reason = rec
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|prev| prev.eq_ignore_ascii_case(reason));
            if (same_reason || existing_due <= due_at_ms)
                && covering
                    .as_ref()
                    .is_none_or(|(best, _)| existing_due < *best)
            {
                covering = Some((existing_due, rec.clone()));
            }
        }
        if let Some((_, existing)) = covering {
            return ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "scheduler_armed": true,
                    "deduplicated": true,
                    "namespace": WATCHDOG_RECHECKS_NAMESPACE,
                    "recheck": existing
                })
                .to_string(),
                is_error: false,
            };
        }
    }

    let due_at_utc =
        crate::engine::tools::storage_tools::format_utc_iso8601((due_at_ms / 1000) as i64);
    let schedule = format!("@once:{due_at_ms}");
    let due_label = format_once_schedule_utc(due_at_ms);
    let id_seed = match idempotency_key {
        Some(key) => format!("{owner}:{}:key:{key}", cc.storage.conversation_id),
        None => format!(
            "{owner}:{}:{due_at_ms}:{reason}",
            cc.storage.conversation_id
        ),
    };
    let id = short_id("recheck", &id_seed);
    // `short_id("recheck", ..)` already prefixes `recheck-`, yielding `wd-recheck-<hex>`.
    let task_id = format!("wd-{id}");
    let command = format!(
        "[Watchdog Scheduled Recheck]\nReason: {reason}\nRun watchdog_snapshot and verify recovery."
    );
    let now_s = now_iso();
    let mut rec = json!({
        "id": id,
        "owner": owner,
        "task_id": task_id,
        "target_conv_id": cc.storage.conversation_id,
        "delay_minutes": delay_min,
        "reason": reason,
        "schedule": schedule,
        "scheduled_at": now_s,
        "due_at_ms": due_at_ms,
        "due_at_utc": due_at_utc,
        "due_at_label": due_label,
        "status": "scheduled",
    });
    if let Some(key) = idempotency_key {
        rec["idempotency_key"] = json!(key);
    }

    // Call real `scheduler.task.create` with explicit UTC epoch-ms `@once:<unix_ms>`,
    // `target_conv_id`, and `command` (timezone-safe across all host UTC offsets).
    let sched_payload = json!({
        "user_id": owner,
        "task_id": task_id,
        "name": format!("Watchdog recheck: {reason}"),
        "schedule": schedule,
        "task_type": "prompt",
        "target_conv_id": cc.storage.conversation_id,
        "source_conv_id": cc.storage.conversation_id,
        "command": command,
        "description": format!("Watchdog scheduled recheck: {reason}"),
        "max_executions": 1,
        "enabled": true,
        "created_at": now_s,
        "updated_at": now_s,
    });
    if let Err(err) = cc.storage.client.command(
        "scheduler.task.create",
        sched_payload.as_object(),
        Some(&cc.storage.cmd_id(&format!("wd-recheck-sched:{id}"))),
        None,
    ) {
        return ToolRun::Finished {
            output: format!(
                "Error arming scheduler.task.create for watchdog recheck: {}",
                err.diagnostic()
            ),
            is_error: true,
        };
    }

    // Store rechecks in dedicated `watchdog.rechecks.v1` (NEVER pollute `watchdog.signals.v1`).
    match record_put(
        cc.storage.client,
        owner,
        WATCHDOG_RECHECKS_NAMESPACE,
        &format!("{owner}:{id}"),
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("wd-recheck:{id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "scheduler_armed": true,
                "namespace": WATCHDOG_RECHECKS_NAMESPACE,
                "recheck": rec
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error storing watchdog recheck record: {err}"),
            is_error: true,
        },
    }
}

pub(in crate::engine::tools) fn tool_watchdog_message(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(conv_id) = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: watchdog_message requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let Some(message) = args
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: watchdog_message requires `message`".into(),
            is_error: true,
        };
    };
    let kind = args.get("kind").and_then(Value::as_str).unwrap_or("notice");
    let id = short_id("wdmsg", &format!("{owner}:{conv_id}:{}", now_unix_ms()));
    let rec = json!({
        "id": id,
        "owner": owner,
        "conversation_id": conv_id.trim(),
        "kind": kind,
        "message": message,
        "created_at": now_iso(),
        "status": "pending",
    });
    // Store watchdog messages in dedicated `watchdog.messages.v1` (NEVER pollute `watchdog.signals.v1`).
    match record_put(
        cc.storage.client,
        owner,
        WATCHDOG_MESSAGES_NAMESPACE,
        &format!("{owner}:msg:{id}"),
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("wd-msg:{id}")),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "namespace": WATCHDOG_MESSAGES_NAMESPACE,
                "queued": rec
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error recording watchdog message: {err}"),
            is_error: true,
        },
    }
}

// ── Live Watchdog Signal Producer & Turn-Boundary Message Drain ──────────────

/// Ephemeral automated probe / live-E2E test conversation IDs that should not
/// accumulate permanent Watchdog alert backlogs. Delegates to the single
/// canonical predicate in `tofu_channels_router::router::watchdog`.
pub(crate) fn is_ephemeral_probe_conversation_id(conversation_id: &str) -> bool {
    tofu_channels_router::router::watchdog::is_ephemeral_probe_conversation_id(conversation_id)
}

/// Emit a structured open fault signal into `watchdog.signals.v1` when a turn,
/// provider route, billing gate, or outbox delivery fails. Deduplicated by
/// `(kind, conversation_id, code)` so repeated faults update in place cleanly.
pub(crate) fn emit_watchdog_fault_signal(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    kind: &str,
    conversation_id: &str,
    code: &str,
    detail: &str,
) {
    emit_watchdog_fault_signal_with_context(
        client,
        owner,
        kind,
        conversation_id,
        code,
        detail,
        None,
        None,
    );
}

/// Emit a structured open fault signal into `watchdog.signals.v1` enriched
/// with optional `role` and `project_path` context so downstream Watchdog
/// snapshots and owner IM briefings know which project/role failed without
/// extra storage joins.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_watchdog_fault_signal_with_context(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    kind: &str,
    conversation_id: &str,
    code: &str,
    detail: &str,
    role: Option<&str>,
    project_path: Option<&str>,
) {
    if owner == 0
        || conversation_id.is_empty()
        || (matches!(kind, "turn_failure" | "embedded_turn_failure")
            && is_ephemeral_probe_conversation_id(conversation_id))
    {
        return;
    }
    let digest = &sha256_hex(format!("{owner}:{conversation_id}:{code}").as_bytes())[..16];
    let key = format!("sig:{owner}:{kind}:{digest}");
    let legacy_key = format!("sig:{kind}:{digest}");
    let current = record_get(client, owner, WATCHDOG_SIGNALS_NAMESPACE, &key)
        .ok()
        .filter(|r| r.get("value").is_some_and(Value::is_object));
    let existing = current.as_ref().cloned().or_else(|| {
        record_get(client, owner, WATCHDOG_SIGNALS_NAMESPACE, &legacy_key)
            .ok()
            .filter(|r| r.get("value").is_some_and(Value::is_object))
    });
    let prev_count = existing
        .as_ref()
        .and_then(|r| r["value"]["occurrences"].as_u64())
        .unwrap_or(0);
    let expected_ver = current.as_ref().and_then(|r| r["version"].as_u64());
    let mut doc = json!({
        "id": key,
        "owner": owner,
        "user_id": owner,
        "kind": kind,
        "conversation_id": conversation_id,
        "code": code,
        "detail": detail.chars().take(600).collect::<String>(),
        "status": "open",
        "occurrences": prev_count.saturating_add(1),
        "last_seen_at": now_iso(),
        "last_seen_ms": now_unix_ms(),
    });
    if let Some(obj) = doc.as_object_mut() {
        if let Some(r) = role.map(str::trim).filter(|s| !s.is_empty()) {
            obj.insert("role".to_owned(), json!(r));
        }
        if let Some(p) = project_path.map(str::trim).filter(|s| !s.is_empty()) {
            obj.insert("project_path".to_owned(), json!(p));
        }
    }
    let cmd_id = format!("wd-fault:{key}:{}", now_unix_ms());
    let _ = record_put(
        client,
        owner,
        WATCHDOG_SIGNALS_NAMESPACE,
        &key,
        doc,
        expected_ver,
        &cmd_id,
    );
}

/// Event-driven convergence: when a conversation subsequently completes a Turn
/// successfully, automatically resolve its open turn/attempt failure signals in
/// both `watchdog.signals.v1` and `router.watchdog.open.v1` (exact invalidation,
/// zero TTL heuristics).
pub(crate) fn auto_resolve_conversation_fault_signals(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    conversation_id: &str,
    resolution: &str,
) -> usize {
    if owner == 0 || conversation_id.is_empty() {
        return 0;
    }
    let mut closed = 0usize;
    let resolved_at = now_iso();
    let now_ms = now_unix_ms();
    let namespaces = [
        (
            WATCHDOG_SIGNALS_NAMESPACE,
            "sig:".to_owned(),
            "wd-auto-resolve",
        ),
        (
            WATCHDOG_OPEN_SIGNALS_NAMESPACE,
            format!("{owner}:"),
            "wd-auto-resolve-open",
        ),
    ];
    for (ns, prefix, cmd_prefix) in namespaces {
        let Ok(rows) = record_list_all(client, owner, ns, Some(&prefix)) else {
            continue;
        };
        for row in rows {
            let Some(val) = row.get("value").filter(|v| v.is_object()) else {
                continue;
            };
            if val["status"].as_str() == Some("resolved") {
                continue;
            }
            if ns == WATCHDOG_OPEN_SIGNALS_NAMESPACE
                && val
                    .get("owner")
                    .and_then(Value::as_u64)
                    .is_some_and(|o| o != owner)
            {
                continue;
            }
            if signal_conversation_id(val) != Some(conversation_id) {
                continue;
            }
            if !is_conversation_turn_fault_signal(val) {
                continue;
            }
            let Some(key) = row
                .get("key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let mut doc = val.clone();
            doc["status"] = json!("resolved");
            doc["resolution"] = json!(resolution);
            doc["resolved_at"] = json!(resolved_at);
            doc["resolved_by"] = json!("auto_turn_recovery");
            if record_put(
                client,
                owner,
                ns,
                key,
                doc,
                row.get("version").and_then(Value::as_u64),
                &format!("{cmd_prefix}:{key}:{now_ms}"),
            )
            .is_ok()
            {
                closed += 1;
            }
        }
    }
    closed
}

/// Record the latest completed Watchdog review watermark in `watchdog.meta.v1`
/// so periodic `router_watchdog_review` sweeps skip redundant wakes when no
/// signal has appeared or recurred since the Watchdog's last completed review.
pub(crate) fn record_watchdog_review_watermark(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    conversation_id: &str,
    turn_id: &str,
) {
    if owner == 0 || conversation_id.is_empty() {
        return;
    }
    let key = format!("{owner}:last_review");
    let existing = record_get(client, owner, WATCHDOG_META_NAMESPACE, &key).ok();
    let expected_ver = existing.as_ref().and_then(|r| r["version"].as_u64());
    let now_ms = now_unix_ms();
    let doc = json!({
        "owner": owner,
        "conversation_id": conversation_id,
        "turn_id": turn_id,
        "reviewed_at_ms": now_ms,
        "reviewed_at": now_iso(),
    });
    let _ = record_put(
        client,
        owner,
        WATCHDOG_META_NAMESPACE,
        &key,
        doc,
        expected_ver,
        &format!("wd-review-watermark:{owner}:{turn_id}:{now_ms}"),
    );
}

pub(super) fn drain_watchdog_messages_from_namespace(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    namespace: &str,
    prefix: &str,
    conversation_id: &str,
    out: &mut Vec<String>,
) {
    let Ok(rows) = record_list_all(client, owner, namespace, Some(prefix)) else {
        return;
    };
    for row in rows {
        let Some(val) = row.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        if val["status"].as_str() != Some("pending") {
            continue;
        }
        if val["conversation_id"].as_str() != Some(conversation_id) {
            continue;
        }
        let msg = val["message"].as_str().unwrap_or("").trim();
        let kind = val["kind"].as_str().unwrap_or("notice");
        let id = val["id"].as_str().unwrap_or("");
        let row_key = row["key"].as_str().unwrap_or("");
        if !msg.is_empty() {
            out.push(format!("- [{kind}] {msg}"));
        }
        if !row_key.is_empty() {
            let mut updated = val.clone();
            updated["status"] = json!("delivered");
            updated["delivered_at"] = json!(now_iso());
            let _ = record_put(
                client,
                owner,
                namespace,
                row_key,
                updated,
                row.get("version").and_then(Value::as_u64),
                &format!("wd-msg-deliver:{id}:{}", now_unix_ms()),
            );
        }
    }
}

/// Drain pending `watchdog_message` advisories queued for `conversation_id`,
/// marking them `delivered` and formatting them for Layer 4 tail injection
/// (preserving Layer 1–3 KV prefix cache invariance).
pub(crate) fn drain_pending_watchdog_messages(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    conversation_id: &str,
) -> Option<String> {
    if owner == 0 || conversation_id.is_empty() {
        return None;
    }
    let mut delivered_lines = Vec::new();
    // Primary canonical namespace `watchdog.messages.v1`.
    drain_watchdog_messages_from_namespace(
        client,
        owner,
        WATCHDOG_MESSAGES_NAMESPACE,
        &format!("{owner}:msg:"),
        conversation_id,
        &mut delivered_lines,
    );
    // Legacy read-fallback drain for any pre-migration messages in `watchdog.signals.v1`.
    drain_watchdog_messages_from_namespace(
        client,
        owner,
        WATCHDOG_SIGNALS_NAMESPACE,
        "msg:",
        conversation_id,
        &mut delivered_lines,
    );
    if delivered_lines.is_empty() {
        None
    } else {
        Some(format!(
            "<watchdog_advisory>\nNonhuman health advisories from Watchdog (informational, carries no new authority):\n{}\n</watchdog_advisory>",
            delivered_lines.join("\n")
        ))
    }
}
