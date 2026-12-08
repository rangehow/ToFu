//! Task persisted trace sanitization/compaction, request payload inspection, and raw archive handlers.

use super::*;

fn bounded_trace_text(val: &Value, max_chars: usize) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.chars().take(max_chars).collect(),
        other => other.to_string().chars().take(max_chars).collect(),
    }
}

fn sanitize_trace_value(value: &Value, depth: usize) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Number(num) => {
            if num.is_i64() || num.is_u64() {
                value.clone()
            } else if let Some(f) = num.as_f64() {
                if f.is_finite() {
                    value.clone()
                } else {
                    Value::Null
                }
            } else {
                Value::Null
            }
        }
        Value::String(s) => Value::String(s.chars().take(400).collect()),
        other if depth >= 5 => Value::String(bounded_trace_text(other, 200)),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map.iter().take(32) {
                let name: String = k.chars().take(100).collect();
                if name.is_empty() || name.starts_with('_') {
                    continue;
                }
                out.insert(name, sanitize_trace_value(v, depth + 1));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(32)
                .map(|child| sanitize_trace_value(child, depth + 1))
                .collect(),
        ),
    }
}

fn bounded_trace_rows(
    rows: Option<&Value>,
    max_items: usize,
    keep_recent: bool,
) -> (Vec<Value>, i64) {
    let clean: Vec<Value> = rows
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|item| item.is_object())
                .map(|item| sanitize_trace_value(item, 0))
                .collect()
        })
        .unwrap_or_default();
    if clean.len() <= max_items {
        return (clean, 0);
    }
    let dropped = (clean.len() - max_items) as i64;
    if keep_recent {
        let start = clean.len() - max_items;
        (clean[start..].to_vec(), dropped)
    } else {
        let head = max_items / 2;
        let tail = max_items - head;
        let mut combined = Vec::with_capacity(max_items);
        combined.extend_from_slice(&clean[..head]);
        combined.extend_from_slice(&clean[clean.len() - tail..]);
        (combined, dropped)
    }
}

pub(super) fn compact_trace_document(
    document: &Map<String, Value>,
    source_override: Option<&str>,
) -> Value {
    let scalar_fields = [
        "version",
        "taskId",
        "eventsAvailable",
        "eventLogAvailable",
        "status",
        "running",
        "coverage",
        "coverageReason",
        "clockSource",
        "tStart",
        "tEnd",
        "totalMs",
    ];
    let mut out = Map::new();
    for key in scalar_fields {
        if let Some(val) = document.get(key) {
            out.insert(key.to_owned(), sanitize_trace_value(val, 0));
        }
    }
    if let Some(src) = source_override.or_else(|| document.get("source").and_then(Value::as_str)) {
        if !src.is_empty() {
            out.insert(
                "source".to_owned(),
                Value::String(src.chars().take(40).collect()),
            );
        }
    }
    if document
        .get("detailCompacted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.insert("detailCompacted".to_owned(), Value::Bool(true));
    }
    if document
        .get("compacted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.insert("compacted".to_owned(), Value::Bool(true));
    }

    let mut dropped_over_budget = 0i64;
    if let Some(summary_val) = document.get("summary").filter(|v| v.is_object()) {
        let mut sanitized_summary = sanitize_trace_value(summary_val, 0);
        if let Some(raw_ob) = summary_val.get("overBudget").filter(|v| v.is_array()) {
            let (rows, dropped) = bounded_trace_rows(Some(raw_ob), TRACE_MAX_SPANS, false);
            dropped_over_budget = dropped;
            if let Some(sum_obj) = sanitized_summary.as_object_mut() {
                sum_obj.insert("overBudget".to_owned(), Value::Array(rows));
            }
        }
        out.insert("summary".to_owned(), sanitized_summary);
    }

    let (spans, dropped_spans) = bounded_trace_rows(document.get("spans"), TRACE_MAX_SPANS, false);
    let (gaps, dropped_gaps) = bounded_trace_rows(document.get("gaps"), TRACE_MAX_GAPS, false);
    let (statuses, dropped_statuses) = bounded_trace_rows(
        document.get("statusHistory"),
        TRACE_MAX_STATUS_ENTRIES,
        true,
    );
    let (observations, dropped_observations) = bounded_trace_rows(
        document.get("clientObservations"),
        TRACE_MAX_CLIENT_OBSERVATIONS,
        true,
    );

    if !spans.is_empty() || document.contains_key("spans") {
        out.insert("spans".to_owned(), Value::Array(spans));
    }
    if !gaps.is_empty() || document.contains_key("gaps") {
        out.insert("gaps".to_owned(), Value::Array(gaps));
    }
    if !statuses.is_empty() || document.contains_key("statusHistory") {
        out.insert("statusHistory".to_owned(), Value::Array(statuses));
    }
    if !observations.is_empty() || document.contains_key("clientObservations") {
        out.insert("clientObservations".to_owned(), Value::Array(observations));
    }

    for (key, newly_dropped) in [
        ("droppedSpans", dropped_spans),
        ("droppedGaps", dropped_gaps),
        ("statusDroppedCount", dropped_statuses),
        ("clientObservationDroppedCount", dropped_observations),
        ("overBudgetDroppedCount", dropped_over_budget),
    ] {
        let total = (nonneg_i64(document.get(key)) + newly_dropped).min(TRACE_MAX_COUNTER);
        if total > 0 {
            out.insert(key.to_owned(), Value::from(total));
            out.insert("compacted".to_owned(), Value::Bool(true));
        }
    }

    let encoded_size = |map: &Map<String, Value>| -> usize {
        serde_json::to_string(&Value::Object(map.clone()))
            .map(|s| s.len())
            .unwrap_or(0)
    };

    if encoded_size(&out) <= TRACE_MAX_PERSISTED_BYTES {
        let markers = [
            "droppedSpans",
            "droppedGaps",
            "statusDroppedCount",
            "clientObservationDroppedCount",
            "overBudgetDroppedCount",
            "detailCompacted",
        ];
        if markers.iter().any(|k| {
            out.get(*k).is_some_and(|v| match v {
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                _ => false,
            })
        }) {
            out.insert("compacted".to_owned(), Value::Bool(true));
        }
        return Value::Object(out);
    }

    for (key, floor, dropped_key, from_front) in [
        ("spans", 24usize, "droppedSpans", false),
        ("statusHistory", 16, "statusDroppedCount", true),
        ("gaps", 16, "droppedGaps", false),
        (
            "clientObservations",
            16,
            "clientObservationDroppedCount",
            true,
        ),
    ] {
        while encoded_size(&out) > TRACE_MAX_PERSISTED_BYTES {
            let len = out
                .get(key)
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            if len <= floor {
                break;
            }
            let remove = (len / 4).max(1);
            if let Some(Value::Array(rows)) = out.get_mut(key) {
                if from_front {
                    rows.drain(0..remove);
                } else {
                    let middle = ((rows.len() - remove) / 2).max(1);
                    let end = (middle + remove).min(rows.len());
                    rows.drain(middle..end);
                }
            }
            let total = (nonneg_i64(out.get(dropped_key)) + remove as i64).min(TRACE_MAX_COUNTER);
            out.insert(dropped_key.to_owned(), Value::from(total));
            out.insert("compacted".to_owned(), Value::Bool(true));
        }
    }

    if encoded_size(&out) > TRACE_MAX_PERSISTED_BYTES {
        if let Some(Value::Array(spans_arr)) = out.get_mut("spans") {
            for span in spans_arr.iter_mut() {
                if let Some(obj) = span.as_object_mut() {
                    if obj
                        .get("attrs")
                        .and_then(Value::as_object)
                        .is_some_and(|a| !a.is_empty())
                    {
                        obj.insert("attrs".to_owned(), Value::Object(Map::new()));
                    }
                }
            }
        }
        out.insert("detailCompacted".to_owned(), Value::Bool(true));
        out.insert("compacted".to_owned(), Value::Bool(true));
    }

    Value::Object(out)
}

pub(super) async fn read_persisted_task_trace(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
) -> Option<Value> {
    if task_id.is_empty() {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let Ok(result) = routes.query("turn.timing_trace.get", payload).await else {
        return None;
    };
    let trace = result
        .as_object()
        .and_then(|o| o.get("timingTrace"))
        .and_then(Value::as_object)?;
    let mut document = trace.clone();
    let has_evidence = document
        .get("eventsAvailable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || document.get("summary").is_some_and(Value::is_object)
        || document
            .get("spans")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || document
            .get("statusHistory")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || document
            .get("clientObservations")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || document.get("tStart").is_some_and(|v| !v.is_null());
    document.insert("version".to_owned(), Value::from(TRACE_CONTRACT_VERSION));
    document.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    document.insert("eventsAvailable".to_owned(), Value::Bool(has_evidence));
    document.insert("eventLogAvailable".to_owned(), Value::Bool(false));
    let source = document
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| TRACE_SOURCES.contains(s))
        .unwrap_or("attempt-receipts")
        .to_owned();
    Some(compact_trace_document(&document, Some(&source)))
}

pub(super) async fn persisted_task_accessible(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
) -> bool {
    let parent = task_id.split("#agent:").next().unwrap_or(task_id);
    let parent = if parent.is_empty() { task_id } else { parent };
    owned_task_replay_record(routes, parent, owner, false, false)
        .await
        .ok()
        .flatten()
        .is_some()
}

pub(super) async fn handle_task_trace(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    if let Some(attempt_id) = tofu_contracts::conversation_task_read::attempt_id(task_id)
        .filter(|attempt| !attempt.contains("#agent:"))
    {
        let response = match native_trace::read(routes, owner, task_id, attempt_id).await {
            Ok(Some(document)) => {
                v4_conditional_read_response(method, headers, &document, request_id)
            }
            Ok(None) => v4_not_found(method, "Task not found", path, request_id),
            Err(_) => crate::routes::v4_service_unavailable(
                method,
                "Trace evidence temporarily unavailable",
                path,
                request_id,
            ),
        };
        return Some(response);
    }

    let durable = read_persisted_task_trace(routes, task_id, owner).await;
    let is_active_worker = has_active_worker_for_task(routes, owner, task_id).await;
    if durable.is_none()
        && !is_active_worker
        && !persisted_task_accessible(routes, task_id, owner).await
    {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    }

    if let Some(ref doc) = durable {
        if doc.get("running").and_then(Value::as_bool) == Some(false)
            && doc.get("summary").is_some_and(Value::is_object)
        {
            return Some(v4_conditional_read_response(
                method, headers, doc, request_id,
            ));
        }
    }

    // Read trace events from storage and fold natively into a contract-valid trace document.
    let mut probe_payload = Map::new();
    probe_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    probe_payload.insert("after_sequence".to_owned(), Value::from(-1));
    probe_payload.insert("limit".to_owned(), Value::from(TRACE_MAX_SPANS as i64));
    probe_payload.insert("payload_types".to_owned(), json!(TRACE_PAYLOAD_TYPES));
    match routes.query("event.list", probe_payload).await {
        Err(_) => {
            if let Some(ref doc) = durable {
                if doc.get("running").and_then(Value::as_bool) == Some(false) {
                    return Some(v4_conditional_read_response(
                        method, headers, doc, request_id,
                    ));
                }
            }
            Some(v4_problem(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "Service unavailable",
                "Trace evidence temporarily unavailable",
                path,
                request_id,
            ))
        }
        Ok(raw_val) => {
            let rows: Vec<Value> = match raw_val {
                Value::Array(arr) => arr,
                Value::Object(obj) => obj
                    .get("events")
                    .or_else(|| obj.get("items"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            if rows.is_empty() {
                let answer = durable.unwrap_or_else(|| {
                    json!({
                        "version": TRACE_CONTRACT_VERSION,
                        "taskId": task_id,
                        "running": is_active_worker,
                        "eventsAvailable": false,
                        "eventLogAvailable": false,
                        "source": "event-log",
                    })
                });
                return Some(v4_conditional_read_response(
                    method, headers, &answer, request_id,
                ));
            }
            let mut spans = Vec::new();
            for (idx, row) in rows.iter().take(TRACE_MAX_SPANS).enumerate() {
                let Some(obj) = row.as_object() else { continue };
                let payload_obj = obj.get("payload").and_then(Value::as_object).unwrap_or(obj);
                let ev_type = payload_obj
                    .get("type")
                    .or_else(|| obj.get("event_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("event");
                let seq = obj
                    .get("sequence")
                    .and_then(Value::as_i64)
                    .unwrap_or(idx as i64);
                spans.push(json!({
                    "id": format!("ev-{seq}"),
                    "kind": ev_type,
                    "sequence": seq,
                    "data": sanitize_trace_value(&Value::Object(payload_obj.clone()), 0),
                }));
            }
            let mut doc = durable
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            doc.insert("version".to_owned(), Value::from(TRACE_CONTRACT_VERSION));
            doc.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
            doc.entry("running".to_owned())
                .or_insert(Value::Bool(is_active_worker));
            doc.insert("eventsAvailable".to_owned(), Value::Bool(true));
            doc.insert("eventLogAvailable".to_owned(), Value::Bool(true));
            doc.insert("source".to_owned(), Value::String("event-log".to_owned()));
            doc.insert(
                "summary".to_owned(),
                json!({
                    "spanCount": spans.len(),
                    "gapCount": 0,
                }),
            );
            doc.insert("spans".to_owned(), Value::Array(spans));
            doc.insert("gaps".to_owned(), json!([]));
            Some(v4_conditional_read_response(
                method,
                headers,
                &Value::Object(doc),
                request_id,
            ))
        }
    }
}

fn inspector_task_path(raw_task_id: &str) -> String {
    let bytes = raw_task_id.as_bytes();
    let lower = raw_task_id.to_ascii_lowercase();
    if let Some(pos) = lower.find("%23agent%3a") {
        let prefix = &raw_task_id[..pos];
        let suffix = &raw_task_id[pos + "%23agent%3a".len()..];
        let valid_seg = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        };
        if valid_seg(prefix) && valid_seg(suffix) && bytes.len() == raw_task_id.len() {
            return format!("{prefix}#agent:{suffix}");
        }
    }
    raw_task_id.to_owned()
}

fn inspector_turn_query(raw_turn: &str) -> String {
    let lower = raw_turn.to_ascii_lowercase();
    if let Some(pos) = lower.find("%3a") {
        let prefix = &raw_turn[..pos];
        let suffix = &raw_turn[pos + 3..];
        let pbytes = prefix.as_bytes();
        let prefix_ok = !pbytes.is_empty()
            && pbytes.len() <= 64
            && pbytes[0].is_ascii_alphabetic()
            && pbytes[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        let suffix_ok = suffix.len() == 32
            && suffix
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if prefix_ok && suffix_ok {
            return format!("{prefix}:{suffix}");
        }
    }
    raw_turn.to_owned()
}

async fn request_inspector_task_accessible(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
) -> bool {
    if let Some((parent, _)) = task_id.split_once("#agent:") {
        persisted_task_accessible(routes, parent, owner).await
            && inspector_child_belongs_to_parent(routes, task_id, parent).await
    } else {
        persisted_task_accessible(routes, task_id, owner).await
    }
}

/// Read full `messages_snapshot` & `tool_wire_projection` events without projection.
/// Returns `Ok(Some(rows))` if complete, `Ok(None)` if truncated/needs Python fallthrough,
/// `Err(())` on storage error.
async fn read_full_snapshot_events(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
    conversation: &str,
) -> Result<Option<Vec<StructuralEventRow>>, ()> {
    let mut rows_out: Vec<StructuralEventRow> = Vec::new();
    let mut after = -1i64;
    let mut scanned = 0usize;
    let mut page_limit = 1000;
    loop {
        let batch = conversation_wire::read_snapshot_page(
            routes,
            owner,
            conversation,
            task_id,
            after,
            &mut page_limit,
        )
        .await
        .map_err(|_| ())?;
        if batch.is_empty() {
            break;
        }
        let batch_len = batch.len();
        scanned += batch_len;
        let mut last_seq = after;
        for item in batch {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let seq = json_i64(obj.get("sequence"));
            if seq <= last_seq {
                return Err(());
            }
            last_seq = seq;
            let (event_type, ev_payload, ts_ms) =
                if let Some(inner) = obj.get("event").and_then(Value::as_object) {
                    let et = inner
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let ts = obj
                        .get("created_at_ms")
                        .map(|v| json_i64(Some(v)))
                        .unwrap_or_else(|| json_i64(inner.get("ts")));
                    (et, inner.clone(), ts)
                } else {
                    let et = obj
                        .get("event_type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let pl = obj
                        .get("payload")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let ts = json_i64(obj.get("created_at_ms"));
                    (et, pl, ts)
                };
            rows_out.push(StructuralEventRow {
                event_type,
                payload: ev_payload,
                ts_ms,
            });
        }
        after = last_seq;
        if batch_len < page_limit {
            break;
        }

        if rows_out.len() >= 10_000 || scanned >= 100_000 {
            return Ok(None);
        }
    }
    Ok(Some(rows_out))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_task_request_payload(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    raw_task_id: &str,
    round_num: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let task_id = inspector_task_path(raw_task_id);
    let kind = query_param(query, "kind").unwrap_or_else(|| "request".to_owned());
    let turn = inspector_turn_query(&query_param(query, "turn").unwrap_or_default());
    if let Some(attempt) = tofu_contracts::conversation_task_read::attempt_id(&task_id)
        .filter(|attempt| !attempt.contains("#agent:"))
    {
        let round = round_num
            .parse::<u64>()
            .ok()
            .filter(|round| *round > 0 && round.to_string() == round_num);
        if let Some(round) = round.filter(|_| kind == "request" && turn.is_empty()) {
            match round_receipt::read(routes, owner, &task_id, attempt, round).await {
                Ok(Some(evidence)) => {
                    return Some(v4_conditional_read_response(
                        method, headers, &evidence, request_id,
                    ));
                }
                Ok(None) => {}
                Err(_) => {
                    return Some(crate::routes::v4_service_unavailable(
                        method,
                        "Round evidence temporarily unavailable",
                        path,
                        request_id,
                    ))
                }
            }
        }
        return Some(v4_not_found(
            method,
            "Round snapshot not found",
            path,
            request_id,
        ));
    }
    let parent = task_id
        .split_once("#agent:")
        .map_or(task_id.as_str(), |(parent, _)| parent);
    let record = match owned_task_replay_record(routes, parent, owner, false, false).await {
        Ok(Some((record, _))) => record,
        Ok(None) => return Some(v4_not_found(method, "Task not found", path, request_id)),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let conversation = record
        .get("conv_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if parent != task_id {
        let lookup = Map::from_iter([
            ("task_ids".into(), json!([parent])),
            ("user_id".into(), json!(owner)),
            ("conversation_id".into(), json!(conversation)),
        ]);
        let sources = match routes.query("event.inspector_summary", lookup).await {
            Ok(sources) => sources,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        };
        if !sources["records"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["task_id"].as_str() == Some(task_id.as_str()))
        }) {
            return Some(v4_not_found(method, "Task not found", path, request_id));
        }
    }
    let fold_raw = query_param(query, "fold").unwrap_or_default();
    let fold = matches!(fold_raw.to_ascii_lowercase().as_str(), "1" | "true" | "yes");

    if !matches!(kind.as_str(), "request" | "state") {
        return Some(v4_not_found(
            method,
            "Round snapshot not found",
            path,
            request_id,
        ));
    }

    let events = match read_full_snapshot_events(routes, &task_id, owner, conversation).await {
        Ok(Some(rows)) => rows,
        Ok(None) => {
            return Some(crate::routes::v4_service_unavailable(
                method,
                "Round evidence exceeds the retained read budget",
                path,
                request_id,
            ))
        }
        Err(()) => {
            return Some(crate::routes::v4_service_unavailable(
                method,
                "Round evidence temporarily unavailable",
                path,
                request_id,
            ));
        }
    };

    let mut replay = tofu_tasks::snapshot_replay::SnapshotRebuilder::default();
    let mut prev_tools_by_turn: HashMap<String, Vec<Value>> = HashMap::new();
    let mut rebuilt: Vec<(i64, Map<String, Value>)> = Vec::new();
    let mut wire_projections: Vec<Value> = Vec::new();

    for ev in events {
        if ev.event_type == "tool_wire_projection" {
            let projection = replay.rebuild(&ev.event_type, &ev.payload);
            let p = projection.as_ref().unwrap_or(&ev.payload);
            if round_key_str(p.get("roundNum")) == round_num
                && (turn.is_empty() || p.get("turn").and_then(Value::as_str) == Some(turn.as_str()))
            {
                wire_projections.push(Value::Object(wire_projection_payload(p)));
            }
            continue;
        }
        let Some(mut p) = replay.rebuild(&ev.event_type, &ev.payload) else {
            continue;
        };
        let t_key = p
            .get("turn")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if p.get("degraded") == Some(&Value::Bool(true)) {
            p.remove("messages");
            p.remove("tools");
            prev_tools_by_turn.remove(&t_key);
        } else if let Some(tools) = p.get("tools").and_then(Value::as_array) {
            prev_tools_by_turn.insert(t_key, tools.clone());
        } else if let Some(tools) = prev_tools_by_turn.get(&t_key) {
            p.insert("tools".into(), Value::Array(tools.clone()));
        }
        rebuilt.push((ev.ts_ms, p));
    }

    let find_latest = |target_round: &str| -> Option<(i64, &Map<String, Value>)> {
        let mut best = None;
        for (ts_ms, p) in &rebuilt {
            if snapshot_kind(p) != kind {
                continue;
            }
            if round_key_str(p.get("roundNum")) != target_round {
                continue;
            }
            if !turn.is_empty() && p.get("turn").and_then(Value::as_str).unwrap_or("") != turn {
                continue;
            }
            best = Some((*ts_ms, p));
        }
        best
    };

    let Some((ts_ms, best)) = find_latest(round_num) else {
        return Some(v4_not_found(
            method,
            "Round snapshot not found",
            path,
            request_id,
        ));
    };

    let msgs = best
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Map::new();
    out.insert("taskId".to_owned(), Value::String(task_id.clone()));
    out.insert(
        "roundNum".to_owned(),
        best.get("roundNum").cloned().unwrap_or(Value::Null),
    );
    out.insert("kind".to_owned(), Value::String(kind.clone()));
    out.insert("ts".to_owned(), Value::from(ts_ms));
    out.insert(
        "model".to_owned(),
        Value::String(
            best.get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert(
        "turn".to_owned(),
        Value::String(
            best.get("turn")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert(
        "params".to_owned(),
        best.get("params")
            .and_then(Value::as_object)
            .cloned()
            .map(Value::Object)
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    out.insert(
        "label".to_owned(),
        Value::String(
            best.get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert("messages".to_owned(), Value::Array(msgs.clone()));
    out.insert(
        "tools".to_owned(),
        best.get("tools")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "contextManifest".to_owned(),
        best.get("contextManifest")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    if let Some(lineage) = best
        .get("contextLineage")
        .filter(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()))
    {
        out.insert("contextLineage".to_owned(), lineage.clone());
    }

    if fold && !msgs.is_empty() {
        if let Ok(rn_int) = round_num.parse::<i64>() {
            let prev_num = rn_int - 1;
            if prev_num >= 1 {
                if let Some((_, prev_p)) = find_latest(&prev_num.to_string()) {
                    if let Some(prev_msgs) = prev_p.get("messages").and_then(Value::as_array) {
                        if !prev_msgs.is_empty() {
                            let k = shared_prefix_len(prev_msgs, &msgs);
                            if k > 0 {
                                out.insert("foldPrefix".to_owned(), Value::from(k));
                                out.insert(
                                    "diffBase".to_owned(),
                                    Value::String(format!("R{prev_num}")),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    if wire_projections.len() == 1 {
        out.insert("wireProjection".to_owned(), wire_projections.remove(0));
        out.insert(
            "wireProjectionStatus".to_owned(),
            Value::String("unique_round".to_owned()),
        );
    } else if !wire_projections.is_empty() {
        out.insert("wireProjections".to_owned(), Value::Array(wire_projections));
        out.insert(
            "wireProjectionStatus".to_owned(),
            Value::String("ambiguous".to_owned()),
        );
    } else {
        out.insert(
            "wireProjectionStatus".to_owned(),
            Value::String("missing".to_owned()),
        );
    }

    if best.get("degraded").and_then(Value::as_bool) == Some(true) {
        out.insert("degraded".to_owned(), Value::Bool(true));
        out.insert(
            "degradedReason".to_owned(),
            Value::String(
                best.get("degradedReason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
        );
    }

    if kind == "request" {
        let mut archives_vec = Vec::new();
        if let Ok(rn_int) = round_num.parse::<i64>() {
            let mut ap = Map::new();
            ap.insert("user_id".to_owned(), Value::from(owner));
            ap.insert("task_id".to_owned(), Value::String(task_id));
            ap.insert("round_num".to_owned(), Value::from(rn_int));
            ap.insert("limit".to_owned(), Value::from(32));
            if let Ok(Value::Object(obj)) = routes.query("raw_archive.list", ap).await {
                if let Some(arr) = obj.get("archives").and_then(Value::as_array) {
                    archives_vec = arr.clone();
                }
            }
        }
        out.insert("rawArchives".to_owned(), Value::Array(archives_vec));
    }

    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(out),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_task_raw_archive(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    raw_task_id: &str,
    archive_id: &str,
    part: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let task_id = inspector_task_path(raw_task_id);
    if !request_inspector_task_accessible(routes, &task_id, owner).await {
        if has_active_worker_for_task(routes, owner, &task_id).await {
            return Some(v4_native_runtime_unavailable(
                method,
                "Live task archive is unavailable without an attached execution host.",
                path,
                request_id,
            ));
        }
        return Some(v4_not_found(method, "Task not found", path, request_id));
    }
    if !matches!(part, "request" | "response") {
        return Some(v4_bad_request(
            method,
            "part must be request or response",
            path,
            request_id,
        ));
    }
    let offset: i64 = match query_param(query, "offset") {
        None => 0,
        Some(s) if s.is_empty() => 0,
        Some(s) => match s.trim().parse::<i64>() {
            Ok(v) => v.max(0),
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "offset and limit must be integers",
                    path,
                    request_id,
                ))
            }
        },
    };
    let limit: i64 = match query_param(query, "limit") {
        None => 256 * 1024,
        Some(s) if s.is_empty() => 256 * 1024,
        Some(s) => match s.trim().parse::<i64>() {
            Ok(v) => v.clamp(1, 1024 * 1024),
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "offset and limit must be integers",
                    path,
                    request_id,
                ))
            }
        },
    };

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("task_id".to_owned(), Value::String(task_id));
    payload.insert(
        "archive_id".to_owned(),
        Value::String(archive_id.to_owned()),
    );
    payload.insert("part".to_owned(), Value::String(part.to_owned()));
    payload.insert("offset".to_owned(), Value::from(offset));
    payload.insert("limit".to_owned(), Value::from(limit));
    let raw = match routes.query("raw_archive.read", payload).await {
        Ok(val) => val,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let data = if let Some(mut obj) = raw.as_object().cloned() {
        obj.insert("archiveId".to_owned(), Value::String(archive_id.to_owned()));
        obj.insert("state".to_owned(), Value::String("retained".to_owned()));
        Value::Object(obj)
    } else {
        json!({
            "archive": Value::Null,
            "archiveId": archive_id,
            "part": part,
            "state": "expired",
            "offset": offset,
            "nextOffset": offset,
            "hasMore": false,
            "availableBytes": 0,
            "dataBase64": "",
        })
    };
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}
