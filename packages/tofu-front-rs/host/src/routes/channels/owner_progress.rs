//! Unified owner IM progress, milestone, blocking-decision backstop, and C15
//! 30-minute liveness driver (`docs/CHANNELS.md` C15/C16).
//!
//! Runs on `ChannelSupervisor`'s existing 30 s reconcile tick and backs
//! `proactive_digest` / `proactive_quiet_release` with ZERO new polling loops
//! or tuning hyperparameters:
//! - Pure SHA-256 state-change deduplication via `ReportDeduplicator`
//! - Named C15 liveness contract (`PROGRESS_LIVENESS_CONTRACT_MS = 30 min`)
//! - Causal anti-duplication against Global Router's own IM sends
//!   (`last_router_im_ms`) and busy-lane deference (`global_router_busy`)
//! - Owner quiet-hours gating (`owner_ops::report_quiet_end_ms`) for routine
//!   liveness heartbeats
//! - Semantic classification of `blocking == true` vs `blocking == false`
//!   questions (never dumping historical non-blocking backlogs onto phone IM)

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Map, Value};

use tofu_channels_router::channels::policy::{self, CommandChatTarget};
use tofu_channels_router::channels::render;
use tofu_channels_router::channels::reporting::{
    self, DigestItem, ProgressActivity, ProgressEmission, ReportDeduplicator, ReportEnvelope,
    OWNER_PROGRESS_TOPIC, PROGRESS_LIVENESS_CONTRACT_MS,
};
use tofu_channels_router::router::{digest, owner_ops};

use crate::routes::router::global_router_conversation_id;
use crate::routes::{now_millis, sha256_hex, NativeRoutes, RouteStore};

use super::inbound_delivery::enqueue_outbox_item;
use super::{store_get_with, store_put_with};

/// Record a substantive owner-facing command-chat emission in the owner's
/// unified progress/liveness state (`u{owner}/reporting/progress_dedup`), so
/// routine 30-min liveness heartbeats reset cleanly after any real IM reply.
pub(in crate::routes) async fn record_owner_im_sent(store: &RouteStore, owner: i64, now_ms: i64) {
    let Ok(owner_u64) = u64::try_from(owner) else {
        return;
    };
    let key = reporting::progress_dedup_storage_key(owner_u64);
    for _ in 0..4 {
        let Ok((existing, ver)) = store_get_with(store, &key).await else {
            return;
        };
        let mut dedup: ReportDeduplicator = existing
            .and_then(|map| serde_json::from_value(Value::Object(map)).ok())
            .unwrap_or_default();
        dedup.record_owner_im_sent(OWNER_PROGRESS_TOPIC, now_ms);
        let Ok(Value::Object(next_map)) = serde_json::to_value(&dedup) else {
            return;
        };
        match store_put_with(store, &key, next_map, ver).await {
            Ok(_) => return,
            Err(err) if err.code == "database_conflict" => continue,
            Err(_) => return,
        }
    }
}

/// Resolve all healthy, enabled, bound command chats for `owner` from storage.
pub(in crate::routes) async fn load_owner_healthy_command_chats(
    store: &RouteStore,
    owner: i64,
) -> Vec<CommandChatTarget> {
    let mut accounts: Vec<(String, Value)> = Vec::new();
    for spec in tofu_channels_router::channels::registry::active_channels() {
        if !spec.command_chat {
            continue;
        }
        let key = format!("u{owner}/account/{}", spec.channel);
        if let Ok((Some(acc), _)) = store_get_with(store, &key).await {
            accounts.push((spec.channel.to_owned(), Value::Object(acc)));
        }
    }
    policy::select_healthy_command_chats(&accounts)
}

/// Resolve the owner's preferred UI language from the Global Router settings,
/// falling back to CJK detection over recent titles/questions, else `"zh"`.
pub async fn resolve_owner_ui_lang(
    routes: &NativeRoutes,
    owner: i64,
    fallback_hint: &str,
) -> String {
    let router_conv = global_router_conversation_id(routes, owner).await;
    if let Some(conv_id) = router_conv {
        let mut payload = Map::new();
        payload.insert("conv_id".to_owned(), json!(conv_id));
        payload.insert("user_id".to_owned(), json!(owner));
        payload.insert("derive_messages".to_owned(), json!(false));
        if let Ok(conv) = routes.query("conversation.get", payload).await {
            let lang = conv
                .pointer("/settings/uiLang")
                .or_else(|| conv.pointer("/metadata/settings/uiLang"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(lang) = lang {
                return lang.to_owned();
            }
        }
    }
    if fallback_hint.chars().any(|c| {
        matches!(
            c as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x303F | 0xFF00..=0xFFEF
        )
    }) || fallback_hint.trim().is_empty()
    {
        "zh".to_owned()
    } else {
        "en".to_owned()
    }
}

async fn list_namespace_records(
    routes: &NativeRoutes,
    owner: i64,
    namespace: &str,
    prefix: &str,
) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut after_key: Option<String> = None;
    loop {
        let mut payload = Map::new();
        payload.insert("namespace".to_owned(), json!(namespace));
        payload.insert("user_id".to_owned(), json!(owner));
        if !prefix.is_empty() {
            payload.insert("prefix".to_owned(), json!(prefix));
        }
        payload.insert("limit".to_owned(), json!(1000));
        if let Some(ref cursor) = after_key {
            payload.insert("after_key".to_owned(), json!(cursor));
        }
        let Ok(Value::Array(page)) = routes.query("record.list", payload).await else {
            break;
        };
        let count = page.len();
        let last_key = page
            .last()
            .and_then(|row| row.get("key"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        rows.extend(page);
        if count < 1000 || last_key.is_none() || last_key == after_key {
            break;
        }
        after_key = last_key;
    }
    rows
}

fn value_timestamp_ms(val: &Value, keys: &[&str]) -> i64 {
    for key in keys {
        if let Some(v) = val.get(*key) {
            if let Some(n) = v.as_i64().filter(|&n| n > 0) {
                return n;
            }
            if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
                return f as i64;
            }
            if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                if let Ok(n) = s.parse::<i64>() {
                    if n > 0 {
                        return n;
                    }
                }
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                    return dt.timestamp_millis();
                }
            }
        }
    }
    0
}

fn project_display_name(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    let name = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    reporting::sanitize_owner_copy(name)
}

#[derive(Debug, Clone)]
pub(crate) struct OwnerFleetSnapshot {
    pub lang: String,
    pub global_router_busy: bool,
    pub activity: ProgressActivity,
    pub envelope: Option<ReportEnvelope>,
    pub has_urgent_blocker: bool,
    pub newest_substantive_event_ms: i64,
    pub deliveries: Vec<Value>,
    pub silent_projects: Vec<String>,
}

pub(crate) async fn collect_owner_fleet_snapshot(
    routes: &NativeRoutes,
    owner: i64,
) -> OwnerFleetSnapshot {
    let router_conv_id = global_router_conversation_id(routes, owner).await;
    let owner_prefix = format!("{owner}:");

    // 1. Inspect active worker jobs to know which coordinators/workers are live.
    let mut active_jobs_payload = Map::new();
    active_jobs_payload.insert("user_id".to_owned(), json!(owner));
    let active_jobs: Vec<Value> = match routes
        .query("worker_job.active.list", active_jobs_payload)
        .await
    {
        Ok(Value::Array(rows)) => rows,
        _ => Vec::new(),
    };
    let mut global_router_busy = false;
    let mut active_non_router_jobs = 0usize;
    for job in &active_jobs {
        let conv_id = job
            .get("conversationId")
            .or_else(|| job.get("convId"))
            .or_else(|| job.pointer("/payload/conversationId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if router_conv_id
            .as_deref()
            .is_some_and(|rid| !rid.is_empty() && rid == conv_id)
        {
            global_router_busy = true;
        } else if !conv_id.is_empty() {
            active_non_router_jobs += 1;
        }
    }

    // 2. Inspect bound projects (deliveries + coordinator -> project name mapping).
    let bindings = list_namespace_records(
        routes,
        owner,
        "project.coordination.binding.v1",
        &owner_prefix,
    )
    .await;
    let mut conv_to_project: HashMap<String, String> = HashMap::new();
    let mut deliveries: Vec<Value> = Vec::new();
    let mut newest_substantive_event_ms: i64 = 0;

    for row in &bindings {
        let Some(val) = row.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        let path = val
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if path.is_empty() || path.contains(".tofu-watchdog") || path.contains("/data/router/") {
            continue;
        }
        let name = project_display_name(path);
        if let Some(cid) = val
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            conv_to_project.insert(cid.to_owned(), name.clone());
        }
        if let Some(last_report) = val.get("lastReport").and_then(Value::as_object) {
            let is_delivery = last_report.get("kind").and_then(Value::as_str) == Some("delivery");
            let is_unread = last_report
                .get("unread")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_delivery && is_unread {
                let title = last_report
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !title.is_empty() {
                    let ts = value_timestamp_ms(
                        &Value::Object(last_report.clone()),
                        &["createdAtMs", "createdAt"],
                    );
                    newest_substantive_event_ms = newest_substantive_event_ms.max(ts);
                    deliveries.push(json!({
                        "title": reporting::sanitize_owner_copy(title),
                        "project": path,
                    }));
                }
            }
        }
    }

    // 3. Inspect coordinator task boards for active stage & next step.
    let progress_rows = list_namespace_records(
        routes,
        owner,
        "project.coordinator.progress.v1",
        &owner_prefix,
    )
    .await;
    let mut active_stages: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut pending_next_steps: Vec<String> = Vec::new();
    let mut total_in_progress = 0usize;

    for row in &progress_rows {
        let Some(val) = row.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        let path = val
            .get("projectPath")
            .or_else(|| val.get("project_path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let proj = if !path.is_empty() && !path.contains("/data/router/") {
            project_display_name(path)
        } else if let Some(cid) = val.get("conversationId").and_then(Value::as_str) {
            conv_to_project
                .get(cid)
                .cloned()
                .unwrap_or_else(|| "总负责人".to_owned())
        } else {
            "总负责人".to_owned()
        };
        let tasks = val
            .get("tasks")
            .or_else(|| val.pointer("/board/tasks"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for task in tasks {
            let status = task
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let title = reporting::sanitize_owner_copy(
                task.get("title").and_then(Value::as_str).unwrap_or(""),
            );
            if title.is_empty() {
                continue;
            }
            match status.as_str() {
                "in_progress" | "running" | "active" => {
                    total_in_progress += 1;
                    active_stages.entry(proj.clone()).or_default().push(title);
                }
                "pending" | "ready" | "queued" if pending_next_steps.is_empty() => {
                    pending_next_steps.push(format!("{proj}: {title}"));
                }
                _ => {}
            }
        }
    }

    // 4. Inspect open owner questions: classify semantically (blocking vs non-blocking).
    let raw_questions =
        list_namespace_records(routes, owner, "router.proactive.questions.v1", "").await;
    let mut blocking_questions: Vec<Value> = Vec::new();
    let mut nonblocking_count: usize = 0;
    let mut hint_text = String::new();

    for row in &raw_questions {
        let Some(val) = row.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        let owner_ok = val
            .get("owner")
            .or_else(|| val.get("user_id"))
            .and_then(Value::as_i64)
            .is_none_or(|o| o == owner);
        if !owner_ok {
            continue;
        }
        let status = val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("open")
            .to_ascii_lowercase();
        if !matches!(status.as_str(), "" | "open" | "pending") {
            continue;
        }
        let qtext = val.get("question").and_then(Value::as_str).unwrap_or("");
        if hint_text.is_empty() && !qtext.trim().is_empty() {
            hint_text = qtext.to_owned();
        }
        let is_blocking = val
            .get("blocking")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_blocking {
            let ts = value_timestamp_ms(val, &["createdAtMs", "createdAt"]);
            newest_substantive_event_ms = newest_substantive_event_ms.max(ts);
            let first_line = qtext
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or(qtext);
            let mut compact = val.clone();
            if let Some(obj) = compact.as_object_mut() {
                obj.insert(
                    "question".to_owned(),
                    json!(reporting::sanitize_owner_copy(first_line)),
                );
            }
            blocking_questions.push(compact);
        } else {
            nonblocking_count += 1;
        }
    }

    // 5. Inspect open Watchdog faults and group semantically by error.kind.
    let raw_signals = list_namespace_records(routes, owner, "watchdog.signals.v1", "").await;
    let mut fault_groups: BTreeMap<String, (usize, String, String, i64)> = BTreeMap::new();
    for row in &raw_signals {
        let Some(val) = row.get("value").filter(|v| v.is_object()) else {
            continue;
        };
        let is_open = val
            .get("status")
            .and_then(Value::as_str)
            .is_none_or(|s| s.eq_ignore_ascii_case("open"));
        if !is_open {
            continue;
        }
        let kind = val
            .pointer("/error/kind")
            .and_then(Value::as_str)
            .unwrap_or("fault")
            .trim()
            .to_owned();
        let detail = reporting::sanitize_owner_copy(
            val.pointer("/error/detail")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        let proj = val
            .pointer("/subject/projectPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let ts = value_timestamp_ms(val, &["createdAtMs", "createdAt"]);
        newest_substantive_event_ms = newest_substantive_event_ms.max(ts);
        let entry = fault_groups
            .entry(kind)
            .or_insert_with(|| (0, detail.clone(), proj.clone(), ts));
        entry.0 += 1;
        if ts >= entry.3 {
            entry.1 = detail;
            if !proj.is_empty() {
                entry.2 = proj;
            }
            entry.3 = ts;
        }
    }

    let grouped_faults: Vec<Value> = fault_groups
        .into_iter()
        .map(|(kind, (count, detail, proj, _))| {
            let summary = if count > 1 {
                if detail.is_empty() {
                    format!("{count} 次异常")
                } else {
                    format!("{detail}（共 {count} 次）")
                }
            } else {
                detail
            };
            json!({
                "error": { "kind": kind, "detail": summary },
                "subject": { "projectPath": proj },
            })
        })
        .collect();

    if hint_text.is_empty() {
        if let Some(first_stage) = active_stages.values().flatten().next() {
            hint_text = first_stage.clone();
        }
    }
    let lang = resolve_owner_ui_lang(routes, owner, &hint_text).await;
    let is_zh = lang.trim().to_ascii_lowercase().starts_with("zh");

    let active = active_non_router_jobs > 0 || total_in_progress > 0;
    let activity = if active {
        let stage = if !active_stages.is_empty() {
            active_stages
                .iter()
                .map(|(proj, titles)| {
                    if is_zh {
                        format!("{proj}（{} 项推进中：{}）", titles.len(), titles[0])
                    } else {
                        format!("{proj} ({} active: {})", titles.len(), titles[0])
                    }
                })
                .collect::<Vec<_>>()
                .join(if is_zh { "；" } else { "; " })
        } else if is_zh {
            format!("当前有 {active_non_router_jobs} 个后台任务正在执行")
        } else {
            format!("{active_non_router_jobs} background task(s) running")
        };
        let next_step = if !blocking_questions.is_empty() {
            Some(if is_zh {
                format!(
                    "有 {} 项阻塞决策等待你拍板，直接回复你的选择即可",
                    blocking_questions.len()
                )
            } else {
                format!(
                    "{} blocking decision(s) awaiting your reply",
                    blocking_questions.len()
                )
            })
        } else if nonblocking_count > 0 {
            Some(if is_zh {
                format!(
                    "另有 {nonblocking_count} 项非阻塞确认已按默认推进，无需操作（可随时在待处理中心查看）"
                )
            } else {
                format!("{nonblocking_count} non-blocking item(s) proceeding with defaults; no action needed")
            })
        } else if let Some(next) = pending_next_steps.into_iter().next() {
            Some(next)
        } else {
            Some(if is_zh {
                "完成后会自动向你汇报，目前无需操作".to_owned()
            } else {
                "Will report automatically on completion; no action needed".to_owned()
            })
        };
        ProgressActivity::active(stage, next_step)
    } else {
        ProgressActivity::idle()
    };

    let has_urgent_blocker = !blocking_questions.is_empty() || !grouped_faults.is_empty();
    let silent_projects: Vec<String> = Vec::new();
    let mut envelope = digest::build_progress_digest_envelope(
        if is_zh { "实时进展" } else { "Live Status" },
        &blocking_questions,
        &[],
        &grouped_faults,
        &deliveries,
        &silent_projects,
        None,
        &lang,
    );

    // Attach compact non-blocking summary line only when a substantive envelope
    // already exists (so old non-blocking items never trigger standalone spam).
    if nonblocking_count > 0 {
        if let Some(ReportEnvelope {
            kind: reporting::ReportKind::ProgressDigest { blockers, .. },
            ..
        }) = envelope.as_mut()
        {
            blockers.push(DigestItem {
                title: if is_zh {
                    format!("另有 {nonblocking_count} 项非阻塞待确认（已按默认继续，无需立即处理）")
                } else {
                    format!("{nonblocking_count} non-blocking item(s) continuing with defaults")
                },
                detail: None,
                project: None,
            });
        }
    }

    OwnerFleetSnapshot {
        lang,
        global_router_busy,
        activity,
        envelope,
        has_urgent_blocker,
        newest_substantive_event_ms,
        deliveries,
        silent_projects,
    }
}

/// Evaluate owner fleet progress & C15 30-min liveness across all owners that
/// have at least one healthy connected command chat.
pub(super) async fn evaluate_all_owners_progress(
    routes: &NativeRoutes,
    accounts_by_owner: &HashMap<i64, Vec<(String, Value)>>,
) {
    let now_ms = now_millis();
    for (&owner, accounts) in accounts_by_owner {
        evaluate_owner_progress_at(routes, owner, accounts, now_ms).await;
    }
}

pub(crate) async fn evaluate_owner_progress_at(
    routes: &NativeRoutes,
    owner: i64,
    accounts: &[(String, Value)],
    now_ms: i64,
) -> Option<ProgressEmission> {
    let targets: Vec<CommandChatTarget> = policy::select_healthy_command_chats(accounts)
        .into_iter()
        .filter(|target| target.connected)
        .collect();
    if targets.is_empty() {
        return None;
    }
    let Ok(owner_u64) = u64::try_from(owner) else {
        return None;
    };

    let snapshot = collect_owner_fleet_snapshot(routes, owner).await;
    // Let a running Global Router finish and speak first so we never race it.
    if snapshot.global_router_busy {
        return None;
    }

    let dedup_key = reporting::progress_dedup_storage_key(owner_u64);
    let (existing_opt, version) = match store_get_with(&routes.store, &dedup_key).await {
        Ok(pair) => pair,
        Err(_) => return None,
    };
    let is_first_init = existing_opt.is_none();
    let mut dedup: ReportDeduplicator = existing_opt
        .and_then(|map| serde_json::from_value(Value::Object(map)).ok())
        .unwrap_or_default();

    // First-time baseline: record pre-existing historical state without dumping
    // weeks-old backlog onto IM at boot; starts the 30-min liveness clock cleanly.
    if is_first_init {
        dedup.record_state_observed(OWNER_PROGRESS_TOPIC, snapshot.envelope.as_ref(), now_ms);
        if let Ok(Value::Object(next_map)) = serde_json::to_value(&dedup) {
            let _ = store_put_with(&routes.store, &dedup_key, next_map, version).await;
        }
        return Some(ProgressEmission::Suppressed);
    }

    let in_quiet_hours = owner_ops::report_quiet_end_ms(u64::try_from(now_ms).unwrap_or(0))
        .ok()
        .flatten()
        .is_some();

    // Causal anti-duplication: if the Global Router already sent a substantive
    // IM message at or after the newest substantive fleet event, absorb the
    // new fingerprint silently without sending a second copy.
    if snapshot.newest_substantive_event_ms > 0
        && dedup.last_router_im_ms() >= snapshot.newest_substantive_event_ms
    {
        dedup.record_state_observed(
            OWNER_PROGRESS_TOPIC,
            snapshot.envelope.as_ref(),
            dedup.last_router_im_ms(),
        );
    }

    let mut candidate = dedup.clone();
    let emission = candidate.evaluate_progress(
        OWNER_PROGRESS_TOPIC,
        snapshot.envelope.as_ref(),
        Some(&snapshot.activity),
        now_ms,
    );

    match emission {
        ProgressEmission::Suppressed => {
            // Persist silently-absorbed fingerprint update if it changed.
            if serde_json::to_value(&dedup).ok() != serde_json::to_value(&candidate).ok() {
                if let Ok(Value::Object(next_map)) = serde_json::to_value(&dedup) {
                    let _ = store_put_with(&routes.store, &dedup_key, next_map, version).await;
                }
            }
            return Some(ProgressEmission::Suppressed);
        }
        ProgressEmission::Liveness if in_quiet_hours => {
            // Never wake the owner overnight with routine 30-min heartbeats.
            return Some(ProgressEmission::Suppressed);
        }
        ProgressEmission::Substantive if in_quiet_hours && !snapshot.has_urgent_blocker => {
            return Some(ProgressEmission::Suppressed);
        }
        ProgressEmission::Substantive | ProgressEmission::Liveness => {}
    }

    let env_to_send = match emission {
        ProgressEmission::Substantive => match snapshot
            .envelope
            .as_ref()
            .filter(|e| e.has_substantive_content())
        {
            Some(env) => env.clone(),
            None => digest::build_liveness_progress_envelope(&snapshot.lang, &snapshot.activity),
        },
        ProgressEmission::Liveness => {
            digest::build_liveness_progress_envelope(&snapshot.lang, &snapshot.activity)
        }
        ProgressEmission::Suppressed => return Some(ProgressEmission::Suppressed),
    };

    let fp = env_to_send.state_fingerprint();
    let idempotency_key = match emission {
        ProgressEmission::Substantive => format!("owner-progress:sub:{}", &fp[..16]),
        ProgressEmission::Liveness => {
            let bucket = now_ms / PROGRESS_LIVENESS_CONTRACT_MS.max(1);
            format!("owner-progress:live:{bucket}")
        }
        ProgressEmission::Suppressed => return Some(ProgressEmission::Suppressed),
    };

    let mut any_enqueued = false;
    for target in &targets {
        let rendered = render::render_report_for_channel(&env_to_send, &target.channel);
        let text = if rendered.text.trim().is_empty() {
            rendered.fallback_text
        } else {
            rendered.text
        };
        if text.trim().is_empty() {
            continue;
        }
        if enqueue_outbox_item(
            routes,
            owner,
            &target.thread,
            &text,
            &idempotency_key,
            json!({
                "kind": "router_progress",
                "emission": match emission {
                    ProgressEmission::Substantive => "substantive",
                    ProgressEmission::Liveness => "liveness",
                    ProgressEmission::Suppressed => "suppressed",
                },
            }),
            "owner",
        )
        .await
        .is_ok()
        {
            any_enqueued = true;
        }
    }

    if any_enqueued {
        if let Ok(Value::Object(next_map)) = serde_json::to_value(&candidate) {
            let _ = store_put_with(&routes.store, &dedup_key, next_map, version).await;
        }
        Some(emission)
    } else {
        None
    }
}

/// Deliver a scheduled proactive daily digest to all healthy owner command chats
/// using per-channel rendering and pure state-change deduplication.
pub(crate) async fn deliver_proactive_digest_to_command_chats(
    routes: &NativeRoutes,
    owner: i64,
    date: &str,
    now_ms: i64,
    lang: &str,
    questions: &[Value],
    faults: &[Value],
    deliveries: &[Value],
    silent_projects: &[String],
    memory_graduations: &[Value],
) -> usize {
    let targets = load_owner_healthy_command_chats(&routes.store, owner).await;
    if targets.is_empty() {
        return 0;
    }
    let Some(envelope) = digest::build_progress_digest_envelope_with_graduations(
        date,
        questions,
        &[],
        faults,
        deliveries,
        silent_projects,
        memory_graduations,
        None,
        lang,
    ) else {
        return 0;
    };
    let fp = envelope.state_fingerprint();
    let idempotency_key = format!("proactive-digest:{date}:{}", &fp[..16]);
    let mut delivered = 0usize;
    for target in &targets {
        let rendered = render::render_report_for_channel(&envelope, &target.channel);
        let text = if rendered.text.trim().is_empty() {
            rendered.fallback_text
        } else {
            rendered.text
        };
        if text.trim().is_empty() {
            continue;
        }
        if enqueue_outbox_item(
            routes,
            owner,
            &target.thread,
            &text,
            &idempotency_key,
            json!({
                "kind": "router_progress",
                "source": "proactive_digest",
                "date": date,
            }),
            "owner",
        )
        .await
        .is_ok()
        {
            delivered += 1;
        }
    }
    if delivered > 0 {
        record_owner_im_sent(&routes.store, owner, now_ms).await;
    }
    delivered
}

/// Deliver a morning quiet-hours release summary to all healthy owner command chats.
pub(crate) async fn deliver_quiet_release_to_command_chats(
    routes: &NativeRoutes,
    owner: i64,
    now_iso: &str,
    now_ms: i64,
    owner_message: &str,
    outbox_key: Option<&str>,
) -> usize {
    let gated = reporting::gate_owner_copy(owner_message);
    if gated.trim().is_empty() || reporting::is_idle_heartbeat_or_noise(&gated) {
        return 0;
    }
    let targets = load_owner_healthy_command_chats(&routes.store, owner).await;
    if targets.is_empty() {
        return 0;
    }
    let key = outbox_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "quiet-release:{now_iso}:{}",
                &sha256_hex(gated.as_bytes())[..12]
            )
        });
    let mut delivered = 0usize;
    for target in &targets {
        if enqueue_outbox_item(
            routes,
            owner,
            &target.thread,
            &gated,
            &key,
            json!({
                "kind": "router_progress",
                "source": "proactive_quiet_release",
                "releasedAt": now_iso,
            }),
            "owner",
        )
        .await
        .is_ok()
        {
            delivered += 1;
        }
    }
    if delivered > 0 {
        record_owner_im_sent(&routes.store, owner, now_ms).await;
    }
    delivered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockStore {
        records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
        active_jobs: Mutex<Vec<Value>>,
    }

    impl MockStore {
        fn put(&self, ns: &str, key: &str, val: Value) {
            let mut map = self.records.lock().unwrap();
            let ver = map
                .get(&(ns.to_owned(), key.to_owned()))
                .map_or(1, |(_, v)| v + 1);
            map.insert((ns.to_owned(), key.to_owned()), (val, ver));
        }

        fn outbox_items(&self) -> Vec<Value> {
            self.records
                .lock()
                .unwrap()
                .iter()
                .filter(|((ns, k), _)| ns == "channels.v1" && k.contains("/outbox/ob"))
                .map(|(_, (v, _))| v.clone())
                .collect()
        }
    }

    impl ApiStoragePort for MockStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    let map = self.records.lock().unwrap();
                    if let Some((val, ver)) = map.get(&(ns.to_owned(), key.to_owned())) {
                        Ok(json!({"key": key, "value": val, "version": ver}))
                    } else {
                        Ok(json!({"key": key, "value": Value::Null, "version": 0}))
                    }
                }
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let map = self.records.lock().unwrap();
                    let rows: Vec<Value> = map
                        .iter()
                        .filter(|((rns, rk), _)| rns == ns && rk.starts_with(prefix))
                        .map(|((_, rk), (v, ver))| json!({"key": rk, "value": v, "version": ver}))
                        .collect();
                    Ok(Value::Array(rows))
                }
                "worker_job.active.list" => {
                    Ok(Value::Array(self.active_jobs.lock().unwrap().clone()))
                }
                "conversation.get" => Ok(json!({"settings": {"uiLang": "zh"}})),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.put" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    let expected = payload.get("expected_version").and_then(Value::as_i64);
                    let mut map = self.records.lock().unwrap();
                    let cur_ver = map
                        .get(&(ns.to_owned(), key.to_owned()))
                        .map_or(0, |(_, v)| *v);
                    if let Some(exp) = expected {
                        if exp != cur_ver {
                            return Err(RouteStorageError::new(
                                "database_conflict",
                                "version mismatch",
                                false,
                                None,
                                None,
                            ));
                        }
                    }
                    let next_ver = cur_ver + 1;
                    map.insert((ns.to_owned(), key.to_owned()), (val, next_ver));
                    Ok(json!({"version": next_ver}))
                }
                _ => Ok(json!({"ok": true})),
            }
        }
    }

    #[tokio::test]
    async fn owner_progress_baselines_backlog_emits_30m_liveness_and_respects_router_causal_watermark(
    ) {
        let store = Arc::new(MockStore::default());
        let routes = NativeRoutes::with_store(store.clone());
        let owner = 1i64;
        let cmd_thread = "wechat:uid:nbswy3dp";
        let account = json!({
            "enabled": true,
            "identity": {"uid": "wx-owner"},
            "commandChat": cmd_thread,
            "status": {"state": "connected"},
        });
        store.put("channels.v1", "u1/account/wechat", account.clone());
        store.put(
            "project.coordinator.progress.v1",
            "1:/repo/ToFu",
            json!({
                "projectPath": "/repo/ToFu",
                "tasks": [{"title": "完成微信推送优化", "status": "in_progress"}],
            }),
        );
        // Pre-existing historical non-blocking question (must NOT spam on boot!).
        store.put(
            "router.proactive.questions.v1",
            "1:conv-1:hg_old1",
            json!({
                "owner": 1,
                "guidanceId": "hg_old1",
                "question": "旧的非阻塞问题",
                "blocking": false,
                "status": "open",
                "createdAtMs": 1_760_000_000_000_i64,
            }),
        );

        // Noon local time (outside 00:00..08:00 quiet hours).
        let noon_ms = chrono::Local::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .unwrap()
            .timestamp_millis();
        let accounts = vec![("wechat".to_owned(), account.clone())];

        // 1. First tick initializes baseline silently without blasting old backlog.
        let first = evaluate_owner_progress_at(&routes, owner, &accounts, noon_ms).await;
        assert_eq!(first, Some(ProgressEmission::Suppressed));
        assert!(store.outbox_items().is_empty());

        // 2. 15 min later with unchanged active work -> still suppressed.
        let mid = evaluate_owner_progress_at(
            &routes,
            owner,
            &accounts,
            noon_ms + PROGRESS_LIVENESS_CONTRACT_MS / 2,
        )
        .await;
        assert_eq!(mid, Some(ProgressEmission::Suppressed));
        assert!(store.outbox_items().is_empty());

        // 3. 30 min later with active work -> emits 1 crisp Chinese liveness update!
        let live = evaluate_owner_progress_at(
            &routes,
            owner,
            &accounts,
            noon_ms + PROGRESS_LIVENESS_CONTRACT_MS,
        )
        .await;
        assert_eq!(live, Some(ProgressEmission::Liveness));
        let items = store.outbox_items();
        assert_eq!(items.len(), 1);
        let text = items[0]["text"].as_str().unwrap_or("");
        assert!(
            text.contains("ToFu"),
            "expected project name in liveness: {text}"
        );
        assert!(
            text.contains("完成微信推送优化"),
            "expected task title in liveness: {text}"
        );

        // 4. A new blocking decision arrives at +35m AND Global Router stays silent ->
        //    supervisor deterministically pushes a substantive update to WeChat!
        let t_block = noon_ms + PROGRESS_LIVENESS_CONTRACT_MS + 300_000;
        store.put(
            "router.proactive.questions.v1",
            "1:conv-1:hg_block1",
            json!({
                "owner": 1,
                "guidanceId": "hg_block1",
                "question": "是否立即发布 v2 版本？",
                "blocking": true,
                "status": "open",
                "createdAtMs": t_block,
            }),
        );
        let sub = evaluate_owner_progress_at(&routes, owner, &accounts, t_block + 5_000).await;
        assert_eq!(sub, Some(ProgressEmission::Substantive));
        assert_eq!(store.outbox_items().len(), 2);

        // 5. A second blocking decision arrives at +40m, AND Global Router already
        //    sent an IM message at +40m+2s -> causal guard absorbs silently (no dup!).
        let t_block2 = t_block + 300_000;
        store.put(
            "router.proactive.questions.v1",
            "1:conv-1:hg_block2",
            json!({
                "owner": 1,
                "guidanceId": "hg_block2",
                "question": "第二个阻塞问题",
                "blocking": true,
                "status": "open",
                "createdAtMs": t_block2,
            }),
        );
        record_owner_im_sent(&routes.store, owner, t_block2 + 2_000).await;
        let absorbed =
            evaluate_owner_progress_at(&routes, owner, &accounts, t_block2 + 10_000).await;
        assert_eq!(absorbed, Some(ProgressEmission::Suppressed));
        assert_eq!(
            store.outbox_items().len(),
            2,
            "causal watermark must suppress duplicate when Global Router already spoke"
        );
    }
}
