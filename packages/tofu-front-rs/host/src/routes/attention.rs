//! Unified owner-scoped Attention Center API:
//! - `GET` / `HEAD` `/api/v4/attention`
//! - `POST` `/api/v4/attention/act`
//!
//! Aggregates every active item requiring owner attention directly from its
//! canonical storage/runtime authority without duplicating state or creating a
//! second state machine:
//! - Live blocking Turn gates (`ask_human`, `request_approval`, `write_approval`,
//!   `stdin_request`) across ALL active owner conversations (ordinary chats,
//!   Workers, and Coordinators)
//! - Persisted open `request_user_decision` records (`router.proactive.questions.v1`),
//!   including legacy records without a `turnId`
//! - Coordinator task-board `owner_decision` (deduplicated/merged onto its live
//!   question), `owner_action` (structured external owner prerequisite), and
//!   `dangling_decision` rows (`project.coordinator.progress.v1`)
//! - Overdue Coordinator commitments (`commitments` with `state == "open"` and `dueAt < now`)
//! - Unread Coordinator `blocked`, `decision`, and `delivery` reports
//! - Live DAG redline decisions (`project.dispatch` snapshots)
//! - Pending server lifecycle approvals (`data/lifecycle_approvals.json`, admin scope only)
//! - Pending channel outbox drafts (`channels.v1`, `state == "draft"`)
//! - Open durable owner-attention records (`router.owner.attention.v1`,
//!   e.g. `board_terminal_without_delivery`)
//!
//! `POST /api/v4/attention/act` is a thin, owner-scoped, audited facade that
//! delegates every inline action straight to its existing canonical route
//! handler and emits an `attention.changed` PushHub invalidation frame.

use crate::auth::AuthContext;
use crate::project_dispatch_service::{self, live_redline_decisions};
use crate::routes::{
    channels, config_surface, conversations, is_strict_int, normalize_project_path, now_millis,
    now_seconds, parse_json_body, project_workspace, projects, require_owner_id, router,
    sha256_hex, v4_bad_request, v4_conditional_read_response, v4_conflict, v4_forbidden,
    v4_json_response, v4_not_found, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;
use futures_util::future::join_all;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use tofu_contracts::conversation_supervision::{extract_turn_pending_questions, PendingQuestion};
use tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
use tofu_turn_lifecycle::progress::{classify_pending_wait_kind, PendingWaitKind};
use tofu_turn_lifecycle::task_history::plan_transition_in_memory;

const ATTENTION_PATH: &str = "/api/v4/attention";
const ATTENTION_ACT_PATH: &str = "/api/v4/attention/act";
const CHANNELS_NAMESPACE: &str = "channels.v1";

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == ATTENTION_ACT_PATH
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == ATTENTION_PATH && matches!(*method, Method::GET | Method::HEAD) {
        return Some(
            handle_attention_read(routes, method, path, headers, principal, request_id).await,
        );
    }
    if path == ATTENTION_ACT_PATH && *method == Method::POST {
        return Some(
            handle_attention_act(
                routes, method, path, headers, body, peer_ip, principal, request_id,
            )
            .await,
        );
    }
    None
}

fn require_conversations_owner(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Box<Response<BoxBody>>> {
    let Some(ctx) = principal else {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    };
    let Some(owner) = require_owner_id(principal) else {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    };
    if !ctx.has_scope("conversations") {
        return Err(Box::new(v4_forbidden(
            method,
            "conversations scope required",
            path,
            request_id,
        )));
    }
    Ok(owner)
}

fn first_non_empty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn path_basename(path: &str) -> String {
    let trimmed = normalize_project_path(path);
    trimmed
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or(&trimmed)
        .to_owned()
}

fn conversation_title_from_doc(doc: &Value) -> Option<String> {
    let obj = doc.as_object()?;
    let title = obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("title"))
        .or_else(|| obj.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(title.to_owned())
}

fn translated_text(translation: Option<&Value>, source: &str) -> String {
    if source.is_empty() {
        return String::new();
    }
    if let Some(texts) = translation
        .and_then(|t| t.get("texts"))
        .and_then(Value::as_array)
    {
        for entry in texts {
            if entry.get("source").and_then(Value::as_str) == Some(source) {
                if let Some(t) = entry.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        return t.to_owned();
                    }
                }
            }
        }
    }
    source.to_owned()
}

fn tier_rank(tier: &str) -> u8 {
    match tier {
        "blocking_gate" => 0,
        "decision" => 1,
        "owner_action" => 2,
        "exception" => 3,
        "deliverable" => 4,
        _ => 5,
    }
}

fn is_active_job_for_owner(job: &Value, owner: i64) -> Option<String> {
    let job_owner = job
        .get("userId")
        .or_else(|| job.get("user_id"))
        .and_then(is_strict_int);
    if job_owner.is_some_and(|u| u != owner) {
        return None;
    }
    let status = job
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("running")
        .to_ascii_lowercase();
    if matches!(
        status.as_str(),
        "completed" | "failed" | "cancelled" | "aborted" | "done"
    ) {
        return None;
    }
    job.get("conversationId")
        .or_else(|| job.get("conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

struct LiveTurnGates {
    questions: Vec<(String, String, i64, PendingQuestion)>,
    write_approvals: Vec<Value>,
    stdin_requests: Vec<Value>,
}

fn extract_live_gates_from_snapshot(conv_id: &str, snapshot: &Value, out: &mut LiveTurnGates) {
    let turns = snapshot
        .get("turns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for turn in turns {
        let turn_id = turn
            .get("turnId")
            .or_else(|| turn.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let ordinal = turn.get("ordinal").and_then(is_strict_int).unwrap_or(0);
        let turn_created_at = turn
            .get("createdAt")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let turn_status = turn
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let turn_is_live = matches!(
            turn_status.as_str(),
            "running" | "streaming" | "pending" | "queued" | "in_progress" | ""
        );

        for q in extract_turn_pending_questions(turn) {
            out.questions
                .push((conv_id.to_owned(), turn_id.to_owned(), ordinal, q));
        }

        if !turn_is_live {
            continue;
        }
        let rounds = turn
            .pointer("/projection/toolRounds")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for round in rounds {
            let Some(ro) = round.as_object() else {
                continue;
            };
            let st = ro.get("status").and_then(Value::as_str).unwrap_or("");
            if st == "pending_approval" {
                let approval_id = ro
                    .get("approvalId")
                    .or_else(|| ro.get("guidanceId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if !approval_id.is_empty() {
                    let question = ro
                        .get("guidanceQuestion")
                        .or_else(|| ro.get("detail"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("Approve pending write/tool action");
                    let tool_name = ro.get("toolName").and_then(Value::as_str).unwrap_or("");
                    out.write_approvals.push(json!({
                        "conversationId": conv_id,
                        "turnId": turn_id,
                        "ordinal": ordinal,
                        "approvalId": approval_id,
                        "toolName": tool_name,
                        "detail": question,
                        "createdAt": turn_created_at,
                    }));
                }
            } else if st == "awaiting_stdin" {
                let stdin_id = ro
                    .get("stdinId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if !stdin_id.is_empty() {
                    let prompt = ro
                        .get("stdinPrompt")
                        .or_else(|| ro.get("prompt"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("Subprocess is waiting for stdin input");
                    let tool_name = ro
                        .get("toolName")
                        .and_then(Value::as_str)
                        .unwrap_or("run_command");
                    out.stdin_requests.push(json!({
                        "conversationId": conv_id,
                        "turnId": turn_id,
                        "ordinal": ordinal,
                        "stdinId": stdin_id,
                        "toolName": tool_name,
                        "prompt": prompt,
                        "createdAt": turn_created_at,
                    }));
                }
            }
        }
    }
}

fn scope_label_for_binding(
    kind: &str,
    project_path: &str,
    coordinator_title: Option<&str>,
) -> String {
    if kind == "router" {
        return coordinator_title
            .filter(|s| !s.is_empty())
            .unwrap_or("Global Router")
            .to_owned();
    }
    if kind == "watchdog" {
        return coordinator_title
            .filter(|s| !s.is_empty())
            .unwrap_or("Watchdog")
            .to_owned();
    }
    let name = path_basename(project_path);
    match coordinator_title.filter(|s| !s.is_empty()) {
        Some(title) if !name.is_empty() && !title.eq_ignore_ascii_case(&name) => {
            format!("{name} · {title}")
        }
        Some(title) => title.to_owned(),
        None if !name.is_empty() => name,
        None => "Project Coordinator".to_owned(),
    }
}

async fn handle_attention_read(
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
    let q_prefix = format!("{owner}:");
    let outbox_prefix = format!("u{owner}/outbox/");
    let owner_attn_prefix = format!("{owner}:");
    let mut busy_q = Map::new();
    busy_q.insert("user_id".to_owned(), Value::from(owner));
    busy_q.insert(
        "task_kinds".to_owned(),
        json!([
            "conversation-attempt",
            tofu_contracts::conversation_dispatch::PLANNER_JOB_KIND
        ]),
    );

    let bindings_fut = async {
        let mut all_rows: Vec<Value> = Vec::new();
        let mut after_key = String::new();
        loop {
            let rows = router::coordination_binding_page_with_limit(
                routes,
                owner,
                &after_key,
                router::RECORD_LIST_PROTOCOL_MAX_PAGE,
            )
            .await?;
            let count = rows.len();
            let last_key = rows
                .last()
                .and_then(|row| row.get("key"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            all_rows.extend(rows);
            if count < router::RECORD_LIST_PROTOCOL_MAX_PAGE
                || last_key.is_empty()
                || last_key == after_key
            {
                break;
            }
            after_key = last_key;
        }
        let mut row_items: Vec<(String, &Value)> = Vec::with_capacity(all_rows.len());
        for row in &all_rows {
            if let Some(raw_proj) = row
                .get("value")
                .and_then(|v| v.get("projectPath"))
                .and_then(Value::as_str)
            {
                let norm = normalize_project_path(raw_proj);
                if !norm.is_empty() {
                    row_items.push((norm, row));
                }
            }
        }
        let resolved =
            router::resolve_coordination_binding_rows_batch(routes, owner, row_items).await;
        let available: Vec<router::CoordinationBinding> = resolved
            .into_iter()
            .filter_map(Result::ok)
            .filter(|b| b.availability == "available" && !b.conversation_id.is_empty())
            .collect();
        let project_paths: Vec<String> = available
            .iter()
            .filter(|b| b.project_path != home && b.project_path != watchdog)
            .map(|b| b.project_path.clone())
            .collect();
        let (heads, reports, redline_snapshots) = tokio::join!(
            projects::read_progress_heads_batch(routes, owner, &available),
            projects::coordinator_report_metadata_batch(routes, owner, &available),
            join_all(project_paths.iter().map(|pp| async move {
                let snap = project_dispatch_service::load_snapshot(routes, owner, pp).await;
                (pp.clone(), snap)
            })),
        );
        Ok::<_, RouteStorageError>((available, heads, reports, redline_snapshots))
    };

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

    let (bindings_res, busy_jobs_res, questions_res, outbox_res, owner_attn_res, lifecycle_records) = tokio::join!(
        bindings_fut,
        routes.query("worker_job.active.list", busy_q),
        router::list_namespace_records(routes, owner, router::QUESTIONS_NAMESPACE, &q_prefix),
        router::list_namespace_records(routes, owner, CHANNELS_NAMESPACE, &outbox_prefix),
        router::list_namespace_records(
            routes,
            owner,
            OWNER_ATTENTION_NAMESPACE,
            &owner_attn_prefix
        ),
        lifecycle_fut,
    );

    let (available_bindings, progress_heads, report_views, redline_snapshots) = match bindings_res {
        Ok(tuple) => tuple,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    // Scan live running/queued conversations for active ask_human / write_approval / stdin gates.
    let mut active_conv_ids: BTreeSet<String> = BTreeSet::new();
    let mut live_assignment_ids: HashSet<String> = HashSet::new();
    if let Ok(Value::Array(jobs)) = busy_jobs_res {
        for job in &jobs {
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

    let mut live_gates = LiveTurnGates {
        questions: Vec::new(),
        write_approvals: Vec::new(),
        stdin_requests: Vec::new(),
    };
    if !active_conv_ids.is_empty() {
        let ids: Vec<String> = active_conv_ids.iter().cloned().collect();
        let payloads: Vec<Map<String, Value>> = ids
            .iter()
            .map(|cid| {
                Map::from_iter([
                    ("conversation_id".to_owned(), Value::String(cid.clone())),
                    ("user_id".to_owned(), Value::from(owner)),
                    ("window_limit".to_owned(), Value::from(2i64)),
                ])
            })
            .collect();
        if let Ok(snapshots) = routes.query_many("turn.sync.snapshot", payloads).await {
            for (cid, snap) in ids.iter().zip(snapshots.iter()) {
                extract_live_gates_from_snapshot(cid, snap, &mut live_gates);
            }
        }
    }

    // Collect every conversation ID whose title we want for clean display labels.
    let mut binding_by_conv: HashMap<String, (&'static str, String, i64)> = HashMap::new();
    let mut conv_by_project: HashMap<String, String> = HashMap::new();
    let mut title_conv_ids: BTreeSet<String> = BTreeSet::new();
    for binding in &available_bindings {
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
    let parsed_questions: Vec<(String, String, Value)> = questions_res
        .unwrap_or_default()
        .iter()
        .filter_map(|row| projects::parse_open_question_record(owner, row))
        .collect();
    for (cid, _, _) in &parsed_questions {
        title_conv_ids.insert(cid.clone());
    }
    let owner_attn_rows = owner_attn_res.unwrap_or_default();
    for row in &owner_attn_rows {
        if let Some(cid) = row
            .pointer("/value/coordinatorId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            title_conv_ids.insert(cid.to_owned());
        }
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

    // 1. Live `ask_human` / `request_approval` gates from running Turns across ALL conversations.
    for (cid, turn_id, ordinal, pq) in live_gates.questions {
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
        let tier = if pq.blocking {
            "blocking_gate"
        } else {
            "decision"
        };
        let mut src = resolve_scope(&cid, None);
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
            "recommendation": pq.recommendation.unwrap_or_default(),
            "createdAt": 0,
            "source": src,
            "actions": actions,
        }));
        question_item_idx.insert(key, idx);
    }

    // 2. Live `write_approval` gates from running Turns.
    for row in live_gates.write_approvals {
        let cid = row["conversationId"].as_str().unwrap_or("");
        let approval_id = row["approvalId"].as_str().unwrap_or("");
        if cid.is_empty() || approval_id.is_empty() {
            continue;
        }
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
    for row in live_gates.stdin_requests {
        let cid = row["conversationId"].as_str().unwrap_or("");
        let stdin_id = row["stdinId"].as_str().unwrap_or("");
        if cid.is_empty() || stdin_id.is_empty() {
            continue;
        }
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
        .zip(progress_heads.into_iter())
        .zip(report_views.into_iter())
    {
        let cid = &binding.conversation_id;
        let project_path = &binding.project_path;
        let active_qids = open_question_ids_by_conv
            .get(cid)
            .cloned()
            .unwrap_or_default();
        let base_src = resolve_scope(cid, Some(project_path));

        if let Ok(Some(head)) = head_res {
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
    for (project_path, snap_res) in redline_snapshots {
        let Ok(snapshot) = snap_res else {
            continue;
        };
        let coord_id = conv_by_project
            .get(&project_path)
            .cloned()
            .unwrap_or_default();
        let base_src = if !coord_id.is_empty() {
            resolve_scope(&coord_id, Some(&project_path))
        } else {
            json!({
                "scope": "project",
                "scopeLabel": path_basename(&project_path),
                "projectPath": project_path,
            })
        };
        for card in live_redline_decisions(&snapshot, now_ms) {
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
    for row in outbox_res.unwrap_or_default() {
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
    });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

fn headers_with_idempotency(headers: &HeaderMap, fallback_key: &str) -> HeaderMap {
    let mut out = headers.clone();
    if !out.contains_key("idempotency-key") {
        if let Ok(val) = HeaderValue::from_str(fallback_key) {
            out.insert(HeaderName::from_static("idempotency-key"), val);
        }
    }
    if !out.contains_key("content-type") {
        out.insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        );
    }
    out
}

fn require_non_empty<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{key} is required"))
}

async fn acknowledge_owner_attention_record(
    routes: &NativeRoutes,
    owner: i64,
    record_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let key = format!("{owner}:{record_id}");
    for _ in 0..8 {
        let mut get_p = Map::new();
        get_p.insert(
            "namespace".to_owned(),
            Value::String(OWNER_ATTENTION_NAMESPACE.to_owned()),
        );
        get_p.insert("key".to_owned(), Value::String(key.clone()));
        get_p.insert("user_id".to_owned(), Value::from(owner));
        let current = match routes.query("record.get", get_p).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let Some(row_obj) = current.as_object() else {
            return v4_not_found(method, "Owner attention record not found", path, request_id);
        };
        let (Some(mut val), Some(ver)) = (
            row_obj.get("value").and_then(Value::as_object).cloned(),
            row_obj.get("version").and_then(is_strict_int),
        ) else {
            return v4_not_found(method, "Owner attention record not found", path, request_id);
        };
        if val.get("owner").and_then(is_strict_int) != Some(owner) {
            return v4_not_found(method, "Owner attention record not found", path, request_id);
        }
        if val.get("status").and_then(Value::as_str) == Some("resolved") {
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "recordId": record_id, "status": "resolved", "alreadyResolved": true }),
                request_id,
            );
        }
        let now_ms = now_millis();
        val.insert("status".to_owned(), Value::String("resolved".to_owned()));
        val.insert("resolvedAtMs".to_owned(), Value::from(now_ms));
        val.insert("resolvedBy".to_owned(), Value::from(owner));
        let mut put_p = Map::new();
        put_p.insert(
            "namespace".to_owned(),
            Value::String(OWNER_ATTENTION_NAMESPACE.to_owned()),
        );
        put_p.insert("key".to_owned(), Value::String(key.clone()));
        put_p.insert("user_id".to_owned(), Value::from(owner));
        put_p.insert("value".to_owned(), Value::Object(val));
        put_p.insert("expected_version".to_owned(), Value::from(ver));
        let cmd_id = format!(
            "owner-attn-ack:{owner}:{}:{ver}",
            &sha256_hex(record_id.as_bytes())[..16]
        );
        match routes.command("record.put", put_p, Some(cmd_id)).await {
            Ok(_) => {
                routes.notify_attention_changed(owner, "owner_attention_record");
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "recordId": record_id, "status": "resolved", "resolvedAtMs": now_ms }),
                    request_id,
                );
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
    v4_conflict(
        method,
        "Concurrent update while acknowledging owner attention record",
        path,
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_attention_act(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_conversations_owner(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let kind = match require_non_empty(&parsed, "kind") {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let action = match require_non_empty(&parsed, "action") {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let fallback_idem = format!("attention-act:{request_id}");
    let fwd_headers = headers_with_idempotency(headers, &fallback_idem);

    let resp = match (kind, action) {
        // 1. Answer ask_human / request_user_decision via canonical supervision intervene(answer).
        ("ask_human" | "request_user_decision", "answer") => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let guidance_id = match require_non_empty(&parsed, "guidanceId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let response_text = match require_non_empty(&parsed, "response") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = format!("/api/v4/conversations/{conv_id}/intervene");
            let fwd_body = serde_json::to_vec(&json!({
                "action": "answer",
                "guidance_id": guidance_id,
                "response": response_text,
                "reason": "attention_center_answer",
            }))
            .unwrap_or_default();
            conversations::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Conversation intervene unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 2. Confirm default on non-blocking owner question.
        ("ask_human" | "request_user_decision", "confirm_default") => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let guidance_id = match require_non_empty(&parsed, "guidanceId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_body = serde_json::to_vec(&json!({
                "coordinatorId": conv_id,
                "guidanceId": guidance_id,
            }))
            .unwrap_or_default();
            router::handle(
                routes,
                method,
                "/api/v4/router/questions/confirm-default",
                None,
                &fwd_headers,
                &fwd_body,
                peer_ip,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "Confirm default unavailable", path, request_id)
            })
        }
        // 3. Approve / deny live write-approval gate.
        ("write_approval", "approve" | "deny") => {
            let approval_id = match require_non_empty(&parsed, "approvalId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_body = serde_json::to_vec(&json!({
                "approvalId": approval_id,
                "approved": action == "approve",
            }))
            .unwrap_or_default();
            project_workspace::handle(
                routes,
                method,
                "/api/v4/project/write-approval",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| v4_not_found(method, "Write approval unavailable", path, request_id))
        }
        // 4. Send stdin text or EOF to a waiting subprocess.
        ("stdin_request", "send_stdin" | "send_eof") => {
            let stdin_id = match require_non_empty(&parsed, "stdinId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let input_text = parsed.get("input").and_then(Value::as_str).unwrap_or("");
            let fwd_body = serde_json::to_vec(&json!({
                "stdinId": stdin_id,
                "input": input_text,
                "eof": action == "send_eof",
                "convId": conv_id,
            }))
            .unwrap_or_default();
            conversations::handle(
                routes,
                method,
                "/api/v4/chat/stdin-response",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| v4_not_found(method, "Stdin response unavailable", path, request_id))
        }
        // 5. Explicitly recheck & wake Coordinator for an owner_action or dangling_decision task.
        ("board_owner_action" | "dangling_decision", "recheck") => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let task_key = parsed
                .get("taskKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mode = if kind == "dangling_decision" {
                "dangling_decision"
            } else {
                "owner_action"
            };
            let reason = parsed
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if kind == "dangling_decision" {
                    "Owner requested Coordinator to review or unblock dangling decision"
                } else {
                    "Owner confirmed external prerequisite handled; re-check and proceed"
                });
            let mut body_obj = Map::new();
            body_obj.insert("path".to_owned(), json!(project_path));
            body_obj.insert("mode".to_owned(), json!(mode));
            body_obj.insert("reason".to_owned(), json!(reason));
            if let Some(tk) = task_key {
                body_obj.insert("task_keys".to_owned(), json!([tk]));
            }
            let fwd_body = serde_json::to_vec(&Value::Object(body_obj)).unwrap_or_default();
            projects::handle(
                routes,
                method,
                "/api/v4/project/coordination/progress/revive",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "Progress revive unavailable", path, request_id)
            })
        }
        // 6. Send direct owner instruction to the owning Coordinator / conversation (bound to task context).
        (
            "board_owner_action" | "dangling_decision" | "overdue_commitment" | "blocked_report"
            | "decision_report",
            "reply",
        ) => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let message = match require_non_empty(&parsed, "message") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let task_title = parsed
                .get("taskTitle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let task_key = parsed
                .get("taskKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let formatted = match (task_title, task_key) {
                (Some(title), Some(key)) => {
                    format!("关于看板任务「{title}」（taskKey: {key}）：\n{message}")
                }
                (Some(title), None) => format!("关于看板任务「{title}」：\n{message}"),
                _ => message.to_owned(),
            };
            let fwd_path = format!("/api/v4/conversations/{conv_id}/intervene");
            let fwd_body = serde_json::to_vec(&json!({
                "action": "steer",
                "message": formatted,
                "reason": "attention_center_owner_reply",
            }))
            .unwrap_or_default();
            conversations::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Conversation intervene unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 7. Resolve a live DAG redline decision.
        ("dag_redline", "resolve") => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let decision_id = match require_non_empty(&parsed, "decisionId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let chosen_option_id = match require_non_empty(&parsed, "chosenOptionId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = format!("/api/v4/projects/decisions/{decision_id}/resolve");
            let query = format!(
                "path={}",
                crate::routes::percent_encode_component(project_path)
            );
            let fwd_body = serde_json::to_vec(&json!({
                "chosenOptionId": chosen_option_id,
            }))
            .unwrap_or_default();
            projects::handle(
                routes,
                method,
                &fwd_path,
                Some(&query),
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "DAG decision resolve unavailable", path, request_id)
            })
        }
        // 8. Approve / deny server lifecycle approval (admin scope enforced by config_surface).
        ("lifecycle_approval", "approve" | "deny") => {
            let approval_id = match require_non_empty(&parsed, "approvalId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = format!("/api/v4/update/lifecycle-approvals/{approval_id}/decide");
            let fwd_body = serde_json::to_vec(&json!({
                "decision": if action == "approve" { "approve" } else { "deny" },
            }))
            .unwrap_or_default();
            config_surface::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                &fwd_body,
                peer_ip,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Lifecycle approval decide unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 9. Approve / discard channel outbox draft.
        ("outbox_draft", "approve" | "discard") => {
            let item_id = match require_non_empty(&parsed, "itemId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let suffix = if action == "approve" {
                "approve"
            } else {
                "discard"
            };
            let fwd_path = format!("/api/v4/channels/outbox/{item_id}/{suffix}");
            channels::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                b"{}",
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Channel outbox action unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 10. Mark unread coordinator report as read.
        ("blocked_report" | "decision_report" | "delivery_report", "mark_read") => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let turn_id = match require_non_empty(&parsed, "turnId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let binding_rev = parsed
                .get("bindingRevision")
                .and_then(is_strict_int)
                .unwrap_or(0);
            let fwd_body = serde_json::to_vec(&json!({
                "path": project_path,
                "conversationId": conv_id,
                "bindingRevision": binding_rev,
                "turnId": turn_id,
            }))
            .unwrap_or_default();
            projects::handle(
                routes,
                method,
                "/api/v4/project/coordination/reports/read",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "Report mark-read unavailable", path, request_id)
            })
        }
        // 11. Acknowledge durable owner-attention record (`router.owner.attention.v1`).
        ("owner_attention_record", "acknowledge") => {
            let record_id = match require_non_empty(&parsed, "recordId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return acknowledge_owner_attention_record(
                routes, owner, record_id, method, path, request_id,
            )
            .await;
        }
        _ => {
            return v4_bad_request(
                method,
                &format!("Unsupported attention action ({kind}, {action})"),
                path,
                request_id,
            );
        }
    };

    if resp.status().is_success() {
        routes.notify_attention_changed(owner, kind);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};
    use tofu_turn_lifecycle::task_history::progress_head_key;

    fn test_auth(owner: i64, scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: format!("test-key-{owner}"),
            name: "test".to_owned(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: format!("acct-{owner}"),
            tenant_id: None,
        }
    }

    struct MockAttentionStore {
        records: Mutex<HashMap<(String, String), (Value, i64)>>,
        active_jobs: Mutex<Vec<Value>>,
        snapshots: Mutex<HashMap<String, Value>>,
        conversations: Mutex<HashMap<String, Value>>,
    }

    impl MockAttentionStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(HashMap::new()),
                active_jobs: Mutex::new(Vec::new()),
                snapshots: Mutex::new(HashMap::new()),
                conversations: Mutex::new(HashMap::new()),
            }
        }

        fn put_record(&self, ns: &str, key: &str, value: Value, version: i64) {
            self.records
                .lock()
                .unwrap()
                .insert((ns.to_owned(), key.to_owned()), (value, version));
        }

        fn put_conv(&self, id: &str, title: &str, project_path: Option<&str>) {
            let mut settings = Map::new();
            if let Some(pp) = project_path {
                settings.insert("projectPath".to_owned(), json!(pp));
            }
            self.conversations.lock().unwrap().insert(
                id.to_owned(),
                json!({
                    "metadata": {
                        "id": id,
                        "title": title,
                        "settings": Value::Object(settings),
                    }
                }),
            );
        }
    }

    impl ApiStoragePort for MockAttentionStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let after_key = payload
                        .get("after_key")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut rows: Vec<(String, Value, i64)> = self
                        .records
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|((rns, rkey), _)| {
                            rns == ns
                                && rkey.starts_with(prefix)
                                && (after_key.is_empty() || rkey.as_str() > after_key)
                        })
                        .map(|((_, k), (v, ver))| (k.clone(), v.clone(), *ver))
                        .collect();
                    rows.sort_by(|a, b| a.0.cmp(&b.0));
                    Ok(Value::Array(
                        rows.into_iter()
                            .map(|(k, v, ver)| json!({ "key": k, "value": v, "version": ver }))
                            .collect(),
                    ))
                }
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .records
                        .lock()
                        .unwrap()
                        .get(&(ns.to_owned(), key.to_owned()))
                        .map(|(v, ver)| json!({ "key": key, "value": v, "version": ver }))
                        .unwrap_or(Value::Null))
                }
                "worker_job.active.list" => {
                    Ok(Value::Array(self.active_jobs.lock().unwrap().clone()))
                }
                "turn.sync.snapshot" => {
                    let cid = payload
                        .get("conversation_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Ok(self
                        .snapshots
                        .lock()
                        .unwrap()
                        .get(cid)
                        .cloned()
                        .unwrap_or_else(|| json!({ "turns": [] })))
                }
                "conversation.get" => {
                    let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .conversations
                        .lock()
                        .unwrap()
                        .get(cid)
                        .cloned()
                        .unwrap_or(Value::Null))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "record.put" {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                let mut map = self.records.lock().unwrap();
                let next_ver = map
                    .get(&(ns.to_owned(), key.to_owned()))
                    .map(|(_, v)| v + 1)
                    .unwrap_or(1);
                map.insert((ns.to_owned(), key.to_owned()), (val, next_ver));
                return Ok(json!({ "version": next_ver }));
            }
            Ok(json!({ "ok": true }))
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn attention_read_aggregates_dedups_and_classifies_owner_action_and_empty_turn_questions()
    {
        let store = Arc::new(MockAttentionStore::new());
        let owner = 1i64;
        let proj = "/workspace/ToFu";
        let coord_id = "coord-tofu";
        let chat_id = "chat-personal-1";

        store.put_conv(coord_id, "ToFu Lead", Some(proj));
        store.put_conv(chat_id, "Personal Debug Chat", None);

        // Bind project coordinator.
        let digest = sha256_hex(proj.as_bytes());
        store.put_record(
            "project.coordination.binding.v1",
            &format!("{owner}:{digest}"),
            json!({
                "user_id": owner,
                "projectPath": proj,
                "conversationId": coord_id,
            }),
            2,
        );

        // Open request_user_decision with empty turnId (legacy bug: previously dropped!).
        store.put_record(
            router::QUESTIONS_NAMESPACE,
            &format!("{owner}:{coord_id}:hg_legacy123"),
            json!({
                "owner": owner,
                "guidanceId": "hg_legacy123",
                "coordinatorId": coord_id,
                "projectPath": proj,
                "turnId": "",
                "question": "Keep legacy cache format?",
                "recommendation": "Option A",
                "options": ["Option A", "Option B"],
                "blocking": false,
                "status": "open",
                "createdAt": "2026-12-21T03:00:00Z",
                "createdAtMs": 1_797_822_000_000i64,
            }),
            1,
        );

        // Board with 1 owner_decision referencing hg_legacy123 (must merge, zero duplicate!),
        // 1 needs_external_resource requiring owner action (must classify as owner_action!),
        // and 1 dangling_decision (must classify as exception!).
        let head_key = progress_head_key(owner as u64, proj);
        store.put_record(
            "project.coordinator.progress.v1",
            &head_key,
            json!({
                "scope": {
                    "owner": owner,
                    "projectPath": proj,
                    "coordinatorId": coord_id,
                    "bindingRevision": 2,
                },
                "taskKeys": [
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "cccccccccccccccccccccccccccccccc"
                ],
                "board": {
                    "revision": 9,
                    "summary": "Waiting on owner",
                    "updatedAt": 1_797_824_000_000i64,
                    "tasks": [
                        {
                            "title": "Cache format choice",
                            "status": "pending",
                            "blocker": {
                                "kind": "needs_owner_decision",
                                "questionId": "hg_legacy123",
                                "question": "Keep legacy cache format?"
                            }
                        },
                        {
                            "title": "Fix P0 cost branch landing",
                            "status": "pending",
                            "blocker": {
                                "kind": "needs_external_resource",
                                "resource": "26 overlapping uncommitted edits in canonical checkout",
                                "check": "git status --porcelain overlap == 0",
                                "ownerAction": "请 owner 提交或移走主工作区重叠改动（或确认放弃）"
                            }
                        },
                        {
                            "title": "Ghost decision row",
                            "status": "pending",
                            "blocker": {
                                "kind": "needs_owner_decision",
                                "questionId": "hg_gone",
                                "question": "Does not exist"
                            }
                        }
                    ]
                }
            }),
            1,
        );

        // Active personal chat with a live blocking ask_human gate and a live stdin gate.
        store.active_jobs.lock().unwrap().push(json!({
            "userId": owner,
            "conversationId": chat_id,
            "taskId": "task-1",
            "status": "running",
        }));
        store.snapshots.lock().unwrap().insert(
            chat_id.to_owned(),
            json!({
                "turns": [
                    {
                        "turnId": "turn-live-1",
                        "ordinal": 3,
                        "status": "running",
                        "createdAt": 1_797_824_100_000i64,
                        "projection": {
                            "toolRounds": [
                                {
                                    "toolName": "ask_human",
                                    "status": "awaiting_human",
                                    "guidanceId": "hg_chat_live",
                                    "guidanceQuestion": "Run full migration now?",
                                    "guidanceType": "choice",
                                    "guidanceOptions": [{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}]
                                },
                                {
                                    "toolName": "run_command",
                                    "status": "awaiting_stdin",
                                    "stdinId": "stdin-42",
                                    "stdinPrompt": "Enter passphrase:"
                                }
                            ]
                        }
                    }
                ]
            }),
        );

        // Outbox draft + open durable owner-attention record.
        store.put_record(
            CHANNELS_NAMESPACE,
            &format!("u{owner}/outbox/draft-1"),
            json!({
                "id": "draft-1",
                "state": "draft",
                "thread": "dx/group-1",
                "text": "Release notes ready to post",
                "createdAtMs": 1_797_824_200_000i64,
            }),
            1,
        );
        store.put_record(
            OWNER_ATTENTION_NAMESPACE,
            &format!("{owner}:attn-term-1"),
            json!({
                "id": "attn-term-1",
                "owner": owner,
                "kind": "board_terminal_without_delivery",
                "projectPath": proj,
                "coordinatorId": coord_id,
                "terminalTaskCount": 2,
                "tasks": [{"title": "Ship fix", "status": "completed"}],
                "createdAtMs": 1_797_824_300_000i64,
                "status": "open",
            }),
            1,
        );

        let routes = NativeRoutes::with_store(store.clone());
        let auth = test_auth(owner, &["conversations", "chat"]);
        let resp = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            Some(&auth),
            "req-1",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        let data = &body["data"];
        let items = data["items"].as_array().unwrap();

        // Expected items (in tier order):
        // blocking_gate: ask_human (hg_chat_live), stdin_request (stdin-42) -> 2
        // decision: merged request_user_decision (hg_legacy123 + taskKey aaaa...), outbox_draft -> 2
        // owner_action: Fix P0 cost branch landing (bbbb...) -> 1
        // exception: Ghost decision row (dangling_decision) -> 1
        // deliverable: attn-term-1 (owner_attention_record) -> 1
        assert_eq!(data["counts"]["blockingGate"], json!(2), "{data}");
        assert_eq!(data["counts"]["decision"], json!(2), "{data}");
        assert_eq!(data["counts"]["ownerAction"], json!(1), "{data}");
        assert_eq!(data["counts"]["exception"], json!(1), "{data}");
        assert_eq!(data["counts"]["deliverable"], json!(1), "{data}");
        assert_eq!(data["counts"]["actionRequired"], json!(5), "{data}");
        assert_eq!(data["counts"]["updates"], json!(2), "{data}");
        assert_eq!(items.len(), 7, "{data}");

        // Verify legacy empty-turnId question merged with board taskKey (zero duplicate!).
        let merged_q = items
            .iter()
            .find(|it| it["id"] == "att:question:coord-tofu:hg_legacy123")
            .expect("merged question must be present");
        assert_eq!(
            merged_q["source"]["taskKey"],
            json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(merged_q["recommendation"], json!("Option A"));
        assert_eq!(merged_q["createdAt"], json!(1_797_822_000_000i64));

        // Verify owner_action carries structured fields separately (human-first, check separate!).
        let oa = items
            .iter()
            .find(|it| it["kind"] == "board_owner_action")
            .expect("owner_action card must exist");
        assert_eq!(oa["tier"], json!("owner_action"));
        assert_eq!(oa["headline"], json!("Fix P0 cost branch landing"));
        assert_eq!(
            oa["whatToDo"],
            json!("请 owner 提交或移走主工作区重叠改动（或确认放弃）")
        );
        assert_eq!(
            oa["checkCondition"],
            json!("git status --porcelain overlap == 0")
        );

        // Verify acknowledging owner_attention_record resolves it cleanly.
        let ack_body = serde_json::to_vec(&json!({
            "kind": "owner_attention_record",
            "action": "acknowledge",
            "recordId": "attn-term-1",
        }))
        .unwrap();
        let mut ack_headers = HeaderMap::new();
        ack_headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let ack_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &ack_headers,
            &ack_body,
            None,
            Some(&auth),
            "req-2",
        )
        .await
        .unwrap();
        assert_eq!(ack_resp.status(), StatusCode::OK);

        // Re-read attention: deliverable count drops to 0.
        let resp2 = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            Some(&auth),
            "req-3",
        )
        .await
        .unwrap();
        let data2 = &read_json(resp2).await["data"];
        assert_eq!(data2["counts"]["deliverable"], json!(0));
    }

    #[tokio::test]
    async fn attention_enforces_auth_and_scope_fail_closed() {
        let store = Arc::new(MockAttentionStore::new());
        let routes = NativeRoutes::with_store(store);

        // Unauthenticated -> 401
        let unauth = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            None,
            "req-u1",
        )
        .await
        .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Missing conversations scope -> 403
        let no_scope = test_auth(1, &["capabilities"]);
        let forbidden = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            Some(&no_scope),
            "req-u2",
        )
        .await
        .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    }
}
