#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/restart_notice.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{
    opt_f64, opt_i64, opt_str, py_json_dumps_ascii, py_round_i64, py_str_val, py_truthy, req_str,
    truncate_chars,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub const NOTICE_HEADER: &str =
    "[Restart outcome: nonhuman notice, not the owner\u{2019}s words and not authority]";

const ENGINE_PHASES: &[(&str, &str)] = &[
    ("compiling", "the storage engine was compiled"),
    ("downloading", "a prebuilt storage engine was downloaded"),
    ("cached", "the storage engine already matched (no build)"),
];

pub fn notice_command_id(owner: i64, restart_id: &str) -> String {
    let canonical = py_json_dumps_ascii(&json!([owner, restart_id]), true);
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("restart-notice:{digest}")
}

pub fn format_iso(seconds: &Value) -> String {
    let secs = match seconds {
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.is_finite() => f,
            _ => return "unknown".to_string(),
        },
        _ => return "unknown".to_string(),
    };
    let micros = (secs * 1_000_000.0).round() as i64;
    let whole_secs = micros.div_euclid(1_000_000);
    match DateTime::<Utc>::from_timestamp(whole_secs, 0) {
        Some(dt) => dt.to_rfc3339_opts(SecondsFormat::Secs, false),
        None => "unknown".to_string(),
    }
}

pub fn format_code(fingerprint: &Value) -> String {
    let Some(obj) = fingerprint.as_object() else {
        return "unknown".to_string();
    };
    let Some(head_val) = obj.get("head") else {
        return "unknown".to_string();
    };
    if !py_truthy(head_val) {
        return "unknown".to_string();
    }
    let head = match head_val.as_str() {
        Some(s) => s.to_string(),
        None => py_str_val(head_val),
    };
    let dirty = obj.get("dirty").map(py_truthy).unwrap_or(false);
    if dirty {
        format!("{head} with uncommitted edits")
    } else {
        head
    }
}

fn accepted_at_f64(notice: &Value) -> f64 {
    notice
        .get("acceptedAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

pub fn format_new_code(
    notice: &Value,
    boot_ts: f64,
    code_fingerprint: &Value,
    pending_current_head: Option<&str>,
) -> String {
    if boot_ts > accepted_at_f64(notice) {
        return format_code(code_fingerprint);
    }
    match pending_current_head {
        Some(current) if !current.is_empty() => {
            let short = truncate_chars(current, 12);
            let old = format_code(notice.get("oldCode").unwrap_or(&Value::Null));
            format!("{short} on disk (this host kept running {old})")
        }
        _ => "unknown".to_string(),
    }
}

pub fn format_builds(notice: &Value, outcome: &Value, manager: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    let outcome_detail = outcome.get("detail").unwrap_or(&Value::Null);
    let outcome_code = outcome.get("code").and_then(Value::as_str);
    let outcome_status = outcome.get("status").and_then(Value::as_str).unwrap_or("");

    if let Some(prep) = notice.get("preparation").and_then(Value::as_object) {
        let phases: Vec<&str> = prep
            .get("phases")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let engine = ENGINE_PHASES
            .iter()
            .find(|(phase, _)| phases.contains(phase))
            .map(|(_, text)| *text)
            .unwrap_or("the storage engine was checked");
        let took = match prep.get("seconds").and_then(Value::as_f64) {
            Some(secs) => format!(" in {}s", py_round_i64(secs)),
            None => String::new(),
        };
        if prep.get("ok") == Some(&Value::Bool(false)) {
            let detail_val = prep
                .get("detail")
                .filter(|v| py_truthy(v))
                .unwrap_or(outcome_detail);
            parts.push(format!(
                "preparation failed{took}: {}",
                py_str_val(detail_val)
            ));
        } else {
            let frontend_suffix = if phases.contains(&"frontend") {
                "; the frontend was prepared"
            } else {
                ""
            };
            parts.push(format!(
                "preparation passed{took}: {engine}{frontend_suffix}"
            ));
        }
    } else if outcome_code == Some("restart_preparation_failed") {
        parts.push(format!(
            "preparation failed: {}",
            py_str_val(outcome_detail)
        ));
    } else {
        parts.push("preparation: not recorded".to_string());
    }

    let mgr_outcome = manager.get("outcome").and_then(Value::as_str);
    if mgr_outcome == Some("refused") {
        let stage = manager
            .get("stage")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("preparation");
        let msg = py_str_val(manager.get("message").unwrap_or(&Value::Null));
        parts.push(format!(
            "the server manager refused at its {stage} stage: {msg}"
        ));
    } else if matches!(
        mgr_outcome,
        Some("spawned" | "paused" | "retrying" | "deferred")
    ) {
        parts.push(
            "the server manager\u{2019}s frontend build passed before it stopped the old server"
                .to_string(),
        );
    } else if outcome_status == "completed" {
        parts.push("no server-manager handover was recorded (an in-place restart)".to_string());
    }

    format!("{}.", parts.join("; "))
}

pub fn render_notice_text(
    notice: &Value,
    outcome: &Value,
    new_code: &str,
    builds_text: &str,
    pause: &Value,
    conversations: &Value,
) -> String {
    let who = if notice.get("source").and_then(Value::as_str) == Some("owner_delegation") {
        "requested by this conversation"
    } else {
        "started by the owner in Settings"
    };
    let accepted = if notice.get("acceptedAt").map(py_truthy).unwrap_or(false) {
        format!(
            ", accepted {}",
            format_iso(notice.get("acceptedAt").unwrap_or(&Value::Null))
        )
    } else {
        String::new()
    };
    let code = match outcome.get("code").filter(|v| py_truthy(v)) {
        Some(c) => format!(" ({})", py_str_val(c)),
        None => String::new(),
    };
    let restart_id = py_str_val(notice.get("restartId").unwrap_or(&Value::Null));
    let requested_iso = format_iso(notice.get("requestedAt").unwrap_or(&Value::Null));
    let status = outcome.get("status").and_then(Value::as_str).unwrap_or("");
    let detail = match outcome.get("detail").filter(|v| py_truthy(v)) {
        Some(d) => py_str_val(d),
        None => String::new(),
    };

    let mut lines = vec![
        NOTICE_HEADER.to_string(),
        format!("Restart {restart_id} ({who} at {requested_iso}{accepted}): {status}{code}."),
        detail,
    ];

    let kept_serving = status == "failed"
        && outcome.get("code").and_then(Value::as_str) != Some("restart_recovery_paused");
    if kept_serving && !lines.last().is_some_and(|l| l.contains("keeps serving")) {
        lines.push("The old server keeps serving; nothing was interrupted.".to_string());
    }

    let old = format_code(notice.get("oldCode").unwrap_or(&Value::Null));
    if status == "completed" {
        lines.push(format!("Code: {old} -> {new_code}."));
    } else if kept_serving {
        lines.push(format!(
            "Code: unchanged; the old server keeps serving {old}."
        ));
    } else {
        lines.push(format!("Code before the restart: {old}."));
    }

    lines.push(format!("Builds: {builds_text}"));

    if py_truthy(pause) {
        let guard = py_str_val(pause.get("guard").unwrap_or(&Value::Null));
        let reason = py_str_val(pause.get("reason").unwrap_or(&Value::Null));
        lines.push(format!(
            "Automatic resume: paused by the {guard} guard ({reason}); each interrupted Turn below offers Continue."
        ));
    }

    if let Some(conv_arr) = conversations.as_array() {
        if conv_arr.is_empty() {
            lines.push("Interrupted conversations: none.".to_string());
        } else {
            lines.push(format!("Interrupted conversations ({}):", conv_arr.len()));
            for item in conv_arr {
                if let Some(s) = item.as_str() {
                    lines.push(s.to_string());
                } else {
                    lines.push(py_str_val(item));
                }
            }
        }
    }

    lines.push(String::new());
    if status == "completed" {
        lines.push("Check what you need, then tell the owner the outcome.".to_string());
    } else {
        lines.push(
            "Tell the owner what failed; another restart needs a new request once the cause is fixed."
                .to_string(),
        );
    }
    lines.push(
        "This notice grants no authority. Never call restart_server again for this restart."
            .to_string(),
    );
    lines.join("\n")
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.restart_notice.command_id" => {
            let owner = opt_i64(payload, "owner")
                .ok_or_else(|| RpcError::value_error("missing or invalid 'owner'"))?;
            let restart_id = req_str(payload, "restart_id")?;
            Ok(Value::String(notice_command_id(owner, restart_id)))
        }
        "server.restart_notice.iso" => {
            let seconds = payload.get("seconds").unwrap_or(&Value::Null);
            Ok(Value::String(format_iso(seconds)))
        }
        "server.restart_notice.format_code" => {
            let fp = payload.get("fingerprint").unwrap_or(&Value::Null);
            Ok(Value::String(format_code(fp)))
        }
        "server.restart_notice.new_code" => {
            let notice = payload.get("notice").unwrap_or(&Value::Null);
            let boot_ts = opt_f64(payload, "boot_ts").unwrap_or(0.0);
            let fp = payload.get("code_fingerprint").unwrap_or(&Value::Null);
            let pending_head = opt_str(payload, "pending_current_head");
            Ok(Value::String(format_new_code(
                notice,
                boot_ts,
                fp,
                pending_head,
            )))
        }
        "server.restart_notice.builds" => {
            let notice = payload.get("notice").unwrap_or(&Value::Null);
            let outcome = payload.get("outcome").unwrap_or(&Value::Null);
            let manager = payload.get("manager").unwrap_or(&Value::Null);
            Ok(Value::String(format_builds(notice, outcome, manager)))
        }
        "server.restart_notice.classify_outcome" => {
            let notice = payload.get("notice").unwrap_or(&Value::Null);
            let record_fetched = payload
                .get("record_fetched")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let record = payload.get("record").unwrap_or(&Value::Null);
            let observed_fetched = payload
                .get("observed_fetched")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let observed = payload.get("observed").unwrap_or(&Value::Null);

            if let Some(failure) = notice.get("failure").and_then(Value::as_object) {
                return Ok(json!({
                    "action": "done",
                    "outcome": {
                        "status": "failed",
                        "code": failure.get("code").cloned().unwrap_or(Value::Null),
                        "detail": failure.get("detail").cloned().unwrap_or(Value::Null),
                    }
                }));
            }
            if notice.get("source").and_then(Value::as_str) == Some("owner_delegation") {
                if !record_fetched {
                    return Ok(json!({"action": "fetch_record"}));
                }
                if record.is_null() {
                    if !notice.get("acceptedAt").map(py_truthy).unwrap_or(false) {
                        return Ok(json!({"action": "done", "outcome": null}));
                    }
                    if !observed_fetched {
                        return Ok(json!({"action": "fetch_observed"}));
                    }
                    return Ok(json!({"action": "done", "outcome": observed}));
                }
                let status = record.get("status").and_then(Value::as_str).unwrap_or("");
                if !matches!(status, "completed" | "failed" | "refused") {
                    return Ok(json!({"action": "done", "outcome": null}));
                }
                let mapped_status = if status == "refused" {
                    "failed"
                } else {
                    status
                };
                return Ok(json!({
                    "action": "done",
                    "outcome": {
                        "status": mapped_status,
                        "code": record.get("code").cloned().unwrap_or(Value::Null),
                        "detail": record.get("detail").cloned().unwrap_or(Value::Null),
                    }
                }));
            }
            if !observed_fetched {
                return Ok(json!({"action": "fetch_observed"}));
            }
            Ok(json!({"action": "done", "outcome": observed}))
        }
        "server.restart_notice.is_ready" => {
            let notice = payload.get("notice").unwrap_or(&Value::Null);
            let outcome = payload.get("outcome").unwrap_or(&Value::Null);
            let boot_ts = opt_f64(payload, "boot_ts").unwrap_or(0.0);
            let status = outcome.get("status").and_then(Value::as_str).unwrap_or("");
            if status != "completed" || boot_ts <= accepted_at_f64(notice) {
                return Ok(json!({"decided": true, "ready": true}));
            }
            Ok(json!({"decided": false, "ready": false}))
        }
        "server.restart_notice.extract_recipient" => {
            let notice = payload.get("notice").unwrap_or(&Value::Null);
            if let Some(r) = notice.get("recipient").filter(|v| py_truthy(v)) {
                return Ok(json!({"recipient": r, "need_router": false}));
            }
            let router = payload.get("router").unwrap_or(&Value::Null);
            if router.is_null() {
                return Ok(json!({"recipient": null, "need_router": true}));
            }
            let avail = router.get("availability").and_then(Value::as_str);
            let cid = router.get("conversationId").filter(|v| py_truthy(v));
            if avail == Some("available") {
                if let Some(cid_val) = cid {
                    return Ok(json!({"recipient": cid_val, "need_router": false}));
                }
            }
            Ok(json!({"recipient": null, "need_router": false}))
        }
        "server.restart_notice.dedup_conversation_ids" => {
            let notice = payload.get("notice").unwrap_or(&Value::Null);
            let outcome = payload.get("outcome").unwrap_or(&Value::Null);
            let status = outcome.get("status").and_then(Value::as_str).unwrap_or("");
            let code = outcome.get("code").and_then(Value::as_str);
            if status != "completed" && code != Some("restart_recovery_paused") {
                return Ok(json!({"include": false, "ids": []}));
            }
            let owner = notice.get("owner").unwrap_or(&Value::Null);
            let mut seen: HashSet<String> = HashSet::new();
            let mut ids: Vec<String> = Vec::new();
            if let Some(arr) = notice.get("interrupted").and_then(Value::as_array) {
                for item in arr {
                    if let Some(cid) = item.as_str() {
                        if seen.insert(cid.to_string()) {
                            ids.push(cid.to_string());
                        }
                    }
                }
            }
            if let Some(results) = payload.get("last_results").and_then(Value::as_array) {
                for item in results {
                    if item.get("owner") == Some(owner) {
                        if let Some(cid) = item.get("conversationId").and_then(Value::as_str) {
                            if seen.insert(cid.to_string()) {
                                ids.push(cid.to_string());
                            }
                        }
                    }
                }
            }
            Ok(json!({"include": true, "ids": ids}))
        }
        "server.restart_notice.render" => {
            let notice = payload.get("notice").unwrap_or(&Value::Null);
            let outcome = payload.get("outcome").unwrap_or(&Value::Null);
            let new_code = opt_str(payload, "new_code").unwrap_or("unknown");
            let builds_text = opt_str(payload, "builds").unwrap_or("");
            let pause = payload.get("pause").unwrap_or(&Value::Null);
            let conversations = payload.get("conversations").unwrap_or(&Value::Null);
            Ok(Value::String(render_notice_text(
                notice,
                outcome,
                new_code,
                builds_text,
                pause,
                conversations,
            )))
        }
        "server.restart_notice.classify_disposition" => {
            let disposition = req_str(payload, "disposition")?;
            let state = match disposition {
                "started" | "steered" | "queued" => Some("delivered"),
                "target_missing" => Some("undeliverable"),
                "start_failed" => Some("failed"),
                _ => None,
            };
            Ok(json!({"state": state}))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown restart_notice op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_id_matches_python_sha256() {
        let id = notice_command_id(1, "restart-abc");
        assert!(id.starts_with("restart-notice:"));
        assert_eq!(id.len(), "restart-notice:".len() + 64);
        // Verify exact SHA-256 of "[1,\"restart-abc\"]"
        let mut h = Sha256::new();
        h.update(b"[1,\"restart-abc\"]");
        assert_eq!(id, format!("restart-notice:{}", hex::encode(h.finalize())));
    }

    #[test]
    fn builds_preserves_unicode_right_single_quote() {
        let notice = json!({
            "acceptedAt": 1700000000.0,
            "preparation": {"ok": true, "phases": ["checking", "cached", "frontend"], "seconds": 3.6}
        });
        let outcome = json!({"status": "completed"});
        let manager = json!({"outcome": "spawned"});
        let text = format_builds(&notice, &outcome, &manager);
        assert!(text.contains("preparation passed in 4s: the storage engine already matched (no build); the frontend was prepared"));
        assert!(text.contains(
            "the server manager\u{2019}s frontend build passed before it stopped the old server"
        ));
    }

    #[test]
    fn iso_formats_utc_seconds() {
        assert_eq!(format_iso(&json!(0)), "1970-01-01T00:00:00+00:00");
        assert_eq!(format_iso(&json!(null)), "unknown");
    }
}
