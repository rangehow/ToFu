//! Lead deliverables projection (`packages/tofu-front-rs/host/src/routes/conversations.rs`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::RpcError;
use crate::text::{
    clip_body, clip_text, is_truthy, normalize_project_path, sha256_hex, strict_i64,
};

pub const OTHER_TASKS: &str = "other";
pub const REPORT_TURN_PREFIX: &str = "coordinator_report.";
pub const REPORT_TOOL: &str = "report_to_user";
const DELIVERABLE_SOURCES: &[&str] = &["response_file", "rich_response", "longform-report"];
const DECK_SUFFIXES: &[&str] = &[".pptx", ".pptd"];

fn re_cursor() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d{1,16}):([0-9a-f]{16})$").expect("valid"))
}

fn re_task_key() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{32}$").expect("valid"))
}

pub fn item_digest(item_id: &str) -> String {
    sha256_hex(item_id.as_bytes())[..16].to_owned()
}

pub fn source_ref(conversation_id: &str, turn: &Value) -> Value {
    let mut source = Map::new();
    source.insert(
        "conversationId".to_owned(),
        Value::String(conversation_id.to_owned()),
    );
    source.insert(
        "turnId".to_owned(),
        turn.get("turnId").cloned().unwrap_or(Value::Null),
    );
    if let Some(ord) = turn.get("ordinal").and_then(strict_i64) {
        source.insert("ordinal".to_owned(), Value::from(ord));
    }
    Value::Object(source)
}

pub fn report_kind(turn: &Value, report_kinds: &[String]) -> String {
    let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
    let Some(suffix) = kind.strip_prefix(REPORT_TURN_PREFIX) else {
        return String::new();
    };
    if report_kinds.iter().any(|k| k == suffix)
        && turn.get("actor").and_then(Value::as_str) == Some("assistant")
    {
        suffix.to_owned()
    } else {
        String::new()
    }
}

fn partition_double_newline(text: &str) -> (&str, &str) {
    match text.split_once("\n\n") {
        Some((head, tail)) => (head, tail),
        None => (text, ""),
    }
}

pub fn report_item(
    turn: &Value,
    project_path: &str,
    files: &[Value],
    tasks: &[Value],
    report_kinds: &[String],
    title_max: usize,
    summary_max: usize,
) -> Value {
    let content = turn
        .get("projection")
        .and_then(|p| p.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let (raw_title, raw_message) = partition_double_newline(content);
    let turn_id = turn.get("turnId").and_then(Value::as_str).unwrap_or("");
    let conv_id = turn
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let title_src = if raw_title.is_empty() {
        turn_id
    } else {
        raw_title
    };
    let created_at = turn.get("createdAt").and_then(strict_i64).unwrap_or(0);
    let mut item = Map::new();
    item.insert("id".to_owned(), Value::String(format!("report:{turn_id}")));
    item.insert("kind".to_owned(), Value::String("report".to_owned()));
    item.insert(
        "reportKind".to_owned(),
        Value::String(report_kind(turn, report_kinds)),
    );
    item.insert(
        "title".to_owned(),
        Value::String(clip_text(title_src, title_max)),
    );
    item.insert(
        "projectPath".to_owned(),
        Value::String(project_path.to_owned()),
    );
    item.insert("createdAt".to_owned(), Value::from(created_at));
    item.insert("source".to_owned(), source_ref(conv_id, turn));
    item.insert(
        "summary".to_owned(),
        Value::String(clip_body(raw_message, summary_max)),
    );
    if !files.is_empty() {
        item.insert("files".to_owned(), Value::Array(files.to_vec()));
    }
    if !tasks.is_empty() {
        item.insert("tasks".to_owned(), Value::Array(tasks.to_vec()));
    }
    let translated = turn
        .get("projection")
        .and_then(|p| p.get("translatedContent"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let (tr_title, tr_message) = partition_double_newline(translated);
    if !tr_title.trim().is_empty() {
        item.insert(
            "translation".to_owned(),
            json!({
                "title": clip_text(tr_title, title_max),
                "summary": clip_body(tr_message, summary_max),
            }),
        );
    }
    Value::Object(item)
}

fn parse_receipt(val: Option<&Value>) -> Option<Map<String, Value>> {
    let v = val?;
    if let Some(s) = v.as_str() {
        serde_json::from_str::<Value>(s).ok()?.as_object().cloned()
    } else {
        v.as_object().cloned()
    }
}

fn file_entries(receipt: &Map<String, Value>) -> Vec<Value> {
    let Some(files) = receipt.get("files").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in files {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if !obj.get("artifactId").is_some_and(Value::is_string)
            || !obj.get("filename").is_some_and(Value::is_string)
            || !matches!(
                obj.get("kind").and_then(Value::as_str),
                Some("file" | "deck" | "document")
            )
        {
            continue;
        }
        let mut clean = Map::new();
        for key in ["artifactId", "filename", "kind", "sizeBytes", "path"] {
            if let Some(v) = obj.get(key) {
                clean.insert(key.to_owned(), v.clone());
            }
        }
        out.push(Value::Object(clean));
    }
    out
}

fn task_refs(receipt: &Map<String, Value>) -> Vec<Value> {
    let Some(tasks) = receipt.get("tasks").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for task in tasks {
        let Some(obj) = task.as_object() else {
            continue;
        };
        let Some(key) = obj.get("key").and_then(Value::as_str) else {
            continue;
        };
        let Some(title) = obj.get("title").and_then(Value::as_str) else {
            continue;
        };
        if re_task_key().is_match(key) && !title.trim().is_empty() {
            out.push(json!({"key": key, "title": title}));
        }
    }
    out
}

pub fn report_receipts(projection: &Value) -> Map<String, Value> {
    let mut found = Map::new();
    let mut take = |receipt: Option<Map<String, Value>>| {
        if let Some(r) = receipt {
            if let Some(tid) = r.get("turnId").and_then(Value::as_str) {
                if !found.contains_key(tid) {
                    found.insert(
                        tid.to_owned(),
                        json!({
                            "files": file_entries(&r),
                            "tasks": task_refs(&r),
                        }),
                    );
                }
            }
        }
    };
    if let Some(segments) = projection.get("segments").and_then(Value::as_array) {
        for seg in segments {
            if seg.get("type").and_then(Value::as_str) == Some("tool_use")
                && seg.get("name").and_then(Value::as_str) == Some(REPORT_TOOL)
            {
                let res = seg.get("result");
                let content = res
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("content"))
                    .or(res);
                take(parse_receipt(content));
            }
        }
    }
    if let Some(rounds) = projection.get("toolRounds").and_then(Value::as_array) {
        for round in rounds {
            if round.get("toolName").and_then(Value::as_str) == Some(REPORT_TOOL) {
                take(parse_receipt(round.get("toolContent")));
            }
        }
    }
    found
}

pub fn artifact_item(
    artifact: &Value,
    project_path: &str,
    source: &Value,
    title_max: usize,
) -> Option<Value> {
    let src_kind = artifact.get("source").and_then(Value::as_str)?;
    if !DELIVERABLE_SOURCES.contains(&src_kind) {
        return None;
    }
    let meta = artifact.get("meta").and_then(Value::as_object);
    let info = meta
        .and_then(|m| m.get("responseFile"))
        .and_then(Value::as_object);
    let name = info
        .and_then(|i| i.get("filename"))
        .filter(|v| is_truthy(v))
        .or_else(|| artifact.get("title").filter(|v| is_truthy(v)))
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = if src_kind == "response_file" {
        let lower = name.to_lowercase();
        if DECK_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
            "deck"
        } else {
            "file"
        }
    } else {
        "document"
    };
    let id = artifact.get("id").and_then(Value::as_str).unwrap_or("");
    let title_src = artifact
        .get("title")
        .filter(|v| is_truthy(v))
        .and_then(Value::as_str)
        .or(if !name.is_empty() { Some(name) } else { None })
        .unwrap_or(id);
    let created_at = artifact.get("created_at").and_then(strict_i64).unwrap_or(0);
    let fmt: String = artifact
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(64)
        .collect();
    Some(json!({
        "id": format!("artifact:{id}"),
        "kind": kind,
        "title": clip_text(title_src, title_max),
        "projectPath": project_path,
        "createdAt": created_at,
        "source": source,
        "artifactId": id,
        "format": fmt,
    }))
}

pub fn scan_turn_projection(
    value: &Value,
    artifact_ids: &mut Vec<String>,
    texts: &mut Vec<String>,
) {
    match value {
        Value::Object(map) => {
            for (k, child) in map {
                if k == "artifactId" {
                    if let Some(s) = child.as_str() {
                        artifact_ids.push(s.to_owned());
                    }
                } else {
                    scan_turn_projection(child, artifact_ids, texts);
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                scan_turn_projection(child, artifact_ids, texts);
            }
        }
        Value::String(s) => texts.push(s.clone()),
        _ => {}
    }
}

pub fn own_task_keys(item: &Value, project_path: &str) -> Vec<String> {
    let Some(tasks) = item.get("tasks").and_then(Value::as_array) else {
        return Vec::new();
    };
    if tasks.is_empty() {
        return Vec::new();
    }
    let own = if project_path.is_empty() {
        String::new()
    } else {
        normalize_project_path(project_path)
    };
    let theirs_raw = item
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let theirs = if theirs_raw.is_empty() {
        String::new()
    } else {
        normalize_project_path(theirs_raw)
    };
    if own != theirs {
        return Vec::new();
    }
    tasks
        .iter()
        .filter_map(|t| t.get("key").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

pub fn completion_item(
    task: &Value,
    project_path: &str,
    title_max: usize,
    summary_max: usize,
) -> Value {
    let key = task.get("key").and_then(Value::as_str).unwrap_or("");
    let title = task.get("title").and_then(Value::as_str).unwrap_or("");
    let progress = task
        .get("progress")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let title_src = progress.unwrap_or(title);
    let created_at = task
        .get("completedAt")
        .filter(|v| is_truthy(v))
        .or_else(|| task.get("changedAt"))
        .and_then(strict_i64)
        .unwrap_or(0);
    let mut item = Map::new();
    item.insert("id".to_owned(), Value::String(format!("completion:{key}")));
    item.insert("kind".to_owned(), Value::String("completion".to_owned()));
    item.insert(
        "title".to_owned(),
        Value::String(clip_text(title_src, title_max)),
    );
    item.insert(
        "projectPath".to_owned(),
        Value::String(project_path.to_owned()),
    );
    item.insert("createdAt".to_owned(), Value::from(created_at));
    item.insert("source".to_owned(), Value::Null);
    item.insert("tasks".to_owned(), json!([{"key": key, "title": title}]));
    if let Some(p) = progress {
        item.insert(
            "summary".to_owned(),
            Value::String(clip_body(p, summary_max)),
        );
    }
    let mut shown: HashMap<&str, &str> = HashMap::new();
    if let Some(texts) = task
        .get("translation")
        .and_then(|tr| tr.get("texts"))
        .and_then(Value::as_array)
    {
        for entry in texts {
            if let (Some(src), Some(txt)) = (
                entry.get("source").and_then(Value::as_str),
                entry.get("text").and_then(Value::as_str),
            ) {
                shown.insert(src, txt);
            }
        }
    }
    if let Some(&tr_title) = shown.get(title_src) {
        if !tr_title.is_empty() {
            let tr_sum = progress.and_then(|p| shown.get(p).copied()).unwrap_or("");
            item.insert(
                "translation".to_owned(),
                json!({
                    "title": clip_text(tr_title, title_max),
                    "summary": clip_body(tr_sum, summary_max),
                }),
            );
        }
    }
    Value::Object(item)
}

pub fn summarize_items(
    items: &[Value],
    board_tasks: &[Value],
    project_path: &str,
) -> (Vec<Value>, i64) {
    let known: HashMap<&str, &Value> = board_tasks
        .iter()
        .filter_map(|t| t.get("key").and_then(Value::as_str).map(|k| (k, t)))
        .collect();
    let mut order: Vec<String> = Vec::new();
    let mut summary: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut other = 0i64;
    for item in items {
        let keys = own_task_keys(item, project_path);
        if keys.is_empty() {
            other += 1;
            continue;
        }
        let is_delivery = item.get("reportKind").and_then(Value::as_str) == Some("delivery");
        let created_at = item.get("createdAt").and_then(strict_i64).unwrap_or(0);
        if let Some(tasks) = item.get("tasks").and_then(Value::as_array) {
            for r in tasks {
                let Some(key) = r.get("key").and_then(Value::as_str) else {
                    continue;
                };
                let title = r.get("title").and_then(Value::as_str).unwrap_or("");
                if let Some(entry) = summary.get_mut(key) {
                    let count = entry.get("count").and_then(strict_i64).unwrap_or(0) + 1;
                    entry.insert("count".to_owned(), Value::from(count));
                    let had = entry
                        .get("hasDeliveryReport")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    entry.insert(
                        "hasDeliveryReport".to_owned(),
                        Value::Bool(had || is_delivery),
                    );
                    continue;
                }
                let mut entry = Map::new();
                entry.insert("key".to_owned(), Value::String(key.to_owned()));
                entry.insert("title".to_owned(), Value::String(title.to_owned()));
                entry.insert("count".to_owned(), Value::from(1));
                entry.insert("latestAt".to_owned(), Value::from(created_at));
                entry.insert("hasDeliveryReport".to_owned(), Value::Bool(is_delivery));
                if let Some(&task) = known.get(key) {
                    if !task.get("onBoard").is_some_and(is_truthy) {
                        let archived_group = if task.get("dropped").is_some_and(is_truthy) {
                            "dropped"
                        } else {
                            task.get("status").and_then(Value::as_str).unwrap_or("")
                        };
                        entry.insert(
                            "archivedGroup".to_owned(),
                            Value::String(archived_group.to_owned()),
                        );
                        if task.get("status").and_then(Value::as_str) == Some("cancelled") {
                            if let Some(reason) = task.get("reason").filter(|v| is_truthy(v)) {
                                entry.insert("reason".to_owned(), reason.clone());
                            }
                        }
                    }
                    let mut translated: HashMap<&str, &str> = HashMap::new();
                    if let Some(texts) = task
                        .get("translation")
                        .and_then(|tr| tr.get("texts"))
                        .and_then(Value::as_array)
                    {
                        for txt in texts {
                            if let (Some(src), Some(val)) = (
                                txt.get("source").and_then(Value::as_str),
                                txt.get("text").and_then(Value::as_str),
                            ) {
                                translated.insert(src, val);
                            }
                        }
                    }
                    let mut tr_obj = Map::new();
                    if let Some(&t) = translated.get(title) {
                        if !t.is_empty() {
                            tr_obj.insert("title".to_owned(), Value::String(t.to_owned()));
                        }
                    }
                    if let Some(reason_str) = entry.get("reason").and_then(Value::as_str) {
                        if let Some(&r_tr) = translated.get(reason_str) {
                            if !r_tr.is_empty() {
                                if !tr_obj.contains_key("title") {
                                    tr_obj.insert(
                                        "title".to_owned(),
                                        Value::String(title.to_owned()),
                                    );
                                }
                                tr_obj.insert("reason".to_owned(), Value::String(r_tr.to_owned()));
                            }
                        }
                    }
                    if !tr_obj.is_empty() {
                        entry.insert("translation".to_owned(), Value::Object(tr_obj));
                    }
                }
                order.push(key.to_owned());
                summary.insert(key.to_owned(), entry);
            }
        }
    }
    let out = order
        .into_iter()
        .filter_map(|k| summary.remove(&k).map(Value::Object))
        .collect();
    (out, other)
}

pub fn validate_deliverables_query(
    task: &Value,
    cursor: &Value,
) -> Result<Option<(i64, String)>, RpcError> {
    if !task.is_null() {
        let ok = task
            .as_str()
            .is_some_and(|s| s == OTHER_TASKS || re_task_key().is_match(s));
        if !ok {
            return Err(RpcError::value("Invalid deliverables task filter"));
        }
    }
    if cursor.is_null() {
        return Ok(None);
    }
    let Some(c) = cursor.as_str() else {
        return Err(RpcError::value("Invalid deliverables cursor"));
    };
    let Some(caps) = re_cursor().captures(c) else {
        return Err(RpcError::value("Invalid deliverables cursor"));
    };
    let ts: i64 = caps[1]
        .parse()
        .map_err(|_| RpcError::value("Invalid deliverables cursor"))?;
    Ok(Some((-ts, caps[2].to_owned())))
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_deliverables_projection(
    conversation_id: &str,
    project_path: &str,
    mut items: Vec<Value>,
    receipts: &Map<String, Value>,
    links: &Map<String, Value>,
    board_tasks: &[Value],
    artifacts: &[Value],
    turn_of_artifact: &Map<String, Value>,
    title_max: usize,
    summary_max: usize,
) -> Vec<Value> {
    let mut attached: HashSet<String> = HashSet::new();
    for item in &mut items {
        let tid = item
            .get("source")
            .and_then(|s| s.get("turnId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let receipt = receipts.get(tid).and_then(Value::as_object);
        let files = item
            .get("files")
            .filter(|v| is_truthy(v))
            .cloned()
            .or_else(|| {
                receipt
                    .and_then(|r| r.get("files"))
                    .filter(|v| is_truthy(v))
                    .cloned()
            });
        if let Some(fval) = files {
            if let Some(arr) = fval.as_array() {
                for entry in arr {
                    if let Some(aid) = entry.get("artifactId").and_then(Value::as_str) {
                        attached.insert(aid.to_owned());
                    }
                }
            }
            if let Some(obj) = item.as_object_mut() {
                obj.insert("files".to_owned(), fval);
            }
        }
        if item.get("tasks").is_none() {
            if let Some(rtasks) = receipt
                .and_then(|r| r.get("tasks"))
                .filter(|v| is_truthy(v))
            {
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("tasks".to_owned(), rtasks.clone());
                }
            }
        }
    }
    let mut delivered: HashSet<String> = HashSet::new();
    for item in &mut items {
        if item.get("kind").and_then(Value::as_str) == Some("report") {
            if let Some(tid) = item
                .get("source")
                .and_then(|s| s.get("turnId"))
                .and_then(Value::as_str)
            {
                if let Some(linked) = links.get(tid).and_then(Value::as_array) {
                    if !linked.is_empty() {
                        let mut existing = item
                            .get("tasks")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let named: HashSet<String> = existing
                            .iter()
                            .filter_map(|t| t.get("key").and_then(Value::as_str).map(str::to_owned))
                            .collect();
                        for t in linked {
                            if let Some(k) = t.get("key").and_then(Value::as_str) {
                                if !named.contains(k) {
                                    existing.push(t.clone());
                                }
                            }
                        }
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("tasks".to_owned(), Value::Array(existing));
                        }
                    }
                }
            }
        }
        if item.get("reportKind").and_then(Value::as_str) == Some("delivery") {
            for k in own_task_keys(item, project_path) {
                delivered.insert(k);
            }
        }
    }
    for task in board_tasks {
        if task.get("status").and_then(Value::as_str) == Some("completed") {
            let key = task.get("key").and_then(Value::as_str).unwrap_or("");
            if !delivered.contains(key) {
                items.push(completion_item(task, project_path, title_max, summary_max));
            }
        }
    }
    for row in artifacts {
        let aid = row.get("id").and_then(Value::as_str).unwrap_or("");
        if attached.contains(aid) {
            continue;
        }
        let src = match turn_of_artifact.get(aid) {
            Some(turn) => source_ref(conversation_id, turn),
            None => Value::Null,
        };
        if let Some(art_item) = artifact_item(row, project_path, &src, title_max) {
            items.push(art_item);
        }
    }
    items.sort_by_key(|item| {
        let created = item.get("createdAt").and_then(strict_i64).unwrap_or(0);
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        (-created, item_digest(id))
    });
    items
}

#[allow(clippy::too_many_arguments)]
pub fn paginate_deliverables(
    conversation_id: &str,
    project_path: &str,
    items: Vec<Value>,
    board_tasks: &[Value],
    task_filter: Option<&str>,
    after: Option<(i64, String)>,
    page_size: usize,
) -> Value {
    let (summary, other) = summarize_items(&items, board_tasks, project_path);
    let mut filtered = match task_filter {
        Some(tf) => items
            .into_iter()
            .filter(|item| {
                let keys = own_task_keys(item, project_path);
                if keys.is_empty() {
                    tf == OTHER_TASKS
                } else {
                    keys.iter().any(|k| k == tf)
                }
            })
            .collect(),
        None => items,
    };
    if let Some(after_key) = after {
        filtered.retain(|item| {
            let created = item.get("createdAt").and_then(strict_i64).unwrap_or(0);
            let id = item.get("id").and_then(Value::as_str).unwrap_or("");
            (-created, item_digest(id)) > after_key
        });
    }
    let has_more = filtered.len() > page_size;
    let page: Vec<Value> = filtered.into_iter().take(page_size).collect();
    let next_cursor = if has_more {
        page.last().map(|last| {
            let created = last.get("createdAt").and_then(strict_i64).unwrap_or(0);
            let id = last.get("id").and_then(Value::as_str).unwrap_or("");
            Value::String(format!("{created}:{}", item_digest(id)))
        })
    } else {
        None
    };
    json!({
        "conversationId": conversation_id,
        "items": page,
        "nextCursor": next_cursor.unwrap_or(Value::Null),
        "tasks": summary,
        "otherCount": other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_item_and_cursor_work() {
        let turn = json!({
            "turnId": "t1",
            "conversationId": "c1",
            "ordinal": 3,
            "kind": "coordinator_report.delivery",
            "actor": "assistant",
            "createdAt": 100,
            "projection": {"content": "Title\n\nBody text"}
        });
        let item = report_item(&turn, "/p", &[], &[], &["delivery".to_owned()], 120, 400);
        assert_eq!(item["id"], "report:t1");
        assert_eq!(item["reportKind"], "delivery");
        assert_eq!(item["title"], "Title");
        assert_eq!(item["summary"], "Body text");
    }
}
