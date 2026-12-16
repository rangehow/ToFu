//! Pure-Rust domain operations for Project Mailbox (`project_messages`) and
//! Coordinator Progress / Evidence / Witness (`coordinator_progress`,
//! `coordinator_progress_evidence`, `coordinator_evidence_witness`,
//! `coordinator_parallel_evidence`, `coordinator_work_evidence`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::RpcError;
use crate::{continuation, progress, project_domain, text};

const OPEN_STATUSES: &[&str] = &["pending", "in_progress"];

use tofu_bytes_util::sha256_hex;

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

use tofu_bytes_util::truncate_chars;

// ── Project Mailbox (`project_messages`) ───────────────────────────────

pub fn validate_mailbox_scope_settings(p: &Value) -> Result<String, RpcError> {
    let conv_id = p.get("conversation_id");
    let valid_id = conv_id
        .and_then(Value::as_str)
        .is_some_and(|s| (1..=256).contains(&s.chars().count()));
    if !valid_id {
        return Err(crate::error::project_message(
            "A bounded conversation ID is required",
        ));
    }
    let settings = p.get("settings").and_then(Value::as_object);
    let Some(s) = settings else {
        return Err(crate::error::project_message(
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
        return Err(crate::error::project_message(
            "Conversation is unavailable for project communication",
        ));
    }
    let raw_proj = s.get("projectPath").and_then(Value::as_str).unwrap_or("");
    let project = text::normalize_project_path(raw_proj);
    let expected = req_str(p, "expected_project");
    if project.is_empty() || (!expected.is_empty() && project != expected) {
        return Err(crate::error::project_message(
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
        return Err(crate::error::project_message(
            "Only a project conversation parent may communicate; children must relay through their parent",
        ));
    }
    if opt_bool(p, "aborted", false)
        || opt_bool(p, "transient", false)
        || opt_bool(p, "storage_free", false)
    {
        return Err(crate::error::project_message(
            "A current durable, non-stopped conversation is required",
        ));
    }
    if p.get("project").and_then(Value::as_str).is_some() {
        let configured = text::normalize_project_path(req_str(p, "configured_path"));
        if configured != req_str(p, "project") {
            return Err(crate::error::project_message(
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
        return Err(crate::error::storage_integrity(
            "Invalid project mailbox sender pointer",
        ));
    }
    Ok(Value::Bool(true))
}

pub fn plan_seal_segment(p: &Value) -> Result<Value, RpcError> {
    let head = p
        .get("head")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::error::storage_integrity("Invalid project mailbox head"))?;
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
                    return Err(crate::error::storage_conflict(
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
            .ok_or_else(|| crate::error::storage_integrity("Invalid project mailbox segment"))?;
        if src_rev > revision {
            return Err(crate::error::storage_conflict(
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
        .ok_or_else(|| crate::error::storage_integrity("Invalid project mailbox claim page"))?;
    let mut ticket_claims = Vec::new();
    for row in page {
        let key = row
            .get("key")
            .and_then(Value::as_str)
            .filter(|k| k.starts_with(prefix) && k.as_bytes() > after.as_bytes())
            .ok_or_else(|| crate::error::storage_integrity("Invalid project mailbox claim page"))?;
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
        return Err(crate::error::storage_integrity(
            "Project mailbox ticket holds another original",
        ));
    }
    if let Some(body) = p.get("body").and_then(Value::as_object) {
        for (k, v) in body {
            if old.get(k).unwrap_or(&Value::Null) != v {
                return Err(crate::error::project_message(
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
    let Some(newest) = pending.iter().max_by(|a, b| {
        let ta = a.get("submittedAt").and_then(Value::as_i64).unwrap_or(0);
        let tb = b.get("submittedAt").and_then(Value::as_i64).unwrap_or(0);
        let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
        let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
        (ta, ia).cmp(&(tb, ib))
    }) else {
        return Value::Null;
    };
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
                        return Err(crate::error::value(format!(
                            "task {title_repr}: blocker {problem}"
                        )));
                    }
                }
            }
        }
    }
    if phase == "post_schema" || phase.is_empty() {
        if args.contains_key("read") && args.len() != 1 {
            return Err(crate::error::value(
                "read does not accept summary or expected_revision",
            ));
        }
        if args.contains_key("tasks") {
            if !args.contains_key("summary") {
                return Err(crate::error::value(
                    "summary is required for a complete replacement; use changes for a partial update",
                ));
            }
            if args.contains_key("changes")
                || args.contains_key("prune_terminal")
                || args.contains_key("prune_limits")
                || args.contains_key("prune_statuses")
                || args.contains_key("prune_orphaned_dispatches")
            {
                return Err(crate::error::value(
                    "tasks complete replacement cannot be combined with changes or prune flags",
                ));
            }
        }
        let has_changes = args
            .get("changes")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let has_removals = args
            .get("remove_titles")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let has_prune_terminal = args
            .get("prune_terminal")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_prune_limits = args
            .get("prune_limits")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_prune_statuses = args
            .get("prune_statuses")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let has_prune_orphans = args
            .get("prune_orphaned_dispatches")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_any_patch_op = has_changes
            || has_removals
            || has_prune_terminal
            || has_prune_limits
            || has_prune_statuses
            || has_prune_orphans;
        if !args.contains_key("read")
            && !args.contains_key("tasks")
            && !has_any_patch_op
            && !args.contains_key("summary")
        {
            return Err(crate::error::value(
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
                return Err(crate::error::value(format!(
                    "task {title_repr} is pending without a typed blocker: {pending_help}"
                )));
            }
            continue;
        };
        if let Some(problem) = progress::blocker_problem(blocker, &payloads) {
            return Err(crate::error::value(format!(
                "task {title_repr}: blocker {problem}"
            )));
        }
        let kind = blocker.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "active_dispatch" || kind == "blocked_by_dependency" {
            // Only validate newly added or modified assignment blockers on open
            // rows: an existing row carrying forward its prior stale/expired
            // assignment blocker (e.g., while editing its progress note or
            // closing/pruning other rows) must never trap the board update.
            let carried_unchanged = previous.iter().any(|prev| {
                prev.as_object().is_some_and(|pobj| {
                    pobj.get("title").and_then(Value::as_str) == Some(title)
                        && pobj.get("blocker") == Some(blocker)
                })
            });
            if carried_unchanged {
                continue;
            }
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
        .ok_or_else(|| crate::error::storage_integrity("Invalid Coordinator task board record"))?;
    let owner = p.get("owner").and_then(Value::as_i64).unwrap_or(-1);
    let project = req_str(p, "project");
    let value = row
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::error::storage_integrity("Invalid Coordinator task board record"))?;
    let scope = value
        .get("scope")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::error::storage_integrity("Invalid Coordinator task board record"))?;
    if scope.get("owner").and_then(Value::as_i64) != Some(owner)
        || scope.get("projectPath").and_then(Value::as_str) != Some(project)
    {
        return Err(crate::error::storage_integrity(
            "Invalid Coordinator task board record",
        ));
    }
    let board = value
        .get("board")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::error::storage_integrity("Invalid Coordinator task board record"))?;
    let tasks_len = board
        .get("tasks")
        .and_then(Value::as_array)
        .map(Vec::len)
        .ok_or_else(|| crate::error::storage_integrity("Invalid Coordinator task board record"))?;
    let board_rev = board
        .get("revision")
        .and_then(Value::as_i64)
        .ok_or_else(|| crate::error::storage_integrity("Invalid Coordinator task board record"))?;
    if let Some(keys) = value.get("taskKeys") {
        if !keys.is_null() && keys.as_array().map(Vec::len) != Some(tasks_len) {
            return Err(crate::error::storage_integrity(
                "Invalid Coordinator task board record",
            ));
        }
    }
    if let Some(delta) = value.get("historyDelta").and_then(Value::as_array) {
        let mut seen = HashSet::new();
        for item in delta {
            let Some(io) = item.as_object() else {
                return Err(crate::error::storage_integrity(
                    "Invalid Coordinator task board record",
                ));
            };
            let k = io.get("key").and_then(Value::as_str).ok_or_else(|| {
                crate::error::storage_integrity("Invalid Coordinator task board record")
            })?;
            let ch_rev = io
                .get("changedRevision")
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    crate::error::storage_integrity("Invalid Coordinator task board record")
                })?;
            if !seen.insert(k.to_owned())
                || io.get("scope").and_then(Value::as_object) != Some(scope)
                || ch_rev > board_rev
            {
                return Err(crate::error::storage_integrity(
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
        return Err(crate::error::storage_integrity(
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
    fn mailbox_scope_task_identity_and_cross_scope_refusals() {
        let proj = validate_mailbox_scope_settings(&json!({
            "conversation_id": "c1",
            "settings": {"projectPath": "/tmp/foo/"},
            "expected_project": "/tmp/foo",
        }))
        .unwrap();
        assert_eq!(proj, "/tmp/foo");

        assert_eq!(
            validate_mailbox_scope_settings(
                &json!({"conversation_id": "", "settings": {"projectPath": "/p"}})
            ),
            Err(crate::error::project_message(
                "A bounded conversation ID is required"
            ))
        );
        assert_eq!(
            validate_mailbox_scope_settings(&json!({"conversation_id": "c1", "settings": null})),
            Err(crate::error::project_message(
                "Conversation is unavailable for project communication"
            ))
        );
        assert_eq!(
            validate_mailbox_scope_settings(&json!({
                "conversation_id": "c1",
                "settings": {"projectPath": "/tmp/foo", "archived": true},
            })),
            Err(crate::error::project_message(
                "Conversation is unavailable for project communication"
            ))
        );
        assert_eq!(
            validate_mailbox_scope_settings(&json!({
                "conversation_id": "c1",
                "settings": {"projectPath": "/tmp/other"},
                "expected_project": "/tmp/foo",
            })),
            Err(crate::error::project_message(
                "Conversation is not in the authorized project"
            ))
        );

        // validate_task_identity refuses child tasks, stopped/transient tasks, and project drift.
        assert_eq!(
            validate_task_identity(
                &json!({"has_conv": true, "project": "/p", "configured_path": "/p/"})
            ),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            validate_task_identity(&json!({"has_conv": true, "is_child": true})),
            Err(crate::error::project_message(
                "Only a project conversation parent may communicate; children must relay through their parent"
            ))
        );
        assert_eq!(
            validate_task_identity(&json!({"has_conv": true, "aborted": true})),
            Err(crate::error::project_message(
                "A current durable, non-stopped conversation is required"
            ))
        );
        assert_eq!(
            validate_task_identity(
                &json!({"has_conv": true, "project": "/p", "configured_path": "/q"})
            ),
            Err(crate::error::project_message(
                "The running task project no longer matches its conversation"
            ))
        );
    }

    #[test]
    fn locator_resolution_sealing_claims_slicing_idempotency_and_views() {
        let head = json!({"sealed": 2, "tickets": 5, "ticketBase": 10, "voided": [2]});
        assert_eq!(
            resolve_locator_entry(&json!({"head": head, "locator": null, "segment_size": 10})),
            Ok(Value::Null)
        );
        assert_eq!(
            resolve_locator_entry(
                &json!({"head": head, "locator": {"segment": 1}, "segment_size": 10})
            ),
            Ok(json!({"kind": "segment", "number": 1}))
        );
        assert_eq!(
            resolve_locator_entry(
                &json!({"head": head, "locator": {"segment": 2}, "segment_size": 10})
            ),
            Ok(Value::Null)
        );
        assert_eq!(
            resolve_locator_entry(
                &json!({"head": head, "locator": {"ticket": 6}, "segment_size": 10})
            ),
            Ok(json!({"kind": "arrival", "number": 6}))
        );
        assert_eq!(
            resolve_locator_entry(
                &json!({"head": head, "locator": {"ticket": 2}, "segment_size": 10})
            ),
            Ok(Value::Null) // voided ticket
        );
        assert_eq!(
            resolve_locator_entry(
                &json!({"head": head, "locator": {"ticket": 3}, "segment_size": 10})
            ),
            Ok(json!({"kind": "segment", "number": 1})) // pos = 10 + 3 - 1 - 1 = 11 -> seg 1
        );

        // validate_sender_pointer
        assert_eq!(
            validate_sender_pointer(&json!({"pointer": null})),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            validate_sender_pointer(
                &json!({"sender": "s1", "pointer": {"sender": "s1", "segment": 0, "count": 2, "cumulative": 2, "previous": -1}})
            ),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            validate_sender_pointer(
                &json!({"sender": "s1", "pointer": {"sender": "s2", "segment": 0, "count": 2, "cumulative": 2, "previous": -1}})
            ),
            Err(crate::error::storage_integrity(
                "Invalid project mailbox sender pointer"
            ))
        );

        // plan_seal_segment builds sender links, conflict checks, and remaining messages.
        let seal = plan_seal_segment(&json!({
            "head": {
                "sealed": 1,
                "unlocated": 1,
                "messages": [
                    {"id": "m1", "sender": "a"},
                    {"id": "m2", "sender": "b"},
                    {"id": "m3", "sender": "a"}
                ]
            },
            "binding": {"owner": 1},
            "revision": 5,
            "size": 2,
            "pointers": {
                "a": {"segment": 0, "count": 3, "cumulative": 3, "previous": -1}
            },
            "current_segment": {"sourceRevision": 4}
        }))
        .unwrap();
        assert_eq!(seal["number"], 1);
        assert_eq!(seal["next_sealed"], 2);
        assert_eq!(seal["write_segment"], true);
        assert_eq!(
            seal["links"]["a"],
            json!({"count": 1, "cumulative": 4, "previous": 0})
        );
        assert_eq!(
            seal["links"]["b"],
            json!({"count": 1, "cumulative": 1, "previous": -1})
        );
        assert_eq!(seal["unlocated_ids"], json!(["m1"]));
        assert_eq!(seal["remaining_messages"].as_array().unwrap().len(), 1);

        // Newer sourceRevision triggers storage_conflict.
        assert_eq!(
            plan_seal_segment(&json!({
                "head": {"sealed": 1, "unlocated": 0, "messages": []},
                "revision": 5,
                "size": 2,
                "current_segment": {"sourceRevision": 6}
            })),
            Err(crate::error::storage_conflict(
                "database_conflict",
                "A newer head revision is sealing this segment"
            ))
        );

        // validate_claim_page & claimed_ticket_segment
        let cp = validate_claim_page(&json!({
            "prefix": "cl:",
            "after": "cl:a",
            "limit": 10,
            "page": [
                {"key": "cl:b", "value": {"ticket": 3}, "version": 1},
                {"key": "cl:c", "value": {"segment": 0}, "version": 2}
            ]
        }))
        .unwrap();
        assert_eq!(cp["last_key"], "cl:c");
        assert_eq!(cp["ticket_claims"].as_array().unwrap().len(), 1);
        assert_eq!(cp["ticket_claims"][0]["message_id"], "b");
        assert_eq!(
            validate_claim_page(
                &json!({"prefix": "cl:", "after": "cl:z", "page": [{"key": "cl:a", "value": {"ticket": 1}}]})
            ),
            Err(crate::error::storage_integrity(
                "Invalid project mailbox claim page"
            ))
        );

        assert_eq!(
            claimed_ticket_segment(
                &json!({"head": head, "message_id": "m1", "ticket": 3, "size": 10, "arrival": {"id": "m1"}})
            ),
            Ok(1)
        );
        assert_eq!(
            claimed_ticket_segment(
                &json!({"head": head, "message_id": "m1", "ticket": 3, "size": 10, "arrival": {"void": true}})
            ),
            Ok(0)
        );

        // plan_read_slices & filter_sealed_pending_positions
        let slices = plan_read_slices(
            &json!({"sealed": 2, "open_len": 3, "tail_len": 0, "size": 10, "start": 8, "end": 22}),
        );
        assert_eq!(
            slices["segments"],
            json!([
                {"segment": 0, "offset": 8, "stop": 10},
                {"segment": 1, "offset": 0, "stop": 10}
            ])
        );
        assert_eq!(slices["open_slice"], json!([0, 2]));
        assert_eq!(
            filter_sealed_pending_positions(&json!({
                "sealed_end": 20,
                "eligible_senders": ["a"],
                "senders": {"a": [15, 3, 25], "b": [1]}
            })),
            vec![3, 15]
        );

        // validate_submit_same, build_retraction_args, format_directory_rows, format_page_view, build_wake_payload
        assert_eq!(
            validate_submit_same(
                &json!({"message_id": "m1", "old": {"id": "m1", "content": "hi"}, "body": {"content": "hi"}})
            ),
            Ok(json!({"id": "m1", "content": "hi"}))
        );
        assert_eq!(
            validate_submit_same(
                &json!({"message_id": "m1", "old": {"id": "m1", "content": "hi"}, "body": {"content": "changed"}})
            ),
            Err(crate::error::project_message(
                "Idempotency key reused with changed message"
            ))
        );
        assert_eq!(
            validate_submit_same(&json!({"message_id": "m1", "old": {"id": "m2"}, "body": {}})),
            Err(crate::error::storage_integrity(
                "Project mailbox ticket holds another original"
            ))
        );

        let retract =
            build_retraction_args(&json!({"conversation_id": "c1", "key": "k1", "sent_id": "m9"}));
        assert_eq!(retract["kind"], "steer");
        assert!(retract["idempotency_key"]
            .as_str()
            .unwrap()
            .starts_with("withdrawn:"));

        let long_msg = "x".repeat(300);
        let dir_rows = format_directory_rows(&[json!({"id": "m1", "content": long_msg})], true);
        assert_eq!(dir_rows[0]["contentChars"], 300);
        assert_eq!(dir_rows[0]["contentTruncated"], true);
        assert_eq!(
            dir_rows[0]["content"].as_str().unwrap().chars().count(),
            256
        );

        let page_view = format_page_view(&json!({
            "rows": [{"id": "m1", "sender": "s1", "content": "short", "extra": "hidden"}],
            "total": 5,
            "fields": ["id", "sender"]
        }));
        assert_eq!(page_view["next_before_id"], "m1");
        assert!(page_view["messages"][0].get("extra").is_none());

        assert_eq!(
            build_wake_payload(&json!({"owner": 1, "recipient": "r", "pending": []})),
            Value::Null
        );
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
    fn progress_board_rules_head_integrity_witness_and_read_finalization() {
        let payloads = json!({"active_dispatch": ["assignmentId"], "blocked_by_dependency": ["assignmentId", "revision"]});

        assert_eq!(
            validate_board_call_rules(
                &json!({"arguments": {"read": {}, "summary": "x"}, "blocker_payloads": payloads})
            ),
            Err(crate::error::value(
                "read does not accept summary or expected_revision"
            ))
        );
        assert_eq!(
            validate_board_call_rules(
                &json!({"arguments": {"tasks": []}, "blocker_payloads": payloads})
            ),
            Err(crate::error::value(
                "summary is required for a complete replacement; use changes for a partial update"
            ))
        );
        // Patch mode allows remove_titles, prune_terminal, prune_statuses, and prune_orphaned_dispatches.
        assert_eq!(
            validate_board_call_rules(
                &json!({"arguments": {"remove_titles": ["A"], "changes": []}, "blocker_payloads": payloads})
            ),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            validate_board_call_rules(
                &json!({"arguments": {"prune_terminal": true}, "blocker_payloads": payloads})
            ),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            validate_board_call_rules(
                &json!({"arguments": {"prune_orphaned_dispatches": true}, "blocker_payloads": payloads})
            ),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            validate_board_call_rules(
                &json!({"arguments": {"tasks": [], "summary": "x", "prune_terminal": true}, "blocker_payloads": payloads})
            ),
            Err(crate::error::value(
                "tasks complete replacement cannot be combined with changes or prune flags"
            ))
        );
        assert_eq!(
            validate_board_call_rules(
                &json!({"arguments": {"changes": []}, "blocker_payloads": payloads})
            ),
            Err(crate::error::value(
                "send at least one change or supply a summary"
            ))
        );
        assert_eq!(
            validate_board_call_rules(&json!({"arguments": {"changes": [{"title": "T", "blocker": {"kind": "active_dispatch"}}]}, "blocker_payloads": payloads}))
                .unwrap_err()
                .error_type,
            "value_error"
        );

        // plan_check_blockers: validates newly added assignment blockers, skips carried-over stale blockers & closed rows.
        let checks = plan_check_blockers(&json!({
            "tasks": [
                {"title": "T1", "status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}},
                {"title": "T2", "status": "pending", "blocker": {"kind": "blocked_by_dependency", "assignmentId": "a2", "revision": 3}},
                {"title": "Legacy", "status": "in_progress", "progress": "note updated", "blocker": {"kind": "active_dispatch", "assignmentId": "a-expired"}},
                {"title": "Closed", "status": "completed"}
            ],
            "previous": [
                {"title": "Legacy", "status": "in_progress", "progress": "old note", "blocker": {"kind": "active_dispatch", "assignmentId": "a-expired"}},
                {"title": "Closed", "status": "in_progress", "blocker": {"kind": "active_dispatch", "assignmentId": "a-dead"}}
            ],
            "blocker_payloads": payloads,
            "pending_help": "help"
        }))
        .unwrap();
        assert_eq!(checks.as_array().unwrap().len(), 2);
        assert_eq!(checks[1]["revision"], 3);
        assert_eq!(
            plan_check_blockers(&json!({
                "tasks": [{"title": "Bare", "status": "pending"}],
                "previous": [],
                "blocker_payloads": payloads,
                "pending_help": "add blocker"
            })),
            Err(crate::error::value(
                "task 'Bare' is pending without a typed blocker: add blocker"
            ))
        );

        // validate_progress_head_integrity
        let scope = json!({"owner": 1, "projectPath": "/repo"});
        assert_eq!(
            validate_progress_head_integrity(&json!({
                "owner": 1,
                "project": "/repo",
                "row": {
                    "version": 2,
                    "value": {
                        "scope": scope,
                        "board": {"revision": 3, "tasks": [{"title": "A"}]},
                        "taskKeys": ["k1"],
                        "historyDelta": [{"key": "k1", "scope": scope, "changedRevision": 3}]
                    }
                }
            })),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            validate_progress_head_integrity(&json!({
                "owner": 1,
                "project": "/repo",
                "row": {
                    "version": 2,
                    "value": {
                        "scope": scope,
                        "board": {"revision": 3, "tasks": [{"title": "A"}]},
                        "taskKeys": ["k1", "k2"]
                    }
                }
            })),
            Err(crate::error::storage_integrity(
                "Invalid Coordinator task board record"
            ))
        );

        // filter_board_for_coordinator & plan_ensure_task & classify_replaceable_blocker
        let filtered = filter_board_for_coordinator(&json!({
            "board": {"tasks": [{"title": "A"}, {"title": "B"}]},
            "keys": ["ka", "kb"],
            "title": "B"
        }));
        assert_eq!(filtered["tasks"], json!([{"title": "B"}]));
        assert_eq!(filtered["taskKeys"], json!(["kb"]));

        assert_eq!(
            plan_ensure_task(
                &json!({"board": {"tasks": [{"title": "A", "status": "pending"}]}, "keys": ["ka"], "title": "A"})
            ),
            json!({"action": "reuse", "key": "ka"})
        );
        assert_eq!(
            plan_ensure_task(
                &json!({"board": {"tasks": [{"title": "A", "status": "pending"}, {"title": "A", "status": "in_progress"}]}, "keys": ["k1", "k2"], "title": "A"})
            ),
            json!({"action": "ambiguous", "key": null})
        );
        assert_eq!(
            plan_ensure_task(
                &json!({"board": {"tasks": [{"title": "A", "status": "completed"}]}, "keys": ["ka"], "title": "A"})
            ),
            json!({"action": "append"})
        );

        assert_eq!(
            classify_replaceable_blocker(&json!({"kind": "next_action", "action": "run"}))
                ["decision"],
            "replace"
        );
        assert_eq!(
            classify_replaceable_blocker(
                &json!({"kind": "blocked_by_dependency", "assignmentId": "a1", "revision": 2})
            ),
            json!({"decision": "check_dispatch", "assignment_id": "a1", "revision": 2})
        );
        assert_eq!(
            classify_replaceable_blocker(&json!({"kind": "needs_owner_decision"}))["decision"],
            "keep"
        );

        // finalize_progress_read_state (unstable vs witness invalidation vs valid idle detection)
        let unstable = finalize_progress_read_state(
            &json!({"stable": false, "work_evidence": {"requestId": "r1"}}),
        );
        assert_eq!(unstable["workEvidence"]["coverage"], "unknown");
        assert!(unstable["idleTaskKeys"].is_null());

        let invalid_older = finalize_progress_read_state(&json!({
            "stable": true,
            "has_witness": true,
            "latest_valid": true,
            "older_valid": false,
            "progress_valid": true,
            "evidence_allowed": true,
            "work_evidence": {"requestId": "r1", "rows": [], "additionalRequests": [{"rows": [{"assignmentId": "a-old"}]}]},
            "projected_rows": [{"assignmentId": "a-old", "status": "in_progress", "phase": "active", "conversationId": "c1", "lastEvidenceAt": 10}]
        }));
        assert!(invalid_older["workEvidence"]
            .get("additionalRequests")
            .is_none());
        assert_eq!(invalid_older["projected_rows"][0]["phase"], "unknown");
        assert!(invalid_older["projected_rows"][0]
            .get("conversationId")
            .is_none());

        // filter_work_evidence_linked + check_witness_observe + check_witness_verify
        let linked = filter_work_evidence_linked(&json!({
            "owner": 1,
            "tenant_id": "t1",
            "project": "/repo",
            "scope": {"coordinatorId": "c1", "bindingRevision": 2},
            "request_id": "req-1",
            "board_keys": ["k1"],
            "assignments": [
                {"grant": {"owner": 1, "tenant": "t1", "bindingRevision": 2}, "request": {"projectPath": "/repo", "coordinatorId": "c1", "delegation": {"policy": {"requestBudgetId": "req-1"}}, "profile": {"mode": "worker"}, "boardTaskKeys": ["k1", "k1", "k_other"]}},
                {"grant": {"owner": 1, "tenant": "t1", "bindingRevision": 2}, "request": {"projectPath": "/repo", "coordinatorId": "c1", "delegation": {"policy": {"requestBudgetId": "req-1"}}, "profile": {"mode": "coordinator"}, "boardTaskKeys": ["k1"]}}
            ]
        }));
        assert_eq!(linked["indices"], json!([0]));
        assert_eq!(linked["task_keys"], json!([["k1"]]));

        assert_eq!(
            check_witness_observe(&json!({
                "existing_docs": {"k1": {"version": 2}},
                "existing_versions": {"k1": 2},
                "incoming": [{"key": "k1", "kind": "board", "doc": {"version": 2}}]
            })),
            Value::Bool(true)
        );
        assert_eq!(
            check_witness_observe(&json!({
                "existing_docs": {},
                "existing_versions": {"k1": 2},
                "incoming": [{"key": "k1", "kind": "board", "doc": {"version": 3}}]
            })),
            Value::Bool(false)
        );
        assert_eq!(
            check_witness_verify(&json!({
                "current": {"k1": {"version": 2, "x": 1}},
                "witnesses": [
                    {"valid": true, "documents": {"k1": {"version": 2, "x": 1}}, "versions": {}},
                    {"valid": true, "documents": {}, "versions": {"k1": 3}},
                ],
            })),
            vec![true, false]
        );
    }
}
