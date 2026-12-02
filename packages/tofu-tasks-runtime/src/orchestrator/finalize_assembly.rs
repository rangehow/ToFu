//! Pure-Rust finalization helpers (`_finalize.py`) and tool assembly helpers (`_tool_assembly_prep.py`).

use std::collections::HashSet;

use serde_json::{json, Map, Value};

// ── _finalize.py pure helpers ──────────────────────────────────────────────

pub const SHORT_CONTENT_MAX: usize = 50;
pub const MIN_RECOVERED_NARRATION: usize = 80;

pub fn check_suspicious_completion(payload: &Value) -> Value {
    let content_len = payload
        .get("content_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let thinking_len = payload
        .get("thinking_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let auth_content_len = payload
        .get("auth_content_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(999.0);
    let has_error = payload
        .get("has_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tool_call_happened = payload
        .get("tool_call_happened")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_finish_reason = payload.get("last_finish_reason").and_then(Value::as_str);

    let mut reasons: Vec<String> = Vec::new();
    let mut divergence = false;

    if content_len == 0 && thinking_len == 0 && !has_error && !aborted {
        reasons.push("empty_content_and_thinking_no_error".into());
    }
    if last_finish_reason == Some("stop") && tool_call_happened && content_len < SHORT_CONTENT_MAX {
        reasons.push(format!(
            "short_content_after_tool_calls({content_len}chars)"
        ));
    }
    if auth_content_len > 200
        && (content_len as f64) < (auth_content_len as f64) * 0.6
        && auth_content_len.saturating_sub(content_len) > 200
        && !aborted
    {
        divergence = true;
        reasons.push(format!(
            "content_track_divergence(persisted={content_len}<<authoritative={auth_content_len}chars)"
        ));
    }
    if last_finish_reason.is_none() {
        reasons.push("finish_reason_is_None".into());
    }
    if elapsed < 1.0 && content_len == 0 {
        reasons.push(format!("completed_too_fast({elapsed:.1}s)_with_no_content"));
    }

    json!({
        "reasons": reasons,
        "divergence": divergence,
        "finish_reason_is_none": last_finish_reason.is_none(),
    })
}

pub fn recover_accumulated_narration(payload: &Value) -> Value {
    let last_finish_reason = payload.get("last_finish_reason").and_then(Value::as_str);
    let tool_call_happened = payload
        .get("tool_call_happened")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let is_canned = payload
        .get("is_canned_greeting")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if last_finish_reason != Some("stop")
        || !tool_call_happened
        || aborted
        || content.chars().count() >= SHORT_CONTENT_MAX
    {
        return json!({ "recovered": null });
    }
    if !content.trim().is_empty() && !is_canned {
        return json!({ "recovered": null });
    }
    let parts: Vec<String> = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .map(|rounds| {
            rounds
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|r| r.get("assistantContent").and_then(Value::as_str))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let recovered = parts.join("\n\n");
    if recovered.chars().count() < MIN_RECOVERED_NARRATION {
        return json!({ "recovered": null });
    }
    json!({
        "recovered": recovered,
        "rounds": parts.len(),
    })
}

pub fn opened_page_url(value: &str) -> String {
    let url = value.split('#').next().unwrap_or("");
    let rest = if let Some(r) = url.strip_prefix("http://") {
        r
    } else if let Some(r) = url.strip_prefix("https://") {
        r
    } else {
        return String::new();
    };
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return String::new();
    }
    // Extract authority (netloc): before first '/', '?', or end
    let netloc = rest.split(['/', '?']).next().unwrap_or("");
    if netloc.is_empty() {
        return String::new();
    }
    // Reject unbalanced IPv6 brackets like urlsplit raises ValueError on
    if (netloc.contains('[') || netloc.contains(']'))
        && !(netloc.contains('[') && netloc.contains(']'))
    {
        return String::new();
    }
    url.to_string()
}

pub fn opened_page_urls(tool_rounds: &[Value]) -> Vec<String> {
    let mut opened: Vec<String> = Vec::new();
    for r in tool_rounds {
        let Some(obj) = r.as_object() else {
            continue;
        };
        let tool_name = obj.get("toolName").and_then(Value::as_str).unwrap_or("");
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(tool_name, "fetch_url" | "browser_read_page") || status != "done" {
            continue;
        }
        if let Some(results) = obj.get("results").and_then(Value::as_array) {
            for row in results {
                let Some(row_obj) = row.as_object() else {
                    continue;
                };
                let fetched = row_obj
                    .get("fetched")
                    .is_some_and(|v| !v.is_null() && v != &Value::Bool(false) && v != &json!(0));
                if !fetched {
                    continue;
                }
                if let Some(raw_url) = row_obj.get("url").and_then(Value::as_str) {
                    let u = opened_page_url(raw_url);
                    if !u.is_empty() && !opened.contains(&u) {
                        opened.push(u);
                    }
                }
            }
        }
    }
    opened
}

fn escape_footer_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for ch in url.chars() {
        match ch {
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            '[' => out.push_str("%5B"),
            ']' => out.push_str("%5D"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '"' => out.push_str("%22"),
            '`' => out.push_str("%60"),
            '\\' => out.push_str("%5C"),
            other => out.push(other),
        }
    }
    out
}

pub fn append_sources_footer(payload: &Value) -> Value {
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if content.trim().is_empty() || aborted {
        return json!({ "appended": false });
    }
    let rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let opened = opened_page_urls(rounds);
    if opened.is_empty()
        || opened
            .iter()
            .any(|u| content.contains(u.trim_end_matches('/')))
    {
        return json!({ "appended": false });
    }
    let footer_urls: Vec<String> = opened
        .iter()
        .take(5)
        .map(|u| escape_footer_url(u))
        .collect();
    let list_lines: Vec<String> = footer_urls.iter().map(|u| format!("- {u}")).collect();
    let new_content = format!(
        "{content}\n\n---\n**来源 / Sources**（本轮检索所用，供核对）：\n{}",
        list_lines.join("\n")
    );
    json!({
        "appended": true,
        "count": footer_urls.len(),
        "content": new_content,
    })
}

pub fn classify_dangling_tool_rounds(payload: &Value) -> Value {
    let settled: HashSet<&str> = payload
        .get("settled_statuses")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut actions: Vec<Value> = Vec::new();
    for (idx, r) in rounds.iter().enumerate() {
        let Some(obj) = r.as_object() else {
            continue;
        };
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
        if !status.is_empty() && settled.contains(status) {
            continue;
        }
        let has_results = obj.get("results").is_some_and(|v| {
            !v.is_null()
                && v != &Value::Bool(false)
                && !matches!(v, Value::Array(a) if a.is_empty())
        });
        let speculative = obj
            .get("_speculativePresentation")
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
        if has_results && !speculative {
            actions.push(json!({ "index": idx, "action": "mark_done" }));
            continue;
        }
        let rn = obj
            .get("roundNum")
            .and_then(Value::as_i64)
            .filter(|&v| v != 0)
            .unwrap_or((idx + 1) as i64);
        let tool_name = obj
            .get("toolName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("tool");
        let query = obj
            .get("query")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(tool_name);
        actions.push(json!({
            "index": idx,
            "action": "finalize_aborted",
            "roundNum": rn,
            "toolName": tool_name,
            "query": query,
            "oldStatus": status,
            "meta": {
                "toolName": tool_name,
                "title": query,
                "snippet": "Interrupted — stopped before completion.",
                "source": "Interrupted",
                "fetched": false,
                "fetchedChars": 0,
                "badge": "interrupted",
                "interrupted": true,
            }
        }));
    }
    Value::Array(actions)
}

pub fn settle_post_loop_finish_reason_plan(payload: &Value) -> Value {
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_finish = payload
        .get("last_finish_reason")
        .cloned()
        .unwrap_or(Value::Null);
    let last_finish_str = last_finish.as_str().unwrap_or("");
    let has_error = payload
        .get("has_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let invocation_stop_reason = payload
        .get("invocation_stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let initiator = payload
        .get("abort_initiator")
        .and_then(Value::as_str)
        .unwrap_or("");
    let abort_reason = payload
        .get("abort_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let error_kind = payload
        .get("abort_error_kind")
        .and_then(Value::as_str)
        .unwrap_or("internal");
    let has_incomplete = payload
        .get("has_incomplete_stop")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_committed = payload
        .get("has_committed_delivery")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_clean_finish = payload
        .get("has_clean_finish")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if aborted {
        if matches!(invocation_stop_reason, "stalled" | "deadline") {
            return json!({ "finish_reason": "error", "branch": "invocation_stop" });
        }
        match initiator {
            "STUCK_TASK_REAPER" => {
                return json!({ "finish_reason": "error", "branch": "reaped" });
            }
            "STORAGE_FENCE" => {
                let env = if !has_error {
                    json!({
                        "kind": error_kind,
                        "detail": format!("The server storage authority rejected this turn's event writes and stopped the in-flight request (internal fence: {abort_reason})."),
                        "context": "post-loop-settle",
                        "source": "turn-finalize",
                        "raw": format!("abort_reason={abort_reason} finish={}", if last_finish.is_null() { "None" } else { last_finish_str }),
                    })
                } else {
                    Value::Null
                };
                return json!({ "finish_reason": "error", "branch": "storage_fence", "envelope": env });
            }
            "DISPATCH_AUTHORITY" => {
                let detail = payload
                    .get("dispatch_authority_detail")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let env = if !has_error {
                    json!({
                        "kind": error_kind,
                        "detail": detail,
                        "context": "post-loop-settle",
                        "source": "turn-finalize",
                        "raw": format!("abort_reason={abort_reason} finish={}", if last_finish.is_null() { "None" } else { last_finish_str }),
                        "retryable": false,
                    })
                } else {
                    Value::Null
                };
                return json!({ "finish_reason": "error", "branch": "dispatch_authority", "envelope": env });
            }
            "TOFU_GUARD" => {
                let sys_label = payload
                    .get("system_abort_label")
                    .and_then(Value::as_str)
                    .unwrap_or("guard");
                let env = if !has_error {
                    json!({
                        "kind": error_kind,
                        "detail": format!("The {sys_label} stopped this turn; this was not a manual stop."),
                        "context": "post-loop-settle",
                        "source": "turn-finalize",
                        "raw": format!("abort_reason={abort_reason} finish={}", if last_finish.is_null() { "None" } else { last_finish_str }),
                        "retryable": false,
                    })
                } else {
                    Value::Null
                };
                return json!({ "finish_reason": "error", "branch": "tofu_guard", "envelope": env });
            }
            "SERVER_RESTART" | "LEAD_HOLD" => {
                return json!({ "finish_reason": "aborted", "branch": "paused" });
            }
            _ => {
                return json!({ "finish_reason": "aborted", "branch": "user_abort" });
            }
        }
    }

    if !has_error && has_incomplete {
        return json!({ "finish_reason": "incomplete", "branch": "incomplete_stop" });
    }
    if has_committed {
        return json!({ "finish_reason": last_finish, "branch": "committed_delivery" });
    }
    if matches!(last_finish_str, "tool_use" | "tool_calls") && !has_error && has_clean_finish {
        return json!({ "finish_reason": "stop", "branch": "clean_finish" });
    }
    if matches!(last_finish_str, "tool_use" | "tool_calls") && !has_error {
        return json!({
            "finish_reason": "error",
            "branch": "dangling_tool_use",
            "envelope": {
                "kind": "internal",
                "detail": "Model requested tool calls but the loop ended unexpectedly.",
                "context": "post-loop",
                "source": "orchestrator",
                "raw": "finish_reason=error but loop exited without further tool execution",
            }
        });
    }
    json!({ "finish_reason": last_finish, "branch": "passthrough" })
}

// ── _tool_assembly_prep.py pure helpers ────────────────────────────────────

pub fn project_dispatch_file_tools(payload: &Value) -> Value {
    let mut schemas = payload
        .get("schemas")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let read_paths: Vec<String> = payload
        .get("read_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let write_paths: Vec<String> = payload
        .get("write_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let suffix = format!(
        " Only explicit project-relative text files are authorized; no aliases, converters, external roots or content refs. Read prefixes: {}; write prefixes: {}",
        read_paths.join(", "),
        write_paths.join(", ")
    );

    for tool in &mut schemas {
        let Some(fn_obj) = tool
            .as_object_mut()
            .and_then(|t| t.get_mut("function"))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        let name = fn_obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let allowed: &[&str] = match name.as_str() {
            "read_files" => &["path", "start_line", "end_line", "reads"],
            "write_file" => &["path", "content", "description", "append"],
            "edit_file" => &["description", "edits"],
            _ => &[],
        };
        if let Some(params) = fn_obj.get_mut("parameters").and_then(Value::as_object_mut) {
            if let Some(props) = params.get("properties").and_then(Value::as_object) {
                let filtered: Map<String, Value> = props
                    .iter()
                    .filter(|(k, _)| allowed.contains(&k.as_str()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                params.insert("properties".into(), Value::Object(filtered));
            }
            params.insert("additionalProperties".into(), Value::Bool(false));
            params.remove("oneOf");
            params.remove("anyOf");
            params.remove("allOf");
            let req = match name.as_str() {
                "write_file" => json!(["path", "content"]),
                "edit_file" => json!(["edits"]),
                _ => json!([]),
            };
            params.insert("required".into(), req);
        }
        let mut desc = fn_obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name == "read_files" {
            desc.push_str(" Pass exactly one of path or reads.");
        }
        desc.push_str(&suffix);
        fn_obj.insert("description".into(), Value::String(desc));
    }
    Value::Array(schemas)
}

pub fn filter_dispatch_grant_tools(payload: &Value) -> Value {
    let allowed: HashSet<&str> = payload
        .get("allowed")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let unlisted: HashSet<&str> = payload
        .get("unlisted")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    fn extract_fn_name(v: &Value) -> &str {
        v.get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }
    let tool_list: Vec<Value> = payload
        .get("tool_list")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|t| {
                    let n = extract_fn_name(t);
                    allowed.contains(n) && !unlisted.contains(n)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let exec_catalog: Vec<Value> = payload
        .get("executable_catalog")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|t| allowed.contains(extract_fn_name(t)))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let required_direct: Vec<Value> = payload
        .get("required_direct")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|v| v.as_str().is_some_and(|n| allowed.contains(n)))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let mut maps_out = Map::new();
    if let Some(maps) = payload.get("maps").and_then(Value::as_object) {
        for (k, mv) in maps {
            let filtered: Map<String, Value> = mv
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter(|(n, _)| allowed.contains(n.as_str()))
                        .map(|(n, v)| (n.clone(), v.clone()))
                        .collect()
                })
                .unwrap_or_default();
            maps_out.insert(k.clone(), Value::Object(filtered));
        }
    }
    json!({
        "tool_list": tool_list,
        "executable_catalog": exec_catalog,
        "required_direct": required_direct,
        "maps": Value::Object(maps_out),
    })
}
