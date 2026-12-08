//! Pure-Rust domain operations for Project Mailbox (`project_messages.py`) and
//! Coordinator Progress / Evidence / Witness (`coordinator_progress.py`,
//! `coordinator_progress_evidence.py`, `coordinator_evidence_witness.py`,
//! `coordinator_parallel_evidence.py`, `coordinator_work_evidence.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::RpcError;
use crate::{continuation, progress, project_domain, text};

const OPEN_STATUSES: &[&str] = &["pending", "in_progress"];

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn non_bool_i64(v: &Value) -> Option<i64> {
    if v.is_boolean() {
        return None;
    }
    v.as_i64()
}

fn req_str<'a>(p: &'a Value, key: &str) -> &'a str {
    p.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_bool(p: &Value, key: &str, default: bool) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn is_void(val: &Value) -> bool {
    val.as_object()
        .is_some_and(|m| m.len() == 1 && m.get("void").and_then(Value::as_bool) == Some(true))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

// ── Project Mailbox (`project_messages.py`) ───────────────────────────────

pub fn validate_mailbox_scope_settings(p: &Value) -> Result<String, RpcError> {
    let conv_id = p.get("conversation_id");
    let valid_id = conv_id
        .and_then(Value::as_str)
        .is_some_and(|s| (1..=256).contains(&s.chars().count()));
    if !valid_id {
        return Err(RpcError::project_message(
            "A bounded conversation ID is required",
        ));
    }
    let settings = p.get("settings").and_then(Value::as_object);
    let Some(s) = settings else {
        return Err(RpcError::project_message(
            "Conversation is unavailable for project communication",
        ));
    };
    let truthy = |k: &str| match s.get(k) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_i64() != Some(0),
        Some(Value::String(st)) => !st.is_empty(),
        _ => true,
    };
    if truthy("archived") || truthy("readOnly") {
        return Err(RpcError::project_message(
            "Conversation is unavailable for project communication",
        ));
    }
    let raw_proj = s.get("projectPath").and_then(Value::as_str).unwrap_or("");
    let project = text::normalize_project_path(raw_proj);
    let expected = req_str(p, "expected_project");
    if project.is_empty() || (!expected.is_empty() && project != expected) {
        return Err(RpcError::project_message(
            "Conversation is not in the authorized project",
        ));
    }
    Ok(project)
}

pub fn validate_task_identity(p: &Value) -> Result<Value, RpcError> {
    let is_child = opt_bool(p, "is_child", false);
    let has_parent = opt_bool(p, "has_parent", false);
    let has_conv = opt_bool(p, "has_conv", false);
    if is_child || has_parent || !has_conv {
        return Err(RpcError::project_message(
            "Only a project conversation parent may communicate; children must relay through their parent",
        ));
    }
    if opt_bool(p, "aborted", false)
        || opt_bool(p, "transient", false)
        || opt_bool(p, "storage_free", false)
    {
        return Err(RpcError::project_message(
            "A current durable, non-stopped conversation is required",
        ));
    }
    if p.get("project").and_then(Value::as_str).is_some() {
        let configured = text::normalize_project_path(req_str(p, "configured_path"));
        if configured != req_str(p, "project") {
            return Err(RpcError::project_message(
                "The running task project no longer matches its conversation",
            ));
        }
    }
    Ok(Value::Bool(true))
}

pub fn resolve_locator_entry(p: &Value) -> Result<Value, RpcError> {
    let head = p.get("head").unwrap_or(&Value::Null);
    let locator = p.get("locator").unwrap_or(&Value::Null);
    let size = p.get("segment_size").and_then(Value::as_i64).unwrap_or(1);
    if locator.is_null() {
        return Ok(Value::Null);
    }
    let (claimed, number) = project_domain::claim_locator(locator)?;
    let sealed = head.get("sealed").and_then(Value::as_i64).unwrap_or(0);
    let tickets = head.get("tickets").and_then(Value::as_i64).unwrap_or(0);
    if claimed == "segment" {
        if number < sealed {
            return Ok(json!({ "kind": "segment", "number": number }));
        }
        return Ok(Value::Null);
    }
    if number > tickets {
        return Ok(json!({ "kind": "arrival", "number": number }));
    }
    let voided: Vec<i64> = head
        .get("voided")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    if voided.binary_search(&number).is_ok() {
        return Ok(Value::Null);
    }
    let position = project_domain::ticket_position(head, number);
    if position < sealed * size {
        return Ok(json!({ "kind": "segment", "number": position / size }));
    }
    Ok(Value::Null)
}

pub fn validate_sender_pointer(p: &Value) -> Result<Value, RpcError> {
    let pointer = p.get("pointer").unwrap_or(&Value::Null);
    if pointer.is_null() {
        return Ok(Value::Bool(true));
    }
    let sender = req_str(p, "sender");
    let valid = pointer.as_object().is_some_and(|obj| {
        obj.get("sender").and_then(Value::as_str) == Some(sender)
            && ["segment", "count", "cumulative", "previous"]
                .iter()
                .all(|k| obj.get(*k).and_then(non_bool_i64).is_some())
    });
    if !valid {
        return Err(RpcError::storage_integrity(
            "Invalid project mailbox sender pointer",
        ));
    }
    Ok(Value::Bool(true))
}

pub fn plan_seal_segment(p: &Value) -> Result<Value, RpcError> {
    let head = p
        .get("head")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::storage_integrity("Invalid project mailbox head"))?;
    let binding = p.get("binding").cloned().unwrap_or(Value::Null);
    let revision = p.get("revision").and_then(Value::as_i64).unwrap_or(0);
    let size = p.get("size").and_then(Value::as_u64).unwrap_or(1) as usize;
    let number = head.get("sealed").and_then(Value::as_i64).unwrap_or(0);
    let unlocated = head.get("unlocated").and_then(Value::as_i64).unwrap_or(0);
    let messages = head
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let batch: Vec<Value> = messages.iter().take(size).cloned().collect();
    let pointers = p.get("pointers").and_then(Value::as_object);

    // Preserve insertion order of senders in batch.
    let mut sender_order: Vec<String> = Vec::new();
    let mut counts: HashMap<String, i64> = HashMap::new();
    for m in &batch {
        let sender = m
            .get("sender")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let entry = counts.entry(sender.clone()).or_insert(0);
        if *entry == 0 {
            sender_order.push(sender);
        }
        *entry += 1;
    }

    let mut links = Map::new();
    for sender in &sender_order {
        let count = counts[sender];
        let ptr = pointers
            .and_then(|m| m.get(sender))
            .and_then(Value::as_object);
        let link = match ptr {
            None => json!({ "count": count, "cumulative": count, "previous": -1 }),
            Some(po) => {
                let p_seg = po.get("segment").and_then(Value::as_i64).unwrap_or(-1);
                if p_seg < number {
                    let p_cum = po.get("cumulative").and_then(Value::as_i64).unwrap_or(0);
                    json!({ "count": count, "cumulative": p_cum + count, "previous": p_seg })
                } else if p_seg == number {
                    json!({
                        "count": po.get("count").cloned().unwrap_or(Value::Null),
                        "cumulative": po.get("cumulative").cloned().unwrap_or(Value::Null),
                        "previous": po.get("previous").cloned().unwrap_or(Value::Null),
                    })
                } else {
                    return Err(RpcError::storage_conflict(
                        "database_conflict",
                        "Project mailbox segment was already sealed",
                    ));
                }
            }
        };
        links.insert(sender.clone(), link);
    }

    let current = p.get("current_segment").unwrap_or(&Value::Null);
    let write_segment = if current.is_null() {
        true
    } else {
        let src_rev = current
            .as_object()
            .and_then(|o| o.get("sourceRevision"))
            .and_then(non_bool_i64)
            .ok_or_else(|| RpcError::storage_integrity("Invalid project mailbox segment"))?;
        if src_rev > revision {
            return Err(RpcError::storage_conflict(
                "database_conflict",
                "A newer head revision is sealing this segment",
            ));
        }
        src_rev < revision
    };

    let unlocated_count = (unlocated.max(0) as usize).min(batch.len());
    let unlocated_ids: Vec<String> = batch
        .iter()
        .take(unlocated_count)
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();

    Ok(json!({
        "number": number,
        "batch": batch,
        "links": Value::Object(links.clone()),
        "write_segment": write_segment,
        "segment_doc": {
            "binding": binding,
            "segment": number,
            "sourceRevision": revision,
            "messages": batch,
            "senders": Value::Object(links),
        },
        "unlocated_ids": unlocated_ids,
        "remaining_messages": messages.into_iter().skip(size).collect::<Vec<_>>(),
        "next_sealed": number + 1,
        "next_unlocated": (unlocated - size as i64).max(0),
    }))
}

pub fn validate_claim_page(p: &Value) -> Result<Value, RpcError> {
    let prefix = req_str(p, "prefix");
    let mut after = req_str(p, "after").to_owned();
    let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
    let page = p
        .get("page")
        .and_then(Value::as_array)
        .filter(|arr| arr.len() <= limit)
        .ok_or_else(|| RpcError::storage_integrity("Invalid project mailbox claim page"))?;
    let mut ticket_claims = Vec::new();
    for row in page {
        let key = row
            .get("key")
            .and_then(Value::as_str)
            .filter(|k| k.starts_with(prefix) && k.as_bytes() > after.as_bytes())
            .ok_or_else(|| RpcError::storage_integrity("Invalid project mailbox claim page"))?;
        after = key.to_owned();
        let (claimed, ticket) =
            project_domain::claim_locator(row.get("value").unwrap_or(&Value::Null))?;
        if claimed == "ticket" {
            ticket_claims.push(json!({
                "key": key,
                "message_id": &key[prefix.len()..],
                "ticket": ticket,
                "version": row.get("version").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    Ok(json!({
        "last_key": after,
        "ticket_claims": ticket_claims,
    }))
}

pub fn claimed_ticket_segment(p: &Value) -> Result<i64, RpcError> {
    let head = p.get("head").unwrap_or(&Value::Null);
    let message_id = req_str(p, "message_id");
    let ticket = p.get("ticket").and_then(Value::as_i64).unwrap_or(0);
    let size = p.get("size").and_then(Value::as_i64).unwrap_or(1);
    let tickets = head.get("tickets").and_then(Value::as_i64).unwrap_or(0);
    let voided: Vec<i64> = head
        .get("voided")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    if ticket > tickets || voided.binary_search(&ticket).is_ok() {
        return Ok(0);
    }
    let arrival = p.get("arrival").unwrap_or(&Value::Null);
    if arrival.is_null()
        || is_void(arrival)
        || arrival.get("id").and_then(Value::as_str) != Some(message_id)
    {
        return Ok(0);
    }
    Ok(project_domain::ticket_position(head, ticket) / size)
}

pub fn plan_read_slices(p: &Value) -> Value {
    let sealed = p.get("sealed").and_then(Value::as_i64).unwrap_or(0);
    let open_len = p.get("open_len").and_then(Value::as_i64).unwrap_or(0);
    let tail_len = p.get("tail_len").and_then(Value::as_i64).unwrap_or(0);
    let size = p.get("size").and_then(Value::as_i64).unwrap_or(1).max(1);
    let start = p.get("start").and_then(Value::as_i64).unwrap_or(0).max(0);
    let sealed_end = sealed * size;
    let total = sealed_end + open_len + tail_len;
    let end = match p.get("end").and_then(Value::as_i64) {
        Some(e) => e.min(total),
        None => total,
    };
    let mut seg_slices = Vec::new();
    let mut pos = start;
    let seg_limit = end.min(sealed_end);
    while pos < seg_limit {
        let number = pos / size;
        let offset = pos % size;
        let stop = end.min((number + 1) * size);
        seg_slices.push(json!({
            "segment": number,
            "offset": offset,
            "stop": stop - number * size,
        }));
        pos = stop;
    }
    let open_slice = if end > sealed_end {
        json!([pos.max(sealed_end) - sealed_end, end - sealed_end])
    } else {
        Value::Null
    };
    json!({
        "segments": seg_slices,
        "open_slice": open_slice,
    })
}

pub fn filter_sealed_pending_positions(p: &Value) -> Vec<i64> {
    let sealed_end = p.get("sealed_end").and_then(Value::as_i64).unwrap_or(0);
    let eligible: HashSet<&str> = p
        .get("eligible_senders")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut positions = Vec::new();
    if let Some(senders) = p.get("senders").and_then(Value::as_object) {
        for (sender, owned) in senders {
            if !eligible.contains(sender.as_str()) {
                continue;
            }
            if let Some(arr) = owned.as_array() {
                for pos in arr.iter().filter_map(Value::as_i64) {
                    if pos < sealed_end {
                        positions.push(pos);
                    }
                }
            }
        }
    }
    positions.sort_unstable();
    positions
}

pub fn validate_submit_same(p: &Value) -> Result<Value, RpcError> {
    let old = p.get("old").unwrap_or(&Value::Null);
    let message_id = req_str(p, "message_id");
    if old.get("id").and_then(Value::as_str) != Some(message_id) {
        return Err(RpcError::storage_integrity(
            "Project mailbox ticket holds another original",
        ));
    }
    if let Some(body) = p.get("body").and_then(Value::as_object) {
        for (k, v) in body {
            if old.get(k).unwrap_or(&Value::Null) != v {
                return Err(RpcError::project_message(
                    "Idempotency key reused with changed message",
                ));
            }
        }
    }
    Ok(old.clone())
}

pub fn build_retraction_args(p: &Value) -> Value {
    let conv_id = req_str(p, "conversation_id");
    let key = req_str(p, "key");
    let sent_id = req_str(p, "sent_id");
    let digest = sha256_hex(key.as_bytes());
    json!({
        "conversation_id": conv_id,
        "kind": "steer",
        "idempotency_key": format!("withdrawn:{}", &digest[..32]),
        "content": format!(
            "Withdrawn by its sender: disregard project message {sent_id}. The response that sent it was discarded before it was final; if it still applies, it is sent again."
        ),
    })
}

pub fn format_directory_rows(rows: &[Value], truncate_256: bool) -> Vec<Value> {
    if !truncate_256 {
        return rows.to_vec();
    }
    rows.iter()
        .map(|m| {
            let mut obj = m.as_object().cloned().unwrap_or_default();
            let content = obj
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let chars = content.chars().count();
            obj.insert(
                "content".to_owned(),
                Value::String(truncate_chars(&content, 256)),
            );
            obj.insert("contentChars".to_owned(), json!(chars));
            obj.insert("contentTruncated".to_owned(), Value::Bool(chars > 256));
            Value::Object(obj)
        })
        .collect()
}

pub fn format_page_view(p: &Value) -> Value {
    let rows = p
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = p.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
    let fields: Vec<String> = p
        .get("fields")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let messages: Vec<Value> = rows
        .iter()
        .map(|row| {
            let mut out = Map::new();
            if let Some(obj) = row.as_object() {
                for f in &fields {
                    if let Some(v) = obj.get(f) {
                        out.insert(f.clone(), v.clone());
                    }
                }
                let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
                out.insert(
                    "content".to_owned(),
                    Value::String(truncate_chars(content, 256)),
                );
            }
            Value::Object(out)
        })
        .collect();
    let next_before_id = if total > rows.len() {
        rows.first()
            .and_then(|r| r.get("id"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    json!({
        "messages": messages,
        "next_before_id": next_before_id,
    })
}

pub fn build_wake_payload(p: &Value) -> Value {
    let owner = p.get("owner").and_then(Value::as_i64).unwrap_or(0);
    let recipient = req_str(p, "recipient");
    let pending = p
        .get("pending")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if pending.is_empty() {
        return Value::Null;
    }
    let newest = pending
        .iter()
        .max_by(|a, b| {
            let ta = a.get("submittedAt").and_then(Value::as_i64).unwrap_or(0);
            let tb = b.get("submittedAt").and_then(Value::as_i64).unwrap_or(0);
            let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
            let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
            (ta, ia).cmp(&(tb, ib))
        })
        .unwrap();
    let newest_id = newest.get("id").and_then(Value::as_str).unwrap_or("");
    let newest_sender = newest.get("sender").and_then(Value::as_str).unwrap_or("");
    let key_json = serde_json::to_string(&json!([owner, recipient, newest_id])).unwrap_or_default();
    let command_id = format!("project-message-wake:{}", sha256_hex(key_json.as_bytes()));
    let content = project_domain::render_wake_notice(pending.len() as i64);
    json!({
        "newest_sender": newest_sender,
        "content": content,
        "command_id": command_id,
    })
}

// ── Coordinator Progress & Evidence & Witness ─────────────────────────────

fn extract_blocker_payloads(p: &Value) -> Map<String, Value> {
    p.get("blocker_payloads")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn py_repr_str(s: &str) -> String {
    // Matches Python's `repr(str)` for standard ASCII/Unicode task titles & ids.
    if s.contains('\'') && !s.contains('"') {
        let escaped = s
            .replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        format!("\"{escaped}\"")
    } else {
        let escaped = s
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        format!("'{escaped}'")
    }
}

pub fn validate_board_call_rules(p: &Value) -> Result<Value, RpcError> {
    let args = p.get("arguments").and_then(Value::as_object);
    let payloads = extract_blocker_payloads(p);
    let phase = req_str(p, "phase");
    let Some(args) = args else {
        return Ok(Value::Bool(true));
    };
    if phase == "pre_schema" || phase.is_empty() {
        for list_key in ["tasks", "changes"] {
            if let Some(arr) = args.get(list_key).and_then(Value::as_array) {
                for row in arr {
                    let Some(robj) = row.as_object() else {
                        continue;
                    };
                    let Some(blocker) = robj.get("blocker") else {
                        continue;
                    };
                    let truthy = match blocker {
                        Value::Null | Value::Bool(false) => false,
                        Value::Object(m) => !m.is_empty(),
                        Value::Array(a) => !a.is_empty(),
                        Value::String(s) => !s.is_empty(),
                        _ => true,
                    };
                    if !truthy {
                        continue;
                    }
                    if let Some(problem) = progress::blocker_problem(blocker, &payloads) {
                        let title_repr = match robj.get("title") {
                            Some(Value::String(s)) => py_repr_str(s),
                            None | Some(Value::Null) => "None".to_owned(),
                            Some(other) => other.to_string(),
                        };
                        return Err(RpcError::value(format!(
                            "task {title_repr}: blocker {problem}"
                        )));
                    }
                }
            }
        }
    }
    if phase == "post_schema" || phase.is_empty() {
        if args.contains_key("read") && args.len() != 1 {
            return Err(RpcError::value(
                "read does not accept summary or expected_revision",
            ));
        }
        if args.contains_key("tasks") && !args.contains_key("summary") {
            return Err(RpcError::value(
                "summary is required for a complete replacement; use changes for a partial update",
            ));
        }
        if args.contains_key("remove_titles") && !args.contains_key("tasks") {
            return Err(RpcError::value(
                "remove_titles is only for a complete replacement using tasks",
            ));
        }
        if args
            .get("changes")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
            && !args.contains_key("summary")
        {
            return Err(RpcError::value(
                "send at least one change or supply a summary",
            ));
        }
    }
    Ok(Value::Bool(true))
}

pub fn plan_check_blockers(p: &Value) -> Result<Value, RpcError> {
    let tasks = p
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let previous = p
        .get("previous")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let payloads = extract_blocker_payloads(p);
    let pending_help = req_str(p, "pending_help");
    let require_pending = opt_bool(p, "require_pending", true);

    let mut checks = Vec::new();
    for task in &tasks {
        if previous.contains(task) {
            continue;
        }
        let Some(tobj) = task.as_object() else {
            continue;
        };
        let status = tobj.get("status").and_then(Value::as_str).unwrap_or("");
        if !OPEN_STATUSES.contains(&status) {
            continue;
        }
        let title = tobj.get("title").and_then(Value::as_str).unwrap_or("");
        let title_repr = py_repr_str(title);
        let Some(blocker) = tobj.get("blocker") else {
            if status == "pending" && require_pending {
                return Err(RpcError::value(format!(
                    "task {title_repr} is pending without a typed blocker: {pending_help}"
                )));
            }
            continue;
        };
        if let Some(problem) = progress::blocker_problem(blocker, &payloads) {
            return Err(RpcError::value(format!(
                "task {title_repr}: blocker {problem}"
            )));
        }
        let kind = blocker.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "active_dispatch" || kind == "blocked_by_dependency" {
            checks.push(json!({
                "title": title,
                "kind": kind,
                "assignment_id": blocker.get("assignmentId").cloned().unwrap_or(Value::Null),
                "revision": if kind == "blocked_by_dependency" {
                    blocker.get("revision").cloned().unwrap_or(Value::Null)
                } else {
                    Value::Null
                },
            }));
        }
    }
    Ok(Value::Array(checks))
}

pub fn validate_progress_head_integrity(p: &Value) -> Result<Value, RpcError> {
    let row = p
        .get("row")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::storage_integrity("Invalid Coordinator task board record"))?;
    let owner = p.get("owner").and_then(Value::as_i64).unwrap_or(-1);
    let project = req_str(p, "project");
    let value = row
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::storage_integrity("Invalid Coordinator task board record"))?;
    let scope = value
        .get("scope")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::storage_integrity("Invalid Coordinator task board record"))?;
    if scope.get("owner").and_then(Value::as_i64) != Some(owner)
        || scope.get("projectPath").and_then(Value::as_str) != Some(project)
    {
        return Err(RpcError::storage_integrity(
            "Invalid Coordinator task board record",
        ));
    }
    let board = value
        .get("board")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::storage_integrity("Invalid Coordinator task board record"))?;
    let tasks_len = board
        .get("tasks")
        .and_then(Value::as_array)
        .map(Vec::len)
        .ok_or_else(|| RpcError::storage_integrity("Invalid Coordinator task board record"))?;
    let board_rev = board
        .get("revision")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::storage_integrity("Invalid Coordinator task board record"))?;
    if let Some(keys) = value.get("taskKeys") {
        if !keys.is_null() && keys.as_array().map(Vec::len) != Some(tasks_len) {
            return Err(RpcError::storage_integrity(
                "Invalid Coordinator task board record",
            ));
        }
    }
    if let Some(delta) = value.get("historyDelta").and_then(Value::as_array) {
        let mut seen = HashSet::new();
        for item in delta {
            let Some(io) = item.as_object() else {
                return Err(RpcError::storage_integrity(
                    "Invalid Coordinator task board record",
                ));
            };
            let k = io.get("key").and_then(Value::as_str).ok_or_else(|| {
                RpcError::storage_integrity("Invalid Coordinator task board record")
            })?;
            let ch_rev = io
                .get("changedRevision")
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    RpcError::storage_integrity("Invalid Coordinator task board record")
                })?;
            if !seen.insert(k.to_owned())
                || io.get("scope").and_then(Value::as_object) != Some(scope)
                || ch_rev > board_rev
            {
                return Err(RpcError::storage_integrity(
                    "Invalid Coordinator task board record",
                ));
            }
        }
    }
    let ver = row
        .get("version")
        .and_then(non_bool_i64)
        .filter(|&v| v >= 1);
    if ver.is_none() {
        return Err(RpcError::storage_integrity(
            "Invalid Coordinator task board record",
        ));
    }
    Ok(Value::Bool(true))
}

pub fn filter_board_for_coordinator(p: &Value) -> Value {
    let board = p
        .get("board")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let keys: Vec<Value> = p
        .get("keys")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let title_filter = p.get("title").and_then(Value::as_str);
    let tasks = board
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut sel_tasks = Vec::new();
    let mut sel_keys = Vec::new();
    for (task, key) in tasks.into_iter().zip(keys) {
        if title_filter.is_none_or(|tf| task.get("title").and_then(Value::as_str) == Some(tf)) {
            sel_tasks.push(task);
            sel_keys.push(key);
        }
    }
    let mut out = board;
    out.insert("tasks".to_owned(), Value::Array(sel_tasks));
    out.insert("taskKeys".to_owned(), Value::Array(sel_keys));
    Value::Object(out)
}

pub fn plan_ensure_task(p: &Value) -> Value {
    let board = p.get("board").and_then(Value::as_object);
    let keys = p
        .get("keys")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let title = req_str(p, "title");
    let Some(board) = board else {
        return json!({ "action": "none" });
    };
    let tasks = board
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let matches: Vec<Value> = tasks
        .iter()
        .zip(keys.iter())
        .filter(|(t, _)| {
            t.get("title").and_then(Value::as_str) == Some(title)
                && t.get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| OPEN_STATUSES.contains(&s))
        })
        .map(|(_, k)| k.clone())
        .collect();
    if matches.len() == 1 {
        json!({ "action": "reuse", "key": matches[0] })
    } else if matches.len() > 1 {
        json!({ "action": "ambiguous", "key": Value::Null })
    } else {
        json!({ "action": "append" })
    }
}

pub fn classify_replaceable_blocker(blocker: &Value) -> Value {
    let Some(obj) = blocker.as_object() else {
        return json!({ "decision": "replace" });
    };
    if obj.is_empty() {
        return json!({ "decision": "replace" });
    }
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind == "next_action" {
        return json!({ "decision": "replace" });
    }
    if kind == "active_dispatch" || kind == "blocked_by_dependency" {
        let old_id = obj
            .get("assignmentId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if old_id.is_empty() {
            return json!({ "decision": "replace" });
        }
        return json!({
            "decision": "check_dispatch",
            "assignment_id": old_id,
            "revision": if kind == "blocked_by_dependency" {
                obj.get("revision").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            },
        });
    }
    json!({ "decision": "keep" })
}

pub fn finalize_progress_read_state(p: &Value) -> Value {
    let head = p.get("head").unwrap_or(&Value::Null);
    let keys: Vec<String> = p
        .get("task_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let stable = opt_bool(p, "stable", false);
    let evidence_allowed = opt_bool(p, "evidence_allowed", false);
    let latest_valid = opt_bool(p, "latest_valid", true);
    let older_valid = opt_bool(p, "older_valid", true);
    let progress_valid = opt_bool(p, "progress_valid", true);
    let has_witness = opt_bool(p, "has_witness", false);

    let mut work = p
        .get("work_evidence")
        .cloned()
        .unwrap_or_else(continuation::unknown_work_evidence);
    let mut proj_rows = p.get("projected_rows").and_then(Value::as_array).cloned();

    if !stable {
        work = continuation::unknown_work_evidence();
        return json!({
            "workEvidence": work,
            "projected_rows": proj_rows,
            "idleTaskKeys": Value::Null,
        });
    }

    if has_witness {
        let mut invalid_older: Option<HashSet<String>> = None;
        if !latest_valid {
            work = continuation::unknown_work_evidence();
        } else if !older_valid {
            let mut bad = HashSet::new();
            if let Some(add) = work.get("additionalRequests").and_then(Value::as_array) {
                for g in add {
                    if let Some(rows) = g.get("rows").and_then(Value::as_array) {
                        for item in rows {
                            if let Some(aid) = item.get("assignmentId").and_then(Value::as_str) {
                                bad.insert(aid.to_owned());
                            }
                        }
                    }
                }
            }
            invalid_older = Some(bad);
            if let Some(wobj) = work.as_object_mut() {
                wobj.remove("additionalRequests");
            }
        }
        if let Some(rows) = proj_rows.as_mut() {
            if !latest_valid || !older_valid || !progress_valid {
                for item in rows.iter_mut() {
                    let Some(obj) = item.as_object_mut() else {
                        continue;
                    };
                    let aid = obj
                        .get("assignmentId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if !aid.is_empty()
                        && (!progress_valid
                            || invalid_older.as_ref().is_none_or(|s| s.contains(&aid)))
                    {
                        if obj
                            .get("status")
                            .and_then(Value::as_str)
                            .is_some_and(|s| OPEN_STATUSES.contains(&s))
                        {
                            obj.insert("phase".to_owned(), Value::String("unknown".to_owned()));
                        }
                        obj.remove("conversationId");
                        obj.remove("lastEvidenceAt");
                    }
                }
            }
        }
    }

    let all_valid = evidence_allowed && latest_valid && older_valid && progress_valid;
    let mut conflict = false;
    if all_valid {
        if let Some(rows) = proj_rows.as_mut() {
            conflict = progress::reconcile_work_phases(&mut work, Some(rows));
        }
    }

    let idle_keys = if all_valid && !conflict && work.get("requestId").is_some_and(|v| !v.is_null())
    {
        let (running, dep_phases) =
            progress::idle_evidence_inputs(head, &work, proj_rows.as_deref());
        let tasks = head
            .get("board")
            .and_then(|b| b.get("tasks"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let running_set: HashSet<String> = running.into_iter().collect();
        Value::Array(
            progress::idle_task_keys(&tasks, &keys, &running_set, &dep_phases)
                .into_iter()
                .map(Value::String)
                .collect(),
        )
    } else {
        Value::Null
    };

    json!({
        "workEvidence": work,
        "projected_rows": proj_rows,
        "idleTaskKeys": idle_keys,
    })
}

pub fn filter_work_evidence_linked(p: &Value) -> Value {
    let assignments = p
        .get("assignments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let owner = p.get("owner").and_then(Value::as_i64).unwrap_or(-1);
    let tenant = p.get("tenant_id");
    let project = req_str(p, "project");
    let coord_id = p
        .get("scope")
        .and_then(|s| s.get("coordinatorId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let binding_rev = p.get("scope").and_then(|s| s.get("bindingRevision"));
    let request_id = req_str(p, "request_id");
    let board_keys: HashSet<String> = p
        .get("board_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut linked_indices = Vec::new();
    let mut task_keys_per_linked = Vec::new();
    for (idx, row) in assignments.iter().enumerate() {
        let Some(grant) = row.get("grant").and_then(Value::as_object) else {
            continue;
        };
        let Some(req) = row.get("request").and_then(Value::as_object) else {
            continue;
        };
        if grant.get("owner").and_then(Value::as_i64) != Some(owner)
            || grant.get("tenant") != tenant
            || req.get("projectPath").and_then(Value::as_str) != Some(project)
            || req.get("coordinatorId").and_then(Value::as_str) != Some(coord_id)
            || grant.get("bindingRevision") != binding_rev
        {
            continue;
        }
        let budget_id = req
            .get("delegation")
            .and_then(|d| d.get("policy"))
            .and_then(|pol| pol.get("requestBudgetId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if budget_id != request_id {
            continue;
        }
        let mode = req
            .get("profile")
            .and_then(|pr| pr.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if mode == "coordinator" {
            continue;
        }
        let mut matched = Vec::new();
        let mut seen = HashSet::new();
        if let Some(bks) = req.get("boardTaskKeys").and_then(Value::as_array) {
            for k in bks.iter().filter_map(Value::as_str) {
                if board_keys.contains(k) && seen.insert(k.to_owned()) {
                    matched.push(k.to_owned());
                }
            }
        }
        if !matched.is_empty() {
            linked_indices.push(idx);
            task_keys_per_linked.push(matched);
        }
    }
    json!({
        "indices": linked_indices,
        "task_keys": task_keys_per_linked,
    })
}

pub fn check_witness_observe(p: &Value) -> Value {
    let existing_docs = p.get("existing_docs").and_then(Value::as_object);
    let existing_vers = p.get("existing_versions").and_then(Value::as_object);
    let incoming = p.get("incoming").and_then(Value::as_array);
    let mut valid = true;
    if let Some(items) = incoming {
        for item in items {
            let key_str = item.get("key").and_then(Value::as_str).unwrap_or("");
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            let doc = item.get("doc").unwrap_or(&Value::Null);
            if doc.is_null() {
                if kind != "coordinatorSettlements" {
                    valid = false;
                }
            } else {
                let ver_ok = doc
                    .as_object()
                    .and_then(|o| o.get("version"))
                    .and_then(non_bool_i64)
                    .is_some_and(|v| v >= 1);
                if !ver_ok {
                    valid = false;
                }
            }
            if let Some(old) = existing_docs.and_then(|m| m.get(key_str)) {
                if old != doc {
                    valid = false;
                }
            }
            if let Some(prior) = existing_vers
                .and_then(|m| m.get(key_str))
                .and_then(non_bool_i64)
            {
                let doc_ver = doc
                    .as_object()
                    .and_then(|o| o.get("version"))
                    .and_then(non_bool_i64);
                if doc_ver != Some(prior) {
                    valid = false;
                }
            }
        }
    }
    Value::Bool(valid)
}

pub fn check_witness_verify(p: &Value) -> Vec<bool> {
    let current = p.get("current").and_then(Value::as_object);
    let witnesses = p
        .get("witnesses")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::with_capacity(witnesses.len());
    for w in &witnesses {
        let mut ok = w.get("valid").and_then(Value::as_bool).unwrap_or(false);
        if ok {
            if let Some(docs) = w.get("documents").and_then(Value::as_object) {
                for (k, expected_doc) in docs {
                    let cur = current.and_then(|m| m.get(k));
                    if cur != Some(expected_doc) {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok {
            if let Some(vers) = w.get("versions").and_then(Value::as_object) {
                for (k, expected_ver) in vers {
                    let cur_ver = current
                        .and_then(|m| m.get(k))
                        .and_then(Value::as_object)
                        .and_then(|o| o.get("version"));
                    if cur_ver != Some(expected_ver) {
                        ok = false;
                        break;
                    }
                }
            }
        }
        out.push(ok);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_scope_and_locator_and_wake() {
        let proj = validate_mailbox_scope_settings(&json!({
            "conversation_id": "c1",
            "settings": {"projectPath": "/tmp/foo/"},
            "expected_project": "/tmp/foo",
        }))
        .unwrap();
        assert_eq!(proj, "/tmp/foo");

        assert!(validate_mailbox_scope_settings(&json!({
            "conversation_id": "c1",
            "settings": {"projectPath": "/tmp/foo", "archived": true},
        }))
        .is_err());

        let loc = resolve_locator_entry(&json!({
            "head": {"sealed": 2, "tickets": 5, "ticketBase": 1, "voided": [2]},
            "locator": {"ticket": 6},
            "segment_size": 10,
        }))
        .unwrap();
        assert_eq!(loc, json!({"kind": "arrival", "number": 6}));

        let wake = build_wake_payload(&json!({
            "owner": 1,
            "recipient": "lead-1",
            "pending": [
                {"id": "m1", "sender": "w1", "submittedAt": 100},
                {"id": "m2", "sender": "w2", "submittedAt": 200},
            ],
        }));
        assert_eq!(wake["newest_sender"], "w2");
        assert!(wake["command_id"]
            .as_str()
            .unwrap()
            .starts_with("project-message-wake:"));
    }

    #[test]
    fn progress_board_rules_and_witness() {
        assert!(validate_board_call_rules(&json!({
            "arguments": {"read": {}, "summary": "x"},
            "blocker_payloads": {},
        }))
        .is_err());

        let blk = classify_replaceable_blocker(&json!({"kind": "next_action", "action": "run"}));
        assert_eq!(blk["decision"], "replace");
        let blk2 = classify_replaceable_blocker(&json!({"kind": "needs_owner_decision"}));
        assert_eq!(blk2["decision"], "keep");

        let ver = check_witness_verify(&json!({
            "current": {"k1": {"version": 2, "x": 1}},
            "witnesses": [
                {"valid": true, "documents": {"k1": {"version": 2, "x": 1}}, "versions": {}},
                {"valid": true, "documents": {}, "versions": {"k1": 3}},
            ],
        }));
        assert_eq!(ver, vec![true, false]);
    }
}
