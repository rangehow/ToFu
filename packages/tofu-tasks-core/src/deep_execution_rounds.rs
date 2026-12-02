//! Deep second-pass pure-Rust ops for `execution_and_rounds.*`:
//! - `tool_runtime/progress.py`: fused `progress_sink_flush`
//! - `streaming_tool_executor.py`: `streaming_plan_tool_call_ready`,
//!   `streaming_fold_web_search_result`, `streaming_fold_fetch_url_result`,
//!   `streaming_reconcile_orphans_plan`, `streaming_inject_cache_plan`

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::error::RpcResult;
use crate::execution_and_rounds::{
    build_progress_event_fields, merge_progress_buffer, update_bounded_snapshot,
};
use crate::native_runtime::py_truthy;
use crate::runtime_and_workspace::{
    build_superseded_round_meta, format_fetch_content_part, normalize_image_result,
};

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

fn as_bool(v: Option<&Value>, default: bool) -> bool {
    v.and_then(Value::as_bool).unwrap_or(default)
}

/// Fused flush op for `ToolProgressSink._flush_locked`: merges buffer, updates
/// bounded snapshot, and builds every `tool_progress` event field dict + updated
/// `seq`/`coalesced` counters in a single RPC.
fn progress_sink_flush(payload: &Value) -> RpcResult<Value> {
    let buffer = payload
        .get("buffer")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let terminal_reason = payload.get("terminal_reason").and_then(Value::as_str);
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let round_num = as_i64(payload.get("round_num"), 0);
    let tool_call_id = payload
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prefix = payload
        .get("prefix")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let suffix = payload
        .get("suffix")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let total_chars = as_i64(payload.get("total_chars"), 0).max(0) as usize;
    let prefix_limit = as_i64(payload.get("prefix_limit"), 0).max(0) as usize;
    let suffix_limit = as_i64(payload.get("suffix_limit"), 1).max(1) as usize;
    let snapshot_limit = as_i64(payload.get("snapshot_limit"), 1).max(1) as usize;
    let mut seq = as_i64(payload.get("seq"), 0);
    let mut coalesced_delta = 0i64;

    if buffer.is_empty() {
        if let Some(reason) = terminal_reason {
            let truncated = total_chars > snapshot_limit;
            let last_stream = payload
                .get("last_stream")
                .and_then(Value::as_str)
                .unwrap_or("stdout");
            seq += 1;
            let empty_fields = Map::new();
            let ev = build_progress_event_fields(
                task_id,
                round_num,
                tool_call_id,
                tool_name,
                seq,
                last_stream,
                "",
                0,
                truncated,
                &empty_fields,
                Some(reason),
            );
            return Ok(json!({
                "snapshot_changed": false,
                "prefix": prefix,
                "suffix": suffix,
                "total_chars": total_chars as i64,
                "truncated": truncated,
                "rendered": Value::Null,
                "seq": seq,
                "coalesced_delta": 0,
                "events": [ev],
            }));
        }
        return Ok(json!({
            "snapshot_changed": false,
            "prefix": prefix,
            "suffix": suffix,
            "total_chars": total_chars as i64,
            "truncated": total_chars > snapshot_limit,
            "rendered": Value::Null,
            "seq": seq,
            "coalesced_delta": 0,
            "events": [],
        }));
    }

    let merged = merge_progress_buffer(buffer);
    let texts: Vec<String> = merged
        .iter()
        .map(|row| row.get(1).and_then(Value::as_str).unwrap_or("").to_string())
        .collect();
    let snap = update_bounded_snapshot(
        prefix,
        suffix,
        total_chars,
        prefix_limit,
        suffix_limit,
        snapshot_limit,
        &texts,
    );
    let truncated = snap
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let last_idx = merged.len().saturating_sub(1);
    let mut events = Vec::with_capacity(merged.len());
    let empty_map = Map::new();
    for (idx, row) in merged.iter().enumerate() {
        let Some(row_arr) = row.as_array() else {
            continue;
        };
        let stream = row_arr.first().and_then(Value::as_str).unwrap_or("");
        let text = row_arr.get(1).and_then(Value::as_str).unwrap_or("");
        let raw_count = as_i64(row_arr.get(2), 1);
        let caller_fields = row_arr
            .get(3)
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let reason = if idx == last_idx {
            terminal_reason
        } else {
            None
        };
        coalesced_delta += (raw_count - 1).max(0);
        seq += 1;
        events.push(build_progress_event_fields(
            task_id,
            round_num,
            tool_call_id,
            tool_name,
            seq,
            stream,
            text,
            raw_count,
            truncated,
            caller_fields,
            reason,
        ));
    }

    Ok(json!({
        "snapshot_changed": true,
        "prefix": snap["prefix"],
        "suffix": snap["suffix"],
        "total_chars": snap["total_chars"],
        "truncated": truncated,
        "rendered": snap["rendered"],
        "seq": seq,
        "coalesced_delta": coalesced_delta,
        "events": events,
    }))
}

/// Evaluate prefetch eligibility & callback ID collision decisions for
/// `StreamingToolAccumulator.on_tool_call_ready`.
/// Accepts `_STREAMABLE_TOOLS` from Python so monkeypatching in tests works.
fn streaming_plan_tool_call_ready(payload: &Value) -> RpcResult<Value> {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let tc_id = payload.get("tc_id").and_then(Value::as_str).unwrap_or("");
    let announced_sig = payload.get("announced_signature");
    let occurrence_sig = payload.get("occurrence_signature");
    let in_announced = as_bool(payload.get("in_announced"), false);
    let in_claimed = as_bool(payload.get("in_claimed"), false);

    let id_action = if in_announced {
        if announced_sig == occurrence_sig {
            return Ok(json!({
                "id_action": "ignore_duplicate",
                "prefetch_allowed_by_policy": false,
            }));
        }
        "remint_conflict"
    } else if in_claimed {
        "remint_retry"
    } else {
        "claim"
    };

    let contract_allows = as_bool(payload.get("contract_allows_prefetch"), false);
    let streamable_tools: HashSet<&str> = payload
        .get("streamable_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let fn_args = payload.get("fn_args").and_then(Value::as_object);
    let fn_args_nonempty = fn_args.is_some_and(|m| !m.is_empty());
    let bind_sources = fn_name == "read_files"
        && fn_args.is_some_and(|m| m.get("bind_sources") == Some(&Value::Bool(true)));
    let is_local_fs_tool = matches!(
        fn_name,
        "read_files" | "search_files" | "grep_search" | "find_files" | "list_dir"
    );
    let project_remote = as_bool(payload.get("project_remote"), false);
    let pre_hooks_safe = as_bool(payload.get("pre_hooks_safe"), false);
    let admission_safe = as_bool(payload.get("admission_safe"), false);
    let has_target = as_bool(payload.get("has_executable_target"), false);

    let prefetch = contract_allows
        && streamable_tools.contains(fn_name)
        && fn_args_nonempty
        && pre_hooks_safe
        && admission_safe
        && !bind_sources
        && !(is_local_fs_tool && project_remote)
        && has_target;

    Ok(json!({
        "id_action": id_action,
        "tc_id": tc_id,
        "prefetch_allowed_by_policy": prefetch,
    }))
}

fn streaming_fold_web_search_result(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("batch");
    let observed_drift = as_bool(payload.get("observed_drift"), false);
    if mode == "single" {
        return Ok(json!({
            "cacheable": !observed_drift,
            "search_diag": payload.get("search_diag").filter(|v| py_truthy(Some(v))).cloned().unwrap_or(Value::Null),
            "engine_breakdown": payload.get("engine_breakdown").filter(|v| py_truthy(Some(v))).cloned().unwrap_or(Value::Null),
            "vertical": payload.get("vertical_payload").filter(|v| py_truthy(Some(v))).cloned().unwrap_or(Value::Null),
        }));
    }

    // batch mode: fold per-query diagnostics, display_results (_q tagged), verticals
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut all_display: Vec<Value> = Vec::new();
    let mut diagnostics: Vec<Value> = Vec::new();
    let mut verticals: Vec<Value> = Vec::new();

    for entry in items {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let q = obj.get("query").and_then(Value::as_str).unwrap_or("");
        if let Some(diag) = obj.get("diag").and_then(Value::as_object) {
            if !diag.is_empty() {
                let mut d = Map::new();
                d.insert("query".to_string(), Value::String(q.to_string()));
                for (k, v) in diag {
                    d.insert(k.clone(), v.clone());
                }
                diagnostics.push(Value::Object(d));
            }
        }
        if let Some(disp_list) = obj.get("display_results").and_then(Value::as_array) {
            for dr in disp_list {
                if let Some(mut dr_obj) = dr.as_object().cloned() {
                    dr_obj.insert("_q".to_string(), Value::String(q.to_string()));
                    all_display.push(Value::Object(dr_obj));
                }
            }
        }
        if let Some(vp) = obj.get("vertical_payload").and_then(Value::as_object) {
            if !vp.is_empty() {
                let mut v = vp.clone();
                v.insert("query".to_string(), Value::String(q.to_string()));
                verticals.push(Value::Object(v));
            }
        }
    }

    Ok(json!({
        "display_results": all_display,
        "search_diag": if diagnostics.is_empty() { Value::Null } else { json!({"batch": diagnostics}) },
        "vertical": if verticals.is_empty() { Value::Null } else { json!({"batch": verticals}) },
        "cacheable": !observed_drift,
    }))
}

fn streaming_fold_fetch_url_result(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("batch");
    if mode == "single" {
        let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
        let page_content = payload.get("page_content").and_then(Value::as_str);
        let filtered_chars = as_i64(payload.get("filtered_chars"), 0);
        let browser_unknown = as_bool(payload.get("browser_status_unknown"), false);
        let source_truncated = as_bool(payload.get("source_truncated"), false);
        let focused_trimmed = as_bool(payload.get("focused_trimmed"), false);
        let unknown_note = if browser_unknown {
            " [HTTP status unknown: the browser did not report the final document status; content is unverified.]"
        } else {
            ""
        };
        let default_text = page_content
            .map(|pc| format_fetch_content_part(url, pc, filtered_chars, browser_unknown));
        let producer_metadata = if source_truncated || focused_trimmed || browser_unknown {
            let mut m = Map::new();
            if source_truncated || focused_trimmed {
                m.insert("truncated".to_string(), Value::Bool(true));
            }
            if browser_unknown {
                m.insert("browserHttpStatusUnknown".to_string(), Value::Bool(true));
            }
            Value::Object(m)
        } else {
            Value::Null
        };
        return Ok(json!({
            "unknown_note": unknown_note,
            "default_text": default_text,
            "producer_metadata": producer_metadata,
        }));
    }

    // batch mode
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut parts: Vec<Value> = Vec::with_capacity(items.len());
    let mut all_fetched = true;
    let mut source_truncated = false;
    let mut browser_unknown = false;
    for entry in items {
        let Some(obj) = entry.as_object() else {
            all_fetched = false;
            parts.push(Value::Null);
            continue;
        };
        let url = obj.get("url").and_then(Value::as_str).unwrap_or("");
        let st = py_truthy(obj.get("source_truncated"));
        let bu = py_truthy(obj.get("browser_status_unknown"));
        source_truncated |= st;
        browser_unknown |= bu;
        let pc = obj.get("page_content").and_then(Value::as_str);
        if let Some(content) = pc.filter(|s| !s.is_empty()) {
            let fc = as_i64(obj.get("filtered_chars"), 0);
            parts.push(Value::String(format_fetch_content_part(
                url, content, fc, bu,
            )));
        } else {
            all_fetched = false;
            parts.push(Value::Null);
        }
    }
    let producer_metadata = if source_truncated || browser_unknown {
        let mut m = Map::new();
        if source_truncated {
            m.insert("truncated".to_string(), Value::Bool(true));
        }
        if browser_unknown {
            m.insert("browserHttpStatusUnknown".to_string(), Value::Bool(true));
        }
        Value::Object(m)
    } else {
        Value::Null
    };
    Ok(json!({
        "parts": parts,
        "cacheable": all_fetched,
        "producer_metadata": producer_metadata,
    }))
}

fn streaming_reconcile_orphans_plan(payload: &Value) -> RpcResult<Value> {
    let floor_retry = as_bool(payload.get("floor_retry_adopted"), false);
    let cause_label = if floor_retry {
        "a FloorRetry resend adoption (identical-body cache-floor recovery re-minted tc_ids)"
    } else {
        "a discarded stream-retry attempt"
    };
    let audit_cause = if floor_retry {
        "floor_retry_adoption"
    } else {
        "stream_retry"
    };

    let matched = crate::lifecycle_and_delivery::dispatch(
        "lifecycle_and_delivery.streaming_match_announced_orphans",
        &json!({
            "final_occurrences": payload.get("final_occurrences").cloned().unwrap_or(json!([])),
            "announced": payload.get("announced").cloned().unwrap_or(json!([])),
        }),
    )?;
    let orphan_ids = matched
        .get("orphan_ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let candidates = payload
        .get("orphan_entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut actions: Vec<Value> = Vec::new();
    for entry in candidates {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let status = obj.get("status").and_then(Value::as_str);
        if !matches!(status, None | Some("queued" | "searching" | "executing")) {
            continue;
        }
        let tool_name = obj
            .get("tool_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("tool");
        let query = obj
            .get("query")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(tool_name);
        let meta = build_superseded_round_meta(tool_name, query, floor_retry);
        actions.push(json!({
            "index": obj.get("index").cloned().unwrap_or(json!(0)),
            "tc_id": obj.get("tc_id").cloned().unwrap_or(Value::Null),
            "round_num": obj.get("round_num").cloned().unwrap_or(json!(0)),
            "tool_name": tool_name,
            "query": query,
            "meta": meta,
        }));
    }

    Ok(json!({
        "cause_label": cause_label,
        "audit_cause": audit_cause,
        "orphan_ids": orphan_ids,
        "actions": actions,
    }))
}

fn streaming_inject_cache_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("build_entry");
    if mode == "partition_futures" {
        let futures = payload
            .get("futures")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut ready_ids = Vec::new();
        let mut pending_ids = Vec::new();
        let mut pending_names = Vec::new();
        for item in futures {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let tc_id = obj.get("tc_id").cloned().unwrap_or(Value::Null);
            let done = as_bool(obj.get("done"), false);
            let cancelled = as_bool(obj.get("cancelled"), false);
            if done && !cancelled {
                ready_ids.push(tc_id);
            } else if !done && !cancelled {
                pending_ids.push(tc_id);
                if let Some(name) = obj.get("fn_name").and_then(Value::as_str) {
                    pending_names.push(name.to_string());
                }
            }
        }
        return Ok(json!({
            "ready_ids": ready_ids,
            "pending_ids": pending_ids,
            "pending_names_joined": pending_names.join(", "),
        }));
    }

    // mode == "build_entry" (normalize image & compute log len + tuple layout flags)
    let content = payload.get("content").unwrap_or(&Value::Null);
    let normalized = if content.is_object() {
        normalize_image_result(content)
    } else {
        content.clone()
    };
    let is_screenshot = normalized
        .as_object()
        .is_some_and(|m| py_truthy(m.get("__screenshot__")));
    let content_len = if is_screenshot {
        as_i64(normalized.get("compressedSize"), 0)
    } else if let Some(s) = normalized.as_str() {
        s.chars().count() as i64
    } else {
        normalized.to_string().chars().count() as i64
    };
    let is_fs_timeout_tool = matches!(
        payload.get("fn_name").and_then(Value::as_str),
        Some("search_files" | "grep_search" | "read_files" | "find_files" | "list_dir")
    );
    Ok(json!({
        "normalized": normalized,
        "is_screenshot": is_screenshot,
        "content_len": content_len,
        "is_fs_timeout_tool": is_fs_timeout_tool,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    let res = match op {
        "execution_and_rounds.progress_sink_flush" => progress_sink_flush(payload)?,
        "execution_and_rounds.streaming_plan_tool_call_ready" => {
            streaming_plan_tool_call_ready(payload)?
        }
        "execution_and_rounds.streaming_fold_web_search_result" => {
            streaming_fold_web_search_result(payload)?
        }
        "execution_and_rounds.streaming_fold_fetch_url_result" => {
            streaming_fold_fetch_url_result(payload)?
        }
        "execution_and_rounds.streaming_reconcile_orphans_plan" => {
            streaming_reconcile_orphans_plan(payload)?
        }
        "execution_and_rounds.streaming_inject_cache_plan" => streaming_inject_cache_plan(payload)?,
        _ => return Ok(None),
    };
    Ok(Some(res))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_sink_flush_fuses_merge_snapshot_and_events() {
        let res = progress_sink_flush(&json!({
            "task_id": "t-1",
            "round_num": 3,
            "tool_call_id": "tc-9",
            "tool_name": "run_command",
            "buffer": [
                ["stdout", "hello ", {}],
                ["stdout", "world", {}],
                ["stderr", "warn", {"extra": 1}],
            ],
            "prefix": "",
            "suffix": "",
            "total_chars": 0,
            "prefix_limit": 75,
            "suffix_limit": 25,
            "snapshot_limit": 100,
            "seq": 0,
            "terminal_reason": "done",
        }))
        .unwrap();
        assert_eq!(res["snapshot_changed"], true);
        assert_eq!(res["total_chars"], 15);
        assert_eq!(res["seq"], 2);
        assert_eq!(res["coalesced_delta"], 1);
        let events = res["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["chunk"], "hello world");
        assert!(events[0].get("terminalReason").is_none());
        assert_eq!(events[1]["chunk"], "warn");
        assert_eq!(events[1]["terminalReason"], "done");
        assert_eq!(events[1]["extra"], 1);
    }

    #[test]
    fn streaming_plan_tool_call_ready_respects_streamable_tools_and_bind_sources() {
        let ok = streaming_plan_tool_call_ready(&json!({
            "fn_name": "read_files",
            "tc_id": "c1",
            "in_announced": false,
            "in_claimed": false,
            "contract_allows_prefetch": true,
            "streamable_tools": ["read_files"],
            "fn_args": {"reads": [{"path": "a.py"}]},
            "project_remote": false,
            "pre_hooks_safe": true,
            "admission_safe": true,
            "has_executable_target": true,
        }))
        .unwrap();
        assert_eq!(ok["id_action"], "claim");
        assert_eq!(ok["prefetch_allowed_by_policy"], true);

        let bound = streaming_plan_tool_call_ready(&json!({
            "fn_name": "read_files",
            "tc_id": "c2",
            "in_announced": false,
            "in_claimed": false,
            "contract_allows_prefetch": true,
            "streamable_tools": ["read_files"],
            "fn_args": {"reads": [{"path": "a.py"}], "bind_sources": true},
            "project_remote": false,
            "pre_hooks_safe": true,
            "admission_safe": true,
            "has_executable_target": true,
        }))
        .unwrap();
        assert_eq!(bound["prefetch_allowed_by_policy"], false);
    }
}
