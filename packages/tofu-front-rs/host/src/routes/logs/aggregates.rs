//! Log aggregates, differential digest, client log relay, log compression, and 7-pass log-noise cleaning handlers.

use super::*;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

pub(super) async fn handle_aggregates(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let level = query_param(query, "level")
        .map(|s| s.trim().to_ascii_uppercase())
        .unwrap_or_default();
    if !level.is_empty() && !VALID_LEVELS.contains(&level.as_str()) {
        return Some(v4_bad_request(method, "invalid level", path, request_id));
    }
    let sort = query_param(query, "sort")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "count".to_owned());
    if !VALID_SORTS.contains(&sort.as_str()) {
        return Some(v4_bad_request(
            method,
            "invalid sort (count|last_seen|level)",
            path,
            request_id,
        ));
    }
    let limit: i64 = match query_param(query, "limit").filter(|s| !s.is_empty()) {
        None => 100,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) => n.clamp(1, 500),
            Err(_) => {
                return Some(v4_bad_request(method, "invalid limit", path, request_id));
            }
        },
    };
    let q: String = query_param(query, "q")
        .unwrap_or_default()
        .chars()
        .take(100)
        .collect();

    let mut payload = Map::new();
    payload.insert("level".to_owned(), Value::String(level));
    payload.insert("sort".to_owned(), Value::String(sort));
    payload.insert("limit".to_owned(), Value::from(limit));
    payload.insert("q".to_owned(), Value::String(q));

    let data = match routes.query("log_aggregate.query", payload).await {
        Ok(raw) => {
            let rows = raw
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let items: Vec<Value> = rows
                .iter()
                .filter_map(|r| r.as_object().and_then(project_aggregate_row))
                .collect();
            json!({
                "items": items,
                "total_rows": val_i64(raw.get("total_rows")),
                "total_events": val_i64(raw.get("total_events")),
            })
        }
        Err(_) => json!({
            "items": [],
            "total_rows": 0,
            "total_events": 0,
            "unavailable": true,
        }),
    };
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

pub(super) async fn handle_digest(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
    owner_id: i64,
) -> Option<Response<BoxBody>> {
    let window_hours: f64 = match query_param(query, "window_hours").filter(|s| !s.is_empty()) {
        None => 24.0,
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(v) if v.is_finite() => v,
            _ => {
                return Some(v4_bad_request(
                    method,
                    "invalid numeric parameter",
                    path,
                    request_id,
                ));
            }
        },
    };
    let max_items: i64 = match query_param(query, "max_items").filter(|s| !s.is_empty()) {
        None => 20,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "invalid numeric parameter",
                    path,
                    request_id,
                ));
            }
        },
    };
    let escalate_factor: f64 = match query_param(query, "escalate_factor").filter(|s| !s.is_empty())
    {
        None => 3.0,
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(v) if v.is_finite() => v,
            _ => {
                return Some(v4_bad_request(
                    method,
                    "invalid numeric parameter",
                    path,
                    request_id,
                ));
            }
        },
    };
    if !(1.0..=168.0).contains(&window_hours) {
        return Some(v4_bad_request(
            method,
            "invalid window_hours (1..168)",
            path,
            request_id,
        ));
    }
    if !(1..=100).contains(&max_items) {
        return Some(v4_bad_request(
            method,
            "invalid max_items (1..100)",
            path,
            request_id,
        ));
    }
    if !(1.5..=100.0).contains(&escalate_factor) {
        return Some(v4_bad_request(
            method,
            "invalid escalate_factor (1.5..100)",
            path,
            request_id,
        ));
    }

    let mut payload = Map::new();
    payload.insert("level".to_owned(), Value::String(String::new()));
    payload.insert("sort".to_owned(), Value::String("count".to_owned()));
    payload.insert("limit".to_owned(), Value::from(500));
    payload.insert("q".to_owned(), Value::String(String::new()));
    let raw = match routes.query("log_aggregate.query", payload).await {
        Ok(v) => v,
        Err(_) => {
            let data = incident_digest(
                routes,
                owner_id,
                principal.is_some_and(|context| context.has_scope("admin")),
                window_hours,
                max_items as usize,
            )
            .await;
            return Some(v4_conditional_read_response(
                method, headers, &data, request_id,
            ));
        }
    };
    let rows = raw
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total_rows = val_i64(raw.get("total_rows"));
    let total_events_raw = val_i64(raw.get("total_events"));

    let now_ms = now_millis();
    let baseline_path: PathBuf = routes.config_dir().join("log_digest_baseline.json");
    let interval_s = snapshot_interval_sec();
    let rows_for_baseline = rows.clone();
    let (baseline_doc, baseline_refreshed) = crate::spawn_blocking(move || {
        let doc: Value =
            read_regular_nofollow_to_string_bounded(&baseline_path, MAX_FRAME_BODY_BYTES)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .filter(|v: &Value| v.is_object())
                .unwrap_or_else(|| json!({}));
        let last_ts = doc
            .get("_meta")
            .and_then(|m| m.get("ts"))
            .map(|v| val_i64(Some(v)))
            .unwrap_or(0);
        let should_refresh = last_ts == 0 || ((now_ms - last_ts) as f64) >= interval_s * 1000.0;
        let refreshed = if should_refresh {
            let mut top: Vec<&Map<String, Value>> = rows_for_baseline
                .iter()
                .filter_map(Value::as_object)
                .collect();
            top.sort_by_key(|a| std::cmp::Reverse(val_i64(a.get("count"))));
            let mut new_doc = Map::new();
            new_doc.insert("_meta".to_owned(), json!({"ts": now_ms}));
            for row in top.into_iter().take(BASELINE_CAP) {
                if let Some(fp) = row
                    .get("fingerprint")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    new_doc.insert(
                        fp.to_owned(),
                        json!({
                            "count": val_i64(row.get("count")).max(0),
                            "ts": now_ms,
                        }),
                    );
                }
            }
            update_json_file_atomic(
                &baseline_path,
                json!({}),
                false,
                |_| -> Result<(Option<Value>, bool), ()> {
                    Ok((Some(Value::Object(new_doc)), true))
                },
            )
            .unwrap_or(false)
        } else {
            false
        };
        (doc, refreshed)
    })
    .await
    .unwrap_or_else(|_| (json!({}), false));

    let baseline_ts_ms = baseline_doc
        .get("_meta")
        .and_then(|m| m.get("ts"))
        .map(|v| val_i64(Some(v)))
        .unwrap_or(0);
    let window_ms = window_hours * 3_600_000.0;
    let resolve_ms = RESOLVE_HOURS * 3_600_000.0;

    let mut sec_new: Vec<Value> = Vec::new();
    let mut sec_esc: Vec<Value> = Vec::new();
    let mut sec_rec: Vec<Value> = Vec::new();
    let mut sec_res: Vec<Value> = Vec::new();
    let mut sum_events: i64 = 0;

    for row_val in &rows {
        let Some(row) = row_val.as_object() else {
            continue;
        };
        let fp = val_str(row.get("fingerprint"));
        let count = val_i64(row.get("count")).max(0);
        sum_events += count;
        let first_seen = val_i64(row.get("first_seen"));
        let last_seen = val_i64(row.get("last_seen"));
        let age_hours = if first_seen != 0 {
            (((now_ms - first_seen) as f64) / 3_600_000.0).max(MIN_SPAN_HOURS)
        } else {
            MIN_SPAN_HOURS
        };
        let lifetime_rate = (count as f64) / age_hours;

        let mut recent_rate: Option<f64> = None;
        let mut count_delta: Option<i64> = None;
        if baseline_ts_ms != 0 && now_ms > baseline_ts_ms {
            if let Some(prev) = baseline_doc.get(&fp).and_then(Value::as_object) {
                let delta = count - val_i64(prev.get("count"));
                let hours = ((now_ms - baseline_ts_ms) as f64) / 3_600_000.0;
                if delta > 0 && hours > 0.0 {
                    count_delta = Some(delta);
                    recent_rate = Some((delta as f64) / hours);
                }
            }
        }
        let sample = val_str(row.get("sample"));
        let template = val_str(row.get("template"));
        let excerpt: String = sample.chars().take(SAMPLE_EXCERPT).collect();
        let entry = json!({
            "fingerprint": fp,
            "level": val_str(row.get("level")),
            "logger": val_str(row.get("logger")),
            "template": template,
            "count": count,
            "count_since_baseline": count_delta,
            "lifetime_rate_per_hour": round2(lifetime_rate),
            "recent_rate_per_hour": recent_rate.map(round2),
            "first_seen": utc_iso_from_ms(first_seen),
            "last_seen": utc_iso_from_ms(last_seen),
            "rid": sample_rid(&sample),
            "grep_hint": grep_hint(&template),
            "excerpt": excerpt,
        });

        if last_seen != 0 && ((last_seen as f64) < (now_ms as f64) - resolve_ms) {
            sec_res.push(entry);
        } else if first_seen != 0 && ((first_seen as f64) >= (now_ms as f64) - window_ms) {
            sec_new.push(entry);
        } else if let Some(rr) = recent_rate {
            if rr >= ESCALATE_FLOOR_PER_HOUR && rr > escalate_factor * lifetime_rate {
                sec_esc.push(entry);
            } else {
                sec_rec.push(entry);
            }
        } else {
            sec_rec.push(entry);
        }
    }

    sec_new.sort_by_key(|a| std::cmp::Reverse(val_i64(a.get("count"))));
    sec_esc.sort_by(|a, b| {
        let ra = a
            .get("recent_rate_per_hour")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let rb = b
            .get("recent_rate_per_hour")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        rb.total_cmp(&ra)
    });
    sec_rec.sort_by_key(|a| std::cmp::Reverse(val_i64(a.get("count"))));
    sec_res.sort_by(|a, b| {
        let la = a.get("last_seen").and_then(Value::as_str).unwrap_or("");
        let lb = b.get("last_seen").and_then(Value::as_str).unwrap_or("");
        lb.cmp(la)
    });

    let summary = json!({
        "new": sec_new.len(),
        "escalating": sec_esc.len(),
        "recurring": sec_rec.len(),
        "resolved": sec_res.len(),
        "unique_fingerprints": rows.len(),
        "total_events": sum_events,
    });
    let cap = max_items as usize;
    sec_new.truncate(cap);
    sec_esc.truncate(cap);
    sec_rec.truncate(cap);
    sec_res.truncate(cap);

    let baseline_age_s: Value = if baseline_ts_ms != 0 {
        Value::from((((now_ms - baseline_ts_ms) as f64) / 1000.0).round() as i64)
    } else {
        Value::Null
    };

    let data = json!({
        "generated_at": utc_iso_from_ms(now_ms),
        "window_hours": window_hours,
        "summary": summary,
        "baseline_age_s": baseline_age_s,
        "new": sec_new,
        "escalating": sec_esc,
        "recurring_top": sec_rec,
        "resolved": sec_res,
        "total_rows": total_rows,
        "total_events": total_events_raw,
        "baseline_refreshed": baseline_refreshed,
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

pub(super) fn handle_clean(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let parsed = match parse_json_body(body, headers, false, false, Some(&["text"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let text = match parsed.get("text") {
        None | Some(Value::Null) => {
            return Some(v4_bad_request(method, "text is required", path, request_id));
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "text must not be empty",
                    path,
                    request_id,
                ));
            }
            if trimmed.chars().count() > 2_000_000 {
                return Some(v4_bad_request(
                    method,
                    "text too long (max 2000000 chars)",
                    path,
                    request_id,
                ));
            }
            trimmed
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "text must be a string",
                path,
                request_id,
            ));
        }
    };
    match detect_log_noise(text) {
        None => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"no_noise": true}),
            request_id,
        )),
        Some(res) => Some(v4_json_response(method, StatusCode::OK, &res, request_id)),
    }
}

pub(super) fn handle_compress(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let parsed = match parse_json_body(body, headers, false, false, Some(&["text"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let text = parsed
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return Some(v4_bad_request(method, "No text provided", path, request_id));
    }
    let noise = detect_log_noise(text);
    let compressed = noise
        .as_ref()
        .and_then(|value| value.get("cleanedText"))
        .and_then(Value::as_str)
        .unwrap_or(text);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "compressed": compressed,
            "model": "heuristic",
            "originalChars": text.chars().count(),
            "compressedChars": compressed.chars().count(),
            "ops": noise
                .as_ref()
                .and_then(|value| value.get("ops"))
                .cloned()
                .unwrap_or(Value::Array(Vec::new())),
        }),
        request_id,
    ))
}

pub(super) async fn handle_client_relay(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let disabled = std::env::var("TOFU_CLIENT_LOG_RELAY")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(false);
    if disabled {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"relayed": 0, "disabled": true}),
            request_id,
        ));
    }
    let mut parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["entries", "session", "url"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(Value::Array(entries)) = parsed.remove("entries") else {
        return Some(v4_bad_request(
            method,
            "entries must be a list",
            path,
            request_id,
        ));
    };
    if let Some(session_v) = parsed.get("session") {
        if !session_v.is_null() {
            let Some(s) = session_v.as_str() else {
                return Some(v4_bad_request(
                    method,
                    "session must be a string",
                    path,
                    request_id,
                ));
            };
            if s.chars().count() > 64 {
                return Some(v4_bad_request(
                    method,
                    "session too long (max 64 chars)",
                    path,
                    request_id,
                ));
            }
        }
    }
    if let Some(url_v) = parsed.get("url") {
        if !url_v.is_null() && !url_v.is_string() {
            return Some(v4_bad_request(
                method,
                "url must be a string",
                path,
                request_id,
            ));
        }
    }
    if entries.is_empty() {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"relayed": 0, "dropped": 0}),
            request_id,
        ));
    }
    let session = match parsed.remove("session") {
        Some(Value::String(session)) => session,
        _ => String::new(),
    };
    let log_dir = routes.logs_dir();
    let correlation = request_id.to_owned();
    let result = crate::spawn_blocking(move || {
        client_relay::append(&log_dir, &correlation, &session, &entries)
    })
    .await;
    Some(match result {
        Ok(Ok((relayed, dropped))) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"relayed":relayed,"dropped":dropped}),
            request_id,
        ),
        Ok(Err(_)) | Err(_) => super::super::v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "client_log_storage_unavailable",
            "The browser log batch could not be durably stored.",
            path,
            request_id,
        ),
    })
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_path_seg_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')
}

fn match_digits_exact(bytes: &[u8], pos: usize, count: usize) -> Option<usize> {
    if pos + count > bytes.len() {
        return None;
    }
    if bytes[pos..pos + count].iter().all(u8::is_ascii_digit) {
        Some(pos + count)
    } else {
        None
    }
}

fn match_digits_range(bytes: &[u8], pos: usize, min: usize, max: usize) -> Option<usize> {
    let mut i = pos;
    let limit = (pos + max).min(bytes.len());
    while i < limit && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i - pos >= min {
        Some(i)
    } else {
        None
    }
}

fn match_digits_1plus(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut i = pos;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > pos {
        Some(i)
    } else {
        None
    }
}

fn skip_ws(s: &str, pos: usize) -> usize {
    let mut i = pos;
    for ch in s[pos..].chars() {
        if ch.is_whitespace() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    i
}

fn skip_ws_1plus(s: &str, pos: usize) -> Option<usize> {
    let next = skip_ws(s, pos);
    (next > pos).then_some(next)
}

fn match_non_ws_1plus(s: &str, pos: usize) -> Option<usize> {
    let mut i = pos;
    for ch in s[pos..].chars() {
        if ch.is_whitespace() {
            break;
        }
        i += ch.len_utf8();
    }
    (i > pos).then_some(i)
}

fn match_ipv4(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut i = match_digits_range(bytes, pos, 1, 3)?;
    for _ in 0..3 {
        if bytes.get(i) != Some(&b'.') {
            return None;
        }
        i = match_digits_range(bytes, i + 1, 1, 3)?;
    }
    Some(i)
}

fn match_worker_tag(line: &str) -> Option<usize> {
    if !line.starts_with('(') {
        return None;
    }
    let mut i = 1;
    let start_name = i;
    for ch in line[1..].chars() {
        if is_word_char(ch) {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    if i == start_name {
        return None;
    }
    if !line[i..].starts_with(" pid=") {
        return None;
    }
    i += 5;
    let end_digits = match_digits_1plus(line.as_bytes(), i)?;
    if line.as_bytes().get(end_digits) == Some(&b')') {
        Some(end_digits + 1)
    } else {
        None
    }
}

fn match_level_4(s: &str, pos: usize) -> Option<usize> {
    for kw in ["ERROR", "WARNING", "INFO", "DEBUG"] {
        if s[pos..].starts_with(kw) {
            return Some(pos + kw.len());
        }
    }
    None
}

fn match_level_5(s: &str, pos: usize) -> Option<usize> {
    for kw in ["ERROR", "WARNING", "INFO", "DEBUG", "CRITICAL"] {
        if s[pos..].starts_with(kw) {
            return Some(pos + kw.len());
        }
    }
    None
}

/// Match one of the 10 prefix regexes from `packages/tofu-core-utils/src`.
fn match_log_prefix(pattern_idx: usize, line: &str) -> Option<usize> {
    let b = line.as_bytes();
    match pattern_idx {
        // 0: `^\([\w_]+ pid=\d+\)\s+(?:ERROR|WARNING|INFO|DEBUG)\s+\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}\s+\[[^\]]+\]\s*`
        0 => {
            let mut i = match_worker_tag(line)?;
            i = skip_ws_1plus(line, i)?;
            i = match_level_4(line, i)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'[') {
                return None;
            }
            let close = line[i + 1..].find(']')?;
            if close == 0 {
                return None;
            }
            Some(skip_ws(line, i + 1 + close + 1))
        }
        // 1: `^\([\w_]+ pid=\d+\) ?`
        1 => {
            let mut i = match_worker_tag(line)?;
            if b.get(i) == Some(&b' ') {
                i += 1;
            }
            Some(i)
        }
        // 2: `^(?:ERROR|WARNING|INFO|DEBUG)\s+\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}[.,]\d+\s+[\w.]+\s*`
        2 => {
            let mut i = match_level_4(line, 0)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 4)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if !matches!(b.get(i), Some(b'.' | b',')) {
                return None;
            }
            i = match_digits_1plus(b, i + 1)?;
            i = skip_ws_1plus(line, i)?;
            let start_mod = i;
            for ch in line[i..].chars() {
                if is_word_char(ch) || ch == '.' {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            if i == start_mod {
                return None;
            }
            Some(skip_ws(line, i))
        }
        // 3: `^\[\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}[.,]?\d*\]\s*(?:ERROR|WARNING|INFO|DEBUG|CRITICAL)?\s*`
        3 => {
            if b.first() != Some(&b'[') {
                return None;
            }
            let mut i = match_digits_exact(b, 1, 4)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if !matches!(b.get(i), Some(b'T' | b' ')) {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if matches!(b.get(i), Some(b'.' | b',')) {
                i += 1;
            }
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if b.get(i) != Some(&b']') {
                return None;
            }
            i = skip_ws(line, i + 1);
            if let Some(after_lvl) = match_level_5(line, i) {
                i = skip_ws(line, after_lvl);
            }
            Some(i)
        }
        // 4: `^\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}[.,]\d+\s+-\s+[\w.]+\s+-\s+\w+\s+-\s*`
        4 => {
            let mut i = match_digits_exact(b, 0, 4)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if !matches!(b.get(i), Some(b'.' | b',')) {
                return None;
            }
            i = match_digits_1plus(b, i + 1)?;
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = skip_ws_1plus(line, i + 1)?;
            let start_name = i;
            for ch in line[i..].chars() {
                if is_word_char(ch) || ch == '.' {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            if i == start_name {
                return None;
            }
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = skip_ws_1plus(line, i + 1)?;
            let start_lvl = i;
            for ch in line[i..].chars() {
                if is_word_char(ch) {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            if i == start_lvl {
                return None;
            }
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            Some(skip_ws(line, i + 1))
        }
        // 5: `^[IWEF]\d{4}\s+\d{2}:\d{2}:\d{2}\.\d+\s+\S+\]\s*`
        5 => {
            if !matches!(b.first(), Some(b'I' | b'W' | b'E' | b'F')) {
                return None;
            }
            let mut i = match_digits_exact(b, 1, 4)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'.') {
                return None;
            }
            i = match_digits_1plus(b, i + 1)?;
            i = skip_ws_1plus(line, i)?;
            let end_tok = match_non_ws_1plus(line, i)?;
            let tok = &line[i..end_tok];
            let rbr = tok.rfind(']')?;
            if rbr == 0 {
                return None;
            }
            Some(skip_ws(line, i + rbr + 1))
        }
        // 6: `^\[Task\s+[0-9a-f]+\]\s*`
        6 => {
            if !line.starts_with("[Task") {
                return None;
            }
            let mut i = skip_ws_1plus(line, 5)?;
            let start_hex = i;
            while i < b.len() && matches!(b[i], b'0'..=b'9' | b'a'..=b'f') {
                i += 1;
            }
            if i == start_hex || b.get(i) != Some(&b']') {
                return None;
            }
            Some(skip_ws(line, i + 1))
        }
        // 7: `^\d{1,3}(?:\.\d{1,3}){3}\s+-\s+\S+\s+\[.*?\]\s*`
        7 => {
            let mut i = match_ipv4(b, 0)?;
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = skip_ws_1plus(line, i + 1)?;
            i = match_non_ws_1plus(line, i)?;
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'[') {
                return None;
            }
            let close = line[i + 1..].find(']')?;
            Some(skip_ws(line, i + 1 + close + 1))
        }
        // 8: `^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?\s+`
        8 => {
            let mut i = match_digits_exact(b, 0, 4)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'T') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) == Some(&b'.') {
                i = match_digits_1plus(b, i + 1)?;
            }
            if b.get(i) == Some(&b'Z') {
                i += 1;
            }
            skip_ws_1plus(line, i)
        }
        // 9: `^[A-Z][a-z]{2}\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}\s+\S+\s+\S+(?:\[\d+\])?:\s*`
        9 => {
            if b.len() < 3
                || !b[0].is_ascii_uppercase()
                || !b[1].is_ascii_lowercase()
                || !b[2].is_ascii_lowercase()
            {
                return None;
            }
            let mut i = skip_ws_1plus(line, 3)?;
            i = match_digits_range(b, i, 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_non_ws_1plus(line, i)?;
            i = skip_ws_1plus(line, i)?;
            let end_prog = match_non_ws_1plus(line, i)?;
            let tok = &line[i..end_prog];
            let colon = tok.rfind(':')?;
            if colon == 0 {
                return None;
            }
            Some(skip_ws(line, i + colon + 1))
        }
        _ => None,
    }
}

const LOG_PREFIX_LABELS: [&str; 10] = [
    "Worker日志前缀",
    "Worker前缀",
    "Python日志前缀",
    "时间戳前缀",
    "日志前缀",
    "Go日志前缀",
    "Task ID前缀",
    "HTTP日志前缀",
    "ISO时间戳前缀",
    "syslog前缀",
];

fn is_http_2xx_noise_line(line: &str) -> bool {
    let Some(mut i) = match_log_prefix(7, line) else {
        return false;
    };
    let b = line.as_bytes();
    if b.get(i) != Some(&b'"') {
        return false;
    }
    i += 1;
    let m_start = i;
    while i < b.len() && b[i].is_ascii_uppercase() {
        i += 1;
    }
    if i == m_start {
        return false;
    }
    let Some(next) = skip_ws_1plus(line, i) else {
        return false;
    };
    let Some(path_end) = match_non_ws_1plus(line, next) else {
        return false;
    };
    let Some(http_start) = skip_ws_1plus(line, path_end) else {
        return false;
    };
    if !line[http_start..].starts_with("HTTP/") {
        return false;
    }
    i = http_start + 5;
    let v_start = i;
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
        i += 1;
    }
    if i == v_start || b.get(i) != Some(&b'"') {
        return false;
    }
    let Some(st_start) = skip_ws_1plus(line, i + 1) else {
        return false;
    };
    if !matches!(b.get(st_start), Some(b'2' | b'3')) {
        return false;
    }
    let Some(st_end) = match_digits_exact(b, st_start + 1, 2) else {
        return false;
    };
    let Some(sz_start) = skip_ws_1plus(line, st_end) else {
        return false;
    };
    i = sz_start;
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'-') {
        i += 1;
    }
    if i == sz_start {
        return false;
    }
    skip_ws(line, i) == line.len()
}

fn is_pointer_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty() && trimmed.bytes().all(|b| matches!(b, b'^' | b'~'))
}

fn shorten_long_paths(line: &str) -> String {
    let b = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'/' {
            let mut segs: Vec<(usize, usize)> = Vec::new();
            let mut j = i;
            while j < b.len() && b[j] == b'/' {
                let s_start = j + 1;
                let mut s_end = s_start;
                while s_end < b.len() && is_path_seg_char(b[s_end]) {
                    s_end += 1;
                }
                if s_end == s_start {
                    break;
                }
                segs.push((s_start, s_end));
                j = s_end;
            }
            if segs.len() >= 6 {
                let full_len = j - i;
                if full_len >= 50 {
                    let tail_start = segs[segs.len() - 2].0;
                    out.push_str(".../");
                    out.push_str(&line[tail_start..j]);
                    i = j;
                    continue;
                }
            }
        }
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_tqdm_pct(line: &str) -> Option<i64> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let d_start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if b.get(i) == Some(&b'%') && b.get(i + 1) == Some(&b'|') {
                if let Some(bar_rel) = line[i + 2..].find('|') {
                    let mut p = skip_ws(line, i + 2 + bar_rel + 1);
                    let n1 = p;
                    while p < b.len() && (b[p].is_ascii_digit() || b[p] == b'.') {
                        p += 1;
                    }
                    if p > n1 {
                        if matches!(b.get(p), Some(b'k' | b'K' | b'M' | b'G' | b'T')) {
                            p += 1;
                        }
                        p = skip_ws(line, p);
                        if b.get(p) == Some(&b'/') {
                            p = skip_ws(line, p + 1);
                            let n2 = p;
                            while p < b.len() && (b[p].is_ascii_digit() || b[p] == b'.') {
                                p += 1;
                            }
                            if p > n2 {
                                return line[d_start..i].parse::<i64>().ok();
                            }
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn is_tqdm_line(line: &str) -> bool {
    let trimmed = line.trim_end();
    (trimmed.ends_with("/s]") || trimmed.ends_with("/it]")) && find_tqdm_pct(line).is_some()
}

fn extract_device_ids(lines: &[&str]) -> Vec<i64> {
    let mut ids = BTreeSet::new();
    for line in lines {
        let lower = line.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        let orig = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let prev_word = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_word {
                if orig[i..].starts_with(b"cuda:") {
                    if let Some(end) = match_digits_1plus(bytes, i + 5) {
                        if let Ok(digits) = std::str::from_utf8(&bytes[i + 5..end]) {
                            if let Ok(n) = digits.parse::<i64>() {
                                ids.insert(n);
                            }
                        }
                    }
                }
                for kw in ["worker", "gpu", "rank", "device"] {
                    if bytes[i..].starts_with(kw.as_bytes()) {
                        let mut p = i + kw.len();
                        if kw == "worker" {
                            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                                p += 1;
                            }
                        } else {
                            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                                p += 1;
                            }
                            if matches!(bytes.get(p), Some(b':' | b'_')) {
                                p += 1;
                            }
                            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                                p += 1;
                            }
                        }
                        if let Some(end) = match_digits_1plus(bytes, p) {
                            if let Ok(digits) = std::str::from_utf8(&bytes[p..end]) {
                                if let Ok(n) = digits.parse::<i64>() {
                                    ids.insert(n);
                                }
                            }
                        }
                    }
                }
            }
            i += 1;
        }
    }
    ids.into_iter().collect()
}

fn describe_numbered_variants(ids: &[i64]) -> String {
    if ids.len() < 2 {
        return String::new();
    }
    let mut ranges = Vec::new();
    let mut start = ids[0];
    let mut end = ids[0];
    for &x in &ids[1..] {
        if x == end + 1 {
            end = x;
        } else {
            ranges.push(if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            });
            start = x;
            end = x;
        }
    }
    ranges.push(if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    });
    format!("×{} numbered variants: {}", ids.len(), ranges.join(", "))
}

fn log_clean_fingerprint(line: &str) -> String {
    // Pass 1: 0x[0-9a-fA-F]+ -> ⊕
    let mut s = String::with_capacity(line.len());
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if i + 2 < b.len() && b[i] == b'0' && b[i + 1] == b'x' && b[i + 2].is_ascii_hexdigit() {
            i += 2;
            while i < b.len() && b[i].is_ascii_hexdigit() {
                i += 1;
            }
            s.push('⊕');
        } else {
            let Some(ch) = line[i..].chars().next() else {
                break;
            };
            s.push(ch);
            i += ch.len_utf8();
        }
    }
    // Pass 2: UUID -> ⊕
    let s1 = {
        let mut out = String::with_capacity(s.len());
        let sb = s.as_bytes();
        let mut idx = 0;
        while idx < sb.len() {
            if idx + 36 <= sb.len()
                && sb[idx + 8] == b'-'
                && sb[idx + 13] == b'-'
                && sb[idx + 18] == b'-'
                && sb[idx + 23] == b'-'
                && sb[idx..idx + 36]
                    .iter()
                    .enumerate()
                    .all(|(k, &c)| matches!(k, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
            {
                out.push('⊕');
                idx += 36;
            } else {
                let Some(ch) = s[idx..].chars().next() else {
                    break;
                };
                out.push(ch);
                idx += ch.len_utf8();
            }
        }
        out
    };
    // Pass 3: IPv4(:port)? -> ⊛
    let s2 = {
        let mut out = String::with_capacity(s1.len());
        let sb = s1.as_bytes();
        let mut idx = 0;
        while idx < sb.len() {
            if sb[idx].is_ascii_digit() {
                if let Some(mut end) = match_ipv4(sb, idx) {
                    if sb.get(end) == Some(&b':') {
                        if let Some(p_end) = match_digits_1plus(sb, end + 1) {
                            end = p_end;
                        }
                    }
                    out.push('⊛');
                    idx = end;
                    continue;
                }
            }
            let Some(ch) = s1[idx..].chars().next() else {
                break;
            };
            out.push(ch);
            idx += ch.len_utf8();
        }
        out
    };
    // Pass 4: \b(?:cuda|gpu|device|worker|rank)\s*[:_]?\s*\d+ -> ⊗
    let s3 = {
        let mut out = String::with_capacity(s2.len());
        let lower = s2.to_ascii_lowercase();
        let lb = lower.as_bytes();
        let mut idx = 0;
        while idx < lb.len() {
            let prev_word = idx > 0 && (lb[idx - 1].is_ascii_alphanumeric() || lb[idx - 1] == b'_');
            let mut matched = None;
            if !prev_word {
                for kw in ["cuda", "gpu", "device", "worker", "rank"] {
                    if lower[idx..].starts_with(kw) {
                        let mut p = idx + kw.len();
                        while p < lb.len() && lb[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if matches!(lb.get(p), Some(b':' | b'_')) {
                            p += 1;
                        }
                        while p < lb.len() && lb[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if let Some(end) = match_digits_1plus(lb, p) {
                            matched = Some(end);
                            break;
                        }
                    }
                }
            }
            if let Some(end) = matched {
                out.push('⊗');
                idx = end;
            } else {
                let Some(ch) = s2[idx..].chars().next() else {
                    break;
                };
                out.push(ch);
                idx += ch.len_utf8();
            }
        }
        out
    };
    // Pass 5: \b\d{6,}\b -> ⊘
    let mut out = String::with_capacity(s3.len());
    let sb = s3.as_bytes();
    let mut idx = 0;
    while idx < sb.len() {
        let prev_word = idx > 0 && (sb[idx - 1].is_ascii_alphanumeric() || sb[idx - 1] == b'_');
        if !prev_word && sb[idx].is_ascii_digit() {
            let mut end = idx;
            while end < sb.len() && sb[end].is_ascii_digit() {
                end += 1;
            }
            let next_word = end < sb.len() && (sb[end].is_ascii_alphanumeric() || sb[end] == b'_');
            if end - idx >= 6 && !next_word {
                out.push('⊘');
                idx = end;
                continue;
            }
        }
        let Some(ch) = s3[idx..].chars().next() else {
            break;
        };
        out.push(ch);
        idx += ch.len_utf8();
    }
    out.trim().to_owned()
}

fn deduplicate_worker_blocks(lines: Vec<String>) -> (Vec<String>, usize, usize) {
    let mut worker_ids: HashSet<String> = HashSet::new();
    for l in &lines {
        if let Some(end) = match_worker_tag(l) {
            worker_ids.insert(l[..end].to_owned());
        }
    }
    if worker_ids.len() < 2 {
        return (lines, 0, worker_ids.len());
    }
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    for l in &lines {
        let wid = match_worker_tag(l).map(|e| l[..e].to_owned());
        if let Some(w) = wid {
            if let Some((_, blines)) = blocks.last_mut().filter(|(last_w, _)| last_w == &w) {
                blines.push(l.clone());
            } else {
                blocks.push((w, vec![l.clone()]));
            }
        } else if let Some((_, blines)) = blocks.last_mut() {
            blines.push(l.clone());
        } else {
            blocks.push(("__none__".to_owned(), vec![l.clone()]));
        }
    }
    let block_content = |blines: &[String]| -> String {
        let mut out = Vec::with_capacity(blines.len());
        for l in blines {
            let mut stripped = l.as_str();
            for p_idx in 0..LOG_PREFIX_LABELS.len() {
                if let Some(end) = match_log_prefix(p_idx, l) {
                    stripped = &l[end..];
                    break;
                }
            }
            out.push(stripped);
        }
        out.join("\n").trim().to_owned()
    };
    let mut content_map: HashMap<String, Vec<String>> = HashMap::new();
    for (w, blines) in &blocks {
        if w == "__none__" {
            continue;
        }
        let c = block_content(blines);
        content_map.entry(c).or_default().push(w.clone());
    }
    let total_deduped: usize = content_map
        .values()
        .map(|ws| ws.len().saturating_sub(1))
        .sum();
    if total_deduped == 0 {
        return (lines, 0, worker_ids.len());
    }
    let mut used: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for (w, blines) in blocks {
        if w == "__none__" {
            result.extend(blines);
            continue;
        }
        let c = block_content(&blines);
        let Some(ws) = content_map.get(&c) else {
            result.extend(blines);
            continue;
        };
        if !used.insert(c) {
            continue;
        }
        let first_worker = &ws[0];
        for l in blines {
            match match_worker_tag(&l) {
                Some(end) if &l[..end] != first_worker => {}
                _ => result.push(l),
            }
        }
    }
    (result, total_deduped, worker_ids.len())
}

fn collapse_progress_bars(lines: Vec<String>) -> (Vec<String>, usize) {
    let mut result = Vec::new();
    let mut collapsed = 0usize;
    let mut i = 0;
    let n = lines.len();
    while i < n {
        if !is_tqdm_line(&lines[i]) {
            result.push(lines[i].clone());
            i += 1;
            continue;
        }
        let mut group: Vec<(usize, i64)> = Vec::new();
        let mut j = i;
        while j < n {
            if is_tqdm_line(&lines[j]) {
                group.push((j, find_tqdm_pct(&lines[j]).unwrap_or(-1)));
                j += 1;
            } else if lines[j].trim().is_empty() && j + 1 < n && is_tqdm_line(&lines[j + 1]) {
                j += 1;
            } else {
                break;
            }
        }
        if group.len() < 4 {
            result.extend(lines[i..j].iter().cloned());
            i = j;
            continue;
        }
        let min_pct = group.iter().map(|g| g.1).min().unwrap_or(0);
        let max_pct = group.iter().map(|g| g.1).max().unwrap_or(0);
        let mid_pct = py_round_half_to_even(((min_pct + max_pct) as f64) / 2.0);
        let closest_to = |target: i64| -> (usize, i64) {
            let mut best = group[0];
            let mut best_dist = (best.1 - target).abs();
            for &g in &group {
                let d = (g.1 - target).abs();
                if d < best_dist || (d == best_dist && g.0 > best.0) {
                    best = g;
                    best_dist = d;
                }
            }
            best
        };
        let p0 = closest_to(min_pct);
        let mid = closest_to(mid_pct);
        let end = closest_to(max_pct);
        let mut picks = vec![p0];
        if mid.0 != p0.0 && mid.0 != end.0 {
            picks.push(mid);
        }
        if end.0 != p0.0 {
            picks.push(end);
        }
        picks.sort_by_key(|p| p.0);
        let group_refs: Vec<&str> = group.iter().map(|g| lines[g.0].as_str()).collect();
        let dev_ids = extract_device_ids(&group_refs);
        let dropped = group.len() - picks.len();
        result.push(lines[picks[0].0].clone());
        let mut summary = format!("  … ({dropped} more progress updates");
        let variants = describe_numbered_variants(&dev_ids);
        if !variants.is_empty() {
            summary.push_str(", ");
            summary.push_str(&variants);
        }
        summary.push_str(") …");
        result.push(summary);
        for p in &picks[1..] {
            result.push(lines[p.0].clone());
        }
        collapsed += dropped;
        i = j;
    }
    (result, collapsed)
}

fn collapse_similar_lines(lines: Vec<String>) -> (Vec<String>, usize) {
    let mut pass_a: Vec<String> = Vec::new();
    let mut collapsed = 0usize;
    let mut i = 0;
    let n = lines.len();
    let fps: Vec<String> = lines.iter().map(|l| log_clean_fingerprint(l)).collect();
    while i < n {
        let fp = &fps[i];
        let mut j = i + 1;
        while j < n && fps[j] == *fp {
            j += 1;
        }
        let run_len = j - i;
        if run_len >= 5 && !fp.is_empty() {
            pass_a.push(lines[i].clone());
            let run_refs: Vec<&str> = lines[i..j].iter().map(String::as_str).collect();
            let dev_ids = extract_device_ids(&run_refs);
            let dropped = run_len - 1;
            let mut summary = format!("  … ({dropped} more similar");
            let variants = describe_numbered_variants(&dev_ids);
            if !variants.is_empty() {
                summary.push_str(", ");
                summary.push_str(&variants);
            }
            summary.push_str(") …");
            pass_a.push(summary);
            collapsed += dropped;
        } else {
            pass_a.extend(lines[i..j].iter().cloned());
        }
        i = j;
    }

    let pass_a_fps: Vec<String> = pass_a.iter().map(|l| log_clean_fingerprint(l)).collect();
    let mut fp_count: HashMap<&str, usize> = HashMap::new();
    let mut fp_all: HashMap<&str, Vec<&str>> = HashMap::new();
    for (idx, fp) in pass_a_fps.iter().enumerate() {
        if !fp.is_empty() {
            *fp_count.entry(fp.as_str()).or_insert(0) += 1;
            fp_all
                .entry(fp.as_str())
                .or_default()
                .push(pass_a[idx].as_str());
        }
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut pass_b = Vec::new();
    for (idx, l) in pass_a.iter().enumerate() {
        let fp = pass_a_fps[idx].as_str();
        if fp.is_empty() {
            pass_b.push(l.clone());
            continue;
        }
        let total = *fp_count.get(fp).unwrap_or(&0);
        if total < 5 {
            pass_b.push(l.clone());
            continue;
        }
        let entry = seen.entry(fp).or_insert(0);
        let kept = *entry;
        *entry += 1;
        if kept == 0 {
            pass_b.push(l.clone());
            let all_refs = fp_all.get(fp).map(Vec::as_slice).unwrap_or(&[]);
            let dev_ids = extract_device_ids(all_refs);
            let dropped = total - 1;
            let mut summary = format!("  … ({dropped} more similar");
            let variants = describe_numbered_variants(&dev_ids);
            if !variants.is_empty() {
                summary.push_str(", ");
                summary.push_str(&variants);
            }
            summary.push_str(") …");
            pass_b.push(summary);
            collapsed += dropped;
        }
    }
    (pass_b, collapsed)
}

fn detect_log_noise(text: &str) -> Option<Value> {
    if text.is_empty() {
        return None;
    }
    let orig_lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    if orig_lines.len() < 5 {
        return None;
    }
    let mut ops: Vec<Value> = Vec::new();
    let (mut working, workers_deduplicated, worker_count) =
        deduplicate_worker_blocks(orig_lines.clone());
    if workers_deduplicated > 0 {
        ops.push(json!({
            "name": "dedup",
            "desc": format!("合并{workers_deduplicated}个Worker的重复堆栈（{worker_count}个Worker）"),
        }));
    }

    // Pass 0.5: HTTP 2xx/3xx access log noise lines
    let before = working.len();
    working.retain(|l| l.trim().is_empty() || !is_http_2xx_noise_line(l));
    let noise_lines_removed = before - working.len();
    if noise_lines_removed > 0 {
        ops.push(json!({
            "name": "noise",
            "desc": format!("移除{noise_lines_removed}行HTTP成功请求日志"),
        }));
    }

    // Pass 1: per-line prefixes
    let total_non_empty = working.iter().filter(|l| !l.trim().is_empty()).count();
    let mut prefix_lines_stripped = 0usize;
    let mut applied_labels: Vec<String> = Vec::new();
    for (p_idx, label) in LOG_PREFIX_LABELS.iter().enumerate() {
        let cnt = working
            .iter()
            .filter(|l| !l.trim().is_empty() && match_log_prefix(p_idx, l).is_some())
            .count();
        if cnt >= 3 && (cnt as f64) / (total_non_empty.max(1) as f64) >= 0.15 {
            prefix_lines_stripped += cnt;
            working = working
                .into_iter()
                .map(|l| match match_log_prefix(p_idx, &l) {
                    Some(end) => l[end..].to_owned(),
                    None => l,
                })
                .collect();
            applied_labels.push(format!("{cnt}行{label}"));
        }
    }
    let prefix_label = applied_labels.join("、");
    if !applied_labels.is_empty() {
        ops.push(json!({
            "name": "prefix",
            "desc": format!("去除{prefix_label}"),
        }));
    }

    // Pass 2: pointer lines
    let before = working.len();
    working.retain(|l| !is_pointer_line(l));
    let pointer_lines_removed = before - working.len();
    if pointer_lines_removed > 0 {
        ops.push(json!({
            "name": "pointer",
            "desc": format!("移除{pointer_lines_removed}行指向箭头(^^^)"),
        }));
    }

    // Pass 3: shorten long paths
    let mut total_path_chars_shaved = 0usize;
    let mut new_working = Vec::with_capacity(working.len());
    for l in &working {
        let shortened = shorten_long_paths(l);
        total_path_chars_shaved += l.chars().count().saturating_sub(shortened.chars().count());
        new_working.push(shortened);
    }
    let mut paths_shortened_count = 0usize;
    if total_path_chars_shaved > 50 {
        paths_shortened_count = new_working
            .iter()
            .enumerate()
            .filter(|(idx, l)| *idx < orig_lines.len() && l.as_str() != orig_lines[*idx].as_str())
            .count();
        working = new_working;
        ops.push(json!({
            "name": "paths",
            "desc": format!("缩短长路径，节省{total_path_chars_shaved}字符"),
        }));
    }

    // Pass 3.3: tqdm bars
    let (w2, progress_bars_collapsed) = collapse_progress_bars(working);
    working = w2;
    if progress_bars_collapsed > 0 {
        ops.push(json!({
            "name": "progress",
            "desc": format!("压缩{progress_bars_collapsed}行进度条（保留首/中/末）"),
        }));
    }

    // Pass 3.5: similar lines
    let (w3, similar_lines_collapsed) = collapse_similar_lines(working);
    working = w3;
    if similar_lines_collapsed > 0 {
        ops.push(json!({
            "name": "similar",
            "desc": format!("合并{similar_lines_collapsed}行重复/近似日志"),
        }));
    }

    // Pass 4: collapse blank lines
    let before = working.len();
    let mut collapsed_blanks = Vec::with_capacity(working.len());
    let mut prev_blank = false;
    for l in working {
        let blank = l.trim().is_empty();
        if blank && prev_blank {
            continue;
        }
        collapsed_blanks.push(l);
        prev_blank = blank;
    }
    let blank_lines_removed = before - collapsed_blanks.len();
    if blank_lines_removed > 2 {
        ops.push(json!({
            "name": "blanks",
            "desc": format!("合并{blank_lines_removed}个连续空行"),
        }));
    }
    if ops.is_empty() {
        return None;
    }

    let cleaned_text = collapsed_blanks.join("\n");
    let orig_len = text.chars().count();
    let cleaned_len = cleaned_text.chars().count();
    let saved_chars = orig_len.saturating_sub(cleaned_len);
    if saved_chars == 0 {
        return None;
    }
    let saved_pct = py_round_half_to_even((saved_chars as f64) / (orig_len as f64) * 100.0);
    if saved_pct < 8 || saved_chars < 80 {
        return None;
    }

    let mut prefix_example = String::new();
    if prefix_lines_stripped > 0 {
        'outer: for l in &orig_lines {
            for p_idx in 0..LOG_PREFIX_LABELS.len() {
                if let Some(end) = match_log_prefix(p_idx, l) {
                    prefix_example = l[..end].trim().to_owned();
                    break 'outer;
                }
            }
        }
    }

    Some(json!({
        "originalText": text,
        "cleanedText": cleaned_text,
        "ops": ops,
        "prefixExample": prefix_example,
        "prefixLabel": prefix_label,
        "prefixLinesStripped": prefix_lines_stripped,
        "noiseLinesRemoved": noise_lines_removed,
        "pointerLinesRemoved": pointer_lines_removed,
        "pathsShortenedCount": paths_shortened_count,
        "similarLinesCollapsed": similar_lines_collapsed,
        "progressBarsCollapsed": progress_bars_collapsed,
        "workersDeduplicated": workers_deduplicated,
        "workerCount": worker_count,
        "totalLines": total_non_empty,
        "savedChars": saved_chars,
        "savedPct": saved_pct,
    }))
}

async fn incident_digest(
    routes: &NativeRoutes,
    owner_id: i64,
    is_admin: bool,
    window_hours: f64,
    max_items: usize,
) -> Value {
    let log_dir = routes.logs_dir();
    let data_dir = routes.data_dir();
    let report = crate::spawn_blocking(move || {
        diagnose_logs_native(
            &log_dir,
            &data_dir,
            window_hours,
            max_items,
            32 * 1024,
            &Map::new(),
            &owner_id.to_string(),
            is_admin,
        )
    })
    .await
    .ok()
    .flatten();
    let Some(Value::Object(mut report)) = report else {
        return json!({
            "new": [], "escalating": [], "recurring_top": [], "resolved": [],
            "summary": {}, "unavailable": true, "fallback": "unavailable",
        });
    };
    if !is_admin {
        for key in [
            "inventory",
            "maintenance",
            "policy",
            "evidence_paths",
            "output_bytes",
        ] {
            report.remove(key);
        }
        if let Some(summary) = report.get_mut("summary").and_then(Value::as_object_mut) {
            for key in ["bytes_scanned", "invalid_lines", "scan_read_errors"] {
                summary.remove(key);
            }
        }
    }
    json!({
        "new": [], "escalating": [], "resolved": [],
        "recurring_top": report.get("incidents").cloned().unwrap_or_else(|| json!([])),
        "summary": report.get("summary").cloned().unwrap_or_else(|| json!({})),
        "unavailable": true,
        "fallback": "incident_journal",
        "diagnostics": report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_device_ids_handles_multibyte_chinese_logs() {
        assert_eq!(
            extract_device_ids(&[
                "训练任务开始 cuda:0 分配到 GPU_1 和 worker 2，rank:3 完成",
                "中文测试普通日志无设备编号",
            ]),
            vec![0, 1, 2, 3]
        );
        assert!(extract_device_ids(&["中文测试普通消息"]).is_empty());
    }

    #[tokio::test]
    async fn aggregates_digest_baseline_rejects_symlink_fifo_and_oversized() {
        use crate::routes::{ApiStoragePort, RouteStorageError};
        use http_body_util::BodyExt;
        use std::sync::Arc;

        struct EmptyAggregateStore;
        impl ApiStoragePort for EmptyAggregateStore {
            fn query(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({ "items": [], "total_rows": 0, "total_events": 0 }))
            }
            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({ "ok": true }))
            }
        }

        let store = Arc::new(EmptyAggregateStore);
        let run_digest = |data_dir: &Path| {
            let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir);
            async move {
                let resp = handle_digest(
                    &routes,
                    &Method::GET,
                    "/api/v4/logs/digest",
                    None,
                    &HeaderMap::new(),
                    None,
                    "req-digest-nofollow",
                    1,
                )
                .await
                .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let body: Value =
                    serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes())
                        .unwrap();
                body["data"].clone()
            }
        };

        let fresh_ts = now_millis();
        let valid_json = json!({ "_meta": { "ts": fresh_ts } }).to_string();

        let ok_dir = tempfile::tempdir().unwrap();
        let ok_cfg = ok_dir.path().join("config");
        std::fs::create_dir_all(&ok_cfg).unwrap();
        let ok_file = ok_cfg.join("log_digest_baseline.json");
        std::fs::write(&ok_file, &valid_json).unwrap();
        let ok_data = run_digest(ok_dir.path()).await;
        assert!(!ok_data["baseline_age_s"].is_null());

        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;

            let sym_dir = tempfile::tempdir().unwrap();
            let sym_cfg = sym_dir.path().join("config");
            std::fs::create_dir_all(&sym_cfg).unwrap();
            let link = sym_cfg.join("log_digest_baseline.json");
            std::os::unix::fs::symlink(&ok_file, &link).unwrap();
            let sym_data = run_digest(sym_dir.path()).await;
            assert!(
                sym_data["baseline_age_s"].is_null(),
                "symlink baseline must be ignored"
            );
            assert_eq!(sym_data["baseline_refreshed"], json!(false));
            assert!(std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read_to_string(&ok_file).unwrap(), valid_json);

            let fifo_dir = tempfile::tempdir().unwrap();
            let fifo_cfg = fifo_dir.path().join("config");
            std::fs::create_dir_all(&fifo_cfg).unwrap();
            let fifo = fifo_cfg.join("log_digest_baseline.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
            match tokio::time::timeout(
                std::time::Duration::from_secs(1),
                run_digest(fifo_dir.path()),
            )
            .await
            {
                Ok(data) => assert!(data["baseline_age_s"].is_null()),
                Err(_) => {
                    let _ = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(OFlags::NONBLOCK.bits() as i32)
                        .open(&fifo);
                    panic!("handle_digest blocked on FIFO baseline");
                }
            }
        }

        let big_dir = tempfile::tempdir().unwrap();
        let big_cfg = big_dir.path().join("config");
        std::fs::create_dir_all(&big_cfg).unwrap();
        let mut buf = valid_json.into_bytes();
        buf.resize(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1,
            b' ',
        );
        std::fs::write(big_cfg.join("log_digest_baseline.json"), buf).unwrap();
        let big_data = run_digest(big_dir.path()).await;
        assert!(
            big_data["baseline_age_s"].is_null(),
            "oversized baseline must be ignored"
        );
        assert_eq!(big_data["baseline_refreshed"], json!(false));
    }
}
