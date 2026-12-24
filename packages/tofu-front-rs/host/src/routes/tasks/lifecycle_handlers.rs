//! Task lookup, durable snapshots, conversation wire views, and task abort handlers.

use super::*;

pub(super) fn parse_task_read_view(query: Option<&str>) -> Result<bool, &'static str> {
    let mut values = Vec::new();
    if let Some(q) = query {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if k == "view" {
                values.push(v.into_owned());
            }
        }
    }
    if values.len() > 1 {
        return Err("view must be current or durable");
    }
    if let Some(first) = values.first() {
        match first.as_str() {
            "current" => return Ok(false),
            "durable" => return Ok(true),
            _ => return Err("view must be current or durable"),
        }
    }
    Ok(false)
}

pub(super) fn nonneg_i64(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
}

pub(super) fn json_i64(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

pub(super) fn json_object(val: Option<&Value>) -> Map<String, Value> {
    match val {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Map::new();
            }
            serde_json::from_str::<Value>(trimmed)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()
        }
        _ => Map::new(),
    }
}

fn is_complete_error_envelope(obj: &Map<String, Value>) -> bool {
    let str_fields = [
        "kind", "severity", "message", "hint", "detail", "model", "context", "source", "raw",
    ];
    if !str_fields
        .iter()
        .all(|f| obj.get(*f).is_some_and(Value::is_string))
    {
        return false;
    }
    if !obj.get("retryable").is_some_and(Value::is_boolean) {
        return false;
    }
    if !matches!(
        obj.get("severity").and_then(Value::as_str),
        Some("warning" | "error")
    ) {
        return false;
    }
    obj.get("message")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

fn make_generic_error_envelope(raw_text: &str) -> Value {
    let detail: String = raw_text.chars().take(200).collect();
    let raw: String = raw_text.chars().take(300).collect();
    json!({
        "kind": "generic",
        "severity": "error",
        "retryable": false,
        "message": "⚠️ 模型调用失败\nLLM call failed",
        "hint": "解决办法 / How to fix:\n• 展开下方错误详情查看原始原因。\n• 若反复出现，请查看服务器日志（logs/error.log）定位根因；若确认是 Key/配额问题，再前往 「设置 → Keys / Providers」 处理。\n\n• Expand the error detail below for the underlying cause.\n• If it recurs, check the server logs (logs/error.log) for the root cause; only if it proves to be a key/quota problem, go to \"Settings → Keys / Providers\".",
        "detail": detail,
        "model": "",
        "context": "",
        "source": "",
        "raw": raw,
        "titleKey": "err.k.generic.title",
        "hintKey": "err.k.generic.hint",
    })
}

/// Deserialize `task_results.error` matching `packages/tofu-core-utils/src/error.rs`.
/// Returns `Err(())` only if an incomplete typed JSON dict requires Python's
/// full multi-kind title table to normalize.
fn parse_error_envelope(val: Option<&Value>) -> Result<Option<Value>, ()> {
    let Some(v) = val else {
        return Ok(None);
    };
    match v {
        Value::Null => Ok(None),
        Value::Object(obj) => {
            if is_complete_error_envelope(obj) {
                Ok(Some(Value::Object(obj.clone())))
            } else {
                Err(())
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.starts_with('{') {
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
                    if obj.contains_key("kind") {
                        return if is_complete_error_envelope(&obj) {
                            Ok(Some(Value::Object(obj)))
                        } else {
                            Err(())
                        };
                    }
                    return Ok(Some(make_generic_error_envelope(trimmed)));
                }
            }
            Ok(Some(make_generic_error_envelope(trimmed)))
        }
        other => Ok(Some(make_generic_error_envelope(&other.to_string()))),
    }
}

const CONVERSATION_TASK_KIND: &str = "conversation-attempt";

pub(super) async fn has_active_worker_for_task(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
) -> bool {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("task_kinds".to_owned(), json!([CONVERSATION_TASK_KIND]));
    let Ok(Value::Array(rows)) = routes.query("worker_job.active.list", payload).await else {
        return false;
    };
    rows.iter()
        .any(|row| row.get("taskId").and_then(Value::as_str) == Some(task_id))
}

pub(in crate::routes) async fn owned_task_replay_record(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
    include_terminal_payload: bool,
    include_metadata: bool,
) -> Result<Option<(Map<String, Value>, i64)>, RouteStorageError> {
    if task_id.is_empty() {
        return Ok(None);
    }
    let mut payload = Map::new();
    payload.insert("key".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert(
        "include_terminal_payload".to_owned(),
        Value::Bool(include_terminal_payload),
    );
    payload.insert("include_metadata".to_owned(), Value::Bool(include_metadata));
    let raw = routes.query("task_results.replay_get", payload).await?;
    let Some(obj) = raw.as_object() else {
        return Ok(None);
    };
    let updated_at_ms = nonneg_i64(obj.get("updated_at_ms"));
    Ok(Some((obj.clone(), updated_at_ms)))
}

pub(super) async fn read_event_bounds(
    routes: &NativeRoutes,
    task_id: &str,
) -> Result<(i64, i64, i64), RouteStorageError> {
    if task_id.is_empty() {
        return Ok((0, 0, 0));
    }
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    let raw = routes.query("event.bounds", payload).await?;
    Ok(event_bounds(&raw))
}

pub(super) fn event_bounds(raw: &Value) -> (i64, i64, i64) {
    let obj = raw.as_object();
    let retained_count = obj
        .map(|m| nonneg_i64(m.get("retained_count")))
        .unwrap_or(0);
    if retained_count == 0 {
        return (0, 0, 0);
    }
    let base_cursor = obj.map(|m| nonneg_i64(m.get("base_cursor"))).unwrap_or(0);
    let next_cursor = obj
        .map(|m| nonneg_i64(m.get("next_cursor")))
        .unwrap_or(0)
        .max(base_cursor + 1);
    (retained_count, base_cursor, next_cursor)
}

#[derive(Clone)]
pub(super) struct DurableSnapshot {
    pub(super) task_id: String,
    pub(super) user_id: i64,
    pub(super) status: String,
    pub(super) conv_id: String,
    pub(super) content: String,
    pub(super) thinking: String,
    pub(super) error: Option<Value>,
    pub(super) metadata: Map<String, Value>,
    pub(super) created_at_ms: i64,
    pub(super) updated_at_ms: i64,
    pub(super) completed_at_ms: i64,
    pub(super) retained_count: i64,
    pub(super) base_cursor: i64,
    pub(super) next_cursor: i64,
}

impl DurableSnapshot {
    pub(super) fn is_terminal(&self) -> bool {
        TERMINAL_STATUSES.contains(&self.status.as_str())
    }

    pub(super) fn from_record(
        task_id: &str,
        owner: i64,
        record: &Map<String, Value>,
        record_updated_at_ms: i64,
        bounds: (i64, i64, i64),
    ) -> Result<Self, ()> {
        let metadata = json_object(record.get("metadata"));
        let status = record
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("running")
            .to_ascii_lowercase();
        let created_at_ms = nonneg_i64(record.get("created_at"));
        let completed_at_ms = nonneg_i64(record.get("completed_at"));
        let updated_at_ms = if record_updated_at_ms > 0 {
            record_updated_at_ms
        } else if completed_at_ms > 0 {
            completed_at_ms
        } else {
            created_at_ms
        };
        let error = parse_error_envelope(record.get("error"))?;
        Ok(Self {
            task_id: task_id.to_owned(),
            user_id: owner,
            status,
            conv_id: record
                .get("conv_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            content: record
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            thinking: record
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            error,
            metadata,
            created_at_ms,
            updated_at_ms,
            completed_at_ms,
            retained_count: bounds.0,
            base_cursor: bounds.1,
            next_cursor: bounds.2,
        })
    }

    fn public_task_json(&self) -> Value {
        let created_at = if self.created_at_ms != 0 {
            (self.created_at_ms as f64) / 1000.0
        } else {
            0.0
        };
        let updated_at = if self.updated_at_ms != 0 {
            (self.updated_at_ms as f64) / 1000.0
        } else {
            created_at
        };
        let finished_at = if self.is_terminal() && self.completed_at_ms != 0 {
            json!((self.completed_at_ms as f64) / 1000.0)
        } else {
            Value::Null
        };
        let meta = if !self.conv_id.is_empty() {
            json!({"convId": self.conv_id})
        } else {
            json!({})
        };

        let mut task = Map::new();
        task.insert("id".to_owned(), Value::String(self.task_id.clone()));
        task.insert("kind".to_owned(), Value::String("chat".to_owned()));
        task.insert("status".to_owned(), Value::String(self.status.clone()));
        task.insert("convId".to_owned(), Value::String(self.conv_id.clone()));
        task.insert("content".to_owned(), Value::String(self.content.clone()));
        task.insert("thinking".to_owned(), Value::String(self.thinking.clone()));
        task.insert(
            "error".to_owned(),
            self.error.clone().unwrap_or(Value::Null),
        );
        task.insert("created_at".to_owned(), json!(created_at));
        task.insert("updated_at".to_owned(), json!(updated_at));
        task.insert("finished_at".to_owned(), finished_at);
        task.insert(
            "event_replay".to_owned(),
            json!({
                "retained_count": self.retained_count,
                "base_cursor": self.base_cursor,
                "next_cursor": self.next_cursor,
            }),
        );
        task.insert("meta".to_owned(), meta);
        for field in PUBLIC_RESULT_METADATA_FIELDS {
            if let Some(val) = self.metadata.get(field) {
                task.insert(field.to_owned(), val.clone());
            }
        }
        task.insert("readSource".to_owned(), Value::String("durable".to_owned()));
        Value::Object(task)
    }
}

pub(super) async fn bound_attempt(
    routes: &NativeRoutes,
    snapshot: &DurableSnapshot,
    metadata: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    if snapshot.is_terminal() && snapshot.status != RECOVERY_RETIRED_STATUS {
        return None;
    }
    if snapshot.conv_id.is_empty() {
        return None;
    }
    let turn_id = metadata
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let attempt_id = metadata
        .get("attemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let mut payload = Map::new();
    payload.insert(
        "attempt_id".to_owned(),
        Value::String(attempt_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(snapshot.user_id));
    let Ok(val) = routes.query("turn.attempt.get", payload).await else {
        return None;
    };
    let attempt = val.as_object()?;
    let st = attempt.get("status").and_then(Value::as_str)?;
    let status_ok = if snapshot.is_terminal() {
        st == snapshot.status
    } else {
        matches!(st, "pending" | "running")
    };
    if attempt.get("taskId").and_then(Value::as_str) != Some(snapshot.task_id.as_str())
        || attempt.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || attempt.get("conversationId").and_then(Value::as_str) != Some(snapshot.conv_id.as_str())
        || !status_ok
    {
        return None;
    }
    Some(attempt.clone())
}

pub(super) async fn apply_turn_projection(
    routes: &NativeRoutes,
    mut snapshot: DurableSnapshot,
) -> DurableSnapshot {
    let Some(attempt) = bound_attempt(routes, &snapshot, &snapshot.metadata).await else {
        return snapshot;
    };
    let Some(turn_id) = attempt.get("turnId").and_then(Value::as_str) else {
        return snapshot;
    };
    let Some(attempt_id) = attempt.get("attemptId").and_then(Value::as_str) else {
        return snapshot;
    };
    let mut turn_payload = Map::new();
    turn_payload.insert(
        "conversation_id".to_owned(),
        Value::String(snapshot.conv_id.clone()),
    );
    turn_payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    turn_payload.insert("user_id".to_owned(), Value::from(snapshot.user_id));
    let Ok(turn_val) = routes.query("turn.get", turn_payload).await else {
        return snapshot;
    };
    let Some(turn) = turn_val.as_object() else {
        return snapshot;
    };
    if turn.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id) {
        return snapshot;
    }
    let projection = turn.get("projection").and_then(Value::as_object);
    if let Some(proj) = projection {
        for field in TURN_PROJECTION_PUBLIC_FIELDS {
            if let Some(val) = proj.get(field) {
                snapshot.metadata.insert(field.to_owned(), val.clone());
            }
        }
        snapshot.content = proj
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        snapshot.thinking = proj
            .get("thinking")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
    } else {
        snapshot.content.clear();
        snapshot.thinking.clear();
    }
    if let Some(st) = attempt.get("status").and_then(Value::as_str) {
        snapshot.status = st.to_owned();
    }
    let turn_updated_at_ms = nonneg_i64(turn.get("updatedAt"));
    snapshot.updated_at_ms = snapshot.updated_at_ms.max(turn_updated_at_ms);
    snapshot
}

pub(super) async fn handle_conv_wire(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Ok(Value::Object(_)) => {}
        Ok(_) => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
    let page = read_conversation_task_page(routes, owner, conv_id, 100, None).await;
    let wire = conversation_wire::project(routes, owner, conv_id, &page).await;
    Some(v4_conditional_read_response(
        method, headers, &wire, request_id,
    ))
}

pub(super) async fn handle_by_conv(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Ok(Value::Object(_)) => {}
        Ok(_) => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }

    let limit = query_param(query, "limit")
        .filter(|s| !s.is_empty())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(30)
        .clamp(1, 100);

    let before: Option<i64> = match query_param(query, "before").filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => Some(v.max(0)),
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "before must be an integer ms cursor",
                    path,
                    request_id,
                ));
            }
        },
    };

    let page = read_conversation_task_page(routes, owner, conv_id, limit, before).await;
    Some(v4_conditional_read_response(
        method, headers, &page, request_id,
    ))
}

async fn read_conversation_task_page(
    routes: &NativeRoutes,
    owner: i64,
    conv_id: &str,
    limit: i64,
    before: Option<i64>,
) -> Value {
    let mut rows: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut persisted_ids: HashSet<String> = HashSet::new();
    let mut read_error = false;
    let mut durable_has_more = false;

    let mut trace_payload = Map::new();
    trace_payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    trace_payload.insert("user_id".to_owned(), Value::from(owner));
    trace_payload.insert("limit".to_owned(), Value::from(limit));
    trace_payload.insert("include_request_counts".to_owned(), Value::Bool(true));
    if let Some(cursor_ms) = before {
        trace_payload.insert("before_created_at".to_owned(), Value::from(cursor_ms));
    }
    match routes.query("turn.timing_trace.list", trace_payload).await {
        Ok(val) => {
            if let Some(obj) = val.as_object() {
                durable_has_more = obj
                    .get("has_more")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(records) = obj.get("records").and_then(Value::as_array) {
                    for rec in records {
                        let Some(rec_obj) = rec.as_object() else {
                            continue;
                        };
                        let tid = rec_obj.get("task_id").and_then(Value::as_str).unwrap_or("");
                        if tid.is_empty() || rows.contains_key(tid) {
                            continue;
                        }
                        let mut item = Map::new();
                        item.insert("taskId".to_owned(), Value::String(tid.to_owned()));
                        item.insert(
                            "status".to_owned(),
                            Value::String(
                                rec_obj
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            ),
                        );
                        item.insert(
                            "createdAt".to_owned(),
                            Value::from(json_i64(rec_obj.get("created_at"))),
                        );
                        item.insert(
                            "completedAt".to_owned(),
                            rec_obj.get("settled_at").cloned().unwrap_or(Value::Null),
                        );
                        item.insert(
                            "turnId".to_owned(),
                            Value::String(
                                rec_obj
                                    .get("turn_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            ),
                        );
                        item.insert(
                            "live".to_owned(),
                            Value::Bool(
                                rec_obj.get("status").and_then(Value::as_str) == Some("running"),
                            ),
                        );
                        if let Some(count) = rec_obj.get("request_count").and_then(Value::as_u64) {
                            item.insert("requestCount".to_owned(), Value::from(count));
                        }
                        rows.insert(tid.to_owned(), item);
                        persisted_ids.insert(tid.to_owned());
                    }
                }
            }
        }
        Err(_) => {
            read_error = true;
        }
    }

    let fetch_limit = (limit * 4).max(limit + 1).clamp(60, 1000);
    let mut legacy_has_more = false;
    let mut summary_payload = Map::new();
    summary_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    summary_payload.insert("limit".to_owned(), Value::from(fetch_limit));
    summary_payload.insert("user_id".to_owned(), Value::from(owner));
    summary_payload.insert("scan_limit".to_owned(), Value::from(10_000));
    summary_payload.insert(
        "order_by".to_owned(),
        Value::String("created_at_desc".to_owned()),
    );
    match routes
        .query("task_results.summary_list", summary_payload)
        .await
    {
        Ok(val) => {
            if let Some(records) = val
                .as_object()
                .and_then(|o| o.get("records"))
                .and_then(Value::as_array)
            {
                legacy_has_more = val["capped"] == true || (records.len() as i64) >= fetch_limit;
                for row in records {
                    let Some(row_obj) = row.as_object() else {
                        continue;
                    };
                    let Some(tid) = row_obj.get("key").and_then(Value::as_str) else {
                        continue;
                    };
                    if rows.contains_key(tid) {
                        continue;
                    }
                    let created_at = json_i64(row_obj.get("created_at"));
                    if let Some(b) = before {
                        if created_at >= b {
                            continue;
                        }
                    }
                    let mut item = Map::new();
                    item.insert("taskId".to_owned(), Value::String(tid.to_owned()));
                    item.insert(
                        "status".to_owned(),
                        Value::String(
                            row_obj
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        ),
                    );
                    item.insert("createdAt".to_owned(), Value::from(created_at));
                    item.insert(
                        "completedAt".to_owned(),
                        row_obj.get("completed_at").cloned().unwrap_or(Value::Null),
                    );
                    item.insert("live".to_owned(), Value::Bool(false));
                    rows.insert(tid.to_owned(), item);
                    persisted_ids.insert(tid.to_owned());
                }
            }
        }
        Err(_) => {
            read_error = true;
        }
    }

    let mut tasks: Vec<Map<String, Value>> = rows.into_values().collect();
    tasks.sort_by(|a, b| {
        let ca = json_i64(a.get("createdAt"));
        let cb = json_i64(b.get("createdAt"));
        cb.cmp(&ca)
    });
    tasks.truncate(limit as usize);

    let parent_ids: BTreeSet<String> = tasks
        .iter()
        .filter_map(|t| t.get("taskId").and_then(Value::as_str).map(str::to_owned))
        .collect();

    if !parent_ids.is_empty() {
        let mut ev_payload = Map::from_iter([
            ("conversation_id".to_owned(), json!(conv_id)),
            ("user_id".to_owned(), json!(owner)),
        ]);
        ev_payload.insert(
            "task_ids".to_owned(),
            Value::Array(parent_ids.iter().cloned().map(Value::String).collect()),
        );
        match routes.query("event.inspector_summary", ev_payload).await {
            Ok(summary_val) => {
                let records = summary_val
                    .as_object()
                    .and_then(|o| o.get("records"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let parent_created: HashMap<String, i64> = tasks
                    .iter()
                    .filter_map(|t| {
                        let id = t.get("taskId").and_then(Value::as_str)?.to_owned();
                        Some((id, json_i64(t.get("createdAt"))))
                    })
                    .collect();

                for record in &records {
                    let Some(rec_obj) = record.as_object() else {
                        continue;
                    };
                    let tid = rec_obj.get("task_id").and_then(Value::as_str).unwrap_or("");
                    if let Some((parent, agent_id)) = tid.split_once("#agent:") {
                        if !agent_id.is_empty() && parent_ids.contains(parent) {
                            let first_ms = json_i64(rec_obj.get("first_event_at_ms"));
                            let created = if first_ms != 0 {
                                first_ms
                            } else {
                                *parent_created.get(parent).unwrap_or(&0)
                            };
                            let mut child = Map::new();
                            child.insert("taskId".to_owned(), Value::String(tid.to_owned()));
                            child.insert(
                                "parentTaskId".to_owned(),
                                Value::String(parent.to_owned()),
                            );
                            child.insert("agentId".to_owned(), Value::String(agent_id.to_owned()));
                            child.insert("isSwarmAgent".to_owned(), Value::Bool(true));
                            child.insert(
                                "status".to_owned(),
                                Value::String("swarm-agent".to_owned()),
                            );
                            child.insert("createdAt".to_owned(), Value::from(created));
                            child.insert("completedAt".to_owned(), Value::Null);
                            child.insert("live".to_owned(), Value::Bool(false));
                            tasks.push(child);
                        }
                    }
                }

                tasks.sort_by(|a, b| {
                    let ca = json_i64(a.get("createdAt"));
                    let cb = json_i64(b.get("createdAt"));
                    let ta = a.get("taskId").and_then(Value::as_str).unwrap_or("");
                    let tb = b.get("taskId").and_then(Value::as_str).unwrap_or("");
                    (cb, tb).cmp(&(ca, ta))
                });

                let mut summary_by_id: HashMap<String, &Map<String, Value>> = HashMap::new();
                for record in &records {
                    if let Some(rec_obj) = record.as_object() {
                        if let Some(tid) = rec_obj.get("task_id").and_then(Value::as_str) {
                            summary_by_id.insert(tid.to_owned(), rec_obj);
                        }
                    }
                }
                for task in &mut tasks {
                    if let Some(tid) = task.get("taskId").and_then(Value::as_str) {
                        if let Some(rec) = summary_by_id.get(tid) {
                            task.entry("requestCount".to_owned())
                                .or_insert_with(|| Value::from(json_i64(rec.get("request_count"))));
                            task.insert(
                                "stateCount".to_owned(),
                                Value::from(json_i64(rec.get("state_count"))),
                            );
                            task.insert(
                                "legacyCount".to_owned(),
                                Value::from(json_i64(rec.get("legacy_count"))),
                            );
                            let has_ev = json_i64(rec.get("event_count")) != 0;
                            task.insert("hasEvents".to_owned(), Value::Bool(has_ev));
                        }
                    }
                }
            }
            Err(_) => {
                read_error = true;
                for task in &mut tasks {
                    task.insert("readError".to_owned(), Value::Bool(true));
                }
            }
        }
    }

    let mut selected_persisted_ids: HashSet<String> = HashSet::new();
    for task in &mut tasks {
        let req_c = json_i64(task.get("requestCount"));
        let st_c = json_i64(task.get("stateCount"));
        let leg_c = json_i64(task.get("legacyCount"));
        task.entry("requestCount".to_owned())
            .or_insert_with(|| Value::from(0));
        task.entry("stateCount".to_owned())
            .or_insert_with(|| Value::from(0));
        task.entry("legacyCount".to_owned())
            .or_insert_with(|| Value::from(0));
        let prev_has = task
            .get("hasEvents")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        task.insert(
            "hasEvents".to_owned(),
            Value::Bool(prev_has || req_c != 0 || st_c != 0 || leg_c != 0),
        );
        if let Some(tid) = task
            .get("taskId")
            .and_then(Value::as_str)
            .filter(|id| persisted_ids.contains(*id))
        {
            selected_persisted_ids.insert(tid.to_owned());
        }
    }

    let has_more =
        durable_has_more || legacy_has_more || persisted_ids.len() > selected_persisted_ids.len();
    let mut out = Map::new();
    out.insert("convId".to_owned(), Value::String(conv_id.to_owned()));
    out.insert(
        "tasks".to_owned(),
        Value::Array(tasks.into_iter().map(Value::Object).collect()),
    );
    out.insert("hasMore".to_owned(), Value::Bool(has_more));
    if read_error {
        out.insert("readError".to_owned(), Value::Bool(true));
    }

    Value::Object(out)
}

pub(super) async fn handle_get_task(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let durable_only = match parse_task_read_view(query) {
        Ok(flag) => flag,
        Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
    };
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    if let Some(attempt) = tofu_contracts::conversation_task_read::attempt_id(task_id) {
        let view = if durable_only {
            current_attempt::View::Durable
        } else {
            current_attempt::View::CurrentOrDurable
        };
        match current_attempt::read(routes, owner, task_id, attempt, view).await {
            Ok(current_attempt::Read::Snapshot(snapshot)) => {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &snapshot.public_task_json(),
                    request_id,
                ));
            }
            Ok(current_attempt::Read::Missing) if !durable_only => {
                return Some(v4_not_found(method, "Task not found", path, request_id));
            }
            Ok(current_attempt::Read::Missing | current_attempt::Read::Fallback) => {}
            Err(error) => {
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        }
    }

    if !durable_only && has_active_worker_for_task(routes, owner, task_id).await {
        return Some(v4_native_runtime_unavailable(
            method,
            "Live task state is unavailable without an attached execution host.",
            path,
            request_id,
        ));
    }

    let owned = match owned_task_replay_record(routes, task_id, owner, true, true).await {
        Ok(res) => res,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        }
    };
    let Some((record, updated_at_ms)) = owned else {
        if !durable_only {
            match super::super::research::load_public_action_task(routes, owner, task_id).await {
                Ok(Some(action)) => {
                    return Some(v4_conditional_read_response(
                        method, headers, &action, request_id,
                    ));
                }
                Ok(None) => {}
                Err(error) => {
                    return Some(super::super::v4_storage_problem(
                        method, &error, path, request_id, false,
                    ))
                }
            }
        }
        return Some(v4_not_found(method, "Task not found", path, request_id));
    };
    let bounds = match read_event_bounds(routes, task_id).await {
        Ok(b) => b,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        }
    };
    let Ok(snapshot) = DurableSnapshot::from_record(task_id, owner, &record, updated_at_ms, bounds)
    else {
        return Some(v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "task_snapshot_invalid",
            "Invalid task snapshot",
            "The stored task snapshot is malformed",
            path,
            request_id,
        ));
    };
    let snapshot = apply_turn_projection(routes, snapshot).await;
    Some(v4_conditional_read_response(
        method,
        headers,
        &snapshot.public_task_json(),
        request_id,
    ))
}

pub(super) async fn handle_task_abort(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    match owned_task_replay_record(routes, task_id, owner, false, false).await {
        Ok(Some((record, _)))
            if matches!(
                record.get("status").and_then(Value::as_str),
                Some("running" | "pending")
            ) => {}
        Ok(_) => return Some(v4_not_found(method, "Task not found", path, request_id)),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
    let payload = json!({"task_id":task_id, "user_id":owner, "source":"user"});
    let command_id = crate::routes::wire_helpers::bounded_receipt_command_id(
        "headless-task",
        owner,
        format!("headless-task:{task_id}:stop"),
        &[task_id, "stop"],
    );
    let receipt = match routes
        .command(
            "task_results.abort",
            payload.as_object().expect("task stop payload").clone(),
            Some(command_id),
        )
        .await
    {
        Ok(receipt) => receipt,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    if receipt["signaled"] == false {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    }
    if receipt["signaled"] != true || !receipt["changed"].is_boolean() {
        return Some(v4_problem(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_unavailable",
            "Execution unavailable",
            "Storage did not confirm the Stop request.",
            path,
            request_id,
        ));
    }
    mark_task_abort_requested(owner, task_id);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"aborted":true, "task_id":task_id, "status":"aborted"}),
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::{Arc, Mutex};

    struct TaskAbortStore {
        commands: Mutex<Vec<String>>,
    }

    impl ApiStoragePort for TaskAbortStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(operation, "task_results.replay_get");
            Ok(json!({"status": "running", "updated_at_ms": 1}))
        }

        fn command(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(operation, "task_results.abort");
            self.commands
                .lock()
                .unwrap()
                .push(command_id.expect("command_id present").to_owned());
            Ok(json!({"signaled": true, "changed": true}))
        }
    }

    fn test_principal(owner: i64) -> AuthContext {
        AuthContext {
            key_id: "test".into(),
            name: "test".into(),
            scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: owner.to_string(),
            tenant_id: Some("default".into()),
        }
    }

    #[tokio::test]
    async fn handle_task_abort_bounds_long_and_control_task_ids() {
        let store = Arc::new(TaskAbortStore {
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let p7 = test_principal(7);
        let p8 = test_principal(8);
        let long_task = "t".repeat(220);

        for (task_id, principal) in [
            ("task-123", &p7),
            (long_task.as_str(), &p7),
            (long_task.as_str(), &p7),
            (long_task.as_str(), &p8),
            ("task\r\n1", &p7),
            ("task\0one", &p7),
        ] {
            let resp = handle_task_abort(
                &routes,
                &Method::POST,
                "/api/v4/tasks/x/abort",
                task_id,
                Some(principal),
                "req",
            )
            .await
            .expect("handled");
            assert_eq!(resp.status(), StatusCode::OK);
        }

        let cmds = store.commands.lock().unwrap();
        assert_eq!(cmds.len(), 6);
        assert_eq!(cmds[0], "headless-task:task-123:stop");
        assert_eq!(cmds[1], cmds[2]);
        assert_ne!(cmds[1], cmds[3]);
        assert!(cmds[1].starts_with("headless-task:7:"));
        assert!(cmds[3].starts_with("headless-task:8:"));
        for cmd in &cmds[1..] {
            assert!(cmd.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{cmd:?}");
            assert!(!cmd.bytes().any(|b| b.is_ascii_control()), "{cmd:?}");
        }
        assert_ne!(cmds[4], cmds[5]);
    }
}
