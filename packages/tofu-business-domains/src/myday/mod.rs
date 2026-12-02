//! Pure-Rust My Day goals, decomposition, evidence projection, and contract validation.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::schema::{
    as_strict_i64, canonical_json_utf8, json_schema_equal, sha256_hex, validate_def,
};

const CONTRACT_JSON: &str = include_str!("../../../../contracts/myday_goals_v1.schema.json");

pub const SYSTEM_PROMPT: &str = "\
You help one person reach a goal they wrote for themselves. Break the goal into
the small, concrete items that are still missing.

Return ONLY a JSON object: {\"items\": [\"item\", \"item\", ...]}

Rules:
- Each item is one concrete action the person can check off when it is done,
  small enough to finish in one sitting. Start with a verb. Keep it under
  60 characters.
- Write every item in the language the goal is written in.
- Order items in the order they should be done.
- Never repeat, reword or split an item the person already has or declined.
- Workers listed under the goal already work on their part; do not duplicate
  their work, but you may add the person's own follow-ups (decide, review,
  verify).
- Do not invent facts about the person's projects or deadlines. If the goal is
  vague, start with an item that makes it concrete.
- Return {\"items\": []} when nothing is missing.
";

const TITLE_CHARS: usize = 200;

fn contract() -> &'static Value {
    static CELL: OnceLock<Value> = OnceLock::new();
    CELL.get_or_init(|| serde_json::from_str(CONTRACT_JSON).expect("valid myday_goals_v1 schema"))
}

fn max_items() -> usize {
    contract()["$defs"]["goal"]["properties"]["items"]["maxItems"]
        .as_u64()
        .unwrap_or(50) as usize
}

#[derive(Default)]
pub struct MyDayState;

pub const OPS: &[&str] = &[
    "myday_contract_info",
    "myday_validate",
    "myday_decompose_system_prompt",
    "myday_decompose_build_messages",
    "myday_decompose_parse_items",
    "myday_evidence_worker_evidence",
    "myday_evidence_resolve_request",
    "myday_evidence_group_linkable",
    "myday_evidence_validate_coord_page",
    "myday_normalized_text",
    "myday_agent_item_id",
    "myday_evidence_item_id",
    "myday_merge_suggestions",
    "myday_goal_create",
    "myday_goal_validate_row",
    "myday_goal_validate_page",
    "myday_goal_mutate_edit",
    "myday_goal_mutate_add_item",
    "myday_goal_mutate_update_item",
    "myday_goal_mutate_remove_item",
    "myday_goal_mutate_decide_suggestions",
    "myday_goal_mutate_link",
    "myday_goal_mutate_unlink",
    "myday_goal_mutate_record_decomposition",
    "myday_goal_progress",
    "myday_goal_view",
    "myday_goal_check_key",
];

fn validate_value(value: &Value, name: &str) -> RpcResult<()> {
    if let Err(err) = validate_def(contract(), name, value) {
        let loc = err.dot_path(name);
        return Err(RpcError::value_error(format!(
            "Invalid My Day {name} ({loc}): {}",
            err.message
        )));
    }
    if let Err(err) = canonical_json_utf8(value) {
        return Err(RpcError::value_error(err));
    }
    Ok(())
}

pub fn normalized_text(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect()
}

fn digest16(value: &str) -> String {
    sha256_hex(value.as_bytes())[..16].to_owned()
}

pub fn agent_item_id(goal_id: &str, text: &str) -> String {
    let mut s = String::with_capacity(goal_id.len() + 1 + text.len());
    s.push_str(goal_id);
    s.push('\0');
    s.push_str(&normalized_text(text));
    format!("a-{}", digest16(&s))
}

pub fn evidence_item_id(assignment_id: &str) -> String {
    format!("w-{}", digest16(assignment_id))
}

fn goal_text(value: &Value) -> String {
    value
        .as_str()
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

fn item_text(value: &Value) -> String {
    value
        .as_str()
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn title_from_text(text: &str) -> String {
    for line in text.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            return truncate_chars(&collapsed, TITLE_CHARS);
        }
    }
    "Worker".to_owned()
}

fn new_item(
    item_id: String,
    text: String,
    origin: &str,
    now_ms: i64,
    extra: &[(&str, Value)],
) -> Value {
    let mut obj = Map::new();
    obj.insert("id".into(), Value::String(item_id));
    obj.insert("text".into(), Value::String(text));
    obj.insert("origin".into(), Value::String(origin.to_owned()));
    for (k, v) in extra {
        obj.insert((*k).to_owned(), v.clone());
    }
    obj.insert("status".into(), Value::String("pending".into()));
    obj.insert("manual".into(), Value::Bool(false));
    obj.insert("createdAt".into(), json!(now_ms));
    obj.insert("statusChangedAt".into(), json!(now_ms));
    obj.insert("startedAt".into(), Value::Null);
    obj.insert("completedAt".into(), Value::Null);
    Value::Object(obj)
}

fn is_valid_goal_id(goal_id: &str) -> bool {
    goal_id.len() == 18
        && goal_id.starts_with("g-")
        && goal_id[2..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn untouched_suggestion(item: &Value) -> bool {
    item.get("origin").and_then(Value::as_str) == Some("agent")
        && item.get("proposal").and_then(Value::as_str) == Some("pending")
        && item.get("manual").and_then(Value::as_bool) == Some(false)
        && item.get("status").and_then(Value::as_str) == Some("pending")
}

pub fn merge_suggestions(goal: &Value, texts: &[Value], now_ms: i64) -> RpcResult<Value> {
    let mut next_goal = goal.clone();
    let goal_id = next_goal
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let orig_items = next_goal
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut proposed: Vec<String> = Vec::new();
    let mut proposed_keys: HashSet<String> = HashSet::new();
    for raw in texts {
        let collapsed = item_text(raw);
        let trimmed = truncate_chars(&collapsed, 200).trim().to_owned();
        let norm = normalized_text(&trimmed);
        if !trimmed.is_empty() && !norm.is_empty() && proposed_keys.insert(norm) {
            proposed.push(trimmed);
        }
    }

    let mut kept: Vec<Value> = Vec::new();
    for item in &orig_items {
        let txt = item.get("text").and_then(Value::as_str).unwrap_or("");
        if !untouched_suggestion(item) || proposed_keys.contains(&normalized_text(txt)) {
            kept.push(item.clone());
        }
    }

    let mut known: HashSet<String> = HashSet::new();
    for item in &kept {
        if let Some(t) = item.get("text").and_then(Value::as_str) {
            known.insert(normalized_text(t));
        }
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            known.insert(id.to_owned());
        }
    }

    let limit = max_items();
    let mut added: Vec<Value> = Vec::new();
    for text in proposed {
        let iid = agent_item_id(&goal_id, &text);
        let norm = normalized_text(&text);
        if known.contains(&norm) || known.contains(&iid) {
            continue;
        }
        if kept.len() + added.len() >= limit {
            break;
        }
        added.push(new_item(
            iid.clone(),
            text,
            "agent",
            now_ms,
            &[("proposal", Value::String("pending".into()))],
        ));
        known.insert(norm);
        known.insert(iid);
    }

    let mut items = kept;
    items.extend(added);
    if items.len() == orig_items.len()
        && items
            .iter()
            .zip(orig_items.iter())
            .all(|(a, b)| json_schema_equal(a, b))
    {
        return Ok(Value::Null);
    }
    if let Some(obj) = next_goal.as_object_mut() {
        obj.insert("items".into(), Value::Array(items));
    }
    Ok(next_goal)
}

fn counted_view(item_view: &Value) -> bool {
    if item_view.get("origin").and_then(Value::as_str) == Some("agent")
        && item_view.get("proposal").and_then(Value::as_str) != Some("accepted")
    {
        return false;
    }
    item_view.get("status").and_then(Value::as_str) != Some("cancelled")
}

pub fn progress_view(items: &[Value], complete: bool) -> Value {
    let mut counted = 0usize;
    let mut completed = 0usize;
    let mut in_progress = 0usize;
    let mut pending = 0usize;
    let mut suggested = 0usize;
    for item in items {
        if item.get("counted").and_then(Value::as_bool) == Some(true) {
            counted += 1;
            match item.get("status").and_then(Value::as_str) {
                Some("completed") => completed += 1,
                Some("in_progress") => in_progress += 1,
                Some("pending") => pending += 1,
                _ => {}
            }
        }
        if item.get("origin").and_then(Value::as_str) == Some("agent")
            && item.get("proposal").and_then(Value::as_str) == Some("pending")
        {
            suggested += 1;
        }
    }
    let percent = if counted > 0 && complete {
        Value::Number(((completed * 100) / counted).into())
    } else {
        Value::Null
    };
    json!({
        "counted": counted,
        "completed": completed,
        "inProgress": in_progress,
        "pending": pending,
        "suggested": suggested,
        "percent": percent,
    })
}

fn stored_view(item: &Value) -> Map<String, Value> {
    let mut view = Map::new();
    for key in [
        "id",
        "text",
        "origin",
        "status",
        "manual",
        "createdAt",
        "statusChangedAt",
        "startedAt",
        "completedAt",
    ] {
        view.insert(
            key.to_owned(),
            item.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    if item.get("origin").and_then(Value::as_str) == Some("agent") {
        view.insert(
            "proposal".into(),
            item.get("proposal").cloned().unwrap_or(Value::Null),
        );
    }
    view
}

pub fn goal_view(goal: &Value, request: Option<&Value>, decomposing: bool) -> Value {
    let req_obj = request.and_then(Value::as_object);
    let available = req_obj
        .and_then(|m| m.get("available"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let workers: Vec<Value> = if available {
        req_obj
            .and_then(|m| m.get("workers"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let goal_items = goal
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut overrides: Vec<(String, Value)> = Vec::new();
    let mut override_map: HashMap<String, Value> = HashMap::new();
    for item in &goal_items {
        if item.get("origin").and_then(Value::as_str) == Some("evidence") {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                overrides.push((id.to_owned(), item.clone()));
                override_map.insert(id.to_owned(), item.clone());
            }
        }
    }

    let mut items: Vec<Value> = Vec::new();
    for item in &goal_items {
        let origin = item.get("origin").and_then(Value::as_str).unwrap_or("");
        let proposal = item.get("proposal").and_then(Value::as_str).unwrap_or("");
        if origin == "evidence" || (origin == "agent" && proposal == "dismissed") {
            continue;
        }
        let mut view = stored_view(item);
        let c = counted_view(&Value::Object(view.clone()));
        view.insert("counted".into(), Value::Bool(c));
        items.push(Value::Object(view));
    }

    let mut seen: HashSet<String> = HashSet::new();
    for worker in &workers {
        let assignment_id = worker
            .get("assignmentId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let iid = evidence_item_id(assignment_id);
        seen.insert(iid.clone());
        let mut view = if let Some(ov) = override_map.get(&iid) {
            stored_view(ov)
        } else {
            let mut m = Map::new();
            m.insert("id".into(), Value::String(iid));
            m.insert(
                "text".into(),
                worker.get("title").cloned().unwrap_or(Value::Null),
            );
            m.insert("origin".into(), Value::String("evidence".into()));
            m.insert(
                "status".into(),
                worker.get("state").cloned().unwrap_or(Value::Null),
            );
            m.insert("manual".into(), Value::Bool(false));
            m.insert("createdAt".into(), Value::Null);
            m.insert("statusChangedAt".into(), Value::Null);
            m.insert("startedAt".into(), Value::Null);
            m.insert("completedAt".into(), Value::Null);
            m
        };
        let mut ev = Map::new();
        for key in [
            "assignmentId",
            "conversationId",
            "review",
            "state",
            "reason",
        ] {
            ev.insert(
                key.to_owned(),
                worker.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        view.insert("evidence".into(), Value::Object(ev));
        let c = counted_view(&Value::Object(view.clone()));
        view.insert("counted".into(), Value::Bool(c));
        items.push(Value::Object(view));
    }

    for (iid, ov) in &overrides {
        if !seen.contains(iid) {
            let mut view = stored_view(ov);
            let c = counted_view(&Value::Object(view.clone()));
            view.insert("counted".into(), Value::Bool(c));
            items.push(Value::Object(view));
        }
    }

    let link = goal.get("link").cloned().unwrap_or(Value::Null);
    let request_view = if !link.is_null() {
        let settled = available
            && req_obj
                .and_then(|m| m.get("settled"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let reason = if available {
            Value::Null
        } else {
            let raw_reason = req_obj
                .and_then(|m| m.get("reason"))
                .and_then(|v| match v {
                    Value::Null => None,
                    Value::String(s) if s.is_empty() => None,
                    Value::String(s) => Some(s.clone()),
                    other => Some(other.to_string()),
                })
                .unwrap_or_else(|| "Evidence was not read".to_owned());
            Value::String(truncate_chars(&raw_reason, 300))
        };
        json!({
            "available": available,
            "settled": settled,
            "workers": workers.len(),
            "reason": reason,
        })
    } else {
        Value::Null
    };

    let prog = progress_view(&items, link.is_null() || available);
    json!({
        "id": goal.get("id").cloned().unwrap_or(Value::Null),
        "text": goal.get("text").cloned().unwrap_or(Value::Null),
        "origin": goal.get("origin").cloned().unwrap_or(Value::Null),
        "state": goal.get("state").cloned().unwrap_or(Value::Null),
        "createdAt": goal.get("createdAt").cloned().unwrap_or(Value::Null),
        "updatedAt": goal.get("updatedAt").cloned().unwrap_or(Value::Null),
        "archivedAt": goal.get("archivedAt").cloned().unwrap_or(Value::Null),
        "decomposedAt": goal.get("decomposedAt").cloned().unwrap_or(Value::Null),
        "decomposing": decomposing,
        "items": items,
        "progress": prog,
        "link": link,
        "request": request_view,
    })
}

fn is_delegated(row: &Value) -> bool {
    row.get("request")
        .and_then(|r| r.get("profile"))
        .and_then(|p| p.get("mode"))
        .and_then(Value::as_str)
        != Some("coordinator")
}

fn worker_evidence_impl(rows: &[Value], busy: &HashSet<String>) -> Value {
    let delegated: Vec<&Value> = rows.iter().filter(|r| is_delegated(r)).collect();
    let mut superseded: HashSet<String> = HashSet::new();
    for row in &delegated {
        if let Some(aid) = row
            .get("request")
            .and_then(|r| r.get("reworkOf"))
            .and_then(|w| w.get("assignmentId"))
            .and_then(Value::as_str)
        {
            superseded.insert(aid.to_owned());
        }
    }
    let mut workers: Vec<Value> = Vec::with_capacity(delegated.len());
    for row in delegated {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        let req = row.get("request");
        let recipient = req
            .and_then(|r| r.get("recipientId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let brief = req
            .and_then(|r| r.get("brief"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let review_val = row
            .get("review")
            .and_then(|r| r.get("decision"))
            .cloned()
            .unwrap_or(Value::Null);
        let review = review_val.as_str();
        let revoked = row
            .get("grant")
            .and_then(|g| g.get("revoked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_exec = row.get("execution").is_some_and(|e| !e.is_null());

        let (state, reason) = if revoked {
            ("cancelled", "cancelled")
        } else if superseded.contains(id) {
            ("cancelled", "superseded")
        } else if review == Some("accept") {
            ("completed", "accepted")
        } else if review == Some("reject") {
            ("cancelled", "rejected")
        } else if !has_exec {
            ("pending", "queued")
        } else if busy.contains(recipient) {
            ("in_progress", "running")
        } else if review == Some("rework") {
            ("in_progress", "rework")
        } else {
            ("in_progress", "awaiting_review")
        };

        workers.push(json!({
            "assignmentId": id,
            "conversationId": recipient,
            "title": title_from_text(brief),
            "review": review_val,
            "state": state,
            "reason": reason,
        }));
    }
    Value::Array(workers)
}

fn build_decompose_messages(goal: &Value, workers: &[Value]) -> Value {
    let mut kept: Vec<String> = Vec::new();
    let mut declined: Vec<String> = Vec::new();
    if let Some(items) = goal.get("items").and_then(Value::as_array) {
        for item in items {
            let origin = item.get("origin").and_then(Value::as_str).unwrap_or("");
            let proposal = item.get("proposal").and_then(Value::as_str).unwrap_or("");
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            if origin == "agent" && proposal == "dismissed" {
                declined.push(text.to_owned());
            } else if origin != "evidence" && !(origin == "agent" && proposal == "pending") {
                let status_word = match item.get("status").and_then(Value::as_str).unwrap_or("") {
                    "pending" => "not started",
                    "in_progress" => "in progress",
                    "completed" => "done",
                    other => other,
                };
                kept.push(format!("- {text} ({status_word})"));
            }
        }
    }
    let goal_str = goal.get("text").and_then(Value::as_str).unwrap_or("");
    let kept_body = if kept.is_empty() {
        "(none)".to_owned()
    } else {
        kept.join("\n")
    };
    let mut sections = vec![
        format!("Goal:\n{goal_str}"),
        format!("Items the person already has:\n{kept_body}"),
    ];
    if !declined.is_empty() {
        let dec_lines: Vec<String> = declined.iter().map(|t| format!("- {t}")).collect();
        sections.push(format!(
            "Suggestions the person declined (never propose them again):\n{}",
            dec_lines.join("\n")
        ));
    }
    if !workers.is_empty() {
        let w_lines: Vec<String> = workers
            .iter()
            .map(|w| {
                let title = w.get("title").and_then(Value::as_str).unwrap_or("");
                let st = w
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .replace('_', " ");
                format!("- {title} ({st})")
            })
            .collect();
        sections.push(format!(
            "Workers already assigned to this goal:\n{}",
            w_lines.join("\n")
        ));
    }
    json!([
        {"role": "system", "content": SYSTEM_PROMPT},
        {"role": "user", "content": sections.join("\n\n")},
    ])
}

fn mutate_set_status(item: &mut Map<String, Value>, status: &str, now_ms: i64) -> bool {
    let cur_status = item.get("status").and_then(Value::as_str).unwrap_or("");
    let manual = item.get("manual").and_then(Value::as_bool).unwrap_or(false);
    if cur_status == status && manual {
        return false;
    }
    if cur_status != status {
        item.insert("statusChangedAt".into(), json!(now_ms));
        if status == "in_progress" && item.get("startedAt").is_none_or(Value::is_null) {
            item.insert("startedAt".into(), json!(now_ms));
        }
        item.insert(
            "completedAt".into(),
            if status == "completed" {
                json!(now_ms)
            } else {
                Value::Null
            },
        );
        item.insert("status".into(), Value::String(status.to_owned()));
    }
    item.insert("manual".into(), Value::Bool(true));
    true
}

fn adopt_item(item: &mut Map<String, Value>) {
    if item.get("origin").and_then(Value::as_str) == Some("agent")
        && item.get("proposal").and_then(Value::as_str) == Some("pending")
    {
        item.insert("proposal".into(), Value::String("accepted".into()));
    }
}

pub fn dispatch(_state: &mut MyDayState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "myday_contract_info" => {
            let c = contract();
            Ok(json!({
                "contract": c,
                "namespace": c["namespaces"]["goals"],
                "cas_attempts": c["policy"]["casAttempts"],
                "max_items": max_items(),
            }))
        }
        "myday_validate" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("missing name"))?;
            let value = payload.get("value").unwrap_or(&Value::Null);
            validate_value(value, name)?;
            Ok(value.clone())
        }
        "myday_decompose_system_prompt" => Ok(Value::String(SYSTEM_PROMPT.to_owned())),
        "myday_decompose_build_messages" => {
            let goal = payload.get("goal").unwrap_or(&Value::Null);
            let workers = payload
                .get("workers")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(build_decompose_messages(goal, workers))
        }
        "myday_decompose_parse_items" => {
            let mut data = payload.get("data").unwrap_or(&Value::Null);
            if let Some(obj) = data.as_object() {
                data = obj.get("items").unwrap_or(&Value::Null);
            }
            let Some(arr) = data.as_array() else {
                return Ok(Value::Null);
            };
            let mut texts = Vec::new();
            for entry in arr {
                let candidate = if let Some(m) = entry.as_object() {
                    m.get("text").unwrap_or(&Value::Null)
                } else {
                    entry
                };
                if let Some(s) = candidate.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        texts.push(Value::String(trimmed.to_owned()));
                    }
                }
            }
            Ok(Value::Array(texts))
        }
        "myday_evidence_worker_evidence" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let busy: HashSet<String> = payload
                .get("busy")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Ok(worker_evidence_impl(rows, &busy))
        }
        "myday_evidence_resolve_request" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let project_path = payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let source_attempt_id = payload
                .get("source_attempt_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let delegated: Vec<&Value> = rows.iter().filter(|r| is_delegated(r)).collect();
            if delegated.is_empty() {
                return Err(RpcError::value_error(
                    "No Worker of this owner belongs to that request",
                ));
            }
            let req = delegated[0]
                .get("request")
                .ok_or_else(|| RpcError::value_error("missing request"))?;
            let auth = req
                .get("authorizationSource")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value_error("missing authorizationSource"))?;
            let turn_id = auth.get("turnId").and_then(Value::as_str).unwrap_or("");
            let coord_id = req
                .get("coordinatorId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let brief = req.get("brief").and_then(Value::as_str).unwrap_or("");
            let needs_text = !auth.contains_key("steerId");
            Ok(json!({
                "link": {
                    "projectPath": project_path,
                    "coordinatorId": coord_id,
                    "sourceAttemptId": source_attempt_id,
                    "requestTurnId": turn_id,
                    "label": title_from_text(brief),
                },
                "needs_request_text": needs_text,
            }))
        }
        "myday_evidence_group_linkable" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let project = payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let coord_id = payload
                .get("coordinator_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut order: Vec<String> = Vec::new();
            let mut groups: HashMap<String, Map<String, Value>> = HashMap::new();
            for row in rows {
                let Some(req) = row.get("request") else {
                    continue;
                };
                let source = req
                    .get("delegation")
                    .and_then(|d| d.get("attemptId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if source.is_empty()
                    || !is_delegated(row)
                    || req.get("coordinatorId").and_then(Value::as_str) != Some(coord_id)
                {
                    continue;
                }
                let created_sec = row
                    .get("grant")
                    .and_then(|g| g.get("createdAt"))
                    .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                    .unwrap_or(0);
                let created = created_sec * 1000;
                if let Some(g) = groups.get_mut(source) {
                    let prev_w = g.get("workers").and_then(Value::as_i64).unwrap_or(0);
                    g.insert("workers".into(), json!(prev_w + 1));
                    let prev_c = g
                        .get("createdAt")
                        .and_then(Value::as_i64)
                        .unwrap_or(created);
                    g.insert("createdAt".into(), json!(prev_c.min(created)));
                } else {
                    let auth = req.get("authorizationSource").and_then(Value::as_object);
                    let turn_id = auth
                        .and_then(|a| a.get("turnId"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let steered = auth.is_some_and(|a| {
                        a.contains_key("steerId") || a.contains_key("ownerDelegation")
                    });
                    let brief = req.get("brief").and_then(Value::as_str).unwrap_or("");
                    let mut g = Map::new();
                    g.insert("projectPath".into(), json!(project));
                    g.insert("coordinatorId".into(), json!(coord_id));
                    g.insert("sourceAttemptId".into(), json!(source));
                    g.insert("requestTurnId".into(), json!(turn_id));
                    g.insert("createdAt".into(), json!(created));
                    g.insert("workers".into(), json!(1));
                    g.insert("label".into(), json!(title_from_text(brief)));
                    g.insert("steered".into(), json!(steered));
                    order.push(source.to_owned());
                    groups.insert(source.to_owned(), g);
                }
            }
            let out: Vec<Value> = order
                .into_iter()
                .filter_map(|k| groups.remove(&k).map(Value::Object))
                .collect();
            Ok(Value::Array(out))
        }
        "myday_evidence_validate_coord_page" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    RpcError::storage_error(
                        "database_integrity",
                        "Invalid coordination binding page",
                    )
                })?;
            let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
            if rows.len() > limit {
                return Err(RpcError::storage_error(
                    "database_integrity",
                    "Invalid coordination binding page",
                ));
            }
            let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
            let mut after = payload
                .get("after")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let user_id = payload.get("user_id").unwrap_or(&Value::Null);
            let mut projects: Vec<Value> = Vec::new();
            for row in rows {
                let obj = row.as_object();
                let key = obj.and_then(|m| m.get("key")).and_then(Value::as_str);
                let val = obj.and_then(|m| m.get("value")).and_then(Value::as_object);
                let valid = match (key, val) {
                    (Some(k), Some(v)) => {
                        k.starts_with(prefix)
                            && k > after.as_str()
                            && v.get("user_id")
                                .is_some_and(|u| json_schema_equal(u, user_id))
                            && v.get("projectPath").is_some_and(Value::is_string)
                    }
                    _ => false,
                };
                if !valid {
                    return Err(RpcError::storage_error(
                        "database_integrity",
                        "Coordination binding page escaped its owner",
                    ));
                }
                let k = key.unwrap();
                after = k.to_owned();
                projects.push(val.unwrap()["projectPath"].clone());
            }
            Ok(json!({
                "projects": projects,
                "next_after": after,
                "done": rows.len() < limit,
            }))
        }
        "myday_normalized_text" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(normalized_text(text)))
        }
        "myday_agent_item_id" => {
            let goal_id = payload.get("goal_id").and_then(Value::as_str).unwrap_or("");
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(agent_item_id(goal_id, text)))
        }
        "myday_evidence_item_id" => {
            let aid = payload
                .get("assignment_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(evidence_item_id(aid)))
        }
        "myday_merge_suggestions" => {
            let goal = payload.get("goal").unwrap_or(&Value::Null);
            let texts = payload
                .get("texts")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let now_ms = as_strict_i64(payload.get("now_ms").unwrap_or(&Value::Null))
                .ok_or_else(|| RpcError::value_error("invalid now_ms"))?;
            merge_suggestions(goal, texts, now_ms)
        }
        "myday_goal_check_key" => {
            let goal_id = payload.get("goal_id").and_then(Value::as_str);
            let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
            match goal_id {
                Some(gid) if is_valid_goal_id(gid) => Ok(Value::String(format!("{prefix}{gid}"))),
                _ => Err(RpcError::custom("GoalNotFound", "Unknown goal")),
            }
        }
        "myday_goal_create" => {
            let owner = payload
                .get("owner")
                .and_then(as_strict_i64)
                .ok_or_else(|| RpcError::value_error("invalid owner"))?;
            let goal_id = payload
                .get("goal_id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("invalid goal_id"))?;
            let text = goal_text(payload.get("text").unwrap_or(&Value::Null));
            let now_ms = payload
                .get("now_ms")
                .and_then(as_strict_i64)
                .ok_or_else(|| RpcError::value_error("invalid now_ms"))?;
            let goal = json!({
                "version": 1,
                "owner": owner,
                "id": goal_id,
                "text": text,
                "origin": "owner",
                "state": "active",
                "createdAt": now_ms,
                "updatedAt": now_ms,
                "archivedAt": Value::Null,
                "decomposedAt": Value::Null,
                "items": [],
                "link": Value::Null,
            });
            validate_value(&goal, "goal")?;
            Ok(goal)
        }
        "myday_goal_validate_row" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            let owner = payload.get("owner").and_then(as_strict_i64).unwrap_or(-1);
            if row.is_null() {
                return Err(RpcError::custom("GoalNotFound", "Unknown goal"));
            }
            let version = row
                .get("version")
                .and_then(as_strict_i64)
                .filter(|&v| v >= 1)
                .ok_or_else(|| {
                    RpcError::storage_error(
                        "database_integrity",
                        "Invalid My Day goal record version",
                    )
                })?;
            let val = row.get("value").unwrap_or(&Value::Null);
            if validate_value(val, "goal").is_err()
                || val.get("owner").and_then(as_strict_i64) != Some(owner)
            {
                return Err(RpcError::storage_error(
                    "database_integrity",
                    "Invalid My Day goal record",
                ));
            }
            Ok(json!({"version": version, "value": val}))
        }
        "myday_goal_validate_page" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    RpcError::storage_error("database_integrity", "Invalid My Day goal page")
                })?;
            let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
            if rows.len() > limit {
                return Err(RpcError::storage_error(
                    "database_integrity",
                    "Invalid My Day goal page",
                ));
            }
            let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
            let mut after = payload
                .get("after")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let owner = payload.get("owner").and_then(as_strict_i64).unwrap_or(-1);
            let mut goals = Vec::with_capacity(rows.len());
            for row in rows {
                let key = row.get("key").and_then(Value::as_str);
                let Some(k) = key.filter(|k| k.starts_with(prefix) && *k > after.as_str()) else {
                    return Err(RpcError::storage_error(
                        "database_integrity",
                        "My Day goal page escaped its owner",
                    ));
                };
                let val = row.get("value").unwrap_or(&Value::Null);
                if validate_value(val, "goal").is_err()
                    || val.get("owner").and_then(as_strict_i64) != Some(owner)
                {
                    return Err(RpcError::storage_error(
                        "database_integrity",
                        "Invalid My Day goal record",
                    ));
                }
                goals.push(val.clone());
                after = k.to_owned();
            }
            Ok(json!({
                "goals": goals,
                "next_after": after,
                "done": rows.len() < limit,
            }))
        }
        "myday_goal_mutate_edit" => {
            let text_val = payload.get("text");
            let state_val = payload.get("state");
            let has_text = text_val.is_some_and(|v| !v.is_null());
            let has_state = state_val.is_some_and(|v| !v.is_null());
            if !has_text && !has_state {
                return Err(RpcError::value_error("Nothing to change"));
            }
            let orig = payload.get("goal").unwrap_or(&Value::Null);
            let mut next = orig.clone();
            let now_ms = payload.get("now_ms").and_then(as_strict_i64).unwrap_or(0);
            if let Some(obj) = next.as_object_mut() {
                if has_text {
                    obj.insert("text".into(), Value::String(goal_text(text_val.unwrap())));
                }
                if has_state {
                    let st = state_val.unwrap();
                    if obj.get("state") != Some(st) {
                        obj.insert("state".into(), st.clone());
                        obj.insert(
                            "archivedAt".into(),
                            if st.as_str() == Some("archived") {
                                json!(now_ms)
                            } else {
                                Value::Null
                            },
                        );
                    }
                }
            }
            if json_schema_equal(&next, orig) {
                Ok(Value::Null)
            } else {
                Ok(next)
            }
        }
        "myday_goal_mutate_add_item" => {
            let mut next = payload.get("goal").cloned().unwrap_or(Value::Null);
            let item_id = payload
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let text = item_text(payload.get("text").unwrap_or(&Value::Null));
            let now_ms = payload.get("now_ms").and_then(as_strict_i64).unwrap_or(0);
            let limit = max_items();
            let items = next
                .get_mut("items")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| RpcError::value_error("invalid goal items"))?;
            if items.len() + 1 > limit {
                return Err(RpcError::value_error(format!(
                    "A goal holds at most {limit} items; archive it or remove items first"
                )));
            }
            items.push(new_item(item_id, text, "owner", now_ms, &[]));
            Ok(next)
        }
        "myday_goal_mutate_update_item" => {
            let status_v = payload.get("status").filter(|v| !v.is_null());
            let text_v = payload.get("text").filter(|v| !v.is_null());
            let proposal_v = payload.get("proposal").filter(|v| !v.is_null());
            let follow_evidence = payload
                .get("follow_evidence")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(sv) = status_v {
                if !matches!(sv.as_str(), Some("pending" | "in_progress" | "completed")) {
                    return Err(RpcError::value_error(
                        "status must be pending, in_progress or completed",
                    ));
                }
            }
            if let Some(pv) = proposal_v {
                if pv.as_str() != Some("accepted") {
                    return Err(RpcError::value_error(
                        "proposal can only be accepted; remove the item to dismiss it",
                    ));
                }
            }
            if status_v.is_none() && text_v.is_none() && proposal_v.is_none() && !follow_evidence {
                return Err(RpcError::value_error("Nothing to change"));
            }
            let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
            let now_ms = payload.get("now_ms").and_then(as_strict_i64).unwrap_or(0);
            let evidence = payload.get("evidence").filter(|v| !v.is_null());
            let mut next = payload.get("goal").cloned().unwrap_or(Value::Null);
            let has_link = next.get("link").is_some_and(|l| !l.is_null());
            let limit = max_items();

            let items = next
                .get_mut("items")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| RpcError::value_error("invalid goal items"))?;
            let mut idx = items
                .iter()
                .position(|it| it.get("id").and_then(Value::as_str) == Some(item_id));
            let mut created_override = false;
            if let Some(ev) = evidence.filter(|_| idx.is_none() && status_v.is_some() && has_link) {
                let aid = ev.get("assignmentId").and_then(Value::as_str).unwrap_or("");
                if item_id != evidence_item_id(aid) {
                    return Err(RpcError::value_error(
                        "The Worker evidence does not match this item",
                    ));
                }
                if items.len() + 1 > limit {
                    return Err(RpcError::value_error(format!(
                        "A goal holds at most {limit} items; archive it or remove items first"
                    )));
                }
                let title =
                    truncate_chars(&item_text(ev.get("title").unwrap_or(&Value::Null)), 200);
                items.push(new_item(
                    item_id.to_owned(),
                    title,
                    "evidence",
                    now_ms,
                    &[("assignmentId", Value::String(aid.to_owned()))],
                ));
                idx = Some(items.len() - 1);
                created_override = true;
            }
            let Some(pos) = idx else {
                if follow_evidence && item_id.starts_with("w-") {
                    return Ok(Value::Null);
                }
                return Err(RpcError::value_error("Unknown item"));
            };
            if follow_evidence {
                if items[pos].get("origin").and_then(Value::as_str) != Some("evidence") {
                    return Err(RpcError::value_error(
                        "Only a linked Worker item follows evidence",
                    ));
                }
                items.remove(pos);
                return Ok(next);
            }
            let before = items[pos].clone();
            let item_obj = items[pos]
                .as_object_mut()
                .ok_or_else(|| RpcError::value_error("invalid item"))?;
            let origin = item_obj
                .get("origin")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if origin == "agent"
                && item_obj.get("proposal").and_then(Value::as_str) == Some("dismissed")
            {
                return Err(RpcError::value_error("This suggestion was dismissed"));
            }
            if let Some(tv) = text_v {
                if origin == "evidence" {
                    return Err(RpcError::value_error(
                        "A linked Worker item keeps its Worker title",
                    ));
                }
                item_obj.insert("text".into(), Value::String(item_text(tv)));
                adopt_item(item_obj);
            }
            if proposal_v.and_then(Value::as_str) == Some("accepted") {
                if origin != "agent" {
                    return Err(RpcError::value_error("Only a suggestion can be accepted"));
                }
                adopt_item(item_obj);
            }
            if let Some(sv) = status_v.and_then(Value::as_str) {
                mutate_set_status(item_obj, sv, now_ms);
                adopt_item(item_obj);
            }
            if !created_override && json_schema_equal(&items[pos], &before) {
                Ok(Value::Null)
            } else {
                Ok(next)
            }
        }
        "myday_goal_mutate_remove_item" => {
            let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
            let mut next = payload.get("goal").cloned().unwrap_or(Value::Null);
            let items = next
                .get_mut("items")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| RpcError::value_error("invalid goal items"))?;
            let Some(pos) = items
                .iter()
                .position(|it| it.get("id").and_then(Value::as_str) == Some(item_id))
            else {
                return Err(RpcError::value_error("Unknown item"));
            };
            let origin = items[pos]
                .get("origin")
                .and_then(Value::as_str)
                .unwrap_or("");
            if origin == "evidence" {
                return Err(RpcError::value_error(
                    "A linked Worker cannot be removed; unlink the request instead",
                ));
            }
            if origin == "agent" {
                if items[pos].get("proposal").and_then(Value::as_str) == Some("dismissed") {
                    return Ok(Value::Null);
                }
                if let Some(obj) = items[pos].as_object_mut() {
                    obj.insert("proposal".into(), Value::String("dismissed".into()));
                }
                return Ok(next);
            }
            items.remove(pos);
            Ok(next)
        }
        "myday_goal_mutate_decide_suggestions" => {
            let decision = payload
                .get("decision")
                .and_then(Value::as_str)
                .unwrap_or("");
            if decision != "accept" && decision != "dismiss" {
                return Err(RpcError::value_error("decision must be accept or dismiss"));
            }
            let target = if decision == "accept" {
                "accepted"
            } else {
                "dismissed"
            };
            let mut next = payload.get("goal").cloned().unwrap_or(Value::Null);
            let items = next
                .get_mut("items")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| RpcError::value_error("invalid goal items"))?;
            let mut any = false;
            for item in items.iter_mut() {
                if item.get("origin").and_then(Value::as_str) == Some("agent")
                    && item.get("proposal").and_then(Value::as_str) == Some("pending")
                {
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert("proposal".into(), Value::String(target.to_owned()));
                    }
                    any = true;
                }
            }
            Ok(if any { next } else { Value::Null })
        }
        "myday_goal_mutate_link" => {
            let link_in = payload.get("link").and_then(Value::as_object);
            let now_ms = payload.get("now_ms").and_then(as_strict_i64).unwrap_or(0);
            let mut link_obj = Map::new();
            for key in [
                "projectPath",
                "coordinatorId",
                "sourceAttemptId",
                "requestTurnId",
                "label",
            ] {
                link_obj.insert(
                    key.to_owned(),
                    link_in
                        .and_then(|m| m.get(key))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            link_obj.insert("linkedAt".into(), json!(now_ms));
            let link_val = Value::Object(link_obj);
            validate_value(&link_val, "link")?;

            let mut next = payload.get("goal").cloned().unwrap_or(Value::Null);
            if let Some(cur) = next.get("link").and_then(Value::as_object) {
                if cur.get("sourceAttemptId") == link_val.get("sourceAttemptId")
                    && cur.get("projectPath") == link_val.get("projectPath")
                {
                    return Ok(Value::Null);
                }
            }
            if let Some(obj) = next.as_object_mut() {
                obj.insert("link".into(), link_val);
                if let Some(items) = obj.get_mut("items").and_then(Value::as_array_mut) {
                    items.retain(|it| it.get("origin").and_then(Value::as_str) != Some("evidence"));
                }
            }
            Ok(next)
        }
        "myday_goal_mutate_unlink" => {
            let mut next = payload.get("goal").cloned().unwrap_or(Value::Null);
            if next.get("link").is_none_or(Value::is_null) {
                return Ok(Value::Null);
            }
            if let Some(obj) = next.as_object_mut() {
                obj.insert("link".into(), Value::Null);
                if let Some(items) = obj.get_mut("items").and_then(Value::as_array_mut) {
                    items.retain(|it| it.get("origin").and_then(Value::as_str) != Some("evidence"));
                }
            }
            Ok(next)
        }
        "myday_goal_mutate_record_decomposition" => {
            let goal = payload.get("goal").unwrap_or(&Value::Null);
            let texts = payload
                .get("texts")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let now_ms = payload.get("now_ms").and_then(as_strict_i64).unwrap_or(0);
            let merged = merge_suggestions(goal, texts, now_ms)?;
            let mut out = if merged.is_null() {
                goal.clone()
            } else {
                merged
            };
            if let Some(obj) = out.as_object_mut() {
                obj.insert("decomposedAt".into(), json!(now_ms));
            }
            Ok(out)
        }
        "myday_goal_progress" => {
            let items = payload
                .get("items")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let complete = payload
                .get("complete")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(progress_view(items, complete))
        }
        "myday_goal_view" => {
            let goal = payload.get("goal").unwrap_or(&Value::Null);
            let req = payload.get("request").filter(|v| !v.is_null());
            let decomposing = payload
                .get("decomposing")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(goal_view(goal, req, decomposing))
        }
        _ => Err(RpcError::value_error(format!("unknown myday op: {op}"))),
    }
}
