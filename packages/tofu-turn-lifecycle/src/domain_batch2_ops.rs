//! Pure-Rust domain operations for Project Brain, Coordination, Reports,
//! Workers, Continuation, Restart/Resume, Session Control, Review Loops,
//! Attachments, Repository, Catalog, Births, and Turn Facts (Phase 5 Wave 15A).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::RpcError;
use crate::{continuation, restart_session, review_loops, text};

use tofu_bytes_util::sha256_hex;

fn non_bool_i64(v: &Value) -> Option<i64> {
    if v.is_boolean() {
        return None;
    }
    v.as_i64()
}

fn req_str<'a>(p: &'a Value, key: &str) -> &'a str {
    p.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_bool(p: &Value, key: &str, default: bool) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(default)
}

use tofu_bytes_util::truncate_chars;

/// Pure-Rust fnmatch-compatible glob matcher (`*`, `?`, `[...]`).
pub fn fnmatch_glob(name: &str, pattern: &str) -> bool {
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fn go(
        n: &[char],
        p: &[char],
        ni: usize,
        pi: usize,
        memo: &mut HashMap<(usize, usize), bool>,
    ) -> bool {
        if let Some(&res) = memo.get(&(ni, pi)) {
            return res;
        }
        let res = if pi == p.len() {
            ni == n.len()
        } else {
            match p[pi] {
                '*' => go(n, p, ni, pi + 1, memo) || (ni < n.len() && go(n, p, ni + 1, pi, memo)),
                '?' => ni < n.len() && go(n, p, ni + 1, pi + 1, memo),
                '[' => {
                    if ni >= n.len() {
                        false
                    } else if let Some(close_rel) = p[pi + 1..].iter().position(|&c| c == ']') {
                        let close = pi + 1 + close_rel;
                        let mut slice = &p[pi + 1..close];
                        let neg = slice.first().is_some_and(|&c| c == '!' || c == '^');
                        if neg {
                            slice = &slice[1..];
                        }
                        let ch = n[ni];
                        let mut matched = false;
                        let mut k = 0;
                        while k < slice.len() {
                            if k + 2 < slice.len() && slice[k + 1] == '-' {
                                if ch >= slice[k] && ch <= slice[k + 2] {
                                    matched = true;
                                }
                                k += 3;
                            } else {
                                if ch == slice[k] {
                                    matched = true;
                                }
                                k += 1;
                            }
                        }
                        (matched != neg) && go(n, p, ni + 1, close + 1, memo)
                    } else {
                        n[ni] == '[' && go(n, p, ni + 1, pi + 1, memo)
                    }
                }
                c => ni < n.len() && n[ni] == c && go(n, p, ni + 1, pi + 1, memo),
            }
        };
        memo.insert((ni, pi), res);
        res
    }
    let mut memo = HashMap::new();
    go(&n, &p, 0, 0, &mut memo)
}

// ── Project Brain & Startup ───────────────────────────────────────────────

pub fn build_work_item_start(p: &Value) -> Value {
    let now_ms = p.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
    json!({
        "id": req_str(p, "work_id"),
        "taskId": req_str(p, "task_id"),
        "conversationId": req_str(p, "conversation_id"),
        "title": req_str(p, "title"),
        "trigger": req_str(p, "trigger"),
        "status": "active",
        "changedPaths": [],
        "artifacts": [],
        "resultSummary": "",
        "startedAt": now_ms,
        "finishedAt": Value::Null,
        "_titlePriority": p.get("priority").and_then(Value::as_i64).unwrap_or(0),
        "_titleRefined": false,
    })
}

pub fn extract_changed_paths_raw(p: &Value) -> Vec<String> {
    let fn_name = req_str(p, "fn_name");
    let write_tools: HashSet<&str> = p
        .get("write_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut paths = Vec::new();
    if let Some(fc) = p
        .get("meta")
        .and_then(Value::as_object)
        .and_then(|m| m.get("fileChanges"))
        .and_then(Value::as_array)
    {
        for item in fc {
            if let Some(s) = item.get("path").and_then(Value::as_str) {
                paths.push(s.to_owned());
            }
        }
    }
    if write_tools.contains(fn_name) {
        if let Some(args) = p.get("fn_args").and_then(Value::as_object) {
            if let Some(s) = args
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                paths.push(s.to_owned());
            }
            if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                for ed in edits {
                    if let Some(s) = ed
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        paths.push(s.to_owned());
                    }
                }
            }
        }
    }
    paths
}

pub fn compose_settled_work_summary(p: &Value) -> String {
    let summary = req_str(p, "summary");
    let delivery = req_str(p, "delivery_summary");
    let max_bytes = p.get("max_bytes").and_then(Value::as_u64).unwrap_or(720) as usize;
    if delivery.is_empty() {
        return summary.to_owned();
    }
    let avail = max_bytes.saturating_sub(delivery.len() + 2);
    let bounded = text::bounded_utf8(summary, avail);
    format!("{bounded}\n{delivery}").trim().to_owned()
}

pub fn build_checker_result(p: &Value) -> Value {
    let checker_id = req_str(p, "checker_id");
    let version = p.get("version").and_then(Value::as_i64).unwrap_or(0);
    let label = p
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(checker_id);
    let timed_out = opt_bool(p, "timed_out", false);
    let error = req_str(p, "error");
    let exit_code = p.get("exit_code").and_then(Value::as_i64);
    let ok = !timed_out && error.is_empty() && exit_code == Some(0);
    let summary = if ok {
        "passed".to_owned()
    } else if !error.is_empty() {
        error.to_owned()
    } else {
        match exit_code {
            Some(c) => format!("exit code {c}"),
            None => "exit code None".to_owned(),
        }
    };
    json!({
        "checkerRef": { "id": checker_id, "version": version },
        "label": label,
        "ok": ok,
        "exitCode": exit_code,
        "timedOut": timed_out,
        "durationMs": p.get("duration_ms").and_then(Value::as_i64).unwrap_or(0).max(0),
        "reason": req_str(p, "reason"),
        "summary": summary,
        "output": req_str(p, "output"),
        "workId": req_str(p, "work_id"),
        "timestamp": p.get("timestamp").and_then(Value::as_i64).unwrap_or(0),
    })
}

pub fn match_checker_globs(p: &Value) -> Vec<Value> {
    let changed: Vec<&str> = p
        .get("changed_paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let defs = p
        .get("definitions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut matched = Vec::new();
    for def in defs {
        let patterns: Vec<&str> = def
            .get("pathGlobs")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if changed
            .iter()
            .any(|path| patterns.iter().any(|pat| fnmatch_glob(path, pat)))
        {
            matched.push(def);
        }
    }
    matched
}

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn bounded_receipt_command_id(candidate: String, fallback_prefix: &str, parts: &[&str]) -> String {
    if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        return candidate;
    }
    // Infallible length-prefixed canonical encoding so embedded NUL, control, or
    // delimiter bytes can never cause distinct input tuples to collide.
    let total = parts.iter().fold(0usize, |acc, part| {
        acc.saturating_add(8).saturating_add(part.len())
    });
    let mut encoded = Vec::with_capacity(total);
    for part in parts {
        encoded.extend_from_slice(&(part.len() as u64).to_be_bytes());
        encoded.extend_from_slice(part.as_bytes());
    }
    let fallback_digest = sha256_hex(&encoded);
    format!("{fallback_prefix}:h:{fallback_digest}")
}

pub fn build_narrative_command(p: &Value) -> Result<Value, RpcError> {
    let max_bytes = p.get("max_bytes").and_then(Value::as_u64).unwrap_or(720) as usize;
    let normalized = text::bounded_utf8(req_str(p, "text"), max_bytes);
    if normalized.is_empty() {
        return Err(crate::error::value("narrative text is required"));
    }
    let raw_kind = req_str(p, "kind");
    let kind_for_hash = raw_kind;
    let kind = truncate_chars(
        if raw_kind.is_empty() {
            "note"
        } else {
            raw_kind
        },
        64,
    );
    let work_id_raw = req_str(p, "work_id");
    let conv_id_raw = req_str(p, "conversation_id");
    let cmd_override = req_str(p, "command_id");
    let identity = if !cmd_override.is_empty() {
        cmd_override.to_owned()
    } else {
        let raw = format!("{kind_for_hash}\0{work_id_raw}\0{conv_id_raw}\0{normalized}");
        sha256_hex(raw.as_bytes())[..24].to_owned()
    };
    let command_id = bounded_receipt_command_id(
        format!("project-narrative:{identity}"),
        "project-narrative",
        &["project-narrative", &identity],
    );
    Ok(json!({
        "command_id": command_id,
        "kind": kind,
        "text": normalized,
        "work_id": truncate_chars(work_id_raw, 128),
        "conversation_id": truncate_chars(conv_id_raw, 256),
    }))
}

pub fn build_integration_failure_narrative(p: &Value) -> Value {
    let work_id = req_str(p, "work_id");
    let raw_reason = req_str(p, "reason");
    let reason = if raw_reason.is_empty() {
        "unknown failure"
    } else {
        raw_reason
    };
    let full = format!(
        "Integration failed for {work_id}: {}",
        truncate_chars(reason, 3000)
    );
    let digest = sha256_hex(full.as_bytes());
    let max_bytes = p.get("max_bytes").and_then(Value::as_u64).unwrap_or(720) as usize;
    let command_id = bounded_receipt_command_id(
        format!("project-integration-narrative:{work_id}:{}", &digest[..24]),
        "project-integration-narrative",
        &["project-integration-narrative", work_id, &digest],
    );
    json!({
        "command_id": command_id,
        "text": text::bounded_utf8(&full, max_bytes),
    })
}

pub fn extract_cancelled_recovery_candidates(p: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(projects) = p
        .get("snapshot")
        .and_then(|s| s.get("projects"))
        .and_then(Value::as_array)
    {
        for proj in projects {
            let owner = proj.get("ownerUserId").and_then(Value::as_i64).unwrap_or(0);
            let pkey = proj.get("projectKey").and_then(Value::as_str).unwrap_or("");
            if let Some(items) = proj.get("cancelledWorkItems").and_then(Value::as_array) {
                for work in items {
                    out.push(json!({
                        "owner_user_id": owner,
                        "project_key": pkey,
                        "work": work,
                    }));
                }
            }
        }
    }
    out
}

pub fn validate_recovery_next_cursor(p: &Value) -> Result<Value, RpcError> {
    let snapshot = p.get("snapshot").unwrap_or(&Value::Null);
    if !snapshot
        .get("capped")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(json!({ "done": true, "next_cursor": Value::Null }));
    }
    let cursor = p.get("cursor").unwrap_or(&Value::Null);
    let next_cursor = snapshot.get("nextCursor").unwrap_or(&Value::Null);
    let valid = next_cursor.as_object().is_some_and(|m| !m.is_empty()) && next_cursor != cursor;
    if !valid {
        return Err(crate::error::runtime(
            "Project Brain capped recovery page has no advancing cursor",
        ));
    }
    Ok(json!({ "done": false, "next_cursor": next_cursor }))
}

// ── Project Coordination & Coordinator Reports ────────────────────────────

pub fn build_coordination_public(p: &Value) -> Value {
    let path = req_str(p, "path");
    let row = p.get("row").and_then(Value::as_object);
    let available = opt_bool(p, "available", false);
    let conv_id = row
        .and_then(|r| r.get("value"))
        .and_then(|v| v.get("conversationId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let revision = row
        .and_then(|r| r.get("version"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let availability = if conv_id.is_empty() {
        "unbound"
    } else if available {
        "available"
    } else {
        "unavailable"
    };
    json!({
        "projectPath": path,
        "conversationId": conv_id,
        "revision": revision,
        "availability": availability,
        "capabilities": { "assign": false, "sendMessage": false, "steerSubagent": true },
    })
}

pub fn prepare_coordination_provision(p: &Value) -> Result<Value, RpcError> {
    let Some(title) = p
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty() && t.chars().count() <= 160)
    else {
        return Err(crate::error::value("title must contain 1–160 characters"));
    };
    let Some(command_id) = p
        .get("command_id")
        .and_then(Value::as_str)
        .filter(|c| (1..=256).contains(&c.chars().count()))
    else {
        return Err(crate::error::value("A provision command id is required"));
    };
    let key = req_str(p, "key");
    let path = req_str(p, "path");
    let revision = p.get("revision").and_then(Value::as_i64).unwrap_or(0);
    let prov_setting = req_str(p, "provision_setting");
    let identity =
        sha256_hex(format!("{key}\0{revision}\0{command_id}").as_bytes())[..32].to_owned();
    let conversation_id = format!("coordinator-{identity}");
    let mut marker = Map::new();
    marker.insert("projectPath".to_owned(), Value::String(path.to_owned()));
    marker.insert(prov_setting.to_owned(), Value::String(identity.clone()));
    let mut create_settings = p
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (k, v) in &marker {
        create_settings.insert(k.clone(), v.clone());
    }
    Ok(json!({
        "identity": identity,
        "conversation_id": conversation_id,
        "trimmed_title": title.trim(),
        "marker": Value::Object(marker),
        "create_settings": Value::Object(create_settings),
    }))
}

pub fn validate_worker_thinking_depth(p: &Value) -> Result<Value, RpcError> {
    let candidate = p.get("candidate").unwrap_or(&Value::Null);
    if candidate.is_null() || candidate.as_str() == Some("") {
        return Ok(Value::Null);
    }
    let depth = candidate.as_str().map(str::trim).unwrap_or("");
    let mut valid: Vec<String> = p
        .get("valid_depths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    valid.sort();
    if !valid.iter().any(|v| v == depth) {
        return Err(crate::error::value(format!(
            "workerThinkingDepth must be one of {}, or null to inherit the Coordinator thinkingDepth",
            valid.join(", ")
        )));
    }
    Ok(Value::String(depth.to_owned()))
}

pub fn build_binding_receipt_command_id(key: &str, command_id: &str) -> String {
    format!(
        "project-coordination:{}",
        sha256_hex(format!("{key}\0{command_id}").as_bytes())
    )
}

pub fn validate_report_record_meta(p: &Value) -> Result<Value, RpcError> {
    let row = p
        .get("row")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::error::storage_integrity("Invalid Coordinator report record"))?;
    let owner = p.get("owner").and_then(Value::as_i64).unwrap_or(-1);
    let project = req_str(p, "project");
    let definition = req_str(p, "definition");
    let val = row
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::error::storage_integrity("Invalid Coordinator report record"))?;
    let scope = val
        .get("scope")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::error::storage_integrity("Invalid Coordinator report record"))?;
    if scope.get("owner").and_then(Value::as_i64) != Some(owner)
        || scope.get("projectPath").and_then(Value::as_str) != Some(project)
    {
        return Err(crate::error::storage_integrity(
            "Invalid Coordinator report record",
        ));
    }
    if definition == "reportHead" {
        let ro = val.get("readOrdinal").and_then(Value::as_i64);
        let lo = val
            .get("latest")
            .and_then(|l| l.get("ordinal"))
            .and_then(Value::as_i64);
        match (ro, lo) {
            (Some(r), Some(l)) if r <= l => {}
            _ => {
                return Err(crate::error::storage_integrity(
                    "Invalid Coordinator report record",
                ));
            }
        }
    }
    if row
        .get("version")
        .and_then(non_bool_i64)
        .is_none_or(|v| v < 1)
    {
        return Err(crate::error::storage_integrity(
            "Invalid Coordinator report record",
        ));
    }
    Ok(Value::Bool(true))
}

pub fn validate_report_deliver_turn(p: &Value) -> Result<Value, RpcError> {
    let scope = p.get("scope").and_then(Value::as_object);
    let req = p.get("request").and_then(Value::as_object);
    let turn = p.get("turn").and_then(Value::as_object);
    let (Some(scope), Some(req), Some(turn)) = (scope, req, turn) else {
        return Err(crate::error::value(
            "Report idempotency key conflicts with its original message",
        ));
    };
    let title = req.get("title").and_then(Value::as_str).unwrap_or("");
    let message = req.get("message").and_then(Value::as_str).unwrap_or("");
    let kind = req.get("kind").and_then(Value::as_str).unwrap_or("");
    let expected_content = format!("{title}\n\n{message}");
    let expected_kind = format!("coordinator_report.{kind}");
    let ok = turn.get("conversationId") == scope.get("coordinatorId")
        && turn.get("actor").and_then(Value::as_str) == Some("assistant")
        && turn.get("kind").and_then(Value::as_str) == Some(expected_kind.as_str())
        && turn
            .get("projection")
            .and_then(|pr| pr.get("content"))
            .and_then(Value::as_str)
            == Some(expected_content.as_str());
    if !ok {
        return Ok(json!({ "matches": false }));
    }
    Ok(json!({
        "matches": true,
        "pointer": {
            "turnId": turn.get("turnId").cloned().unwrap_or(Value::Null),
            "ordinal": turn.get("ordinal").cloned().unwrap_or(Value::Null),
            "createdAt": turn.get("createdAt").cloned().unwrap_or(Value::Null),
            "title": title,
            "kind": kind,
        },
    }))
}

pub fn validate_report_recovery_page(p: &Value) -> Result<Value, RpcError> {
    let mut cursor = req_str(p, "cursor").to_owned();
    let page_size = p.get("page_size").and_then(Value::as_u64).unwrap_or(100) as usize;
    let page = p
        .get("page")
        .and_then(Value::as_array)
        .filter(|arr| arr.len() <= page_size)
        .ok_or_else(|| crate::error::storage_integrity("Invalid report recovery page"))?;
    for row in page {
        let key = row
            .get("key")
            .and_then(Value::as_str)
            .filter(|k| k.as_bytes() > cursor.as_bytes())
            .ok_or_else(|| crate::error::storage_integrity("Invalid report recovery cursor"))?;
        cursor = key.to_owned();
    }
    Ok(json!({ "next_cursor": cursor }))
}

// ── Coordinator Workers & Continuation ────────────────────────────────────

pub fn slice_request_workers(p: &Value) -> Result<Value, RpcError> {
    let rows = p
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let project_history = opt_bool(p, "project_history", false);
    let cursor = p.get("cursor").and_then(Value::as_str);
    let mut start = 0usize;
    if let Some(c) = cursor {
        if !project_history {
            let pos = rows
                .iter()
                .position(|r| r.get("id").and_then(Value::as_str) == Some(c))
                .ok_or_else(|| crate::error::value("Worker cursor is not in this request"))?;
            start = pos + 1;
        }
    }
    let sliced: Vec<Value> = rows.into_iter().skip(start).collect();
    let limit = if project_history {
        sliced.len()
    } else {
        p.get("limit").and_then(Value::as_u64).unwrap_or(16) as usize
    };
    let next_cursor = if project_history {
        p.get("older_cursor").cloned().unwrap_or(Value::Null)
    } else if sliced.len() > limit && limit > 0 {
        sliced[limit - 1].get("id").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    Ok(json!({
        "start_index": start,
        "limit": limit,
        "next_cursor": next_cursor,
    }))
}

pub fn build_running_workers_instruction(p: &Value) -> String {
    let running_len = p.get("running_len").and_then(Value::as_u64).unwrap_or(0);
    let shown_len = p
        .get("shown_len")
        .and_then(Value::as_u64)
        .unwrap_or(running_len);
    let older = opt_bool(p, "older", false);
    let has_loops = opt_bool(p, "has_loops", false);
    let mut text = if running_len > 0 {
        "This request's Workers that are running or starting (or could not start). Poll their assignment IDs with wait_s to wait for results; get_project_workers lists every Worker, settled ones included.".to_owned()
    } else {
        "No Worker of this request is running or starting; get_project_workers lists every Worker, settled ones included.".to_owned()
    };
    if older {
        text.push_str(
            " This page does not hold every Worker: page get_project_workers from next_cursor.",
        );
    }
    if has_loops {
        text.push_str(" Pending independent reviews are listed in review_loops; poll each loop_id in its own poll call. A reviewer result is not displayed until that loop is polled.");
    }
    if shown_len < running_len {
        text.push_str(&format!(
            " {} more running or starting Workers did not fit this result; get_project_workers pages all of them.",
            running_len - shown_len
        ));
    }
    text
}

pub fn classify_wait_news_and_done(p: &Value) -> Value {
    let rows = p
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let named: HashSet<String> = p
        .get("named_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let reported = p.get("reported").and_then(Value::as_object);
    let loop_workers = p.get("loop_attempts").and_then(Value::as_object);
    let mode = req_str(p, "mode");
    const TERMINAL: &[&str] = &[
        "completed",
        "failed",
        "interrupted",
        "truncated",
        "superseded",
        "cancelled",
    ];
    const PENDING: &[&str] = &["running", "delivering"];
    const NOT_NEWS: &[&str] = &["running", "delivering", "reviewed", "cancelled", "on_hold"];

    let mut fresh_ids = Vec::new();
    let mut unnamed_fresh = false;
    let mut any_named_pending = false;
    let mut any_pending = false;
    let mut loop_terminal_hit = false;

    for row in &rows {
        let aid = row
            .get("assignment_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let status = row.get("status").and_then(Value::as_str).unwrap_or("");
        let phase = restart_session::worker_phase(row);
        if PENDING.contains(&phase) {
            any_pending = true;
            if named.contains(aid) {
                any_named_pending = true;
            }
        }
        let in_loop = loop_workers.is_some_and(|lw| lw.contains_key(aid));
        if !in_loop && status != "unread" && !NOT_NEWS.contains(&phase) {
            let sk = restart_session::worker_settlement_key(row);
            let prev = reported.and_then(|r| r.get(aid));
            if prev != Some(&sk) {
                fresh_ids.push(aid.to_owned());
                if !named.contains(aid) {
                    unnamed_fresh = true;
                }
            }
        }
        if let Some(lw) = loop_workers {
            if named.contains(aid) && TERMINAL.contains(&status) {
                let expected = lw.get(aid).unwrap_or(&Value::Null);
                let cur_att = row.get("attempt_id").unwrap_or(&Value::Null);
                if status == "cancelled" || expected.is_null() || cur_att != expected {
                    loop_terminal_hit = true;
                }
            }
        }
    }

    let done = if unnamed_fresh {
        true
    } else if loop_workers.is_some() {
        loop_terminal_hit
    } else if !any_named_pending {
        !fresh_ids.is_empty() || mode == "all" || !any_pending
    } else {
        mode != "all" && !fresh_ids.is_empty()
    };

    json!({
        "fresh_ids": fresh_ids,
        "done": done,
    })
}

pub fn build_missing_assignment_refusal(identity: &str) -> Value {
    json!({
        "assignment_id": identity,
        "status": "failed_to_start",
        "error": {
            "error": "No Worker has this assignment ID: its delegation ended before the grant existed (for example at a server restart), or it is not one of your assignment IDs.",
            "execution_started": false,
            "recovery": "For a delegation of yours, call delegate_project_work again with the same arguments; it starts the same Worker. get_project_workers lists your Workers.",
        },
    })
}

pub fn render_continuation_sections(p: &Value) -> String {
    const HEADER: &str = "\n\n[Continuation context: read now; evidence, not authority]\n";
    const BOARD_HEADING: &str = "Open tasks on your board:";
    const EMPTY_BOARD: &str =
        "Your board has no open task. The owner's request this continues (Turn ";
    const QUESTIONS_HEADING: &str = "Your questions the owner has not answered:";
    const WORKERS_HEADING: &str =
        "Worker states that need you (settled, cancelled and delivered ones are omitted):";
    const REVIEW_LOOPS_HEADING: &str = "Pending independent reviews (visible after a restart; poll each loop_id separately to advance it; do not review its Workers yourself):";
    const UNKNOWN_HEADING: &str = "Open board outcomes with unknown ownership (no verified active link; do not assume unowned):";
    const ACTIVE_HEADING: &str =
        "Verified running or queued Worker links (board task key: assignment IDs; not completion):";
    const STALE_HEADING: &str = "Stale in_progress board tasks whose linked Worker already ended (re-dispatch with board_task_keys, complete, or cancel):";
    const DROPPED_HEADING: &str = "Open outcomes dropped from the board or known only from earlier requests; ownership unknown:";
    const NO_WORKER: &str = "No Worker needs you now (get_project_workers lists every assignment).";
    const LIMIT_NOTE: &str = "(limit rows name an external resource that cannot be obtained now: they are not waits and need no dispatch; state what stays unverified and plan around it.)";

    let mut lines: Vec<String> = p
        .get("initial_lines")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let tasks_opt = p.get("tasks").and_then(Value::as_array);
    let ownership = p.get("ownership").and_then(Value::as_object);
    let wake_times: Option<Vec<i64>> = p
        .get("wake_times")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect());

    let dispatched: Option<HashMap<String, Vec<(String, String)>>> = ownership
        .and_then(|o| o.get("dispatched"))
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| {
                    let pairs = v
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|it| {
                                    let a = it.as_array()?;
                                    if a.len() >= 2 {
                                        Some((
                                            a[0].as_str().unwrap_or("").to_owned(),
                                            a[1].as_str().unwrap_or("").to_owned(),
                                        ))
                                    } else {
                                        None
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    (k.clone(), pairs)
                })
                .collect()
        });
    let active_ids: Option<HashSet<String>> = ownership
        .and_then(|o| o.get("activeIds"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    let assignment_ids: Option<HashSet<String>> = ownership
        .and_then(|o| o.get("assignmentIds"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    let phases: Option<HashMap<String, String>> = ownership
        .and_then(|o| o.get("phases"))
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        });
    let revisions: Option<HashMap<String, Value>> = ownership
        .and_then(|o| o.get("revisions"))
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
    let ended_at: Option<HashMap<String, i64>> = ownership
        .and_then(|o| o.get("endedAt"))
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), n)))
                .collect()
        });

    if let Some(tasks) = tasks_opt {
        if !tasks.is_empty() {
            lines.push(BOARD_HEADING.to_owned());
            let mut has_limit = false;
            for task in tasks {
                lines.push(continuation::board_task_line(
                    task,
                    dispatched.as_ref(),
                    assignment_ids.as_ref(),
                    active_ids.as_ref(),
                    wake_times.as_deref(),
                    phases.as_ref(),
                    revisions.as_ref(),
                    ended_at.as_ref(),
                ));
                if continuation::task_is_limit(task) {
                    has_limit = true;
                }
            }
            if has_limit {
                lines.push(LIMIT_NOTE.to_owned());
            }
        } else {
            let turn_id = req_str(p, "empty_board_turn_id");
            lines.push(format!("{EMPTY_BOARD}{turn_id}):"));
            if let Some(err_line) = p.get("excerpt_error").and_then(Value::as_str) {
                lines.push(err_line.to_owned());
            } else if let Some(excerpt) = p.get("empty_board_excerpt").and_then(Value::as_str) {
                lines.push(excerpt.to_owned());
            }
        }
    }

    if let Some(err_line) = p.get("questions_error").and_then(Value::as_str) {
        lines.push(err_line.to_owned());
    } else if let Some(questions) = p.get("questions").and_then(Value::as_array) {
        if !questions.is_empty() {
            lines.push(QUESTIONS_HEADING.to_owned());
            for q in questions {
                let qtext = q
                    .get("question")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let mut line = format!("- {qtext}");
                if let Some(def) = q
                    .get("default")
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                {
                    let def_s = def
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| def.to_string());
                    line.push_str(&format!(" (your default meanwhile: {def_s})"));
                }
                let tid = match q.get("turnId") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => "None".to_owned(),
                    Some(other) => other.to_string(),
                };
                line.push_str(&format!(" [Turn {tid}]"));
                lines.push(line);
            }
        }
    }

    let suffix = |task: &Value| -> String {
        let key = task.get("key").and_then(Value::as_str).unwrap_or("");
        let hist = task
            .get("historicalOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !key.is_empty() && !hist {
            format!(" (task key {key})")
        } else {
            String::new()
        }
    };

    if let Some(own) = ownership {
        if let Some(active) = own.get("active").and_then(Value::as_object) {
            if !active.is_empty() {
                lines.push(ACTIVE_HEADING.to_owned());
                for (k, v) in active {
                    let ids: Vec<&str> = v
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    lines.push(format!("- [active_owner] {k}: {}", ids.join(", ")));
                }
            }
        }
        if let (Some(tasks), Some(disp)) = (tasks_opt, dispatched.as_ref()) {
            if !tasks.is_empty() {
                let empty_active = Map::new();
                let active_obj = own
                    .get("active")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_active);
                let empty_ended = HashMap::new();
                let stale = continuation::stale_in_progress_lines(
                    tasks,
                    active_obj,
                    Some(disp),
                    active_ids.as_ref().unwrap_or(&HashSet::new()),
                    assignment_ids.as_ref(),
                    phases.as_ref().unwrap_or(&HashMap::new()),
                    wake_times.as_deref(),
                    ended_at.as_ref().unwrap_or(&empty_ended),
                );
                if !stale.is_empty() {
                    lines.push(STALE_HEADING.to_owned());
                    lines.extend(stale);
                }
            }
        }
        if let Some(unk) = own.get("unknown").and_then(Value::as_array) {
            if !unk.is_empty() {
                lines.push(UNKNOWN_HEADING.to_owned());
                for task in unk {
                    let t = task.get("title").and_then(Value::as_str).unwrap_or("");
                    lines.push(format!("- [ownership_unknown] {t}{}", suffix(task)));
                }
            }
        }
        if let Some(dropped) = own.get("dropped").and_then(Value::as_array) {
            if !dropped.is_empty() {
                lines.push(DROPPED_HEADING.to_owned());
                for task in dropped {
                    let t = task.get("title").and_then(Value::as_str).unwrap_or("");
                    lines.push(format!("- [dropped] {t}{}", suffix(task)));
                }
            }
        }
    }

    if let Some(err_line) = p.get("workers_error").and_then(Value::as_str) {
        lines.push(err_line.to_owned());
    }
    if let Some(err_line) = p.get("loops_error").and_then(Value::as_str) {
        lines.push(err_line.to_owned());
    }
    let workers_opt = p.get("workers").and_then(Value::as_array);
    if let Some(loops) = p.get("loops").and_then(Value::as_array) {
        if !loops.is_empty() {
            let known: Option<HashSet<String>> = workers_opt.map(|ws| {
                ws.iter()
                    .filter_map(|w| w.as_array()?.first()?.as_str().map(str::to_owned))
                    .collect()
            });
            lines.push(REVIEW_LOOPS_HEADING.to_owned());
            for lp in loops {
                lines.push(continuation::review_loop_line(lp, known.as_ref()));
            }
        }
    }

    if let Some(workers) = workers_opt {
        if !workers.is_empty() {
            lines.push(WORKERS_HEADING.to_owned());
            for w in workers {
                if let Some(arr) = w.as_array() {
                    if arr.len() >= 3 {
                        let id = arr[0].as_str().unwrap_or("");
                        let phase = arr[1].as_str().unwrap_or("");
                        let title = arr[2].as_str().unwrap_or("");
                        let phase_text = match phase {
                            "running" => "running",
                            "needs_review" => "result to review (review_project_work)",
                            "held" => "delivery held",
                            "delivering" => "accepted, publishing",
                            "unpinned" => "accepted result, no publication requested; workspace receipt is not final: inspect get_project_assignment before deciding whether publication is needed",
                            "needs_decision" => "a restart cut off a call of unknown effect: check it, then control_conversation",
                            "interrupted" => "interrupted",
                            "on_hold" => "held by you: control_conversation action=resume continues it, cancel_project_work ends it",
                            _ => "ended",
                        };
                        lines.push(format!("- {id}: {phase_text} — {title}"));
                    }
                }
            }
        } else {
            lines.push(NO_WORKER.to_owned());
        }
    }

    format!("{HEADER}{}", lines.join("\n"))
}

// ── Session Control, Review Loops, Session Model, Attachments, Repository ─

pub fn validate_control_session_args(p: &Value) -> Result<Value, RpcError> {
    let args = p.get("arguments").and_then(Value::as_object);
    let get_text = |name: &str| -> Result<String, RpcError> {
        let v = args.and_then(|m| m.get(name)).and_then(Value::as_str);
        match v {
            Some(s) if !s.trim().is_empty() => Ok(s.to_owned()),
            _ => Err(crate::error::value(format!("{name} is required"))),
        }
    };
    let action = get_text("action")?;
    if action == "set_model" {
        return Ok(json!({ "action": "set_model" }));
    }
    const VALID: &[&str] = &[
        "continue",
        "checkpoint_resume",
        "regenerate",
        "stop",
        "follow_up",
        "hold",
        "resume",
    ];
    if !VALID.contains(&action.as_str()) {
        return Err(crate::error::value(
            "action must be continue, checkpoint_resume, regenerate, stop, hold, resume, follow_up or set_model",
        ));
    }
    let has_attachments = args
        .and_then(|m| m.get("attachments"))
        .is_some_and(|v| match v {
            Value::Null | Value::Bool(false) => false,
            Value::Array(a) => !a.is_empty(),
            _ => true,
        });
    if has_attachments && action != "follow_up" {
        return Err(crate::error::value(
            "attachments go with a follow_up instruction only",
        ));
    }
    Ok(json!({ "action": action }))
}

pub fn validate_control_session_fields(p: &Value) -> Result<Value, RpcError> {
    let args = p.get("arguments").and_then(Value::as_object);
    let action = req_str(p, "action");
    let get_text = |name: &str| -> Result<String, RpcError> {
        let v = args.and_then(|m| m.get(name)).and_then(Value::as_str);
        match v {
            Some(s) if !s.trim().is_empty() => Ok(s.to_owned()),
            _ => Err(crate::error::value(format!("{name} is required"))),
        }
    };
    let turn_id = get_text("turn_id")?;
    let attempt_id = get_text("attempt_id")?;
    let key = get_text("idempotency_key")?;
    let expected = args
        .and_then(|m| m.get("expected_revision"))
        .cloned()
        .unwrap_or(Value::Null);
    if action != "stop" && action != "hold" && non_bool_i64(&expected).is_none_or(|n| n < 1) {
        return Err(crate::error::value(
            "expected_revision must be the observed Turn projectionRevision",
        ));
    }
    Ok(json!({
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "key": key,
        "expected": expected,
    }))
}

pub fn validate_control_session_attempt(p: &Value) -> Result<Value, RpcError> {
    let attempt = p.get("attempt").and_then(Value::as_object);
    let conv_id = req_str(p, "conversation_id");
    let turn_id = req_str(p, "turn_id");
    let Some(att) = attempt else {
        return Err(crate::error::permission(
            "Attempt does not belong to the selected conversation and Turn",
        ));
    };
    if att.get("conversationId").and_then(Value::as_str) != Some(conv_id)
        || att.get("turnId").and_then(Value::as_str) != Some(turn_id)
    {
        return Err(crate::error::permission(
            "Attempt does not belong to the selected conversation and Turn",
        ));
    }
    let Some(cfg) = att.get("config").and_then(Value::as_object) else {
        return Err(crate::error::permission(
            "The accepted execution config is unavailable",
        ));
    };
    let att_tenant = cfg
        .get("_turnPrincipalTenantId")
        .filter(|v| !v.is_null() && v.as_str() != Some(""));
    let req_tenant = p
        .get("principal_tenant_id")
        .filter(|v| !v.is_null() && v.as_str() != Some(""));
    if att_tenant != req_tenant {
        return Err(crate::error::permission(
            "Conversation execution belongs to another tenant",
        ));
    }
    Ok(Value::Bool(true))
}

pub fn plan_hold_attempt(p: &Value) -> Result<Value, RpcError> {
    let turn = p.get("turn").and_then(Value::as_object);
    let attempt = p.get("attempt").and_then(Value::as_object);
    let lead_hold = req_str(p, "lead_hold_cause");
    let status = attempt
        .and_then(|a| a.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if status != "pending" && status != "running" {
        let turn_status = turn.and_then(|t| t.get("status")).and_then(Value::as_str);
        let cause = turn
            .and_then(|t| t.get("settlement"))
            .and_then(|s| s.get("cause"))
            .and_then(Value::as_str);
        if turn_status == Some("interrupted") && cause == Some(lead_hold) {
            return Ok(json!({
                "already_held": true,
                "result": {
                    "attemptId": attempt.and_then(|a| a.get("attemptId")).cloned().unwrap_or(Value::Null),
                    "status": status,
                    "alreadyTerminal": true,
                },
            }));
        }
        return Err(crate::error::value(format!(
            "This Attempt is {status}, not running: there is nothing to hold"
        )));
    }
    if attempt
        .and_then(|a| a.get("queueBinding"))
        .and_then(|q| q.get("queueId"))
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    {
        return Err(crate::error::value(
            "This Attempt is still queued; hold a Worker once its Attempt runs",
        ));
    }
    Ok(json!({ "already_held": false }))
}

pub fn review_loop_prefix(owner: i64, project: &str) -> String {
    format!("{owner}:{}:", sha256_hex(project.as_bytes()))
}

pub fn validate_review_loop_record(p: &Value) -> Result<Value, RpcError> {
    let row = p.get("row").and_then(Value::as_object);
    let scope = p.get("scope").and_then(Value::as_object);
    let loop_id = req_str(p, "loop_id");
    let val = row.and_then(|r| r.get("value")).and_then(Value::as_object);
    let (Some(row), Some(scope), Some(val)) = (row, scope, val) else {
        return Err(crate::error::value(format!(
            "{loop_id} is not a review loop of this lead; delegate_project_work with review returns review_loop_id"
        )));
    };
    if val.get("owner") != scope.get("user_id")
        || val.get("projectPath") != scope.get("project_path")
        || val.get("coordinatorId") != scope.get("conversation_id")
    {
        return Err(crate::error::value(format!(
            "{loop_id} is not a review loop of this lead; delegate_project_work with review returns review_loop_id"
        )));
    }
    if let (Some(vb), Some(sb)) = (
        val.get("bindingRevision").filter(|v| !v.is_null()),
        scope.get("binding_revision").filter(|v| !v.is_null()),
    ) {
        if vb != sb {
            return Err(crate::error::value(format!(
                "{loop_id} belongs to another Coordinator binding; start a new authorized turn"
            )));
        }
    }
    if let (Some(vt), Some(st)) = (
        val.get("tenantId").filter(|v| !v.is_null()),
        scope.get("tenant_id").filter(|v| !v.is_null()),
    ) {
        if vt != st {
            return Err(crate::error::permission(format!(
                "{loop_id} belongs to another tenant"
            )));
        }
    }
    Ok(json!({
        "value": Value::Object(val.clone()),
        "version": row.get("version").and_then(Value::as_i64).unwrap_or(0),
    }))
}

pub fn filter_pending_review_loops(p: &Value) -> Vec<Value> {
    let rows = p
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let scope = p.get("scope").unwrap_or(&Value::Null);
    let owner = scope.get("user_id");
    let project = scope.get("project_path");
    let coord_id = scope.get("conversation_id");
    let tenant_id = scope.get("tenant_id").filter(|v| !v.is_null());
    let mut loops = Vec::new();
    for row in &rows {
        let Some(ro) = row.as_object() else { continue };
        let Some(val) = ro.get("value").and_then(Value::as_object) else {
            continue;
        };
        if val.get("owner") != owner
            || val.get("projectPath") != project
            || val.get("coordinatorId") != coord_id
            || val.get("outcome").is_some_and(|v| !v.is_null())
        {
            continue;
        }
        if let (Some(vt), Some(st)) = (val.get("tenantId").filter(|v| !v.is_null()), tenant_id) {
            if vt != st {
                continue;
            }
        }
        let lid = val.get("loopId").and_then(Value::as_str).unwrap_or("");
        let row_key = ro.get("key").and_then(Value::as_str).unwrap_or("");
        if !review_loops::is_loop_id(&Value::String(lid.to_owned()))
            || !row_key.ends_with(&format!(":{lid}"))
        {
            continue;
        }
        if !val.contains_key("title")
            || !val.contains_key("rounds")
            || !val.contains_key("authorAssignmentId")
        {
            continue;
        }
        if let Ok(summary) = review_loops::pending_loop_summary(&Value::Object(val.clone()), scope)
        {
            loops.push(summary);
        }
    }
    loops.sort_by(|a, b| {
        let ca = a.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let cb = b.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let la = a.get("loop_id").and_then(Value::as_str).unwrap_or("");
        let lb = b.get("loop_id").and_then(Value::as_str).unwrap_or("");
        (ca, la).cmp(&(cb, lb))
    });
    loops
}

pub fn validate_report_file_paths(p: &Value) -> Result<Vec<String>, RpcError> {
    let paths = p.get("paths").unwrap_or(&Value::Null);
    if paths.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = paths.as_array() else {
        return Err(crate::error::value("files must be a list of file paths"));
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in arr {
        let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(crate::error::value("files must be a list of file paths"));
        };
        if seen.insert(s.to_owned()) {
            out.push(s.to_owned());
        }
    }
    Ok(out)
}

pub fn build_report_file_entry(p: &Value) -> Value {
    let receipt = p.get("receipt").and_then(Value::as_object);
    let filename = receipt
        .and_then(|r| r.get("filename"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let lower = filename.to_ascii_lowercase();
    let kind = if lower.ends_with(".pptx") || lower.ends_with(".pptd") {
        "deck"
    } else if receipt
        .and_then(|r| r.get("format"))
        .and_then(Value::as_str)
        == Some("file")
    {
        "file"
    } else {
        "document"
    };
    json!({
        "artifactId": receipt.and_then(|r| r.get("artifactId")).cloned().unwrap_or(Value::Null),
        "filename": filename,
        "kind": kind,
        "sizeBytes": receipt.and_then(|r| r.get("sizeBytes")).cloned().unwrap_or(Value::Null),
        "path": req_str(p, "path"),
    })
}

pub fn parse_attachment_reference(p: &Value) -> Result<Value, RpcError> {
    let reference = req_str(p, "reference").trim();
    if let Some(rest) = reference.strip_prefix("att_media_") {
        return Ok(json!({ "kind": "media", "attachment_id": rest }));
    }
    if let Some(rest) = reference.strip_prefix("worker:") {
        if let Some((aid, rel)) = rest.split_once('/') {
            if !aid.is_empty() && !rel.is_empty() {
                return Ok(json!({
                    "kind": "worker",
                    "assignment_id": aid,
                    "relative": rel,
                }));
            }
        }
        return Err(crate::error::attachment_refused(format!(
            "{reference}: name a Worker file as worker:<assignment_id>/<path>"
        )));
    }
    let stripped = reference.strip_prefix("file://").unwrap_or(reference);
    if let Some((label, rest)) = stripped.split_once(':') {
        if !label.is_empty() && !label.contains('/') {
            let lower = label.to_ascii_lowercase();
            if let Some(root) = p
                .get("labels")
                .and_then(Value::as_object)
                .and_then(|m| m.get(&lower))
                .and_then(Value::as_str)
            {
                return Ok(json!({
                    "kind": "labeled_workspace",
                    "root": root,
                    "relative": rest.trim_start_matches('/'),
                }));
            }
        }
    }
    Ok(json!({ "kind": "workspace", "value": stripped }))
}

pub fn format_attachment_record(ref_obj: &Value) -> Value {
    let att_id = match ref_obj.get("attachmentId") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    };
    let name_raw = ref_obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment");
    let mut out = Map::new();
    out.insert("attachmentId".to_owned(), Value::String(att_id));
    out.insert(
        "name".to_owned(),
        Value::String(truncate_chars(name_raw, 240)),
    );
    if let Some(mime) = ref_obj
        .get("mimeType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert(
            "mimeType".to_owned(),
            Value::String(truncate_chars(mime, 255)),
        );
    }
    Value::Object(out)
}

fn push_image_url_values(urls: &mut Vec<String>, arr: Option<&Vec<Value>>) {
    if let Some(items) = arr {
        for v in items {
            if let Some(obj) = v.as_object() {
                for k in ["url", "preview"] {
                    if let Some(s) = obj.get(k).and_then(Value::as_str) {
                        urls.push(s.to_owned());
                    }
                }
            } else if let Some(s) = v.as_str() {
                urls.push(s.to_owned());
            }
        }
    }
}

pub fn collect_message_image_urls(p: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(msgs) = p.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            let Some(m) = msg.as_object() else { continue };
            push_image_url_values(&mut urls, m.get("images").and_then(Value::as_array));
            push_image_url_values(
                &mut urls,
                m.get("_modelImageSources").and_then(Value::as_array),
            );
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                for block in blocks {
                    let Some(bo) = block.as_object() else {
                        continue;
                    };
                    if bo.get("type").and_then(Value::as_str) != Some("image_url") {
                        continue;
                    }
                    let url_val = bo
                        .get("image_url")
                        .and_then(|iu| iu.as_object().and_then(|o| o.get("url")).or(Some(iu)));
                    if let Some(s) = url_val.and_then(Value::as_str) {
                        urls.push(s.to_owned());
                    }
                }
            }
        }
    }
    push_image_url_values(&mut urls, p.get("steered_images").and_then(Value::as_array));
    urls
}

// ── Repository, Catalog, Births, Notify ───────────────────────────────────

pub fn validate_catalog_page_result(p: &Value) -> Result<Value, RpcError> {
    let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(0) as usize;
    let res = p
        .get("result")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::error::runtime("conversation catalog page is malformed"))?;
    let items = res
        .get("items")
        .and_then(Value::as_array)
        .filter(|arr| arr.iter().all(Value::is_object))
        .ok_or_else(|| crate::error::runtime("conversation catalog items are malformed"))?;
    let total = res
        .get("total_count")
        .and_then(non_bool_i64)
        .filter(|&t| t >= items.len() as i64 && items.len() <= limit)
        .ok_or_else(|| crate::error::runtime("conversation catalog total is malformed"))?;
    let has_more = res
        .get("has_more")
        .and_then(Value::as_bool)
        .ok_or_else(|| crate::error::runtime("conversation catalog cursor is malformed"))?;
    Ok(json!({ "total_count": total, "has_more": has_more }))
}

pub fn validate_scan_bounded_args(p: &Value) -> Result<Value, RpcError> {
    let max_batch = p.get("max_batch").and_then(Value::as_i64).unwrap_or(32);
    let bs = p
        .get("batch_size")
        .and_then(non_bool_i64)
        .filter(|&b| b >= 1 && b <= max_batch)
        .ok_or_else(|| {
            crate::error::value(format!(
                "batch_size must be an integer between 1 and {max_batch}"
            ))
        })?;
    if let Some(since) = p.get("oversized_messages_since_ms") {
        if !since.is_null() && non_bool_i64(since).is_none() {
            return Err(crate::error::value(
                "oversized_messages_since_ms must be an integer",
            ));
        }
    }
    Ok(json!({ "batch_size": bs }))
}

pub fn find_timestamp_boundary(p: &Value) -> Value {
    let since_ms = p.get("since_ms").and_then(Value::as_f64).unwrap_or(0.0);
    let timestamps = p
        .get("timestamps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for idx in (0..timestamps.len()).rev() {
        let ts = &timestamps[idx];
        if !ts.is_boolean() {
            if let Some(n) = ts.as_f64() {
                if n > 0.0 && n < since_ms {
                    return json!(idx);
                }
            }
        }
    }
    Value::Null
}

pub fn validate_catalog_query_init(p: &Value) -> Result<Value, RpcError> {
    let max_limit = p.get("max_limit").and_then(Value::as_i64).unwrap_or(256);
    let max_gather = p.get("max_gather").and_then(Value::as_f64).unwrap_or(0.100);
    let mg = p
        .get("max_active_gathers")
        .and_then(non_bool_i64)
        .filter(|&v| v >= 1 && v <= max_limit)
        .ok_or_else(|| {
            crate::error::value(format!(
                "max_active_gathers must be between 1 and {max_limit}"
            ))
        })?;
    let gs = p
        .get("gather_seconds")
        .and_then(Value::as_f64)
        .filter(|&v| (0.0..=max_gather).contains(&v))
        .ok_or_else(|| {
            crate::error::value(format!("gather_seconds must be between 0 and {max_gather}"))
        })?;
    Ok(json!({ "max_active_gathers": mg, "gather_seconds": gs }))
}

pub fn resolve_session_policy_plan(p: &Value) -> Value {
    let override_val = p
        .get("override")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let use_composer = opt_bool(p, "use_composer_model", false);
    let resolved = p.get("resolved").and_then(Value::as_object);
    let coord_resolved = p.get("coord_resolved").and_then(Value::as_object);
    let res_model = resolved
        .and_then(|r| r.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let current_model = req_str(p, "current_model");

    let mut config_updates = Map::new();
    let final_model = if let Some(ov) = override_val {
        config_updates.insert("model".to_owned(), Value::String(ov.to_owned()));
        ov
    } else if use_composer && !res_model.is_empty() {
        config_updates.insert("model".to_owned(), Value::String(res_model.to_owned()));
        res_model
    } else {
        current_model
    };

    let mut apply_reasoning = |src: Option<&Map<String, Value>>| -> bool {
        if let Some(m) = src {
            let td = m.get("thinkingDepth");
            if td.is_some_and(|v| !v.is_null() && v.as_str() != Some("")) {
                for k in ["thinkingDepth", "thinkingEnabled"] {
                    if let Some(v) = m.get(k) {
                        config_updates.insert(k.to_owned(), v.clone());
                    }
                }
                return true;
            }
        }
        false
    };
    if !apply_reasoning(resolved) {
        apply_reasoning(coord_resolved);
    }

    let route = if !use_composer || res_model.is_empty() || final_model != res_model {
        json!({})
    } else {
        let model_ref = resolved.and_then(|r| r.get("modelRef"));
        let mismatch = model_ref.and_then(Value::as_object).is_some_and(|mr| {
            mr.get("model_id")
                .and_then(Value::as_str)
                .unwrap_or(res_model)
                != res_model
        });
        if mismatch {
            json!({ "preset": res_model })
        } else {
            let mut out = Map::new();
            if let Some(r) = resolved {
                for k in ["modelRef", "preferredProviderId", "routing", "preset"] {
                    if let Some(v) = r.get(k) {
                        out.insert(k.to_owned(), v.clone());
                    }
                }
            }
            Value::Object(out)
        }
    };

    json!({
        "config_updates": Value::Object(config_updates),
        "route": route,
    })
}

pub fn build_birth_row(p: &Value) -> Value {
    let failure = p.get("failure").filter(|v| !v.is_null());
    let mut out = Map::new();
    out.insert(
        "assignment_id".to_owned(),
        Value::String(req_str(p, "assignment_id").to_owned()),
    );
    out.insert(
        "conversation_id".to_owned(),
        Value::String(req_str(p, "conversation_id").to_owned()),
    );
    out.insert(
        "title".to_owned(),
        Value::String(truncate_chars(req_str(p, "title"), 160)),
    );
    out.insert(
        "status".to_owned(),
        Value::String(
            if failure.is_some() {
                "failed_to_start"
            } else {
                "starting"
            }
            .to_owned(),
        ),
    );
    if let Some(f) = failure {
        out.insert("error".to_owned(), f.clone());
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_work_items_checkers_narratives_and_recovery_cursor_work() {
        assert!(fnmatch_glob("src/foo/bar.rs", "src/*.rs"));
        assert!(fnmatch_glob("a.py", "[ab].py"));
        assert!(!fnmatch_glob("c.py", "[ab].py"));
        assert!(fnmatch_glob("c.py", "[!ab].py"));
        assert!(fnmatch_glob("m.rs", "[a-z].rs"));
        assert!(fnmatch_glob("ab", "a?"));
        assert!(fnmatch_glob("[x", "[x")); // unclosed '[' treated literally

        let start = build_work_item_start(&json!({
            "work_id": "pw_1",
            "task_id": "t1",
            "conversation_id": "c1",
            "title": "Build",
            "trigger": "user",
            "now_ms": 1000,
            "priority": 400
        }));
        assert_eq!(start["status"], "active");
        assert_eq!(start["startedAt"], 1000);
        assert_eq!(start["_titlePriority"], 400);

        let paths = extract_changed_paths_raw(&json!({
            "fn_name": "edit_file",
            "write_tools": ["edit_file"],
            "meta": {"fileChanges": [{"path": "a.rs"}]},
            "fn_args": {"path": "b.rs", "edits": [{"path": "c.rs"}]}
        }));
        assert_eq!(paths, vec!["a.rs", "b.rs", "c.rs"]);
        let readonly_paths = extract_changed_paths_raw(&json!({
            "fn_name": "read_file",
            "write_tools": ["edit_file"],
            "fn_args": {"path": "ignored.rs"}
        }));
        assert!(readonly_paths.is_empty());

        assert_eq!(
            compose_settled_work_summary(
                &json!({"summary": "Done", "delivery_summary": "Merged", "max_bytes": 100})
            ),
            "Done\nMerged"
        );
        assert_eq!(
            compose_settled_work_summary(&json!({"summary": "Done only", "delivery_summary": ""})),
            "Done only"
        );

        let chk_ok = build_checker_result(
            &json!({"checker_id": "lint", "version": 2, "exit_code": 0, "duration_ms": -5}),
        );
        assert_eq!(chk_ok["ok"], true);
        assert_eq!(chk_ok["summary"], "passed");
        assert_eq!(chk_ok["durationMs"], 0);
        let chk_fail =
            build_checker_result(&json!({"checker_id": "lint", "version": 2, "exit_code": 1}));
        assert_eq!(chk_fail["ok"], false);
        assert_eq!(chk_fail["summary"], "exit code 1");
        let chk_err = build_checker_result(
            &json!({"checker_id": "lint", "version": 2, "timed_out": true, "error": "timeout"}),
        );
        assert_eq!(chk_err["ok"], false);
        assert_eq!(chk_err["summary"], "timeout");

        let matched = match_checker_globs(&json!({
            "changed_paths": ["packages/a/src/lib.rs"],
            "definitions": [
                {"checkerId": "rust", "pathGlobs": ["*.rs"]},
                {"checkerId": "docs", "pathGlobs": ["*.md"]}
            ]
        }));
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0]["checkerId"], "rust");

        let nav = build_narrative_command(&json!({
            "kind": "",
            "text": "hello world",
            "work_id": "w1",
            "conversation_id": "c1",
            "max_bytes": 720,
        }))
        .unwrap();
        assert_eq!(nav["kind"], "note");
        assert!(nav["command_id"]
            .as_str()
            .unwrap()
            .starts_with("project-narrative:"));
        assert_eq!(
            build_narrative_command(&json!({"text": ""})),
            Err(crate::error::value("narrative text is required"))
        );

        let fail_nav = build_integration_failure_narrative(&json!({"work_id": "w9", "reason": ""}));
        assert!(fail_nav["text"]
            .as_str()
            .unwrap()
            .contains("unknown failure"));
        assert!(fail_nav["command_id"]
            .as_str()
            .unwrap()
            .starts_with("project-integration-narrative:w9:"));

        let cancelled = extract_cancelled_recovery_candidates(&json!({
            "snapshot": {"projects": [{"ownerUserId": 7, "projectKey": "/p", "cancelledWorkItems": [{"id": "w1"}]}]}
        }));
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0]["owner_user_id"], 7);

        assert_eq!(
            validate_recovery_next_cursor(&json!({"snapshot": {"capped": false}})),
            Ok(json!({"done": true, "next_cursor": null}))
        );
        assert_eq!(
            validate_recovery_next_cursor(
                &json!({"snapshot": {"capped": true, "nextCursor": {"k": 2}}, "cursor": {"k": 1}})
            ),
            Ok(json!({"done": false, "next_cursor": {"k": 2}}))
        );
        assert_eq!(
            validate_recovery_next_cursor(
                &json!({"snapshot": {"capped": true, "nextCursor": {"k": 1}}, "cursor": {"k": 1}})
            ),
            Err(crate::error::runtime(
                "Project Brain capped recovery page has no advancing cursor"
            ))
        );
    }

    #[test]
    fn coordination_provision_reports_workers_wait_and_continuation_render() {
        assert_eq!(
            build_coordination_public(&json!({"path": "/p", "row": null}))["availability"],
            "unbound"
        );
        assert_eq!(
            build_coordination_public(
                &json!({"path": "/p", "row": {"version": 3, "value": {"conversationId": "c1"}}, "available": true})
            )["availability"],
            "available"
        );
        assert_eq!(
            build_coordination_public(
                &json!({"path": "/p", "row": {"version": 3, "value": {"conversationId": "c1"}}, "available": false})
            )["availability"],
            "unavailable"
        );

        let prov = prepare_coordination_provision(&json!({
            "key": "k1",
            "path": "/proj",
            "revision": 2,
            "title": "  Coord  ",
            "command_id": "cmd-1",
            "provision_setting": "_coordinatorProvision",
            "settings": {"model": "gpt-5.4"}
        }))
        .unwrap();
        assert_eq!(prov["trimmed_title"], "Coord");
        assert!(prov["conversation_id"]
            .as_str()
            .unwrap()
            .starts_with("coordinator-"));
        assert_eq!(prov["create_settings"]["model"], "gpt-5.4");
        assert_eq!(prov["create_settings"]["projectPath"], "/proj");
        assert_eq!(
            prepare_coordination_provision(&json!({"title": "   ", "command_id": "c"})),
            Err(crate::error::value("title must contain 1–160 characters"))
        );
        assert_eq!(
            prepare_coordination_provision(&json!({"title": "Ok", "command_id": ""})),
            Err(crate::error::value("A provision command id is required"))
        );

        assert_eq!(
            validate_worker_thinking_depth(
                &json!({"candidate": null, "valid_depths": ["low", "high"]})
            ),
            Ok(Value::Null)
        );
        assert_eq!(
            validate_worker_thinking_depth(
                &json!({"candidate": " high ", "valid_depths": ["low", "high"]})
            ),
            Ok(json!("high"))
        );
        assert_eq!(
            validate_worker_thinking_depth(&json!({"candidate": "max", "valid_depths": ["low", "high"]})),
            Err(crate::error::value(
                "workerThinkingDepth must be one of high, low, or null to inherit the Coordinator thinkingDepth"
            ))
        );
        assert!(build_binding_receipt_command_id("k", "c").starts_with("project-coordination:"));

        // Reports validation & delivery matching & recovery cursor
        assert_eq!(
            validate_report_record_meta(&json!({
                "owner": 1,
                "project": "/p",
                "definition": "reportHead",
                "row": {"version": 1, "value": {"scope": {"owner": 1, "projectPath": "/p"}, "readOrdinal": 2, "latest": {"ordinal": 5}}}
            })),
            Ok(Value::Bool(true))
        );
        assert_eq!(
            validate_report_record_meta(&json!({
                "owner": 1,
                "project": "/p",
                "definition": "reportHead",
                "row": {"version": 1, "value": {"scope": {"owner": 1, "projectPath": "/p"}, "readOrdinal": 6, "latest": {"ordinal": 5}}}
            })),
            Err(crate::error::storage_integrity(
                "Invalid Coordinator report record"
            ))
        );
        let delivered = validate_report_deliver_turn(&json!({
            "scope": {"coordinatorId": "c1"},
            "request": {"title": "Ship", "message": "Green", "kind": "delivery"},
            "turn": {"conversationId": "c1", "actor": "assistant", "kind": "coordinator_report.delivery", "turnId": "t1", "ordinal": 4, "createdAt": 100, "projection": {"content": "Ship\n\nGreen"}}
        }))
        .unwrap();
        assert_eq!(delivered["matches"], true);
        assert_eq!(delivered["pointer"]["turnId"], "t1");
        assert_eq!(
            validate_report_deliver_turn(&json!({"scope": null})),
            Err(crate::error::value(
                "Report idempotency key conflicts with its original message"
            ))
        );
        assert_eq!(
            validate_report_recovery_page(
                &json!({"cursor": "a", "page_size": 2, "page": [{"key": "b"}, {"key": "c"}]})
            ),
            Ok(json!({"next_cursor": "c"}))
        );
        assert_eq!(
            validate_report_recovery_page(
                &json!({"cursor": "z", "page_size": 2, "page": [{"key": "a"}]})
            ),
            Err(crate::error::storage_integrity(
                "Invalid report recovery cursor"
            ))
        );

        // Worker slicing, instructions, wait news classification, and missing refusal.
        let sliced = slice_request_workers(&json!({
            "rows": [{"id": "w1"}, {"id": "w2"}, {"id": "w3"}],
            "cursor": "w1",
            "limit": 1
        }))
        .unwrap();
        assert_eq!(sliced["start_index"], 1);
        assert_eq!(sliced["next_cursor"], "w2");
        assert_eq!(
            slice_request_workers(&json!({"rows": [{"id": "w1"}], "cursor": "missing"})),
            Err(crate::error::value("Worker cursor is not in this request"))
        );
        let instr = build_running_workers_instruction(
            &json!({"running_len": 5, "shown_len": 2, "older": true, "has_loops": true}),
        );
        assert!(instr.contains("3 more running or starting Workers"));
        assert!(instr.contains("review_loops"));

        let w = classify_wait_news_and_done(&json!({
            "rows": [
                {"assignment_id": "a1", "status": "completed", "attempt_id": "at1"},
            ],
            "named_ids": ["a1"],
            "reported": {},
            "mode": "any",
        }));
        assert_eq!(w["done"], true);
        assert_eq!(w["fresh_ids"], json!(["a1"]));
        let w_loop = classify_wait_news_and_done(&json!({
            "rows": [{"assignment_id": "a1", "status": "completed", "attempt_id": "at2"}],
            "named_ids": ["a1"],
            "loop_attempts": {"a1": "at1"},
            "mode": "any"
        }));
        assert_eq!(w_loop["done"], true);
        assert_eq!(
            build_missing_assignment_refusal("a9")["status"],
            "failed_to_start"
        );

        // render_continuation_sections renders board, limit note, questions, ownership, loops, and workers.
        let rendered = render_continuation_sections(&json!({
            "tasks": [
                {"key": "k1", "title": "Limit task", "status": "pending", "blocker": {"kind": "needs_external_resource", "resource": "GPU", "unavailable": true, "limit": "skipped"}}
            ],
            "questions": [{"question": "Release?", "default": "wait", "turnId": "t3"}],
            "ownership": {
                "active": {"k1": ["a1"]},
                "unknown": [{"key": "k2", "title": "Unowned"}],
                "dropped": [{"key": "k3", "title": "Old", "historicalOnly": true}],
                "dispatched": {},
                "activeIds": ["a1"],
                "assignmentIds": ["a1"],
                "phases": {},
                "revisions": {},
                "endedAt": {}
            },
            "loops": [{"loop_id": "review-loop-1", "status": "reviewing", "round": 1, "workers": [{"assignment_id": "a1"}], "title": "Audit"}],
            "workers": [["a1", "needs_review", "Fix bug"]]
        }));
        assert!(rendered.contains("Open tasks on your board:"));
        assert!(rendered.contains("Your questions the owner has not answered:"));
        assert!(rendered.contains("- [active_owner] k1: a1"));
        assert!(rendered.contains("- [ownership_unknown] Unowned (task key k2)"));
        assert!(rendered.contains("- [dropped] Old"));
        assert!(rendered.contains("review-loop-1: reviewing, round 1"));
        assert!(rendered.contains("- a1: result to review (review_project_work) — Fix bug"));
    }

    #[test]
    fn session_control_review_loop_attachments_catalog_policy_and_births_enforced() {
        // Session control validation matrix.
        assert_eq!(
            validate_control_session_args(&json!({"arguments": {"action": "set_model"}})),
            Ok(json!({"action": "set_model"}))
        );
        assert_eq!(
            validate_control_session_args(&json!({"arguments": {"action": "bogus"}})),
            Err(crate::error::value("action must be continue, checkpoint_resume, regenerate, stop, hold, resume, follow_up or set_model"))
        );
        assert_eq!(
            validate_control_session_args(
                &json!({"arguments": {"action": "resume", "attachments": ["a"]}})
            ),
            Err(crate::error::value(
                "attachments go with a follow_up instruction only"
            ))
        );
        assert_eq!(
            validate_control_session_fields(&json!({"action": "stop", "arguments": {"turn_id": "t1", "attempt_id": "a1", "idempotency_key": "k1"}}))
                .unwrap()["turn_id"],
            "t1"
        );
        assert_eq!(
            validate_control_session_fields(
                &json!({"action": "resume", "arguments": {"turn_id": "t1", "attempt_id": "a1", "idempotency_key": "k1", "expected_revision": 0}})
            ),
            Err(crate::error::value(
                "expected_revision must be the observed Turn projectionRevision"
            ))
        );
        assert_eq!(
            validate_control_session_attempt(&json!({
                "conversation_id": "c1",
                "turn_id": "t1",
                "principal_tenant_id": "ten-1",
                "attempt": {"conversationId": "c1", "turnId": "t1", "config": {"_turnPrincipalTenantId": "ten-2"}}
            })),
            Err(crate::error::permission(
                "Conversation execution belongs to another tenant"
            ))
        );
        assert_eq!(
            plan_hold_attempt(&json!({
                "lead_hold_cause": "lead_hold",
                "turn": {"status": "interrupted", "settlement": {"cause": "lead_hold"}},
                "attempt": {"attemptId": "a1", "status": "interrupted"}
            }))
            .unwrap()["already_held"],
            true
        );
        assert_eq!(
            plan_hold_attempt(&json!({
                "lead_hold_cause": "lead_hold",
                "turn": {"status": "running"},
                "attempt": {"attemptId": "a1", "status": "pending", "queueBinding": {"queueId": "q1"}}
            })),
            Err(crate::error::value(
                "This Attempt is still queued; hold a Worker once its Attempt runs"
            ))
        );

        // Review loop record validation & pending loop filtering.
        let pfx = review_loop_prefix(1, "/p");
        let scope = json!({"user_id": 1, "project_path": "/p", "conversation_id": "c1", "binding_revision": 2, "tenant_id": "t1"});
        let good_row = json!({
            "key": format!("{pfx}review-loop-1"),
            "version": 3,
            "value": {
                "loopId": "review-loop-1",
                "owner": 1,
                "projectPath": "/p",
                "coordinatorId": "c1",
                "bindingRevision": 2,
                "tenantId": "t1",
                "title": "Audit",
                "rounds": [],
                "authorAssignmentId": "a1",
                "createdAt": 100
            }
        });
        assert_eq!(
            validate_review_loop_record(
                &json!({"row": good_row, "scope": scope, "loop_id": "review-loop-1"})
            )
            .unwrap()["version"],
            3
        );
        let mut wrong_tenant = good_row.clone();
        wrong_tenant["value"]["tenantId"] = json!("t2");
        assert_eq!(
            validate_review_loop_record(
                &json!({"row": wrong_tenant, "scope": scope, "loop_id": "review-loop-1"})
            ),
            Err(crate::error::permission(
                "review-loop-1 belongs to another tenant"
            ))
        );
        let mut closed_row = good_row.clone();
        closed_row["value"]["outcome"] = json!({"status": "passed"});
        let pending = filter_pending_review_loops(
            &json!({"rows": [good_row, closed_row, wrong_tenant], "scope": scope}),
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["loop_id"], "review-loop-1");

        // Attachments & report file paths & message image URLs.
        assert_eq!(
            validate_report_file_paths(&json!({"paths": ["a.pdf", " a.pdf ", "b.pptx"]})),
            Ok(vec!["a.pdf".to_owned(), "b.pptx".to_owned()])
        );
        assert_eq!(
            validate_report_file_paths(&json!({"paths": [""]})),
            Err(crate::error::value("files must be a list of file paths"))
        );
        assert_eq!(
            build_report_file_entry(
                &json!({"path": "d.pptx", "receipt": {"filename": "D.PPTX", "artifactId": "a1"}})
            )["kind"],
            "deck"
        );
        assert_eq!(
            parse_attachment_reference(&json!({"reference": "att_media_xyz"})),
            Ok(json!({"kind": "media", "attachment_id": "xyz"}))
        );
        assert_eq!(
            parse_attachment_reference(&json!({"reference": "worker:a1/src/main.rs"})),
            Ok(json!({"kind": "worker", "assignment_id": "a1", "relative": "src/main.rs"}))
        );
        assert_eq!(
            parse_attachment_reference(&json!({"reference": "worker:bad"})),
            Err(crate::error::attachment_refused(
                "worker:bad: name a Worker file as worker:<assignment_id>/<path>"
            ))
        );
        assert_eq!(
            parse_attachment_reference(
                &json!({"reference": "file://DATA:/dir/f.csv", "labels": {"data": "/mnt/data"}})
            ),
            Ok(json!({"kind": "labeled_workspace", "root": "/mnt/data", "relative": "dir/f.csv"}))
        );
        assert_eq!(
            format_attachment_record(
                &json!({"attachmentId": "1", "name": "", "mimeType": "image/png"})
            ),
            json!({"attachmentId": "1", "name": "attachment", "mimeType": "image/png"})
        );
        let urls = collect_message_image_urls(&json!({
            "messages": [{
                "images": [{"url": "u1", "preview": "p1"}],
                "content": [{"type": "image_url", "image_url": {"url": "u2"}}]
            }],
            "steered_images": ["u3"]
        }));
        assert_eq!(urls, vec!["u1", "p1", "u2", "u3"]);

        // Catalog, scan bounds, timestamp boundary, session policy, and birth rows.
        assert_eq!(
            validate_catalog_page_result(
                &json!({"limit": 2, "result": {"items": [{}], "total_count": 3, "has_more": true}})
            ),
            Ok(json!({"total_count": 3, "has_more": true}))
        );
        assert_eq!(
            validate_catalog_page_result(
                &json!({"limit": 1, "result": {"items": [{}, {}], "total_count": 2, "has_more": false}})
            ),
            Err(crate::error::runtime(
                "conversation catalog total is malformed"
            ))
        );
        assert_eq!(
            validate_scan_bounded_args(&json!({"max_batch": 10, "batch_size": 0})),
            Err(crate::error::value(
                "batch_size must be an integer between 1 and 10"
            ))
        );
        assert_eq!(
            find_timestamp_boundary(&json!({"since_ms": 500, "timestamps": [100, 400, 600, 700]})),
            json!(1)
        );
        assert_eq!(
            validate_catalog_query_init(
                &json!({"max_limit": 10, "max_gather": 0.5, "max_active_gathers": 5, "gather_seconds": 0.25})
            ),
            Ok(json!({"max_active_gathers": 5, "gather_seconds": 0.25}))
        );
        assert_eq!(
            validate_catalog_query_init(
                &json!({"max_limit": 10, "max_gather": 0.5, "max_active_gathers": 5, "gather_seconds": 1.0})
            ),
            Err(crate::error::value(
                "gather_seconds must be between 0 and 0.5"
            ))
        );

        let policy = resolve_session_policy_plan(&json!({
            "use_composer_model": true,
            "current_model": "old",
            "resolved": {"model": "gpt-5.4", "modelRef": {"model_id": "other-model"}},
            "coord_resolved": {"thinkingDepth": "high", "thinkingEnabled": true}
        }));
        assert_eq!(policy["config_updates"]["model"], "gpt-5.4");
        assert_eq!(policy["config_updates"]["thinkingDepth"], "high");
        assert_eq!(policy["route"], json!({"preset": "gpt-5.4"}));

        assert_eq!(
            build_birth_row(
                &json!({"assignment_id": "a1", "conversation_id": "c1", "title": "Work"})
            )["status"],
            "starting"
        );
        assert_eq!(
            build_birth_row(
                &json!({"assignment_id": "a1", "conversation_id": "c1", "title": "Work", "failure": {"msg": "boom"}})
            )["status"],
            "failed_to_start"
        );
    }

    #[test]
    fn narrative_command_ids_preserve_valid_legacy_and_hash_oversized_or_control() {
        let is_lower_hex_64 = |s: &str| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };

        // Short and exact-200-byte legacy strings are preserved verbatim.
        let short_nav = build_narrative_command(&json!({
            "text": "hello",
            "command_id": "custom-123",
        }))
        .unwrap();
        assert_eq!(short_nav["command_id"], "project-narrative:custom-123");

        let exact_override = "a".repeat(200 - "project-narrative:".len());
        let exact_nav = build_narrative_command(&json!({
            "text": "hello",
            "command_id": exact_override,
        }))
        .unwrap();
        let exact_nav_id = exact_nav["command_id"].as_str().unwrap();
        assert_eq!(exact_nav_id.len(), 200);
        assert_eq!(exact_nav_id, format!("project-narrative:{exact_override}"));

        // Oversized (201 bytes) and ASCII-control overrides hash deterministically without collisions.
        let over_a = format!("{}a", "x".repeat(200 - "project-narrative:".len()));
        let over_b = format!("{}b", "x".repeat(200 - "project-narrative:".len()));
        let utf8_over = "中".repeat(61); // 18 + 183 = 201 bytes
        let mut seen_nav = HashSet::new();
        for bad in [
            over_a.as_str(),
            over_b.as_str(),
            utf8_over.as_str(),
            "bad\nid",
            "bad\rid",
            "bad\r\nid",
            "bad\0id",
            "bad\x7fid",
        ] {
            let first = build_narrative_command(&json!({"text": "hello", "command_id": bad}))
                .unwrap()["command_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let second = build_narrative_command(&json!({"text": "hello", "command_id": bad}))
                .unwrap()["command_id"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(first, second);
            assert!(first.len() <= 200, "command_id too long: {first}");
            assert!(!first.bytes().any(|b| b.is_ascii_control()));
            let digest = first
                .strip_prefix("project-narrative:h:")
                .expect("expected hashed project-narrative fallback");
            assert!(
                is_lower_hex_64(digest),
                "expected 64-hex digest, got {digest}"
            );
            assert!(seen_nav.insert(first), "collision for input {bad:?}");
        }

        // Integration failure narrative preserves exact legacy string up to 200 bytes.
        let exact_work_id = "w".repeat(200 - "project-integration-narrative:".len() - 1 - 24);
        let exact_fail = build_integration_failure_narrative(
            &json!({"work_id": exact_work_id, "reason": "boom"}),
        );
        let exact_fail_id = exact_fail["command_id"].as_str().unwrap();
        assert_eq!(exact_fail_id.len(), 200);
        assert!(
            exact_fail_id.starts_with(&format!("project-integration-narrative:{exact_work_id}:"))
        );

        // Oversized and control-byte work_ids hash deterministically and separate distinct work_id/reason pairs.
        let over_work_a = format!(
            "{}a",
            "w".repeat(200 - "project-integration-narrative:".len() - 1 - 24)
        );
        let over_work_b = format!(
            "{}b",
            "w".repeat(200 - "project-integration-narrative:".len() - 1 - 24)
        );
        let mut seen_fail = HashSet::new();
        for (work_id, reason) in [
            (over_work_a.as_str(), "r1"),
            (over_work_a.as_str(), "r2"),
            (over_work_b.as_str(), "r1"),
            ("w\n1", "r1"),
            ("w\r1", "r1"),
            ("w\x001", "r1"),
            ("w\0a", "b"),
            ("w", "a\0b"),
            ("w\x1b1", "r1"),
        ] {
            let first =
                build_integration_failure_narrative(&json!({"work_id": work_id, "reason": reason}))
                    ["command_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
            let second =
                build_integration_failure_narrative(&json!({"work_id": work_id, "reason": reason}))
                    ["command_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
            assert_eq!(first, second);
            assert!(first.len() <= 200, "command_id too long: {first}");
            assert!(!first.bytes().any(|b| b.is_ascii_control()));
            if work_id.len() > 145 || work_id.bytes().any(|b| b.is_ascii_control()) {
                let digest = first
                    .strip_prefix("project-integration-narrative:h:")
                    .expect("expected hashed project-integration-narrative fallback");
                assert!(
                    is_lower_hex_64(digest),
                    "expected 64-hex digest, got {digest}"
                );
            }
            assert!(
                seen_fail.insert(first),
                "collision for ({work_id:?}, {reason:?})"
            );
        }
    }
}
