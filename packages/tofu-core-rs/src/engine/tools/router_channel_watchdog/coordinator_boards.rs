//! Read-only cross-coordinator task-board projection for the Global Router.
//!
//! Mirrors the `GET /api/v4/project/coordination/summary` aggregation over the
//! same owner-scoped durable records (`project.coordination.binding.v1`,
//! `project.coordinator.progress.v1`, `router.proactive.questions.v1`,
//! `project.worker.assignment.v1`, `worker_job.active.list`) because engine
//! tools execute directly against `StorageV2Client` (no HTTP loopback).
//!
//! The Global Router owns only its own board (`update_task_progress`); this
//! tool is how it sees every Coordinator's board with attribution before
//! answering the owner about parked tasks or what is needed from them.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::engine::tools::coordination_runtime::{
    job_conversation_id, list_active_conversation_jobs, list_owned_assignments,
    normalize_project_path, read_conversation_doc, record_get, record_list_all, router_home_path,
    watchdog_home_path, CoordinationContext, COORDINATION_BINDING_NAMESPACE, QUESTIONS_NAMESPACE,
};
use crate::engine::types::ToolRun;

/// Coordinator board head namespace (`project.coordinator.progress.v1`).
fn progress_head_namespace() -> &'static str {
    tofu_contracts::coordinator_board::namespace()
}

fn json_truthy(value: Option<&Value>) -> bool {
    tofu_contracts::py_compat::py_truthy_opt(value)
}

fn is_running_job_status(job: &Value) -> bool {
    let Some(status) = job
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    matches!(
        status.to_ascii_lowercase().as_str(),
        "running" | "in_progress" | "active" | "claimed"
    )
}

fn conversation_title_from_doc(doc: &Value) -> Option<String> {
    tofu_turn_lifecycle::supervision::conversation_title_from_doc(doc)
}

/// Same availability semantics as the light coordination binding
/// (`finalize_coordination_binding` in `tofu-front-host`).
fn binding_availability(
    project_path: &str,
    conversation_id: &str,
    conv_doc: &Value,
) -> &'static str {
    if conversation_id.is_empty() {
        return "unbound";
    }
    let settings_ok = conv_doc
        .as_object()
        .and_then(|c| c.get("metadata"))
        .and_then(Value::as_object)
        .and_then(|m| m.get("settings"))
        .and_then(Value::as_object)
        .is_some_and(|s| {
            let proj = s.get("projectPath").and_then(Value::as_str).unwrap_or("");
            normalize_project_path(proj) == project_path
                && !json_truthy(s.get("archived"))
                && !json_truthy(s.get("readOnly"))
        });
    if settings_ok {
        "available"
    } else {
        "unavailable"
    }
}

fn parse_open_question_record(owner: u64, row: &Value) -> Option<(String, String, Value)> {
    let val = row.get("value").and_then(Value::as_object)?;
    if val.get("owner").and_then(Value::as_i64) != Some(owner as i64) {
        return None;
    }
    if json_truthy(val.get("answeredAt"))
        || json_truthy(val.get("withdrawnAt"))
        || json_truthy(val.get("defaultAcceptedAt"))
        || val
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| !matches!(s, "open" | "pending"))
    {
        return None;
    }
    let cid = val
        .get("coordinatorId")
        .or_else(|| val.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let gid = val
        .get("guidanceId")
        .or_else(|| val.get("questionId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let turn_id = val
        .get("turnId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let ordinal = val.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
    let blocking = val.get("blocking").and_then(Value::as_bool).unwrap_or(true);
    let question = val
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let default_text = val
        .get("defaultText")
        .or_else(|| val.get("default"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let created_at = val
        .get("createdAtMs")
        .and_then(Value::as_i64)
        .or_else(|| val.get("createdAt").and_then(Value::as_i64))
        .or_else(|| {
            val.get("createdAt")
                .and_then(|v| tofu_turn_lifecycle::commitments::due_ms(v).ok())
        })
        .unwrap_or(0)
        .max(0);
    Some((
        cid.to_owned(),
        gid.to_owned(),
        json!({
            "conversationId": cid,
            "turnId": turn_id,
            "ordinal": ordinal,
            "guidanceId": gid,
            "blocking": blocking,
            "question": question,
            "defaultText": default_text,
            "createdAt": created_at,
        }),
    ))
}

/// Extract the scoped board tasks of one binding from its progress head.
/// Mirrors `extract_scoped_progress_head` in `tofu-front-host`.
fn scoped_board_tasks(
    head_row: &Value,
    owner: u64,
    project_path: &str,
    conversation_id: &str,
    revision: i64,
) -> Vec<Value> {
    let value = head_row.get("value").and_then(Value::as_object);
    let scope_ok = value
        .and_then(|v| v.get("scope"))
        .and_then(Value::as_object)
        .is_some_and(|s| {
            s.get("owner").and_then(Value::as_i64) == Some(owner as i64)
                && s.get("projectPath").and_then(Value::as_str) == Some(project_path)
                && s.get("coordinatorId").and_then(Value::as_str) == Some(conversation_id)
                && s.get("bindingRevision").and_then(Value::as_i64) == Some(revision)
        });
    if !scope_ok {
        return Vec::new();
    }
    value
        .and_then(|v| v.get("board"))
        .and_then(Value::as_object)
        .and_then(|b| b.get("tasks"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn compact_open_task(task: &Value) -> Option<Value> {
    let obj = task.as_object()?;
    let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "pending" | "in_progress") {
        return None;
    }
    let mut out = Map::new();
    out.insert(
        "title".to_owned(),
        Value::String(
            obj.get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert("status".to_owned(), Value::String(status.to_owned()));
    if let Some(progress) = obj
        .get("progress")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        out.insert("progress".to_owned(), Value::String(progress.to_owned()));
    }
    if let Some(blocker) = obj.get("blocker").filter(|v| v.is_object()) {
        out.insert("blocker".to_owned(), blocker.clone());
    }
    if let Some(due) = obj
        .get("due")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        out.insert("due".to_owned(), Value::String(due.to_owned()));
    }
    Some(Value::Object(out))
}

/// Attention pins owner-facing blockers first: `needs_owner_decision`, then
/// `needs_external_resource`.
fn attention_rank(blocker_kind: &str) -> Option<u8> {
    match blocker_kind {
        "needs_owner_decision" => Some(0),
        "needs_external_resource" => Some(1),
        _ => None,
    }
}

struct BindingRow {
    kind: &'static str,
    project_path: String,
    conversation_id: String,
    revision: i64,
}

pub(in crate::engine::tools) fn tool_get_coordinator_task_boards(
    cc: &CoordinationContext<'_>,
    _args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let rows = match record_list_all(
        cc.storage.client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
    ) {
        Ok(rows) => rows,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading coordinator bindings: {err}"),
                is_error: true,
            }
        }
    };

    let router_home = cc.data_root.map(|r| router_home_path(r, owner));
    let watchdog_home = cc.data_root.map(|r| watchdog_home_path(r, owner));

    let mut bindings: Vec<BindingRow> = Vec::new();
    for row in &rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        let Some(raw_proj) = val.get("projectPath").and_then(Value::as_str) else {
            continue;
        };
        let norm = normalize_project_path(raw_proj);
        if norm.is_empty() {
            continue;
        }
        // Ownership integrity: the binding must belong to this owner.
        if val.get("user_id").and_then(Value::as_i64) != Some(owner as i64) {
            continue;
        }
        let kind = if router_home.as_deref() == Some(norm.as_str()) {
            "router"
        } else if watchdog_home.as_deref() == Some(norm.as_str()) {
            "watchdog"
        } else {
            "project"
        };
        let conversation_id = val
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let revision = row.get("version").and_then(Value::as_i64).unwrap_or(0);
        bindings.push(BindingRow {
            kind,
            project_path: norm,
            conversation_id,
            revision,
        });
    }
    bindings.sort_by(|a, b| {
        let rank = |k: &str| match k {
            "router" => 0,
            "watchdog" => 1,
            _ => 2,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.project_path.cmp(&b.project_path))
    });

    // Active jobs, worker assignments, and open questions are read once.
    let active_jobs =
        list_active_conversation_jobs(cc.storage.client, owner, None).unwrap_or_default();
    let mut busy_convs: HashSet<String> = HashSet::new();
    for job in &active_jobs {
        let job_owner = job
            .get("userId")
            .or_else(|| job.get("user_id"))
            .and_then(Value::as_i64);
        if job_owner.is_some_and(|u| u != owner as i64) {
            continue;
        }
        if !is_running_job_status(job) {
            continue;
        }
        if let Some(cid) = job_conversation_id(job) {
            busy_convs.insert(cid.to_owned());
        }
    }
    let workers = list_owned_assignments(cc.storage.client, owner).unwrap_or_default();
    let question_rows = record_list_all(
        cc.storage.client,
        owner,
        QUESTIONS_NAMESPACE,
        Some(&format!("{owner}:")),
    )
    .unwrap_or_default();
    let mut questions_by_coord: HashMap<String, Vec<Value>> = HashMap::new();
    for row in &question_rows {
        if let Some((cid, _gid, entry)) = parse_open_question_record(owner, row) {
            questions_by_coord.entry(cid).or_default().push(entry);
        }
    }

    // One batch `conversation.get` supplies both the coordinator display title
    // and the availability settings check.
    let conv_ids: Vec<String> = bindings
        .iter()
        .filter(|b| !b.conversation_id.is_empty())
        .map(|b| b.conversation_id.clone())
        .collect();
    let mut conv_docs: HashMap<String, Value> = HashMap::new();
    if !conv_ids.is_empty() {
        let payloads: Vec<(String, Option<Map<String, Value>>)> = conv_ids
            .iter()
            .map(|cid| {
                let mut p = Map::new();
                p.insert("conv_id".to_owned(), Value::String(cid.clone()));
                p.insert("user_id".to_owned(), Value::from(owner));
                p.insert("derive_messages".to_owned(), Value::Bool(false));
                ("conversation.get".to_owned(), Some(p))
            })
            .collect();
        for (cid, result) in conv_ids
            .iter()
            .zip(cc.storage.client.query_many(&payloads, None))
        {
            match result {
                Ok(doc) if doc.is_object() => {
                    conv_docs.insert(cid.clone(), doc);
                }
                _ => {
                    // Fall back to the single read path on a failed batch entry.
                    if let Ok(doc) = read_conversation_doc(cc.storage.client, owner, cid, false) {
                        if doc.is_object() {
                            conv_docs.insert(cid.clone(), doc);
                        }
                    }
                }
            }
        }
    }

    // Pre-batch progress head records for all available bindings in one
    // `query_many` round-trip instead of N sequential `record.get` RPCs.
    let head_keys: Vec<String> = bindings
        .iter()
        .filter(|b| {
            let conv_doc = conv_docs.get(&b.conversation_id).unwrap_or(&Value::Null);
            binding_availability(&b.project_path, &b.conversation_id, conv_doc) == "available"
        })
        .map(|b| tofu_turn_lifecycle::task_history::progress_head_key(owner, &b.project_path))
        .collect();
    let mut head_rows: HashMap<String, Value> = HashMap::with_capacity(head_keys.len());
    if !head_keys.is_empty() {
        let head_payloads: Vec<(String, Option<Map<String, Value>>)> = head_keys
            .iter()
            .map(|head_key| {
                let mut p = Map::new();
                p.insert(
                    "namespace".to_owned(),
                    Value::String(progress_head_namespace().to_owned()),
                );
                p.insert("key".to_owned(), Value::String(head_key.clone()));
                p.insert("user_id".to_owned(), Value::from(owner));
                ("record.get".to_owned(), Some(p))
            })
            .collect();
        for (head_key, result) in head_keys
            .iter()
            .zip(cc.storage.client.query_many(&head_payloads, None))
        {
            match result {
                Ok(row) => {
                    head_rows.insert(head_key.clone(), row);
                }
                Err(_) => {
                    if let Ok(row) = record_get(
                        cc.storage.client,
                        owner,
                        progress_head_namespace(),
                        head_key,
                    ) {
                        head_rows.insert(head_key.clone(), row);
                    }
                }
            }
        }
    }

    let mut coordinators: Vec<Value> = Vec::with_capacity(bindings.len());
    let mut decision_attention: Vec<Value> = Vec::new();
    let mut resource_attention: Vec<Value> = Vec::new();

    for binding in &bindings {
        let conv_doc = conv_docs
            .get(&binding.conversation_id)
            .cloned()
            .unwrap_or(Value::Null);
        let availability =
            binding_availability(&binding.project_path, &binding.conversation_id, &conv_doc);
        let coordinator_title = conversation_title_from_doc(&conv_doc);

        let mut tasks_out: Vec<Value> = Vec::new();
        let mut open_questions: Vec<Value> = Vec::new();
        let mut busy = false;
        let mut active_workers = 0usize;

        if availability == "available" {
            busy = busy_convs.contains(&binding.conversation_id);
            let norm_proj = normalize_project_path(&binding.project_path);
            active_workers = workers
                .iter()
                .filter(|(_, doc, _)| {
                    let status = doc.get("status").and_then(Value::as_str).unwrap_or("");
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
                    let parent_match = doc
                        .get("parent_conversation_id")
                        .or_else(|| doc.get("parentConversationId"))
                        .and_then(Value::as_str)
                        == Some(binding.conversation_id.as_str());
                    let proj_match = doc
                        .get("project_path")
                        .or_else(|| doc.get("projectPath"))
                        .and_then(Value::as_str)
                        .is_some_and(|p| normalize_project_path(p) == norm_proj);
                    parent_match || proj_match
                })
                .count();
            open_questions = questions_by_coord
                .remove(&binding.conversation_id)
                .unwrap_or_default();

            let head_key =
                tofu_turn_lifecycle::task_history::progress_head_key(owner, &binding.project_path);
            let head_row = head_rows.remove(&head_key).unwrap_or(Value::Null);
            let board_tasks = scoped_board_tasks(
                &head_row,
                owner,
                &binding.project_path,
                &binding.conversation_id,
                binding.revision,
            );
            for task in &board_tasks {
                let Some(compacted) = compact_open_task(task) else {
                    continue;
                };
                tasks_out.push(compacted);
                let blocker_kind = task
                    .pointer("/blocker/kind")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let bucket = match attention_rank(blocker_kind) {
                    Some(0) => Some(&mut decision_attention),
                    Some(1) => Some(&mut resource_attention),
                    _ => None,
                };
                if let Some(bucket) = bucket {
                    let mut item = Map::new();
                    item.insert(
                        "owner".to_owned(),
                        json!({
                            "kind": binding.kind,
                            "coordinatorTitle": coordinator_title,
                            "projectPath": binding.project_path,
                            "conversationId": binding.conversation_id,
                        }),
                    );
                    item.insert(
                        "title".to_owned(),
                        task.get("title")
                            .cloned()
                            .unwrap_or_else(|| Value::String(String::new())),
                    );
                    item.insert(
                        "status".to_owned(),
                        task.get("status")
                            .cloned()
                            .unwrap_or_else(|| Value::String(String::new())),
                    );
                    if let Some(blocker) = task.get("blocker").filter(|v| v.is_object()) {
                        item.insert("blocker".to_owned(), blocker.clone());
                    }
                    item.insert("why".to_owned(), Value::String(blocker_kind.to_owned()));
                    bucket.push(Value::Object(item));
                }
            }
        }

        let mut coord = Map::new();
        coord.insert("kind".to_owned(), Value::String(binding.kind.to_owned()));
        coord.insert(
            "coordinatorTitle".to_owned(),
            match coordinator_title {
                Some(t) => Value::String(t),
                None => Value::Null,
            },
        );
        coord.insert(
            "projectPath".to_owned(),
            Value::String(binding.project_path.clone()),
        );
        coord.insert(
            "conversationId".to_owned(),
            Value::String(binding.conversation_id.clone()),
        );
        coord.insert("bindingRevision".to_owned(), Value::from(binding.revision));
        coord.insert(
            "availability".to_owned(),
            Value::String(availability.to_owned()),
        );
        coord.insert("busy".to_owned(), Value::Bool(busy));
        coord.insert("activeWorkers".to_owned(), Value::from(active_workers));
        coord.insert("openTaskCount".to_owned(), Value::from(tasks_out.len()));
        coord.insert("tasks".to_owned(), Value::Array(tasks_out));
        if !open_questions.is_empty() {
            coord.insert("openQuestions".to_owned(), Value::Array(open_questions));
        }
        coordinators.push(Value::Object(coord));
    }

    let mut attention = decision_attention;
    attention.extend(resource_attention);

    ToolRun::Finished {
        output: json!({
            "coordinators": coordinators,
            "attention": attention,
        })
        .to_string(),
        is_error: false,
    }
}
