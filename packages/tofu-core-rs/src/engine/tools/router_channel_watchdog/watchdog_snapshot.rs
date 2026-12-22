use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::engine::tools::coordination_runtime::{
    job_conversation_id, list_active_conversation_jobs, list_owned_assignments, now_iso,
    project_dispatch_get, project_dispatch_list, project_dispatch_projects, read_conversation_doc,
    record_get, record_list_all, sha256_hex, CoordinationContext, COORDINATION_BINDING_NAMESPACE,
    QUESTIONS_NAMESPACE,
};
use crate::engine::tools::storage_tools::format_utc_iso8601;
use crate::engine::types::ToolRun;

use super::*;

pub(super) fn format_once_schedule_utc(unix_ms: u64) -> String {
    let iso = format_utc_iso8601((unix_ms / 1000) as i64);
    let date_hm = iso.get(..16).unwrap_or(&iso).replace('T', " ");
    format!("once:{date_hm}")
}

pub(super) fn parse_iso_utc_to_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let s = trimmed
        .strip_suffix('Z')
        .or_else(|| trimmed.strip_suffix("+00:00"))
        .or_else(|| trimmed.strip_suffix("-00:00"))
        .unwrap_or(trimmed);
    let (date, time) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let mut d_parts = date.split('-');
    let year: i64 = d_parts.next()?.parse().ok()?;
    let month: i64 = d_parts.next()?.parse().ok()?;
    let day: i64 = d_parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (time_no_frac, millis): (&str, u64) = match time.split_once('.') {
        Some((t, frac)) => {
            let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
            let ms = match digits.len() {
                0 => 0,
                1 => digits.parse::<u64>().unwrap_or(0) * 100,
                2 => digits.parse::<u64>().unwrap_or(0) * 10,
                _ => digits[..3].parse::<u64>().unwrap_or(0),
            };
            (t, ms)
        }
        None => (time, 0),
    };
    let mut t_parts = time_no_frac.split(':');
    let hour: i64 = t_parts.next()?.parse().ok()?;
    let minute: i64 = t_parts.next()?.parse().ok()?;
    let second: i64 = t_parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second;
    u64::try_from(secs)
        .ok()
        .map(|v| v.saturating_mul(1000).saturating_add(millis))
}

pub(super) fn parse_timestamp_value_to_ms(value: Option<&Value>) -> Option<u64> {
    let val = value?;
    if let Some(n) = val.as_u64() {
        return if n == 0 {
            None
        } else if n < 1_000_000_000_000 {
            Some(n.saturating_mul(1000))
        } else {
            Some(n)
        };
    }
    if let Some(f) = val.as_f64() {
        if f > 0.0 && f.is_finite() {
            return Some(if f < 1_000_000_000_000.0 {
                (f * 1000.0) as u64
            } else {
                f as u64
            });
        }
    }
    val.as_str().and_then(parse_iso_utc_to_ms)
}

pub(super) fn signal_last_seen_ms(val: &Value) -> u64 {
    parse_timestamp_value_to_ms(val.get("last_seen_ms"))
        .or_else(|| parse_timestamp_value_to_ms(val.get("updatedAtMs")))
        .or_else(|| parse_timestamp_value_to_ms(val.get("createdAtMs")))
        .or_else(|| parse_timestamp_value_to_ms(val.get("last_seen_at")))
        .or_else(|| parse_timestamp_value_to_ms(val.get("updated_at")))
        .or_else(|| parse_timestamp_value_to_ms(val.get("created_at")))
        .unwrap_or(0)
}

pub(super) fn signal_conversation_id(val: &Value) -> Option<&str> {
    val.get("conversation_id")
        .or_else(|| val.get("conversationId"))
        .or_else(|| val.get("targetConversationId"))
        .or_else(|| val.get("sourceConversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn is_conversation_turn_fault_signal(val: &Value) -> bool {
    let kind = val
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "turn_failure"
            | "embedded_turn_failure"
            | "attempt_failure"
            | "turn_failed"
            | "provider_failure"
    ) {
        return true;
    }
    // Never auto-close channel-wide outbox/account faults on an unrelated turn success.
    if kind.contains("outbox") || kind.contains("channel") || kind.contains("storage") {
        return false;
    }
    let code = val
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if code.contains("outbox") || code.contains("channel") || code.contains("storage") {
        return false;
    }
    kind.is_empty() || kind.contains("turn") || kind.contains("attempt")
}

pub(super) fn compact_signal_projection(val: &Value) -> Value {
    let mut obj = Map::new();
    for key in [
        "id",
        "signalId",
        "kind",
        "conversation_id",
        "conversationId",
        "code",
        "status",
        "occurrences",
        "last_seen_at",
        "last_seen_ms",
        "summary",
        "detail",
        "namespace",
    ] {
        if let Some(v) = val.get(key).filter(|v| !v.is_null()) {
            obj.insert(key.to_owned(), v.clone());
        }
    }
    Value::Object(obj)
}

pub(in crate::engine::tools) fn tool_watchdog_snapshot(cc: &CoordinationContext<'_>) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let bindings = record_list_all(
        cc.storage.client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
    )
    .unwrap_or_default();
    let workers = list_owned_assignments(cc.storage.client, owner).unwrap_or_default();
    let live_signals = record_list_all(
        cc.storage.client,
        owner,
        WATCHDOG_SIGNALS_NAMESPACE,
        Some("sig:"),
    )
    .unwrap_or_default();
    let legacy_open_signals = record_list_all(
        cc.storage.client,
        owner,
        WATCHDOG_OPEN_SIGNALS_NAMESPACE,
        Some(&format!("{owner}:")),
    )
    .unwrap_or_default();
    let active_jobs = match list_active_conversation_jobs(cc.storage.client, owner, None) {
        Ok(jobs) => jobs,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error querying active conversation jobs: {err}"),
                is_error: true,
            };
        }
    };

    // Query real `project.dispatch` heads + active `task_nodes` (NOT dead `project.dispatch.v1`).
    let mut dag_heads = Vec::new();
    let mut dag_nodes = Vec::new();
    if let Ok(project_heads) = project_dispatch_projects(cc.storage.client, owner, 64) {
        for head_row in project_heads {
            let val = &head_row["value"];
            let proj = val["projectPath"].as_str().unwrap_or("").to_owned();
            if proj.is_empty() {
                continue;
            }
            dag_heads.push(json!({
                "project_path": proj,
                "version": head_row.get("version"),
                "state": val.get("state").cloned().unwrap_or(Value::Null),
            }));
            if let Ok(node_rows) =
                project_dispatch_list(cc.storage.client, owner, &proj, "task_nodes", None, 64)
            {
                for nr in node_rows {
                    let raw_key = nr["key"].as_str().unwrap_or("");
                    let Some(node_id) = raw_key.rsplit(':').next().filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    if let Ok(doc) =
                        project_dispatch_get(cc.storage.client, owner, &proj, "task_nodes", node_id)
                    {
                        if let Some(mut node_val) =
                            doc.get("value").filter(|v| v.is_object()).cloned()
                        {
                            if let Some(obj) = node_val.as_object_mut() {
                                obj.entry("project_path".to_owned())
                                    .or_insert_with(|| json!(proj));
                            }
                            dag_nodes.push(node_val);
                        }
                    }
                }
            }
        }
    }

    // Query real `channels.v1` account status + active/failed/unknown outbox items.
    let mut channel_accounts = Vec::new();
    if let Ok(acc_rows) = record_list_all(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&format!("u{owner}/account/")),
    ) {
        for row in acc_rows {
            let key = row["key"].as_str().unwrap_or("");
            let channel = key
                .strip_prefix(&format!("u{owner}/account/"))
                .unwrap_or(key);
            let val = &row["value"];
            channel_accounts.push(json!({
                "channel": channel,
                "enabled": val.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                "commandChat": val.get("commandChat").cloned().unwrap_or(Value::Null),
                "status": val.get("status").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    let mut outbox_active = Vec::new();
    let mut outbox_issues = Vec::new();
    if let Ok(active_rows) = record_list_all(
        cc.storage.client,
        owner,
        CHANNELS_NAMESPACE,
        Some(&format!("u{owner}/outbox-active/")),
    ) {
        for row in active_rows {
            let Some(item_id) = row["value"]["itemId"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if let Ok(item_row) = record_get(
                cc.storage.client,
                owner,
                CHANNELS_NAMESPACE,
                &format!("u{owner}/outbox/{item_id}"),
            ) {
                if let Some(item) = item_row.get("value").filter(|v| v.is_object()) {
                    let st = item["state"].as_str().unwrap_or("");
                    let summary = json!({
                        "id": item_id,
                        "thread": item["thread"],
                        "state": st,
                        "error": item["error"],
                        "updatedAtMs": item["updatedAtMs"],
                    });
                    if matches!(st, "failed" | "unknown") {
                        outbox_issues.push(summary.clone());
                    }
                    outbox_active.push(summary);
                }
            }
        }
    }

    let mut seen_signal_ids = std::collections::HashSet::new();
    let mut open_signals: Vec<Value> = Vec::new();
    for r in live_signals {
        let Some(val) = r.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        if val["status"].as_str() == Some("resolved") {
            continue;
        }
        if signal_conversation_id(val)
            .is_some_and(tofu_channels_router::router::watchdog::is_ephemeral_probe_conversation_id)
        {
            continue;
        }
        let id = val
            .get("id")
            .or_else(|| val.get("signalId"))
            .and_then(Value::as_str)
            .or_else(|| r.get("key").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        if !id.is_empty() && seen_signal_ids.insert(id) {
            open_signals.push(val.clone());
        }
    }
    for r in legacy_open_signals {
        let Some(val) = r.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        let owner_ok = val
            .get("owner")
            .and_then(Value::as_u64)
            .is_none_or(|o| o == owner);
        if !owner_ok || val["status"].as_str() == Some("resolved") {
            continue;
        }
        if signal_conversation_id(val)
            .is_some_and(tofu_channels_router::router::watchdog::is_ephemeral_probe_conversation_id)
        {
            continue;
        }
        let id = val
            .get("signalId")
            .or_else(|| val.get("id"))
            .and_then(Value::as_str)
            .or_else(|| r.get("key").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        if !id.is_empty() && seen_signal_ids.insert(id) {
            let mut enriched = val.clone();
            if let Some(obj) = enriched.as_object_mut() {
                obj.entry("storageKey".to_owned())
                    .or_insert_with(|| r["key"].clone());
                obj.entry("namespace".to_owned())
                    .or_insert_with(|| json!(WATCHDOG_OPEN_SIGNALS_NAMESPACE));
            }
            open_signals.push(enriched);
        }
    }
    open_signals.sort_by_key(|a| std::cmp::Reverse(signal_last_seen_ms(a)));
    let newest_signal_ms = open_signals.first().map(signal_last_seen_ms).unwrap_or(0);
    let newest_signal_at = open_signals
        .first()
        .and_then(|s| {
            s.get("last_seen_at")
                .or_else(|| s.get("updated_at"))
                .or_else(|| s.get("created_at"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned);
    let mut by_kind_code: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let mut by_conv: std::collections::BTreeMap<
        String,
        (usize, std::collections::BTreeSet<String>),
    > = std::collections::BTreeMap::new();
    for sig in &open_signals {
        let kind = sig.get("kind").and_then(Value::as_str).unwrap_or("signal");
        let code = sig.get("code").and_then(Value::as_str).unwrap_or("unknown");
        *by_kind_code.entry(format!("{kind}:{code}")).or_insert(0) += 1;
        if let Some(conv) = signal_conversation_id(sig) {
            let entry = by_conv
                .entry(conv.to_owned())
                .or_insert_with(|| (0, std::collections::BTreeSet::new()));
            entry.0 += 1;
            entry.1.insert(code.to_owned());
        }
    }
    let by_conversation: Vec<Value> = by_conv
        .into_iter()
        .map(|(conv, (count, codes))| {
            json!({
                "conversation_id": conv,
                "count": count,
                "codes": codes.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();
    let open_signals_summary = json!({
        "total": open_signals.len(),
        "newest_last_seen_ms": newest_signal_ms,
        "newest_last_seen_at": newest_signal_at,
        "by_kind_code": by_kind_code,
        "by_conversation": by_conversation,
    });
    let compact_open_signals: Vec<Value> =
        open_signals.iter().map(compact_signal_projection).collect();
    let active_workers: Vec<Value> = workers
        .iter()
        .map(|(_, doc, _)| doc.clone())
        .filter(|w| matches!(w["status"].as_str(), Some("running" | "pending")))
        .collect();

    let board_ns = tofu_contracts::coordinator_board::namespace();
    let question_rows = record_list_all(
        cc.storage.client,
        owner,
        QUESTIONS_NAMESPACE,
        Some(&format!("{owner}:")),
    )
    .unwrap_or_default();
    let mut open_questions_by_conv: HashMap<String, HashSet<String>> = HashMap::new();
    for qrow in question_rows {
        let Some(val) = qrow.get("value").and_then(Value::as_object) else {
            continue;
        };
        if val
            .get("owner")
            .and_then(Value::as_u64)
            .is_some_and(|o| o != owner)
        {
            continue;
        }
        let is_closed = val
            .get("answeredAt")
            .is_some_and(|v| !v.is_null() && *v != json!(false) && *v != json!(0))
            || val
                .get("withdrawnAt")
                .is_some_and(|v| !v.is_null() && *v != json!(false) && *v != json!(0))
            || val
                .get("defaultAcceptedAt")
                .is_some_and(|v| !v.is_null() && *v != json!(false) && *v != json!(0))
            || val
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| !matches!(s, "open" | "pending"));
        if is_closed {
            continue;
        }
        let Some(cid) = val
            .get("coordinatorId")
            .or_else(|| val.get("conversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let entry = open_questions_by_conv.entry(cid.to_owned()).or_default();
        for field in ["guidanceId", "questionId"] {
            if let Some(id) = val
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry.insert(id.to_owned());
            }
        }
    }
    let mut boards_summary = Vec::new();
    let leads: Vec<Value> = bindings
        .into_iter()
        .filter_map(|r| {
            let v = r.get("value")?;
            let conv_id = v["conversationId"].as_str()?;
            let proj = v["projectPath"].as_str()?;
            if conv_id.is_empty() || proj.is_empty() {
                return None;
            }
            let running = active_jobs
                .iter()
                .any(|j| job_conversation_id(j) == Some(conv_id));
            let lead_last_active_ms =
                read_conversation_doc(cc.storage.client, owner, conv_id, false)
                    .ok()
                    .and_then(|doc| {
                        parse_timestamp_value_to_ms(doc.pointer("/metadata/updated_at"))
                            .or_else(|| {
                                parse_timestamp_value_to_ms(doc.pointer("/metadata/updatedAt"))
                            })
                            .or_else(|| {
                                parse_timestamp_value_to_ms(doc.pointer("/metadata/updatedAtMs"))
                            })
                            .or_else(|| parse_timestamp_value_to_ms(doc.get("updated_at")))
                            .or_else(|| parse_timestamp_value_to_ms(doc.get("updatedAt")))
                            .or_else(|| parse_timestamp_value_to_ms(doc.get("updatedAtMs")))
                    })
                    .unwrap_or(0);
            let mut historical_unreviewed = 0usize;
            let mut actionable_unreviewed = 0usize;
            for (_, w, _) in &workers {
                if w["parent_conversation_id"].as_str() != Some(conv_id)
                    || !matches!(w["status"].as_str(), Some("completed" | "failed"))
                    || !w["review_status"].is_null()
                {
                    continue;
                }
                historical_unreviewed += 1;
                let completed_ms = parse_timestamp_value_to_ms(w.get("completed_at"))
                    .or_else(|| parse_timestamp_value_to_ms(w.get("updated_at")))
                    .unwrap_or(0);
                // A completed/failed worker is actionable only if it finished after
                // the lead's last activity (meaning the lead has not yet consumed
                // its settlement wake), or when lead activity is unknown.
                if lead_last_active_ms == 0 || completed_ms > lead_last_active_ms {
                    actionable_unreviewed += 1;
                }
            }
            let mut running_workers_for_lead = 0usize;
            let mut orphaned_workers_for_lead = 0usize;
            let mut live_assignment_ids: HashSet<String> = HashSet::new();
            let mut dependency_phases: HashMap<String, String> = HashMap::new();
            for (_, w, _) in &workers {
                if w["parent_conversation_id"].as_str() != Some(conv_id) {
                    continue;
                }
                let aid = w["assignment_id"].as_str().unwrap_or("").trim();
                let st = w["status"].as_str().unwrap_or("");
                if !matches!(st, "running" | "pending") {
                    if !aid.is_empty() {
                        let phase = if st == "completed" {
                            if w.get("landed").and_then(Value::as_bool) == Some(true)
                                || w.get("review_status").and_then(Value::as_str)
                                    == Some("accepted")
                            {
                                "delivered"
                            } else {
                                "awaiting_review"
                            }
                        } else {
                            "ended"
                        };
                        dependency_phases.insert(aid.to_owned(), phase.to_owned());
                    }
                    continue;
                }
                let w_conv = w["worker_conversation_id"].as_str().unwrap_or("");
                let w_task = w["task_id"].as_str().unwrap_or("");
                let has_live_job = active_jobs.iter().any(|job| {
                    let j_task = job["taskId"]
                        .as_str()
                        .or_else(|| job["task_id"].as_str())
                        .unwrap_or("");
                    let j_conv = job["conversationId"]
                        .as_str()
                        .or_else(|| job["conversation_id"].as_str())
                        .or_else(|| job["payload"]["conversationId"].as_str())
                        .unwrap_or("");
                    (!w_task.is_empty() && j_task == w_task)
                        || (!w_conv.is_empty() && j_conv == w_conv)
                });
                if has_live_job {
                    running_workers_for_lead += 1;
                    if !aid.is_empty() {
                        live_assignment_ids.insert(aid.to_owned());
                        dependency_phases.insert(aid.to_owned(), "active".to_owned());
                    }
                } else {
                    orphaned_workers_for_lead += 1;
                    if !aid.is_empty() {
                        dependency_phases.insert(aid.to_owned(), "orphaned".to_owned());
                    }
                }
            }

            // Read real `project.coordinator.progress.v1` board and classify
            // every open row through the canonical `tofu_turn_lifecycle::progress`
            // wait diagnostics classifier (eliminating split-brain).
            let board_key = tofu_contracts::coordinator_report::head_key(owner, proj, |s| {
                sha256_hex(s.as_bytes())
            });
            let mut board_in_progress = 0usize;
            let mut board_diag = tofu_turn_lifecycle::progress::WaitDiagnostics::default();
            if let Ok(board_row) = record_get(cc.storage.client, owner, board_ns, &board_key) {
                let board_val = board_row["value"]
                    .get("board")
                    .filter(|v| v.is_object())
                    .unwrap_or(&board_row["value"]);
                let tasks_opt = board_val.get("tasks").and_then(Value::as_array);
                if let Some(tasks) = tasks_opt {
                    let task_keys: Vec<String> = board_row["value"]
                        .get("taskKeys")
                        .and_then(Value::as_array)
                        .filter(|arr| arr.len() == tasks.len())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_else(|| (0..tasks.len()).map(|i| format!("row-{i}")).collect());
                    let empty_q = HashSet::new();
                    let active_q = open_questions_by_conv.get(conv_id).unwrap_or(&empty_q);
                    let evidence_rows =
                        tofu_turn_lifecycle::progress::build_board_evidence_rows_with_dependencies(
                            board_val,
                            &task_keys,
                            &live_assignment_ids,
                            active_q,
                            Some(&dependency_phases),
                        );
                    board_diag = tofu_turn_lifecycle::progress::summarize_wait_diagnostics(
                        tasks,
                        Some(&evidence_rows),
                        Some(active_q),
                        Some(&live_assignment_ids),
                        Some(&dependency_phases),
                    );
                    for t in tasks {
                        if t["status"].as_str() == Some("in_progress") {
                            board_in_progress += 1;
                        }
                    }
                    boards_summary.push(json!({
                        "project_path": proj,
                        "conversation_id": conv_id,
                        "total_tasks": tasks.len(),
                        "in_progress": board_in_progress,
                        "ready": board_diag.ready_to_dispatch,
                        "ready_to_dispatch": board_diag.ready_to_dispatch,
                        "dangling_decision": board_diag.dangling_decision,
                        "orphaned_dispatch": board_diag.orphaned_dispatch,
                        "recheckable_external_wait": board_diag.external_resource,
                        "owner_decision": board_diag.owner_decision,
                        "owner_action": board_diag.owner_action,
                        "terminal_limit": board_diag.terminal_limit,
                        "unverified_in_progress": board_diag.unverified_in_progress,
                        "dependency": board_diag.dependency,
                        "live_workers": running_workers_for_lead,
                        "orphaned_workers": orphaned_workers_for_lead,
                    }));
                }
            }
            let queued_items = cc
                .storage
                .client
                .query(
                    "queue.list",
                    json!({"user_id": owner, "conv_id": conv_id}).as_object(),
                    None,
                    None,
                )
                .ok()
                .and_then(|val| val.as_array().map(Vec::len))
                .unwrap_or(0);
            let stalled_board = orphaned_workers_for_lead > 0
                || (running_workers_for_lead == 0
                    && (board_diag.ready_to_dispatch > 0
                        || board_diag.dangling_decision > 0
                        || board_diag.orphaned_dispatch > 0
                        || board_diag.unverified_in_progress > 0));
            let stalled = !running
                && (queued_items > 0
                    || orphaned_workers_for_lead > 0
                    || (running_workers_for_lead == 0
                        && (actionable_unreviewed > 0 || stalled_board)));
            Some(json!({
                "project_path": proj,
                "conversation_id": conv_id,
                "running": running,
                "running_workers": running_workers_for_lead,
                "orphaned_workers": orphaned_workers_for_lead,
                "unreviewed_worker_results": actionable_unreviewed,
                "historical_unreviewed_worker_results": historical_unreviewed,
                "queued_items": queued_items,
                "board_in_progress_tasks": board_in_progress,
                "board_ready_tasks": board_diag.ready_to_dispatch,
                "board_wait_diagnostics": {
                    "ready_to_dispatch": board_diag.ready_to_dispatch,
                    "dangling_decision": board_diag.dangling_decision,
                    "orphaned_dispatch": board_diag.orphaned_dispatch,
                    "recheckable_external_wait": board_diag.external_resource,
                    "owner_decision": board_diag.owner_decision,
                    "owner_action": board_diag.owner_action,
                    "terminal_limit": board_diag.terminal_limit,
                    "unverified_in_progress": board_diag.unverified_in_progress,
                },
                "stalled": stalled,
            }))
        })
        .collect();

    ToolRun::Finished {
        output: json!({
            "captured_at": now_iso(),
            "leads": leads,
            "boards": boards_summary,
            "active_workers": active_workers,
            "dag_heads": dag_heads,
            "dag_task_nodes": dag_nodes,
            "active_jobs_count": active_jobs.len(),
            "active_jobs": active_jobs,
            "channels": {
                "accounts": channel_accounts,
                "outbox_active": outbox_active,
                "outbox_issues": outbox_issues,
            },
            "open_signals_summary": open_signals_summary,
            "open_signals": compact_open_signals,
        })
        .to_string(),
        is_error: false,
    }
}
