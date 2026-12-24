//! Structural event folding and request inspector timeline projection.

use super::*;

fn is_flow_event_type(event_type: &str) -> bool {
    FLOW_EVENT_PREFIXES
        .iter()
        .any(|prefix| event_type.starts_with(prefix))
}

pub(super) fn snapshot_kind(payload: &Map<String, Value>) -> &'static str {
    if let Some(kind) = payload.get("kind").and_then(Value::as_str) {
        if kind == "request" {
            return "request";
        }
        if kind == "state" {
            return "state";
        }
    }
    if let Some(rn) = payload.get("roundNum").and_then(Value::as_str) {
        if rn == "final" || rn == "fallback" {
            return "state";
        }
    }
    let label = payload.get("label").and_then(Value::as_str).unwrap_or("");
    if LEGACY_STATE_LABEL_MARKERS.iter().any(|m| label.contains(m)) {
        return "state";
    }
    "request"
}

fn snapshot_message_count(payload: &Map<String, Value>) -> i64 {
    if let Some(n) = payload.get("messageCount").and_then(Value::as_i64) {
        return n;
    }
    payload
        .get("messages")
        .and_then(Value::as_array)
        .map(|a| a.len() as i64)
        .unwrap_or(0)
}

fn snapshot_tools_count(payload: &Map<String, Value>) -> i64 {
    if let Some(n) = payload.get("toolsCount").and_then(Value::as_i64) {
        return n;
    }
    payload
        .get("tools")
        .and_then(Value::as_array)
        .map(|a| a.len() as i64)
        .unwrap_or(0)
}

pub(super) fn shared_prefix_len(a: &[Value], b: &[Value]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn snapshot_tail<'a>(
    payload: &'a Map<String, Value>,
    full_prev: &mut HashMap<String, Vec<Value>>,
) -> Vec<&'a Map<String, Value>> {
    if payload.contains_key(DELTA_MARKER) {
        return payload
            .get("newMessages")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_object).collect())
            .unwrap_or_default();
    }
    let Some(messages) = payload.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let turn = payload
        .get("turn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let k = full_prev
        .get(&turn)
        .map(|prev| shared_prefix_len(prev, messages))
        .unwrap_or(0);
    full_prev.insert(turn, messages.clone());
    messages[k..].iter().filter_map(Value::as_object).collect()
}

fn tool_call_names(messages: &[&Map<String, Value>]) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |name: Option<&str>| {
        if let Some(n) = name.filter(|s| !s.is_empty()) {
            if seen.insert(n.to_owned()) {
                names.push(n.to_owned());
            }
        }
    };
    for msg in messages {
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                if let Some(c_obj) = call.as_object() {
                    let name = c_obj
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .or_else(|| c_obj.get("name").and_then(Value::as_str));
                    add(name);
                }
            }
        }
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for block in blocks {
                if let Some(b_obj) = block.as_object() {
                    if b_obj.get("type").and_then(Value::as_str) == Some("tool_use") {
                        add(b_obj.get("name").and_then(Value::as_str));
                    }
                }
            }
        }
    }
    names
}

fn called_in_round(payload: &Map<String, Value>, kind: &str) -> Option<i64> {
    let rn = match payload.get("roundNum")? {
        Value::Bool(_) => return None,
        Value::Number(n) => n.as_i64()?,
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<i64>().ok()?
        }
        _ => return None,
    };
    if kind == "state" && !payload.contains_key("kind") {
        Some(rn)
    } else {
        Some(rn - 1)
    }
}

fn normalize_cache_usage(u: &Map<String, Value>) -> (i64, i64) {
    let read_keys = [
        "cache_read_tokens",
        "cache_read_input_tokens",
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
    ];
    let write_keys = ["cache_write_tokens", "cache_creation_input_tokens"];
    let mut cache_read = 0i64;
    for k in read_keys {
        let v = json_i64(u.get(k));
        if v != 0 {
            cache_read = v;
            break;
        }
    }
    if cache_read == 0 {
        if let Some(nested) = u.get("prompt_tokens_details").and_then(Value::as_object) {
            cache_read = json_i64(nested.get("cached_tokens"));
        }
    }
    let mut cache_write = 0i64;
    for k in write_keys {
        let v = json_i64(u.get(k));
        if v != 0 {
            cache_write = v;
            break;
        }
    }
    (cache_read, cache_write)
}

pub(super) fn wire_projection_payload(payload: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "backend".to_owned(),
        Value::String(
            payload
                .get("backend")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert(
        "toolNames".to_owned(),
        payload
            .get("toolNames")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "toolCount".to_owned(),
        Value::from(json_i64(payload.get("toolCount"))),
    );
    out.insert(
        "schemaTokens".to_owned(),
        Value::from(json_i64(payload.get("schemaTokens"))),
    );
    out.insert(
        "schemaFingerprint".to_owned(),
        Value::String(
            payload
                .get("schemaFingerprint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    if let Some(lineage) = payload.get("contextLineage").filter(|v| v.is_object()) {
        out.insert("contextLineage".to_owned(), lineage.clone());
    }
    out.insert(
        "schemaBudgetTokens".to_owned(),
        Value::from(json_i64(payload.get("schemaBudgetTokens"))),
    );
    out.insert(
        "budgetDroppedNames".to_owned(),
        payload
            .get("budgetDroppedNames")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "compactedNames".to_owned(),
        payload
            .get("compactedNames")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "executableToolCount".to_owned(),
        Value::from(json_i64(payload.get("executableToolCount"))),
    );
    for key in ["toolNameBytes", "toolNameBudgetBytes"] {
        if let Some(n) = payload.get(key).and_then(Value::as_i64) {
            out.insert(key.to_owned(), Value::from(n));
        }
    }
    if let Some(span) = payload
        .get("parentSpanId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert(
            "requestSpanId".to_owned(),
            Value::String(span.chars().take(160).collect()),
        );
    }
    if let Some(seq) = payload.get("dispatchSeq").and_then(Value::as_i64) {
        out.insert("dispatchSeq".to_owned(), Value::from(seq));
    }
    out
}

pub(super) fn round_key_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_owned(),
        Some(other) => other.to_string(),
    }
}

pub(super) struct StructuralEventRow {
    pub(super) event_type: String,
    pub(super) payload: Map<String, Value>,
    pub(super) ts_ms: i64,
}

async fn read_structural_events(
    routes: &NativeRoutes,
    task_id: &str,
) -> (Vec<StructuralEventRow>, Option<Value>, bool) {
    let mut structural: Vec<StructuralEventRow> = Vec::new();
    let mut after = -1i64;
    let mut scanned = 0usize;
    let mut page_limit = 1000i64;
    let mut read_bound: Option<Value> = None;

    loop {
        let mut payload = Map::new();
        payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
        payload.insert("after_sequence".to_owned(), Value::from(after));
        payload.insert("limit".to_owned(), Value::from(page_limit));
        payload.insert("types".to_owned(), json!(STRUCTURAL_EVENT_TYPES));
        payload.insert("type_prefixes".to_owned(), json!(FLOW_EVENT_PREFIXES));
        payload.insert(
            "payload_projection".to_owned(),
            Value::String(REQUEST_INSPECTOR_PROJECTION.to_owned()),
        );

        let rows = match routes.query("event.list", payload).await {
            Ok(Value::Array(items)) => items,
            Ok(_) => Vec::new(),
            Err(error) => {
                if error.is_resource_bound_refusal() && page_limit > 1 {
                    page_limit = (page_limit / 2).max(1);
                    continue;
                }
                return (Vec::new(), None, false);
            }
        };
        if rows.is_empty() {
            break;
        }
        scanned += rows.len();
        for row in &rows {
            let seq = json_i64(row.get("sequence"));
            if seq <= after {
                return (Vec::new(), None, false);
            }
            after = seq;
            let ev_obj = row
                .get("event")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let ev_type = ev_obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if !STRUCTURAL_EVENT_TYPES.contains(&ev_type.as_str()) && !is_flow_event_type(&ev_type)
            {
                continue;
            }
            structural.push(StructuralEventRow {
                event_type: ev_type,
                payload: ev_obj,
                ts_ms: json_i64(row.get("created_at_ms")),
            });
        }
        if (rows.len() as i64) < page_limit {
            break;
        }
        if structural.len() >= 10_000 || scanned >= 200_000 {
            let mut more_payload = Map::new();
            more_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
            more_payload.insert("after_sequence".to_owned(), Value::from(after));
            more_payload.insert("limit".to_owned(), Value::from(1));
            more_payload.insert("types".to_owned(), json!(STRUCTURAL_EVENT_TYPES));
            more_payload.insert("type_prefixes".to_owned(), json!(FLOW_EVENT_PREFIXES));
            more_payload.insert(
                "payload_projection".to_owned(),
                Value::String(REQUEST_INSPECTOR_PROJECTION.to_owned()),
            );
            match routes.query("event.list", more_payload).await {
                Ok(Value::Array(more)) if !more.is_empty() => {
                    let next_seq = json_i64(more[0].get("sequence"));
                    if next_seq <= after {
                        return (Vec::new(), None, false);
                    }
                    read_bound = Some(json!({
                        "reason": if structural.len() >= 10_000 { "event-limit" } else { "scan-limit" },
                        "afterSequence": after,
                        "structuralCount": structural.len(),
                        "scannedCount": scanned,
                        "taskId": task_id,
                    }));
                }
                Ok(_) => {}
                Err(_) => return (Vec::new(), None, false),
            }
            break;
        }
    }

    (structural, read_bound, true)
}

fn fold_event_rows(events: &[StructuralEventRow]) -> (Vec<Map<String, Value>>, bool) {
    let mut requests: Vec<Map<String, Value>> = Vec::new();
    let mut attempts: HashMap<(String, String), Vec<Map<String, Value>>> = HashMap::new();
    let mut wire_projections: HashMap<(String, String), Vec<Map<String, Value>>> = HashMap::new();
    let mut tool_names: HashMap<(String, i64), Vec<String>> = HashMap::new();
    let mut full_prev: HashMap<String, Vec<Value>> = HashMap::new();
    let mut flow_seen = false;

    for e in events {
        let p = &e.payload;
        match e.event_type.as_str() {
            "messages_snapshot" => {
                let kind = snapshot_kind(p);
                let tail = snapshot_tail(p, &mut full_prev);
                let tail_names = tool_call_names(&tail);
                if let Some(called) = called_in_round(p, kind) {
                    if !tail_names.is_empty() && called >= 1 {
                        let turn = p
                            .get("turn")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let bucket = tool_names.entry((turn, called)).or_default();
                        for name in tail_names {
                            if !bucket.contains(&name) {
                                bucket.push(name);
                            }
                        }
                    }
                }
                if kind == "state" {
                    continue;
                }
                let mut row = Map::new();
                row.insert(
                    "roundNum".to_owned(),
                    p.get("roundNum").cloned().unwrap_or(Value::Null),
                );
                row.insert("ts".to_owned(), Value::from(e.ts_ms));
                row.insert(
                    "model".to_owned(),
                    Value::String(
                        p.get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                row.insert(
                    "turn".to_owned(),
                    Value::String(
                        p.get("turn")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                row.insert(
                    "params".to_owned(),
                    p.get("params")
                        .and_then(Value::as_object)
                        .cloned()
                        .map(Value::Object)
                        .unwrap_or_else(|| Value::Object(Map::new())),
                );
                row.insert(
                    "messageCount".to_owned(),
                    Value::from(snapshot_message_count(p)),
                );
                row.insert(
                    "toolsCount".to_owned(),
                    Value::from(snapshot_tools_count(p)),
                );
                row.insert(
                    "label".to_owned(),
                    Value::String(
                        p.get("label")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                row.insert("legacy".to_owned(), Value::Bool(!p.contains_key("kind")));
                if let Some(aid) = p
                    .get("agentId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    row.insert("agentId".to_owned(), Value::String(aid.to_owned()));
                    row.insert(
                        "agentRole".to_owned(),
                        Value::String(
                            p.get("agentRole")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        ),
                    );
                }
                if p.get("degraded").and_then(Value::as_bool).unwrap_or(false) {
                    row.insert("degraded".to_owned(), Value::Bool(true));
                    row.insert(
                        "degradedReason".to_owned(),
                        Value::String(
                            p.get("degradedReason")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        ),
                    );
                }
                requests.push(row);
            }
            "round_usage" => {
                let u_empty = Map::new();
                let u = p
                    .get("usage")
                    .and_then(Value::as_object)
                    .unwrap_or(&u_empty);
                let (cache_read, cache_write) = normalize_cache_usage(u);
                let turn = p
                    .get("turn")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let rn = round_key_str(p.get("roundNum"));
                let mut att = Map::new();
                att.insert(
                    "tag".to_owned(),
                    Value::String(
                        p.get("tag")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                att.insert(
                    "model".to_owned(),
                    Value::String(
                        p.get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                att.insert(
                    "tokensIn".to_owned(),
                    Value::from(json_i64(p.get("tokensIn"))),
                );
                att.insert(
                    "tokensOut".to_owned(),
                    Value::from(json_i64(p.get("tokensOut"))),
                );
                att.insert(
                    "traceId".to_owned(),
                    Value::String(
                        u.get("trace_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                att.insert(
                    "requestSpanId".to_owned(),
                    Value::String(
                        u.get("request_span_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .chars()
                            .take(160)
                            .collect(),
                    ),
                );
                att.insert(
                    "dispatchSeq".to_owned(),
                    u.get("request_dispatch_seq")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                att.insert(
                    "streamElapsedMs".to_owned(),
                    Value::from(json_i64(u.get("stream_elapsed_ms"))),
                );
                att.insert("cacheRead".to_owned(), Value::from(cache_read));
                att.insert("cacheWrite".to_owned(), Value::from(cache_write));
                att.insert("ts".to_owned(), Value::from(e.ts_ms));
                attempts.entry((turn, rn)).or_default().push(att);
            }
            "tool_wire_projection" => {
                let turn = p
                    .get("turn")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let rn = round_key_str(p.get("roundNum"));
                wire_projections
                    .entry((turn, rn))
                    .or_default()
                    .push(wire_projection_payload(p));
            }
            other if is_flow_event_type(other) => {
                flow_seen = true;
            }
            _ => {}
        }
    }

    for row in &mut requests {
        let turn = row
            .get("turn")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let rn_key = round_key_str(row.get("roundNum"));
        let mut row_attempts = attempts
            .get(&(turn.clone(), rn_key.clone()))
            .cloned()
            .unwrap_or_default();
        let projections = wire_projections
            .get(&(turn.clone(), rn_key))
            .cloned()
            .unwrap_or_default();

        // Join attempt wire projections.
        let attempts_len = row_attempts.len();
        for att in &mut row_attempts {
            let span = att
                .get("requestSpanId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let dispatch = att.get("dispatchSeq").and_then(Value::as_i64);
            let candidates: Vec<&Map<String, Value>> = if !span.is_empty() {
                projections
                    .iter()
                    .filter(|proj| {
                        proj.get("requestSpanId").and_then(Value::as_str) == Some(span.as_str())
                            && (dispatch.is_none()
                                || proj.get("dispatchSeq").and_then(Value::as_i64) == dispatch)
                    })
                    .collect()
            } else if attempts_len == 1 {
                projections.iter().collect()
            } else {
                Vec::new()
            };
            if candidates.len() == 1 {
                att.insert(
                    "wireProjection".to_owned(),
                    Value::Object(candidates[0].clone()),
                );
                att.insert(
                    "wireProjectionStatus".to_owned(),
                    Value::String(
                        if !span.is_empty() {
                            "request_identity"
                        } else {
                            "unique_round"
                        }
                        .to_owned(),
                    ),
                );
            } else {
                let status = if candidates.len() > 1 || (span.is_empty() && !projections.is_empty())
                {
                    "ambiguous"
                } else {
                    "missing"
                };
                att.insert(
                    "wireProjectionStatus".to_owned(),
                    Value::String(status.to_owned()),
                );
            }
        }
        row.insert(
            "attempts".to_owned(),
            Value::Array(row_attempts.into_iter().map(Value::Object).collect()),
        );

        let rn_int = match row.get("roundNum") {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                s.parse::<i64>().ok()
            }
            _ => None,
        };
        let names = rn_int
            .and_then(|n| tool_names.get(&(turn, n)))
            .cloned()
            .unwrap_or_default();
        row.insert(
            "toolNames".to_owned(),
            Value::Array(names.into_iter().map(Value::String).collect()),
        );

        let wp_status = if projections.len() == 1 {
            "unique_round"
        } else if !projections.is_empty() {
            "ambiguous"
        } else {
            "missing"
        };
        row.insert(
            "wireProjectionStatus".to_owned(),
            Value::String(wp_status.to_owned()),
        );
        if projections.len() == 1 {
            let wire = &projections[0];
            row.insert(
                "wireToolsCount".to_owned(),
                Value::from(json_i64(wire.get("toolCount"))),
            );
            row.insert(
                "wireSchemaTokens".to_owned(),
                Value::from(json_i64(wire.get("schemaTokens"))),
            );
            row.insert(
                "wireSchemaFingerprint".to_owned(),
                Value::String(
                    wire.get("schemaFingerprint")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                ),
            );
            row.insert(
                "wireBackend".to_owned(),
                Value::String(
                    wire.get("backend")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                ),
            );
            row.insert(
                "schemaBudgetTokens".to_owned(),
                Value::from(json_i64(wire.get("schemaBudgetTokens"))),
            );
            let dropped_len = wire
                .get("budgetDroppedNames")
                .and_then(Value::as_array)
                .map(|a| a.len() as i64)
                .unwrap_or(0);
            row.insert("budgetDroppedCount".to_owned(), Value::from(dropped_len));
        }
    }

    (requests, flow_seen)
}

pub(super) async fn inspector_child_belongs_to_parent(
    routes: &NativeRoutes,
    child_task_id: &str,
    parent_task_id: &str,
) -> bool {
    let Some((parent, agent_id)) = child_task_id.split_once("#agent:") else {
        return false;
    };
    if parent != parent_task_id || agent_id.is_empty() {
        return false;
    }
    let mut payload = Map::new();
    payload.insert(
        "task_ids".to_owned(),
        Value::Array(vec![Value::String(parent_task_id.to_owned())]),
    );
    let Ok(summary) = routes.query("event.inspector_summary", payload).await else {
        return false;
    };
    let Some(records) = summary
        .as_object()
        .and_then(|o| o.get("records"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    for rec in records {
        if rec.get("task_id").and_then(Value::as_str) != Some(child_task_id) {
            continue;
        }
        let snaps = json_i64(rec.get("request_count"))
            + json_i64(rec.get("state_count"))
            + json_i64(rec.get("legacy_count"));
        return snaps > 0;
    }
    false
}

async fn child_snapshot_sources(routes: &NativeRoutes, task_id: &str) -> (Vec<String>, bool, bool) {
    if task_id.is_empty() || task_id.contains("#agent:") {
        return (Vec::new(), true, false);
    }
    let mut payload = Map::new();
    payload.insert(
        "task_ids".to_owned(),
        Value::Array(vec![Value::String(task_id.to_owned())]),
    );
    let Ok(summary) = routes.query("event.inspector_summary", payload).await else {
        return (Vec::new(), false, false);
    };
    let prefix = format!("{task_id}#agent:");
    let mut children = Vec::new();
    if let Some(records) = summary
        .as_object()
        .and_then(|o| o.get("records"))
        .and_then(Value::as_array)
    {
        for rec in records {
            let child_id = rec.get("task_id").and_then(Value::as_str).unwrap_or("");
            if !child_id.starts_with(&prefix) {
                continue;
            }
            let snaps = json_i64(rec.get("request_count"))
                + json_i64(rec.get("state_count"))
                + json_i64(rec.get("legacy_count"));
            if snaps > 0 {
                children.push(child_id.to_owned());
            }
        }
    }
    children.sort();
    let limit_reached = children.len() > FOLD_CHILD_MERGE_MAX;
    children.truncate(FOLD_CHILD_MERGE_MAX);
    (children, true, limit_reached)
}

pub(super) async fn handle_task_requests(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };

    if let Some(attempt_id) = tofu_contracts::conversation_task_read::attempt_id(task_id)
        .filter(|attempt| !attempt.contains("#agent:"))
    {
        return match round_receipt::list(routes, owner, task_id, attempt_id).await {
            Ok(Some(evidence)) => {
                v4_conditional_read_response(method, headers, &evidence, request_id)
            }
            Ok(None) => v4_not_found(method, "Task not found", path, request_id),
            Err(_) => crate::routes::v4_service_unavailable(
                method,
                "Round evidence temporarily unavailable",
                path,
                request_id,
            ),
        };
    }
    let accessible = if let Some((parent, _)) = task_id.split_once("#agent:") {
        persisted_task_accessible(routes, parent, owner).await
            && inspector_child_belongs_to_parent(routes, task_id, parent).await
    } else {
        persisted_task_accessible(routes, task_id, owner).await
    };
    if !accessible {
        return v4_not_found(method, "Task not found", path, request_id);
    }

    let (events, parent_bound, mut read_ok) = read_structural_events(routes, task_id).await;
    let mut read_bounds: Vec<Value> = parent_bound.into_iter().collect();
    let (mut requests, mut flow_seen) = fold_event_rows(&events);
    let mut events_available = !events.is_empty();

    let (child_ids, discovery_ok, child_limit_reached) =
        child_snapshot_sources(routes, task_id).await;
    read_ok = read_ok && discovery_ok;

    for child_id in &child_ids {
        let (child_events, child_bound, child_ok) = read_structural_events(routes, child_id).await;
        if let Some(bound) = child_bound {
            read_bounds.push(bound);
        }
        read_ok = read_ok && child_ok;
        if !child_events.is_empty() {
            events_available = true;
        }
        let (mut child_requests, child_flow) = fold_event_rows(&child_events);
        flow_seen = flow_seen || child_flow;
        for row in &mut child_requests {
            row.insert("sourceTaskId".to_owned(), Value::String(child_id.clone()));
        }
        requests.extend(child_requests);
    }

    if !child_ids.is_empty() {
        requests.sort_by(|a, b| {
            let ta = json_i64(a.get("ts"));
            let tb = json_i64(b.get("ts"));
            let sa = a.get("sourceTaskId").and_then(Value::as_str).unwrap_or("");
            let sb = b.get("sourceTaskId").and_then(Value::as_str).unwrap_or("");
            (ta, sa).cmp(&(tb, sb))
        });
    }

    let has_turn_tags = requests.iter().any(|r| {
        r.get("turn")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    });

    let mut out = Map::new();
    out.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    let request_count = requests.len();
    out.insert(
        "requests".to_owned(),
        Value::Array(requests.into_iter().map(Value::Object).collect()),
    );
    out.insert("eventsAvailable".to_owned(), Value::Bool(events_available));
    out.insert("requestCount".to_owned(), Value::from(request_count));
    if !read_ok {
        out.insert("readError".to_owned(), Value::Bool(true));
    }
    if !read_bounds.is_empty() {
        out.insert("coverage".to_owned(), Value::String("partial".to_owned()));
        if let Some(reason) = read_bounds[0].get("reason").cloned() {
            out.insert("coverageReason".to_owned(), reason);
        }
        out.insert("eventReadBounds".to_owned(), Value::Array(read_bounds));
    } else if child_limit_reached {
        out.insert("coverage".to_owned(), Value::String("partial".to_owned()));
        out.insert(
            "coverageReason".to_owned(),
            Value::String("child-limit".to_owned()),
        );
    } else if flow_seen && request_count > 0 && !has_turn_tags {
        out.insert("coverage".to_owned(), Value::String("partial".to_owned()));
        out.insert(
            "coverageReason".to_owned(),
            Value::String("flow-untagged".to_owned()),
        );
    } else {
        out.insert("coverage".to_owned(), Value::String("full".to_owned()));
    }

    v4_conditional_read_response(method, headers, &Value::Object(out), request_id)
}
