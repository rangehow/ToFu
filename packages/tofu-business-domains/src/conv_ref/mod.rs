//! Pure-Rust conversation reference domain (`_tool`, `_query`, `_detail`, `_export`, `portable*`).

pub mod detail;
pub mod portable;
pub mod reference;

use std::collections::{HashMap, HashSet};

use chrono::{TimeZone, Utc};
use serde_json::{json, Value};

use crate::error::{RpcError, RpcResult};
use crate::schema::as_strict_i64;

#[derive(Default)]
pub struct ConvRefState;

pub const OPS: &[&str] = &[
    // _tool
    "convref_raw_requested",
    "convref_paging_int",
    "convref_parse_tool_args",
    // _query
    "convref_validate_list_params",
    "convref_timestamp_label",
    "convref_match_label",
    "convref_render_listing",
    // _detail & _export
    "convref_extract_text",
    "convref_truncate",
    "convref_extract_result_text",
    "convref_format_tool_rounds",
    "convref_digest_tool_desc",
    "convref_msg_fallback_text",
    "convref_is_digest_anchor_worthy",
    "convref_select_message_window",
    "convref_select_digest_message_window",
    "convref_prose_message_lines",
    "convref_clamp_prose",
    "convref_render_prose",
    "convref_render_anchored_prose",
    "convref_unanchored_turn_error",
    "convref_turn_paging_hint",
    "convref_build_digest",
    "convref_clamp_message_fields",
    "convref_render_raw",
    "convref_validate_export_page",
    "convref_render_full_transcript",
    // portable*
    "convref_portable_validate_package",
    "convref_portable_project_messages",
    "convref_portable_build_archive",
    "convref_portable_plan_import",
    "convref_portable_chat_payload",
    "convref_portable_preview_classify",
    "convref_portable_validate_receipt",
    "convref_portable_cli_literal",
    "convref_portable_cli_read",
    "convref_portable_view_chat",
];

fn py_repr_value(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        other => other.to_string(),
    }
}

pub fn raw_requested(fn_args: &Value) -> bool {
    let val = fn_args.get("raw").unwrap_or(&Value::Null);
    match val {
        Value::Null => true,
        Value::String(s) => !matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off" | ""
        ),
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn paging_int(
    value: &Value,
    name: &str,
    zero_means_default: bool,
) -> (Option<i64>, Option<String>) {
    if value.is_null() {
        return (None, None);
    }
    let bad = format!(
        "Error: {name} must be a positive integer, got {}. Omit {name} for the default window.",
        py_repr_value(value)
    );
    let n: i64 = match value {
        Value::Bool(_) => return (None, Some(bad)),
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                i
            } else if let Some(f) = num.as_f64() {
                if !f.is_finite() || f.fract() != 0.0 {
                    return (None, Some(bad));
                }
                f as i64
            } else {
                return (None, Some(bad));
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_digit()) {
                return (None, Some(bad));
            }
            match trimmed.parse::<i64>() {
                Ok(v) => v,
                Err(_) => return (None, Some(bad)),
            }
        }
        _ => return (None, Some(bad)),
    };
    if n == 0 && zero_means_default {
        return (None, None);
    }
    if n < 1 {
        return (None, Some(bad));
    }
    (Some(n), None)
}

pub fn timestamp_label(value: &Value) -> String {
    let falsy = match value {
        Value::Null => true,
        Value::Bool(false) => true,
        Value::Number(n) => n.as_i64() == Some(0) || n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        _ => false,
    };
    if falsy {
        return "unknown".to_owned();
    }
    let ms_opt = match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    if let Some(ms) = ms_opt {
        let secs = ms.div_euclid(1000);
        let nsecs = (ms.rem_euclid(1000) * 1_000_000) as u32;
        if let Some(dt) = Utc.timestamp_opt(secs, nsecs).single() {
            return dt.format("%Y-%m-%d %H:%M UTC").to_string();
        }
    }
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn match_label(hit: &Value) -> String {
    let where_str = match hit
        .get("turn_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(tid) => format!(" in Turn {tid}"),
        None => " in compacted history (no live Turn)".to_owned(),
    };
    let mut detail_parts = Vec::new();
    for key in ["role", "match_field"] {
        if let Some(v) = hit.get(key) {
            let s = match v {
                Value::Null => String::new(),
                Value::String(st) => st.clone(),
                other => other.to_string(),
            };
            if !s.is_empty() {
                detail_parts.push(s);
            }
        }
    }
    let detail = detail_parts.join(", ");
    let snippet = hit
        .get("snippet")
        .and_then(|v| match v {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        })
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = where_str;
    if !detail.is_empty() {
        out.push_str(&format!(" ({detail})"));
    }
    if !snippet.is_empty() {
        out.push_str(&format!(": \"{snippet}\""));
    }
    out
}

fn render_listing(payload: &Value) -> RpcResult<Value> {
    let keyword_text = payload
        .get("keyword_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let limit = payload
        .get("limit")
        .and_then(as_strict_i64)
        .unwrap_or(20)
        .clamp(1, 50) as usize;
    let effective_scope = payload
        .get("effective_scope")
        .and_then(Value::as_str)
        .unwrap_or("all");
    let project_path = payload.get("project_path").and_then(Value::as_str);
    let current_conv_id = payload.get("current_conv_id").and_then(Value::as_str);
    let coverage = payload
        .get("coverage")
        .and_then(Value::as_str)
        .unwrap_or("ready");
    let incomplete = payload
        .get("incomplete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let coverage_reasons = payload
        .get("coverage_reasons")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let body_hits_map: HashMap<String, Value> = payload
        .get("body_hits")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    let raw_snapshots = payload
        .get("snapshots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let merge_and_sort = payload
        .get("merge_and_sort")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let snapshots: Vec<Value> = if merge_and_sort {
        let mut by_id: HashMap<String, Value> = HashMap::new();
        for snap in raw_snapshots {
            if let Some(id) = snap
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                by_id.insert(id.to_owned(), snap);
            }
        }
        let mut list: Vec<Value> = by_id.into_values().collect();
        list.sort_by(|a, b| {
            let ua = a
                .get("updated_at")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                .unwrap_or(0);
            let ub = b
                .get("updated_at")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                .unwrap_or(0);
            let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
            let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
            ub.cmp(&ua).then_with(|| ib.cmp(ia))
        });
        list
    } else {
        raw_snapshots
    };

    let keyword_lower = keyword_text.to_lowercase();
    let body_hit_ids: HashSet<&str> = body_hits_map.keys().map(String::as_str).collect();
    let mut selected: Vec<Value> = Vec::new();
    for snap in snapshots {
        let snap_proj = snap
            .get("settings")
            .and_then(Value::as_object)
            .and_then(|s| s.get("projectPath"))
            .and_then(Value::as_str);
        if effective_scope == "project" && snap_proj != project_path {
            continue;
        }
        let cid = snap.get("id").and_then(Value::as_str).unwrap_or("");
        if cid.is_empty() || Some(cid) == current_conv_id {
            continue;
        }
        if !keyword_lower.is_empty() {
            let title_hit = snap
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase()
                .contains(&keyword_lower);
            if !title_hit && !body_hit_ids.contains(cid) {
                continue;
            }
        }
        selected.push(snap);
        if selected.len() >= limit {
            break;
        }
    }

    let receipt_items: Vec<Value> = selected
        .iter()
        .map(|row| {
            json!({
                "id": row.get("id").and_then(Value::as_str).unwrap_or(""),
                "title": row.get("title").and_then(Value::as_str).unwrap_or(""),
            })
        })
        .collect();
    let receipt = json!({
        "keyword": keyword_text,
        "scope": effective_scope,
        "projectPath": if effective_scope == "project" {
            project_path.map(|s| Value::String(s.to_owned())).unwrap_or(Value::Null)
        } else {
            Value::Null
        },
        "returnedCount": selected.len(),
        "limit": limit,
        "coverage": coverage,
        "incomplete": incomplete,
        "coverageReasons": coverage_reasons,
        "items": receipt_items,
    });

    let scope_note = if effective_scope == "project" {
        if let Some(pp) = project_path.filter(|s| !s.is_empty()) {
            format!(" in this project ({pp})")
        } else {
            " across your other conversations".to_owned()
        }
    } else {
        " across your other conversations".to_owned()
    };

    let current_hit = current_conv_id.and_then(|cid| body_hits_map.get(cid));
    let current_note = if let (Some(cid), Some(hit)) = (current_conv_id, current_hit) {
        if let Some(tid) = hit
            .get("turn_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            format!(
                "\nThe current conversation [{cid}] is not listed, but it matches{}. Read that page with get_conversation(conversation_id=\"{cid}\", turn_id=\"{tid}\").",
                match_label(hit)
            )
        } else {
            format!(
                "\nThe current conversation [{cid}] is not listed. Read its earlier Turns with get_conversation(conversation_id=\"{cid}\", before=N)."
            )
        }
    } else if let Some(cid) = current_conv_id.filter(|s| !s.is_empty()) {
        format!(
            "\nThe current conversation [{cid}] is not listed. Read its earlier Turns with get_conversation(conversation_id=\"{cid}\", before=N)."
        )
    } else {
        String::new()
    };

    if selected.is_empty() {
        let text = if !keyword_text.is_empty() {
            let mut advice = "Try a shorter or different keyword.".to_owned();
            if effective_scope == "project" {
                advice.push_str(" Or pass scope='all' to search your other projects.");
            }
            let status = if incomplete || coverage != "ready" {
                "No conversations returned"
            } else {
                "No conversations found"
            };
            let warning = if incomplete || coverage != "ready" {
                " Search is incomplete or coverage is not ready; this is not proof of absence."
            } else {
                ""
            };
            format!(
                "{status} matching '{keyword_text}'{scope_note}. {advice}{warning} Search covers titles and indexed public text, not tool arguments/results.{current_note}"
            )
        } else {
            format!("No other conversations found{scope_note}.{current_note}")
        };
        return Ok(json!({"text": text, "receipt": receipt}));
    }

    let keyword_note = if keyword_text.is_empty() {
        String::new()
    } else {
        format!(" matching '{keyword_text}'")
    };
    let mut lines = vec![format!(
        "Found {} conversation(s){keyword_note}{scope_note}:\n",
        selected.len()
    )];
    for snap in &selected {
        let cid = snap.get("id").and_then(Value::as_str).unwrap_or("");
        let title = snap
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("(untitled)");
        let msg_count = snap.get("msg_count").and_then(Value::as_i64).unwrap_or(0);
        let updated = snap
            .get("updated_at")
            .filter(|v| !v.is_null() && v.as_i64() != Some(0))
            .or_else(|| snap.get("created_at"))
            .cloned()
            .unwrap_or(json!(0));
        lines.push(format!(
            "• [{cid}] \"{title}\" — {msg_count} messages, updated {}",
            timestamp_label(&updated)
        ));
        if let Some(hit) = body_hits_map.get(cid) {
            let mf = hit.get("match_field").and_then(Value::as_str).unwrap_or("");
            if mf != "title" && mf != "id" {
                lines.push(format!("    ↳ matches{}", match_label(hit)));
            }
        }
    }
    let has_turn_hit = body_hits_map.values().any(|h| {
        h.get("turn_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    });
    lines.push(format!(
        "\nUse get_conversation(conversation_id=\"<id>\") to retrieve full content{}",
        if has_turn_hit {
            "; add turn_id=\"<turn>\" to read the page around a matching Turn."
        } else {
            "."
        }
    ));
    if incomplete || coverage != "ready" {
        lines.push(
            "Search is incomplete or coverage is not ready; results are not exhaustive.".to_owned(),
        );
    }
    let text = format!("{}{current_note}", lines.join("\n"));
    Ok(json!({"text": text, "receipt": receipt}))
}

pub fn dispatch(_state: &mut ConvRefState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "convref_raw_requested" => Ok(Value::Bool(raw_requested(
            payload.get("fn_args").unwrap_or(&Value::Null),
        ))),
        "convref_paging_int" => {
            let val = payload.get("value").unwrap_or(&Value::Null);
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let zero_def = payload
                .get("zero_means_default")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (n, err) = paging_int(val, name, zero_def);
            Ok(json!([n, err]))
        }
        "convref_parse_tool_args" => {
            let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
            let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
            if fn_name == "list_conversations" {
                return Ok(json!({
                    "action": "list",
                    "keyword": fn_args.get("keyword").cloned().unwrap_or(Value::Null),
                    "limit": fn_args.get("limit").cloned().unwrap_or(json!(20)),
                    "scope": fn_args.get("scope").cloned().unwrap_or(json!("auto")),
                }));
            }
            if fn_name == "get_conversation" {
                let conv_id = fn_args
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if conv_id.is_empty() {
                    return Ok(json!({"error": "Error: conversation_id is required."}));
                }
                let include_details = fn_args
                    .get("include_tool_details")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let raw = raw_requested(fn_args);
                let (limit, err) =
                    paging_int(fn_args.get("limit").unwrap_or(&Value::Null), "limit", false);
                if let Some(e) = err {
                    return Ok(json!({"error": e}));
                }
                let (before, err) = paging_int(
                    fn_args.get("before").unwrap_or(&Value::Null),
                    "before",
                    true,
                );
                if let Some(e) = err {
                    return Ok(json!({"error": e}));
                }
                let turn_id_val = fn_args.get("turn_id").unwrap_or(&Value::Null);
                let turn_id = if !turn_id_val.is_null() {
                    let Some(ts) = turn_id_val.as_str() else {
                        return Ok(
                            json!({"error": "Error: turn_id must be a Turn ID string (1-128 characters), as named by list_conversations matches."}),
                        );
                    };
                    let trimmed = ts.trim();
                    let clen = trimmed.chars().count();
                    if !(1..=128).contains(&clen) {
                        return Ok(
                            json!({"error": "Error: turn_id must be a Turn ID string (1-128 characters), as named by list_conversations matches."}),
                        );
                    }
                    if before.is_some() {
                        return Ok(
                            json!({"error": "Error: pass either turn_id (the page around that Turn) or before (an older page), not both."}),
                        );
                    }
                    Value::String(trimmed.to_owned())
                } else {
                    Value::Null
                };
                return Ok(json!({
                    "action": "get",
                    "conversation_id": conv_id,
                    "include_tool_details": include_details,
                    "raw": raw,
                    "limit": limit,
                    "before": before,
                    "turn_id": turn_id,
                }));
            }
            Ok(json!({"error": format!("Error: Unknown conversation reference tool '{fn_name}'")}))
        }
        "convref_validate_list_params" => {
            let raw_limit = payload.get("limit").unwrap_or(&Value::Null);
            let limit_i = match raw_limit {
                Value::Null => 20,
                Value::Number(n) => n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|f| f as i64))
                    .unwrap_or(20),
                Value::String(s) => s
                    .trim()
                    .parse::<i64>()
                    .map_err(|e| RpcError::value_error(e.to_string()))?,
                Value::Bool(b) => {
                    if *b {
                        1
                    } else {
                        20
                    }
                }
                _ => return Err(RpcError::value_error("invalid limit")),
            };
            let limit = (if limit_i == 0 { 20 } else { limit_i }).clamp(1, 50);
            let project_path = payload
                .get("project_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let scope_raw = payload
                .get("scope")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("auto");
            let effective_scope = if scope_raw == "auto" {
                if project_path.is_some() {
                    "project"
                } else {
                    "all"
                }
            } else {
                scope_raw
            };
            if effective_scope != "project" && effective_scope != "all" {
                return Err(RpcError::value_error(
                    "scope must be 'auto', 'project', or 'all'",
                ));
            }
            if effective_scope == "project" && project_path.is_none() {
                return Err(RpcError::value_error(
                    "scope='project' requires a project context; use 'all' explicitly",
                ));
            }
            let keyword_text = match payload.get("keyword") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.trim().to_owned(),
                Some(other) => other.to_string().trim().to_owned(),
            };
            let has_current = payload
                .get("current_conv_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            let candidate_limit = (limit + if has_current { 1 } else { 0 }).min(10_000);
            Ok(json!({
                "limit": limit,
                "effective_scope": effective_scope,
                "keyword_text": keyword_text,
                "candidate_limit": candidate_limit,
            }))
        }
        "convref_timestamp_label" => Ok(Value::String(timestamp_label(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "convref_match_label" => Ok(Value::String(match_label(
            payload.get("hit").unwrap_or(&Value::Null),
        ))),
        "convref_render_listing" => render_listing(payload),
        _ if op.starts_with("convref_portable_") => portable::dispatch(op, payload),
        _ => detail::dispatch(op, payload),
    }
}
