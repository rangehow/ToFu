//! Wave 3 pure-Rust domain operations across `handlers`, `manager`, and `llm_fallback`.

use serde_json::{json, Map, Value};

use crate::error::RpcError;

fn s(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(st)) => st.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(st)) => !st.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn fmt_commas_i64(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        #[allow(clippy::manual_is_multiple_of)]
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

// ── handlers/skills.py ──────────────────────────────────────────────────────

pub fn format_skill_install_result(result: &Value) -> String {
    let mem = result.get("memory").unwrap_or(&Value::Null);
    let mem_id = s(mem.get("id"));
    let mem_name = {
        let n = s(mem.get("name"));
        if n.is_empty() {
            mem_id.clone()
        } else {
            n
        }
    };
    let mem_scope = {
        let sc = s(mem.get("scope"));
        if sc.is_empty() {
            "global".to_string()
        } else {
            sc
        }
    };
    let registry = {
        let r = s(result.get("source_registry"));
        if r.is_empty() {
            "curated".to_string()
        } else {
            r
        }
    };
    [
        "Skill installed and verified.".to_string(),
        format!("id: {mem_id}"),
        format!("name: {mem_name}"),
        format!("scope: {mem_scope}"),
        format!("catalog_id: {}", s(result.get("catalog_id"))),
        format!("source_revision: {}", s(result.get("source_revision"))),
        format!("source_registry: {registry}"),
        format!("content_sha256: {}", s(result.get("content_sha256"))),
        "bundled_scripts_executed: false".to_string(),
    ]
    .join("\n")
}

pub fn skill_search_badge_and_receipt(matches: &[Value], online_status: &Value) -> Value {
    let online_ok_false = matches!(online_status.get("ok"), Some(Value::Bool(false)));
    let has_ver_err = truthy(online_status.get("verification_errors"));
    let degraded = online_ok_false || has_ver_err;
    let badge = if degraded {
        "⚠️ partial".to_string()
    } else if !matches.is_empty() {
        format!("🔎 {} matches", matches.len())
    } else {
        "🔎 no matches".to_string()
    };
    let installed = matches
        .iter()
        .filter(|m| truthy(m.get("installed")))
        .count();
    let catalog = matches.len().saturating_sub(installed);
    json!({
        "badge": badge,
        "receipt": {
            "trigger": "search",
            "status": "discovered",
            "installed_matches": installed,
            "catalog_matches": catalog,
        },
    })
}

// ── handlers/local_serve.py ─────────────────────────────────────────────────

pub fn format_local_serve_outcome(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let action = s(payload.get("action"));
    let instance_id = s(payload.get("instance_id"));
    let data = payload.get("data").unwrap_or(&Value::Null);
    let formatted_rows: Vec<String> = payload
        .get("formatted_rows")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();

    let (content, status) = match action.as_str() {
        "deploy_rejected" => (
            "部署已被拦截：这次调用没有对应的人工批准回执。请先向用户展示 local_serve_prepare 的方案并获得同意。"
                .to_string(),
            "rejected",
        ),
        "deploy_create_failed" => {
            let stage = {
                let st = s(data.get("stage"));
                if st.is_empty() { "?".to_string() } else { st }
            };
            let err = {
                let e = s(data.get("error"));
                if e.is_empty() {
                    "未知原因".to_string()
                } else {
                    e
                }
            };
            (format!("部署创建失败（{stage} 阶段）：{err}"), "error")
        }
        "deploy_start_failed" => (
            format!("部署启动失败：{}", s(data.get("error"))),
            "error",
        ),
        "deploy_started" => (
            format!(
                "部署已在后台开始。\n\
                 实例 ID：{instance_id}\n\
                 接下来会依次安装引擎、启动服务、等待就绪（OOM 时自动按兜底链降级重试），完成后自动注册为模型提供商。\n\
                 请用 local_serve_status 轮询该实例，直到状态变为 running（可用）或 failed（把日志尾部转述给用户）。"
            ),
            "done",
        ),
        "list" => {
            if formatted_rows.is_empty() {
                ("当前没有已知的本地托管部署。".to_string(), "done")
            } else {
                (
                    format!(
                        "本地托管部署（{} 个）：\n{}",
                        formatted_rows.len(),
                        formatted_rows.join("\n\n")
                    ),
                    "done",
                )
            }
        }
        "stop" => {
            if truthy(data.get("ok")) {
                (
                    format!("已停止实例 {instance_id}（部署保留，可随时重新启动）。"),
                    "done",
                )
            } else {
                let err = {
                    let e = s(data.get("error"));
                    if e.is_empty() {
                        "未知原因".to_string()
                    } else {
                        e
                    }
                };
                (format!("停止失败：{err}"), "error")
            }
        }
        "remove_rejected" => (
            "移除已被拦截：这次调用没有对应的人工批准回执。".to_string(),
            "rejected",
        ),
        "remove" => {
            if truthy(data.get("ok")) {
                (
                    format!(
                        "实例 {instance_id} 已移除：服务已停止，模型提供商已注销。引擎环境与模型文件保留在磁盘上未删除。"
                    ),
                    "done",
                )
            } else {
                let err = {
                    let e = s(data.get("error"));
                    if e.is_empty() {
                        "未知原因".to_string()
                    } else {
                        e
                    }
                };
                (format!("移除失败：{err}"), "error")
            }
        }
        _ => (format!("Unknown local_serve tool: {fn_name}"), "error"),
    };

    json!({"content": content, "status": status})
}

pub fn local_serve_content_is_ok(status: &str, content: &str) -> bool {
    const ERR_PREFIXES: &[&str] = &[
        "本地部署预检失败",
        "查询失败",
        "停止失败",
        "移除失败",
        "部署创建失败",
        "部署启动失败",
        "Unknown",
    ];
    status == "done" && !ERR_PREFIXES.iter().any(|p| content.starts_with(p))
}

// ── handlers/tool_gateway.py ────────────────────────────────────────────────

pub fn build_gateway_repair_audit_detail(tool: &str, model: &str, repair: &Value) -> Option<Value> {
    let obj = repair.as_object()?;
    let path = s(obj.get("path"));
    let mut detail = Map::new();
    detail.insert("tool".to_string(), Value::String(tool.to_string()));
    detail.insert("model".to_string(), Value::String(model.to_string()));
    detail.insert("path".to_string(), Value::String(path.clone()));
    detail.insert("kind".to_string(), Value::String(s(obj.get("kind"))));
    detail.insert(
        "confidence".to_string(),
        obj.get("confidence").cloned().unwrap_or(Value::Null),
    );
    if path == "$.name" {
        detail.insert(
            "attempted".to_string(),
            obj.get("before").cloned().unwrap_or(Value::Null),
        );
        detail.insert(
            "resolved".to_string(),
            obj.get("after").cloned().unwrap_or(Value::Null),
        );
    }
    Some(Value::Object(detail))
}

// ── handlers/project.py ─────────────────────────────────────────────────────

pub fn project_tool_postprocess_meta(payload: &Value) -> Value {
    let fn_name = s(payload.get("fn_name"));
    let mut meta = payload
        .get("meta")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let is_bg = truthy(payload.get("is_background_result"));
    if fn_name == "run_command" && is_bg {
        meta.remove("notRun");
        meta.remove("reason");
        meta.insert(
            "exitCode".to_string(),
            Value::String("background".to_string()),
        );
        meta.insert("timedOut".to_string(), Value::Bool(false));
        meta.insert("backgrounded".to_string(), Value::Bool(true));
        meta.insert("badge".to_string(), Value::String("background".to_string()));
        let cmd = s(payload.get("command"));
        meta.insert(
            "snippet".to_string(),
            Value::String(format!("$ {}", truncate_chars(&cmd, 120))),
        );
    }
    let mut append_text = String::new();
    if let Some(assets) = payload.get("response_assets") {
        if truthy(Some(assets)) {
            meta.insert("responseAssets".to_string(), assets.clone());
            if truthy(payload.get("tool_content_is_str")) {
                let encoded = serde_json::to_string(assets).unwrap_or_default();
                append_text.push_str("\nResponse assets: ");
                append_text.push_str(&encoded);
            }
        }
    }
    if fn_name == "run_command" {
        let bg_id = s(payload.get("background_command_id"));
        if !bg_id.is_empty() {
            meta.insert("backgroundCommandId".to_string(), Value::String(bg_id));
        }
        if truthy(payload.get("grep_search_intercepted")) {
            meta.insert("grepSearchIntercepted".to_string(), Value::Bool(true));
        }
        let journal_root = s(payload.get("journal_root"));
        if !journal_root.is_empty() {
            if let Some(changes) = payload
                .get("recorded_file_changes")
                .and_then(Value::as_array)
            {
                let matched: Vec<Value> = changes
                    .iter()
                    .filter(|c| s(c.get("basePath")) == journal_root)
                    .map(|c| {
                        json!({
                            "path": c.get("path").cloned().unwrap_or(Value::Null),
                            "action": c.get("action").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect();
                if !matched.is_empty() {
                    meta.insert("fileChanges".to_string(), Value::Array(matched));
                }
            }
        }
    }
    if truthy(payload.get("has_gate_skip")) {
        meta.insert(
            "badge".to_string(),
            Value::String("partial: read first".to_string()),
        );
        meta.insert(
            "refusal".to_string(),
            json!({
                "kind": "partial_read_first",
                "paths": payload.get("unread_paths").cloned().unwrap_or_else(|| json!([])),
                "skipped": payload.get("gate_skipped").cloned().unwrap_or(json!(0)),
                "proceeded": payload.get("proceeded").cloned().unwrap_or(json!(0)),
            }),
        );
    }
    if truthy(payload.get("has_fresh_skip")) {
        meta.insert(
            "badge".to_string(),
            Value::String("partial: stale".to_string()),
        );
        meta.insert(
            "refusal".to_string(),
            json!({
                "kind": "partial_stale",
                "paths": payload.get("stale_paths").cloned().unwrap_or_else(|| json!([])),
                "skipped": payload.get("fresh_skipped").cloned().unwrap_or(json!(0)),
                "proceeded": payload.get("proceeded").cloned().unwrap_or(json!(0)),
            }),
        );
    }
    if let Some(svgs) = payload.get("svg_renders").and_then(Value::as_array) {
        let uris: Vec<Value> = svgs
            .iter()
            .filter(|item| truthy(item.get("uri")))
            .cloned()
            .collect();
        if !uris.is_empty() {
            meta.insert("imageDataUris".to_string(), Value::Array(uris));
        }
    }
    let tool_content_is_str = truthy(payload.get("tool_content_is_str"));
    let mut prepend_text = String::new();
    if tool_content_is_str {
        let gate_note = s(payload.get("gate_skip_note"));
        let fresh_note = s(payload.get("fresh_skip_note"));
        if !gate_note.is_empty() {
            prepend_text.push_str(&gate_note);
            prepend_text.push_str("\n\n");
        }
        if !fresh_note.is_empty() {
            prepend_text.push_str(&fresh_note);
            prepend_text.push_str("\n\n");
        }
    }
    let write_failed = meta.get("writeOk") == Some(&Value::Bool(false));
    let mut post_append_text = String::new();
    if fn_name == "write_file" && write_failed {
        let inspection_action = s(payload.get("inspection_action"));
        if !inspection_action.is_empty() {
            post_append_text.push_str("\n\n");
            post_append_text.push_str(&inspection_action);
        }
    }
    let final_status = if write_failed { "error" } else { "done" };
    let is_write_tool = matches!(
        fn_name.as_str(),
        "write_file"
            | "edit_file"
            | "apply_diff"
            | "apply_diffs"
            | "insert_content"
            | "insert_contents"
    );
    let has_project_path = truthy(payload.get("has_project_path"));
    let should_schedule_file_signal = has_project_path
        && (is_write_tool || (fn_name == "run_command" && truthy(meta.get("fileChanges"))));
    json!({
        "meta": Value::Object(meta),
        "append_text": append_text,
        "prepend_text": prepend_text,
        "post_append_text": post_append_text,
        "final_status": final_status,
        "should_schedule_file_signal": should_schedule_file_signal,
    })
}

// ── handlers/code_exec.py ───────────────────────────────────────────────────

pub fn merge_progress_chunks(chunks: &[Value]) -> Value {
    let mut merged: Vec<Value> = Vec::new();
    let mut cur_stream: Option<String> = None;
    let mut cur_buf = String::new();
    for pair in chunks {
        let Some(arr) = pair.as_array() else {
            continue;
        };
        if arr.len() < 2 {
            continue;
        }
        let stream = s(arr.first());
        let text = s(arr.get(1));
        if cur_stream.as_deref() == Some(stream.as_str()) {
            cur_buf.push_str(&text);
        } else {
            if let Some(prev_stream) = cur_stream.take() {
                merged.push(json!([prev_stream, cur_buf]));
                cur_buf = String::new();
            }
            cur_stream = Some(stream);
            cur_buf.push_str(&text);
        }
    }
    if let Some(prev_stream) = cur_stream {
        merged.push(json!([prev_stream, cur_buf]));
    }
    Value::Array(merged)
}

pub fn compute_command_progress_timing(payload: &Value) -> Value {
    let Some(start) = payload.get("start").and_then(Value::as_f64) else {
        return json!({});
    };
    let Some(origin) = payload.get("origin").and_then(Value::as_f64) else {
        return json!({});
    };
    let Some(now) = payload.get("now").and_then(Value::as_f64) else {
        return json!({});
    };
    if start < origin || start > now {
        return json!({});
    }
    let mut timing = Map::new();
    let now_val = payload.get("now").cloned().unwrap_or(json!(now));
    let elapsed_val = if payload.get("now").and_then(Value::as_i64).is_some()
        && payload.get("start").and_then(Value::as_i64).is_some()
    {
        json!(
            payload.get("now").and_then(Value::as_i64).unwrap()
                - payload.get("start").and_then(Value::as_i64).unwrap()
        )
    } else {
        json!(now - start)
    };
    timing.insert("execTimingAtMs".to_string(), now_val);
    timing.insert("execElapsedMs".to_string(), elapsed_val);
    if let Some(deadline) = payload.get("deadline").and_then(Value::as_f64) {
        if deadline >= start {
            if let (Some(di), Some(ni)) = (
                payload.get("deadline").and_then(Value::as_i64),
                payload.get("now").and_then(Value::as_i64),
            ) {
                timing.insert("deadlineRemainingMs".to_string(), json!((di - ni).max(0)));
            } else {
                timing.insert(
                    "deadlineRemainingMs".to_string(),
                    json!((deadline - now).max(0.0)),
                );
            }
        }
    }
    Value::Object(timing)
}

// ── manager/_events.py & _stream.py ─────────────────────────────────────────

pub fn compute_event_envelope_defaults(payload: &Value) -> Value {
    let producer_task = s(payload.get("producer_task"));
    let producer_attempt = s(payload.get("producer_attempt"));
    let task_id = s(payload.get("task_id"));
    let attempt_id = s(payload.get("attempt_id"));
    let request_id = s(payload.get("request_id"));
    let event_type = s(payload.get("event_type"));
    let content_epoch = payload
        .get("content_epoch")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut defaults = Map::new();
    if (producer_task.is_empty() || producer_task == task_id)
        && (producer_attempt.is_empty() || producer_attempt == attempt_id)
    {
        defaults.insert("taskId".to_string(), Value::String(task_id));
        if !attempt_id.is_empty() {
            defaults.insert("attemptId".to_string(), Value::String(attempt_id));
        }
    }
    if !request_id.is_empty() {
        defaults.insert("requestId".to_string(), Value::String(request_id));
    }
    if event_type == "delta_reset" || event_type == "retry_reset" {
        defaults.insert("contentEpoch".to_string(), json!(content_epoch));
    }
    Value::Object(defaults)
}

pub fn build_model_request_start_fields(payload: &Value) -> Value {
    let mut fields = Map::new();
    fields.insert(
        "spanId".to_string(),
        Value::String(s(payload.get("span_id"))),
    );
    fields.insert(
        "requestLevel".to_string(),
        Value::String("logical".to_string()),
    );
    let model = {
        let m = s(payload.get("model"));
        if m.is_empty() {
            "?".to_string()
        } else {
            truncate_chars(&m, 160)
        }
    };
    fields.insert("model".to_string(), Value::String(model));
    fields.insert(
        "providerId".to_string(),
        Value::String(truncate_chars(&s(payload.get("provider_id")), 160)),
    );
    fields.insert(
        "requestTag".to_string(),
        Value::String(truncate_chars(&s(payload.get("tag")), 80)),
    );
    if let Some(rn) = payload.get("round_num").and_then(Value::as_i64) {
        fields.insert("roundNum".to_string(), json!(rn));
    }
    Value::Object(fields)
}

pub fn build_observer_isolation_receipt(payload: &Value) -> Value {
    json!({
        "contract": "tofu.provider-ingress-isolation/v1",
        "providerDispatches": payload.get("dispatches").and_then(Value::as_i64).unwrap_or(0),
        "deferredEvents": payload.get("deferred_events").and_then(Value::as_i64).unwrap_or(0),
        "deferredCheckpoints": payload.get("deferred_checkpoints").and_then(Value::as_i64).unwrap_or(0),
        "droppedEvents": payload.get("dropped_events").and_then(Value::as_i64).unwrap_or(0),
        "deliveryFailures": payload.get("delivery_failures").and_then(Value::as_i64).unwrap_or(0),
        "diagnosticFailures": payload.get("diagnostic_failures").and_then(Value::as_i64).unwrap_or(0),
        "flushIncomplete": truthy(payload.get("flush_incomplete")),
    })
}

pub fn build_waiting_model_phase(model: &str) -> Value {
    json!({
        "detail": format!("Sent to {model}, waiting for it to start replying…"),
        "detailKey": "stream.phase.waitingForModel",
        "detailArgs": {"model": model},
        "model": model,
    })
}

pub fn build_limit_learned_detail(
    kind: &str,
    model: &str,
    old_limit: i64,
    new_limit: i64,
) -> String {
    let new_s = fmt_commas_i64(new_limit);
    let old_s = fmt_commas_i64(old_limit);
    match kind {
        "context_expand" => format!(
            "⚙️ Auto-detected larger context window for {model}: {new_s} tokens (was {old_s})"
        ),
        "context_shrink" => format!(
            "⚙️ Auto-detected smaller context window for {model}: {new_s} tokens (was {old_s})"
        ),
        "max_tokens" => {
            format!("⚙️ Auto-detected model limit: {model} max_tokens={new_s} (was {old_s})")
        }
        _ => format!("⚙️ Auto-detected limit for {model}: {new_s} (was {old_s})"),
    }
}

// ── llm_fallback helpers ────────────────────────────────────────────────────

pub fn build_fallback_reason(kind: &str, detail: &str) -> String {
    let trimmed = detail.trim();
    if trimmed.is_empty() {
        kind.to_string()
    } else {
        format!("{kind}: {trimmed}")
    }
}

pub fn build_pool_rescue_stamps(
    existing_from: &str,
    original_model: &str,
    rescue_model: &str,
    rescue_from_model: &str,
    kind: &str,
    detail: &str,
) -> Value {
    let full_reason = build_fallback_reason(kind, detail);
    let reason = truncate_chars(&full_reason, 300);
    let fallback_from = if existing_from.is_empty() {
        original_model.to_string()
    } else {
        existing_from.to_string()
    };
    let emit_event = rescue_model != rescue_from_model;
    let audit_reason = format!("pool-rescue: {kind}: {}", truncate_chars(detail, 160));
    json!({
        "stamps": {
            "_fallback_from": fallback_from,
            "_fallback_model": rescue_model,
            "_fallback_reason": reason,
            "_fallback_kind": kind,
        },
        "emit_event": emit_event,
        "event_fields": {
            "fallbackModel": rescue_model,
            "fallbackFrom": rescue_from_model,
            "fallbackKind": "pool_rescue",
            "fallbackReason": reason,
        },
        "audit_reason": audit_reason,
    })
}

// ── conv_message_builder/_load.py ───────────────────────────────────────────

pub fn slice_branch_messages(raw_messages: &[Value], msg_idx: i64, branch_idx: i64) -> Value {
    if msg_idx < 0 || (msg_idx as usize) >= raw_messages.len() {
        return json!({"ok": false, "reason": "msg_idx_out_of_range"});
    }
    let m_idx = msg_idx as usize;
    let parent_msg = &raw_messages[m_idx];
    let branches = parent_msg
        .get("branches")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if branch_idx < 0 || (branch_idx as usize) >= branches.len() {
        return json!({"ok": false, "reason": "branch_idx_out_of_range", "branches_len": branches.len()});
    }
    let branch = &branches[branch_idx as usize];
    let branch_msgs = branch
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut context_end = m_idx;
    if parent_msg.get("role").and_then(Value::as_str) == Some("assistant") && m_idx > 0 {
        for j in (0..m_idx).rev() {
            if raw_messages[j].get("role").and_then(Value::as_str) == Some("user") {
                context_end = j;
            } else {
                break;
            }
        }
    }
    let mut trimmed_branch = branch_msgs;
    if let Some(last) = trimmed_branch.last() {
        if last.get("role").and_then(Value::as_str) == Some("assistant")
            && !truthy(last.get("content"))
            && !truthy(last.get("toolSummary"))
            && !truthy(last.get("toolRounds"))
        {
            trimmed_branch.pop();
        }
    }
    let mut combined = raw_messages[..context_end].to_vec();
    let trimmed_len = trimmed_branch.len();
    combined.extend(trimmed_branch);

    let title = s(branch.get("title"));
    let mut prefix = format!("[分支话题: {title}]");
    let parent_selection = s(branch.get("parentSelection"));
    if !parent_selection.is_empty() {
        let clipped = truncate_chars(&parent_selection, 2000);
        prefix.push_str(&format!("\n[选中的上下文]\n{clipped}\n[/选中的上下文]"));
    }
    json!({
        "ok": true,
        "combined": combined,
        "main_context_len": context_end,
        "branch_len": trimmed_len,
        "prefix": prefix,
    })
}

// ── RPC wrappers ────────────────────────────────────────────────────────────

pub fn rpc_format_skill_install_result(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(format_skill_install_result(
        payload.get("result").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_skill_search_badge_and_receipt(payload: &Value) -> Result<Value, RpcError> {
    let matches = payload
        .get("matches")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(skill_search_badge_and_receipt(
        &matches,
        payload.get("online_status").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_format_local_serve_outcome(payload: &Value) -> Result<Value, RpcError> {
    Ok(format_local_serve_outcome(payload))
}

pub fn rpc_local_serve_content_is_ok(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::Bool(local_serve_content_is_ok(
        &s(payload.get("status")),
        &s(payload.get("content")),
    )))
}

pub fn rpc_build_gateway_repair_audit_detail(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_gateway_repair_audit_detail(
        &s(payload.get("tool")),
        &s(payload.get("model")),
        payload.get("repair").unwrap_or(&Value::Null),
    )
    .unwrap_or(Value::Null))
}

pub fn rpc_project_tool_postprocess_meta(payload: &Value) -> Result<Value, RpcError> {
    Ok(project_tool_postprocess_meta(payload))
}

pub fn rpc_merge_progress_chunks(payload: &Value) -> Result<Value, RpcError> {
    let chunks = payload
        .get("chunks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(merge_progress_chunks(&chunks))
}

pub fn rpc_compute_command_progress_timing(payload: &Value) -> Result<Value, RpcError> {
    Ok(compute_command_progress_timing(payload))
}

pub fn rpc_compute_event_envelope_defaults(payload: &Value) -> Result<Value, RpcError> {
    Ok(compute_event_envelope_defaults(payload))
}

pub fn rpc_build_model_request_start_fields(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_model_request_start_fields(payload))
}

pub fn rpc_build_observer_isolation_receipt(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_observer_isolation_receipt(payload))
}

pub fn rpc_build_waiting_model_phase(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_waiting_model_phase(&s(payload.get("model"))))
}

pub fn rpc_build_limit_learned_detail(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(build_limit_learned_detail(
        &s(payload.get("kind")),
        &s(payload.get("model")),
        payload
            .get("old_limit")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("new_limit")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    )))
}

pub fn rpc_build_fallback_reason(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(build_fallback_reason(
        &s(payload.get("kind")),
        &s(payload.get("detail")),
    )))
}

pub fn rpc_build_pool_rescue_stamps(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_pool_rescue_stamps(
        &s(payload.get("existing_from")),
        &s(payload.get("original_model")),
        &s(payload.get("rescue_model")),
        &s(payload.get("rescue_from_model")),
        &s(payload.get("kind")),
        &s(payload.get("detail")),
    ))
}

pub fn rpc_slice_branch_messages(payload: &Value) -> Result<Value, RpcError> {
    let raw = payload
        .get("raw_messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let msg_idx = payload.get("msg_idx").and_then(Value::as_i64).unwrap_or(-1);
    let branch_idx = payload
        .get("branch_idx")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    Ok(slice_branch_messages(&raw, msg_idx, branch_idx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_and_local_serve_formatters() {
        let out = skill_search_badge_and_receipt(
            &[json!({"installed": true}), json!({"installed": false})],
            &json!({"ok": true}),
        );
        assert_eq!(out["badge"], "🔎 2 matches");
        assert_eq!(out["receipt"]["installed_matches"], 1);
        assert_eq!(out["receipt"]["catalog_matches"], 1);
        assert!(local_serve_content_is_ok("done", "ok"));
        assert!(!local_serve_content_is_ok("done", "停止失败：x"));
    }

    #[test]
    fn chunks_and_limit_formatting() {
        let merged = merge_progress_chunks(&[
            json!(["stdout", "a"]),
            json!(["stdout", "b"]),
            json!(["stderr", "c"]),
        ]);
        assert_eq!(merged, json!([["stdout", "ab"], ["stderr", "c"]]));
        assert_eq!(
            build_limit_learned_detail("context_expand", "m1", 128000, 200000),
            "⚙️ Auto-detected larger context window for m1: 200,000 tokens (was 128,000)"
        );
    }
}
