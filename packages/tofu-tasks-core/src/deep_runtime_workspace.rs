//! Deep second-pass pure-Rust ops for `runtime_and_workspace.*`:
//! - `external_runtime_bridge.py` (validation + bilingual copy, JSON-RPC frame builder/classifier, turn settlement)
//! - `background_commands.py` (envelope freeze, record init, unified registry queries, recovery classifier, signal guard, result envelope)
//! - `workspace_delivery.py` + `workspace_binding.py` (checkout output parser, isolation refusal selector, binding validator, batch arg router, command refusal folder, settle roots planner, worker runtime row filter, workspace binding apply/restore plans)

use std::collections::HashSet;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::native_runtime::{py_json_dumps, py_truthy, strict_i64};
use crate::runtime_and_workspace::{
    build_command_snapshot, check_external_runtime_interactive_only,
    external_runtime_error_envelope_spec, is_background_command_id, map_absolute_workspace_path,
    map_external_runtime_error, map_namespaced_workspace_path, parse_external_runtime,
};

const SETTLED_DELIVERY: &[&str] = &["queued", "not_applicable", "undeliverable"];

const BG_DIED_NOTE: &str = "server restart — the recorded process is no longer running and \
no exit receipt is available; partial output above. Completion \
and effects are unconfirmed. Inspect outputs and current state \
before repeating any operation; do not automatically replay writes. \
Continue independent work";

fn as_i64(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|u| u as i64))
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn as_f64(v: Option<&Value>, default: f64) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(default)
}

fn as_bool(v: Option<&Value>, default: bool) -> bool {
    v.and_then(Value::as_bool).unwrap_or(default)
}

fn ext_err(kind: &str, detail: impl Into<String>, hint: impl Into<String>) -> RpcError {
    let spec = external_runtime_error_envelope_spec(kind);
    let retryable = spec
        .get("retryable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    RpcError::external_runtime_error(detail, kind, retryable, hint)
}

// ── external_runtime_bridge.py ──────────────────────────────────────────────

fn validate_external_runtime_task(payload: &Value) -> RpcResult<Value> {
    let config = payload.get("config").unwrap_or(&Value::Null);
    let spec = parse_external_runtime(config);
    let Some(spec_obj) = spec.as_object() else {
        return Err(ext_err(
            "external_runtime_invalid",
            "Unsupported external runtime selection.",
            "",
        ));
    };

    let empty = Map::new();
    let cfg_obj = config.as_object().unwrap_or(&empty);
    let mut flags = Map::new();
    for key in [
        "autopilot",
        "flowDefinition",
        "flowBuiltin",
        "flowId",
        "activeFlow",
        "_coordinatorSource",
        "_projectDispatchAdmission",
        "_scheduledJob",
    ] {
        flags.insert(key.to_string(), Value::Bool(py_truthy(cfg_obj.get(key))));
    }
    let is_child = as_bool(payload.get("is_child"), false);
    let transient = as_bool(payload.get("transient"), false);
    if check_external_runtime_interactive_only(&flags, is_child, transient) {
        return Err(ext_err(
            "external_runtime_interactive_only",
            "Antigravity (本机 CLI) 仅支持交互式普通对话，不支持后台任务、工作流、Goal Mode 或子代理。",
            "请切换为标准对话模式，或改选模型路由中的 API 模型以运行 Goal Mode / 工作流。\n\
Antigravity local CLI supports interactive standard chat turns only. \
Switch to Standard mode or choose an API-routed model for Goal Mode, flows, or workers.",
        ));
    }

    let live_admin = as_bool(payload.get("live_admin"), false);
    let durable_grant = as_bool(payload.get("durable_grant"), false);
    if !(live_admin || durable_grant) {
        return Err(ext_err(
            "external_runtime_unsupported",
            "当前部署或账号不支持本机 Antigravity CLI 运行时。",
            "本机 Antigravity CLI 仅对私有个人部署的主账号开放。\n\
Local Antigravity CLI runtime is available only to the personal owner on a private host.",
        ));
    }

    if !as_bool(payload.get("has_verified_binding"), false) {
        return Err(ext_err(
            "external_runtime_not_connected",
            "Antigravity 订阅尚未连接或已断开，无法发送对话。",
            "请前往「设置 → 订阅登录 → Antigravity」完成连接与验证后重试。\n\
Open Settings → Subscription Login → Antigravity to connect and verify your local CLI.",
        ));
    }

    let model = cfg_obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if model.is_empty() {
        return Err(ext_err(
            "external_runtime_model_required",
            "未指定 Antigravity 模型 ID。",
            "请在输入框下方的模型选择器中重新选择一个 Antigravity 模型。",
        ));
    }

    Ok(json!({
        "runtime": spec_obj.get("runtime").cloned().unwrap_or(Value::Null),
        "subscription": spec_obj.get("subscription").cloned().unwrap_or(Value::Null),
        "model": model,
    }))
}

fn external_runtime_build_frame(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("build");
    if mode == "classify_line" {
        let raw_line = payload.get("line").and_then(Value::as_str).unwrap_or("");
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return Ok(json!({"kind": "empty"}));
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                let in_turn = as_bool(payload.get("in_turn"), false);
                let msg = if in_turn {
                    "Antigravity 运行时输出了无效的事件帧。"
                } else {
                    "Antigravity 运行时返回了无效的 JSON 帧。"
                };
                return Err(ext_err("external_runtime_protocol_error", msg, ""));
            }
        };
        let Some(frame) = parsed.as_object() else {
            return Ok(json!({"kind": "ignore"}));
        };
        let in_turn = as_bool(payload.get("in_turn"), false);
        if in_turn && frame.contains_key("event") {
            let Some(ev) = frame.get("event").and_then(Value::as_object) else {
                return Ok(json!({"kind": "ignore"}));
            };
            let ev_kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
            let empty_p = Map::new();
            let ev_payload = ev
                .get("payload")
                .and_then(Value::as_object)
                .unwrap_or(&empty_p);
            match ev_kind {
                "item.agent_message.delta" => {
                    if let Some(chunk) = ev_payload.get("text").and_then(Value::as_str) {
                        if !chunk.is_empty() {
                            return Ok(json!({"kind": "delta", "text": chunk}));
                        }
                    }
                    return Ok(json!({"kind": "ignore"}));
                }
                "item.reasoning" => {
                    if let Some(chunk) = ev_payload.get("text").and_then(Value::as_str) {
                        if !chunk.is_empty() {
                            return Ok(json!({"kind": "reasoning", "text": chunk}));
                        }
                    }
                    return Ok(json!({"kind": "ignore"}));
                }
                "item.tool_call" => {
                    let title = ev_payload
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let status = ev_payload
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let mut detail = if !title.is_empty() {
                        format!("Antigravity · {title}")
                    } else {
                        "Antigravity · 运行工具".to_string()
                    };
                    if !status.is_empty() {
                        detail = format!("{detail} ({status})");
                    }
                    return Ok(json!({
                        "kind": "tool_call",
                        "detail": detail,
                        "payload": Value::Object(ev_payload.clone()),
                    }));
                }
                _ => return Ok(json!({"kind": "ignore"})),
            }
        }
        let expected_id = payload.get("expected_id");
        if expected_id.is_some() && frame.get("id") == expected_id {
            if let Some(err_val) = frame.get("error") {
                let empty_e = Map::new();
                let err = err_val.as_object().unwrap_or(&empty_e);
                let err_kind = err.get("kind").and_then(Value::as_str).unwrap_or("");
                let err_msg = err.get("message").and_then(Value::as_str).unwrap_or("");
                let mapped = map_external_runtime_error(err_kind, err_msg);
                let should_close = matches!(
                    err_kind,
                    "runtime_auth_required" | "runtime_unavailable" | "runtime_protocol_error"
                );
                return Ok(json!({
                    "kind": "response_error",
                    "should_close": should_close,
                    "error": mapped,
                }));
            }
            return Ok(json!({
                "kind": "response_ok",
                "frame": Value::Object(frame.clone()),
            }));
        }
        return Ok(json!({"kind": "ignore"}));
    }

    // mode == "build"
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let req_id = as_i64(payload.get("id"), 1);
    let runtime_instance_id = payload
        .get("runtime_instance_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let frame = match method {
        "shutdown" => json!({"id": req_id, "method": "shutdown", "params": {}}),
        "request_cancel" => json!({
            "id": req_id,
            "method": "request_cancel",
            "params": {"runtime_instance_id": runtime_instance_id},
        }),
        "probe" => json!({
            "id": req_id,
            "method": "probe",
            "params": {
                "binding": {
                    "runtime_instance_id": runtime_instance_id,
                    "driver": "acp",
                    "environment_id": "local",
                    "executable": payload.get("executable").and_then(Value::as_str).unwrap_or(""),
                    "cwd": payload.get("cwd").and_then(Value::as_str).unwrap_or(""),
                    "options": payload.get("options").cloned().unwrap_or(json!({})),
                }
            }
        }),
        "resume" => json!({
            "id": req_id,
            "method": "resume",
            "params": {
                "runtime_instance_id": runtime_instance_id,
                "session": payload.get("session").cloned().unwrap_or(Value::Null),
            }
        }),
        "open" => {
            let conv_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("chat");
            let mut params = Map::new();
            params.insert(
                "runtime_instance_id".to_string(),
                Value::String(runtime_instance_id.to_string()),
            );
            params.insert(
                "conversation_id".to_string(),
                Value::String(conv_id.to_string()),
            );
            params.insert(
                "owner_id".to_string(),
                Value::String(
                    payload
                        .get("owner_id")
                        .and_then(Value::as_str)
                        .unwrap_or("0")
                        .to_string(),
                ),
            );
            params.insert(
                "workspace".to_string(),
                Value::String(
                    payload
                        .get("workspace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
            );
            let sys_prompt = payload
                .get("system_prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !sys_prompt.is_empty() {
                params.insert(
                    "system_prompt".to_string(),
                    Value::String(sys_prompt.to_string()),
                );
            }
            if let Some(h) = payload.get("handoff") {
                if !h.is_null() {
                    params.insert("handoff".to_string(), h.clone());
                }
            }
            json!({"id": req_id, "method": "open", "params": Value::Object(params)})
        }
        "run_turn" => {
            let conv_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("chat");
            let owner_id = payload
                .get("owner_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("local");
            json!({
                "id": req_id,
                "method": "run_turn",
                "params": {
                    "runtime_instance_id": runtime_instance_id,
                    "session": payload.get("session").cloned().unwrap_or(Value::Null),
                    "purpose": "agent_turn",
                    "owner_id": owner_id,
                    "conversation_id": conv_id,
                    "request": {
                        "text": payload.get("prompt_text").and_then(Value::as_str).unwrap_or(""),
                        "model": payload.get("model").and_then(Value::as_str).unwrap_or(""),
                        "approval_policy": "never",
                    }
                }
            })
        }
        _ => {
            return Err(RpcError::value_error(format!(
                "unknown external runtime frame method: {method}"
            )))
        }
    };
    let line = format!("{}\n", py_json_dumps(&frame, false, false, false)?);
    Ok(json!({"frame": frame, "line": line}))
}

fn settle_external_runtime_turn(payload: &Value) -> RpcResult<Value> {
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    let task_aborted = as_bool(payload.get("task_aborted"), false);
    let mut content = payload
        .get("task_content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let thinking = payload
        .get("task_thinking")
        .and_then(Value::as_str)
        .unwrap_or("");

    let build_msg = |c: &str, t: &str| -> Value {
        let mut msg = Map::new();
        msg.insert("role".to_string(), Value::String("assistant".to_string()));
        msg.insert("content".to_string(), Value::String(c.to_string()));
        if !t.is_empty() {
            msg.insert(
                "reasoning_content".to_string(),
                Value::String(t.to_string()),
            );
        }
        Value::Object(msg)
    };

    if status == "cancelled" || task_aborted {
        return Ok(json!({
            "aborted": true,
            "append_final_text": Value::Null,
            "assistant_msg": build_msg(&content, thinking),
            "last_finish_reason": "aborted",
            "exit_reason": "user_abort",
        }));
    }

    if status != "completed" {
        let err_msg = payload
            .get("result_error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let s = if status.is_empty() { "unknown" } else { status };
                format!("status={s}")
            });
        return Err(ext_err(
            "external_runtime_turn_failed",
            format!("Antigravity 未能完成本轮回复：{err_msg}"),
            "可重新发送或切换到其他模型。",
        ));
    }

    let final_text = payload
        .get("result_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let append_final_text = if !final_text.is_empty() && content.is_empty() {
        content = final_text.to_string();
        Value::String(final_text.to_string())
    } else {
        Value::Null
    };
    Ok(json!({
        "aborted": false,
        "append_final_text": append_final_text,
        "assistant_msg": build_msg(&content, thinking),
        "last_finish_reason": "stop",
        "exit_reason": "end_turn",
    }))
}

// ── background_commands.py ──────────────────────────────────────────────────

fn bg_freeze_completion_envelope(payload: &Value) -> RpcResult<Value> {
    let command_id = payload
        .get("command_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let user_id = payload.get("user_id").cloned().unwrap_or(Value::Null);
    let max_frame_bytes = as_i64(payload.get("max_frame_bytes"), 4 * 1024 * 1024) as usize;

    if payload.get("has_entry") == Some(&Value::Bool(true)) {
        let entry_conv = payload.get("entry_conv_id").and_then(Value::as_str);
        let entry_user = payload.get("entry_user_id");
        if entry_conv != Some(conv_id) || entry_user != Some(&user_id) {
            return Err(RpcError::value_error("background completion owner differs"));
        }
    }

    let existing_encoded = payload.get("existing_encoded").and_then(Value::as_str);
    let (encoded, needs_persist) = if let Some(enc) = existing_encoded {
        (enc.to_string(), false)
    } else {
        let proposed = json!({
            "command_id": command_id,
            "conv_id": conv_id,
            "user_id": user_id,
            "message": payload.get("message").cloned().unwrap_or(json!({})),
            "config": payload.get("config").cloned().unwrap_or(json!({})),
        });
        let enc = py_json_dumps(&proposed, false, false, true)?;
        if enc.len() > max_frame_bytes {
            return Err(RpcError::custom(
                "StorageError",
                "Background completion envelope exceeds frame bound",
            )
            .with_code("database_resource_exhausted"));
        }
        (enc, true)
    };

    if encoded.len() > max_frame_bytes {
        return Err(RpcError::custom(
            "StorageError",
            "Background completion envelope exceeds frame bound",
        )
        .with_code("database_resource_exhausted"));
    }
    let frozen: Value = serde_json::from_str(&encoded)
        .map_err(|e| RpcError::value_error(format!("invalid frozen envelope json: {e}")))?;
    let Some(obj) = frozen.as_object() else {
        return Err(RpcError::value_error(
            "background completion envelope identity differs",
        ));
    };
    if obj.get("command_id").and_then(Value::as_str) != Some(command_id)
        || obj.get("conv_id").and_then(Value::as_str) != Some(conv_id)
        || obj.get("user_id") != Some(&user_id)
    {
        return Err(RpcError::value_error(
            "background completion envelope identity differs",
        ));
    }

    Ok(json!({
        "encoded": encoded,
        "frozen": frozen,
        "needs_persist": needs_persist,
    }))
}

fn bg_init_command_record(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("start");
    let command_id = payload
        .get("command_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let command = payload.get("command").and_then(Value::as_str).unwrap_or("");
    let started_at = as_f64(payload.get("started_at"), 0.0);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let origin_conv_id = payload
        .get("origin_conv_id")
        .and_then(Value::as_str)
        .unwrap_or(conv_id);
    let user_id = payload.get("user_id").cloned().unwrap_or(Value::Null);
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");

    let delivery_status = match mode {
        "handoff" => {
            if !conv_id.is_empty() {
                "pending"
            } else {
                "not_applicable"
            }
        }
        "reattach" => {
            if !conv_id.is_empty() && !user_id.is_null() {
                "pending"
            } else {
                "not_applicable"
            }
        }
        _ => {
            if !conv_id.is_empty() && py_truthy(Some(&user_id)) {
                "pending"
            } else {
                "not_applicable"
            }
        }
    };

    let state = json!({
        "command": command,
        "result": Value::Null,
        "error": Value::Null,
        "finished": false,
        "started_at": started_at,
        "finished_at": Value::Null,
        "delivery_status": delivery_status,
    });

    if mode == "reattach" {
        let reattach_tid = if task_id.is_empty() {
            format!("reattach-{command_id}")
        } else {
            task_id.to_string()
        };
        let task = json!({
            "id": reattach_tid,
            "convId": conv_id,
            "_userId": user_id,
            "aborted": false,
            "_background_isolated": true,
            "_background_detached": true,
        });
        return Ok(json!({
            "state": state,
            "task": task,
            "launch_task_id": task_id,
            "conv_id": conv_id,
            "origin_conv_id": origin_conv_id,
        }));
    }

    let record = json!({
        "command_id": command_id,
        "command": command,
        "task_id": task_id,
        "conv_id": conv_id,
        "origin_conv_id": origin_conv_id,
        "user_id": user_id,
        "delivery_config": payload.get("delivery_config").cloned().unwrap_or(json!({})),
        "credentials": payload.get("credentials").cloned().unwrap_or(Value::Null),
        "started_at": started_at,
        "pid": Value::Null,
        "pgid": Value::Null,
        "pid_starttime": Value::Null,
    });

    Ok(json!({
        "state": state,
        "record": record,
    }))
}

fn bg_query_registry_snapshot(payload: &Value) -> RpcResult<Value> {
    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let user_id = payload.get("user_id");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let task_id = payload.get("task_id").and_then(Value::as_str);

    let owned = |e: &Map<String, Value>| -> bool { e.get("user_id") == user_id };
    fn effective_launch_tid(e: &Map<String, Value>) -> &str {
        e.get("launch_task_id")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    match query {
        "conversation_results_complete" => {
            if as_bool(payload.get("recovery_blocked"), false) {
                return Ok(Value::Bool(false));
            }
            let complete = entries.iter().all(|item| {
                let Some(e) = item.as_object() else {
                    return true;
                };
                if e.get("conv_id").and_then(Value::as_str) != Some(conv_id) || !owned(e) {
                    return true;
                }
                let done = as_bool(e.get("done"), false);
                let ds = e
                    .get("delivery_status")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                done && SETTLED_DELIVERY.contains(&ds)
            });
            Ok(Value::Bool(complete))
        }
        "conversation_has_known_commands" => {
            if as_bool(payload.get("in_incomplete"), false) {
                return Ok(Value::Bool(true));
            }
            let found = entries.iter().any(|item| {
                item.as_object().is_some_and(|e| {
                    e.get("conv_id").and_then(Value::as_str) == Some(conv_id) && owned(e)
                })
            });
            Ok(Value::Bool(found))
        }
        "task_has_running_commands" => {
            if as_bool(payload.get("recovery_blocked"), false) {
                return Ok(Value::Bool(true));
            }
            let tid = task_id.unwrap_or("");
            let running = entries.iter().any(|item| {
                item.as_object().is_some_and(|e| {
                    owned(e)
                        && e.get("task_id").and_then(Value::as_str).unwrap_or("") == tid
                        && !as_bool(e.get("done"), false)
                })
            });
            Ok(Value::Bool(running))
        }
        "run_completions" => {
            let tid = task_id.unwrap_or("");
            let excluding: HashSet<&str> = payload
                .get("excluding")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut matched: Vec<(f64, String, String, String)> = Vec::new();
            for item in entries {
                let Some(e) = item.as_object() else {
                    continue;
                };
                let cid = e.get("command_id").and_then(Value::as_str).unwrap_or("");
                if excluding.contains(cid) {
                    continue;
                }
                if !tid.is_empty()
                    && effective_launch_tid(e) == tid
                    && owned(e)
                    && as_bool(e.get("done"), false)
                    && e.get("delivery_status").and_then(Value::as_str) == Some("not_applicable")
                    && !as_bool(e.get("run_result_seen"), false)
                {
                    let fin_at = as_f64(e.get("finished_at"), 0.0);
                    let cmd = e
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let res = e
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    matched.push((fin_at, cid.to_string(), cmd, res));
                }
            }
            matched.sort_by(|a, b| {
                a.0.partial_cmp(&b.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.1.cmp(&b.1))
            });
            let items: Vec<Value> = matched
                .into_iter()
                .map(|(_, cid, cmd, res)| {
                    json!({
                        "command_id": cid,
                        "command": cmd,
                        "result": res,
                    })
                })
                .collect();
            Ok(json!({
                "has_any": !items.is_empty(),
                "items": items,
            }))
        }
        "list_commands" => {
            let now = as_f64(payload.get("now"), 0.0);
            let mut out: Vec<Value> = Vec::new();
            for item in entries {
                let Some(e) = item.as_object() else {
                    continue;
                };
                if !owned(e) {
                    continue;
                }
                if let Some(tid) = task_id {
                    if effective_launch_tid(e) != tid {
                        continue;
                    }
                }
                let cid = e.get("command_id").and_then(Value::as_str).unwrap_or("");
                let empty_st = Map::new();
                let st = e
                    .get("state")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_st);
                let mut snap = build_command_snapshot(
                    cid,
                    st,
                    e.get("origin_conv_id")
                        .or_else(|| e.get("conv_id"))
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    effective_launch_tid(e),
                    as_bool(e.get("done"), false),
                    now,
                );
                if let Some(obj) = snap.as_object_mut() {
                    obj.remove("result");
                    obj.remove("error");
                }
                out.push(snap);
            }
            Ok(Value::Array(out))
        }
        "task_effect_snapshot" => {
            let Some(tid) = task_id.filter(|s| !s.is_empty()) else {
                return Err(RpcError::value_error(
                    "background effect snapshot requires a task identity",
                ));
            };
            let mut commands: Vec<(String, &'static str)> = Vec::new();
            for item in entries {
                let Some(e) = item.as_object() else {
                    continue;
                };
                if owned(e) && effective_launch_tid(e) == tid {
                    let cid = e
                        .get("command_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let st = if as_bool(e.get("done"), false) {
                        "completed"
                    } else {
                        "running"
                    };
                    commands.push((cid, st));
                }
            }
            commands.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(json!({
                "recovery_pending": as_bool(payload.get("recovery_pending"), false),
                "commands": commands
                    .into_iter()
                    .map(|(cid, st)| json!({"command_id": cid, "status": st}))
                    .collect::<Vec<_>>(),
            }))
        }
        "due_retry_deliveries" => {
            let now_mono = as_f64(payload.get("now_mono"), 0.0);
            let mut due: Vec<(f64, String)> = Vec::new();
            for item in entries {
                let Some(e) = item.as_object() else {
                    continue;
                };
                let retry_at = as_f64(e.get("delivery_retry_at"), 0.0);
                if as_bool(e.get("done"), false)
                    && e.get("delivery_status").and_then(Value::as_str) == Some("failed")
                    && !as_bool(e.get("delivery_inflight"), false)
                    && py_truthy(e.get("conv_id"))
                    && e.get("user_id").is_some_and(|v| !v.is_null())
                    && retry_at <= now_mono
                {
                    let cid = e
                        .get("command_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    due.push((retry_at, cid));
                }
            }
            due.sort_by(|a, b| {
                a.0.partial_cmp(&b.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.1.cmp(&b.1))
            });
            Ok(json!(due
                .into_iter()
                .map(|(_, cid)| cid)
                .collect::<Vec<_>>()))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown bg_query_registry_snapshot query: {query}"
        ))),
    }
}

fn bg_classify_recovery_record(payload: &Value) -> RpcResult<Value> {
    let record = payload.get("record").and_then(Value::as_object);
    let record_file_exists = as_bool(payload.get("record_file_exists"), false);
    if record.is_none() {
        if !record_file_exists {
            return Ok(json!({"action": "skip_orphan_dir", "scan_failed": false}));
        }
        return Ok(json!({"action": "unreadable_metadata", "scan_failed": true}));
    }
    let rec = record.unwrap();
    let identity = match (
        rec.get("conv_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty()),
        rec.get("user_id").filter(|v| !v.is_null()),
    ) {
        (Some(cid), Some(uid)) => {
            let uid_int = match uid {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            };
            uid_int.map(|u| json!([u, cid]))
        }
        _ => None,
    };

    let has_exit = as_bool(payload.get("has_exit_code"), false);
    let pid_alive = as_bool(payload.get("pid_alive"), false);
    let action = if has_exit {
        "deliver_exited"
    } else if pid_alive {
        "reattach"
    } else {
        "deliver_died"
    };
    Ok(json!({
        "action": action,
        "identity": identity.unwrap_or(Value::Null),
        "died_note": BG_DIED_NOTE,
    }))
}

fn bg_validate_signal_guard(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("kill");
    if mode == "recorded_match" {
        let cmd_id = payload.get("command_id").unwrap_or(&Value::Null);
        let user_id = payload.get("user_id").unwrap_or(&Value::Null);
        let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
        if !is_background_command_id(cmd_id) || user_id.is_null() || conv_id.is_empty() {
            return Ok(json!({"matched": false}));
        }
        let rec = payload.get("record").and_then(Value::as_object);
        let matched = rec.is_some_and(|r| {
            r.get("command_id") == Some(cmd_id)
                && r.get("user_id") == Some(user_id)
                && r.get("conv_id").and_then(Value::as_str) == Some(conv_id)
        });
        return Ok(json!({"matched": matched}));
    }
    if mode == "reattach_pgid" {
        let pgid_val = payload.get("pgid");
        let self_pgrp = as_i64(payload.get("self_pgrp"), -1);
        let pgid = strict_i64(pgid_val);
        if pgid.is_none_or(|g| g <= 1 || g == self_pgrp) {
            return Err(RpcError::value_error(
                "Cannot reattach an unverified process-group record",
            ));
        }
        return Ok(json!({"pgid": pgid.unwrap()}));
    }

    // mode == "kill"
    let is_linux = as_bool(payload.get("is_linux"), true);
    let token = payload.get("pid_starttime").and_then(Value::as_str);
    if is_linux && token.is_none_or(|t| t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit())) {
        return Ok(json!({"allowed": false}));
    }
    if !as_bool(payload.get("pid_alive"), false) {
        return Ok(json!({"allowed": false}));
    }
    let pgid = match payload.get("pgid") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    let self_pgrp = as_i64(payload.get("self_pgrp"), -1);
    let actual_pgid = payload.get("actual_pgid").and_then(Value::as_i64);
    let allowed = pgid.is_some_and(|g| g > 1 && g != self_pgrp && actual_pgid == Some(g));
    Ok(json!({"allowed": allowed, "pgid": pgid}))
}

fn bg_build_result_envelope(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("moved");
    match mode {
        "moved" => {
            let cmd = payload.get("command").and_then(Value::as_str).unwrap_or("");
            let cid = payload
                .get("command_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let guidance = payload
                .get("guidance")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(format!(
                "$ {cmd}\n\n[Command moved to background: {cid}. {guidance}]"
            )))
        }
        "worker_error" => {
            let cmd = payload.get("command").and_then(Value::as_str).unwrap_or("");
            let err_type = payload
                .get("error_type")
                .and_then(Value::as_str)
                .unwrap_or("Exception");
            let err_msg = payload
                .get("error_msg")
                .and_then(Value::as_str)
                .unwrap_or("");
            let error = format!("{err_type}: {err_msg}");
            let result =
                format!("$ {cmd}\n\nBackground execution failed with {error}\n[exit code: -1]");
            Ok(json!({"error": error, "result": result}))
        }
        "merge_runner_stderr" => {
            let stderr = payload.get("stderr").and_then(Value::as_str).unwrap_or("");
            let diagnostics = payload
                .get("diagnostics")
                .and_then(Value::as_str)
                .unwrap_or("");
            let trimmed = stderr.trim_end_matches('\n');
            let merged = match (trimmed.is_empty(), diagnostics.is_empty()) {
                (true, true) => String::new(),
                (true, false) => diagnostics.to_string(),
                (false, true) => trimmed.to_string(),
                (false, false) => format!("{trimmed}\n{diagnostics}"),
            };
            Ok(Value::String(merged))
        }
        "died_note" => Ok(Value::String(BG_DIED_NOTE.to_string())),
        _ => Err(RpcError::value_error(format!(
            "unknown bg_build_result_envelope mode: {mode}"
        ))),
    }
}

// ── workspace_delivery.py + workspace_binding.py ────────────────────────────

fn workspace_parse_checkout_output(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("rev_parse");
    let returncode = as_i64(payload.get("returncode"), 0);
    let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = payload.get("stderr").and_then(Value::as_str).unwrap_or("");

    if phase == "rev_parse" {
        let root = payload.get("root").and_then(Value::as_str).unwrap_or("");
        if returncode != 0 {
            let raw_detail = if !stderr.is_empty() { stderr } else { stdout };
            let detail: String = raw_detail.trim().chars().take(800).collect();
            return Err(RpcError::workspace_binding_error(format!(
                "Cannot identify workspace repository at {root}: {detail}"
            )));
        }
        let values: Vec<&str> = stdout.trim().lines().collect();
        if values.len() != 2 || values.iter().any(|v| v.is_empty()) {
            return Err(RpcError::workspace_binding_error(
                "Incomplete workspace repository identity",
            ));
        }
        return Ok(json!({
            "is_bare": values[0],
            "raw_common_dir": values[1],
        }));
    }

    if phase == "verify_common" {
        let is_bare = payload.get("is_bare").and_then(Value::as_str).unwrap_or("");
        let common = payload.get("common").and_then(Value::as_str).unwrap_or("");
        let expected_common = payload
            .get("expected_common")
            .and_then(Value::as_str)
            .unwrap_or("");
        let common_name = Path::new(common)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if is_bare != "false" || common_name != ".git" {
            return Err(RpcError::workspace_binding_error(
                "Unsupported canonical Git directory layout",
            ));
        }
        if common != expected_common {
            return Err(RpcError::workspace_binding_error(
                "Workspace repository identity changed during inspection",
            ));
        }
        return Ok(json!({"ok": true}));
    }

    // phase == "core_worktree"
    if returncode == 0 {
        let paths: Vec<&str> = stdout.lines().collect();
        if paths.len() != 1 || paths[0].is_empty() || !stderr.trim().is_empty() {
            return Err(RpcError::workspace_binding_error(
                "Incomplete configured workspace identity",
            ));
        }
        return Ok(json!({"configured_worktree": paths[0]}));
    }
    if returncode != 1 || !stdout.is_empty() || !stderr.is_empty() {
        let raw_detail = if !stderr.is_empty() { stderr } else { stdout };
        let detail: String = raw_detail.trim().chars().take(800).collect();
        return Err(RpcError::workspace_binding_error(format!(
            "Cannot read configured Git workspace identity: {detail}"
        )));
    }
    Ok(json!({"configured_worktree": Value::Null}))
}

fn workspace_select_isolated_refusal(payload: &Value) -> RpcResult<Value> {
    let project_path = payload
        .get("project_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let local = payload.get("local").and_then(Value::as_str).unwrap_or("");
    let source = payload.get("source").and_then(Value::as_array);
    let has_commit = as_bool(payload.get("has_commit"), false);

    let (code, detail_arg): (&str, &str) = match source {
        None => ("concurrent_repository", ""),
        Some(pair) if pair.len() == 2 => {
            let toplevel = pair[0].as_str().unwrap_or("");
            let canonical = pair[1].as_str().unwrap_or("");
            if toplevel != canonical {
                ("linked_worktree", canonical)
            } else if local != toplevel {
                ("inside_other_repository", toplevel)
            } else if !has_commit {
                ("no_commits", toplevel)
            } else {
                return Ok(Value::Null);
            }
        }
        _ => ("concurrent_repository", ""),
    };

    Ok(
        crate::execution_and_rounds::build_isolation_refusal_payload(
            code,
            project_path,
            detail_arg,
        ),
    )
}

fn workspace_validate_binding(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("actual");
    match phase {
        "pre_lookup" => {
            if as_bool(payload.get("in_forbidden_root"), false)
                || !as_bool(payload.get("has_source"), false)
                || as_bool(payload.get("path_is_readonly"), false)
            {
                return Ok(json!({"skip": true}));
            }
            if as_bool(payload.get("canonical_is_readonly"), false) {
                return Err(RpcError::workspace_binding_error(
                    "Writable sub-root requires isolation from readonly canonical checkout",
                ));
            }
            Ok(json!({"skip": false}))
        }
        "unregistered" => {
            let source_top = payload.get("source_toplevel").and_then(Value::as_str);
            let source_canon = payload.get("source_canonical").and_then(Value::as_str);
            if source_top != source_canon {
                return Err(RpcError::workspace_binding_error(
                    "Linked workspace was not registered",
                ));
            }
            let create = as_bool(payload.get("create"), false);
            Ok(json!({"should_create": create}))
        }
        "actual" => {
            if as_bool(payload.get("workspace_is_readonly"), false) {
                return Err(RpcError::workspace_binding_error(
                    "Registered workspace is readonly; writable execution refused",
                ));
            }
            let workspace = payload
                .get("workspace")
                .and_then(Value::as_str)
                .unwrap_or("");
            let source_top = payload
                .get("source_toplevel")
                .and_then(Value::as_str)
                .unwrap_or("");
            let source_canon = payload
                .get("source_canonical")
                .and_then(Value::as_str)
                .unwrap_or("");
            let actual = payload.get("actual").and_then(Value::as_array);
            let Some(act) = actual.filter(|a| a.len() == 2) else {
                return Err(RpcError::workspace_binding_error(
                    "Registered workspace is missing or mismatched",
                ));
            };
            let act_top = act[0].as_str().unwrap_or("");
            let act_canon = act[1].as_str().unwrap_or("");
            if act_top != workspace || act_canon != source_canon || act_top == act_canon {
                return Err(RpcError::workspace_binding_error(
                    "Registered workspace is missing or mismatched",
                ));
            }
            if source_top != source_canon && source_top != act_top {
                return Err(RpcError::workspace_binding_error(
                    "Task already owns a different linked workspace",
                ));
            }
            Ok(json!({"ok": true}))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown workspace_validate_binding phase: {phase}"
        ))),
    }
}

fn workspace_route_project_tool_args(payload: &Value) -> RpcResult<Value> {
    let empty_obj = Map::new();
    let arguments = payload
        .get("arguments")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if rows.is_empty() {
        return Ok(Value::Object(arguments.clone()));
    }
    let forbidden: HashSet<String> = payload
        .get("forbidden_roots")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let roots = payload
        .get("roots")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let resolved_map = payload
        .get("resolved_paths")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let runtime_relative_map = payload
        .get("runtime_relative_paths")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);

    let map_val = |val: &Value| -> RpcResult<Value> {
        let Some(raw) = val.as_str() else {
            return Ok(val.clone());
        };
        let s = raw.strip_prefix("file://").unwrap_or(raw);
        if !s.starts_with('/') && !s.starts_with('~') {
            if !s.contains(':') {
                if let Some(rt) = runtime_relative_map.get(s).and_then(Value::as_str) {
                    return Ok(Value::String(rt.to_string()));
                }
                return Ok(Value::String(s.to_string()));
            }
            return Ok(Value::String(map_namespaced_workspace_path(
                s, roots, rows, &forbidden,
            )?));
        }
        let resolved_target = resolved_map.get(s).and_then(Value::as_str).unwrap_or(s);
        Ok(Value::String(map_absolute_workspace_path(
            s,
            resolved_target,
            rows,
            &forbidden,
        )))
    };

    let mut result = arguments.clone();
    if let Some(p) = result.get("path").cloned() {
        result.insert("path".to_string(), map_val(&p)?);
    }
    for key in ["reads", "edits", "searches"] {
        if let Some(arr) = result.get(key).and_then(Value::as_array).cloned() {
            let mut mapped_arr: Vec<Value> = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(mut obj) = item.as_object().cloned() {
                    if let Some(p) = obj.get("path").cloned() {
                        obj.insert("path".to_string(), map_val(&p)?);
                    }
                    mapped_arr.push(Value::Object(obj));
                } else {
                    mapped_arr.push(item);
                }
            }
            result.insert(key.to_string(), Value::Array(mapped_arr));
        }
    }
    Ok(Value::Object(result))
}

fn workspace_fold_command_refusal(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("refusal");
    match mode {
        "refusal" => {
            let local_path = payload
                .get("local_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(format!(
                "Error [workspace-isolation]: command writes {local_path}, a \
canonical or peer checkout or READ-ONLY reference, not a writable \
task-owned worktree. Run it from the start directory (the bound \
worktree) with relative targets, and name a file in another \
writable root by its absolute path instead of cd-ing into a \
checkout; command was not started. To start a new lane, run \
`python3 scripts/lane.py new <branch>` from the shared checkout."
            )))
        }
        "binding_error" => {
            let err = payload.get("error").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(format!(
                "Error [workspace-isolation]: cannot identify the workspace of a command target ({err}); command was not started."
            )))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown workspace_fold_command_refusal mode: {mode}"
        ))),
    }
}

fn workspace_plan_settle_roots(payload: &Value) -> RpcResult<Value> {
    let transient = as_bool(payload.get("transient"), false);
    let has_id = as_bool(payload.get("has_id"), false);
    let ownership_rejected = as_bool(payload.get("ownership_rejected"), false);
    let has_binding = as_bool(payload.get("has_workspace_binding"), false);
    let has_exec_repos = as_bool(payload.get("has_execution_repositories"), false);
    if transient || !has_id || ownership_rejected || (has_binding && !has_exec_repos) {
        return Ok(json!({"action": "skip"}));
    }
    let outcome = payload.get("outcome").and_then(Value::as_str).unwrap_or("");
    let acked_outcome = payload.get("acknowledged_outcome").and_then(Value::as_str);
    if acked_outcome == Some(outcome) {
        return Ok(json!({"action": "already_acknowledged"}));
    }
    let writable_roots: Vec<Value> = payload
        .get("writable_roots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if writable_roots.is_empty() {
        return Ok(json!({"action": "skip"}));
    }
    Ok(json!({
        "action": "settle",
        "roots": writable_roots,
    }))
}

fn workspace_filter_worker_runtime_rows(payload: &Value) -> RpcResult<Value> {
    let owned_rows = payload
        .get("owned_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut rows = payload
        .get("execution_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut inherited = !rows.is_empty() && owned_rows.is_empty();
    if rows.is_empty() && as_bool(payload.get("is_child"), false) {
        let source = payload.get("source_checkout").and_then(Value::as_array);
        let selected = payload.get("selected_checkout").and_then(Value::as_array);
        if let (Some(src), Some(sel)) = (source, selected) {
            if src.len() == 2 && sel.len() == 2 && src[1] == sel[1] && src[0] != sel[0] {
                inherited = true;
                rows.push(json!({
                    "canonicalRoot": src[0],
                    "workspacePath": sel[0],
                }));
            }
        }
    }
    let prepared_set: HashSet<&str> = payload
        .get("prepared_paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let pending_rows: Vec<Value> = rows
        .into_iter()
        .filter(|row| {
            let Some(obj) = row.as_object() else {
                return false;
            };
            let wp = obj
                .get("workspacePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            !prepared_set.contains(wp) && !py_truthy(obj.get("runtimePrepared"))
        })
        .collect();
    Ok(json!({
        "inherited": inherited,
        "rows": pending_rows,
    }))
}

fn dedupe_pairs(pairs: &[(String, String)], excluded: &HashSet<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: HashSet<&str> = excluded.clone();
    for (raw, resolved) in pairs {
        if raw.is_empty() || seen.contains(resolved.as_str()) {
            continue;
        }
        seen.insert(resolved.as_str());
        out.push(raw.clone());
    }
    out
}

fn extract_pairs(val: Option<&Value>) -> Vec<(String, String)> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let pair = item.as_array()?;
                    Some((
                        pair.first()?.as_str()?.to_string(),
                        pair.get(1)?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn workspace_binding_apply_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("apply");
    let canonical_text = payload
        .get("canonical_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let canonical_resolved = payload
        .get("canonical_resolved")
        .and_then(Value::as_str)
        .unwrap_or(canonical_text);
    let project_pairs = extract_pairs(payload.get("project_paths_pairs"));
    let readonly_pairs = extract_pairs(payload.get("readonly_paths_pairs"));

    if mode == "apply_canonical" {
        let prev_root_resolved = payload
            .get("previous_root_resolved")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut excl_extras: HashSet<&str> = HashSet::new();
        excl_extras.insert(canonical_resolved);
        if !prev_root_resolved.is_empty() {
            excl_extras.insert(prev_root_resolved);
        }
        let mut excl_ro: HashSet<&str> = HashSet::new();
        excl_ro.insert(canonical_resolved);
        let extras = dedupe_pairs(&project_pairs, &excl_extras);
        let readonly = dedupe_pairs(&readonly_pairs, &excl_ro);
        return Ok(json!({
            "project_path": canonical_text,
            "project_paths": extras,
            "readonly_paths": readonly,
            "canonical_project_path": canonical_text,
            "binding": Value::Null,
        }));
    }

    // mode == "apply"
    let root_text = payload
        .get("root_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let root_resolved = payload
        .get("root_resolved")
        .and_then(Value::as_str)
        .unwrap_or(root_text);
    let leaving_resolved = payload
        .get("previous_root_resolved")
        .and_then(Value::as_str)
        .unwrap_or("");
    let branch = payload.get("branch").and_then(Value::as_str).unwrap_or("");

    let mut excl_extras: HashSet<&str> = HashSet::new();
    excl_extras.insert(root_resolved);
    excl_extras.insert(canonical_resolved);
    if !leaving_resolved.is_empty() {
        excl_extras.insert(leaving_resolved);
    }
    let mut extras_src = vec![(canonical_text.to_string(), canonical_resolved.to_string())];
    for (raw, res) in &project_pairs {
        if !excl_extras.contains(res.as_str()) {
            extras_src.push((raw.clone(), res.clone()));
        }
    }
    let extras = dedupe_pairs(&extras_src, &HashSet::new());

    let mut excl_ro: HashSet<&str> = HashSet::new();
    excl_ro.insert(canonical_resolved);
    if !leaving_resolved.is_empty() {
        excl_ro.insert(leaving_resolved);
    }
    let mut ro_src = vec![(canonical_text.to_string(), canonical_resolved.to_string())];
    for (raw, res) in &readonly_pairs {
        if !excl_ro.contains(res.as_str()) {
            ro_src.push((raw.clone(), res.clone()));
        }
    }
    let readonly = dedupe_pairs(&ro_src, &HashSet::new());

    Ok(json!({
        "project_path": root_text,
        "project_paths": extras,
        "readonly_paths": readonly,
        "canonical_project_path": canonical_text,
        "binding": {
            "canonical": canonical_text,
            "root": root_text,
            "branch": branch,
        },
    }))
}

fn workspace_binding_restore_plan(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("rebindable");
    if phase == "cache_check" {
        let force = as_bool(payload.get("force"), false);
        let loaded = as_bool(payload.get("loaded"), false);
        let sig_matches = payload.get("previous_signature") == payload.get("current_signature");
        return Ok(json!({"unchanged": !force && loaded && sig_matches}));
    }

    let current = payload
        .get("current_resolved")
        .and_then(Value::as_str)
        .unwrap_or("");
    let canonical = payload
        .get("canonical_resolved")
        .and_then(Value::as_str)
        .unwrap_or("");
    let binding_root = payload
        .get("binding_root_resolved")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prev_root = payload
        .get("previous_root_resolved")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prev_canon = payload
        .get("previous_canonical_resolved")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut rebindable: HashSet<&str> = HashSet::new();
    rebindable.insert(canonical);
    rebindable.insert(binding_root);
    if !prev_root.is_empty() && !prev_canon.is_empty() && prev_canon == canonical {
        rebindable.insert(prev_root);
    }
    if !rebindable.contains(current) {
        return Ok(json!({"action": "keep_foreign_checkout"}));
    }

    let binding_root_eq_canon = as_bool(payload.get("binding_root_eq_canonical"), false);
    let is_lane = as_bool(payload.get("is_lane"), true);
    let binding_canon = payload
        .get("binding_canonical_resolved")
        .and_then(Value::as_str)
        .unwrap_or("");
    if binding_root_eq_canon || !is_lane || binding_canon != canonical {
        return Ok(json!({"action": "retire_stale"}));
    }
    Ok(json!({"action": "apply"}))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    let res = match op {
        "runtime_and_workspace.validate_external_runtime_task" => {
            validate_external_runtime_task(payload)?
        }
        "runtime_and_workspace.external_runtime_build_frame" => {
            external_runtime_build_frame(payload)?
        }
        "runtime_and_workspace.settle_external_runtime_turn" => {
            settle_external_runtime_turn(payload)?
        }
        "runtime_and_workspace.bg_freeze_completion_envelope" => {
            bg_freeze_completion_envelope(payload)?
        }
        "runtime_and_workspace.bg_init_command_record" => bg_init_command_record(payload)?,
        "runtime_and_workspace.bg_query_registry_snapshot" => bg_query_registry_snapshot(payload)?,
        "runtime_and_workspace.bg_classify_recovery_record" => {
            bg_classify_recovery_record(payload)?
        }
        "runtime_and_workspace.bg_validate_signal_guard" => bg_validate_signal_guard(payload)?,
        "runtime_and_workspace.bg_build_result_envelope" => bg_build_result_envelope(payload)?,
        "runtime_and_workspace.workspace_parse_checkout_output" => {
            workspace_parse_checkout_output(payload)?
        }
        "runtime_and_workspace.workspace_select_isolated_refusal" => {
            workspace_select_isolated_refusal(payload)?
        }
        "runtime_and_workspace.workspace_validate_binding" => workspace_validate_binding(payload)?,
        "runtime_and_workspace.workspace_route_project_tool_args" => {
            workspace_route_project_tool_args(payload)?
        }
        "runtime_and_workspace.workspace_fold_command_refusal" => {
            workspace_fold_command_refusal(payload)?
        }
        "runtime_and_workspace.workspace_plan_settle_roots" => {
            workspace_plan_settle_roots(payload)?
        }
        "runtime_and_workspace.workspace_filter_worker_runtime_rows" => {
            workspace_filter_worker_runtime_rows(payload)?
        }
        "runtime_and_workspace.workspace_binding_apply_plan" => {
            workspace_binding_apply_plan(payload)?
        }
        "runtime_and_workspace.workspace_binding_restore_plan" => {
            workspace_binding_restore_plan(payload)?
        }
        _ => return Ok(None),
    };
    Ok(Some(res))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_external_runtime_task_returns_structured_error_with_bilingual_hint() {
        let invalid = validate_external_runtime_task(&json!({
            "config": {"externalRuntime": {"runtime": "unknown_cli", "subscription": "antigravity"}},
        }))
        .unwrap_err();
        assert_eq!(invalid.code.as_deref(), Some("external_runtime_invalid"));

        let err = validate_external_runtime_task(&json!({
            "config": {"externalRuntime": {"runtime": "acp", "subscription": "antigravity"}, "autopilot": true},
            "is_child": false,
            "transient": false,
            "live_admin": true,
            "durable_grant": false,
            "has_verified_binding": true,
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ExternalRuntimeError");
        assert_eq!(
            err.code.as_deref(),
            Some("external_runtime_interactive_only")
        );
        assert_eq!(err.retryable, Some(false));
        assert!(err
            .next_action
            .as_deref()
            .unwrap()
            .contains("Standard mode"));
    }

    #[test]
    fn bg_query_registry_snapshot_filters_and_sorts() {
        let res = bg_query_registry_snapshot(&json!({
            "query": "run_completions",
            "task_id": "t1",
            "user_id": 5,
            "entries": [
                {"command_id": "bg_2", "launch_task_id": "t1", "user_id": 5, "done": true, "delivery_status": "not_applicable", "run_result_seen": false, "finished_at": 20.0, "command": "b", "result": "r2"},
                {"command_id": "bg_1", "launch_task_id": "t1", "user_id": 5, "done": true, "delivery_status": "not_applicable", "run_result_seen": false, "finished_at": 10.0, "command": "a", "result": "r1"},
            ]
        }))
        .unwrap();
        assert_eq!(res["has_any"], true);
        assert_eq!(res["items"][0]["command_id"], "bg_1");
        assert_eq!(res["items"][1]["command_id"], "bg_2");
    }

    #[test]
    fn workspace_binding_apply_plan_dedupes_and_fences_canonical() {
        let res = workspace_binding_apply_plan(&json!({
            "mode": "apply",
            "canonical_text": "/repo",
            "canonical_resolved": "/repo",
            "root_text": "/repo/.tofu/worktrees/lane1",
            "root_resolved": "/repo/.tofu/worktrees/lane1",
            "previous_root_resolved": "/repo/.tofu/worktrees/old",
            "branch": "lane1",
            "project_paths_pairs": [["/repo/.tofu/worktrees/old", "/repo/.tofu/worktrees/old"], ["/other", "/other"]],
            "readonly_paths_pairs": [["/repo", "/repo"], ["/ro", "/ro"]],
        }))
        .unwrap();
        assert_eq!(res["project_path"], "/repo/.tofu/worktrees/lane1");
        assert_eq!(res["project_paths"], json!(["/repo", "/other"]));
        assert_eq!(res["readonly_paths"], json!(["/repo", "/ro"]));
        assert_eq!(res["binding"]["branch"], "lane1");
    }
}
