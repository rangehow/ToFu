//! Message cost calculation, file-change extraction, and Tier-0 language detection handlers.

use super::*;

struct FileChangeEntry {
    path: String,
    action: String,
    ok: bool,
    count: i64,
    pending: bool,
    root: String,
}

fn extract_file_changes(tool_rounds: &[Value]) -> Vec<Value> {
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, FileChangeEntry> = HashMap::new();

    let mut set_entry = |raw_path: &str,
                         action: &str,
                         ok: bool,
                         count: i64,
                         pending: bool,
                         only_if_absent: bool| {
        let (root, path) = split_root(raw_path);
        let key = format!("{root}|{path}");
        if let Some(prev) = map.get_mut(&key) {
            if only_if_absent {
                return;
            }
            let new_ok = prev.ok && ok;
            let new_count = prev.count + count;
            let new_action = if prev.action == "created" && action == "written" {
                "created"
            } else {
                action
            };
            prev.ok = new_ok;
            prev.count = new_count;
            prev.action = new_action.to_owned();
            prev.pending = pending;
        } else {
            order.push(key.clone());
            map.insert(
                key,
                FileChangeEntry {
                    path,
                    action: action.to_owned(),
                    ok: ok && !action.is_empty(),
                    count,
                    pending,
                    root,
                },
            );
        }
    };

    for round_val in tool_rounds {
        let Some(round) = round_val.as_object() else {
            continue;
        };
        let tn = round.get("toolName").and_then(Value::as_str).unwrap_or("");
        let results = round
            .get("results")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if tn == "run_command" && !results.is_empty() {
            if let Some(file_changes) = results[0]
                .as_object()
                .and_then(|m| m.get("fileChanges"))
                .and_then(Value::as_array)
            {
                for fc in file_changes {
                    let Some(obj) = fc.as_object() else {
                        continue;
                    };
                    let p = obj.get("path").and_then(Value::as_str).unwrap_or("");
                    if p.is_empty() {
                        continue;
                    }
                    let act = obj
                        .get("action")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("modified");
                    set_entry(p, act, true, 1, false, false);
                }
            }
            continue;
        }

        let is_diff = matches!(tn, "apply_diff" | "apply_diffs");
        let is_insert = matches!(tn, "insert_content" | "insert_contents");
        let is_unified_edit = tn == "edit_file";
        let is_write = tn == "write_file" || is_diff || is_insert || is_unified_edit;
        if !is_write {
            continue;
        }

        if results.is_empty() {
            if round.get("status").and_then(Value::as_str) == Some("searching") {
                if let Some(args) = coerce_args(round.get("toolArgs")) {
                    let batch_path = args.get("path").and_then(Value::as_str);
                    let mut paths: Vec<&str> = Vec::new();
                    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                        for e in edits {
                            if let Some(eo) = e.as_object() {
                                if let Some(p) = eo
                                    .get("path")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .or(batch_path.filter(|s| !s.is_empty()))
                                {
                                    paths.push(p);
                                }
                            }
                        }
                    } else if let Some(bp) = batch_path.filter(|s| !s.is_empty()) {
                        paths.push(bp);
                    }
                    for p in paths {
                        let pending_action = if is_unified_edit {
                            "editing…"
                        } else if is_diff {
                            "patching…"
                        } else if is_insert {
                            "inserting…"
                        } else {
                            "writing…"
                        };
                        set_entry(p, pending_action, true, 0, true, true);
                    }
                }
            }
            continue;
        }

        let meta = results[0].as_object();
        let ok = meta
            .and_then(|m| m.get("writeOk"))
            .is_none_or(|v| *v != Value::Bool(false));

        if is_diff || is_insert || is_unified_edit {
            if let Some(args) = coerce_args(round.get("toolArgs")) {
                let batch_path = args.get("path").and_then(Value::as_str);
                if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                    let mut handled = false;
                    for e in edits {
                        let Some(eo) = e.as_object() else {
                            continue;
                        };
                        let Some(edit_path) = eo
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or(batch_path.filter(|s| !s.is_empty()))
                        else {
                            continue;
                        };
                        let action = if is_unified_edit {
                            let op = eo.get("operation").and_then(Value::as_str).unwrap_or("");
                            if op.starts_with("insert_") {
                                "inserted"
                            } else {
                                "patched"
                            }
                        } else if is_insert {
                            "inserted"
                        } else {
                            "patched"
                        };
                        set_entry(edit_path, action, ok, 1, false, false);
                        handled = true;
                    }
                    if handled {
                        continue;
                    }
                }
                if let Some(bp) = batch_path.filter(|s| !s.is_empty()) {
                    let action = if is_insert { "inserted" } else { "patched" };
                    set_entry(bp, action, ok, 1, false, false);
                    continue;
                }
            }
        }

        if tn == "write_file" {
            if let Some(args) = coerce_args(round.get("toolArgs")) {
                if let Some(p) = args
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let badge = meta
                        .and_then(|m| m.get("badge"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let action = if badge.contains("created") {
                        "created"
                    } else {
                        "written"
                    };
                    set_entry(p, action, ok, 1, false, false);
                    continue;
                }
            }
        }

        let mut title = meta
            .and_then(|m| m.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(rest) = title
            .strip_prefix('✅')
            .or_else(|| title.strip_prefix('❌'))
            .or_else(|| title.strip_prefix('📝'))
        {
            title = rest.trim_start();
        }
        if !title.is_empty() && title != tn {
            let action = if is_diff {
                "patched"
            } else if is_insert {
                "inserted"
            } else {
                "written"
            };
            set_entry(title, action, ok, 1, false, false);
        }
    }

    order
        .into_iter()
        .filter_map(|k| map.remove(&k))
        .map(|fc| {
            json!({
                "path": fc.path,
                "action": fc.action,
                "ok": fc.ok,
                "count": fc.count,
                "pending": fc.pending,
                "root": fc.root,
            })
        })
        .collect()
}

fn is_cjk_char(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)
}

fn is_latin_char(c: char) -> bool {
    c.is_ascii_alphabetic() || matches!(c as u32, 0x00C0..=0x024F)
}

fn non_ws_chars(text: &str) -> Vec<char> {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn cjk_ratio_from(chars: &[char]) -> f64 {
    if chars.len() < MIN_CHARS_FOR_DETECTION {
        return 0.0;
    }
    let count = chars.iter().filter(|&&c| is_cjk_char(c)).count();
    if count == 0 {
        0.0
    } else {
        count as f64 / chars.len() as f64
    }
}

fn latin_ratio_from(chars: &[char]) -> f64 {
    if chars.len() < MIN_CHARS_FOR_DETECTION {
        return 0.0;
    }
    let count = chars.iter().filter(|&&c| is_latin_char(c)).count();
    if count == 0 {
        0.0
    } else {
        count as f64 / chars.len() as f64
    }
}

fn guess_language_from(cjk: f64, latin: f64) -> &'static str {
    if cjk == 0.0 && latin == 0.0 {
        return "unknown";
    }
    if cjk >= CHINESE_RATIO_THRESHOLD && latin >= 0.30 {
        return "mixed";
    }
    if cjk >= CHINESE_RATIO_THRESHOLD {
        return "zh";
    }
    if latin >= ENGLISH_RATIO_THRESHOLD {
        return "en";
    }
    "unknown"
}

/// Mirror `lib/text_lang/_fasttext.py:detect_script`.
fn detect_script_from(chars: &[char]) -> Option<&'static str> {
    if chars.len() < MIN_CHARS_FOR_DETECTION {
        return None;
    }
    let total = chars.len() as f64;
    type ScriptCheck = (&'static str, fn(u32) -> bool);
    let checks: &[ScriptCheck] = &[
        ("ja", |u| matches!(u, 0x3040..=0x30FF)),
        ("ko", |u| matches!(u, 0xAC00..=0xD7A3 | 0x1100..=0x11FF)),
        ("zh", |u| matches!(u, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)),
        ("ar", |u| matches!(u, 0x0600..=0x06FF | 0x0750..=0x077F)),
        ("he", |u| matches!(u, 0x0590..=0x05FF)),
        ("el", |u| matches!(u, 0x0370..=0x03FF)),
        ("ru", |u| matches!(u, 0x0400..=0x04FF)),
        ("th", |u| matches!(u, 0x0E00..=0x0E7F)),
        ("hi", |u| matches!(u, 0x0900..=0x097F)),
    ];
    for &(code, pred) in checks {
        let count = chars.iter().filter(|&&c| pred(c as u32)).count();
        if (count as f64) / total >= SCRIPT_FASTPATH_RATIO {
            return Some(code);
        }
    }
    None
}

fn fasttext_backend_enabled() -> bool {
    std::env::var("TOFU_LANGDETECT_BACKEND")
        .map(|s| s.trim().eq_ignore_ascii_case("fasttext"))
        .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_message_cost(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Some(ctx) = principal {
        if !ctx.has_scope("chat") {
            return Some(v4_forbidden(
                method,
                "Missing required scope: chat",
                path,
                request_id,
            ));
        }
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["model", "providerId", "provider_id", "usage"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let usage = match parsed.get("usage") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "usage must be an object",
                path,
                request_id,
            ));
        }
    };
    let model = match optional_str(&parsed, "model", "", Some(200)) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let provider_snake = match optional_str(&parsed, "provider_id", "", Some(80)) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let provider_camel = match optional_str(&parsed, "providerId", "", Some(80)) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let provider_id = if !provider_snake.is_empty() {
        Some(provider_snake.as_str())
    } else if !provider_camel.is_empty() {
        Some(provider_camel.as_str())
    } else {
        None
    };
    let pdata = pricing::load_pricing_data(routes).await;
    match pricing::compute_cost(&usage, &model, provider_id, &pdata) {
        Some(cost) => Some(v4_json_response(method, StatusCode::OK, &cost, request_id)),
        None => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"no_charge": true}),
            request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_message_cost_batch(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Some(ctx) = principal {
        if !ctx.has_scope("chat") {
            return Some(v4_forbidden(
                method,
                "Missing required scope: chat",
                path,
                request_id,
            ));
        }
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["items"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let items = match parsed.get("items") {
        Some(Value::Array(arr)) => {
            if arr.len() > 5000 {
                return Some(v4_bad_request(
                    method,
                    "items exceeds maximum length (5000)",
                    path,
                    request_id,
                ));
            }
            arr
        }
        None | Some(Value::Null) => {
            return Some(v4_bad_request(
                method,
                "items is required",
                path,
                request_id,
            ));
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "items must be an array",
                path,
                request_id,
            ));
        }
    };
    let pdata = pricing::load_pricing_data(routes).await;
    let mut costs = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            costs.push(Value::Null);
            continue;
        };
        let Some(usage) = obj.get("usage").and_then(Value::as_object) else {
            costs.push(Value::Null);
            continue;
        };
        let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
        let pid = obj
            .get("provider_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("providerId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        costs.push(pricing::compute_cost(usage, model, pid, &pdata).unwrap_or(Value::Null));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"costs": costs}),
        request_id,
    ))
}

pub(super) fn handle_extract_file_changes(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let parsed = match parse_json_body(body, headers, false, false, Some(&["toolRounds"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let rounds = match parsed.get("toolRounds") {
        Some(Value::Array(arr)) if arr.len() <= 10_000 => arr,
        Some(Value::Array(_)) => {
            return Some(v4_bad_request(
                method,
                "toolRounds too long (max 10000 items)",
                path,
                request_id,
            ));
        }
        None | Some(Value::Null) => {
            return Some(v4_bad_request(
                method,
                "toolRounds is required",
                path,
                request_id,
            ));
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "toolRounds must be a list",
                path,
                request_id,
            ));
        }
    };
    let files = extract_file_changes(rounds);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"files": files}),
        request_id,
    ))
}

pub(super) fn handle_extract_file_changes_batch(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let parsed = match parse_json_body(body, headers, false, false, Some(&["items"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let items = match parsed.get("items") {
        Some(Value::Array(arr)) if arr.len() <= 1_000 => arr,
        Some(Value::Array(_)) => {
            return Some(v4_bad_request(
                method,
                "items too long (max 1000 items)",
                path,
                request_id,
            ));
        }
        None | Some(Value::Null) => {
            return Some(v4_bad_request(
                method,
                "items is required",
                path,
                request_id,
            ));
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "items must be a list",
                path,
                request_id,
            ));
        }
    };
    let mut results = Vec::with_capacity(items.len());
    for item in items {
        let extracted = item
            .as_object()
            .and_then(|o| o.get("toolRounds"))
            .and_then(Value::as_array)
            .map(|arr| extract_file_changes(arr))
            .unwrap_or_default();
        results.push(Value::Array(extracted));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"results": results}),
        request_id,
    ))
}

pub(super) fn handle_detect_language(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["forceFasttext", "force_fasttext", "text"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let text = match parsed.get("text") {
        None | Some(Value::Null) => {
            return Some(v4_bad_request(method, "text is required", path, request_id));
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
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

    let force_ft = parsed
        .get("forceFasttext")
        .or_else(|| parsed.get("force_fasttext"))
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
            Value::String(s) => !s.is_empty(),
            Value::Null => false,
            _ => true,
        })
        .unwrap_or(false);

    let chars = non_ws_chars(text);
    let cjk = cjk_ratio_from(&chars);
    let latin = latin_ratio_from(&chars);
    let lang_guess = guess_language_from(cjk, latin);
    let is_zh = cjk >= CHINESE_RATIO_THRESHOLD;

    let (det_code, det_conf, det_src) = if text.is_empty() {
        ("unknown", 0.0, "unknown")
    } else if let Some(script) = detect_script_from(&chars) {
        (script, 1.0, "script")
    } else if force_ft || fasttext_backend_enabled() {
        // No fastText runtime is composed; use the script heuristic.
        (
            lang_guess,
            if lang_guess == "zh" {
                cjk.min(1.0)
            } else {
                latin.min(1.0)
            },
            "heuristic",
        )
    } else if lang_guess == "zh" {
        ("zh", cjk.min(1.0), "heuristic")
    } else if lang_guess == "en" {
        ("en", latin.min(1.0), "heuristic")
    } else {
        ("unknown", 0.0, "heuristic")
    };

    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "language": lang_guess,
            "cjk_ratio": round4(cjk),
            "latin_ratio": round4(latin),
            "is_chinese": is_zh,
            "detected": {
                "code": det_code,
                "confidence": round4(det_conf),
                "source": det_src,
            },
        }),
        request_id,
    ))
}
